
use super::*;
use crate::control_plane::observation::ObservationContent;
use serde_json::json;

impl SpeculativeTree {
    pub fn chance(&self, chance_id: &str) -> io::Result<&ChanceRecord> {
        self.chances
            .get(chance_id)
            .ok_or_else(|| invalid_input("chance does not exist"))
    }

    pub(crate) fn chance_mut(&mut self, chance_id: &str) -> io::Result<&mut ChanceRecord> {
        let chance = self.chances.get_mut(chance_id)
            .ok_or_else(|| invalid_input("chance does not exist"))?;
        advance_version(&mut chance.version);
        Ok(chance)
    }

    pub(super) fn set_launch_epoch(&mut self, id: &str, epoch: Option<u64>) -> io::Result<()> {
        self.chances.get_mut(id).ok_or_else(|| invalid_input("chance does not exist"))?
            .launch_epoch = epoch;
        Ok(())
    }

    pub fn admit_chance(
        &mut self,
        parent: &str,
        operation_id: &str,
        tool_name: &str,
        rule_name: Option<String>,
        arguments: Value,
        checkpoint: Option<Value>,
        speculation_started_at_ms: Option<u64>,
    ) -> io::Result<String> {
        let parent_chance_id = self.branch_mut(parent)?.chance_id.clone();
        let speculation_kind = self
            .branches
            .get(parent)
            .map(|branch| &branch.active_actions)
            .and_then(|actions| actions.get(operation_id))
            .map(|action| action.action_kind);
        let chance_id = if let Some(scope) = self.reopened_execution_scope() {
            format!("chance-{scope}-{}", self.next_chance)
        } else {
            format!("chance-{}", self.next_chance)
        };
        self.next_chance = self
            .next_chance
            .checked_add(1)
            .ok_or_else(|| invalid_input("chance counter exhausted"))?;
        let requested_at = now_ms();
        self.chances.insert(
            chance_id.clone(),
            ChanceRecord {
                version: 0,
                chance_id: chance_id.clone(),
                rule_name: rule_name.clone(),
                parent_branch_id: parent.to_string(),
                parent_chance_id: parent_chance_id.clone(),
                operation_id: operation_id.to_string(),
                tool_name: tool_name.to_string(),
                arguments: arguments.clone(),
                tool_calls: if speculation_kind == Some(ActionKind::ToolExecution) {
                    vec![json!({"id": operation_id, "name": tool_name, "arguments": arguments.clone()})]
                } else {
                    Vec::new()
                },
                checkpoint,
                stage: ChanceStage::Pending,
                authority: AuthorityState::NotRequested,
                proposals: Vec::new(),
                branch_ids: Vec::new(),
                authority_outcome: None,
                authority_evidence: None,
                speculation_started_at_ms,
                validation_id: None,
                speculation_kind,
                tool_continuation_pending: false,
                continuation_released_by_yield: false,
                launch_epoch: None,
                base_mark_id: None,
                deferred_fork_env_id: None,
                deferred_forked: false,
                wait: Some(ChanceWait { requested_at }),
                lazy_evaluated_candidates: BTreeSet::new(),
                timing: ChanceTiming::admitted(std::time::Instant::now()),
            },
        );
        self.epoch += 1;
        self.observe(ObservationContent::ChanceCreated {
                chance_id: chance_id.clone(),
                rule_name,
                parent_branch_id: parent.to_string(),
                parent_chance_id,
                operation_id: operation_id.to_string(),
                tool_name: tool_name.to_string(),
                stage: ChanceStage::Pending,
                authority_state: AuthorityState::NotRequested,
                speculation_started_at_ms,
            });
        if self.authority_branch_id.as_deref() == Some(parent) {
            self.reattach_yielded_candidates(parent, &chance_id)?;
        }
        Ok(chance_id)
    }

    fn proposal_for_reattach(
        &self,
        branch_id: &str,
        next: &str,
        allow_tool_to_model: bool,
    ) -> Option<ProposalRecord> {
        let branch = self.branches.get(branch_id)?;
        let old = self.chances.get(branch.chance_id.as_deref()?)?;
        let next = self.chances.get(next)?;
        let compatible_kind = match (old.speculation_kind, next.speculation_kind) {
            (Some(old_kind), Some(next_kind)) if old_kind != next_kind => {
                allow_tool_to_model
                    && old_kind == ActionKind::ToolExecution
                    && next_kind == ActionKind::ModelInference
            }
            _ => true,
        };
        if !compatible_kind {
            return None;
        }
        let rule_name = self.branch_rule_name(branch_id);
        // Unnamed candidates must not acquire a rule through the legacy Chance fallback.
        if rule_name.is_none() && next.rule_name.is_some() {
            return None;
        }
        let mut proposal = self.branch_proposal(branch_id)?.clone();
        proposal.rule_name = rule_name.map(str::to_owned);
        Some(proposal)
    }

    fn has_undelivered_tool_facts(branch: &BranchRecord) -> bool {
        branch.action_facts.values().any(|fact| {
            fact.action_kind == ActionKind::ToolExecution
                && matches!(
                    fact.status,
                    crate::control_plane::gateway::agent::protocol::ActionStatus::Succeeded
                        | crate::control_plane::gateway::agent::protocol::ActionStatus::Failed
                )
                && !branch.yielded_action_ids.contains(&fact.action_id)
        })
    }

