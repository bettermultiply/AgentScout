
use super::*;
use serde_json::json;
// The session cache tracks only workspace changes. Mount attribution is stricter:
// an unmounted write can make that summary incomplete even with complete raw evidence.
fn workspace_writes(workspace: &std::path::Path, fact: &ActionFinishedFact, ignore_globs: &[String]) -> (BTreeSet<String>, bool) {
    let Some(writes) = fact.evidence.as_ref().and_then(|ev| ev.get("action_writes")) else {
        // A pure replay executes nothing. A reused result with a shell remainder
        // can still carry real writes, so always prefer the recorded write set.
        let replayed = fact.evidence.as_ref().is_some_and(|ev| ev["reused_tool_result"] == true);
        return (BTreeSet::new(), !replayed);
    };
    let Some(entries) = writes["paths"].as_array() else { return (BTreeSet::new(), true) };
    let mut truncated = writes["truncated"].as_bool() != Some(false);
    let paths = entries.iter().filter_map(|entry| {
        let Some(path) = entry.as_str().filter(|path| metrics::valid_path(path, true)) else {
            truncated = true;
            return None;
        };
        let absolute = std::path::Path::new(path);
        let Ok(relative) = absolute.strip_prefix(workspace) else {
            // A folded directory prefix can hide writes inside the workspace.
            truncated |= !workspace.is_absolute() || (path.ends_with('/') && workspace.starts_with(absolute));
            return None;
        };
        let artifact = relative.starts_with(".git/index") || crate::control_plane::policy::path_matches_any_glob(path, ignore_globs) || relative.iter().any(|part| {
            std::path::Path::new(part).extension().is_some_and(|ext| ext == "pyc")
                || part.to_str().is_some_and(|part| matches!(part,
                    ".pytest_cache" | "__pycache__" | ".benchmarks" | ".mypy_cache" | ".ruff_cache" | ".coverage" | ".pyc"))
        });
        (!artifact).then(|| path.to_owned())
    }).collect();
    (paths, truncated)
}

impl SpeculativeTree {
    #[cfg(test)]
    pub(crate) fn start_candidate(
        &mut self,
        chance_id: &str,
        prediction: Value,
    ) -> io::Result<AgentCommand> {
        let rule_name = self.chance(chance_id)?.rule_name.clone();
        self.create_candidate(chance_id, rule_name, &json!({"payload": prediction}))
    }

    pub(crate) fn create_candidate(
        &mut self,
        chance_id: &str,
        rule_name: Option<String>,
        proposal: &Value,
    ) -> io::Result<AgentCommand> {
        let chance = self.chance(chance_id)?.clone();
        let parent = chance.parent_branch_id.as_str();
        let sequence = self.next_generation;
        let branch_id = if let Some(scope) = self.reopened_execution_scope() {
            format!("candidate-{scope}-{sequence}")
        } else {
            format!("candidate-{sequence}")
        };
        let transcript_index = self.branch(parent)?.execution_position.transcript_index;
        let parent_progress = &self.branch(parent)?.progress;
        let progress = BranchProgress {
            started_at_ms: now_ms(),
            parent_steps_completed: parent_progress.steps_completed,
            tool_counts: parent_progress.tool_counts.clone(),
            recent_actions: parent_progress.recent_actions.clone(),
            ..Default::default()
        };
        let parent_assumptions = self.branch(parent)?.assumption_set.clone();
        let env_fork_started_at_ms = chance.speculation_started_at_ms;
        let unclosed_ancestor_writes = self.branch(parent)?.unclosed_ancestor_writes.clone();
        let parent_status = self.branch(parent)?.status;
        if !parent_status.is_live_authority() && !parent_status.is_live_candidate() {
            return Err(invalid_input("parent branch cannot create a candidate"));
        }
        let proposal_id = format!("proposal-{branch_id}");
        self.insert_branch(
            &branch_id,
            Some(parent.to_string()),
            BranchRole::Candidate,
            BranchStatus::Running,
            Some(chance_id.to_string()),
            rule_name.clone(),
            (chance.speculation_kind, chance.speculation_started_at_ms),
        )?;
        self.transcripts.fork(&branch_id, parent);
        let model_options = ["model", "thinking", "candidate_guidance"]
            .into_iter()
            .filter_map(|key| proposal.get(key).map(|value| (key.into(), value.clone())))
            .collect::<serde_json::Map<_, _>>();
        let proposal = ProposalRecord {
            proposal_id: proposal_id.clone(),
            rule_name,
            payload: proposal.get("payload").cloned(),
            provenance: proposal.get("provenance").cloned(),
            model_options: if model_options.is_empty() { Value::Null } else { Value::Object(model_options) },
            base_chance_id: proposal
                .get("base_chance_id")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .or_else(|| Some(chance_id.to_string())),
        };
        let prediction = proposal.payload.clone().unwrap_or(Value::Null);
        let chance_record = self.chance_mut(chance_id)?;
        chance_record.proposals.push(proposal.clone());
        chance_record.branch_ids.push(branch_id.clone());
        self.observe(
            crate::control_plane::observation::ObservationContent::ProposalAdded {
                chance_id: chance_id.into(),
                proposal,
            },
        );
        let branch = self.prediction_mut(&branch_id)?;
        branch.env_fork_started_at_ms = env_fork_started_at_ms;
        branch.unclosed_ancestor_writes = unclosed_ancestor_writes;
        branch.progress = progress;
        branch.execution_position = ExecutionPosition {
            sequence,
            operation_id: Some(chance.operation_id.clone()),
            transcript_index,
        };
        branch.proposal_id = Some(proposal_id.clone());
        branch.predict_chance_id = Some(chance_id.to_owned());
        branch.assumption_set = parent_assumptions;
        branch.assumption_set.push(Assumption {
            chance_id: chance_id.to_string(),
            proposal_id,
        });
        branch.execution_state.agent = AgentExecutionState::StartRequested;
        branch.execution_state.turn_active = true;
        branch.startup_deadline = Some(now_ms() + COMMAND_TIMEOUT_MS);
        self.candidate_start_command(&branch_id, prediction)
    }

