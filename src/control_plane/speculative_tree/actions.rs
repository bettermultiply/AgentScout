
use super::*;
use crate::control_plane::gateway::agent::protocol::BeforeActionRequest;

const MAX_ADMIT_RECHECKS: u8 = 16;

pub(super) fn record_delivery_target(record: &mut Value, commands: &[AgentCommand]) {
    if let Some((branch, action, command)) = commands.iter().find_map(|command| match command {
        AgentCommand::ResolvePending { branch_id, operation_id, command_id, outcome: Some(outcome), .. }
            if outcome.get("results").is_some() || outcome["phase"] == "reuse_model_output" =>
                Some((branch_id, operation_id, command_id)),
        _ => None,
    }) {
        record["command_id"] = json!(command);
        record["target_branch_id"] = json!(branch);
        record["target_action_id"] = json!(action);
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum BeforeActionOutcome {
    Allow,
    Simulate,
    Admit { rule_name: String, #[serde(default)] recheck_after_ms: Option<u64> },
    AdmitDeferred { rule_name: String, trigger: crate::protocol::contract::ForkTrigger },
    Defer { recheck_after_ms: u64 },
    Suspend { reason: BlockedReason, detail: Option<String> },
    Deny { reason: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum MidInferenceAdmitOutcome {
    Admit { rule_name: String, #[serde(default)] recheck_after_ms: Option<u64> },
    Defer { recheck_after_ms: u64 },
    GiveUp,
}
use super::acceptance::ValidationRecord;
use crate::protocol::contract::Acceptance;

pub(super) fn keep_reference_notification(notification: &str, result: &Value) -> bool {
    if notification.starts_with("Reference\n") {
        return true;
    }
    let multipart;
    let output = match &result["content"] {
        Value::String(text) => text.as_str(),
        Value::Array(parts) => {
            multipart = parts.iter().filter(|part| part["type"] == "text")
                .map(|part| part["text"].as_str().unwrap_or_default())
                .collect::<Vec<_>>().join("\n");
            &multipart
        }
        Value::Null => match &result["payload"] {
            Value::String(text) => text.as_str(),
            Value::Null => "",
            _ => return true,
        },
        _ => return true,
    };
    !notification.strip_suffix(output).is_some_and(|prefix| prefix.ends_with('\n'))
}
use crate::protocol::contract::RuntimeCapabilities;
use serde_json::json;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolPending {
    pub chance_id: String,
    pub branch_id: String,
    pub operation_id: String,
    pub tool_name: String,
    pub arguments: Value,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ControlOperation {
    EvaluateBeforeAction(BeforeActionRequest),
    EvaluateMidInferenceAdmit(BeforeActionRequest, u8, bool),
    Select(Vec<String>),
    Predict(ToolPending),
    Launch(ToolPending),
    Mark(ToolPending),
    ReleaseMark(String, String),
    Establish(Box<AgentCommand>),
    SessionToolMatch(String, String),
    Match(String),
    Dispose(String, Vec<String>),
    SuspendAcceptance(String),
    ResumeAcceptance(String),
    Promote(String, Box<AcceptanceRequest>),
    ObserveEffect {
        branch_id: String,
        action_id: String,
        tool: String,
        arguments: Value,
        result: Value,
    },
    Cleanup(String),
    DiscardDeferredFork(String),
    Rebalance,
}

impl ControlOperation {
    pub fn validates_candidate(&self, candidate: &str) -> bool {
        matches!(self, Self::Match(id) if id == candidate)
            || matches!(self, Self::Dispose(_, entries) if entries.iter().any(|id| id == candidate))
    }

    pub fn references(&self, branch: &str) -> bool {
        self.branch() == Some(branch)
            || matches!(self, Self::Dispose(_, entries) if entries.iter().any(|id| id == branch))
            || matches!(self, Self::Dispose(parent, _) if parent == branch)
            || matches!(self, Self::Establish(command) if matches!(command.as_ref(), AgentCommand::StartCandidate { parent_branch_id, .. } if parent_branch_id == branch))
    }

    pub fn branch(&self) -> Option<&str> {
        match self {
            Self::EvaluateBeforeAction(request) | Self::EvaluateMidInferenceAdmit(request, ..) => Some(&request.branch_id),
            Self::Select(_) | Self::Rebalance | Self::DiscardDeferredFork(_) => None,
            Self::Predict(tool) | Self::Launch(tool) | Self::Mark(tool) => Some(&tool.branch_id),
            Self::ReleaseMark(branch, _) => Some(branch),
            Self::Establish(command) => Some(command.branch_id()),
            Self::Dispose(_, entries) => (entries.len() == 1).then(|| entries[0].as_str()),
            Self::SessionToolMatch(id, _) | Self::Match(id) | Self::SuspendAcceptance(id) | Self::ResumeAcceptance(id)
            | Self::Promote(id, _) | Self::ObserveEffect { branch_id: id, .. } | Self::Cleanup(id) => {
                Some(id)
            }
        }
    }

    pub fn chance_id(&self) -> Option<&str> {
        match self {
            Self::Predict(tool) | Self::Launch(tool) | Self::Mark(tool) => Some(&tool.chance_id),
            _ => None,
        }
    }

    pub(super) fn references_chance(
        &self,
        chance_id: &str,
        branches: &BTreeMap<String, BranchRecord>,
    ) -> bool {
        self.chance_id() == Some(chance_id)
            || matches!(self, Self::Dispose(_, entries) if entries.iter().any(|id| {
                branches.get(id).and_then(|b| b.chance_id.as_deref()) == Some(chance_id)
            }))
    }
}

#[derive(Serialize)]
pub enum ControlResult {
    BeforeAction(BeforeActionOutcome),
    AdmitFailed(String),
    MidInferenceAdmit(MidInferenceAdmitOutcome),
    WithPolicyState {
        result: Box<ControlResult>,
        updates: BTreeMap<String, serde_json::Map<String, Value>>,
    },
    Selected(Vec<String>),
    Predictions(Vec<Value>),
    Abstain(Option<String>),
    Launch(bool),
    Mark(Option<String>),
    Outcome(Value, Value),
    Match(MatchOutcome),
    Dispositions(Vec<BranchDispositionOutcome>),
    Acceptance(
        Option<crate::protocol::contract::Acceptance>,
        Option<crate::protocol::contract::ExecutionAccess>,
        Option<String>,
    ),
    EffectCommitFailed(crate::runtime::eec::CommitReport),
    Rebalance(Vec<(String, String)>),
    Completed,
    Environment(String, Option<crate::protocol::contract::ExecutionAccess>),
    EnvironmentFailed(String, String),
}

#[derive(Default)]
pub struct ControlActions {
    pub commands: Vec<AgentCommand>,
    pub operations: Vec<(u64, ControlOperation)>,
    pub records: Vec<Value>,
    pub(crate) settlement_applied: bool,
    pub(crate) action_policy_applied: bool,
    pub(crate) admit_policy_applied: bool,
    pub(crate) settlement_partial: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct PendingWork {
    pub(super) operation: ControlOperation,
    dependencies: WorkDependencies,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
enum WorkDependencies {
    None,
    Select((u64, Option<u64>), BTreeMap<String, (u64, u64)>),
    Rebalance((u64, Option<u64>), BTreeMap<String, u64>),
    Predict(u64, u64, u64),
    Launch(u64, u64, u64),
    Match(Option<ValidationVersions>),
    Dispose(BTreeMap<String, Option<ValidationVersions>>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct ValidationVersions {
    authority: u64,
    candidate: u64,
    parent: u64,
    chance: u64,
    #[serde(default)]
    reuse_claims: Option<usize>,
    #[serde(default)]
    reuse_pool: Option<u64>,
    #[serde(default)]
    sibling_outputs: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct CachedMatch {
    pub(super) versions: Option<ValidationVersions>,
    pub(super) outcome: MatchOutcome,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(super) enum DeferredValidation {
    Match(Option<ValidationVersions>),
    Yield { status: BranchStatus, turn_active: bool, result_count: usize, #[serde(default)] authority_result_count: usize },
}

impl SpeculativeTree {
    pub(in crate::control_plane) fn schedule(
        &mut self,
        operation: ControlOperation,
        actions: &mut ControlActions,
    ) {
        let id = self.next_work;
        self.next_work += 1;
        let dependencies = match &operation {
            ControlOperation::Select(ids) => WorkDependencies::Select(
                self.authority_policy_version(),
                ids.iter().filter_map(|id| Some((id.clone(), self.selection_versions(id)?))).collect(),
            ),
            ControlOperation::Rebalance => WorkDependencies::Rebalance(
                self.authority_policy_version(),
                self.branches.iter().map(|(id, branch)| (id.clone(), branch.version)).collect(),
            ),
            ControlOperation::Predict(tool) => WorkDependencies::Predict(
                self.capability_revision,
                self.branches[&tool.branch_id].prediction_version,
                self.authority_version,
            ),
            ControlOperation::Launch(tool) => WorkDependencies::Launch(
                self.branches[&tool.branch_id].version,
                self.chances[&tool.chance_id].version,
                self.candidate_version,
            ),
            ControlOperation::Match(id) => WorkDependencies::Match(self.validation_versions(id)),
            ControlOperation::Dispose(_, entries) => WorkDependencies::Dispose(
                entries
                    .iter()
                    .map(|id| (id.clone(), self.validation_versions(id)))
                    .collect(),
            ),
            _ => WorkDependencies::None,
        };
        self.pending_work.insert(id, PendingWork { operation: operation.clone(), dependencies });
        actions.operations.push((id, operation));
    }

    fn discard_expired_validation(
        &mut self,
        work: &ControlOperation,
        actions: &mut ControlActions,
    ) -> io::Result<()> {
        match work {
            ControlOperation::Launch(tool) => self.set_launch_epoch(&tool.chance_id, None)?,
            ControlOperation::Select(_) => self.select_epoch = None,
            ControlOperation::Rebalance => self.rebalance_epoch = None,
            ControlOperation::Dispose(_, entries) => {
                for candidate in entries {
                    if self
                        .branches
                        .get(candidate)
                        .is_some_and(|branch| {
                            !branch.yielded && !branch.preempted && self.authority_advanced_past(branch)
                        })
                    {
                        self.discard_candidate_and_release(
                            candidate,
                            DiscardedReason::MatchRejected,
                            "Validation waiting point expired",
                            actions,
                        )?;
                    }
                }
            }
            _ => {}
        }
        if let ControlOperation::Match(candidate) = work
            && self
                .branches
                .get(candidate)
                .is_some_and(|branch| !branch.yielded && !branch.preempted && self.authority_advanced_past(branch))
        {
            self.discard_candidate_and_release(
                candidate,
                DiscardedReason::MatchRejected,
                "Validation waiting point expired",
                actions,
            )?;
        }
        Ok(())
    }

    fn yield_progress(&self, candidate: &str) -> DeferredValidation {
        let branch = &self.branches[candidate];
        let boundary = branch.yield_boundary_results.as_ref();
        let result_count = branch
            .action_facts
            .values()
            .filter(|fact| {
                boundary.is_none_or(|ids| ids.contains(&fact.action_id))
                    && matches!(
                        (fact.action_kind, fact.status),
                        (
                            ActionKind::ToolExecution,
                            ActionStatus::Succeeded | ActionStatus::Failed
                        ) | (ActionKind::ModelInference, ActionStatus::Succeeded)
                    )
            })
            .count();
        DeferredValidation::Yield {
            status: branch.status,
            turn_active: branch.execution_state.turn_active,
            result_count,
            authority_result_count: self.chance_parent(branch)
                .filter(|parent| Some(*parent) == self.authority_branch_id.as_deref())
                .and_then(|parent| self.branches.get(parent))
                .filter(|parent| parent.status.is_live_authority())
                .map_or(0, |parent| parent.action_facts.values().filter(|fact| Self::authority_sync_source(fact)).count()),
        }
    }

    fn authority_sync_source(fact: &ActionFinishedFact) -> bool {
        fact.action_kind == ActionKind::ToolExecution
            && matches!(fact.status, ActionStatus::Succeeded | ActionStatus::Failed)
            && fact.result.is_some()
    }

    pub(crate) fn is_execution_stopped(branch: &BranchRecord) -> bool {
        branch.preempted
            || (branch.status == BranchStatus::Finished && !branch.execution_state.turn_active)
            || matches!(
                branch.status,
                BranchStatus::Blocked(
                    BlockedReason::ExtentReached
                        | BlockedReason::EffectGate
                        | BlockedReason::EffectWriteHeld
                )
            )
    }

    pub(super) fn yield_candidate_stopped(&self, branch: &BranchRecord) -> bool {
        Self::is_execution_stopped(branch) || !branch.execution_state.turn_active
    }

    fn candidate_execution_retired(&self, branch: &BranchRecord) -> bool {
        self.yield_candidate_stopped(branch)
            && branch.yield_boundary_results.as_ref().is_none_or(|ids| {
                branch.action_facts.values().all(|fact| {
                    !matches!(fact.status, ActionStatus::Succeeded | ActionStatus::Failed)
                        || ids.contains(&fact.action_id)
                })
            })
    }

    pub(crate) fn has_reusable_tool_assets(&self, branch: &BranchRecord) -> bool {
        branch
            .action_facts
            .values()
            .any(|fact| Self::reusable_tool_source(branch, fact))
    }

    pub(crate) fn is_candidate_finished(&self, branch: &BranchRecord) -> bool {
        self.task_finishing() || branch.preempted || self.candidate_execution_retired(branch)
    }

    pub(super) fn yield_pending(&self, candidate: &str) -> bool {
        let current = self.yield_progress(candidate);
        let DeferredValidation::Yield { result_count, .. } = current else { unreachable!() };
        let previous = self.branches[candidate].deferred_validation.as_ref();
        let delivered = match previous {
            Some(DeferredValidation::Yield { result_count, .. }) => *result_count,
            _ => 0,
        };
        result_count > delivered
            || (self.yield_candidate_stopped(&self.branches[candidate])
                && previous != Some(&current))
    }

    pub(super) fn authority_sync_due(&self, candidate: &str) -> bool {
        let DeferredValidation::Yield { authority_result_count, .. } = self.yield_progress(candidate) else { unreachable!() };
        let previous = match self.branches[candidate].deferred_validation {
            Some(DeferredValidation::Yield { authority_result_count, .. }) => authority_result_count,
            _ => 0,
        };
        authority_result_count > previous
    }

    fn collect_completed_yield(&mut self, branch: &str) {
        let candidates = self
            .pending_candidates()
            .into_iter()
            .filter(|id| {
                let candidate = &self.branches[id];
                self.chance_parent(candidate) == Some(branch)
                    && (candidate.yielded
                        || candidate.is_decidable() && self.candidate_outcome(id).is_some())
            })
            .collect::<Vec<_>>();
        self.clear_yield_boundaries();
        for id in candidates {
            let candidate = self.branches.get_mut(&id).unwrap();
            candidate.yield_boundary_results =
                Some(candidate.action_facts.keys().cloned().collect());
        }
    }

    pub(super) fn clear_yield_boundaries(&mut self) {
        for branch in self.branches.values_mut() {
            branch.yield_boundary_results = None;
        }
    }

    pub(crate) fn flush_tool_reuse(&mut self, actions: &mut ControlActions) -> io::Result<()> {
        let parents: Vec<String> = self.pending_tool_reuse.keys().cloned().collect();
        for parent in parents {
            let Some(pending) = self.pending_tool_reuse.get(&parent) else { continue };
            let is_authority = self.authority_branch_id.as_deref() == Some(parent.as_str());
            let live = !self.is_stopping() && self.branches.get(&parent).is_some_and(|branch| {
                if is_authority {
                    branch.status.is_live_authority()
                } else {
                    branch.role == BranchRole::Candidate
                        && branch.is_decidable()
                        && !branch.status.is_discarded()
                }
            });
            if live && !self.task_finishing() {
                if self.acceptance_busy()
                    || self.chances.values().any(|chance| pending.owns(chance) && self.chance_waiting_live(chance))
                    || self.branches.values().any(|branch| {
                        self.chance_parent(branch) == Some(parent.as_str())
                            && self.cross_boundary_tool_reuse_due(branch)
                    })
                {
                    continue;
                }
                if is_authority
                    && !pending.session_matched
                    && !self.session_reusable_tools.is_empty()
                    && pending.tool_calls.iter().any(|call| self.session_tool_reuse_enabled
                        && call["id"].as_str().is_some_and(|id| !pending.claimed_targets.contains(id)))
                {
                    let work = ControlOperation::SessionToolMatch(parent.clone(), pending.model_action_id.clone());
                    if !self.work_operations().any(|operation| operation == &work) {
                        self.schedule(work, actions);
                    }
                    continue;
                }
            }
            let pending = self.pending_tool_reuse.remove(&parent).unwrap();
            if live && pending.release_needed {
                actions.commands.push(self.resolve_pending(&pending.parent_branch_id, &pending.model_action_id, json!({"phase":"continue"}))?);
            }
        }
        Ok(())
    }

    fn flush_model_admission(&mut self, actions: &mut ControlActions) -> io::Result<()> {
        let Some((parent, ..)) = &self.pending_model_admission else { return Ok(()) };
        if self.authority_branch_id.as_deref() != Some(parent) {
            self.pending_model_admission = None;
            self.clear_yield_boundaries();
            return Ok(());
        }
        if self.has_pending_yield(parent) { return Ok(()) }
        let (_, _, request) = self.pending_model_admission.take().unwrap();
        self.clear_yield_boundaries();
        self.schedule_before_action(request, actions)
    }

    pub fn before_action(&mut self, request: BeforeActionRequest) -> io::Result<ControlActions> {
        let branch = self.branch(&request.branch_id)?;
        let authority_model = branch.role == BranchRole::Authority && request.action_kind == ActionKind::ModelInference;
        if request.task_id != self.execution_id {
            return Err(invalid_input("action task does not match tree"));
        }
        if request.policy_digest.as_ref().is_some_and(|digest| Some(digest) != self.local_policy_digest.as_ref()) {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "execution request does not use the delivered Policy"));
        }
        let mut actions = ControlActions::default();
        if self.is_stopping() || branch.status.is_discarded() {
            return Ok(actions);
        }
        if authority_model && request.collect_yield {
            if let Some((owner, pending, _)) = &self.pending_model_admission && owner == &request.branch_id {
                if pending == &request.action_id { return Ok(actions); }
                return Err(invalid_input("Authority already has a pending model admission"));
            }
            self.collect_completed_yield(&request.branch_id);
            self.pending_model_admission = Some((request.branch_id.clone(), request.action_id.clone(), request));
            self.flush_model_admission(&mut actions)?;
        } else {
            self.schedule_before_action(request, &mut actions)?;
        }
        Ok(actions)
    }

    fn schedule_before_action(&mut self, request: BeforeActionRequest, actions: &mut ControlActions) -> io::Result<()> {
        let branch = self.branch_mut(&request.branch_id)?;
        if branch.progress.pending_hooks.insert(request.action_id.clone()) {
            branch.progress.hook_count += 1;
        }
        if request.action_kind == ActionKind::ModelInference {
            branch.progress.close_round();
        }
        self.schedule(ControlOperation::EvaluateBeforeAction(request), actions);
        Ok(())
    }

    fn complete_before_action(&mut self, request: BeforeActionRequest, result: Result<ControlResult, String>, actions: &mut ControlActions) -> io::Result<()> {
        let branch = self.branch(&request.branch_id)?;
        if self.is_stopping() || branch.status.is_discarded() { return Ok(()); }
        actions.action_policy_applied = true;
        actions.admit_policy_applied = !branch.yielded && branch.status != BranchStatus::Promoting
            && !self.chances.values().any(|chance| chance.parent_branch_id == request.branch_id
                && chance.operation_id == request.action_id);
        let request_snapshot = request.clone();
        let BeforeActionRequest { branch_id, action_id, action_kind, name, arguments, checkpoint, timestamp_ms, .. } = request;
        let outcome = match result {
            Ok(ControlResult::BeforeAction(outcome)) => outcome,
            Ok(ControlResult::AdmitFailed(error)) => {
                actions.records.push(json!({"message":"policy_error", "decision":"admit.check", "reason":error}));
                if branch.role == BranchRole::Authority {
                    BeforeActionOutcome::Allow
                } else {
                    BeforeActionOutcome::Deny { reason: error }
                }
            }
            Err(error) => {
                actions.records.push(json!({"message":"policy_error", "decision":"before_action", "reason":error}));
                BeforeActionOutcome::Deny { reason: error }
            }
            _ => unreachable!(),
        };
        let reply = match outcome {
            BeforeActionOutcome::Allow => return self.release_authority(&branch_id, &action_id, None, actions),
            BeforeActionOutcome::Admit { rule_name, recheck_after_ms } => {
                if branch.yielded || branch.status == BranchStatus::Promoting {
                    return self.release_authority(&branch_id, &action_id, None, actions);
                }
                if self.chances.values().any(|chance| chance.parent_branch_id == branch_id && chance.operation_id == action_id) {
                    return Ok(());
                }
                self.register_action(&branch_id, action_id.clone(), ActionRecord {
                    action_kind, name: name.clone(), parent_action_id: None, arguments: None, started_at_ms: None, progress: None,
                })?;
                self.admit_chance(&branch_id, &action_id, &name, Some(rule_name), arguments, checkpoint, Some(timestamp_ms))?;
                if let Some(delay) = recheck_after_ms.filter(|_| action_kind == ActionKind::ModelInference) {
                    self.defer_admit(request_snapshot, delay, MAX_ADMIT_RECHECKS, true);
                }
                return Ok(());
            }
            BeforeActionOutcome::AdmitDeferred { rule_name, trigger } => {
                if branch.yielded
                    || branch.status == BranchStatus::Promoting
                    || self.chances.values().any(|chance| chance.parent_branch_id == branch_id && chance.operation_id == action_id)
                {
                    return self.release_authority(&branch_id, &action_id, None, actions);
                }
                self.register_action(&branch_id, action_id.clone(), ActionRecord {
                    action_kind,
                    name: name.clone(),
                    parent_action_id: None,
                    arguments: Some(arguments.clone()),
                    started_at_ms: None,
                    progress: None,
                })?;
                self.pending_deferred_forks.insert(
                    (branch_id.clone(), action_id.clone()),
                    PendingDeferredFork {
                        rule_name,
                        action_kind,
                        name,
                        arguments,
                        checkpoint,
                        timestamp_ms,
                    },
                );
                json!({"phase": "execute", "speculation_skipped": true, "fork_trigger": trigger})
            }
            BeforeActionOutcome::Defer { recheck_after_ms } => {
                if !branch.yielded
                    && branch.status != BranchStatus::Promoting
                    && !self.chances.values().any(|chance| chance.parent_branch_id == branch_id && chance.operation_id == action_id)
                {
                    self.register_action(&branch_id, action_id.clone(), ActionRecord {
                        action_kind, name: name.clone(), parent_action_id: None, arguments: Some(arguments), started_at_ms: None, progress: None,
                    })?;
                    self.defer_admit(request_snapshot, recheck_after_ms, MAX_ADMIT_RECHECKS, false);
                }
                return self.release_authority(&branch_id, &action_id, None, actions);
            }
            BeforeActionOutcome::Suspend { reason, detail } => {
                self.handle_branch_suspended(&branch_id, reason, detail.as_deref())?;
                if let Ok(branch) = self.branch_mut(&branch_id)
                    && branch.status == BranchStatus::Blocked(reason)
                {
                    branch.progress.blocked_action = Some(BlockedAction {
                        action_id: action_id.clone(),
                        action_kind,
                        name: name.clone(),
                        arguments,
                        reason,
                        detail: detail.clone(),
                    });
                }
                json!({"phase":"suspend", "reason":reason, "detail":detail})
            }
            BeforeActionOutcome::Simulate => {
                let progress = &mut self.branch_mut(&branch_id)?.progress;
                progress.pending_hooks.remove(&action_id);
                if progress.blocked_action.as_ref().is_some_and(|a| a.action_id == action_id) {
                    progress.blocked_action = None;
                }
                json!({"phase":"simulate", "speculation_skipped":true})
            }
            BeforeActionOutcome::Deny { reason } => {
                let progress = &mut self.branch_mut(&branch_id)?.progress;
                progress.pending_hooks.remove(&action_id);
                if progress.blocked_action.as_ref().is_some_and(|a| a.action_id == action_id) {
                    progress.blocked_action = None;
                }
                json!({"phase":"deny", "reason":reason})
            }
        };
        actions.commands.push(self.resolve_pending(&branch_id, &action_id, reply)?);
        Ok(())
    }

    fn defer_admit(&mut self, request: BeforeActionRequest, delay: u64, remaining: u8, admitted: bool) {
        if remaining != 0 && request.action_kind == ActionKind::ModelInference {
            self.deferred_admits.insert(
                (request.branch_id.clone(), request.action_id.clone()),
                DeferredAdmit { request, recheck_at_ms: now_ms().saturating_add(delay), remaining, admitted },
            );
        }
    }

    pub(super) fn recheck_eligible(&self, request: &BeforeActionRequest, admitted: bool) -> bool {
        request.action_kind == ActionKind::ModelInference && !self.is_stopping() && self.branches.get(&request.branch_id).is_some_and(|branch| {
            !branch.status.is_discarded() && !branch.yielded && branch.status != BranchStatus::Promoting
                && branch.active_actions.get(&request.action_id).is_some_and(|action| action.action_kind == ActionKind::ModelInference && action.started_at_ms.is_some())
        }) && (admitted || !self.chances.values().any(|chance| {
            chance.parent_branch_id == request.branch_id && chance.operation_id == request.action_id
        }))
    }

    fn complete_mid_inference_admit(
        &mut self,
        request: BeforeActionRequest,
        remaining: u8,
        admitted: bool,
        result: Result<ControlResult, String>,
        actions: &mut ControlActions,
    ) -> io::Result<()> {
        actions.action_policy_applied = true;
        actions.admit_policy_applied = true;
        let outcome = match result {
            Ok(ControlResult::MidInferenceAdmit(outcome)) => outcome,
            Err(error) => {
                actions.records.push(json!({
                    "message": "policy_error",
                    "decision": "admit.check",
                    "reason": error,
                }));
                MidInferenceAdmitOutcome::GiveUp
            }
            _ => unreachable!(),
        };
        match outcome {
            MidInferenceAdmitOutcome::Admit { rule_name, recheck_after_ms } => {
                let chance_id = self.admit_chance(
                    &request.branch_id,
                    &request.action_id,
                    &request.name,
                    Some(rule_name),
                    request.arguments.clone(),
                    request.checkpoint.clone(),
                    Some(now_ms()),
                )?;
                self.change_authority_state(&chance_id, AuthorityState::Fetching)?;
                if let Some(delay) = recheck_after_ms {
                    self.defer_admit(request, delay, remaining.saturating_sub(1), true);
                }
            }
            MidInferenceAdmitOutcome::Defer { recheck_after_ms } => {
                self.defer_admit(request, recheck_after_ms, remaining.saturating_sub(1), admitted);
            }
            MidInferenceAdmitOutcome::GiveUp => {}
        }
        Ok(())
    }

    /// Handles `RuntimeEvent::ForkPointReached` from the Runtime.
    /// Enforces Invariant 5 (Zero-Leak Ownership): any `forked_env_id` arriving
    /// without an active lease in `pending_deferred_forks` (or for an inactive/finished
    /// action) is immediately scheduled for synchronous discard.
    pub fn on_fork_point_reached(
        &mut self,
        environment_id: &str,
        identity: &crate::protocol::contract::ExecutionIdentity,
        forked_env_id: String,
    ) -> io::Result<ControlActions> {
        let mut actions = ControlActions::default();
        // The runtime identity predates any promotion onto this environment.
        let branch = self.branch_id_for_environment(environment_id).map(str::to_owned);
        let action_id = identity.action_id.as_str();
        let Some((branch_id, lease)) = branch.and_then(|branch_id| {
            let key = (branch_id, action_id.to_owned());
            self.pending_deferred_forks.remove(&key).map(|lease| (key.0, lease))
        }) else {
            self.schedule(ControlOperation::DiscardDeferredFork(forked_env_id), &mut actions);
            return Ok(actions);
        };
        let branch_eligible = !self.is_stopping()
            && self.branches.get(&branch_id).is_some_and(|branch| {
                !branch.status.is_discarded()
                    && !branch.yielded
                    && branch.status != BranchStatus::Promoting
                    && branch.active_actions.contains_key(action_id)
            })
            && !self.chances.values().any(|chance| {
                chance.parent_branch_id == branch_id && chance.operation_id == action_id
            });
        if !branch_eligible {
            self.schedule(ControlOperation::DiscardDeferredFork(forked_env_id), &mut actions);
            return Ok(actions);
        }
        let chance_id = self.admit_chance(
            &branch_id,
            action_id,
            &lease.name,
            Some(lease.rule_name),
            lease.arguments,
            lease.checkpoint,
            Some(lease.timestamp_ms),
        )?;
        let chance = self.chance_mut(&chance_id)?;
        chance.deferred_fork_env_id = Some(forked_env_id);
        chance.deferred_forked = true;
        self.change_authority_state(&chance_id, AuthorityState::Fetching)?;
        Ok(actions)
    }

    /// Returns `Some((w_post, complete_post))` if `chance_id` was created via a
    /// mid-action deferred fork. Fail-closed: missing or malformed `action_writes_post_fork`
    /// yields `complete_post = false`.
    pub(crate) fn deferred_fork_post_writes(
        &self, chance_id: &str, ignore_globs: &[String],
    ) -> Option<(BTreeSet<String>, bool)> {
        let chance = self.chances.get(chance_id)?;
        if !chance.deferred_forked {
            return None;
        }
        let Some(post) = chance
            .authority_evidence
            .as_ref()
            .and_then(|ev| ev.get("action_writes_post_fork"))
        else {
            return Some((BTreeSet::new(), false));
        };
        let truncated = post.get("truncated").and_then(Value::as_bool).unwrap_or(true);
        let mut paths = BTreeSet::new();
        let mut complete = !truncated;
        if let Some(entries) = post.get("paths").and_then(Value::as_array) {
            for entry in entries {
                if let Some(path) = entry.as_str()
                    && metrics::valid_path(path, false)
                {
                    paths.insert(path.to_owned());
                } else {
                    complete = false;
                }
            }
        } else {
            complete = false;
        }
        super::conflict::filter_ignored_paths(&mut paths, ignore_globs);
        Some((paths, complete))
    }

    fn progress_deferred_admits(&mut self, actions: &mut ControlActions) -> io::Result<()> {
        let now = now_ms();
        let due: Vec<(String, String)> = self
            .deferred_admits
            .iter()
            .filter(|((branch_id, action_id), deferred)| {
                deferred.recheck_at_ms <= now
                    && self.recheck_eligible(&deferred.request, deferred.admitted)
                    && !self.work_operations().any(|work| {
                        matches!(
                            work,
                            ControlOperation::EvaluateMidInferenceAdmit(req, ..)
                                if req.branch_id == *branch_id && req.action_id == *action_id
                        )
                    })
            })
            .map(|(key, _)| key.clone())
            .collect();
        for key in due {
            let Some(deferred) = self.deferred_admits.remove(&key) else { continue };
            self.schedule(ControlOperation::EvaluateMidInferenceAdmit(
                deferred.request, deferred.remaining, deferred.admitted,
            ), actions);
        }
        Ok(())
    }

    /// Discard a candidate and release a parked Authority boundary that it was the
    /// last pending yield of. The Agent's discard receipt only confirms the session;
    /// Authority does not wait for it.
    fn discard_candidate_and_release(
        &mut self,
        branch_id: &str,
        why: DiscardedReason,
        reason: &str,
        actions: &mut ControlActions,
    ) -> io::Result<()> {
        actions
            .commands
            .extend(self.discard_candidate(branch_id, why, reason)?);
        self.flush_model_admission(actions)
    }

    fn has_pending_yield(&self, parent: &str) -> bool {
        self.branches.values().any(|candidate| {
            if self.chance_parent(candidate) != Some(parent) {
                return false;
            }
            if candidate.yielded {
                return (candidate.is_decidable() || candidate.status == BranchStatus::Blocked(BlockedReason::Rebalanced))
                    && (candidate.preempted || self.yield_pending(&candidate.branch_id));
            }
            candidate.yield_boundary_results.is_some()
                && (self.candidate_due(&candidate.branch_id)
                    || self.work_operations().any(|work| work.validates_candidate(&candidate.branch_id)))
        })
    }

    fn authority_policy_version(&self) -> (u64, Option<u64>) {
        let policy = self.authority_branch_id.as_ref().and_then(|id| self.branches.get(id))
            .map(|branch| branch.prediction_version);
        (self.authority_version, policy)
    }

    fn selection_versions(&self, id: &str) -> Option<(u64, u64)> {
        let chance = self.chances.get(id)?;
        let parent = self.branches.get(&chance.parent_branch_id)?;
        Some((parent.version, chance.version))
    }

    fn validation_versions(&self, id: &str) -> Option<ValidationVersions> {
        let candidate = self.branches.get(id)?;
        let chance = self.chances.get(candidate.chance_id.as_ref()?)?;
        let parent = self.branches.get(self.chance_parent(candidate)?)?;
        let reuse_boundary = self.tool_reuse_boundary(candidate).is_some();
        let reuse_pool = reuse_boundary.then(|| {
            use std::hash::{DefaultHasher, Hash, Hasher};
            let mut hash = DefaultHasher::new();
            self.sibling_tool_sources(candidate).for_each(|(branch, fact)| {
                (branch, &fact.action_id, fact.timestamp_ms).hash(&mut hash);
            });
            hash.finish()
        });
        let sibling_outputs = {
            use std::hash::{DefaultHasher, Hash, Hasher};
            let mut hash = DefaultHasher::new();
            self.sibling_outputs(candidate).for_each(|branch| {
                (&branch.branch_id, branch.status.status_fields().0, self.is_candidate_finished(branch)).hash(&mut hash);
                if let Some(fact) = self.candidate_model_fact(&branch.branch_id) {
                    (&fact.action_id, fact.timestamp_ms).hash(&mut hash);
                }
            });
            Some(hash.finish())
        };
        Some(ValidationVersions {
            authority: self.authority_version,
            candidate: candidate.version,
            parent: parent.version,
            chance: chance.version,
            reuse_pool,
            sibling_outputs,
            reuse_claims: self.pending_tool_reuse.get(&parent.branch_id)
                .filter(|_| candidate.yielded && reuse_boundary)
                .map(|pending| pending.claimed_targets.len()),
        })
    }

    pub(super) fn validation_deferred(&self, candidate: &str, saved: &DeferredValidation) -> bool {
        matches!(saved, DeferredValidation::Match(versions) if *versions == self.validation_versions(candidate))
    }

    pub(in crate::control_plane) fn cached_match(&self, candidate: &str) -> Option<&MatchOutcome> {
        let cached = self.branches.get(candidate)?.cached_match.as_ref()?;
        (cached.versions.is_some() && cached.versions == self.validation_versions(candidate))
            .then_some(&cached.outcome)
    }

    fn has_fresh_match(&self, candidate: &str) -> bool {
        self.cached_match(candidate).is_some()
    }

    pub fn complete_work(
        &mut self,
        id: u64,
        result: Result<ControlResult, String>,
    ) -> io::Result<ControlActions> {
        use sha2::{Digest, Sha256};
        let fingerprint: [u8; 32] =
            Sha256::digest(serde_json::to_vec(&result).expect("control results serialize")).into();
        let mut actions = ControlActions::default();
        let Some(PendingWork { operation: work, dependencies }) = self.pending_work.remove(&id) else {
            if self
                .completed_work
                .get(&id)
                .is_some_and(|first| first != &fingerprint)
            {
                self.pending_records.push(json!({
                    "message": "feedback_conflict", "work_id": id,
                    "reason": "conflicting complete_work feedback"
                }));
            }
            return Ok(actions);
        };
        self.completed_work.insert(id, fingerprint);
        while self.completed_work.len() > 256 {
            self.completed_work.pop_first();
        }
        if self.work_context_expired(&work, &dependencies) {
            if let ControlOperation::Predict(tool) = &work
                && self.chance_is(&tool.chance_id, &ChanceStage::Running)
                && self.chance_waiting_live(self.chance(&tool.chance_id)?)
            {
                self.schedule(work, &mut actions);
                return Ok(actions);
            }
            self.discard_expired_validation(&work, &mut actions)?;
            return Ok(actions);
        }
        if matches!(&work, ControlOperation::EvaluateMidInferenceAdmit(request, _, admitted) if !self.recheck_eligible(request, *admitted)) {
            return Ok(actions);
        }
        // Filter against the versions used for evaluation before applying its own writes.
        let (work, result) = self.filter_work_results(work, result, &dependencies);
        let result = match result {
            Ok(ControlResult::WithPolicyState { result, updates }) => {
                for (branch, patch) in updates {
                    if self.branches.get(&branch).is_some_and(|record| {
                        !record.status.is_discarded()
                            && patch
                                .iter()
                                .any(|(key, value)| record.policy_state.get(key) != Some(value))
                    }) {
                        self.prediction_mut(&branch)?.policy_state.extend(patch);
                    }
                }
                Ok(*result)
            }
            other => other,
        };
        match work {
            ControlOperation::EvaluateBeforeAction(request) => self.complete_before_action(request, result, &mut actions)?,
            ControlOperation::EvaluateMidInferenceAdmit(request, remaining, admitted) => self.complete_mid_inference_admit(request, remaining, admitted, result, &mut actions)?,
            ControlOperation::Select(ids) => {
                self.complete_select(ids, result, &mut actions)?;
            }
            ControlOperation::Predict(tool) => {
                self.complete_predict(tool, result, &mut actions)?;
            }
            ControlOperation::Launch(tool) => {
                self.complete_launch(tool, result, &mut actions)?;
            }
            ControlOperation::Mark(tool) => {
                match result {
                    Ok(ControlResult::Mark(mark)) => self.chance_mut(&tool.chance_id)?.base_mark_id = mark,
                    Err(reason) => {
                        actions.records.push(json!({"message":"runtime_operation_failed", "chance_id":tool.chance_id,"reason":reason}));
                        if !self.chance(&tool.chance_id)?.stage.is_terminal() {
                            self.change_chance_stage(&tool.chance_id, ChanceStage::Discarded(DiscardedReason::Failed), "Cannot mark Environment")?;
                        }
                    }
                    _ => unreachable!(),
                }
                if self.chance_waiting_live(self.chance(&tool.chance_id)?) {
                    self.authorize_authority(&tool.chance_id, &mut actions)?;
                }
            }
            ControlOperation::ReleaseMark(branch, _) => {
                if let Err(reason) = result {
                    actions.records.push(json!({"message":"runtime_operation_failed", "branch_id":branch,"reason":reason}));
                }
            }
            ControlOperation::DiscardDeferredFork(env_id) => {
                if let Err(reason) = result {
                    actions.records.push(json!({"message":"runtime_operation_failed", "environment_id":env_id,"reason":reason}));
                }
            }
            ControlOperation::Rebalance => {
                self.complete_rebalance(result, &mut actions)?;
            }
            ControlOperation::Establish(command) => {
                let AgentCommand::StartCandidate { branch_id, .. } = command.as_ref() else {
                    return Err(io::Error::other(
                        "establishment work is missing a StartCandidate command",
                    ));
                };
                let branch = branch_id.clone();
                self.complete_establish(*command, result, &mut actions, &branch)?;
            }
            ControlOperation::SessionToolMatch(parent, model) => {
                let Some(pending) = self.pending_tool_reuse.get(&parent).filter(|pending| {
                    pending.model_action_id == model
                }) else { return Ok(actions); };
                let mut targets = BTreeSet::new();
                let mut reuse = Vec::new();
                if let Ok(ControlResult::Match(outcome)) = result {
                    for mut mapping in outcome.reusable_tools.into_iter().filter_map(|raw| serde_json::from_value::<ToolReuse>(raw).ok()) {
                        if mapping.valid_sources(&parent)
                            && mapping.arguments.is_some() == mapping.output_position.is_some()
                            && mapping.model_action_id.as_deref().is_none_or(|id| id == model)
                            && !pending.claimed_targets.contains(&mapping.target_action_id)
                            && pending.tool_calls.iter().filter(|call| call["id"] == mapping.target_action_id).count() == 1
                            && mapping.source_ids(&parent).all(|(branch, action)| self.session_reusable_tools.iter().any(|tool| tool.branch_id == branch && tool.action_id == action))
                            && targets.insert(mapping.target_action_id.clone())
                        {
                            mapping.model_action_id = Some(model.clone());
                            reuse.push(mapping);
                        }
                    }
                }
                self.pending_tool_reuse.get_mut(&parent).unwrap().session_matched = true;
                if reuse.is_empty() {
                    self.flush_tool_reuse(&mut actions)?;
                    return Ok(actions);
                }
                let pending = self.pending_tool_reuse.remove(&parent).unwrap();
                if !self.is_stopping() && self.authority_branch_id.as_deref() == Some(&parent)
                    && self.branches.get(&parent).is_some_and(|branch| branch.status.is_live_authority())
                    && pending.release_needed
                {
                    actions.commands.push(self.resolve_pending(&parent, &model, json!({"phase":"continue", "reuse_tool_result":reuse}))?);
                }
            }
            ControlOperation::Match(candidate) => {
                self.complete_match(candidate, result, &mut actions)?;
            }
            ControlOperation::Dispose(parent_branch_id, entries) => {
                self.complete_dispose(id, parent_branch_id, entries, result, &mut actions)?;
            }
            ControlOperation::SuspendAcceptance(candidate) => {
                if result.is_ok() {
                    let Some(PendingAcceptance { branch_id, interrupted, reuse_source_branches, stage: AcceptanceStage::Suspending(request) }) = self.pending_acceptance.take()
                        .filter(|pending| pending.branch_id == candidate)
                    else {
                        return Err(io::Error::other("acceptance target paused without a pending acceptance"));
                    };
                    let part = matches!(request.kind, AcceptanceKind::Part(_));
                    self.pending_acceptance = Some(PendingAcceptance {
                        branch_id,
                        interrupted,
                        reuse_source_branches,
                        stage: AcceptanceStage::Preparing { request, acknowledged: false },
                    });
                    if !self.is_stopping() {
                        if interrupted {
                            actions.commands.extend(self.cancel_acceptance(
                                &candidate,
                                "Execution interrupted before acceptance",
                            )?);
                        } else if self.transfer_target(self.branch(&candidate)?, part).is_some() {
                            actions
                                .commands
                                .push(self.make_prepare_acceptance(&candidate, true, part)?);
                        } else {
                            actions.commands.extend(self.cancel_acceptance(
                                &candidate,
                                "Acceptance target is no longer eligible",
                            )?);
                        }
                    }
                } else if let Err(reason) = result {
                    let parent = self.chance_parent(self.branch(&candidate)?).map(str::to_owned);
                    if parent
                        .as_deref()
                        .is_some_and(|p| self.authority_branch_id.as_deref() != Some(p))
                    {
                        self.fail_acceptance(
                            parent.as_deref(),
                            Some(&candidate),
                            io::Error::other(reason),
                            &mut actions,
                        )?;
                    } else {
                        actions
                            .commands
                            .extend(self.cancel_acceptance(&candidate, &reason)?);
                    }
                }
            }
            ControlOperation::ResumeAcceptance(parent) => {
                self.pending_acceptance = None;
                if let Err(reason) = result {
                    self.fail_acceptance(
                        Some(&parent),
                        None,
                        io::Error::other(reason),
                        &mut actions,
                    )?;
                } else if !self.is_stopping()
                    && self
                        .branches
                        .get(&parent)
                        .is_some_and(|branch| !branch.status.is_discarded())
                {
                    actions.commands.push(self.make_cancel_acceptance(&parent)?);
                }
            }
            ControlOperation::Promote(candidate, record) => {
                self.complete_promote(candidate, record, result, &mut actions)?;
            }
            ControlOperation::ObserveEffect { branch_id, action_id, .. } => {
                if let Err(reason) = result {
                    actions.records.push(json!({
                        "message": "runtime_operation_failed",
                        "branch_id": branch_id,
                        "action_id": action_id,
                        "reason": reason,
                    }));
                }
            }
            ControlOperation::Cleanup(branch) => {
                self.complete_cleanup(
                    &branch,
                    result,
                    &mut actions,
                )?;
            }
        }
        Ok(actions)
    }

    fn work_context_expired(&self, work: &ControlOperation, dependencies: &WorkDependencies) -> bool {
        match (work, dependencies) {
            (_, WorkDependencies::Select(policy, _) | WorkDependencies::Rebalance(policy, _)) => {
                *policy != self.authority_policy_version()
            }
            (ControlOperation::Predict(tool), WorkDependencies::Predict(capabilities, branch, authority)) => {
                *capabilities != self.capability_revision || *authority != self.authority_version
                    || self.branches.get(&tool.branch_id).is_none_or(|record| {
                        record.prediction_version != *branch || !record.status.is_live_authority() && !record.status.is_live_candidate()
                    })
                    || !self.chance_is(&tool.chance_id, &ChanceStage::Running)
            }
            (ControlOperation::Launch(tool), WorkDependencies::Launch(branch, chance, candidates)) => {
                *candidates != self.candidate_version
                    || self.branches.get(&tool.branch_id).map(|record| record.version) != Some(*branch)
                    || self.chances.get(&tool.chance_id).map(|record| record.version) != Some(*chance)
            }
            (ControlOperation::Match(id), WorkDependencies::Match(versions)) => {
                versions.is_none() || *versions != self.validation_versions(id)
            }
            (ControlOperation::Dispose(_, entries), WorkDependencies::Dispose(versions)) => {
                entries.iter().any(|id| {
                    let saved = versions.get(id).copied().flatten();
                    saved.is_none() || saved != self.validation_versions(id)
                })
            }
            _ => false,
        }
    }

    fn filter_work_results(
        &mut self,
        mut work: ControlOperation,
        mut result: Result<ControlResult, String>,
        dependencies: &WorkDependencies,
    ) -> (ControlOperation, Result<ControlResult, String>) {
        let output = match &mut result {
            Ok(ControlResult::WithPolicyState { result, .. }) => Some(result.as_mut()),
            Ok(result) => Some(result),
            Err(_) => None,
        };
        match (&mut work, dependencies) {
            (ControlOperation::Select(ids), WorkDependencies::Select(_, versions)) => {
                let unchanged = |id: &String| versions.get(id).copied().is_some_and(|saved| {
                    self.selection_versions(id) == Some(saved)
                });
                let scheduled = ids.len();
                ids.retain(unchanged);
                if let Some(ControlResult::Selected(selected)) = output {
                    selected.retain(unchanged);
                }
                if ids.len() != scheduled {
                    self.select_epoch = None;
                }
            }
            (_, WorkDependencies::Rebalance(_, versions)) => {
                if let Some(ControlResult::Rebalance(entries)) = output {
                    entries.retain(|(id, _)| versions.get(id).is_some_and(|saved| {
                        self.branches.get(id).is_some_and(|branch| branch.version == *saved)
                    }));
                }
            }
            _ => {}
        }
        (work, result)
    }

    fn tool_pending(&self, chance_id: &str) -> io::Result<ToolPending> {
        let chance = self.chance(chance_id)?;
        Ok(ToolPending {
            chance_id: chance.chance_id.clone(),
            branch_id: chance.parent_branch_id.clone(),
            operation_id: chance.operation_id.clone(),
            tool_name: chance.tool_name.clone(),
            arguments: chance.arguments.clone(),
        })
    }

    fn chance_is(&self, chance_id: &str, stage: &ChanceStage) -> bool {
        self.chances
            .get(chance_id)
            .is_some_and(|chance| &chance.stage == stage && self.chance_waiting_live(chance))
    }

    /// Unselected Chances stay Pending while the authority fetches the real tool result.
    fn complete_select(
        &mut self,
        ids: Vec<String>,
        result: Result<ControlResult, String>,
        actions: &mut ControlActions,
    ) -> io::Result<()> {
        let selected = match result {
            Ok(ControlResult::Selected(selected)) => selected,
            Err(error) => {
                for id in ids {
                    if self.chance_is(&id, &ChanceStage::Pending) {
                        actions.records.push(
                            json!({"message":"policy_error", "chance_id":id, "reason":error}),
                        );
                        self.change_chance_stage(
                            &id,
                            ChanceStage::Discarded(DiscardedReason::Failed),
                            "select failed",
                        )?;
                        self.authorize_authority(&id, actions)?;
                    }
                }
                return Ok(());
            }
            _ => unreachable!(),
        };
        for id in &selected {
            if ids.contains(id) && self.chance_is(id, &ChanceStage::Pending) {
                self.change_chance_stage(id, ChanceStage::Running, "Selected")?;
                let tool = self.tool_pending(id)?;
                self.schedule(ControlOperation::Predict(tool), actions);
            }
        }
        let same_epoch = self.select_epoch == Some(self.epoch);
        for id in ids.iter().filter(|id| !selected.contains(id)) {
            if self.chance_is(id, &ChanceStage::Pending)
                && self.chance(id)?.authority == AuthorityState::NotRequested
            {
                if self.launch_for(self.chance(id)?) == Launch::Builtin(LaunchMode::Absent) {
                    self.change_chance_stage(id, ChanceStage::Discarded(DiscardedReason::NotSelected), "Not selected and launch is absent")?;
                }
                self.authorize_authority(id, actions)?;
            }
        }
        // Starting Authority leaves the same selectable frontier and candidate count.
        if same_epoch && selected.is_empty() {
            self.select_epoch = Some(self.epoch);
        }
        Ok(())
    }

    fn complete_predict(
        &mut self,
        tool: ToolPending,
        result: Result<ControlResult, String>,
        actions: &mut ControlActions,
    ) -> io::Result<()> {
        let chance_id = tool.chance_id.as_str();
        if !self.chance_is(chance_id, &ChanceStage::Running) {
            return Ok(());
        }
        match result {
            Ok(ControlResult::Abstain(reason)) => {
                if self.chance(chance_id)?.branch_ids.is_empty() {
                    self.change_chance_stage(chance_id, ChanceStage::Discarded(DiscardedReason::NotSelected),
                        reason.as_deref().unwrap_or("Policy abstained"))?;
                }
                self.authorize_authority(chance_id, actions)?;
            }
            Ok(ControlResult::Predictions(predictions)) => {
                let rule_name = self.chance(chance_id)?.rule_name.clone();
                for prediction in predictions {
                    let command = self.create_candidate(chance_id, rule_name.clone(), &prediction)?;
                    let child = match &command {
                        AgentCommand::StartCandidate { branch_id, .. } => branch_id.clone(),
                        _ => unreachable!(),
                    };
                    actions.records.push(json!({
                        "message": "candidate_created",
                        "branch_id": child,
                        "parent": tool.branch_id,
                        "chance_id": chance_id,
                        "fork_at": self.branches[&child].execution_position.transcript_index
                    }));
                    self.record_runtime_state(&child, RuntimeExecutionState::EnvironmentRequested)?;
                    if self.has_pending_effect_observation() {
                        self.pending_establishments.push(command);
                    } else {
                        self.schedule(ControlOperation::Establish(Box::new(command)), actions);
                    }
                }
            }
            Err(error) => {
                actions
                    .records
                    .push(json!({"message":"policy_error", "chance_id":chance_id, "reason":error}));
                self.change_chance_stage(
                    chance_id,
                    ChanceStage::Discarded(DiscardedReason::Failed),
                    "predict failed",
                )?;
                self.authorize_authority(chance_id, actions)?;
            }
            _ => unreachable!(),
        }
        Ok(())
    }

    fn complete_launch(
        &mut self,
        tool: ToolPending,
        result: Result<ControlResult, String>,
        actions: &mut ControlActions,
    ) -> io::Result<()> {
        let chance_id = tool.chance_id.as_str();
        let chance = self.chance(chance_id)?;
        let still_waiting = matches!(chance.stage, ChanceStage::Pending | ChanceStage::Running)
            && chance.authority == AuthorityState::NotRequested
            && self.chance_waiting_live(chance);
        match result {
            Ok(ControlResult::Launch(true)) if still_waiting => {
                if chance.speculation_kind == Some(ActionKind::ToolExecution) {
                    self.schedule(ControlOperation::Mark(tool), actions);
                } else {
                    self.authorize_authority(chance_id, actions)?;
                }
            }
            Ok(ControlResult::Launch(_)) => {}
            Err(error) => actions
                .records
                .push(json!({"message":"policy_error", "chance_id":chance_id, "reason":error})),
            _ => unreachable!(),
        }
        Ok(())
    }

    fn launch_for(&self, chance: &ChanceRecord) -> Launch {
        chance.rule_name.as_ref().and_then(|name| self.local_policy_rules.get(name))
            .copied().unwrap_or_default()
    }

    pub(crate) fn authorize_authority(&mut self, id: &str, actions: &mut ControlActions) -> io::Result<()> {
        let chance = self.chance(id)?;
        if chance.authority != AuthorityState::NotRequested || !self.chance_waiting_live(chance) {
            return Ok(());
        }
        let parent = chance.parent_branch_id.clone();
        if self.launch_for(chance) == Launch::Builtin(LaunchMode::Absent) {
            if chance.stage.is_terminal() {
                self.finish_chance_wait(id)?;
                actions.commands.push(self.make_abort_command(&parent)?);
            }
            return Ok(());
        }
        let operation = chance.operation_id.clone();
        self.release_authority(&parent, &operation, Some(id), actions)
    }

    fn release_authority(
        &mut self,
        parent: &str,
        operation: &str,
        chance: Option<&str>,
        actions: &mut ControlActions,
    ) -> io::Result<()> {
        if let Some(id) = chance
            && let Some(record) = self.chances.get_mut(id)
        {
            record.timing.finish_admit_wait(std::time::Instant::now());
        }
        let outcome = if let Some(id) = chance.filter(|id| {
            self.chances.get(*id).is_some_and(|chance| !chance.stage.is_terminal())
        }) {
            self.change_authority_state(id, AuthorityState::Fetching)?;
            json!({"phase":"execute"})
        } else {
            if let Some(id) = chance {
                self.finish_chance_wait(id)?;
            }
            json!({"phase":"execute", "speculation_skipped":true})
        };
        actions.commands.push(self.resolve_pending(parent, operation, outcome)?);
        if let Some(id) = chance {
            self.maybe_settle_not_selected(id)?;
        }
        Ok(())
    }

    /// `Blocked(Rebalanced)` requires an adapter hold receipt, even after a pause command.
    fn complete_rebalance(
        &mut self,
        result: Result<ControlResult, String>,
        actions: &mut ControlActions,
    ) -> io::Result<()> {
        let rebalance = match result {
            Ok(ControlResult::Rebalance(rebalance)) => rebalance,
            Err(error) => {
                actions.records.push(
                    json!({"message":"policy_error", "decision":"rebalance", "reason":error}),
                );
                return Ok(());
            }
            _ => unreachable!(),
        };
        if self.is_stopping() {
            return Ok(());
        }
        for (branch_id, action) in rebalance {
            let Some(status) = self.branches.get(&branch_id).map(|branch| branch.status) else {
                continue;
            };
            match (action.as_str(), status) {
                ("pause", BranchStatus::Running) => {
                    actions.commands.push(AgentCommand::Pause { branch_id })
                }
                ("resume", BranchStatus::Blocked(BlockedReason::Rebalanced)) => {
                    actions.commands.push(AgentCommand::Resume { branch_id })
                }
                ("preempt", status) if status.is_live_candidate() => {
                    let should_pause = self.branches.get(&branch_id).is_some_and(|b| {
                        !b.preempted
                            && (b.status == BranchStatus::Running
                                || (b.status == BranchStatus::Finished && b.execution_state.turn_active))
                    });
                    if let Ok(branch) = self.branch_mut(&branch_id)
                        && !branch.preempted
                    {
                        branch.preempted = true;
                        branch.deferred_validation = None;
                        self.epoch += 1;
                        self.select_epoch = None;
                        if should_pause {
                            actions.commands.push(AgentCommand::Pause { branch_id });
                        }
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn complete_establish(
        &mut self,
        mut command: AgentCommand,
        result: Result<ControlResult, String>,
        actions: &mut ControlActions,
        branch: &str,
    ) -> io::Result<()> {
        let result = match result {
            Ok(ControlResult::Environment(environment_id, access)) => self
                .bind_environment(branch, environment_id.clone())
                .map(|()| ControlResult::Environment(environment_id, access))
                .map_err(|error| error.to_string()),
            Ok(ControlResult::EnvironmentFailed(environment_id, reason)) => {
                self.bind_environment(branch, environment_id).map_or_else(
                    |error| Err(format!("{reason}: {error}")),
                    |()| Err(reason.clone()),
                )
            }
            other => other,
        };
        match result {
            Ok(ControlResult::Environment(environment_id, access)) => {
                if let AgentCommand::StartCandidate {
                    environment_id: target,
                    execution_access,
                    ..
                } = &mut command
                {
                    *target = Some(environment_id.clone());
                    if access.is_some() { *execution_access = access; }
                }
                self.record_runtime_state(branch, RuntimeExecutionState::Ready)?;
                let candidate = self.branch(branch)?;
                if !self.is_stopping() && candidate.status.is_live_candidate() {
                    actions.commands.push(command);
                }
            }
            Err(reason) => {
                self.record_runtime_state(branch, RuntimeExecutionState::Failed)?;
                actions.records.push(json!({"message":"runtime_operation_failed","branch_id":branch,"reason":reason}));
                self.discard_candidate_and_release(
                    branch,
                    DiscardedReason::Failed,
                    &format!("Runtime environment establishment failed: {reason}"),
                    actions,
                )?;
            }
            _ => unreachable!(),
        }
        Ok(())
    }

    pub(super) fn complete_tool_outcome(
        &mut self,
        tool: ToolPending,
        result: Result<ControlResult, String>,
        actions: &mut ControlActions,
    ) -> io::Result<()> {
        let ToolPending {
            chance_id,
            branch_id,
            operation_id,
            ..
        } = tool;
        let live = self
            .chances
            .get(&chance_id)
            .is_some_and(|chance| self.chance_waiting_live(chance));
        self.chance_mut(&chance_id)?.tool_continuation_pending |= live;
        let (outcome, evidence) = match result {
            Ok(ControlResult::Outcome(outcome, evidence)) => (outcome, evidence),
            Err(error) => {
                self.change_authority_state(&chance_id, AuthorityState::Unavailable)?;
                self.change_chance_stage(
                    &chance_id,
                    ChanceStage::Discarded(DiscardedReason::Failed),
                    "Authority value unavailable",
                )?;
                self.discard_chance_candidates(&chance_id, DiscardedReason::Failed,
                    "Authority value unavailable", actions)?;
                actions.records.push(json!({"message":"authority_tool_failed", "chance_id":chance_id,"reason":error}));
                if live {
                    self.finish_chance_wait(&chance_id)?;
                }
                return self.release_authority_continuation(&chance_id, actions);
            }
            _ => unreachable!(),
        };
        self.record_authority_outcome(&chance_id, outcome.clone(), Some(evidence.clone()))?;
        self.pending_events.push(TreeEvent::AuthorityToolOutcome {
            branch_id: branch_id.clone(),
            action_id: operation_id,
            evidence,
        });
        // Tool Candidates already own a Proposal, so they can run through validation.
        let chance = self.chance(&chance_id)?;
        if !chance.stage.is_terminal() && chance.branch_ids.is_empty() {
            self.change_chance_stage(
                &chance_id,
                ChanceStage::Discarded(DiscardedReason::NotSelected),
                "Authority value arrived without a candidate",
            )?;
        } else if !self.chance(&chance_id)?.stage.is_terminal() {
            self.change_chance_stage(
                &chance_id,
                ChanceStage::Resolving,
                "Authority value arrived",
            )?;
        }
        if live {
            self.finish_chance_wait(&chance_id)?;
        }
        if live && self.branch(&branch_id)?.status == BranchStatus::Blocked(BlockedReason::ExtentReached) {
            self.change_status(
                &branch_id,
                BranchStatus::Running,
                "Authority value delivered",
            )?;
        }
        self.release_authority_continuation(&chance_id, actions)
    }

    fn preserve_yielded_candidate_on_failed_model(&self, chance: &ChanceRecord, branch: &BranchRecord, why: DiscardedReason) -> bool {
        why == DiscardedReason::Failed
            && chance.speculation_kind == Some(ActionKind::ModelInference)
            && !self.is_stopping()
            && !self.task_finishing()
            && self.chance_parent(branch).is_some_and(|parent| {
                self.authority_branch_id.as_deref() == Some(parent)
                    && self.branches.get(parent).is_some_and(|parent| parent.status.is_live_authority())
            })
            && branch.yielded
    }

    pub(super) fn discard_chance_candidates(
        &mut self, id: &str, why: DiscardedReason, reason: &str, actions: &mut ControlActions,
    ) -> io::Result<()> {
        let chance = self.chance(id)?.clone();
        for branch in &chance.branch_ids {
            if self.branches.get(branch).is_some_and(|b| {
                b.status.is_live_candidate()
                    && self.chance_parent(b) == Some(chance.parent_branch_id.as_str())
                    && !self.preserve_yielded_candidate_on_failed_model(&chance, b, why)
            }) {
                self.discard_candidate_and_release(branch, why, reason, actions)?;
            }
        }
        Ok(())
    }

    pub(super) fn release_authority_continuation(&mut self, id: &str, actions: &mut ControlActions) -> io::Result<()> {
        self.release_authority_continuation_for(id, None, actions)
    }

    pub(super) fn release_authority_continuation_for(
        &mut self,
        id: &str,
        triggered_by: Option<&str>,
        actions: &mut ControlActions,
    ) -> io::Result<()> {
        let chance = self.chance(id)?;
        let model_pending = chance.speculation_kind == Some(ActionKind::ModelInference)
            && chance.authority == AuthorityState::Arrived
            && self.chance_waiting_live(chance);
        if !model_pending && !chance.tool_continuation_pending {
            return Ok(());
        }
        let parent = chance.parent_branch_id.clone();
        let operation = chance.operation_id.clone();
        let parent_retired = self.branch(&parent)?.status.is_discarded();
        let can_replace = self.has_replacement_candidate(chance, None);
        if parent_retired || chance.stage.is_terminal()
            || (chance.authority == AuthorityState::Arrived && !can_replace)
        {
            if !parent_retired {
                let send_continue = !model_pending || self.chance_releases_model_gate(chance);
                self.chance_mut(id)?.timing.finish_resolve_wait(std::time::Instant::now(), triggered_by);
                if send_continue {
                    actions.commands.push(self.resolve_pending(&parent, &operation, json!({"phase":"continue"}))?);
                }
            }
            self.chance_mut(id)?.tool_continuation_pending = false;
            if model_pending {
                self.finish_chance_wait(id)?;
            }
        }
        Ok(())
    }

    fn chance_releases_model_gate(&self, chance: &ChanceRecord) -> bool {
        !self.pending_tool_reuse.get(&chance.parent_branch_id).is_some_and(|pending| pending.owns(chance))
            && self.branches.get(&chance.parent_branch_id)
                .and_then(|branch| branch.action_facts.get(&chance.operation_id))
                .and_then(|fact| fact.evidence.as_ref())
                .and_then(|evidence| evidence["arbitration_waiting"].as_bool()) != Some(false)
    }

    fn has_replacement_candidate(&self, chance: &ChanceRecord, except: Option<&str>) -> bool {
        chance.branch_ids.iter().any(|id| {
            Some(id.as_str()) != except && self.branches.get(id).is_some_and(|branch| {
                !branch.yielded && (branch.status.is_live_candidate() || branch.status == BranchStatus::Promoting)
            })
        })
    }

    fn complete_match(
        &mut self,
        candidate: String,
        result: Result<ControlResult, String>,
        actions: &mut ControlActions,
    ) -> io::Result<()> {
        if let Ok(ControlResult::Match(MatchOutcome { audit: Some(audit), .. })) = &result {
            actions
                .records
                .push(json!({"message": "policy_audit", "branch_id": candidate, "audit": audit}));
        }
        if self.is_stopping()
            || self.task_terminating()
            || !self.branches.get(&candidate).is_some_and(BranchRecord::is_pending_candidate)
        {
            return Ok(());
        }
        let outcome = match result {
            Ok(ControlResult::Match(outcome)) => outcome,
            Err(error) => {
                actions.records.push(json!({
                    "message": "policy_error",
                    "decision": "match",
                    "branch_id": candidate,
                    "reason": error,
                }));
                MatchOutcome::failed(error)
            }
            _ => return Err(io::Error::other("unexpected match result")),
        };
        if let Some(speculation) = self.branches.get_mut(&candidate).and_then(|branch| branch.speculation.as_mut()) {
            speculation.record_validation_duration(outcome.validation_duration_ms);
        }
        self.cache_match(&candidate, outcome);
        actions.settlement_applied = true;
        Ok(())
    }

    pub(crate) fn cache_match(&mut self, candidate: &str, outcome: MatchOutcome) {
        let versions = self.validation_versions(candidate);
        if let Some(branch) = self.branches.get_mut(candidate) {
            branch.cached_match = Some(CachedMatch { versions, outcome });
        }
    }

    fn complete_dispose(
        &mut self,
        validation_id: u64,
        _parent_branch_id: String,
        entries: Vec<String>,
        result: Result<ControlResult, String>,
        actions: &mut ControlActions,
    ) -> io::Result<()> {
        for candidate in &entries {
            if let Some(branch) = self.branches.get_mut(candidate) {
                branch.cached_match = None;
            }
        }
        let mut by_branch: BTreeMap<String, ValidationOutcome> = BTreeMap::new();
        let cohort_error = match result {
            Ok(ControlResult::Dispositions(list)) => {
                for item in list {
                    by_branch.insert(item.branch_id, item.outcome);
                }
                None
            }
            Err(error) => Some(error),
            _ => return Err(io::Error::other("unexpected dispose result")),
        };

        let mut outcomes: Vec<(String, Result<ValidationOutcome, String>)> =
            Vec::with_capacity(entries.len());
        for candidate in entries {
            let entry_result = if let Some(error) = &cohort_error {
                Err(error.clone())
            } else if let Some(outcome) = by_branch.remove(&candidate) {
                Ok(outcome)
            } else {
                Err(format!("missing disposition for candidate {candidate}"))
            };
            outcomes.push((candidate, entry_result));
        }

        // Preserve opted-in siblings before reserving the winner. Their
        // retiring parent's gate must not be released as a side effect of Yield.
        // Other notification-only Salvage is delivered after the handoff.
        let promote_idx = outcomes.iter().position(|(_, res)| {
            matches!(
                res,
                Ok(ValidationOutcome {
                    intent: DispositionIntent::Promote { .. },
                    ..
                })
            )
        });
        if let Some(winner_idx) = promote_idx {
            let (winner_id, winner_outcome) = outcomes.remove(winner_idx);
            let winner = self.branch(&winner_id)?;
            if !winner.yielded && !winner.reattached && self.candidate_due(&winner_id) {
                let mut remaining = Vec::with_capacity(outcomes.len());
                for (sibling, outcome) in outcomes {
                    if matches!(&outcome, Ok(ValidationOutcome { intent: DispositionIntent::Yield(part, options), .. })
                        if options.survive_promotion && *part == PartialDisposition::default())
                    {
                        self.apply_single_disposition(validation_id, sibling, outcome, true, actions)?;
                    } else {
                        remaining.push((sibling, outcome));
                    }
                }
                outcomes = remaining;
            }
            let mut followups = Vec::new();
            for (sibling_id, sibling_outcome) in &outcomes {
                if !self.candidate_due(sibling_id) {
                    actions.settlement_partial = true;
                    continue;
                }
                if let Ok(ValidationOutcome { intent: DispositionIntent::Salvage(part), .. }) = sibling_outcome {
                    let mut results = part.results.clone();
                    if let Some(branch) = self.branches.get(sibling_id) {
                        let before = results.len();
                        results.retain(|r| !branch.yielded_action_ids.contains(&r.id));
                        actions.settlement_partial |= results.len() != before;
                    }
                    if !results.is_empty() {
                        followups.push(PostPromoteFollowup {
                            branch_id: sibling_id.clone(),
                            validation_id,
                            part: PartialDisposition { results, reuse: None, model_output: None },
                        });
                    }
                }
            }
            if !followups.is_empty() {
                self.pending_post_promote.insert(winner_id.clone(), followups);
            }
            self.apply_single_disposition(
                validation_id,
                winner_id.clone(),
                winner_outcome,
                false,
                actions,
            )?;
            let promoted_or_promoting = self.branches.get(&winner_id).is_some_and(|branch| {
                branch.status == BranchStatus::Promoting
                    || branch.status == BranchStatus::Promoted
                    || branch.role == BranchRole::Authority
            });
            if !promoted_or_promoting {
                self.pending_post_promote.remove(&winner_id);
                for (sibling_id, sibling_outcome) in outcomes {
                    self.apply_single_disposition(
                        validation_id,
                        sibling_id,
                        sibling_outcome,
                        false,
                        actions,
                    )?;
                }
            }
            return Ok(());
        }

        // Reserve real deliveries before a notification can release the shared
        // Authority gate, and before a donor can discard its cached result.
        let donors: BTreeSet<_> = outcomes.iter().flat_map(|(candidate, result)| {
            let mappings = match result {
                Ok(ValidationOutcome { intent: DispositionIntent::Salvage(part) | DispositionIntent::Yield(part, _), .. }) => part.reuse.as_deref().unwrap_or_default(),
                _ => &[],
            };
            mappings.iter().flat_map(|mapping| mapping.source_ids(candidate))
                .filter(move |(source, _)| *source != candidate).map(|(source, _)| source.to_owned())
        }).collect();
        outcomes.sort_by_key(|(candidate, res)| match res {
            Ok(ValidationOutcome {
                intent: DispositionIntent::Salvage(part) | DispositionIntent::Yield(part, _),
                ..
            }) if part.reuse.is_some()
                || part.model_output.is_some()
                || part.results.iter().any(|r| !r.files.is_empty()) => 0u8,
            _ if donors.contains(candidate) => 3,
            Ok(ValidationOutcome { intent: DispositionIntent::Salvage(_) | DispositionIntent::Yield(..), .. }) => 2,
            _ => 1,
        });
        for (candidate, outcome) in outcomes {
            self.apply_single_disposition(
                validation_id,
                candidate,
                outcome,
                false,
                actions,
            )?;
        }
        Ok(())
    }

    fn apply_single_disposition(
        &mut self,
        validation_id: u64,
        candidate: String,
        result: Result<ValidationOutcome, String>,
        preserve_for_promotion: bool,
        actions: &mut ControlActions,
    ) -> io::Result<()> {
        if let Ok(ValidationOutcome { audit: Some(audit), .. }) = &result {
            actions
                .records
                .push(json!({"message": "policy_audit", "branch_id": candidate, "audit": audit}));
        }
        if self.is_stopping()
            || self.task_terminating()
            || !self.candidate_due(&candidate)
        {
            actions.settlement_partial = true;
            return Ok(());
        }
        let (outcome, error) = match result {
            Ok(mut outcome) => {
                let err = outcome.policy_error.take();
                (outcome, err)
            }
            Err(error) => {
                actions.records.push(json!({
                    "message": "policy_error",
                    "decision": "dispose",
                    "branch_id": candidate,
                    "reason": error,
                }));
                (
                    ValidationOutcome {
                        compatible: false,
                        verdict: "incompatible".into(),
                        validated_at_ms: None,
                        validation_duration_ms: None,
                        intent: DispositionIntent::Discard { notification: None },
                        audit: None,
                        policy_error: None,
                    },
                    Some(error),
                )
            }
        };
        let ValidationOutcome { compatible, verdict, validated_at_ms, validation_duration_ms, mut intent, .. } = outcome;
        if let Some(speculation) = self.branches.get_mut(&candidate).and_then(|branch| branch.speculation.as_mut()) {
            speculation.record_validation_duration(validation_duration_ms);
        }
        let branch = self.branch(&candidate)?;
        if let DispositionIntent::Salvage(part) | DispositionIntent::Yield(part, _) = &mut intent {
            part.results.retain(|result| !branch.yielded_action_ids.contains(&result.id));
            if let Some(reuse) = &mut part.reuse {
                reuse.retain(|mapping| !mapping.source_ids(&candidate).any(|(source, action)| {
                    source == candidate && branch.yielded_action_ids.contains(action)
                }));
                if reuse.is_empty() {
                    part.reuse = None;
                }
            }
            if matches!(&intent, DispositionIntent::Salvage(part) if part.results.is_empty() && part.model_output.is_none() && part.reuse.is_none()) {
                intent = DispositionIntent::Discard { notification: None };
            }
        }
        let Some(chance_id) = branch.chance_id.clone() else {
            actions.settlement_partial = true;
            return Ok(());
        };
        let branch = self.branch(&candidate)?;
        actions.settlement_applied = true;
        let proposal = self.branch_proposal(&candidate).cloned();
        let salvage = matches!(intent, DispositionIntent::Salvage(_));
        let cross_boundary = self.cross_boundary_tool_reuse_due(branch);
        let cross_boundary_salvage = cross_boundary && matches!(&intent,
            DispositionIntent::Salvage(part) if part.reuse.as_deref().is_some_and(|reuse| self.valid_tool_reuse(branch, reuse)));
        if cross_boundary {
            let parent_id = self.chance_parent(self.branch(&candidate)?).map(str::to_owned);
            if let Some(pending) = parent_id.as_deref().and_then(|p| self.pending_tool_reuse.get_mut(p)) {
                pending.evaluated_candidates.insert(candidate.clone());
            } else if let Some(parent) = parent_id.as_deref()
                && let Some(chance_id) = self.lazy_tool_reuse_chance(parent).map(|chance| chance.chance_id.clone())
                && let Some(chance) = self.chances.get_mut(&chance_id)
            {
                chance.lazy_evaluated_candidates.insert(candidate.clone());
            }
        }
        let branch = self.branch(&candidate)?;
        let yielded = branch.yielded;
        let preempted = branch.preempted;
        let unbound = branch.environment_id.is_none();
        let compatible = compatible && !preempted && self.can_promote_unclosed(branch);
        let stopped = self.candidate_execution_retired(branch);
        let mut record = ValidationRecord {
            validation_id,
            branch_id: candidate.clone(),
            hypothesis: proposal.as_ref().and_then(|proposal| proposal.payload.clone()),
            verdict: verdict.as_str().to_owned(),
            policy_error: error,
            accepted: compatible,
            notification: None,
        };
        let delivery_start = actions.commands.len();
        if let DispositionIntent::Yield(part, options) = &intent
            && (!self.task_finishing() || yielded)
            && !preempted
            && (part.reuse.is_some() || part.results.iter().any(|result| !result.files.is_empty()))
            && part.reuse.as_deref().is_none_or(|reuse| self.valid_tool_reuse(branch, reuse))
            && !unbound && self.can_accept(&candidate, true, false)
        {
            record.accepted = false;
            return self.request_candidate_acceptance(candidate, &chance_id, None,
                AcceptanceKind::Part(part.clone()), true, record, options.clone(), actions);
        }
        if let DispositionIntent::Yield(part, options) = &intent
            && (!self.task_finishing() || yielded)
            && !preempted
            && part.reuse.is_none() && part.results.iter().all(|result| result.files.is_empty())
            && (preserve_for_promotion || self.apply_partial_delivery(&candidate, &chance_id, part, true, true, actions)?)
        {
            let mut options = options.clone();
            if preserve_for_promotion {
                options.authority_results.clear();
                self.branch_mut(&candidate)?.yielded = true;
            }
            if !yielded || !part.results.is_empty() {
                let mut record = json!(record);
                record["disposition"] = json!("Yield");
                record["part"] = part.ledger("Yield");
                record_delivery_target(&mut record, &actions.commands[delivery_start..]);
                actions.records.push(record);
            }
            let resumed = self.apply_yield_options(&candidate, options, &mut actions.commands)?;
            let keep_stopped_assets = !self.task_finishing()
                && !self.branches[&candidate].preempted
                && self.has_reusable_tool_assets(&self.branches[&candidate]);
            if self.task_finishing() || (stopped && !resumed && !keep_stopped_assets && !preserve_for_promotion) {
                self.discard_candidate_and_release(
                    &candidate,
                    DiscardedReason::MatchRejected,
                    "Candidate stopped after Yield",
                    actions,
                )?;
            } else {
                let snapshot = self.yield_validation_snapshot(&candidate);
                self.branches.get_mut(&candidate).unwrap().deferred_validation = Some(snapshot);
            }
            return Ok(());
        }
        // A retired or non-winner candidate can hand off notifications without reopening acceptance.
        if let DispositionIntent::Salvage(part) = &intent
            && (yielded || unbound || !compatible) && part.reuse.is_none() && part.model_output.is_none()
            && part.results.iter().all(|result| result.files.is_empty())
            && self.apply_partial_delivery(&candidate, &chance_id, part, false, true, actions)?
        {
            let mut record = json!(record);
            record["disposition"] = json!("Salvage");
            record["part"] = part.ledger("Salvage");
            record_delivery_target(&mut record, &actions.commands[delivery_start..]);
            actions.records.push(record);
            self.queue_disposition_settlement(&candidate, false, "Salvage")?;
            self.discard_candidate_and_release(
                &candidate,
                if preempted { DiscardedReason::BudgetExhausted } else { DiscardedReason::MatchRejected },
                "Delivered remaining candidate results",
                actions,
            )?;
            return Ok(());
        }
        if yielded
            && !stopped
            && !preempted
            && !cross_boundary_salvage
            && !matches!(intent, DispositionIntent::Promote { .. } | DispositionIntent::Discard { .. })
            && record.policy_error.is_none()
            && verdict != ValidationVerdict::Discard
        {
            let progress = self.yield_progress(&candidate);
            self.branches
                .get_mut(&candidate)
                .unwrap()
                .deferred_validation = Some(progress);
            return Ok(());
        }
        if !yielded && !preempted && proposal.is_some() && matches!(intent, DispositionIntent::Wait) {
            let snapshot = DeferredValidation::Match(self.validation_versions(&candidate));
            self.branches
                .get_mut(&candidate)
                .unwrap()
                .deferred_validation = Some(snapshot);
            return Ok(());
        }
        self.branches
            .get_mut(&candidate)
            .unwrap()
            .deferred_validation = None;
        let Some(proposal) = proposal else {
            let record = json!({
                "branch_id": candidate,
                "hypothesis": Value::Null,
                "verdict": "incompatible",
                "policy_error": Value::Null,
                "disposition": "Discard"
            });
            self.discard_candidate_and_release(
                &candidate,
                DiscardedReason::Failed,
                "Candidate did not produce a Proposal before validation",
                actions,
            )?;
            actions.records.push(record);
            return Ok(());
        };
        if !preempted && record.policy_error.is_none() && !yielded {
            self.record_validation(
                &chance_id,
                &proposal.proposal_id,
                validation_id,
                validated_at_ms,
            );
        }
        if let DispositionIntent::Salvage(part) = &intent
            && part.results.is_empty()
            && let Some(model_output) = part.model_output.clone()
            && let Some(model_action_id) = self.model_output_boundary(self.branch(&candidate)?)
            && self.can_accept(&candidate, true, false)
        {
            let mut ledger = json!(record);
            ledger["disposition"] = json!("Salvage");
            ledger["part"] = part.ledger("Salvage");
            ledger["part"]["model_action_id"] = json!(model_action_id);
            self.finish_salvage_with_model_output(
                &candidate,
                &chance_id,
                model_output,
                compatible,
                false,
                &mut actions.commands,
            )?;
            record_delivery_target(&mut ledger, &actions.commands[delivery_start..]);
            actions.records.push(ledger);
            return Ok(());
        }
        let branch = self.branch(&candidate)?;
        let requested = match &intent {
            // Reattachment changes arbitration, not the Runtime fork base or Pi history.
            DispositionIntent::Promote { notification } => Some((AcceptanceKind::Full, notification.clone())),
            DispositionIntent::Salvage(part) if part.reuse.as_deref().is_none_or(|reuse| self.valid_tool_reuse(branch, reuse)) => Some((AcceptanceKind::Part(part.clone()), None)),
            DispositionIntent::Salvage(_) => None,
            DispositionIntent::Wait | DispositionIntent::Discard { .. } | DispositionIntent::Yield(..) => None,
        };
        let parent_compatible = self.chance_parent(branch)
            .and_then(|parent| self.branches.get(parent))
            .is_some_and(|parent| self.parent_assumptions_compatible(branch, parent));
        if let Some((kind, notification)) = requested
            && self.can_accept(
                &candidate,
                compatible || (salvage && parent_compatible),
                matches!(kind, AcceptanceKind::Full),
            )
        {
            record.notification = notification;
            return self.request_candidate_acceptance(
                candidate,
                &chance_id,
                (!preempted && !yielded).then_some(validation_id),
                kind,
                false,
                record,
                YieldOptions::default(),
                actions,
            );
        }
        if let DispositionIntent::Discard { notification: Some(notification) } = &intent {
            let part = PartialDisposition {
                results: vec![NotifiedResult {
                    id: format!("discard:{}", candidate), files: Vec::new(),
                    notification: notification.clone(), include_assistant_text: false, include_thinking: false,
                }],
                ..Default::default()
            };
            let _ = self.apply_partial_delivery(&candidate, &chance_id, &part, false, true, actions)?;
        }
        self.discard_after_validation(
            &candidate,
            preempted,
            record,
            actions,
        )
    }

    fn request_candidate_acceptance(
        &mut self,
        candidate: String,
        chance_id: &str,
        validation_id: Option<u64>,
        kind: AcceptanceKind,
        keep_candidate: bool,
        record: ValidationRecord,
        yield_options: YieldOptions,
        actions: &mut ControlActions,
    ) -> io::Result<()> {
        let branch = self.branch(&candidate)?;
        let previous_status = branch.status;
        if branch.environment_id.is_none() {
            return Err(invalid_input("candidate has no Environment"));
        }
        let partial = matches!(&kind, AcceptanceKind::Part(_));
        if let Some(validation_id) = validation_id {
            self.chance_mut(chance_id)?.validation_id = Some(validation_id);
        }
        if !keep_candidate {
            self.record_runtime_state(&candidate, RuntimeExecutionState::PromotionRequested)?;
        }
        self.change_status(
            &candidate,
            BranchStatus::Promoting,
            if partial {
                "Runtime salvage requested"
            } else {
                "Runtime acceptance requested"
            },
        )?;
        if let AcceptanceKind::Part(part) = &kind {
            self.record_reused_tool_durations(&candidate, part);
        }
        let reuse_source_branches = match &kind {
            AcceptanceKind::Part(part) => part.reuse.iter().flatten()
                .flat_map(|mapping| mapping.source_ids(&candidate))
                .filter(|(source, _)| *source != candidate)
                .map(|(source, _)| source.to_owned()).collect(),
            AcceptanceKind::Full => BTreeSet::new(),
        };
        self.pending_acceptance = Some(PendingAcceptance {
            branch_id: candidate.clone(),
            interrupted: false,
            reuse_source_branches,
            stage: AcceptanceStage::Parking {
                request: Box::new(AcceptanceRequest {
                    kind,
                    previous_status,
                    keep_candidate,
                    record,
                    yield_options,
                }),
                acknowledged: false,
            },
        });
        actions.commands.push(self.make_prepare_acceptance(&candidate, false, partial)?);
        Ok(())
    }

    pub(super) fn apply_yield_options(
        &mut self,
        candidate: &str,
        options: YieldOptions,
        commands: &mut Vec<AgentCommand>,
    ) -> io::Result<bool> {
        let branch = self.branch(candidate)?;
        if self.is_stopping() || self.task_finishing() || branch.preempted || branch.environment_id.is_none() {
            return Ok(false);
        }
        let generation = branch.generation;
        let source = self.chance_parent(branch).filter(|source| {
            Some(*source) == self.authority_branch_id.as_deref()
                && self.branches.get(*source).is_some_and(|parent| parent.status.is_live_authority())
        }).map(str::to_owned);
        let branch = self.prediction_mut(candidate)?;
        branch.survive_promotion = options.survive_promotion;
        branch.candidate_policy_keys.extend(options.candidate_policy_state.keys().cloned());
        branch.policy_state.extend(options.candidate_policy_state);
        if let Some(source) = source {
            let mut results = options.authority_results;
            results.retain(|result| result.files.is_empty()
                && self.branches[&source].action_facts.get(&result.id).is_some_and(Self::authority_sync_source));
            let seen = &mut self.branch_mut(candidate)?.synced_authority_actions;
            results.retain(|result| seen.insert((source.clone(), result.id.clone())));
            if !results.is_empty() {
                let command_id = self.register(candidate, CommandOperation::DeliverResults, None, generation)?;
                commands.push(AgentCommand::DeliverResults {
                    branch_id: candidate.into(), source_branch_id: source,
                    command_id, results, generation,
                });
            }
        }
        let branch = self.branch(candidate)?;
        let restarting = matches!(branch.status, BranchStatus::Finished) && !branch.execution_state.turn_active
            || branch.status == BranchStatus::Blocked(BlockedReason::ExtentReached);
        if !restarting || (options.model.is_none() && options.thinking.is_none() && options.candidate_guidance.is_none()) {
            return Ok(false);
        }
        self.change_status(candidate, BranchStatus::Running, "Candidate continues after Yield")?;
        let branch = self.branch_mut(candidate)?;
        branch.execution_state.turn_active = true;
        branch.progress.steps_completed = 0;
        branch.progress.round_open = false;
        commands.push(AgentCommand::ContinueCandidate {
            branch_id: candidate.into(), generation, model: options.model,
            thinking: options.thinking, candidate_guidance: options.candidate_guidance,
        });
        Ok(true)
    }

    fn discard_after_validation(
        &mut self,
        candidate: &str,
        preempted: bool,
        record: ValidationRecord,
        actions: &mut ControlActions,
    ) -> io::Result<()> {
        let why = if record.policy_error.is_some() {
            DiscardedReason::Failed
        } else if preempted {
            DiscardedReason::BudgetExhausted
        } else {
            DiscardedReason::MatchRejected
        };
        self.discard_candidate_and_release(
            candidate,
            why,
            &format!(
                "Validation disposition: {}; {}",
                record.verdict,
                record.policy_error.as_deref().unwrap_or("no policy error")
            ),
            actions,
        )?;
        if let Some(chance_id) = self.branch(candidate)?.chance_id.clone() {
            self.release_authority_continuation_for(&chance_id, Some(candidate), actions)?;
        }
        let mut record = json!(record);
        record["disposition"] = json!("Discard");
        actions.records.push(record);
        Ok(())
    }

    pub(super) fn yield_validation_snapshot(&self, candidate: &str) -> DeferredValidation {
        if !self.branches[candidate].yielded {
            DeferredValidation::Match(self.validation_versions(candidate))
        } else {
            self.yield_progress(candidate)
        }
    }

    pub(super) fn apply_partial_delivery(
        &mut self, candidate: &str, chance_id: &str, part: &PartialDisposition, keep: bool, send_results: bool, actions: &mut ControlActions,
    ) -> io::Result<bool> {
        let branch = self.branch(candidate)?;
        let chance = self.chance(chance_id)?;
        let parent = self.chance_parent(branch).ok_or_else(|| io::Error::other("candidate parent missing"))?.to_owned();
        let target = self.branch(&parent)?;
        if !self.parent_assumptions_compatible(branch, target) {
            return Ok(false);
        }
        let operation = chance.operation_id.clone();
        let native_source = Some(candidate);
        let arrived = chance.authority == AuthorityState::Arrived;
        let authority_moved = arrived || self.authority_advanced_past(branch);
        let loses_promotion = authority_moved && !branch.yielded;
        let can_release = !branch.yielded;
        let release_model = can_release && arrived && chance.speculation_kind == Some(ActionKind::ModelInference)
            && self.chance_waiting_live(chance);
        let release_tool = can_release && chance.tool_continuation_pending;
        let mut references = Vec::new();
        for result in &part.results {
            let id = result.id.as_str();
            let notification = result.notification.as_str();
            if let Some(fact) = branch.action_facts.get(id)
                && let Some(output) = fact.result.as_ref()
            {
                let mut reference = json!({"tool_name": output["tool_name"], "arguments": output["arguments"],
                    "action_id": id, "status": fact.status, "result": output,
                    "started_at_ms": fact.started_at_ms, "timestamp_ms": fact.timestamp_ms,
                    "source_branch_id": candidate});
                if keep_reference_notification(notification, output) {
                    reference["notification"] = json!(notification);
                }
                references.push(reference);
            }
        }
        let continue_execution = !self.acceptance_busy()
            && (release_tool || release_model && self.chance_releases_model_gate(chance));
        if send_results && !part.results.is_empty() || continue_execution || loses_promotion {
            let results = if send_results { part.results.as_slice() } else { &[] };
            actions.commands.push(self.resolve_pending(&parent, &operation,
                json!({"phase": if continue_execution { "continue" } else { "notify" },
                    "source_branch_id": native_source, "results": results,
                    "yield_candidate": (keep && authority_moved).then_some(candidate)}))?);
        }
        self.record_policy_deliveries(candidate, &parent, references.iter());
        if !references.is_empty() {
            self.branch_mut(&parent)?.yielded_results.extend(references);
        }
        if continue_execution && release_model {
            self.finish_chance_wait(chance_id)?;
        }
        self.record_reused_tool_durations(candidate, part);
        if continue_execution {
            let chance = self.chance_mut(chance_id)?;
            chance.timing.finish_resolve_wait(std::time::Instant::now(), Some(candidate));
            chance.tool_continuation_pending = false;
            chance.continuation_released_by_yield = true;
        }
        let branch = self.branch_mut(candidate)?;
        if keep {
            branch.yielded = true;
        }
        if keep {
            branch.yielded_action_ids.extend(part.results.iter().map(|result| result.id.clone()));
            branch.yielded_files.extend(part.results.iter().flat_map(|result| result.files.iter().cloned()));
        }
        if branch.status == BranchStatus::Finished && branch.execution_state.turn_active {
            self.change_status(candidate, BranchStatus::Running, "Candidate turn continues after Yield")?;
        }
        Ok(true)
    }

    pub(super) fn record_policy_deliveries<'a>(&mut self, _source: &str, branch: &str, results: impl IntoIterator<Item = &'a Value>) {
        let deliveries: Vec<_> = results.into_iter()
            .filter_map(|result| {
                let tool_name = result["tool_name"].as_str()?;
                let args = result["arguments"].as_object()?;
                let (key, fields): (&str, &[&str]) = match tool_name {
                    "bash" => ("command", &["command"]),
                    "read" => ("path", &["path", "offset", "limit"]),
                    _ => return None,
                };
                if args.get(key)?.as_str()?.len() > 4096 { return None; }
                let arguments: serde_json::Map<_, _> = fields.iter()
                    .filter_map(|&field| Some((field.to_owned(), args.get(field)?.clone())))
                    .collect();
                Some(json!({"tool_name":tool_name, "arguments":arguments,
                    "action_id":result["action_id"], "status":result["status"],
                    "timestamp_ms":result["timestamp_ms"], "started_at_ms":result["started_at_ms"],
                    "exit_code": crate::control_plane::action_exit_code(&result["result"])}))
            })
            .collect();
        if deliveries.is_empty() {
            return;
        }
        let Ok(branch) = self.prediction_mut(branch) else {
            return;
        };
        let state = branch
            .policy_state
            .entry("delivered_results")
            .or_insert_with(|| json!([]));
        let entries = state
            .as_array_mut()
            .expect("managed delivery state is an array");
        entries.extend(deliveries);
        entries.drain(..entries.len().saturating_sub(32));
    }

    pub(super) fn discard_speculative_target(
        &mut self,
        target: &str,
        reason: &str,
    ) -> io::Result<Vec<AgentCommand>> {
        self.pending_post_promote.remove(target);
        if self.branches.get(target).is_some_and(|branch| {
            branch.role == BranchRole::Candidate
                && (branch.status.is_live_candidate() || branch.status == BranchStatus::Promoting)
        }) {
            self.discard_candidate_subtree(target, DiscardedReason::Failed, reason, true)
        } else {
            Ok(Vec::new())
        }
    }

    fn fail_acceptance(
        &mut self,
        parent: Option<&str>,
        candidate: Option<&str>,
        error: io::Error,
        actions: &mut ControlActions,
    ) -> io::Result<()> {
        self.pending_acceptance = None;
        if let Some(branch) = candidate {
            self.pending_post_promote.remove(branch);
        }
        let reason = error.to_string();
        if let Some(parent) = parent
            && self.authority_branch_id.as_deref() != Some(parent)
        {
            actions.records.push(json!({
                "message": "runtime_operation_failed",
                "branch_id": parent,
                "reason": reason,
            }));
            let commands = self.discard_speculative_target(parent, &reason)?;
            if !commands.is_empty() {
                actions.commands.extend(commands);
            } else if let Some(branch) = candidate {
                actions
                    .commands
                    .extend(self.discard_speculative_target(branch, &reason)?);
            }
            return Ok(());
        }
        if let Some(branch) = candidate {
            actions
                .commands
                .extend(self.discard_speculative_target(branch, &reason)?);
        }
        Err(error)
    }

    fn complete_promote(
        &mut self,
        candidate: String,
        request: Box<AcceptanceRequest>,
        result: Result<ControlResult, String>,
        actions: &mut ControlActions,
    ) -> io::Result<()> {
        let parent = self.chance_parent(self.branch(&candidate)?).map(str::to_owned);
        let result = match result {
            Ok(ControlResult::EffectCommitFailed(report)) => {
                let reason = serde_json::to_string(&report)?;
                actions.records.push(json!({"message":"effect_commit_failed", "branch_id":candidate, "report":report}));
                return self.fail_acceptance(
                    parent.as_deref(),
                    Some(&candidate),
                    io::Error::other(reason),
                    actions,
                );
            }
            result => result,
        };
        self.pending_acceptance = None;
        if let Err(error) = self.complete_acceptance(candidate.clone(), *request, result, actions) {
            // An uncertain transfer cannot select a winner. Isolate failures on
            // speculative targets to their subtree; only abort when Authority is affected.
            return self.fail_acceptance(parent.as_deref(), Some(&candidate), error, actions);
        }
        Ok(())
    }

    fn complete_acceptance(
        &mut self,
        candidate: String,
        request: AcceptanceRequest,
        result: Result<ControlResult, String>,
        actions: &mut ControlActions,
    ) -> io::Result<()> {
        let ControlResult::Acceptance(outcome, access, reason) = result.map_err(io::Error::other)? else {
            return Err(io::Error::other("Runtime acceptance receipt missing"));
        };
        let AcceptanceRequest { kind, previous_status, keep_candidate, record: metadata, yield_options } = request;
        let disposition = if keep_candidate { "Yield" } else { "Salvage" };
        let partial = match &kind {
            AcceptanceKind::Full => None,
            AcceptanceKind::Part(part) => Some(part),
        };
        let mut record = json!(metadata);
        record["previous_status"] = json!(previous_status);
        record["full"] = json!(partial.is_none());
        record["part"] = partial.map_or(Value::Null, |part| part.ledger(disposition));
        if partial.is_some_and(|part| part.model_output.is_some()) {
            record["part"]["model_action_id"] = json!(self.model_output_boundary(self.branch(&candidate)?));
        }
        let Some(outcome) = outcome else {
            self.record_runtime_state(&candidate, RuntimeExecutionState::Failed)?;
            record["disposition"] = json!("Discard");
            record["runtime_promote_error"] = json!(reason);
            actions.commands.extend(
                self.cancel_acceptance(&candidate, "Runtime did not accept the transfer")?,
            );
            actions.records.push(record);
            return Ok(());
        };
        let part = !matches!(outcome, Acceptance::Full);
        let delivered = match &outcome {
            Acceptance::Full => Vec::new(),
            Acceptance::PartResults { results } => {
                let descriptions = &partial.ok_or_else(|| io::Error::other("missing partial result descriptions"))?.results;
                descriptions.iter().filter(|result| results.contains(&result.id)).cloned().collect()
            }
        };
        let notification = if part { None } else { metadata.notification };
        if !part {
            if access.is_none() {
                return Err(io::Error::other("full acceptance is missing target execution access"));
            }
            self.record_runtime_state(&candidate, RuntimeExecutionState::Promoted)?;
        }
        let reuse: Vec<_> = partial.and_then(|part| part.reuse.as_ref()).into_iter().flatten()
            .filter(|mapping| match &outcome {
                Acceptance::PartResults { results } => mapping.source_ids(&candidate).all(|(source, action)| {
                    source != candidate || results.iter().any(|id| id == action)
                }),
                Acceptance::Full => false,
            }).cloned().collect();
        let mut command = self.make_promote_command(&candidate, notification, part)?;
        let kept_source_environment = matches!(command, AgentCommand::Promote { replace: true, .. })
            || !part && access.as_ref().is_some_and(|access| {
            self.branches[&candidate].environment_id() == Some(&access.environment_id)
        });
        if let AgentCommand::Promote { command_id, parent_branch_id, execution_access, reuse_tool_result, results, .. } = &mut command {
            record["command_id"] = json!(command_id);
            record["target_branch_id"] = json!(parent_branch_id);
            record["sent_reuse_tool_result"] = json!(reuse);
            *results = delivered.clone();
            *reuse_tool_result = (!reuse.is_empty()).then(|| json!(reuse));
            if !kept_source_environment {
                *execution_access = access;
            }
        }
        if kept_source_environment {
            record["kept_source_environment"] = json!(true);
        }
        record["disposition"] = json!(if part { disposition } else { "Promote" });
        record["outcome"] = json!(outcome);
        let reuse_source_branches = reuse.iter().flat_map(|mapping| mapping.source_ids(&candidate))
            .filter(|(source, _)| *source != candidate).map(|(source, _)| source.to_owned()).collect();
        self.pending_acceptance = Some(PendingAcceptance {
            branch_id: candidate.clone(),
            interrupted: false,
            reuse_source_branches,
            stage: AcceptanceStage::Committing {
                outcome,
                kept_source_environment,
                previous_status,
                accepted: metadata.accepted,
                yielded: keep_candidate.then_some(PartialDisposition { results: delivered, reuse: None, model_output: None }),
                reuse,
                model_output: (!keep_candidate).then(|| partial.and_then(|part| part.model_output.clone())).flatten(),
                validation_id: metadata.validation_id,
                yield_options,
            },
        });
        actions.commands.push(command);
        actions.records.push(record);
        Ok(())
    }

    fn complete_cleanup(
        &mut self,
        branch: &str,
        result: Result<ControlResult, String>,
        actions: &mut ControlActions,
    ) -> io::Result<()> {
        if let Err(error) = result {
            self.record_runtime_state(branch, RuntimeExecutionState::Failed)?;
            self.change_cleanup_state(branch, CleanupState::Failed, &error)?;
            actions.records.push(json!({
                "message": "runtime_operation_failed", "branch_id": branch, "reason": error
            }));
            return Ok(());
        }
        self.record_runtime_state(branch, RuntimeExecutionState::Cleaned)?;
        Ok(())
    }

    fn progress_chances(&mut self, actions: &mut ControlActions) -> io::Result<()> {
        let selectable = self.selectable_chances();
        if !selectable.is_empty()
            && self.select_epoch != Some(self.epoch)
            && !self.work_operations()
                .any(|work| matches!(work, ControlOperation::Select(_)))
        {
            self.select_epoch = Some(self.epoch);
            self.schedule(ControlOperation::Select(selectable), actions);
        }
        let ids: Vec<String> = self.chances.keys().cloned().collect();
        for id in ids {
            self.release_authority_continuation(&id, actions)?;
            let chance = self.chance(&id)?;
            if chance.authority != AuthorityState::NotRequested
                || !self.chance_waiting_live(chance)
                || self.work_operations().any(|work| match work {
                    ControlOperation::Launch(tool) | ControlOperation::Mark(tool) => tool.chance_id == id,
                    _ => false,
                })
            {
                continue;
            }
            if chance.stage.is_terminal() {
                self.authorize_authority(&id, actions)?;
            } else if chance.stage == ChanceStage::Running {
                match self.launch_for(chance) {
                    Launch::Builtin(LaunchMode::Eager) => {
                        let tool = self.tool_pending(&id)?;
                        self.complete_launch(tool, Ok(ControlResult::Launch(true)), actions)?;
                    }
                    Launch::Builtin(LaunchMode::Lazy | LaunchMode::Absent) => {
                        if chance.launch_epoch.is_none() {
                            self.set_launch_epoch(&id, Some(self.epoch))?;
                        }
                    }
                    Launch::Custom(independent) if chance.launch_epoch != Some(self.epoch)
                        && (independent || !self.work_operations().any(|work| {
                            matches!(work, ControlOperation::Predict(tool) if tool.chance_id == id)
                        })) => {
                        let tool = self.tool_pending(&id)?;
                        self.set_launch_epoch(&id, Some(self.epoch))?;
                        self.schedule(ControlOperation::Launch(tool), actions);
                    }
                    Launch::Custom(_) => {}
                }
            }
        }
        Ok(())
    }

    fn progress_acceptance(&mut self, actions: &mut ControlActions) -> io::Result<()> {
        let Some(mut pending) = self.pending_acceptance.take() else {
            return Ok(());
        };
        let candidate = &pending.branch_id;
        match pending.stage {
            AcceptanceStage::ResumingTarget { ref parent_branch_id } => {
                if !self.work_operations().any(|work| matches!(work, ControlOperation::ResumeAcceptance(_))) {
                    self.schedule(ControlOperation::ResumeAcceptance(parent_branch_id.clone()), actions);
                }
            }
            AcceptanceStage::Parking { acknowledged: true, .. }
            | AcceptanceStage::Preparing { .. } if pending.interrupted => {
                let candidate = candidate.clone();
                self.pending_acceptance = Some(pending);
                actions.commands.extend(self.cancel_acceptance(&candidate, "Execution interrupted before acceptance")?);
                return Ok(());
            }
            AcceptanceStage::Preparing { request, acknowledged: true }
                if !self.has_pending_effect_observation() =>
            {
                pending.stage = AcceptanceStage::Applying;
                self.schedule(ControlOperation::Promote(candidate.clone(), request), actions);
            }
            AcceptanceStage::Parking { request, acknowledged: true } => {
                pending.stage = AcceptanceStage::Suspending(request);
                self.schedule(ControlOperation::SuspendAcceptance(candidate.clone()), actions);
            }
            _ => {}
        }
        self.pending_acceptance = Some(pending);
        Ok(())
    }

    fn progress_cohort_dispose(&mut self, actions: &mut ControlActions) {
        let mut by_chance: BTreeMap<(String, String), Vec<String>> = BTreeMap::new();
        for candidate in self.pending_candidates() {
            if self.work_operations().any(|work| work.validates_candidate(&candidate)) {
                continue;
            }
            if self.cross_boundary_tool_reuse_due(&self.branches[&candidate])
                || !self.candidate_due(&candidate)
                || !self.has_fresh_match(&candidate)
            {
                continue;
            }
            let branch = &self.branches[&candidate];
            if let (Some(parent), Some(chance_id)) = (self.chance_parent(branch), &branch.chance_id) {
                by_chance.entry((parent.to_owned(), chance_id.clone())).or_default().push(candidate);
            }
        }

        let mut by_parent: BTreeMap<String, (BTreeSet<String>, Vec<String>)> = BTreeMap::new();
        for ((parent, chance_id), ready) in by_chance {
            let Some(chance) = self.chances.get(&chance_id) else {
                continue;
            };
            let gathers_all = |id: &str| {
                self.branch_rule_name(id)
                    .and_then(|rule| self.dispose_gather.get(rule).copied())
                    .unwrap_or_default() == crate::control_plane::policy::DisposeGather::All
            };
            let mut ready = ready;
            if ready.iter().any(|id| gathers_all(id)) {
                let waiting_for_sibling = chance.branch_ids.iter().any(|sibling| {
                    if ready.contains(sibling) {
                        return false;
                    }
                    let Some(branch) = self.branches.get(sibling) else {
                        return false;
                    };
                    if !branch.is_pending_candidate() || self.chance_parent(branch) != Some(parent.as_str()) {
                        return false;
                    }
                    if branch
                        .deferred_validation
                        .as_ref()
                        .is_some_and(|saved| self.validation_deferred(sibling, saved))
                    {
                        return false;
                    }
                    if self.has_pending_establish(sibling)
                        || self.work_operations().any(|work| {
                            matches!(work, ControlOperation::Match(id) if id == sibling)
                        })
                    {
                        return true;
                    }
                    if !branch.yielded {
                        !self.has_fresh_match(sibling)
                    } else {
                        self.candidate_due(sibling) && !self.has_fresh_match(sibling)
                    }
                });
                if waiting_for_sibling {
                    ready.retain(|id| !gathers_all(id));
                }
            }
            if ready.is_empty() {
                continue;
            }
            let entry = by_parent.entry(parent).or_default();
            entry.0.insert(chance_id);
            entry.1.extend(ready);
        }

        for (parent_id, (ready_chances, mut ready)) in by_parent {
            if self.parent_is_in_flight(&parent_id) {
                continue;
            }
            if self.work_operations().any(|work| {
                matches!(work, ControlOperation::Dispose(pid, _) if pid == &parent_id)
            }) {
                continue;
            }
            // Wait for in-flight Match operations under the same parent whenever global dispose
            // is bound or another chance under this parent has a Match in flight, so parent-cohort
            // arbitration sees all due chances together while preserving single-chance Immediate gather.
            let waiting_for_parent_match = self.work_operations().any(|work| match work {
                ControlOperation::Match(other_id) => self.branches.get(other_id).is_some_and(|other| {
                    self.chance_parent(other) == Some(parent_id.as_str())
                        && (self.has_global_dispose
                            || other
                                .chance_id
                                .as_ref()
                                .is_some_and(|cid| !ready_chances.contains(cid)))
                }),
                _ => false,
            });
            if waiting_for_parent_match {
                continue;
            }
            ready.sort_by_key(|bid| {
                let branch = &self.branches[bid];
                let rule_idx = self.branch_rule_name(bid)
                    .and_then(|r| self.rule_order.get(r).copied())
                    .unwrap_or(usize::MAX);
                (rule_idx, branch.generation)
            });
            self.schedule(ControlOperation::Dispose(parent_id, ready), actions);
        }
    }

    pub fn pending_work(&self) -> bool {
        !self.pending_work.is_empty() || !self.pending_establishments.is_empty()
    }

    pub(super) fn has_pending_establish(&self, branch_id: &str) -> bool {
        self.pending_establishments
            .iter()
            .any(|cmd| cmd.branch_id() == branch_id)
            || self.work_operations().any(|work| {
                matches!(work, ControlOperation::Establish(cmd) if cmd.branch_id() == branch_id)
            })
    }

    pub(super) fn has_pending_effect_observation(&self) -> bool {
        !self.pending_effect_observations.is_empty()
            || self
                .work_operations()
                .any(|work| matches!(work, ControlOperation::ObserveEffect { .. }))
    }

    pub fn progress(&mut self, capabilities: &RuntimeCapabilities) -> io::Result<ControlActions> {
        let mut actions = ControlActions {
            commands: self.check_command_deadlines()?,
            ..Default::default()
        };
        let observations: Vec<_> = self.pending_effect_observations.drain(..).collect();
        if capabilities.effect_protection.eec {
            for observed in observations {
                self.schedule(
                    ControlOperation::ObserveEffect {
                        branch_id: observed.branch_id,
                        action_id: observed.action_id,
                        tool: observed.tool,
                        arguments: observed.arguments,
                        result: observed.result,
                    },
                    &mut actions,
                );
            }
        }
        if self.is_stopping() {
            self.pending_establishments.clear();
            actions.commands.extend(self.shutdown_cleanup()?);
        } else {
            if !self.has_pending_effect_observation() {
                for command in std::mem::take(&mut self.pending_establishments) {
                    if self
                        .branches
                        .get(command.branch_id())
                        .is_some_and(|branch| !branch.status.is_discarded())
                    {
                        self.schedule(ControlOperation::Establish(Box::new(command)), &mut actions);
                    }
                }
            }
            self.progress_acceptance(&mut actions)?;
        }
        if self.task_finishing() && !self.authority_running() && !self.acceptance_busy() {
            let candidates = self.pending_candidates();
            for candidate in candidates {
                if self.branches.get(&candidate).is_some_and(|branch| branch.is_pending_candidate()) {
                    self.discard_candidate_and_release(
                        &candidate,
                        DiscardedReason::Failed,
                        "Task completed before candidate was accepted",
                        &mut actions,
                    )?;
                }
            }
        }
        self.sweep_chances(&mut actions)?;
        let cleanup_ids: Vec<_> = self.branches.values()
            .filter(|branch| branch.status.is_discarded() && !self.tool_source_pinned(&branch.branch_id))
            .filter_map(|branch| {
                let command_pending = self.pending_commands.values().any(|command| {
                    command.branch_id == branch.branch_id
                        && matches!(command.operation, CommandOperation::Discard | CommandOperation::Cleanup)
                });
                if command_pending { return None; }
                match branch.cleanup_state {
                    CleanupState::Pending if branch.execution_state.agent != AgentExecutionState::Released => Some((branch.branch_id.clone(), false)),
                    CleanupState::Failed if branch.cleanup_attempts < 2 => Some((branch.branch_id.clone(), true)),
                    _ => None,
                }
            }).collect();
        for (id, retry) in cleanup_ids {
            if retry { self.branch_mut(&id)?.cleanup_attempts += 1; }
            if self.branch(&id)?.execution_state.agent == AgentExecutionState::Released {
                self.change_cleanup_state(&id, CleanupState::Pending, "Retrying Agent cleanup")?;
            } else {
                actions.commands.push(self.begin_cleanup(&id)?);
            }
        }

        if !self.is_stopping() {
            self.progress_deferred_admits(&mut actions)?;
            self.progress_chances(&mut actions)?;
            for candidate in self.pending_candidates() {
                if self.work_operations().any(|work| work.validates_candidate(&candidate)) {
                    continue;
                }
                let branch = &self.branches[&candidate];
                if self.cross_boundary_tool_reuse_due(branch) {
                    // A same-boundary replacement still gets first refusal. After that,
                    // apply one verdict at a time so the next sees committed target IDs.
                    if !self.acceptance_busy()
                        && !self.chance_parent(branch)
                            .and_then(|p| self.pending_tool_reuse.get(p))
                            .is_some_and(|pending| {
                                self.chances.values().any(|chance| pending.owns(chance) && self.chance_waiting_live(chance))
                            })
                        && !self.work_operations().any(|work| matches!(work, ControlOperation::Match(_) | ControlOperation::Dispose(_, _)))
                    {
                        if self.has_fresh_match(&candidate) {
                            let parent_id = self.chance_parent(branch).unwrap().to_owned();
                            self.schedule(ControlOperation::Dispose(parent_id, vec![candidate]), &mut actions);
                        } else {
                            self.schedule(ControlOperation::Match(candidate), &mut actions);
                        }
                    }
                    continue;
                }
                let parent_in_flight = self
                    .chance_parent(branch)
                    .is_some_and(|parent| self.parent_is_in_flight(parent));
                if branch.yielded
                    && !branch.preempted
                    && !parent_in_flight
                    && (self.task_finishing()
                        || (self.yield_candidate_stopped(branch)
                            && !self.has_reusable_tool_assets(branch)))
                    && !self.yield_pending(&candidate)
                {
                    self.discard_candidate_and_release(
                        &candidate,
                        DiscardedReason::MatchRejected,
                        "Candidate has no remaining results",
                        &mut actions,
                    )?;
                    continue;
                }
                let candidate_due = self.candidate_due(&candidate);
                if candidate_due && !self.has_fresh_match(&candidate) {
                    if self.branch_proposal(&candidate).is_none() {
                        let record = json!({
                            "branch_id": candidate,
                            "hypothesis": Value::Null,
                            "verdict": "incompatible",
                            "policy_error": Value::Null,
                            "disposition": "Discard"
                        });
                        self.discard_candidate_and_release(
                            &candidate,
                            DiscardedReason::Failed,
                            "Candidate did not produce a Proposal before validation",
                            &mut actions,
                        )?;
                        actions.records.push(record);
                    } else {
                        self.schedule(ControlOperation::Match(candidate), &mut actions);
                    }
                }
            }
            self.progress_cohort_dispose(&mut actions);
            self.flush_model_admission(&mut actions)?;
            if !self.rebalance_disabled && self.rebalance_epoch != Some(self.epoch)
                && !self.work_operations()
                    .any(|work| matches!(work, ControlOperation::Rebalance))
                && self.branches.values().any(|branch| {
                    branch.is_rebalanceable_active()
                        || (!branch.preempted
                            && branch.is_pending_candidate()
                            && branch.status == BranchStatus::Blocked(BlockedReason::Rebalanced))
                })
            {
                self.rebalance_epoch = Some(self.epoch);
                self.schedule(ControlOperation::Rebalance, &mut actions);
            }
            if let Some(command) = self.next_prompt()? {
                actions.commands.push(command);
            }
        }
        self.flush_tool_reuse(&mut actions)?;
        let released: Vec<_> = self.branches.values()
            .filter(|branch| branch.cleanup_state == CleanupState::Pending
                && self.agent_cleanup_confirmed(branch))
            .map(|branch| branch.branch_id.clone())
            .collect();
        for branch in released {
            self.refresh_cleanup(&branch)?;
        }
        let clean: Vec<_> = self
            .branches
            .values()
            .filter(|branch| {
                branch.cleanup_state == CleanupState::Pending
                    && self.agent_cleanup_confirmed(branch)
                    && branch.environment_id.is_some()
                    && !self.has_live_environment_dependents(&branch.branch_id)
                    && !self.pending_acceptance.as_ref().is_some_and(|pending| {
                        let blocks_cleanup = !matches!(pending.stage, AcceptanceStage::ResumingTarget { .. })
                            || !self.work_operations().any(|work| matches!(work, ControlOperation::ResumeAcceptance(_)));
                        blocks_cleanup && self.chance_parent(&self.branches[&pending.branch_id]) == Some(&branch.branch_id)
                    })
                    && !self.work_operations().any(|work| match work {
                        ControlOperation::SuspendAcceptance(id) | ControlOperation::Promote(id, _) => {
                            self.chance_parent(&self.branches[id]) == Some(&branch.branch_id)
                        }
                        _ => false,
                    })
                    && !matches!(
                        branch.execution_state.runtime,
                        RuntimeExecutionState::Cleaned
                            | RuntimeExecutionState::CleanupRequested
                    )
            })
            .map(|branch| branch.branch_id.clone())
            .collect();
        for branch in clean {
            self.record_runtime_state(&branch, RuntimeExecutionState::CleanupRequested)?;
            self.schedule(ControlOperation::Cleanup(branch), &mut actions);
        }
        Ok(actions)
    }
}

#[cfg(test)]
mod cohort_tests {
    use super::*;

    #[test]
    fn explicit_model_rechecks_create_ordered_chances_with_a_fixed_budget() {
        let mut tree = SpeculativeTree::new("agent".into());
        tree.create_authority("authority", "").unwrap();
        let request: BeforeActionRequest = serde_json::from_value(json!({
            "task_id": tree.execution_id(), "branch_id":"authority", "action_id":"model",
            "action_kind":"model_inference", "name":"model", "timestamp_ms":1,
        })).unwrap();
        let decision = || Ok(ControlResult::BeforeAction(BeforeActionOutcome::Admit {
            rule_name: "test".into(), recheck_after_ms: Some(0),
        }));
        let mut actions = ControlActions::default();
        tree.complete_before_action(request.clone(), decision(), &mut actions).unwrap();
        // Duplicate initial decisions do not create extra chances or replenish the timer.
        tree.complete_before_action(request, decision(), &mut actions).unwrap();
        let mut waiting = ControlActions::default();
        tree.progress_deferred_admits(&mut waiting).unwrap();
        assert!(waiting.operations.is_empty());
        tree.handle_message(AgentMessage::ActionStarted {
            task_id: tree.execution_id().to_owned(), branch_id: "authority".into(), action_id: "model".into(),
            action_kind: ActionKind::ModelInference, name: "model".into(), parent_action_id: None,
            arguments: json!({}), checkpoint: None, timestamp_ms: 1,
        }).unwrap();
        for index in 1..=MAX_ADMIT_RECHECKS {
            assert_eq!(tree.chances.len(), usize::from(index));
            let mut actions = ControlActions::default();
            tree.progress_deferred_admits(&mut actions).unwrap();
            let [(work, ControlOperation::EvaluateMidInferenceAdmit(_, remaining, true))] = actions.operations.as_slice() else {
                panic!("expected one continuation");
            };
            assert_eq!(*remaining, MAX_ADMIT_RECHECKS + 1 - index);
            tree.complete_work(*work, Ok(ControlResult::MidInferenceAdmit(MidInferenceAdmitOutcome::Admit {
                rule_name: "test".into(), recheck_after_ms: Some(0),
            }))).unwrap();
            let chance = tree.chance(&format!("chance-{}", index + 1)).unwrap();
            assert_eq!(chance.operation_id, "model");
            assert_eq!(chance.authority, AuthorityState::Fetching);
        }
        assert_eq!(tree.chances.len(), usize::from(MAX_ADMIT_RECHECKS) + 1);
        assert!(tree.deferred_admits.is_empty());
        tree.handle_message(AgentMessage::ActionFinished {
            task_id: tree.execution_id().to_owned(), branch_id: "authority".into(), action_id: "model".into(),
            action_kind: ActionKind::ModelInference, status: ActionStatus::Succeeded,
            result: json!({"content":"actual"}), evidence: None, timestamp_ms: 2,
        }).unwrap();
        assert!(tree.chances.values().all(|chance| chance.authority == AuthorityState::Arrived));
    }

    #[test]
    fn deferred_fork_follows_environment_after_promotion() {
        use crate::protocol::contract::{ExecutionAccess, ExecutionIdentity, ForkTrigger};

        let mut tree = SpeculativeTree::new("agent".into());
        tree.create_authority("authority", "").unwrap();
        tree.bind_environment("authority", "authority-env".into()).unwrap();
        tree.handle_message(AgentMessage::BranchStarted { branch_id: "authority".into() }).unwrap();
        tree.continue_authority("prompt".into()).unwrap();
        let chance = tree.admit_chance("authority", "model", "model", None, json!({}), None, Some(100)).unwrap();
        let winner = tree.create_candidate(&chance, None, &json!({"kind":"model_output"})).unwrap().branch_id().to_owned();
        tree.bind_environment(&winner, "candidate-env".into()).unwrap();
        let branch = tree.branch_mut(&winner).unwrap();
        branch.status = BranchStatus::Finished;
        branch.execution_state.agent = AgentExecutionState::Running;
        branch.execution_state.turn_active = true;
        tree.record_authority_outcome(&chance, json!({}), None).unwrap();

        // Model-free receipt for a full promotion back onto the authority environment.
        let mut actions = ControlActions::default();
        tree.complete_acceptance(winner.clone(), AcceptanceRequest {
            kind: AcceptanceKind::Full,
            previous_status: BranchStatus::Finished,
            keep_candidate: false,
            record: ValidationRecord {
                validation_id: 1, branch_id: winner.clone(), hypothesis: None,
                verdict: "compatible".into(), policy_error: None, accepted: true, notification: None,
            },
            yield_options: YieldOptions::default(),
        }, Ok(ControlResult::Acceptance(Some(Acceptance::Full), Some(ExecutionAccess {
            transport: "test".into(), address: "test".into(), environment_id: "authority-env".into(),
        }), None)), &mut actions).unwrap();
        let AgentCommand::Promote { command_id, generation, .. } = actions.commands.pop().unwrap() else {
            panic!("expected promotion command");
        };
        tree.handle_message(AgentMessage::CommandResult {
            branch_id: winner.clone(), command_id, generation, operation_id: None,
            operation: CommandOperation::Promote, status: CommandStatus::Applied, reason: None,
        }).unwrap();
        assert_eq!(tree.branch_id_for_environment("authority-env"), Some(winner.as_str()));

        for action_id in ["bash-live", "bash-finished"] {
            let request: BeforeActionRequest = serde_json::from_value(json!({
                "task_id": tree.execution_id(), "branch_id": winner, "action_id": action_id,
                "action_kind": ActionKind::ToolExecution, "name": "bash",
                "arguments": {"command": "cd repo; pytest"}, "timestamp_ms": 200,
            })).unwrap();
            tree.schedule_before_action(request.clone(), &mut ControlActions::default()).unwrap();
            tree.complete_before_action(request, Ok(ControlResult::BeforeAction(BeforeActionOutcome::AdmitDeferred {
                rule_name: "bash_verification".into(), trigger: ForkTrigger { statement_offset: 9 },
            })), &mut ControlActions::default()).unwrap();
        }
        tree.branch_mut(&winner).unwrap().active_actions.remove("bash-finished");

        let identity = |branch_id: &str, action_id: &str| ExecutionIdentity {
            branch_id: branch_id.into(), action_id: action_id.into(),
        };
        for (env, id) in [("unknown-env", identity(&winner, "bash-live")),
                         ("authority-env", identity("authority", "bash-finished"))] {
            let actions = tree.on_fork_point_reached(env, &id, "discard-env".into()).unwrap();
            assert!(matches!(actions.operations.as_slice(), [(_, ControlOperation::DiscardDeferredFork(env))] if env == "discard-env"));
        }
        let actions = tree.on_fork_point_reached("authority-env", &identity("authority", "bash-live"), "child-env".into()).unwrap();
        assert!(actions.operations.is_empty());
        assert!(tree.chances.values().any(|chance| chance.parent_branch_id == winner
            && chance.operation_id == "bash-live" && chance.deferred_fork_env_id.as_deref() == Some("child-env")));
    }

    #[test]
    fn collect_yield_admits_authority_after_empty_yield_from_live_candidates() {
        let mut tree = SpeculativeTree::new("agent".into());
        tree.create_authority("authority", "").unwrap();
        tree.handle_message(AgentMessage::BranchStarted { branch_id: "authority".into() }).unwrap();
        tree.rebalance_disabled = true;
        let chance = tree.admit_chance("authority", "prior-model", "model", None, json!({}), None, Some(100)).unwrap();
        tree.chance_mut(&chance).unwrap().speculation_kind = Some(ActionKind::ModelInference);
        // The Authority has finished the tool requested by this earlier model.
        // Its old tool calls are still in the Chance, but no reuse gate is open.
        tree.record_authority_outcome(&chance, json!({
            "tool_calls":[{"id":"authority-tool", "name":"bash"}]
        }), None).unwrap();
        let fact = |id: &str| ActionFinishedFact {
            usage: None, action_id: id.into(), action_kind: ActionKind::ToolExecution,
            status: ActionStatus::Succeeded, timestamp_ms: 2, started_at_ms: None,
            result: Some(json!({"tool_name":"bash"})), evidence: None, tool_calls: None,
        };
        let candidates: [String; 2] = std::array::from_fn(|index| {
            let command = tree.create_candidate(&chance, None, &json!({"kind":"model_output"})).unwrap();
            let id = command.branch_id().to_owned();
            let branch = tree.branch_mut(&id).unwrap();
            branch.status = BranchStatus::Running;
            branch.execution_state.agent = AgentExecutionState::Running;
            branch.execution_state.turn_active = true;
            branch.environment_id = Some(format!("env-{id}"));
            branch.yielded = true;
            branch.reattached = true;
            let prior_yield = tree.yield_progress(&id);
            let branch = tree.branch_mut(&id).unwrap();
            branch.deferred_validation = Some(prior_yield);
            let action = format!("candidate-tool-{index}");
            branch.action_facts.insert(action.clone(), fact(&action));
            id
        });
        tree.branch_mut("authority").unwrap().action_facts.insert("authority-tool".into(), fact("authority-tool"));
        let request: BeforeActionRequest = serde_json::from_value(json!({
            "task_id":tree.execution_id(), "branch_id":"authority", "action_id":"next-model",
            "action_kind":"model_inference", "name":"model", "collect_yield":true, "timestamp_ms":3,
        })).unwrap();
        assert!(tree.before_action(request).unwrap().operations.is_empty());
        let capabilities = RuntimeCapabilities::default();
        let matches = tree.progress(&capabilities).unwrap().operations;
        assert!(!matches.is_empty());
        for (work, operation) in matches {
            assert!(matches!(operation, ControlOperation::Match(_)));
            let outcome = serde_json::from_value(json!({"verdict":"incompatible"})).unwrap();
            tree.complete_work(work, Ok(ControlResult::Match(outcome))).unwrap();
        }
        let dispose = tree.progress(&capabilities).unwrap().operations;
        let [(work, ControlOperation::Dispose(_, entries))] = dispose.as_slice() else {
            panic!("expected one Dispose, got {dispose:?}");
        };
        let dispositions = entries.iter().map(|branch_id| BranchDispositionOutcome {
            branch_id: branch_id.clone(),
            outcome: ValidationOutcome {
                compatible: false, verdict: "incompatible".into(), validated_at_ms: None,
                validation_duration_ms: None, audit: None, policy_error: None,
                intent: DispositionIntent::Yield(PartialDisposition::default(), YieldOptions {
                    survive_promotion: true, ..Default::default()
                }),
            },
        }).collect();
        assert!(tree.complete_work(*work, Ok(ControlResult::Dispositions(dispositions))).unwrap().settlement_applied);
        let operations = tree.progress(&capabilities).unwrap().operations;
        assert!(matches!(operations.as_slice(), [(_, ControlOperation::EvaluateBeforeAction(request))]
            if request.action_id == "next-model"), "expected model admission, got {operations:?}");
        assert!(tree.pending_model_admission.is_none());
        assert!(candidates.iter().all(|id| {
            let branch = &tree.branches[id];
            branch.status == BranchStatus::Running && branch.execution_state.turn_active && branch.survive_promotion
        }));
    }

    #[test]
    fn same_cohort_yield_survives_active_non_replacement_promotion() {
        let mut tree = SpeculativeTree::new("agent".into());
        tree.create_authority("authority", "").unwrap();
        tree.handle_message(AgentMessage::BranchStarted { branch_id: "authority".into() }).unwrap();
        let chance = tree.admit_chance("authority", "model", "model", None, json!({}), None, Some(100)).unwrap();
        let proposal = json!({"payload":{"kind":"predicted_tool_calls", "tool_calls":[{"name":"read"}]}});
        let [winner, sibling] = std::array::from_fn(|_| {
            let AgentCommand::StartCandidate { branch_id, .. } = tree.create_candidate(&chance, None, &proposal).unwrap() else { unreachable!() };
            let branch = tree.branch_mut(&branch_id).unwrap();
            branch.status = BranchStatus::Finished;
            branch.execution_state.agent = AgentExecutionState::Running;
            branch.execution_state.turn_active = true;
            branch.environment_id = Some(format!("env-{branch_id}"));
            branch_id
        });
        let boundary = tree.chance_mut(&chance).unwrap();
        boundary.speculation_kind = Some(ActionKind::ModelInference);
        boundary.authority = AuthorityState::Arrived;
        boundary.authority_outcome = Some(json!({"tool_calls":[]}));
        tree.branch_mut("authority").unwrap().action_facts.insert("model".into(), ActionFinishedFact {
            usage: None,
            action_id: "model".into(), action_kind: ActionKind::ModelInference, status: ActionStatus::Succeeded,
            timestamp_ms: 100, started_at_ms: None, result: Some(json!({})), evidence: None, tool_calls: None,
        });
        let outcome = |branch_id, intent, compatible| BranchDispositionOutcome { branch_id, outcome: ValidationOutcome {
            compatible, verdict: if compatible { "compatible" } else { "incompatible" }.into(),
            validated_at_ms: None, validation_duration_ms: None, intent, audit: None, policy_error: None,
        }};
        let result = ControlResult::Dispositions(vec![
            outcome(winner.clone(), DispositionIntent::Promote { notification: None }, true),
            outcome(sibling.clone(), DispositionIntent::Yield(PartialDisposition::default(), YieldOptions {
                survive_promotion: true, ..Default::default()
            }), false),
        ]);
        let mut actions = ControlActions::default();
        tree.complete_dispose(1, "authority".into(), vec![winner.clone(), sibling.clone()], Ok(result), &mut actions).unwrap();
        assert!(tree.branch(&sibling).unwrap().survive_promotion);
        assert!(!tree.chance(&chance).unwrap().continuation_released_by_yield);
        assert_eq!(tree.pending_acceptance.as_ref().map(|pending| &pending.branch_id), Some(&winner));
        let AgentCommand::Promote { replace: false, command_id, generation, .. } = tree.make_promote_command(&winner, None, false).unwrap() else { unreachable!() };
        tree.pending_acceptance.as_mut().unwrap().stage = AcceptanceStage::Committing {
            outcome: Acceptance::Full, kept_source_environment: false, previous_status: BranchStatus::Finished,
            accepted: true, yielded: None, reuse: vec![], model_output: None, validation_id: 1,
            yield_options: YieldOptions::default(),
        };
        tree.handle_message(AgentMessage::CommandResult {
            branch_id: winner.clone(), command_id, generation, operation_id: None,
            operation: CommandOperation::Promote, status: CommandStatus::Applied, reason: None,
        }).unwrap();
        let survivor = tree.branch(&sibling).unwrap();
        assert!(survivor.is_pending_candidate() && survivor.reattached);
        assert_eq!(tree.chance_parent(survivor), Some(winner.as_str()));
    }

    #[test]
    fn cohort_reserves_tool_reuse_before_empty_yield() {
        let mut tree = SpeculativeTree::new("agent".into());
        tree.create_authority("authority", "").unwrap();
        tree.handle_message(AgentMessage::BranchStarted { branch_id: "authority".into() }).unwrap();
        let chance = tree.admit_chance("authority", "model", "model", None, json!({}), None, Some(100)).unwrap();
        let proposal = json!({"kind":"predicted_tool_calls", "tool_calls":[{"name":"bash"}]});
        let [yielding, salving] = std::array::from_fn(|_| {
            let AgentCommand::StartCandidate { branch_id, .. } = tree.create_candidate(&chance, None, &proposal).unwrap() else { unreachable!() };
            let branch = tree.branch_mut(&branch_id).unwrap();
            branch.status = BranchStatus::Finished;
            branch.execution_state.agent = AgentExecutionState::Stopped;
            branch.environment_id = Some(format!("env-{branch_id}"));
            branch_id
        });
        let c = tree.chance_mut(&chance).unwrap();
        c.speculation_kind = Some(ActionKind::ModelInference);
        c.authority = AuthorityState::Arrived;
        c.authority_outcome = Some(json!({"tool_calls":[{"id":"target","name":"bash"}]}));
        tree.branch_mut(&salving).unwrap().action_facts.insert("source".into(), ActionFinishedFact {
            usage: None,
            action_id: "source".into(), action_kind: ActionKind::ToolExecution, status: ActionStatus::Succeeded,
            timestamp_ms: 2, started_at_ms: None, result: Some(json!({"tool_name":"bash"})), evidence: None, tool_calls: None,
        });
        let reuse: ToolReuse = serde_json::from_value(json!({"sources":[{"action_id":"source"}],"target_action_id":"target"})).unwrap();
        assert!(tree.candidate_due(&yielding));
        assert!(tree.candidate_due(&salving));
        assert!(tree.valid_tool_reuse(tree.branch(&salving).unwrap(), &[reuse.clone()]));
        let outcome = |branch_id, intent| BranchDispositionOutcome { branch_id, outcome: ValidationOutcome {
            compatible: false, verdict: "incompatible".into(), validated_at_ms: None,
            validation_duration_ms: None, intent, audit: None, policy_error: None,
        }};
        let result = ControlResult::Dispositions(vec![
            outcome(yielding.clone(), DispositionIntent::Yield(PartialDisposition::default(), YieldOptions::default())),
            outcome(salving.clone(), DispositionIntent::Salvage(PartialDisposition { results: vec![], reuse: Some(vec![reuse]), model_output: None })),
        ]);
        let mut actions = ControlActions::default();
        tree.complete_dispose(1, "authority".into(), vec![yielding, salving.clone()], Ok(result), &mut actions).unwrap();
        assert_eq!(tree.pending_acceptance.as_ref().map(|pending| &pending.branch_id), Some(&salving));
        assert!(!tree.chance(&chance).unwrap().continuation_released_by_yield);
        assert!(actions.commands.iter().any(|command| matches!(command,
            AgentCommand::PrepareAcceptance { branch_id, reuse_tool_result: Some(reuse), .. }
            if branch_id == &salving && reuse[0]["target_action_id"] == "target")));
        assert!(!actions.commands.iter().any(|command| matches!(command,
            AgentCommand::ResolvePending { operation_id, outcome: Some(outcome), .. }
            if operation_id == "model" && outcome["phase"] == "continue")));
    }
}