    fn reattach_yielded_candidates(&mut self, parent: &str, next: &str) -> io::Result<()> {
        let candidates: Vec<_> = self.pending_candidates().into_iter().filter(|id| {
            let branch = &self.branches[id];
            let old_chance = branch.chance_id.as_deref().and_then(|cid| self.chances.get(cid));
            branch.yielded
                && self.chance_parent(branch) == Some(parent)
                && (!self.yield_candidate_stopped(branch) || old_chance.is_some_and(|chance| chance.parent_branch_id != parent))
                && old_chance.is_none_or(|chance| chance.authority != AuthorityState::Fetching)
        }).collect();
        for id in candidates {
            let Some(proposal) = self.proposal_for_reattach(&id, next, false) else {
                continue;
            };
            let old = self.branches[&id].chance_id.clone().unwrap();
            self.chance_mut(&old)?.branch_ids.retain(|branch| branch != &id);
            let chance = self.chance_mut(next)?;
            chance.branch_ids.push(id.clone());
            chance.proposals.push(proposal.clone());
            for branch in self.branches.values_mut() {
                for assumption in &mut branch.assumption_set {
                    if assumption.chance_id == old && assumption.proposal_id == proposal.proposal_id {
                        assumption.chance_id = next.to_owned();
                    }
                }
            }
            let branch = self.branch_mut(&id)?;
            branch.rule_name = proposal.rule_name.clone();
            branch.chance_id = Some(next.to_owned());
            branch.yielded = false;
            branch.reattached = true;
            branch.deferred_validation = None;
            self.observe(ObservationContent::ProposalAdded { chance_id: next.into(), proposal });
            self.settle_discarded_chance(&old, DiscardedReason::NotSelected, "Candidate continued at a new Chance")?;
        }
        self.reparent_nested_yielded_children(parent, next)?;
        Ok(())
    }

    fn reparent_nested_yielded_children(&mut self, authority: &str, next: &str) -> io::Result<()> {
        let retired_parents: Vec<_> = self
            .pending_candidates()
            .into_iter()
            .filter(|id| {
                let branch = &self.branches[id];
                !branch.yielded_action_ids.is_empty()
                    && branch.chance_id.as_deref() != Some(next)
                    && self.chance_parent(branch) == Some(authority)
                    && self.yield_candidate_stopped(branch)
                    && !Self::has_undelivered_tool_facts(branch)
            })
            .collect();
        for b1_id in retired_parents {
            let (Some(old_c1), Some(p1)) = (
                self.branches[&b1_id].chance_id.clone(),
                self.branches[&b1_id].proposal_id.clone(),
            ) else {
                continue;
            };
            let b1_anchor = self.branches[&b1_id]
                .env_fork_started_at_ms
                .or_else(|| self.chances.get(&old_c1).and_then(|c| c.speculation_started_at_ms));
            let b1_prior_unclosed = self.branches[&b1_id].unclosed_ancestor_writes.clone();
            let b1_ephemeral_tainted = !b1_prior_unclosed.ephemeral.is_empty()
                && !self.can_promote_unclosed(&self.branches[&b1_id]);
            let children: Vec<_> = self
                .pending_candidates()
                .into_iter()
                .filter(|id| self.chance_parent(&self.branches[id]) == Some(b1_id.as_str()))
                .collect();
            for b2_id in children {
                let Some(b2_proposal) = self.proposal_for_reattach(&b2_id, next, true) else {
                    continue;
                };
                let c2_id = self.branches[&b2_id].chance_id.clone().unwrap();
                let c2_start = self.chances.get(&c2_id).and_then(|c| c.speculation_started_at_ms);
                let b1 = &self.branches[&b1_id];
                let mut inherited_unclosed = b1.progress.unclosed_writes_at(
                    c2_start,
                    &b1.action_facts,
                    &b1.yielded_files,
                );
                inherited_unclosed.extend(&b1_prior_unclosed);
                if b1_ephemeral_tainted {
                    inherited_unclosed.ephemeral_read_tainted = true;
                }
                let subtree = self.live_subtree_ids(&b2_id);
                self.chance_mut(&c2_id)?.branch_ids.retain(|branch| branch != &b2_id);
                let next_chance = self.chance_mut(next)?;
                next_chance.branch_ids.push(b2_id.clone());
                next_chance.proposals.push(b2_proposal.clone());
                for id in &subtree {
                    let branch = self.branch_mut(id)?;
                    branch.assumption_set.retain(|a| !(a.chance_id == old_c1 && a.proposal_id == p1));
                    for assumption in &mut branch.assumption_set {
                        if assumption.chance_id == c2_id && assumption.proposal_id == b2_proposal.proposal_id {
                            assumption.chance_id = next.to_owned();
                        }
                    }
                    branch.env_fork_started_at_ms = b1_anchor.or(branch.env_fork_started_at_ms);
                    branch.unclosed_ancestor_writes.extend(&inherited_unclosed);
                }
                let branch = self.branch_mut(&b2_id)?;
                branch.parent_branch_id = Some(authority.to_owned());
                branch.rule_name = b2_proposal.rule_name.clone();
                branch.chance_id = Some(next.to_owned());
                branch.yielded = false;
                branch.reattached = true;
                branch.deferred_validation = None;
                self.observe(ObservationContent::ProposalAdded {
                    chance_id: next.into(),
                    proposal: b2_proposal,
                });
                self.settle_discarded_chance(
                    &c2_id,
                    DiscardedReason::NotSelected,
                    "Nested candidate reparented to authority Chance",
                )?;
            }
            if self.is_retired_yield_parent(&b1_id, Some(next))
                && !self.retired_yield_parents.contains(&b1_id)
            {
                self.retired_yield_parents.push(b1_id);
            }
        }
        Ok(())
    }