    pub(super) fn candidate_start_command(&self, branch_id: &str, prediction: Value) -> io::Result<AgentCommand> {
        let branch = self.branch(branch_id)?;
        let chance = self.chance(branch.chance_id.as_deref().ok_or_else(|| invalid_input("missing Candidate Chance"))?)?;
        let parent = &chance.parent_branch_id;
        let proposal = self.branch_proposal(branch_id).ok_or_else(|| invalid_input("missing Proposal"))?;
        Ok(AgentCommand::StartCandidate {
            environment_id: branch.environment_id.clone(),
            execution_access: None,
            branch_id: branch_id.into(),
            rule_name: self.branch_rule_name(branch_id).map(str::to_owned),
            parent_branch_id: parent.clone(),
            operation_id: chance.operation_id.clone(),
            tool_name: chance.tool_name.clone(),
            workspace: self.workspace(),
            prediction,
            base_chance_id: proposal.base_chance_id.clone(),
            proposal_provenance: proposal.provenance.clone(),
            speculation_kind: chance.speculation_kind,
            model_options: proposal.model_options.clone(),
            checkpoint: chance.checkpoint.clone(),
            command_id: format!("start-{branch_id}"),
            generation: branch.generation,
            history: self.transcript_history(parent).cloned().collect(),
        })
    }

    pub fn pending_candidates(&self) -> Vec<String> {
        self.branches
            .values()
            .filter(|branch| branch.is_pending_candidate())
            .map(|branch| branch.branch_id.clone())
            .collect()
    }

    pub fn active_candidates(&self) -> Vec<String> {
        self.branches
            .values()
            .filter(|branch| branch.is_pending_candidate() && !Self::is_execution_stopped(branch))
            .map(|branch| branch.branch_id.clone())
            .collect()
    }

    pub fn parent_is_in_flight(&self, parent_id: &str) -> bool {
        self.branches.get(parent_id).is_some_and(|parent| {
            parent
                .active_actions
                .values()
                .any(|action| action.started_at_ms.is_some())
        }) || self.chances.values().any(|chance| {
            chance.parent_branch_id == parent_id
                && chance.authority == AuthorityState::Fetching
                && !chance.stage.is_terminal()
        })
    }

    pub fn candidate_outcome(&self, candidate: &str) -> Option<&Value> {
        let chance = self
            .chances
            .get(self.branches.get(candidate)?.chance_id.as_ref()?)?;
        chance.authority_outcome.as_ref()
    }

    /// Verifier input (`before`/`after` observations) is separate from the tool result.
    pub fn candidate_evidence(&self, candidate: &str) -> Option<&Value> {
        let chance = self
            .chances
            .get(self.branches.get(candidate)?.chance_id.as_ref()?)?;
        chance.authority_evidence.as_ref()
    }

