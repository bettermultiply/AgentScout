
use super::*;
use serde_json::json;
use std::path::Path;

fn workspace_relative(path: &Path) -> bool {
    path.to_str().is_some_and(|path| {
        !path.contains('\0') && path.split('/').all(|component| !matches!(component, "" | "." | ".."))
    })
}

fn pytest_call(call: &Value) -> bool {
    if call["name"] != "bash" {
        return false;
    }
    let Some(command) = call["arguments"]["command"].as_str() else { return false };
    // Only literal invocations. Shell setup, expansion and pipelines have their own effects.
    if !command.bytes().all(|byte| byte.is_ascii_alphanumeric() || b" \t_./-:=,".contains(&byte)) {
        return false;
    }
    let mut words = command.split_ascii_whitespace();
    let Some(program) = words.next().and_then(|program| program.rsplit('/').next()) else { return false };
    let python = program.strip_prefix("python").is_some_and(|version| {
        version.is_empty() || version.starts_with('3') && version.bytes().all(|byte| byte.is_ascii_digit() || byte == b'.')
    });
    let pytest = program == "pytest" || python && words.next() == Some("-m") && words.next() == Some("pytest");
    pytest && words.any(|word| !word.starts_with('-') && word.split("::").next().is_some_and(|path| path.ends_with(".py")))
}

impl SpeculativeTree {
    pub fn start_candidate(
        &mut self,
        chance_id: &str,
        prediction: Value,
    ) -> io::Result<AgentCommand> {
        self.create_candidate(chance_id, &json!({"payload": prediction}))
    }