    fn is_retired_yield_parent(&self, branch_id: &str, exclude_chance: Option<&str>) -> bool {
        let Some(branch) = self.branches.get(branch_id) else {
            return false;
        };
        let has_undelivered = Self::has_undelivered_tool_facts(branch);
        let has_live_children = self.branches.values().any(|child| {
            !child.status.is_discarded() && child.parent_branch_id.as_deref() == Some(branch_id)
        });
        branch.is_pending_candidate()
            && !branch.yielded_action_ids.is_empty()
            && exclude_chance.is_none_or(|c| branch.chance_id.as_deref() != Some(c))
            && self.yield_candidate_stopped(branch)
            && !has_undelivered
            && !has_live_children
    }

    fn live_subtree_ids(&self, root_id: &str) -> Vec<String> {
        let mut result = vec![root_id.to_owned()];
        let mut cursor = 0;
        while cursor < result.len() {
            let current = result[cursor].clone();
            cursor += 1;
            for (id, branch) in &self.branches {
                if !branch.status.is_discarded()
                    && branch.parent_branch_id.as_deref() == Some(current.as_str())
                    && !result.contains(id)
                {
                    result.push(id.clone());
                }
            }
        }
        result
    }

    pub(crate) fn change_chance_stage(
        &mut self,
        chance_id: &str,
        stage: ChanceStage,
        reason: &str,
    ) -> io::Result<()> {
        let current = self.chance(chance_id)?;
        if current.stage == stage || current.stage.is_terminal() {
            return Ok(());
        }
        let chance = self.chance_mut(chance_id)?;
        chance.stage = stage.clone();
        let validation_id = if matches!(stage, ChanceStage::Accepted(_)) {
            chance.validation_id
        } else {
            None
        };
        if let ChanceStage::Accepted(accepted_id) = &stage {
            for branch in self.branches.values_mut() {
                branch.assumption_set.retain(|assumption| {
                    !(assumption.chance_id == chance_id && assumption.proposal_id == *accepted_id)
                });
            }
        }
        self.epoch += 1;
        self.observe(ObservationContent::ChanceStageChanged {
                chance_id: chance_id.into(),
                stage,
                reason: Some(reason.into()),
                validation_id,
            });
        self.maybe_settle_not_selected(chance_id)?;
        Ok(())
    }

    pub(crate) fn change_authority_state(
        &mut self,
        chance_id: &str,
        state: AuthorityState,
    ) -> io::Result<()> {
        if self.chance(chance_id)?.authority == state {
            return Ok(());
        }
        let chance = self.chance_mut(chance_id)?;
        chance.authority = state;
        if state == AuthorityState::Arrived {
            chance.timing.begin_resolve_wait(std::time::Instant::now());
        }
        self.epoch += 1;
        self.observe(ObservationContent::AuthorityStateChanged {
                chance_id: chance_id.into(),
                state,
            });
        Ok(())
    }

    pub fn selectable_chances(&self) -> Vec<String> {
        self.chances
            .values()
            .filter(|chance| {
                chance.stage == ChanceStage::Pending
                    && matches!(chance.authority, AuthorityState::NotRequested | AuthorityState::Fetching)
                    && self.chance_waiting_live(chance)
            })
            .map(|chance| chance.chance_id.clone())
            .collect()
    }

    pub(crate) fn chance_waiting_live(&self, chance: &ChanceRecord) -> bool {
        !self.is_stopping()
            && self
                .branches
                .get(&chance.parent_branch_id)
                .is_some_and(|branch| {
                    // Keep in-flight wait points until the Promote receipt or disposal.
                    branch.status.is_live_authority()
                        || branch.status.is_live_candidate()
                        || branch.status == BranchStatus::Promoting
                })
            && chance.wait.is_some()
    }

    pub(super) fn finish_chance_wait(&mut self, chance_id: &str) -> io::Result<()> {
        if self.chance(chance_id)?.wait.is_some() {
            self.chance_mut(chance_id)?.wait = None;
        }
        Ok(())
    }

    pub(super) fn assumption_confirmed(&self, assumption: &Assumption) -> bool {
        self.chances.get(&assumption.chance_id).is_some_and(|chance| {
            matches!(&chance.stage, ChanceStage::Accepted(id) if id == &assumption.proposal_id)
        })
    }

    pub(crate) fn ancestor_assumptions_unresolved(&self, branch: &BranchRecord) -> bool {
        branch.assumption_set.iter().any(|assumption| {
            Some(&assumption.chance_id) != branch.chance_id.as_ref()
                && !self.assumption_confirmed(assumption)
        })
    }

    pub(crate) fn invalidate_chances_on_branch(
        &mut self,
        branch_id: &str,
        reason: &str,
    ) -> io::Result<()> {
        let ids: Vec<String> = self
            .chances
            .values()
            .filter(|chance| chance.parent_branch_id == branch_id)
            .map(|chance| chance.chance_id.clone())
            .collect();
        for id in ids {
            self.finish_chance_wait(&id)?;
            if self.chance(&id)?.stage.is_terminal() {
                continue;
            }
            self.change_authority_state(&id, AuthorityState::Unavailable)?;
            self.change_chance_stage(
                &id,
                ChanceStage::Discarded(DiscardedReason::AncestorInvalidated),
                reason,
            )?;
        }
        Ok(())
    }