    pub fn candidate_due(&self, candidate: &str) -> bool {
        let Some(branch) = self.branches.get(candidate) else {
            return false;
        };
        if !branch.is_pending_candidate() || self.acceptance_busy() {
            return false;
        }
        let Some(parent) = self.chance_parent(branch) else {
            return false;
        };
        if self.parent_is_in_flight(parent) {
            return false;
        }
        if branch.yielded {
            return (branch.preempted && branch.is_decidable())
                || (!branch.preempted && branch.status == BranchStatus::Running && self.authority_sync_due(candidate))
                || self.cross_boundary_tool_reuse_due(branch)
                || (branch.is_decidable()
                    || branch.status == BranchStatus::Blocked(BlockedReason::Rebalanced))
                    && (self.task_finishing()
                        || self
                            .pending_model_admission
                            .as_ref()
                            .is_some_and(|(owner, ..)| owner == parent)
                        || matches!(
                            branch.status,
                            BranchStatus::Blocked(
                                BlockedReason::ExtentReached
                                    | BlockedReason::EffectGate
                                    | BlockedReason::EffectWriteHeld
                            )
                        )
                        || (branch.status == BranchStatus::Finished
                            && !branch.execution_state.turn_active))
                    && self.yield_pending(candidate);
        }
        if branch.preempted {
            return branch.is_decidable();
        }
        let outcome = self.candidate_outcome(candidate);
        let proposal = self.branch_proposal(candidate);
        let needs_model_result = proposal.is_some_and(|proposal| proposal.payload.is_none());
        if needs_model_result
            && branch.action_facts.is_empty()
            && !self.yield_candidate_stopped(branch)
            && !self.task_finishing()
            && !outcome
                .and_then(|result| result["tool_calls"].as_array())
                .is_some_and(|calls| !calls.is_empty())
        {
            return false;
        }
        let chance = self
            .chances
            .get(branch.chance_id.as_ref().unwrap());
        let held_proposal = chance.is_some_and(|chance| {
            chance.authority == AuthorityState::NotRequested
                && chance.wait.is_some()
                && chance.launch_epoch.is_some()
                && proposal.is_some()
                // A held draft can keep exploring after its first model result
                // marks it Finished. Wait for its execution to stop before
                // asking Policy to settle it without an authority outcome.
                && (!needs_model_result
                    || matches!(
                        branch.status,
                        BranchStatus::Blocked(
                            BlockedReason::ExtentReached
                                | BlockedReason::EffectGate
                                | BlockedReason::EffectWriteHeld
                        )
                    )
                    || (branch.status == BranchStatus::Finished && !branch.execution_state.turn_active))
                && !self.work_operations().any(|work| {
                    matches!(work,
                    ControlOperation::Launch(tool)
                    if tool.chance_id == chance.chance_id)
                })
        });
        (outcome.is_some() || held_proposal)
            && branch.is_decidable()
            && !branch
                .deferred_validation
                .as_ref()
                .is_some_and(|saved| self.validation_deferred(candidate, saved))
    }

    pub(crate) fn sibling_outputs<'a>(&'a self, candidate: &'a BranchRecord) -> impl Iterator<Item = &'a BranchRecord> {
        let chance = candidate.chance_id.as_ref()
            .filter(|id| candidate.predict_chance_id.as_ref() == Some(*id))
            .and_then(|id| self.chances.get(id));
        chance.into_iter().flat_map(|chance| &chance.branch_ids)
            .filter_map(|id| self.branches.get(id))
            .filter(|branch| branch.branch_id != candidate.branch_id
                && branch.role == BranchRole::Candidate
                && branch.chance_id == candidate.chance_id
                && branch.predict_chance_id == candidate.predict_chance_id)
    }

    pub(crate) fn candidate_model_fact(&self, candidate: &str) -> Option<&ActionFinishedFact> {
        let facts = &self.branches.get(candidate)?.action_facts;
        facts.values().filter(|fact| fact.action_kind == ActionKind::ModelInference)
            .min_by_key(|fact| (fact.timestamp_ms, fact.action_id.as_str()))
    }

    /// Promote only at the original wait point to avoid rolling back executed authority work.
    pub(crate) fn authority_advanced_past(&self, candidate: &BranchRecord) -> bool {
        let Some(chance) = candidate
            .chance_id
            .as_ref()
            .and_then(|id| self.chances.get(id))
        else {
            return true;
        };
        let Some(parent) = self.chance_parent(candidate) else {
            return true;
        };
        self.chances.values().any(|other| {
            other.parent_branch_id == parent
                && other.operation_id != chance.operation_id
                && other.wait.is_some()
                && other.speculation_kind != Some(ActionKind::ModelInference)
        })
    }

    pub(crate) fn acceptance_progress_compatible(&self, candidate: &BranchRecord) -> bool {
        let Some(chance) = candidate
            .chance_id
            .as_ref()
            .and_then(|id| self.chances.get(id))
        else {
            return false;
        };
        let Some(parent) = self.chance_parent(candidate) else { return false; };
        let origin_finished = self
            .branches
            .get(parent)
            .map(|branch| &branch.action_facts)
            .and_then(|facts| facts.get(&chance.operation_id));
        let cutoff = origin_finished
            .map(|origin| origin.timestamp_ms)
            .or_else(|| {
                // A speculative-first operation can be validated by Policy before
                // it starts. The original Agent call must still be held.
                if !matches!(chance.authority, AuthorityState::NotRequested | AuthorityState::Arrived) {
                    return None;
                }
                chance.wait.map(|wait| wait.requested_at)
            });
        let Some(cutoff) = cutoff else { return false };
        !self.authority_advanced_past(candidate)
            && !self
                .branches
                .get(parent)
                .map(|branch| &branch.active_actions)
                .is_some_and(|actions| actions.keys().any(|id| id != &chance.operation_id))
            && !self
                .branches
                .get(parent)
                .map(|branch| &branch.action_facts)
                .is_some_and(|facts| {
                    facts.values().any(|fact| {
                        fact.action_id != chance.operation_id && fact.timestamp_ms > cutoff
                    })
                })
    }