    pub(crate) fn create_candidate(
        &mut self,
        chance_id: &str,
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
        let parent_assumptions = self.branch(parent)?.assumption_set.clone();
        let parent_status = self.branch(parent)?.status;
        if !parent_status.is_live_authority() && !parent_status.is_live_candidate() {
            return Err(invalid_input("parent branch cannot create a candidate"));
        }
        let proposal_id = format!("proposal-{branch_id}");
        self.insert_branch(
            &branch_id,
            Some(parent.to_string()),
            BranchRole::Candidate,
            BranchStatus::Created,
            Some(chance_id.to_string()),
            (chance.speculation_kind, chance.speculation_started_at_ms),
        )?;
        if let Some(history) = self.transcripts.get(parent).cloned() {
            self.transcripts.insert(branch_id.clone(), history);
        }
        let model_options = ["model", "thinking", "candidate_guidance", "max_candidate_model_steps"]
            .into_iter()
            .filter_map(|key| proposal.get(key).map(|value| (key.into(), value.clone())))
            .collect::<serde_json::Map<_, _>>();
        let proposal = ProposalRecord {
            proposal_id: proposal_id.clone(),
            payload: proposal.get("payload").cloned(),
            provenance: proposal.get("provenance").cloned(),
            model_options: if model_options.is_empty() { Value::Null } else { Value::Object(model_options) },
            yield_only: proposal["yield_only"] == true,
            workspace_base: if proposal["workspace_base"] == "initial" {
                crate::protocol::contract::WorkspaceBase::Initial
            } else {
                crate::protocol::contract::WorkspaceBase::Parent
            },
        };
        let prediction = proposal.payload.clone().unwrap_or(Value::Null);
        let yield_only = proposal.yield_only;
        let chance_record = self.chance_mut(chance_id)?;
        chance_record.proposals.push(proposal.clone());
        chance_record.branch_ids.push(branch_id.clone());
        self.pending_observations.push(
            crate::control_plane::observation::ObservationContent::ProposalAdded {
                chance_id: chance_id.into(),
                proposal,
            },
        );
        let branch = self.branch_mut(&branch_id)?;
        branch.yield_only = yield_only;
        branch.execution_position = ExecutionPosition {
            sequence,
            operation_id: Some(chance.operation_id.clone()),
            transcript_index,
        };
        branch.assumption_set = parent_assumptions;
        branch.assumption_set.push(Assumption {
            chance_id: chance_id.to_string(),
            proposal_id,
        });
        branch.pending_operations.push(PendingOperation {
            operation_id: chance.operation_id.clone(),
            branch_id: branch_id.clone(),
            kind: OperationKind::StartCandidate,
            status: OperationStatus::Planned,
            requested_at: None,
            deadline_at: None,
        });
        branch.execution_state.agent = AgentExecutionState::StartRequested;
        self.mark_operation_requested(
            &branch_id,
            &chance.operation_id,
            OperationKind::StartCandidate,
        )?;
        self.branch_mut(&branch_id)?.execution_state.turn_active = true;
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
            parent_branch_id: parent.clone(),
            operation_id: chance.operation_id.clone(),
            tool_name: chance.tool_name.clone(),
            workspace: self.workspace(),
            prediction,
            yield_only: proposal.yield_only,
            workspace_base: proposal.workspace_base,
            proposal_provenance: proposal.provenance.clone(),
            speculation_kind: chance.speculation_kind,
            model_options: proposal.model_options.clone(),
            checkpoint: chance.checkpoint.clone(),
            command_id: format!("start-{branch_id}"),
            generation: branch.generation,
            history: self.transcripts.get(parent).cloned().unwrap_or_default(),
        })
    }

    pub fn pending_candidates(&self) -> Vec<String> {
        self.branches
            .values()
            .filter(|branch| {
                branch.role == BranchRole::Candidate
                    && branch.status.is_live_candidate()
                    && branch.chance_id.is_some()
            })
            .map(|branch| branch.branch_id.clone())
            .collect()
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
        if !self.pending_candidates().iter().any(|id| id == candidate)
            || self.pending_acceptance.is_some()
            || self.pending_work.values().any(|work| matches!(work, ControlOperation::ResumeAcceptance(_)))
            || self
                .pending_commands
                .values()
                .any(|command| command.operation == CommandOperation::CancelAcceptance)
            || self
                .branches
                .values()
                .any(|branch| branch.status == BranchStatus::Promoting)
        {
            return false;
        }
        if branch.yield_only {
            return (branch.status.is_decidable() || branch.status == BranchStatus::Blocked(BlockedReason::Rebalanced))
                && (self.task_finishing || self.chance_parent(branch).is_some_and(|parent| {
                        self.model_inference_boundary.as_ref().is_some_and(|(owner, _, _)| owner == parent)
                            || self.authority_branch_id.as_deref() == Some(parent)
                                && self.chances.values().any(|chance| {
                                    chance.parent_branch_id == parent
                                        && chance.speculation_kind == Some(ActionKind::ModelInference)
                                        && chance.authority == AuthorityState::NotRequested
                                        && self.chance_waiting_live(chance)
                                })
                    }))
                && self.yield_pending(candidate);
        }
        if self.branch_proposal(candidate).is_some_and(|proposal| proposal.payload.is_none())
            && self.candidate_model_fact(candidate).is_none()
        {
            return false;
        }
        let chance = self
            .chances
            .get(branch.chance_id.as_ref().unwrap());
        let held_proposal = chance.is_some_and(|chance| {
            chance.authority == AuthorityState::NotRequested
                && chance.launch_epoch.is_some()
                && self.branch_proposal(candidate).is_some()
                && !self.pending_work.values().any(|work| {
                    matches!(work,
                    ControlOperation::Launch(tool)
                    if tool.chance_id == chance.chance_id)
                })
        });
        (self.candidate_outcome(candidate).is_some() || held_proposal)
            && branch.status.is_decidable()
            && !self.deferred_validations.get(candidate)
                .is_some_and(|saved| saved == &self.validation_snapshot(candidate))
    }

    pub(crate) fn candidate_model_fact(&self, candidate: &str) -> Option<&ActionFinishedFact> {
        let branch = self.branches.get(candidate)?;
        let chance = self.chances.get(branch.chance_id.as_ref()?)?;
        let facts = self.action_facts.get(candidate)?;
        let is_model = |fact: &&ActionFinishedFact| fact.action_kind == ActionKind::ModelInference;
        facts.get(&chance.operation_id).filter(is_model).or_else(|| {
            facts.values().filter(is_model).min_by_key(|fact| (fact.timestamp_ms, fact.action_id.as_str()))
        })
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
        let Some(authority) = self.branches.get(&chance.parent_branch_id) else {
            return true;
        };
        authority.pending_operations.iter().any(|operation| {
            operation.kind == OperationKind::Tool
                && operation.status == OperationStatus::Requested
                && operation.operation_id != chance.operation_id
                && self
                    .active_actions
                    .get(&authority.branch_id)
                    .and_then(|actions| actions.get(&operation.operation_id))
                    .is_none_or(|action| action.action_kind == ActionKind::ToolExecution)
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
        let parent = &chance.parent_branch_id;
        let origin_finished = self
            .action_facts
            .get(parent)
            .and_then(|facts| facts.get(&chance.operation_id));
        let cutoff = origin_finished
            .map(|origin| origin.timestamp_ms)
            .or_else(|| {
                // A speculative-first operation can be validated by Policy before
                // it starts. The original Agent call must still be held.
                if chance.authority != AuthorityState::NotRequested {
                    return None;
                }
                self.branches
                    .get(parent)?
                    .pending_operations
                    .iter()
                    .find(|operation| {
                        operation.operation_id == chance.operation_id
                            && operation.status == OperationStatus::Requested
                    })?
                    .requested_at
            });
        let Some(cutoff) = cutoff else { return false };
        !self.authority_advanced_past(candidate)
            && !self
                .active_actions
                .get(parent)
                .is_some_and(|actions| actions.keys().any(|id| id != &chance.operation_id))
            && !self.action_facts.get(parent).is_some_and(|facts| {
                facts
                    .values()
                    .any(|fact| fact.action_id != chance.operation_id && fact.timestamp_ms > cutoff)
            })
    }

    pub(crate) fn chance_parent(&self, candidate: &BranchRecord) -> Option<&str> {
        let chance = self.chances.get(candidate.chance_id.as_ref()?)?;
        Some(&chance.parent_branch_id)
    }

    pub(crate) fn acceptance_target(&self, candidate: &BranchRecord) -> Option<&str> {
        if candidate.yield_only {
            return None;
        }
        let chance = self.chances.get(candidate.chance_id.as_ref()?)?;
        if chance.stage.is_terminal() || chance.continuation_released_by_yield {
            return None;
        }
        let parent = self.branches.get(&chance.parent_branch_id)?;
        if self.authority_branch_id.as_ref() == Some(&parent.branch_id) {
            return (parent.status.is_live_authority()
                && !self.ancestor_assumptions_unresolved(candidate))
                .then_some(&parent.branch_id);
        }

        if parent.role != BranchRole::Candidate
            || !parent.status.is_decidable()
            || self.branch_proposal(&parent.branch_id).is_none()
            || !self.active_branch_ids().contains(&parent.branch_id)
        {
            return None;
        }
        let unresolved = |assumption: &&Assumption| !self.assumption_confirmed(assumption);
        let inherited = candidate.assumption_set.iter().filter(|assumption| {
            Some(&assumption.chance_id) != candidate.chance_id.as_ref()
        }).filter(unresolved);
        if !inherited.clone().all(|assumption| parent.assumption_set.contains(assumption))
            || !parent.assumption_set.iter().filter(unresolved).all(|assumption| inherited.clone().any(|item| item == assumption))
            || parent.assumption_set.iter().any(|assumption| {
                self.chances.get(&assumption.chance_id).is_none_or(|chance| match &chance.stage {
                    ChanceStage::Accepted(id) => id != &assumption.proposal_id,
                    ChanceStage::Discarded(_) => true,
                    _ => false,
                })
            })
        {
            return None;
        }
        Some(&parent.branch_id)
    }

    pub fn can_promote(&self, candidate: &str, compatible: bool) -> bool {
        self.can_accept(candidate, compatible, None)
    }

    pub(crate) fn transfer_target(&self, candidate: &BranchRecord, partial: bool) -> Option<&str> {
        if partial && candidate.yield_only {
            let parent = self.chance_parent(candidate)?;
            // A retired branch can salvage into its original Authority using conflict checks.
            return (self.authority_branch_id.as_deref() == Some(parent)
                && self.branches.get(parent)?.status.is_live_authority()
                && !self.ancestor_assumptions_unresolved(candidate)).then_some(parent);
        }
        self.acceptance_target(candidate).filter(|_| self.acceptance_progress_compatible(candidate))
    }

    /// Check exact call pairing again after both sessions have been parked.
    pub(crate) fn reusable_tool_result(&self, candidate: &BranchRecord) -> Option<Value> {
        let chance = self.chances.get(candidate.chance_id.as_ref()?)?;
        let parent = self.transfer_target(candidate, false)?;
        if chance.speculation_kind != Some(ActionKind::ModelInference)
            || chance.authority != AuthorityState::Arrived
            || self.authority_branch_id.as_deref() != Some(parent)
        {
            return None;
        }
        let proposal = self.branch_proposal(&candidate.branch_id)?;
        let [prediction] = proposal.payload.as_ref()?["tool_calls"].as_array()?.as_slice() else {
            return None;
        };
        let args = prediction["arguments"].as_object()?;
        let single_scope = pytest_call(prediction);
        let write_path = if single_scope {
            let start = chance.speculation_started_at_ms?;
            if candidate.environment_id.as_ref()? == self.branches.get(parent)?.environment_id.as_ref()?
                || self.active_actions.get(parent).is_some_and(|actions| actions.values().any(|action| action.action_kind == ActionKind::ToolExecution))
                || self.action_facts.get(parent).is_some_and(|facts| facts.values().any(|fact| {
                    fact.action_kind == ActionKind::ToolExecution && fact.timestamp_ms >= start
                        && fact.result.as_ref().is_none_or(|result| result["tool_name"] != "read")
                }))
            {
                return None;
            }
            None
        } else {
            let path = Path::new(args.get("path")?.as_str()?);
            if prediction["name"] != "write" || args.len() != 2
                || !args.get("content")?.is_string() || !workspace_relative(path)
            {
                return None;
            }
            Some(path)
        };
        let outcome = self.candidate_outcome(&candidate.branch_id)?;
        let calls = outcome["tool_calls"].as_array()?;
        if single_scope && (calls.len() != 2 || calls[0]["arguments"] != prediction["arguments"]
            || !pytest_call(&calls[1]) || calls[1]["arguments"] == prediction["arguments"])
        {
            return None;
        }
        let mut ids = std::collections::BTreeSet::new();
        let mut target = None;
        for call in calls {
            let id = call["id"].as_str().filter(|id| !id.is_empty())?;
            if !ids.insert(id) {
                return None;
            }
            if call["name"] == prediction["name"] && call["arguments"] == prediction["arguments"] && target.is_none() {
                target = Some(id);
                continue;
            }
            if let Some(path) = write_path {
                let other = Path::new(call["arguments"]["path"].as_str()?);
                if call["name"] != "read" || !workspace_relative(other)
                    || path.starts_with(other) || other.starts_with(path)
                {
                    return None;
                }
            }
        }
        let target = target.filter(|_| calls.len() > 1)?;
        if self.branches.values().any(|branch| self.chance_parent(branch) == Some(&candidate.branch_id)) {
            return None;
        }
        let mut finished = self.action_facts.get(&candidate.branch_id).into_iter()
            .flat_map(|facts| facts.values())
            .filter(|fact| fact.action_kind == ActionKind::ToolExecution);
        let mut active = self.active_actions.get(&candidate.branch_id).into_iter()
            .flat_map(|actions| actions.values())
            .filter(|action| action.action_kind == ActionKind::ToolExecution);
        match (finished.next(), active.next()) {
            (Some(fact), None) if finished.next().is_none() => {
                let result = fact.result.as_ref()?;
                let is_error = match fact.status {
                    ActionStatus::Succeeded if result["is_error"] == false => false,
                    ActionStatus::Failed if single_scope && result["is_error"] == true => true,
                    _ => return None,
                };
                if single_scope && result["details"]["exitCode"].as_i64() != Some(i64::from(is_error)) {
                    return None;
                }
                (result["tool_name"] == prediction["name"] && result["arguments"] == prediction["arguments"]).then(|| {
                    let mut mapping = json!({
                        "source_action_id": fact.action_id,
                        "target_action_id": target,
                        "model_action_id": chance.operation_id,
                    });
                    if single_scope {
                        mapping["single_scope"] = json!(true);
                        mapping["is_error"] = json!(is_error);
                    }
                    mapping
                })
            }
            (None, Some(action)) if active.next().is_none()
                && action.started_at_ms.is_some()
                && prediction["name"] == action.name
                && action.arguments.as_ref() == Some(&prediction["arguments"]) =>
            {
                Some(json!({"running": true}))
            }
            _ => None,
        }
    }

    pub(crate) fn pending_partial_acceptance(&self, candidate: &str) -> bool {
        self.pending_acceptance.as_ref().is_some_and(|(id, record)| id == candidate && record["full"] == false)
    }

    pub(super) fn can_accept(&self, candidate: &str, compatible: bool, transfer: Option<bool>) -> bool {
        compatible
            && self.pending_acceptance.is_none()
            && !self.pending_work.values().any(|work| matches!(work, ControlOperation::ResumeAcceptance(_)))
            && !self.pending_commands.values().any(|command| command.operation == CommandOperation::CancelAcceptance)
            && self.branch_proposal(candidate).is_some()
            && self.branches.get(candidate).is_some_and(|branch| {
                branch.role == BranchRole::Candidate
                    && branch.status.is_decidable()
                    && match transfer {
                        Some(full) => self.transfer_target(branch, !full).is_some(),
                        None => !self.authority_advanced_past(branch)
                            && self.acceptance_target(branch).is_some_and(|parent| Some(parent) == self.authority_branch_id.as_deref()),
                    }
            })
            && !self
                .branches
                .values()
                .any(|branch| branch.status == BranchStatus::Promoting)
    }

    pub fn evictable_branches(&self) -> Vec<String> {
        self.branches
            .values()
            .filter(|branch| {
                !self
                    .pending_work
                    .values()
                    .any(|work| work.references(&branch.branch_id))
            })
            .filter(|branch| {
                branch.branch_id != self.authority_branch_id.as_deref().unwrap_or_default()
                    && matches!(branch.status, BranchStatus::Cleaned)
                    && (branch.environment_id.is_none()
                        || branch.execution_state.runtime == RuntimeExecutionState::Cleaned)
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
        for fact in self.action_facts.get(&branch.branch_id).into_iter().flatten().map(|(_, fact)| fact) {
            if fact.action_kind == ActionKind::ToolExecution
                && matches!(fact.status, ActionStatus::Succeeded | ActionStatus::Failed)
                && let Some(name) = fact.result.as_ref().and_then(|v| v["tool_name"].as_str())
            {
                *counts.entry(name).or_insert(0) += 1;
            }
        }
        json!({"branch_id": branch.branch_id, "status": branch.status,
            "active": branch.status.is_live_candidate(), "yield_only": branch.yield_only,
            "workspace_base": proposal.map(|p| p.workspace_base),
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
        self.policy_record_revisions.remove(branch_id);
        self.policy_revisions.remove(branch_id);
        self.active_actions.remove(branch_id);
        self.action_facts.remove(branch_id);
        self.speculations.remove(branch_id);
        self.extent_disposals.remove(branch_id);
        self.deferred_validations.remove(branch_id);
        self.model_usage.remove(branch_id);
        self.tool_finished_at_ms.remove(branch_id);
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
        let mut commands = Vec::new();
        let mut chance_ids = BTreeSet::new();
        for id in ids {
            let status = self.branch(&id)?.status;
            if status.is_live_candidate()
                || (after_acceptance && id == branch_id && status == BranchStatus::Promoting)
            {
                self.change_status(&id, BranchStatus::Discarding, reason)?;
                self.deferred_validations.remove(&id);
                commands.push(self.make_discard_command(&id)?);
                chance_ids.extend(self.branch(&id)?.chance_id.clone());
            }
        }
        for chance_id in chance_ids {
            self.settle_discarded_chance(&chance_id, why, reason)?;
        }
        Ok(commands)
    }

    /// Accept a candidate: request the authority switch. The Chance becomes
    /// `Accepted` only when the Agent confirms the promotion.
    #[cfg(test)]
    pub fn accept_candidate(&mut self, branch_id: &str) -> io::Result<Vec<AgentCommand>> {
        let candidate = self
            .branches
            .get(branch_id)
            .ok_or_else(|| invalid_input("candidate branch does not exist"))?
            .clone();
        if candidate.yield_only || candidate.role != BranchRole::Candidate || !candidate.status.is_decidable() {
            return Err(invalid_input("branch is not a decidable candidate"));
        }
        if self.ancestor_assumptions_unresolved(&candidate) {
            return Err(invalid_input(
                "candidate has unconfirmed ancestor proposals",
            ));
        }
        let old_authority = self
            .authority_branch_id
            .clone()
            .ok_or_else(|| invalid_input("tree has no authority branch"))?;
        if candidate.parent_branch_id.as_deref() != Some(&old_authority) {
            return Err(invalid_input(
                "candidate is not a child of current authority",
            ));
        }
        if self
            .branches
            .values()
            .any(|branch| branch.status == BranchStatus::Promoting)
        {
            return Err(invalid_input("a promotion is already in progress"));
        }
        if !self.branch(&old_authority)?.status.is_live_authority() {
            return Err(invalid_input("current authority is not live"));
        }
        self.change_status(
            branch_id,
            BranchStatus::Promoting,
            "Candidate accepted; promotion requested",
        )?;
        Ok(vec![self.make_promote_command(branch_id, None, false)?])
    }
}