    pub fn own_assumption<'a>(&self, branch: &'a BranchRecord) -> Option<&'a Assumption> {
        branch
            .assumption_set
            .iter()
            .find(|assumption| Some(&assumption.chance_id) == branch.chance_id.as_ref())
    }

    pub(crate) fn branch_rule_name(&self, branch_id: &str) -> Option<&str> {
        let branch = self.branches.get(branch_id)?;
        branch.rule_name.as_deref()
            .or_else(|| self.branch_proposal(branch_id)?.rule_name.as_deref())
            .or_else(|| self.chances.get(branch.chance_id.as_deref()?)?.rule_name.as_deref())
    }

    pub fn branch_proposal(&self, branch_id: &str) -> Option<&ProposalRecord> {
        let branch = self.branches.get(branch_id)?;
        let chance_id = branch.chance_id.as_deref()?;
        let proposal_id = branch
            .proposal_id
            .as_deref()
            .or_else(|| self.own_assumption(branch).map(|assumption| assumption.proposal_id.as_str()))?;
        self.chances
            .get(chance_id)?
            .proposals
            .iter()
            .find(|proposal| proposal.proposal_id == proposal_id)
    }

    pub(super) fn settle_discarded_chance(
        &mut self,
        chance_id: &str,
        reason: DiscardedReason,
        text: &str,
    ) -> io::Result<()> {
        let Some(chance) = self.chances.get(chance_id) else {
            return Ok(());
        };
        if chance.stage.is_terminal() {
            return Ok(());
        }
        let live = chance.branch_ids.iter().any(|id| {
            self.branches.get(id).is_some_and(|branch| {
                branch.status.is_live_candidate()
                    || matches!(
                        branch.status,
                        BranchStatus::Promoting | BranchStatus::Promoted
                    )
            })
        });
        if !live {
            self.change_chance_stage(chance_id, ChanceStage::Discarded(reason), text)?;
        }
        Ok(())
    }

    pub(crate) fn record_validation(
        &mut self,
        chance_id: &str,
        proposal_id: &str,
        validation_id: u64,
        validated_at_ms: Option<u64>,
    ) {
        self.observe(ObservationContent::ProposalValidated {
                chance_id: chance_id.into(),
                proposal_id: proposal_id.into(),
                validation_id,
                validated_at_ms,
            });
    }

    pub fn record_authority_outcome(
        &mut self,
        chance_id: &str,
        outcome: Value,
        evidence: Option<Value>,
    ) -> io::Result<()> {
        let chance = self.chance_mut(chance_id)?;
        chance.authority_outcome = Some(outcome);
        chance.authority_evidence = evidence;
        self.change_authority_state(chance_id, AuthorityState::Arrived)
    }

    pub(crate) fn sweep_chances(&mut self, actions: &mut ControlActions) -> io::Result<()> {
        let retired = std::mem::take(&mut self.retired_yield_parents);
        for branch_id in retired {
            if self.is_retired_yield_parent(&branch_id, None) {
                actions.commands.extend(self.discard_candidate(
                    &branch_id,
                    DiscardedReason::NotSelected,
                    "Retired yielded parent after nested children reparented",
                )?);
            }
        }
        let ids: Vec<String> = self.chances.keys().cloned().collect();
        for id in ids {
            let chance = self.chance(&id)?;
            let waiting = matches!(
                chance.authority,
                AuthorityState::NotRequested | AuthorityState::Fetching
            );
            if waiting && !self.chance_waiting_live(chance)
                && !(chance.stage.is_terminal() && chance.wait.is_none())
            {
                self.change_authority_state(&id, AuthorityState::Unavailable)?;
                self.change_chance_stage(
                    &id,
                    ChanceStage::Discarded(DiscardedReason::Failed),
                    "Waiting point is no longer live",
                )?;
            }
            let chance = self.chance(&id)?;
            let mark_needed = self.work_operations().any(|work| {
                work.references_chance(&id, &self.branches)
                    || matches!(work, ControlOperation::Establish(command) if matches!(
                        command.as_ref(),
                        AgentCommand::StartCandidate { branch_id, .. } if chance.branch_ids.contains(branch_id)
                    ))
            }) || chance.branch_ids.iter().any(|branch_id| {
                    self.branches.get(branch_id).is_some_and(|branch| {
                        (branch.status.is_live_candidate() || branch.status == BranchStatus::Promoting)
                            && branch.environment_id.is_none()
                            && self.branch_proposal(branch_id).is_some_and(|proposal| {
                                proposal.base_chance_id.as_deref() == Some(id.as_str())
                            })
                    })
                });
            if !mark_needed && chance.base_mark_id.is_some() {
                let chance = self.chance_mut(&id)?;
                let parent = chance.parent_branch_id.clone();
                let mark = chance.base_mark_id.take().unwrap();
                if self.branches.get(&parent).is_some_and(|branch| branch.environment_id.is_some()) {
                    self.schedule(ControlOperation::ReleaseMark(parent, mark), actions);
                }
            }
            let chance = self.chance(&id)?;
            let deferred_env_needed = !chance.stage.is_terminal()
                && (chance.stage == ChanceStage::Pending
                    || self.work_operations().any(|work| {
                        work.references_chance(&id, &self.branches)
                            || matches!(work, ControlOperation::Select(ids) if ids.iter().any(|cid| cid == &id))
                            || matches!(work, ControlOperation::Establish(command) if matches!(
                                command.as_ref(),
                                AgentCommand::StartCandidate { branch_id, .. } if chance.branch_ids.contains(branch_id)
                            ))
                    })
                    || chance.branch_ids.iter().any(|branch_id| {
                        self.branches.get(branch_id).is_some_and(|branch| {
                            (branch.status.is_live_candidate() || branch.status == BranchStatus::Promoting)
                                && branch.environment_id.is_none()
                        })
                    }));
            if !deferred_env_needed && chance.deferred_fork_env_id.is_some() {
                let env_id = self.chance_mut(&id)?.deferred_fork_env_id.take().unwrap();
                self.schedule(ControlOperation::DiscardDeferredFork(env_id), actions);
            }
            if let ChanceStage::Discarded(reason) = self.chance(&id)?.stage {
                self.discard_chance_candidates(&id, reason, "Chance discarded", actions)?;
                self.release_authority_continuation(&id, actions)?;
            }
        }
        let removable: Vec<String> = self
            .chances
            .values()
            .filter(|chance| {
                chance.stage.is_terminal()
                    && chance.authority != AuthorityState::Fetching
                    && chance.wait.is_none()
                    && !chance.tool_continuation_pending
                    && !chance
                        .branch_ids
                        .iter()
                        .any(|id| self.branches.contains_key(id))
                    && !self.branches.values().any(|branch| {
                        branch.assumption_set.iter().any(|assumption| assumption.chance_id == chance.chance_id)
                    })
                    && !self.work_operations()
                        .any(|work| work.references_chance(chance.chance_id.as_str(), &self.branches))
            })
            .map(|chance| chance.chance_id.clone())
            .collect();
        for id in removable {
            let chance = self.chances.remove(&id).unwrap();
            if let Some(trace) = &mut self.task_end_trace
                && trace.chances.len() < 512
            {
                trace.chances.insert(id, chance.task_end_summary());
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::contract::RuntimeCapabilities;
    use serde_json::json;

    #[test]
    fn active_chance_wait_does_not_set_a_command_deadline() {
        let mut tree = SpeculativeTree::new("agent-1".into());
        tree.create_authority("authority", "").unwrap();
        tree.handle_message(AgentMessage::BranchStarted {
            branch_id: "authority".into(),
        })
        .unwrap();
        let chance_id = tree
            .admit_chance("authority", "bash-1", "bash", None, json!({}), None, None)
            .unwrap();
        let requested_at = now_ms() - COMMAND_TIMEOUT_MS - 1;
        let wait: ChanceWait = serde_json::from_value(json!({
            "requested_at": requested_at,
            "deadline_at": requested_at + COMMAND_TIMEOUT_MS,
        }))
        .unwrap();
        assert_eq!(wait.requested_at, requested_at);
        tree.chance_mut(&chance_id).unwrap().wait = Some(wait);

        let deadline = tree.next_deadline();
        let error = tree.check_command_deadlines().err().map(|err| err.kind());
        assert_eq!((deadline, error), (None, None));
    }

    #[test]
    fn startup_and_command_confirmation_still_time_out() {
        let mut tree = SpeculativeTree::new("agent-1".into());
        tree.create_authority("authority", "").unwrap();
        tree.branch_mut("authority").unwrap().startup_deadline = Some(0);
        assert_eq!(tree.next_deadline(), Some(0));
        let err = tree.check_command_deadlines().unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert!(err.to_string().contains("Agent startup timed out"));

        tree.handle_message(AgentMessage::BranchStarted {
            branch_id: "authority".into(),
        })
        .unwrap();
        let command_id = tree
            .register("authority", CommandOperation::Promote, None, 0)
            .unwrap();
        tree.pending_commands.get_mut(&command_id).unwrap().deadline_at = 0;
        assert_eq!(tree.next_deadline(), Some(0));
        let err = tree.check_command_deadlines().unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert!(err.to_string().contains("confirmation timed out"));
    }

    fn admit_model(tree: &mut SpeculativeTree, action_id: &str) -> String {
        tree.handle_message(AgentMessage::ActionStarted {
            task_id: tree.execution_id.clone(),
            branch_id: "authority".into(),
            action_id: action_id.into(),
            action_kind: ActionKind::ModelInference,
            parent_action_id: None,
            name: "model".into(),
            arguments: json!({}),
            checkpoint: None,
            timestamp_ms: now_ms(),
        })
        .unwrap();
        tree.admit_chance("authority", action_id, "model", None, json!({}), None, None)
            .unwrap()
    }

    fn start_candidate(tree: &mut SpeculativeTree, chance: &str) -> String {
        let AgentCommand::StartCandidate { branch_id, .. } = tree
            .create_candidate(chance, None, &json!({"kind": "model_output"}))
            .unwrap()
        else {
            unreachable!()
        };
        tree.handle_message(AgentMessage::BranchStarted { branch_id: branch_id.clone() })
            .unwrap();
        branch_id
    }

    fn finish_action(
        tree: &mut SpeculativeTree,
        branch: &str,
        action: &str,
        kind: ActionKind,
        status: ActionStatus,
    ) -> Vec<AgentCommand> {
        tree.handle_message(AgentMessage::ActionFinished {
            task_id: tree.execution_id.clone(),
            branch_id: branch.into(),
            action_id: action.into(),
            action_kind: kind,
            status,
            result: json!({}),
            evidence: (action == "model-2").then(|| json!({"arbitration_waiting": true})),
            timestamp_ms: now_ms(),
        })
        .unwrap()
    }

    fn reattached_candidate() -> (SpeculativeTree, String, String) {
        let mut tree = SpeculativeTree::new("agent-1".into());
        tree.create_authority("authority", "").unwrap();
        tree.handle_message(AgentMessage::BranchStarted { branch_id: "authority".into() })
            .unwrap();
        tree.branch_mut("authority").unwrap().execution_state.turn_active = true;
        let c1 = admit_model(&mut tree, "model-1");
        let candidate = start_candidate(&mut tree, &c1);
        tree.branch_mut(&candidate).unwrap().yielded = true;
        finish_action(&mut tree, "authority", "model-1", ActionKind::ModelInference, ActionStatus::Succeeded);
        let c2 = admit_model(&mut tree, "model-2");
        let branch = tree.branch(&candidate).unwrap();
        assert_eq!(branch.chance_id.as_deref(), Some(c2.as_str()));
        assert!(branch.reattached && !branch.yielded);
        (tree, candidate, c2)
    }

    #[test]
    fn transient_model_failure_preserves_yielded_candidate_for_retry() {
        for finishes_during_retry in [false, true] {
            let (mut tree, candidate, c2) = reattached_candidate();
            let commands = finish_action(&mut tree, "authority", "model-2", ActionKind::ModelInference, ActionStatus::Failed);
            assert!(commands.iter().any(|cmd| matches!(cmd,
                AgentCommand::ResolvePending { operation_id, outcome: Some(outcome), .. }
                    if operation_id == "model-2" && outcome == &json!({"phase": "continue"})
            )));
            assert_eq!(tree.chance(&c2).unwrap().stage, ChanceStage::Discarded(DiscardedReason::Failed));
            assert!(tree.branch(&candidate).unwrap().status.is_live_candidate(), "transient failure discarded the reattached candidate");
            if finishes_during_retry {
                tree.change_status(&candidate, BranchStatus::Finished, "Finished while authority retries").unwrap();
            }
            tree.progress(&RuntimeCapabilities::default()).unwrap();
            let branch = tree.branch(&candidate).unwrap();
            assert!(branch.status.is_live_candidate());
            assert!(branch.reattached && branch.yielded);
            assert!(branch.deferred_validation.is_none());
            let c3 = admit_model(&mut tree, "model-3");
            let branch = tree.branch(&candidate).unwrap();
            assert_eq!(branch.chance_id.as_deref(), Some(c3.as_str()));
            assert!(branch.reattached && !branch.yielded);
            if finishes_during_retry {
                assert_eq!(branch.status, BranchStatus::Finished);
                assert!(branch.is_decidable());
            }
            tree.progress(&RuntimeCapabilities::default()).unwrap();
            assert!(tree.chance(&c2).is_err());
        }
    }

    #[test]
    fn model_cancellation_discards_reattached_candidate() {
        let (mut tree, candidate, _) = reattached_candidate();
        finish_action(&mut tree, "authority", "model-2", ActionKind::ModelInference, ActionStatus::Cancelled);
        assert_eq!(tree.branch(&candidate).unwrap().status, BranchStatus::Discarded);
    }

    #[test]
    fn failed_authority_turn_discards_preserved_candidate_and_sweeps_chance() {
        let (mut tree, candidate, c2) = reattached_candidate();
        finish_action(&mut tree, "authority", "model-2", ActionKind::ModelInference, ActionStatus::Failed);
        assert!(tree.branch(&candidate).unwrap().status.is_live_candidate());
        tree.handle_message(AgentMessage::TurnFailed { branch_id: "authority".into(), reason: "retry exhausted".into() }).unwrap();
        tree.handle_message(AgentMessage::TurnCompleted { branch_id: "authority".into() }).unwrap();
        assert!(tree.task_finishing());
        let actions = tree.progress(&RuntimeCapabilities::default()).unwrap();
        assert_eq!(tree.branch(&candidate).unwrap().status, BranchStatus::Discarded);
        let AgentCommand::Discard { command_id, generation, .. } = actions.commands.into_iter()
            .find(|cmd| matches!(cmd, AgentCommand::Discard { branch_id, .. } if branch_id == &candidate))
            .unwrap()
        else {
            unreachable!()
        };
        let cleanup = tree.handle_message(AgentMessage::CommandResult {
            command_id, branch_id: candidate.clone(), operation_id: None,
            operation: CommandOperation::Discard, status: CommandStatus::Applied,
            generation, reason: None,
        }).unwrap();
        let [AgentCommand::Cleanup { command_id, generation, .. }] = cleanup.as_slice() else {
            panic!("expected candidate cleanup");
        };
        tree.handle_message(AgentMessage::CommandResult {
            command_id: command_id.clone(), branch_id: candidate.clone(), operation_id: None,
            operation: CommandOperation::Cleanup, status: CommandStatus::Applied,
            generation: *generation, reason: None,
        }).unwrap();
        tree.take_archivable_branch(&candidate).unwrap();
        tree.progress(&RuntimeCapabilities::default()).unwrap();
        assert!(tree.chance(&c2).is_err());
    }

    #[test]
    fn failed_model_discards_fresh_candidate() {
        let (mut tree, _, c2) = reattached_candidate();
        let fresh = start_candidate(&mut tree, &c2);
        finish_action(&mut tree, "authority", "model-2", ActionKind::ModelInference, ActionStatus::Failed);
        assert_eq!(tree.branch(&fresh).unwrap().status, BranchStatus::Discarded);
    }

    #[test]
    fn yielded_candidate_reattaches_across_rules_without_changing_ownership() {
        let mut tree = SpeculativeTree::new("agent-1".into());
        tree.create_authority("authority", "").unwrap();
        tree.handle_message(AgentMessage::BranchStarted {
            branch_id: "authority".into(),
        })
        .unwrap();

        let c1 = tree
            .admit_chance(
                "authority",
                "model-1",
                "model",
                Some("model_explore".into()),
                json!({}),
                None,
                Some(100),
            )
            .unwrap();
        let AgentCommand::StartCandidate { branch_id: b1, .. } = tree
            .create_candidate(&c1, Some("model_explore".into()), &json!({"kind": "model_output"}))
            .unwrap()
        else {
            unreachable!()
        };
        // Simulate a legacy snapshot missing both rule fields before the candidate moves.
        let mut branch = serde_json::to_value(&tree.branches[&b1]).unwrap();
        branch.as_object_mut().unwrap().remove("rule_name");
        tree.branches.insert(b1.clone(), serde_json::from_value(branch).unwrap());
        assert_eq!(tree.branch_rule_name(&b1), Some("model_explore"));
        let mut proposal = serde_json::to_value(tree.branch_proposal(&b1).unwrap()).unwrap();
        proposal.as_object_mut().unwrap().remove("rule_name");
        tree.chances.get_mut(&c1).unwrap().proposals[0] = serde_json::from_value(proposal).unwrap();
        assert_eq!(tree.branch_rule_name(&b1), Some("model_explore"));
        tree.branch_mut(&b1).unwrap().yielded = true;

        let c2 = tree
            .admit_chance(
                "authority",
                "model-2",
                "model",
                Some("test_ahead".into()),
                json!({}),
                None,
                Some(200),
            )
            .unwrap();
        assert_eq!(tree.branches[&b1].chance_id.as_deref(), Some(c2.as_str()));
        assert!(!tree.branches[&b1].yielded);
        assert!(tree.branches[&b1].reattached);
        assert_eq!(tree.branch_rule_name(&b1), Some("model_explore"));
        assert_eq!(tree.branches[&b1].rule_name.as_deref(), Some("model_explore"));
        assert_eq!(tree.branch_proposal(&b1).unwrap().rule_name.as_deref(), Some("model_explore"));
        assert_eq!(tree.chances[&c2].rule_name.as_deref(), Some("test_ahead"));
    }

    #[test]
    fn reparent_nested_tool_runahead_child_onto_next_model_chance_and_retire_parent() {
        let mut tree = SpeculativeTree::new("agent-1".into());
        tree.create_authority("authority", "").unwrap();
        tree.handle_message(AgentMessage::BranchStarted { branch_id: "authority".into() }).unwrap();
        tree.branch_mut("authority").unwrap().execution_state.turn_active = true;

        // B1 is a model_action_draft candidate on C1 (ModelInference) that ran model-1 + tool T2.
        let c1 = admit_model(&mut tree, "model-1");
        let AgentCommand::StartCandidate { branch_id: b1, .. } = tree
            .create_candidate(&c1, Some("model_action_draft".into()), &json!({"provenance": {"label": "model_action_draft"}}))
            .unwrap()
        else {
            unreachable!()
        };
        tree.handle_message(AgentMessage::BranchStarted { branch_id: b1.clone() }).unwrap();
        tree.handle_message(AgentMessage::ActionStarted {
            task_id: tree.execution_id.clone(), branch_id: b1.clone(), action_id: "b1-model".into(),
            action_kind: ActionKind::ModelInference, parent_action_id: None, name: "model".into(),
            arguments: json!({}), checkpoint: None, timestamp_ms: 100,
        }).unwrap();
        finish_action(&mut tree, &b1, "b1-model", ActionKind::ModelInference, ActionStatus::Succeeded);
        tree.handle_message(AgentMessage::ActionStarted {
            task_id: tree.execution_id.clone(), branch_id: b1.clone(), action_id: "t2".into(),
            action_kind: ActionKind::ToolExecution, parent_action_id: None, name: "bash".into(),
            arguments: json!({"command": "pytest tests/a.py"}), checkpoint: None, timestamp_ms: 110,
        }).unwrap();

        // Inside B1, T2 spawns nested tool_runahead C2 (ToolExecution) -> B2 (runs T3).
        let c2 = tree.admit_chance(
            &b1, "t2", "bash", Some("tool_runahead".into()),
            json!({"command": "pytest tests/a.py"}), None, Some(110),
        ).unwrap();
        assert_eq!(tree.chance(&c2).unwrap().speculation_kind, Some(ActionKind::ToolExecution));
        let AgentCommand::StartCandidate { branch_id: b2, .. } = tree
            .create_candidate(&c2, Some("tool_runahead".into()), &json!({"payload": {"isError": false, "content": [{"type": "text", "text": "ok"}]}, "provenance": {"label": "tool_runahead"}}))
            .unwrap()
        else {
            unreachable!()
        };
        tree.handle_message(AgentMessage::BranchStarted { branch_id: b2.clone() }).unwrap();
        assert_eq!(tree.branch(&b2).unwrap().assumption_set.len(), 2);

        // T2 finishes inside B1, B2 parks via Yield(), and B1 stops at ExtentReached.
        finish_action(&mut tree, &b1, "t2", ActionKind::ToolExecution, ActionStatus::Succeeded);
        tree.branch_mut(&b2).unwrap().yielded = true;
        tree.change_status(&b1, BranchStatus::Blocked(BlockedReason::ExtentReached), "ExtentReached").unwrap();

        // Authority finishes model-1 and B1 commits T2 via Yield(reuse_tool_result=[t2]).
        finish_action(&mut tree, "authority", "model-1", ActionKind::ModelInference, ActionStatus::Succeeded);
        tree.branch_mut(&b1).unwrap().yielded = true;
        tree.branch_mut(&b1).unwrap().yielded_action_ids.insert("t2".into());

        // Authority starts model-2 (C_next: ModelInference) -> B2 must be adopted onto C_next and B1 retired!
        let c_next = admit_model(&mut tree, "model-2");
        let b2_rec = tree.branch(&b2).unwrap();
        assert_eq!(b2_rec.parent_branch_id.as_deref(), Some("authority"));
        assert_eq!(b2_rec.chance_id.as_deref(), Some(c_next.as_str()));
        assert_eq!(b2_rec.rule_name.as_deref(), Some("tool_runahead"));
        assert!(b2_rec.reattached && !b2_rec.yielded);
        assert_eq!(b2_rec.assumption_set.len(), 1);
        assert_eq!(b2_rec.assumption_set[0].chance_id, c_next);
        assert!(tree.retired_yield_parents.contains(&b1));

        // Even if B2 carries unclosed ancestor published writes, partial tool_reuse_boundary works!
        tree.branch_mut(&b2).unwrap().unclosed_ancestor_writes.published.insert("/work/other.py".into());
        tree.record_authority_outcome(
            &c_next,
            json!({"model_action_id": "model-2", "tool_calls": [{"id": "t3-target", "name": "bash", "arguments": {"command": "pytest tests/b.py"}}]}),
            None,
        ).unwrap();
        assert!(tree.transfer_target(tree.branch(&b2).unwrap(), false).is_none());
        assert_eq!(tree.transfer_target(tree.branch(&b2).unwrap(), true), Some("authority"));
        assert!(tree.tool_reuse_boundary(tree.branch(&b2).unwrap()).is_some());

        // sweep_chances cleanly discards retired parent B1 without harming adopted B2.
        let mut actions = ControlActions::default();
        tree.sweep_chances(&mut actions).unwrap();
        assert_eq!(tree.branch(&b1).unwrap().status, BranchStatus::Discarded);
        assert!(tree.branch(&b2).unwrap().status.is_live_candidate());
    }

    #[test]
    fn boundary_one_parked_parent_does_not_prematurely_reparent_nested_child() {
        let mut tree = SpeculativeTree::new("agent-1".into());
        tree.create_authority("authority", "").unwrap();
        tree.handle_message(AgentMessage::BranchStarted { branch_id: "authority".into() }).unwrap();
        tree.branch_mut("authority").unwrap().execution_state.turn_active = true;

        // Authority runs slow tool T1 -> B1 (tool_runahead) runs T2 -> B2 (nested tool_runahead).
        tree.handle_message(AgentMessage::ActionStarted {
            task_id: tree.execution_id.clone(), branch_id: "authority".into(), action_id: "t1".into(),
            action_kind: ActionKind::ToolExecution, parent_action_id: None, name: "bash".into(),
            arguments: json!({"command": "pytest tests/a.py"}), checkpoint: None, timestamp_ms: 90,
        }).unwrap();
        let c1 = tree.admit_chance("authority", "t1", "bash", Some("tool_runahead".into()), json!({}), None, Some(90)).unwrap();
        let AgentCommand::StartCandidate { branch_id: b1, .. } = tree
            .create_candidate(&c1, Some("tool_runahead".into()), &json!({"payload": {"isError": false, "content": [{"type": "text", "text": "ok"}]}}))
            .unwrap()
        else {
            unreachable!()
        };
        tree.handle_message(AgentMessage::BranchStarted { branch_id: b1.clone() }).unwrap();
        tree.handle_message(AgentMessage::ActionStarted {
            task_id: tree.execution_id.clone(), branch_id: b1.clone(), action_id: "t2".into(),
            action_kind: ActionKind::ToolExecution, parent_action_id: None, name: "bash".into(),
            arguments: json!({"command": "pytest tests/b.py"}), checkpoint: None, timestamp_ms: 100,
        }).unwrap();
        let c2 = tree.admit_chance(&b1, "t2", "bash", Some("tool_runahead".into()), json!({}), None, Some(100)).unwrap();
        let AgentCommand::StartCandidate { branch_id: b2, .. } = tree
            .create_candidate(&c2, Some("tool_runahead".into()), &json!({"payload": {"isError": false, "content": [{"type": "text", "text": "ok"}]}}))
            .unwrap()
        else {
            unreachable!()
        };
        tree.handle_message(AgentMessage::BranchStarted { branch_id: b2.clone() }).unwrap();
        finish_action(&mut tree, &b1, "t2", ActionKind::ToolExecution, ActionStatus::Succeeded);
        tree.change_status(&b1, BranchStatus::Blocked(BlockedReason::ExtentReached), "ExtentReached").unwrap();

        // T1 finishes; B1 parks at Boundary 1 via empty Yield() (T2 NOT delivered yet!).
        finish_action(&mut tree, "authority", "t1", ActionKind::ToolExecution, ActionStatus::Succeeded);
        tree.branch_mut(&b1).unwrap().yielded = true;

        // Authority starts model-1 (M1): B2 MUST stay attached to B1 because B1 has not delivered T2 yet.
        let _c_m1 = admit_model(&mut tree, "model-1");
        assert_eq!(tree.branch(&b2).unwrap().parent_branch_id.as_deref(), Some(b1.as_str()));
        assert_eq!(tree.branch(&b2).unwrap().chance_id.as_deref(), Some(c2.as_str()));
        assert!(!tree.branch(&b2).unwrap().reattached);
        assert!(tree.retired_yield_parents.is_empty());
    }
}