    pub(crate) fn chance_parent<'a>(&'a self, candidate: &'a BranchRecord) -> Option<&'a str> {
        let chance = self.chances.get(candidate.chance_id.as_ref()?)?;
        candidate.parent_branch_id.as_deref().or(Some(&chance.parent_branch_id))
    }

    pub(crate) fn parent_assumptions_compatible(
        &self,
        candidate: &BranchRecord,
        parent: &BranchRecord,
    ) -> bool {
        if self.authority_branch_id.as_deref() == Some(parent.branch_id.as_str()) {
            return parent.status.is_live_authority()
                && !self.ancestor_assumptions_unresolved(candidate);
        }
        if parent.role != BranchRole::Candidate
            || !parent.is_decidable()
            || self.branch_proposal(&parent.branch_id).is_none()
            || !self.active_branch_ids().contains(&parent.branch_id)
        {
            return false;
        }
        let unresolved = |assumption: &&Assumption| !self.assumption_confirmed(assumption);
        let inherited = candidate.assumption_set.iter().filter(|assumption| {
            Some(&assumption.chance_id) != candidate.chance_id.as_ref()
        }).filter(unresolved);
        inherited.clone().all(|assumption| parent.assumption_set.contains(assumption))
            && parent.assumption_set.iter().filter(unresolved).all(|assumption| inherited.clone().any(|item| item == assumption))
            && !parent.assumption_set.iter().any(|assumption| {
                self.chances.get(&assumption.chance_id).is_none_or(|chance| match &chance.stage {
                    ChanceStage::Accepted(id) => id != &assumption.proposal_id,
                    ChanceStage::Discarded(_) => true,
                    _ => false,
                })
            })
    }

    pub(crate) fn acceptance_target<'a>(&'a self, candidate: &'a BranchRecord) -> Option<&'a str> {
        if !self.can_promote_unclosed(candidate) {
            return None;
        }
        if candidate.yielded || candidate.reattached {
            let parent = self.chance_parent(candidate)?;
            // A yielded candidate may take over the live Authority as a whole.
            // Runtime replaces the Authority environment; it does not merge
            // the Authority's uncommitted state into the candidate.
            return (self.authority_branch_id.as_deref() == Some(parent)
                && self.branches.get(parent)?.status.is_live_authority()
                && !self.ancestor_assumptions_unresolved(candidate))
                .then_some(parent);
        }
        let chance = self.chances.get(candidate.chance_id.as_ref()?)?;
        if chance.stage.is_terminal() || chance.continuation_released_by_yield {
            return None;
        }
        let parent = self.branches.get(self.chance_parent(candidate)?)?;
        self.parent_assumptions_compatible(candidate, parent)
            .then_some(&parent.branch_id)
    }

    pub fn can_promote(&self, candidate: &str, compatible: bool) -> bool {
        self.can_accept(candidate, compatible, true)
    }

    pub(crate) fn can_promote_after_fork(&self, candidate: &BranchRecord) -> bool {
        candidate.chance_id.as_deref()
            .and_then(|id| self.deferred_fork_post_writes(id, &self.ignore_globs))
            .is_none_or(|(paths, complete)| {
                complete && (paths.is_empty() || (
                    !candidate.active_actions.values().any(|action| action.action_kind == ActionKind::ToolExecution)
                        && candidate.progress.io_disjoint_from(&paths, &self.ignore_globs)
                ))
            })
    }

    pub(crate) fn transfer_target<'a>(&'a self, candidate: &'a BranchRecord, partial: bool) -> Option<&'a str> {
        if !partial && !self.can_promote_after_fork(candidate) {
            return None;
        }
        if partial && (candidate.yielded || candidate.reattached) {
            let parent_id = self.chance_parent(candidate)?;
            let parent = self.branches.get(parent_id)?;
            // A yielded or reattached (adopted) branch can salvage/reuse into its active parent
            // (Authority or decidable candidate parent) using per-action freshness and conflict
            // checks even if unclosed ancestor writes disallow full Promote.
            return self.parent_assumptions_compatible(candidate, parent).then_some(parent_id);
        }
        let target = self.acceptance_target(candidate)?;
        (!partial && (candidate.yielded || candidate.reattached)
            || self.acceptance_progress_compatible(candidate)).then_some(target)
    }

