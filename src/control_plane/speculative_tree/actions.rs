
use super::*;

fn keep_reference_notification(notification: &str, result: &Value) -> bool {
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
    Select(Vec<String>),
    Predict(ToolPending),
    Launch(ToolPending),
    Mark(ToolPending),
    ReleaseMark(String, String),
    Establish(AgentCommand),
    Validate(String),
    Dispose(String, String),
    SuspendAcceptance(String),
    ResumeAcceptance(String),
    Promote(String, Value),
    Terminate(String),
    Cleanup(String),
    Rebalance,
}

impl ControlOperation {
    pub fn references(&self, branch: &str) -> bool {
        self.branch() == Some(branch)
            || matches!(self, Self::Establish(AgentCommand::StartCandidate {parent_branch_id, ..}) if parent_branch_id == branch)
    }

    pub fn branch(&self) -> Option<&str> {
        match self {
            Self::Select(_) | Self::Rebalance => None,
            Self::Predict(tool) | Self::Launch(tool) | Self::Mark(tool) => Some(&tool.branch_id),
            Self::ReleaseMark(branch, _) => Some(branch),
            Self::Establish(command) => Some(command.branch_id()),
            Self::Validate(id) | Self::Dispose(id, _) | Self::SuspendAcceptance(id) | Self::ResumeAcceptance(id)
            | Self::Promote(id, _) | Self::Terminate(id) | Self::Cleanup(id) => {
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
}

#[derive(Serialize)]
pub enum ControlResult {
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
    Disposition(bool, String, Option<String>, Option<u64>),
    AcceptanceDisposition(
        bool,
        String,
        Option<String>,
        Option<u64>,
        bool,
        Option<Value>,
        Option<Value>,
    ),
    Acceptance(
        Option<crate::protocol::contract::Acceptance>,
        Option<crate::protocol::contract::ExecutionAccess>,
        Option<String>,
    ),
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
    Validate(Option<ValidationVersions>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct ValidationVersions {
    authority: u64,
    candidate: u64,
    parent: u64,
    chance: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(super) enum DeferredValidation {
    Match(Option<ValidationVersions>),
    Yield { status: BranchStatus, turn_active: bool, result_count: usize },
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
            ControlOperation::Validate(id) | ControlOperation::Dispose(id, _) => {
                WorkDependencies::Validate(self.validation_versions(id))
            }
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
            ControlOperation::Dispose(candidate, resolution) if matches!(resolution.as_str(), "extent_reached" | "rejected") => {
                self.extent_disposals.remove(candidate);
            }
            _ => {}
        }
        if matches!(work, ControlOperation::Dispose(_, resolution) if resolution == "preempted") {
            // Re-evaluate with the current branch facts when a preemption loses its disposition.
            self.rebalance_epoch = None;
        }
        if let ControlOperation::Validate(candidate) = work
            && self
                .branches
                .get(candidate)
                .is_some_and(|branch| branch.allow_promote && self.authority_advanced_past(branch))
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
        let facts = self.yield_boundary_results.get(candidate);
        let result_count = self.action_facts.get(candidate).into_iter().flat_map(|facts| facts.values())
            .filter(|fact| facts.is_none_or(|ids| ids.contains(&fact.action_id)) && matches!((fact.action_kind, fact.status),
                (ActionKind::ToolExecution, ActionStatus::Succeeded | ActionStatus::Failed)
                | (ActionKind::ModelInference, ActionStatus::Succeeded))).count();
        DeferredValidation::Yield { status: branch.status, turn_active: branch.execution_state.turn_active, result_count }
    }

    pub(super) fn yield_candidate_stopped(&self, branch: &BranchRecord) -> bool {
        branch.status == BranchStatus::Blocked(BlockedReason::ExtentReached)
            || !branch.execution_state.turn_active
    }

    pub(super) fn yield_pending(&self, candidate: &str) -> bool {
        let current = self.yield_progress(candidate);
        let DeferredValidation::Yield { result_count, .. } = current else { unreachable!() };
        let previous = self.deferred_validations.get(candidate);
        let delivered = match previous {
            Some(DeferredValidation::Yield { result_count, .. }) => *result_count,
            _ => 0,
        };
        result_count > delivered
            || (result_count > 0 && self.yield_candidate_stopped(&self.branches[candidate])
                && previous.is_some_and(|saved| *saved != current))
    }

    fn collect_completed_yield(&mut self, branch: &str) {
        self.yield_boundary_results = self.pending_candidates().into_iter().filter(|id| {
            let candidate = &self.branches[id];
            self.chance_parent(candidate) == Some(branch) && (!candidate.allow_promote
                || candidate.is_decidable() && self.candidate_outcome(id).is_some())
        }).map(|id| {
            let facts = self.action_facts.get(&id).into_iter().flat_map(|facts| facts.keys()).cloned().collect();
            (id, facts)
        }).collect();
    }

    fn flush_model_admission(&mut self, actions: &mut ControlActions) -> io::Result<()> {
        let Some((parent, ..)) = &self.pending_model_admission else { return Ok(()) };
        if self.authority_branch_id.as_deref() != Some(parent) {
            self.pending_model_admission = None;
            self.yield_boundary_results.clear();
            return Ok(());
        }
        if self.has_pending_yield(parent) { return Ok(()) }
        let (_, _, request) = self.pending_model_admission.take().unwrap();
        self.yield_boundary_results.clear();
        self.admit_action(request, actions)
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
            if !candidate.allow_promote {
                return (candidate.is_decidable() || candidate.status == BranchStatus::Blocked(BlockedReason::Rebalanced))
                    && self.yield_pending(&candidate.branch_id);
            }
            self.yield_boundary_results.contains_key(&candidate.branch_id)
                && (self.candidate_due(&candidate.branch_id) || self.work_operations().any(|work| {
                    matches!(work, ControlOperation::Validate(id) if id == &candidate.branch_id)
                }))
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
        let parent = self.branches.get(&chance.parent_branch_id)?;
        Some(ValidationVersions {
            authority: self.authority_version,
            candidate: candidate.version,
            parent: parent.version,
            chance: chance.version,
        })
    }

    pub(super) fn validation_deferred(&self, candidate: &str, saved: &DeferredValidation) -> bool {
        matches!(saved, DeferredValidation::Match(versions) if *versions == self.validation_versions(candidate))
    }

    pub fn speculative_admission(&mut self, message: AgentMessage) -> io::Result<ControlActions> {
        let AgentMessage::SpeculativeAdmissionRequest { task_id, branch_id, action_id, action_kind, policy_digest, rule_name, .. } = &message else {
            return Err(invalid_input("expected speculative admission request"));
        };
        if task_id != &self.execution_id {
            return Err(invalid_input("action task does not match tree"));
        }
        let authority_model = *action_kind == ActionKind::ModelInference
            && self.authority_branch_id.as_deref() == Some(branch_id);
        match (policy_digest, rule_name) {
            (Some(digest), Some(name)) if self.local_policy_digest.as_ref() == Some(digest)
                && self.local_policy_rules.contains_key(name) => {},
            (None, None) if authority_model => {},
            _ => return Err(io::Error::new(io::ErrorKind::PermissionDenied,
                "speculative admission does not use the delivered local Policy")),
        }
        let mut actions = ControlActions::default();
        if self.stopping { return Ok(actions); }
        if authority_model {
            if let Some((owner, pending, _)) = &self.pending_model_admission
                && owner == branch_id {
                if pending == action_id { return Ok(actions); }
                return Err(invalid_input("Authority already has a pending model admission"));
            }
            self.collect_completed_yield(branch_id);
            self.pending_model_admission = Some((branch_id.clone(), action_id.clone(), message));
            self.flush_model_admission(&mut actions)?;
        } else {
            self.admit_action(message, &mut actions)?;
        }
        Ok(actions)
    }

    fn admit_action(&mut self, message: AgentMessage, actions: &mut ControlActions) -> io::Result<()> {
        let AgentMessage::SpeculativeAdmissionRequest {
            branch_id, policy_digest, rule_name, action_id: operation_id, name: tool_name, arguments,
            checkpoint, action_kind, parent_action_id, timestamp_ms, ..
        } = message else { unreachable!() };
        self.register_action(&branch_id, operation_id.clone(), ActionRecord {
            action_kind, name: tool_name.clone(), parent_action_id, arguments: None, started_at_ms: None,
        })?;
        let branch = self.branch(&branch_id)?;
        // Admission can cross the acceptance pause in transit. The Agent
        // still waits for acceptance before executing this action.
        if policy_digest.is_none() || !branch.allow_promote || branch.status == BranchStatus::Promoting {
            return self.release_authority(&branch_id, &operation_id, None, actions);
        }
        let branch_live = self.branches.get(&branch_id).is_some_and(|branch| {
            branch.status.is_live_authority() || branch.status.is_live_candidate()
        });
        if self.stopping
            || !branch_live
            || self.chances.values().any(|chance| chance.parent_branch_id == branch_id && chance.operation_id == operation_id)
        {
            return Ok(());
        }
        self.admit_chance(
            &branch_id,
            &operation_id,
            &tool_name,
            rule_name,
            arguments,
            checkpoint,
            Some(timestamp_ms),
        )?;
        Ok(())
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
        // Filter against the versions used for evaluation before applying its own writes.
        let (work, result) = self.filter_work_results(work, result, &dependencies);
        let result = match result {
            Ok(ControlResult::WithPolicyState { result, updates }) => {
                for (branch, patch) in updates {
                    if self.branches.get(&branch).is_some_and(|b| !b.status.is_discarded())
                        && patch.iter().any(|(key, value)| self.policy_state.get(&branch)
                            .and_then(|state| state.get(key)) != Some(value))
                    {
                        self.prediction_mut(&branch)?;
                        self.policy_state.entry(branch).or_default().extend(patch);
                    }
                }
                Ok(*result)
            }
            other => other,
        };
        match work {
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
            ControlOperation::Rebalance => {
                self.complete_rebalance(result, &mut actions)?;
            }
            ControlOperation::Establish(command) => {
                let AgentCommand::StartCandidate { branch_id, .. } = &command else {
                    return Err(io::Error::other(
                        "establishment work is missing a StartCandidate command",
                    ));
                };
                let branch = branch_id.clone();
                self.complete_establish(command, result, &mut actions, &branch)?;
            }
            ControlOperation::Validate(candidate) => {
                self.complete_validate(id, candidate, None, result, &mut actions)?;
            }
            ControlOperation::Dispose(candidate, resolution) => {
                self.complete_validate(id, candidate, Some(&resolution), result, &mut actions)?;
            }
            ControlOperation::SuspendAcceptance(candidate) => {
                if result.is_ok() {
                    let part = if let Some((id, record)) = self.pending_acceptance.as_mut()
                        && *id == candidate
                    {
                        record["suspended"] = json!(true);
                        record["full"] == false
                    } else {
                        return Err(io::Error::other(
                            "acceptance target paused without a pending acceptance",
                        ));
                    };
                    if !self.stopping {
                        if self.transfer_target(self.branch(&candidate)?, part).is_some() {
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
                    actions
                        .commands
                        .extend(self.cancel_acceptance(&candidate, &reason)?);
                }
            }
            ControlOperation::ResumeAcceptance(parent) => {
                result.map_err(io::Error::other)?;
                if !self.stopping {
                    actions.commands.push(self.make_cancel_acceptance(&parent)?);
                }
            }
            ControlOperation::Promote(candidate, record) => {
                self.complete_promote(candidate, record, result, &mut actions)?;
            }
            ControlOperation::Terminate(branch) => {
                self.complete_terminate_or_cleanup(
                    &branch,
                    RuntimeExecutionState::Terminated,
                    result,
                    &mut actions,
                )?;
            }
            ControlOperation::Cleanup(branch) => {
                self.complete_terminate_or_cleanup(
                    &branch,
                    RuntimeExecutionState::Cleaned,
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
            (ControlOperation::Validate(id) | ControlOperation::Dispose(id, _), WorkDependencies::Validate(versions)) => {
                versions.is_none() || *versions != self.validation_versions(id)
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
                self.change_chance_stage(chance_id, ChanceStage::Discarded(DiscardedReason::NotSelected),
                    reason.as_deref().unwrap_or("Policy abstained"))?;
                self.authorize_authority(chance_id, actions)?;
            }
            Ok(ControlResult::Predictions(predictions)) => {
                for prediction in predictions {
                    let command = self.create_candidate(chance_id, &prediction)?;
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
                    actions.commands.push(command);
                    if prediction["payload"]["kind"] == "predicted_tool_calls" {
                        self.establish_candidate(&child, actions)?;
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

    fn authorize_authority(&mut self, id: &str, actions: &mut ControlActions) -> io::Result<()> {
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
        if self.stopping {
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
                    if !self.work_operations().any(|work| work.branch() == Some(&branch_id)) {
                        self.schedule(ControlOperation::Dispose(branch_id, "preempted".into()), actions);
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
            Ok(ControlResult::EnvironmentFailed(environment_id, reason)) => {
                self.bind_environment(branch, environment_id)?;
                Err(reason)
            }
            other => other,
        };
        match result {
            Ok(ControlResult::Environment(environment_id, access)) => {
                if self.branch(branch)?.environment_id() != Some(&environment_id) {
                    self.bind_environment(branch, environment_id.clone())?;
                }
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
                if !self.stopping && candidate.status.is_live_candidate()
                {
                    if let AgentCommand::StartCandidate { operation_id, execution_access, .. } = command {
                        actions.commands.push(self.resolve_pending(branch, &operation_id,
                            json!({"phase":"bind_environment", "environment_id":environment_id, "execution_access":execution_access}))?);
                    }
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
        self.record_public_nle_map_action(&branch_id, &operation_id, &evidence)?;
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

    pub(super) fn discard_chance_candidates(
        &mut self, id: &str, why: DiscardedReason, reason: &str, actions: &mut ControlActions,
    ) -> io::Result<()> {
        for branch in self.chance(id)?.branch_ids.clone() {
            if self.branches.get(&branch).is_some_and(|b| b.status.is_live_candidate()) {
                self.discard_candidate_and_release(&branch, why, reason, actions)?;
            }
        }
        Ok(())
    }

    pub(super) fn release_authority_continuation(&mut self, id: &str, actions: &mut ControlActions) -> io::Result<()> {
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
                actions.commands.push(self.resolve_pending(
                    &parent,
                    &operation,
                    json!({"phase":"continue"}),
                )?);
            }
            self.chance_mut(id)?.tool_continuation_pending = false;
            if model_pending {
                self.finish_chance_wait(id)?;
            }
        }
        Ok(())
    }

    fn has_replacement_candidate(&self, chance: &ChanceRecord, except: Option<&str>) -> bool {
        chance.branch_ids.iter().any(|id| {
            Some(id.as_str()) != except && self.branches.get(id).is_some_and(|branch| {
                branch.allow_promote && (branch.status.is_live_candidate() || branch.status == BranchStatus::Promoting)
            })
        })
    }

    fn establish_candidate(&mut self, branch: &str, actions: &mut ControlActions) -> io::Result<()> {
        let prediction = self.branch_proposal(branch).ok_or_else(|| invalid_input("missing Proposal"))?.payload.clone().unwrap_or(Value::Null);
        let command = self.candidate_start_command(branch, prediction)?;
        self.record_runtime_state(branch, RuntimeExecutionState::EnvironmentRequested)?;
        self.schedule(ControlOperation::Establish(command), actions);
        Ok(())
    }

    fn complete_validate(
        &mut self,
        validation_id: u64,
        candidate: String,
        resolution: Option<&str>,
        result: Result<ControlResult, String>,
        actions: &mut ControlActions,
    ) -> io::Result<()> {
        if let Ok(ControlResult::AcceptanceDisposition(.., Some(audit))) = &result {
            actions
                .records
                .push(json!({"message": "policy_audit", "branch_id": candidate, "audit": audit}));
        }
        if self.stopping
            || match resolution {
                None => !self.candidate_due(&candidate),
                Some(resolution) => {
                    let branch = self.branch(&candidate)?;
                    !branch.status.is_live_candidate()
                        // Preemption must not deliver just part of a stopped candidate's
                        // batch before a boundary. Terminal disposal can settle it directly.
                        || resolution == "preempted"
                            && !branch.allow_promote
                            && self.yield_candidate_stopped(branch)
                            && self.yield_pending(&candidate)
                            && !self.candidate_due(&candidate)
                }
            }
        {
            return Ok(());
        }
        let (compatible, verdict, notification, validated_at_ms, transfer, part, error) =
            match result {
                Ok(ControlResult::AcceptanceDisposition(
                    compatible,
                    verdict,
                    notification,
                    validated_at_ms,
                    full,
                    part,
                    _,
                )) => (
                    compatible,
                    verdict,
                    notification,
                    validated_at_ms,
                    Some(full),
                    part,
                    None,
                ),
                Ok(ControlResult::Disposition(
                    compatible,
                    verdict,
                    notification,
                    validated_at_ms,
                )) => (
                    compatible,
                    verdict,
                    notification,
                    validated_at_ms,
                    None,
                    None,
                    None,
                ),
                Err(error) => (false, "error".into(), None, None, None, None, Some(error)),
                _ => return Err(io::Error::other("unexpected validation result")),
            };
        let branch = self.branch(&candidate)?;
        let Some(chance_id) = branch.chance_id.clone() else {
            return Ok(());
        };
        let proposal = self.branch_proposal(&candidate).cloned();
        let salvage = part
            .as_ref()
            .is_some_and(|part| part["intent"] == "Salvage");
        let allow_promote = branch.allow_promote;
        let unbound = branch.environment_id.is_none();
        let compatible = compatible && allow_promote;
        let stopped = self.yield_candidate_stopped(branch)
            && self.yield_boundary_results.get(&candidate).is_none_or(|ids| {
                self.action_facts.get(&candidate).is_none_or(|facts| facts.values().all(|fact| {
                    !matches!(fact.status, ActionStatus::Succeeded | ActionStatus::Failed)
                        || ids.contains(&fact.action_id)
                }))
            });
        let mut record = json!({"branch_id":candidate, "hypothesis":proposal.as_ref().map(|p|&p.payload), "verdict":verdict, "policy_error":error, "accepted":compatible});
        if let Some(part) = part.as_ref().filter(|part| part["intent"] == "Yield")
            && (!self.task_finishing || !allow_promote)
            && resolution != Some("preempted")
            && self.apply_yield(&candidate, &chance_id, part, actions)?
        {
            if allow_promote || part["results"].as_array().is_some_and(|results| !results.is_empty()) {
                record["disposition"] = json!("Yield");
                record["part"] = part.clone();
                actions.records.push(record);
            }
            let deferred = allow_promote && verdict == "indeterminate"
                && part["results"].as_array().is_some_and(Vec::is_empty)
                && !self.branch(&candidate)?.allow_promote;
            if (stopped || self.task_finishing) && !deferred {
                self.discard_candidate_and_release(
                    &candidate,
                    DiscardedReason::MatchRejected,
                    "Candidate stopped after Yield",
                    actions,
                )?;
            } else {
                if deferred {
                    self.deferred_validations.remove(&candidate);
                } else {
                    let versions = if !self.branch(&candidate)?.allow_promote {
                        self.yield_progress(&candidate)
                    } else {
                        DeferredValidation::Match(self.validation_versions(&candidate))
                    };
                    self.deferred_validations.insert(candidate.clone(), versions);
                }
            }
            return Ok(());
        }
        // A retired candidate can still hand off notifications without reopening acceptance.
        let retired_salvage = if (!allow_promote && !compatible) || unbound {
            part.as_ref().filter(|part| {
                part["intent"] == "Salvage" && part["results"].as_array().is_some_and(|results| {
                    results.iter().all(|result| result["files"] == json!([]))
                })
            })
        } else {
            None
        };
        if let Some(part) = retired_salvage
            && self.apply_yield(&candidate, &chance_id, part, actions)?
        {
            record["disposition"] = json!("Salvage");
            record["part"] = part.clone();
            actions.records.push(record);
            self.queue_disposition_settlement(&candidate, false, "Salvage")?;
            self.discard_candidate_and_release(
                &candidate, DiscardedReason::MatchRejected, "Delivered remaining candidate results", actions,
            )?;
            return Ok(());
        }
        if !allow_promote
            && !stopped
            && transfer != Some(true)
            && error.is_none()
            && verdict != "discard"
            && resolution != Some("preempted")
        {
            self.deferred_validations
                .insert(candidate.clone(), self.yield_progress(&candidate));
            return Ok(());
        }
        if allow_promote && proposal.is_some() && (verdict == "wait" || (verdict == "indeterminate" && !salvage)) {
            let snapshot = DeferredValidation::Match(self.validation_versions(&candidate));
            self.deferred_validations.insert(candidate, snapshot);
            return Ok(());
        }
        self.deferred_validations.remove(&candidate);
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
        if resolution.is_none() && error.is_none() && allow_promote {
            self.record_validation(
                &chance_id,
                &proposal.proposal_id,
                validation_id,
                validated_at_ms,
            );
        }
        let branch = self.branch(&candidate)?;
        let ancestor_unresolved = (salvage || (compatible && transfer.is_none()))
            && self.ancestor_assumptions_unresolved(branch);
        if self.can_accept(
            &candidate,
            compatible || (salvage && !ancestor_unresolved),
            transfer,
        ) {
            if let Some(notification) = notification {
                record["notification"] = json!(notification);
            }
            return self.request_candidate_acceptance(
                candidate,
                &chance_id,
                (resolution.is_none() && allow_promote).then_some(validation_id),
                transfer,
                part,
                record,
                actions,
            );
        }
        if compatible && transfer.is_none() && ancestor_unresolved {
            // A matching nested Proposal waits for ancestor validation before it can commit.
            actions.records.push(json!({
                "branch_id": candidate,
                "hypothesis": proposal.payload,
                "verdict": verdict,
                "disposition": "Wait",
                "reason": "ancestor Proposal is not confirmed"
            }));
            return Ok(());
        }
        self.discard_after_validation(
            &candidate,
            resolution,
            &verdict,
            error.as_deref(),
            record,
            actions,
        )
    }

    fn request_candidate_acceptance(
        &mut self,
        candidate: String,
        chance_id: &str,
        validation_id: Option<u64>,
        transfer: Option<bool>,
        part: Option<Value>,
        mut record: Value,
        actions: &mut ControlActions,
    ) -> io::Result<()> {
        let branch = self.branch(&candidate)?;
        let previous_status = branch.status;
        let unbound_local = branch.environment_id.is_none();
        let salvage = part
            .as_ref()
            .is_some_and(|part| part["intent"] == "Salvage");
        if unbound_local && transfer == Some(false) {
            return self.discard_candidate_and_release(&candidate, DiscardedReason::MatchRejected,
                "Candidate has no Environment from which to transfer files", actions);
        }
        if let Some(validation_id) = validation_id {
            self.chance_mut(chance_id)?.validation_id = Some(validation_id);
        }
        self.record_runtime_state(&candidate, RuntimeExecutionState::PromotionRequested)?;
        self.change_status(
            &candidate,
            BranchStatus::Promoting,
            if salvage {
                "Runtime salvage requested"
            } else {
                "Runtime acceptance requested"
            },
        )?;
        if unbound_local {
            let mut command = self.make_promote_command(
                &candidate,
                record["notification"].as_str().map(str::to_owned),
                false,
            )?;
            if let AgentCommand::Promote {
                reuse_parent_environment,
                ..
            } = &mut command
            {
                *reuse_parent_environment = true;
            }
            self.record_runtime_state(&candidate, RuntimeExecutionState::Promoted)?;
            record["disposition"] = json!("Promote");
            record["outcome"] = json!("full");
            self.pending_acceptance = Some((candidate, record.clone()));
            actions.records.push(record);
            actions.commands.push(command);
        } else if let Some(full) = transfer {
            record["previous_status"] = json!(previous_status);
            record["full"] = json!(full);
            record["part"] = part.unwrap_or(Value::Null);
            let partial = record["full"] == false;
            self.pending_acceptance = Some((candidate.clone(), record));
            actions
                .commands
                .push(self.make_prepare_acceptance(&candidate, false, partial)?);
        } else {
            self.schedule(ControlOperation::Promote(candidate, record), actions);
        }
        Ok(())
    }

    fn discard_after_validation(
        &mut self,
        candidate: &str,
        resolution: Option<&str>,
        verdict: &str,
        error: Option<&str>,
        mut record: Value,
        actions: &mut ControlActions,
    ) -> io::Result<()> {
        let why = if error.is_some() {
            DiscardedReason::Failed
        } else if resolution == Some("preempted") {
            DiscardedReason::BudgetExhausted
        } else {
            DiscardedReason::MatchRejected
        };
        self.discard_candidate_and_release(
            candidate,
            why,
            &format!(
                "Validation disposition: {verdict}; {}",
                error.unwrap_or("no policy error")
            ),
            actions,
        )?;
        if let Some(chance_id) = self.branch(candidate)?.chance_id.clone() {
            self.release_authority_continuation(&chance_id, actions)?;
        }
        record["disposition"] = json!("Discard");
        actions.records.push(record);
        Ok(())
    }

    fn apply_yield(
        &mut self, candidate: &str, chance_id: &str, part: &Value, actions: &mut ControlActions,
    ) -> io::Result<bool> {
        let branch = self.branch(candidate)?;
        let chance = self.chance(chance_id)?;
        let parent = chance.parent_branch_id.clone();
        let target = self.branch(&parent)?;
        if !(target.status.is_live_authority() || target.is_decidable())
            || self.ancestor_assumptions_unresolved(branch)
        {
            return Ok(false);
        }
        let operation = chance.operation_id.clone();
        let arrived = chance.authority == AuthorityState::Arrived;
        let authority_moved = arrived || self.authority_advanced_past(branch);
        let loses_promotion = authority_moved && branch.allow_promote;
        let can_release = branch.allow_promote
            && (!authority_moved || !self.has_replacement_candidate(chance, Some(candidate)));
        let release_model = can_release && arrived && chance.speculation_kind == Some(ActionKind::ModelInference)
            && self.chance_waiting_live(chance);
        let release_tool = can_release && chance.tool_continuation_pending;
        let mut ids = BTreeSet::new();
        let mut references = Vec::new();
        let notifications: Vec<_> = part["results"].as_array().into_iter().flatten().filter_map(|result| {
            let id = result["id"].as_str()?;
            let notification = result["notification"].as_str()?;
            if result["files"] != json!([]) || branch.yielded_action_ids.contains(id) || !ids.insert(id.to_owned()) {
                return None;
            }
            if let Some(fact) = self.action_facts.get(candidate).and_then(|facts| facts.get(id))
                && let Some(output) = fact.result.as_ref()
                && matches!(output["tool_name"].as_str(), Some("read" | "bash"))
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
            Some(notification)
        }).collect();
        if !notifications.is_empty() || release_model || release_tool || loses_promotion {
            actions.commands.push(self.resolve_pending(&parent, &operation,
                json!({"phase": if release_model || release_tool { "continue" } else { "notify" }, "notification": notifications.join("\n"),
                    "yield_candidate": authority_moved.then_some(candidate)}))?);
        }
        self.record_policy_deliveries(candidate, &parent, references.iter());
        if !references.is_empty() {
            self.branch_mut(&parent)?;
            self.yielded_results.entry(parent.clone()).or_default().extend(references);
        }
        if release_model {
            self.finish_chance_wait(chance_id)?;
        }
        if release_model || release_tool {
            let chance = self.chance_mut(chance_id)?;
            chance.tool_continuation_pending = false;
            chance.continuation_released_by_yield = true;
        }
        if loses_promotion {
            self.extent_disposals.remove(candidate);
        }
        let branch = self.branch_mut(candidate)?;
        branch.allow_promote &= !authority_moved;
        branch.yielded_action_ids.extend(ids);
        if branch.status == BranchStatus::Finished && branch.execution_state.turn_active {
            self.change_status(candidate, BranchStatus::Running, "Candidate turn continues after Yield")?;
        }
        Ok(true)
    }

    pub(super) fn record_policy_deliveries<'a>(&mut self, source: &str, branch: &str, results: impl IntoIterator<Item = &'a Value>) {
        if self.branch_proposal(source).is_some_and(|proposal| proposal.environment_base == crate::protocol::contract::EnvironmentBase::Initial) {
            return;
        }
        let deliveries: Vec<_> = results.into_iter().filter(|result| result["tool_name"] == "bash")
            .filter_map(|result| {
                let command = result["arguments"]["command"].as_str()?;
                if command.len() > 4096 { return None; }
                Some(json!({"tool_name":"bash", "arguments":{"command":command},
                    "action_id":result["action_id"], "status":result["status"],
                    "timestamp_ms":result["timestamp_ms"], "started_at_ms":result["started_at_ms"],
                    "exit_code":result["result"]["exit_code"].as_i64()
                        .or_else(|| result["result"]["details"]["exitCode"].as_i64())}))
            }).collect();
        if deliveries.is_empty() { return; }
        if self.prediction_mut(branch).is_err() { return; }
        let state = self.policy_state.entry(branch.into()).or_default()
            .entry("delivered_results").or_insert_with(|| json!([]));
        let entries = state.as_array_mut().expect("managed delivery state is an array");
        entries.extend(deliveries);
        entries.drain(..entries.len().saturating_sub(32));
    }

    fn complete_promote(
        &mut self,
        candidate: String,
        mut record: Value,
        result: Result<ControlResult, String>,
        actions: &mut ControlActions,
    ) -> io::Result<()> {
        if record.get("full").is_some() {
            let ControlResult::Acceptance(outcome, access, reason) =
                result.map_err(io::Error::other)?
            else {
                return Err(io::Error::other("Runtime acceptance receipt missing"));
            };
            if let Some(outcome) = outcome {
                use crate::protocol::contract::Acceptance;
                let part = !matches!(outcome, Acceptance::Full);
                let notification = match &outcome {
                    Acceptance::Full => record["notification"].as_str().map(str::to_owned),
                    Acceptance::PartResults { results } => {
                        let mut notifications = Vec::with_capacity(results.len());
                        for id in results {
                            let descriptions = record["part"]["results"].as_array().ok_or_else(|| {
                                io::Error::other("partial acceptance is missing result descriptions")
                            })?;
                            let description = descriptions.iter().find(|result| result["id"] == *id)
                                .ok_or_else(|| io::Error::other(format!("partial acceptance returned unknown result {id}")))?;
                            let notification = description["notification"].as_str().ok_or_else(|| {
                                io::Error::other(format!("accepted result {id} is missing a notification"))
                            })?;
                            notifications.push(format!("Accepted result: {notification}"));
                        }
                        Some(notifications.join("\n"))
                    }
                    Acceptance::Part { scopes } => {
                        let selected = &record["part"]["scopes"];
                        let result = record["part"]["notification"]
                            .as_str()
                            .filter(|_| *selected == json!(scopes));
                        Some(format!(
                            "Speculative acceptance committed filesystem scopes {}.{}",
                            json!(scopes),
                            result
                                .map(|text| format!(" Accepted result: {text}"))
                                .unwrap_or_default()
                        ))
                    }
                };
                if !part && access.is_none() {
                    return Err(io::Error::other(
                        "full acceptance is missing target execution access",
                    ));
                }
                if !part {
                    self.record_runtime_state(&candidate, RuntimeExecutionState::Promoted)?;
                }
                let reuse = record["part"]["reuse_tool_result"].as_array().map(|mappings| {
                    mappings.iter().filter(|mapping| match &outcome {
                        Acceptance::PartResults { results } => results.iter().any(|id| mapping["source_action_id"] == *id),
                        Acceptance::Part { .. } => true,
                        Acceptance::Full => false,
                    }).cloned().collect::<Vec<_>>()
                }).filter(|mappings| !mappings.is_empty()).map(|mappings| json!(mappings));
                let mut command = self.make_promote_command(&candidate, notification.filter(|_| reuse.is_none()), part)?;
                if let AgentCommand::Promote {
                    execution_access,
                    parent_branch_id,
                    reuse_tool_result,
                    ..
                } = &mut command
                {
                    *reuse_tool_result = reuse;
                    let parent = self.chance_parent(self.branch(&candidate)?);
                    *parent_branch_id = parent.filter(|parent| Some(*parent) != self.authority_branch_id.as_deref()).map(str::to_owned);
                    *execution_access = access;
                }
                record["disposition"] = if part {
                    json!("Salvage")
                } else {
                    json!("Promote")
                };
                record["outcome"] = json!(outcome);
                self.pending_acceptance = Some((candidate.clone(), record.clone()));
                actions.commands.push(command);
            } else {
                self.record_runtime_state(&candidate, RuntimeExecutionState::Failed)?;
                record["disposition"] = json!("Discard");
                record["runtime_promote_error"] = json!(reason);
                actions.commands.extend(
                    self.cancel_acceptance(&candidate, "Runtime did not accept the transfer")?,
                );
            }
            actions.records.push(record);
            return Ok(());
        }
        let succeeded = result.is_ok();
        self.record_runtime_state(
            &candidate,
            if succeeded {
                RuntimeExecutionState::Promoted
            } else {
                RuntimeExecutionState::Failed
            },
        )?;
        if !self.stopping && self.branches[&candidate].status == BranchStatus::Promoting {
            let notification = record
                .get("notification")
                .and_then(Value::as_str)
                .map(str::to_owned);
            actions.commands.extend(self.finish_runtime_promotion(
                &candidate,
                succeeded,
                notification,
            )?);
            record["disposition"] = json!(if succeeded { "Promote" } else { "Discard" });
            record["runtime_promote_error"] = json!(result.err());
            actions.records.push(record);
        }
        Ok(())
    }

    fn complete_terminate_or_cleanup(
        &mut self,
        branch: &str,
        state: RuntimeExecutionState,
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
        self.record_runtime_state(branch, state)?;
        if state == RuntimeExecutionState::Terminated {
            self.schedule(ControlOperation::Cleanup(branch.to_string()), actions);
        }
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

    pub fn pending_work(&self) -> bool {
        !self.pending_work.is_empty()
    }

    pub fn progress(&mut self, _capabilities: &RuntimeCapabilities) -> io::Result<ControlActions> {
        let mut actions = ControlActions::default();
        self.check_command_deadlines()?;
        if self.stopping {
            actions.commands.extend(self.shutdown_cleanup()?);
        } else if let Some((candidate, record)) = self.pending_acceptance.as_mut() {
            if let Some(parent) = record["resume_parent"].as_str().map(str::to_owned) {
                self.pending_acceptance = None;
                self.schedule(ControlOperation::ResumeAcceptance(parent), &mut actions);
            } else if record["interrupted"] == true
                && record.get("outcome").is_none()
                && !self.pending_work.values().any(|work| matches!(&work.operation, ControlOperation::SuspendAcceptance(id) if id == candidate))
                && record["parked"] == true
            {
                let candidate = candidate.clone();
                actions.commands.extend(self.cancel_acceptance(&candidate, "Execution interrupted before acceptance")?);
            } else if record["prepared"] == true && record.get("outcome").is_none() {
                let (candidate, record) = self.pending_acceptance.take().ok_or_else(|| {
                    io::Error::other("prepared acceptance is missing its pending record")
                })?;
                self.schedule(ControlOperation::Promote(candidate, record), &mut actions);
            } else if record["parked"] == true && record.get("suspend_requested").is_none() {
                record["suspend_requested"] = json!(true);
                let candidate = candidate.clone();
                self.schedule(ControlOperation::SuspendAcceptance(candidate), &mut actions);
            }
        }
        self.sweep_chances(&mut actions)?;
        if !self.stopping {
            self.progress_chances(&mut actions)?;
            for candidate in self.pending_candidates() {
                if self.work_operations().any(|work| work.branch() == Some(candidate.as_str())) {
                    continue;
                }
                let branch = &self.branches[&candidate];
                let candidate_due = self.candidate_due(&candidate);
                let terminal_resolution = match branch.status {
                    BranchStatus::Blocked(BlockedReason::ExtentReached)
                        if !branch.allow_promote || !candidate_due => Some("extent_reached"),
                    BranchStatus::Finished if !branch.allow_promote && self.yield_candidate_stopped(branch) => Some("rejected"),
                    _ => None,
                };
                if !branch.allow_promote
                    && (self.task_finishing || self.yield_candidate_stopped(branch))
                    && !self.yield_pending(&candidate)
                {
                    self.discard_candidate_and_release(&candidate, DiscardedReason::MatchRejected, "Candidate has no remaining results", &mut actions)?;
                    continue;
                }
                if let Some(resolution) = terminal_resolution {
                    if self.branch_proposal(&candidate).is_some()
                        && self.extent_disposals.insert(candidate.clone())
                    {
                        self.schedule(ControlOperation::Dispose(candidate, resolution.into()), &mut actions);
                    }
                    continue;
                }
                if branch.environment_id.is_none()
                    && branch.execution_state.runtime == RuntimeExecutionState::EnvironmentRequested
                    && !self.work_operations().any(|work| matches!(work,
                        ControlOperation::Mark(tool) | ControlOperation::Launch(tool)
                            if branch.chance_id.as_deref() == Some(&tool.chance_id)))
                {
                    self.establish_candidate(&candidate, &mut actions)?;
                } else if candidate_due {
                    // Apply each verdict before checking the next sibling's live count.
                    let chance = &branch.chance_id;
                    let boundary_parent = self.pending_model_admission.as_ref().map(|(parent, ..)| parent.as_str());
                    if !self.work_operations().any(|work| matches!(work,
                        ControlOperation::Validate(id) if &self.branches[id].chance_id == chance
                            || !branch.allow_promote && boundary_parent.is_some()
                                && self.chance_parent(branch) == boundary_parent
                                && self.chance_parent(&self.branches[id]) == boundary_parent)) {
                        self.schedule(ControlOperation::Validate(candidate), &mut actions);
                    }
                }
            }
            self.flush_model_admission(&mut actions)?;
            if !self.rebalance_disabled && self.rebalance_epoch != Some(self.epoch)
                && !self.work_operations()
                    .any(|work| matches!(work, ControlOperation::Rebalance))
                && self.branches.values().any(|branch| {
                    branch.chance_id.is_some()
                        && (branch.is_running_candidate()
                            || branch.role == BranchRole::Candidate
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
                    && !self.pending_acceptance.as_ref().is_some_and(|(id, _)| {
                        self.chance_parent(&self.branches[id]) == Some(&branch.branch_id)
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
                            | RuntimeExecutionState::TerminationRequested
                    )
                    && !self.work_operations()
                        .any(|work| work.branch() == Some(branch.branch_id.as_str()))
            })
            .map(|branch| branch.branch_id.clone())
            .collect();
        for branch in clean {
            self.record_runtime_state(&branch, RuntimeExecutionState::TerminationRequested)?;
            self.schedule(ControlOperation::Terminate(branch), &mut actions);
        }
        Ok(actions)
    }
}