    pub(super) fn cross_boundary_tool_reuse_due(&self, candidate: &BranchRecord) -> bool {
        let Some((model_action_id, calls)) = self.tool_reuse_boundary(candidate) else { return false };
        let Some(parent) = self.chance_parent(candidate) else { return false };
        let pending = self.pending_tool_reuse.get(parent);
        // The candidate's original model outcome remains visible after the tool gate
        // closes, but only an open gate can record that a candidate was evaluated.
        let unevaluated = match pending {
            Some(pending) => pending.parent_branch_id == parent
                && pending.model_action_id == model_action_id
                && !pending.evaluated_candidates.contains(&candidate.branch_id),
            None => self.lazy_tool_reuse_chance(parent).is_some_and(|chance| {
                chance.operation_id == model_action_id
                    && !chance.lazy_evaluated_candidates.contains(&candidate.branch_id)
            }),
        };
        unevaluated
            && !self.parent_is_in_flight(parent)
            && candidate.is_pending_candidate()
            && candidate.is_decidable()
            && candidate.yielded
            && calls.iter().any(|call| call["id"].as_str().is_some_and(|id| {
                pending.is_none_or(|pending| pending.model_action_id != model_action_id || !pending.claimed_targets.contains(id))
            }))
            && (candidate.action_facts.values().any(|fact| Self::reusable_tool_source(candidate, fact))
                || self.sibling_tool_sources(candidate).next().is_some())
    }

    pub(crate) fn lazy_tool_reuse_chance(&self, parent: &str) -> Option<&ChanceRecord> {
        self.chances.values().find(|chance| {
            chance.parent_branch_id == parent
                && chance.speculation_kind == Some(ActionKind::ToolExecution)
                && chance.authority == AuthorityState::NotRequested
                && self.chance_waiting_live(chance)
                && !chance.tool_calls.is_empty()
        })
    }

    pub(crate) fn tool_reuse_boundary(&self, candidate: &BranchRecord) -> Option<(&str, &[Value])> {
        if candidate.yielded
            && !self.task_finishing()
            && !candidate.status.is_discarded()
            && let Some(parent) = self.transfer_target(candidate, true)
        {
            if let Some(pending) = self.pending_tool_reuse.get(parent)
                && !pending.tool_calls.is_empty()
            {
                return Some((&pending.model_action_id, pending.tool_calls.as_slice()));
            }
            if let Some(chance) = self.lazy_tool_reuse_chance(parent) {
                return Some((&chance.operation_id, chance.tool_calls.as_slice()));
            }
        }
        let chance = self.chances.get(candidate.chance_id.as_ref()?)?;
        let _parent = self.transfer_target(candidate, true)?;
        if chance.speculation_kind == Some(ActionKind::ToolExecution)
            && chance.authority == AuthorityState::NotRequested
            && !self.task_finishing()
            && self.chance_waiting_live(chance)
        {
            return (!chance.tool_calls.is_empty()).then_some((&chance.operation_id, chance.tool_calls.as_slice()));
        }
        if chance.speculation_kind != Some(ActionKind::ModelInference)
            || chance.authority != AuthorityState::Arrived
        {
            return None;
        }
        Some((&chance.operation_id, chance.authority_outcome.as_ref()?["tool_calls"].as_array()?))
    }

    pub(crate) fn model_output_boundary(&self, candidate: &BranchRecord) -> Option<&str> {
        if candidate.yielded || candidate.reattached {
            return None;
        }
        let chance = self.chances.get(candidate.chance_id.as_ref()?)?;
        let parent = self.transfer_target(candidate, false)?;
        if chance.speculation_kind != Some(ActionKind::ModelInference)
            || chance.authority != AuthorityState::NotRequested
            || !self.chance_waiting_live(chance)
            || self.authority_branch_id.as_deref() != Some(parent)
        {
            return None;
        }
        Some(&chance.operation_id)
    }

    pub(crate) fn tool_reuse_target_available(
        &self,
        parent_branch_id: &str,
        model_action_id: &str,
        target_action_id: &str,
    ) -> bool {
        self.pending_tool_reuse.get(parent_branch_id).is_none_or(|pending| {
            pending.model_action_id != model_action_id || !pending.claimed_targets.contains(target_action_id)
        })
    }

    pub(super) fn reusable_tool_source(candidate: &BranchRecord, fact: &ActionFinishedFact) -> bool {
        fact.action_kind == ActionKind::ToolExecution
            && matches!(fact.status, ActionStatus::Succeeded | ActionStatus::Failed)
            && fact.result.is_some()
            && !candidate.reused_source_actions.contains(&fact.action_id)
            && !candidate.yielded_action_ids.contains(&fact.action_id)
    }

    fn ready_tool_sibling(&self, candidate: &BranchRecord, source: &BranchRecord) -> bool {
        source.is_pending_candidate() && source.is_decidable()
            && self.chance_parent(candidate).is_some_and(|parent| self.chance_parent(source) == Some(parent))
            && !matches!(source.execution_state.agent, AgentExecutionState::Released | AgentExecutionState::Failed)
    }

    fn unsafe_sibling_tool_sources(&self, source: &BranchRecord) -> BTreeSet<String> {
        source.chance_id.as_deref()
            .and_then(|id| self.deferred_fork_post_writes(id, &self.ignore_globs))
            .map(|(paths, complete)| source.progress.deferred_reuse(&paths, complete).0)
            .unwrap_or_default()
    }

    pub(crate) fn sibling_tool_sources<'a>(&'a self, candidate: &'a BranchRecord)
        -> impl Iterator<Item = (&'a str, &'a ActionFinishedFact)> {
        self.branches.values().filter(move |source| {
            source.branch_id != candidate.branch_id && self.ready_tool_sibling(candidate, source)
        }).flat_map(|source| {
            let unsafe_sources = self.unsafe_sibling_tool_sources(source);
            source.action_facts.values().filter(move |fact| {
                !unsafe_sources.contains(&fact.action_id) && Self::reusable_tool_source(source, fact)
            }).map(|fact| (source.branch_id.as_str(), fact))
        })
    }

    pub(crate) fn update_session_tool_cache(&mut self, branch_id: &str, action_id: &str) {
        let Some(branch) = self.branches.get(branch_id) else { return };
        let Some(fact) = branch.action_facts.get(action_id) else { return };
        if fact.action_kind != ActionKind::ToolExecution
            || !matches!(fact.status, ActionStatus::Succeeded | ActionStatus::Failed)
            || fact.evidence.as_ref().is_some_and(|evidence| evidence["reused_tool_result"] == true)
            || !matches!(branch.role, BranchRole::Authority | BranchRole::Candidate)
        { return; }
        let Some(result) = fact.result.as_ref() else { return };
        let read = branch.progress.action_read_entries().into_iter().find(|entry| entry.action_id == action_id);
        let reads_incomplete = read.as_ref().is_none_or(|read| read.truncated);
        let (read_paths, read_dirs) = read.map(|read| (read.paths, read.dir_listings)).unwrap_or_default();
        let workspace = self.workspace();
        let (paths, truncated) = workspace_writes(&workspace, fact, &self.ignore_globs);
        if truncated || !paths.is_empty() { return; }
        if branch.role == BranchRole::Candidate {
            let Some(authority) = self.authority_branch_id.as_ref().and_then(|id| self.branches.get(id)) else { return; };
            let conflicts = |other: &ActionFinishedFact| {
                let (paths, truncated) = workspace_writes(&workspace, other, &self.ignore_globs);
                truncated || (!paths.is_empty() && reads_incomplete)
                    || conflict::paths_overlap(&read_paths, &paths)
                    || conflict::dir_listings_overlap(&read_dirs, &paths)
            };
            // Candidate ancestors' writes can differ from Authority. Authority
            // writes completed before the outer fork are already in the snapshot.
            let mut child = branch;
            loop {
                if child.action_facts.values().any(|other| other.action_kind == ActionKind::ToolExecution
                    && (child.branch_id != branch_id || other.action_id != action_id) && conflicts(other))
                { return; }
                let Some(parent) = self.chance_parent(child).and_then(|id| self.branches.get(id)) else { return; };
                if parent.branch_id == authority.branch_id {
                    if authority.action_facts.values().any(|other| other.action_kind == ActionKind::ToolExecution
                        && child.env_fork_started_at_ms.is_none_or(|fork| other.timestamp_ms >= fork) && conflicts(other))
                    { return; }
                    break;
                }
                child = parent;
            }
        }
        let (output_text, preview_truncated) = crate::control_plane::extract_output_text_with_truncated(
            result.get("content").unwrap_or(&result["payload"]));
        let source_truncated = [result, &result["details"], &result["payload"]].iter()
            .any(|fields| fields["truncated"].as_bool() == Some(true));
        let truncated = source_truncated || preview_truncated;
        let entry = SessionReusableTool {
            started_at_ms: fact.started_at_ms,
            branch_id: branch_id.to_owned(), action_id: action_id.to_owned(),
            tool_name: result["tool_name"].as_str().unwrap_or_default().to_owned(),
            arguments: result["arguments"].clone(),
            exit_code: crate::control_plane::action_exit_code(result),
            is_error: result["is_error"].as_bool().unwrap_or(fact.status == ActionStatus::Failed),
            output_text, source_truncated, preview_truncated, truncated, action_reads: fact.evidence.as_ref()
                .and_then(|e| e.get("action_reads")).cloned().unwrap_or(Value::Null),
            read_paths, read_dirs, reads_incomplete,
        };
        self.session_reusable_tools.retain(|old| !(old.branch_id == entry.branch_id && old.action_id == entry.action_id));
        if self.session_reusable_tools.len() == 128 { self.session_reusable_tools.pop_front(); }
        self.session_reusable_tools.push_back(entry);
        let tool = self.session_reusable_tools.back().unwrap();
        self.pending_records.push(json!({"message":"session_tool_cached", "branch_id":branch_id,
            "action_id":action_id, "tool_name":tool.tool_name, "pool_size":self.session_reusable_tools.len()}));
    }

    pub(crate) fn invalidate_session_tool_cache(&mut self, branch_id: &str, action_id: &str) {
        let Some(branch) = self.branches.get(branch_id) else { return };
        if self.authority_branch_id.as_deref() != Some(branch_id) { return; }
        let fact = branch.action_facts.get(action_id);
        if fact.is_some_and(|fact| fact.action_kind == ActionKind::ToolExecution
            && matches!(fact.status, ActionStatus::Succeeded | ActionStatus::Failed)
            && fact.evidence.as_ref().is_some_and(|evidence| evidence["workspace_unchanged"] == true))
        {
            self.pending_records.push(json!({"message":"session_tool_cache_preserved", "branch_id":branch_id,
                "action_id":action_id, "pool_size":self.session_reusable_tools.len()}));
            return;
        }
        let (paths, truncated) = fact
            .map_or_else(|| (BTreeSet::new(), true), |fact| workspace_writes(&self.workspace(), fact, &self.ignore_globs));
        self.session_reusable_tools.retain(|tool| !tool.conflicts_with(&paths, truncated));
    }

    pub(super) fn invalidate_session_tool_cache_on_promote(&mut self, branch_id: &str) {
        let workspace = self.workspace();
        let (mut paths, mut truncated) = (BTreeSet::new(), false);
        for fact in self.branches[branch_id].action_facts.values().filter(|fact| fact.action_kind == ActionKind::ToolExecution) {
            let (writes, incomplete) = workspace_writes(&workspace, fact, &self.ignore_globs);
            paths.extend(writes);
            truncated |= incomplete;
        }
        self.session_reusable_tools.retain(|tool| !tool.conflicts_with(&paths, truncated));
    }

    pub(super) fn tool_source_pinned(&self, branch: &str) -> bool {
        self.pending_acceptance.as_ref().is_some_and(|pending| pending.reuse_source_branches.contains(branch))
    }

    pub(crate) fn valid_tool_reuse(&self, candidate: &BranchRecord, mappings: &[ToolReuse]) -> bool {
        let Some((model_action_id, calls)) = self.tool_reuse_boundary(candidate) else { return false };
        let Some(parent) = self.chance_parent(candidate) else { return false };
        let parent_is_authority = self.authority_branch_id.as_deref() == Some(parent);
        let mut targets = BTreeSet::new();
        !mappings.is_empty() && mappings.iter().all(|mapping| {
            !mapping.target_action_id.trim().is_empty()
                && targets.insert(&mapping.target_action_id)
                && mapping.arguments.is_some() == mapping.output_position.is_some()
                && mapping.model_action_id.as_deref().is_none_or(|id| id == model_action_id)
                && self.tool_reuse_target_available(parent, model_action_id, &mapping.target_action_id)
                && mapping.valid_sources(&candidate.branch_id)
                && mapping.source_ids(&candidate.branch_id).all(|(branch, action)| {
                    let pooled = parent_is_authority
                        && self.session_reusable_tools.iter().any(|tool| tool.branch_id == branch && tool.action_id == *action);
                    pooled || self.branches.get(branch).is_some_and(|source| {
                        (branch == candidate.branch_id || self.ready_tool_sibling(candidate, source)
                            || (source.status.is_discarded()
                                && !matches!(source.execution_state.agent, AgentExecutionState::Released | AgentExecutionState::Failed)
                                && self.pending_acceptance.as_ref().is_some_and(|pending| {
                                    pending.branch_id == candidate.branch_id && pending.reuse_source_branches.contains(branch)
                                }))) && (branch == candidate.branch_id || !self.unsafe_sibling_tool_sources(source).contains(action))
                            && source.action_facts.get(action).is_some_and(|fact| Self::reusable_tool_source(source, fact))
                    })
                })
                && calls.iter().filter(|call| call["id"] == mapping.target_action_id).count() == 1
        })
    }

    pub(crate) fn pending_partial_acceptance(&self, candidate: &str) -> bool {
        self.pending_acceptance.as_ref().filter(|pending| pending.branch_id == candidate)
            .and_then(PendingAcceptance::request)
            .is_some_and(|request| matches!(request.kind, AcceptanceKind::Part(_)))
    }

    pub(super) fn acceptance_busy(&self) -> bool {
        self.pending_acceptance.is_some()
            || self.work_operations().any(|work| matches!(work, ControlOperation::ResumeAcceptance(_)))
            || self.pending_commands.values().any(|command| command.operation == CommandOperation::CancelAcceptance)
            || self.branches.values().any(|branch| branch.status == BranchStatus::Promoting)
    }

    pub(super) fn can_accept(&self, candidate: &str, compatible: bool, full: bool) -> bool {
        compatible
            && !self.acceptance_busy()
            && self.branch_proposal(candidate).is_some()
            && self.branches.get(candidate).is_some_and(|branch| {
                branch.role == BranchRole::Candidate
                    && branch.is_decidable()
                    && self.transfer_target(branch, !full).is_some()
            })
    }

    pub fn evictable_branches(&self) -> Vec<String> {
        self.branches
            .values()
            .filter(|branch| {
                !self.work_operations()
                    .any(|work| work.references(&branch.branch_id))
            })
            .filter(|branch| {
                branch.branch_id != self.authority_branch_id.as_deref().unwrap_or_default()
                    && branch.cleanup_state == CleanupState::Done
                    && !self
                        .pending_commands
                        .values()
                        .any(|command| command.branch_id == branch.branch_id)
                    && !self.branches.values().any(|child| {
                        child.parent_branch_id.as_deref() == Some(branch.branch_id.as_str())
                    })
            })
            .map(|branch| branch.branch_id.clone())
            .collect()
    }

    pub(crate) fn candidate_summary(&self, branch: &BranchRecord) -> Value {
        let proposal = self.branch_proposal(&branch.branch_id);
        let mut counts = BTreeMap::new();
        for fact in branch.action_facts.values() {
            if fact.action_kind == ActionKind::ToolExecution
                && matches!(fact.status, ActionStatus::Succeeded | ActionStatus::Failed)
                && let Some(name) = fact.result.as_ref().and_then(|v| v["tool_name"].as_str())
            {
                *counts.entry(name).or_insert(0) += 1;
            }
        }
        let (status, blocked_reason) = branch.status.status_fields();
        json!({"branch_id": branch.branch_id, "status": status, "blocked_reason": blocked_reason,
            "active": branch.status.is_live_candidate(), "yielded": branch.yielded,
            "base_chance_id": proposal.and_then(|p| p.base_chance_id.as_deref()),
            "proposal_provenance": proposal.and_then(|p| p.provenance.as_ref()),
            "tool_counts": counts})
    }

    /// 取出终止 Branch 后，调用方须立即将其移交 Ledger。
    pub fn take_archivable_branch(&mut self, branch_id: &str) -> io::Result<BranchRecord> {
        if !self.evictable_branches().iter().any(|id| id == branch_id) {
            return Err(invalid_input("branch is not safe to archive"));
        }
        if self.branches.get(branch_id).is_some_and(|branch| branch.chance_id.is_some()) {
            self.task_branches.push(self.candidate_summary(&self.branches[branch_id]));
        }
        self.transcripts.remove(branch_id);
        self.branches
            .remove(branch_id)
            .ok_or_else(|| invalid_input("branch does not exist"))
    }

    pub fn discard_candidate(
        &mut self,
        branch_id: &str,
        why: DiscardedReason,
        reason: &str,
    ) -> io::Result<Vec<AgentCommand>> {
        self.discard_candidate_subtree(branch_id, why, reason, false)
    }

    pub(super) fn discard_candidate_subtree(
        &mut self,
        branch_id: &str,
        why: DiscardedReason,
        reason: &str,
        after_acceptance: bool,
    ) -> io::Result<Vec<AgentCommand>> {
        let candidate = self
            .branches
            .get(branch_id)
            .ok_or_else(|| invalid_input("candidate branch does not exist"))?;
        if candidate.role != BranchRole::Candidate
            || !(candidate.status.is_live_candidate()
                || (after_acceptance && candidate.status == BranchStatus::Promoting))
        {
            return Err(invalid_input("branch is not a live candidate"));
        }
        let mut ids = BTreeSet::from([branch_id.to_string()]);
        loop {
            let before = ids.len();
            for branch in self.branches.values() {
                if branch
                    .parent_branch_id
                    .as_ref()
                    .is_some_and(|parent| ids.contains(parent))
                {
                    ids.insert(branch.branch_id.clone());
                }
            }
            if before == ids.len() {
                break;
            }
        }
        self.pending_establishments
            .retain(|cmd| !ids.contains(cmd.branch_id()));
        let mut commands = Vec::new();
        let mut chance_ids = BTreeSet::new();
        for id in ids {
            self.pending_tool_reuse.remove(&id);
            let status = self.branch(&id)?.status;
            if status.is_live_candidate()
                || (after_acceptance && status == BranchStatus::Promoting)
            {
                self.change_status(&id, BranchStatus::Discarded, reason)?;
                self.branches.get_mut(&id).unwrap().deferred_validation = None;
                if !self.tool_source_pinned(&id) {
                    commands.push(self.make_discard_command(&id)?);
                }
                chance_ids.extend(self.branch(&id)?.chance_id.clone());
            }
        }
        for chance_id in chance_ids {
            self.settle_discarded_chance(&chance_id, why, reason)?;
        }
        Ok(commands)
    }
}
