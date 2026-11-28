
use super::*;
use crate::control_plane::gateway::agent::protocol::{ActionKind, ActionStatus};
use crate::control_plane::policy::{ExactMatch, ModelProviderProcess};
use std::{
    cell::RefCell,
    collections::{BTreeMap, HashSet},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

impl SpeculationCoordinator {
    pub fn perform(
        &self,
        tree: &SpeculativeTree,
        policy: &CompiledPolicy,
        engine: &PolicyEngine,
        runtime: &dyn Runtime,
        capabilities: &RuntimeCapabilities,
        work: &ControlOperation,
    ) -> Result<ControlResult, String> {
        self.state_updates.borrow_mut().clear();
        let result = self.perform_operation(tree, policy, engine, runtime, capabilities, work)?;
        let updates = std::mem::take(&mut *self.state_updates.borrow_mut());
        Ok(if updates.is_empty() { result } else {
            ControlResult::WithPolicyState { result: Box::new(result), updates }
        })
    }

    fn perform_operation(
        &self, tree: &SpeculativeTree, policy: &CompiledPolicy, engine: &PolicyEngine,
        runtime: &dyn Runtime, capabilities: &RuntimeCapabilities, work: &ControlOperation,
    ) -> Result<ControlResult, String> {
        let call = |branch, operation| {
            super::execution::runtime_call(runtime, Self::environment_for(tree, branch)?, operation)
                .map(|_| ControlResult::Completed)
                .map_err(|error| error.to_string())
        };
        match work {
            ControlOperation::Select(ids) => self
                .select(tree, policy, engine, ids)
                .map(ControlResult::Selected)
                .map_err(|error| error.to_string()),
            ControlOperation::Predict(tool) => {
                self.perform_predict(tree, policy, engine, runtime, capabilities, tool)
            }
            ControlOperation::Launch(tool) => self
                .custom_launch_allowed(tree, policy, engine, tool)
                .map(ControlResult::Launch)
                .map_err(|error| error.to_string()),
            ControlOperation::Mark(tool) => {
                if !capabilities.branch_environment {
                    return Ok(ControlResult::Mark(None));
                }
                use crate::protocol::contract::ResultStatus;
                let parent = Self::environment_for(tree, &tool.branch_id)?;
                let mark_id = tool.chance_id.clone();
                let result = runtime.call(parent, Operation::MarkEnvironment { mark_id: mark_id.clone() })
                    .map_err(|error| error.to_string())?;
                match result.status {
                    ResultStatus::Completed => Ok(ControlResult::Mark(Some(mark_id))),
                    ResultStatus::NotApplicable | ResultStatus::Unsupported => Ok(ControlResult::Mark(None)),
                    _ => Err(result.reason.unwrap_or("Runtime mark failed".into())),
                }
            }
            ControlOperation::ReleaseMark(branch, id) => call(branch, Operation::ReleaseMark { mark_id: id.clone() }),
            ControlOperation::Rebalance => self
                .rebalance(tree, policy, engine)
                .map(ControlResult::Rebalance)
                .map_err(|error| error.to_string()),
            ControlOperation::Validate(candidate) => {
                self.perform_validate_or_dispose(tree, policy, engine, candidate, None)
            }
            ControlOperation::Dispose(candidate, resolution) => {
                self.perform_validate_or_dispose(tree, policy, engine, candidate, Some(resolution))
            }
            ControlOperation::Establish(command) => {
                Self::perform_establish(tree, runtime, capabilities, command)
            }
            ControlOperation::SuspendAcceptance(candidate) => {
                let branch = tree.branch(candidate).map_err(|error| error.to_string())?;
                let parent = tree
                    .transfer_target(branch, tree.pending_partial_acceptance(candidate))
                    .ok_or("acceptance target is no longer eligible")?;
                call(parent, Operation::SuspendEnvironment)
            }
            ControlOperation::ResumeAcceptance(parent) => {
                call(parent, Operation::ResumeEnvironment)
            }
            ControlOperation::Promote(candidate, record) if record.get("full").is_some() => {
                Self::perform_accept(tree, runtime, candidate, record)
            }
            ControlOperation::Promote(candidate, _) => {
                let source_environment_id = Self::environment_for(tree, candidate)?.to_owned();
                call(candidate, Operation::AcceptEnvironment {
                    source_environment_id,
                    full: true,
                    part: None,
                    target_suspended: false,
                })
            }
            ControlOperation::Cleanup(branch) => Self::perform_environment_lifecycle(
                tree,
                runtime,
                branch,
                Operation::CleanupEnvironment,
            ),
        }
    }

    fn environment_for<'a>(tree: &'a SpeculativeTree, branch: &str) -> Result<&'a str, String> {
        tree.branch(branch)
            .ok()
            .and_then(|record| record.environment_id())
            .ok_or_else(|| format!("unknown Branch {branch}"))
    }

    fn perform_predict(
        &self,
        tree: &SpeculativeTree,
        policy: &CompiledPolicy,
        engine: &PolicyEngine,
        runtime: &dyn Runtime,
        capabilities: &RuntimeCapabilities,
        tool: &ToolPending,
    ) -> Result<ControlResult, String> {
        let observation = if capabilities
            .tools
            .iter()
            .any(|declared| declared.name == tool.tool_name)
        {
            super::execution::runtime_call(
                runtime,
                Self::environment_for(tree, &tool.branch_id)?,
                Operation::ToolContext {
                    tool_name: tool.tool_name.clone(),
                },
            )
            .ok()
            .and_then(|result| result.output)
            .and_then(|output| serde_json::from_str(&output.stdout).ok())
        } else {
            None
        };
        self.predict(tree, policy, engine, tool, observation.as_ref())
            .map_err(|error| error.to_string())
    }

    fn perform_validate_or_dispose(
        &self,
        tree: &SpeculativeTree,
        policy: &CompiledPolicy,
        engine: &PolicyEngine,
        candidate: &str,
        resolution: Option<&str>,
    ) -> Result<ControlResult, String> {
        let branch = tree.branch(candidate).map_err(|error| error.to_string())?;
        let Some(chance_id) = branch.chance_id.as_ref() else {
            return Ok(ControlResult::Disposition(false, "incompatible".into(), None, None));
        };
        let chance = tree.chances.get(chance_id).ok_or("candidate Chance is missing")?;
        let proposal = tree.branch_proposal(candidate).ok_or("candidate Proposal is missing")?;
        self.disposition_for_resolution(
            policy,
            engine,
            tree,
            candidate,
            proposal,
            &chance.operation_id,
            tree.candidate_evidence(candidate).unwrap_or(&Value::Null),
            tree.candidate_outcome(candidate).unwrap_or(&Value::Null),
            resolution,
        )
        .map(
            |(compatible, verdict, notification, validated_at_ms, full, part, audit)| {
                ControlResult::AcceptanceDisposition(
                    compatible,
                    verdict,
                    notification,
                    validated_at_ms,
                    full,
                    part,
                    audit,
                )
            },
        )
        .map_err(|error| error.to_string())
    }

    fn perform_establish(
        tree: &SpeculativeTree,
        runtime: &dyn Runtime,
        capabilities: &RuntimeCapabilities,
        command: &AgentCommand,
    ) -> Result<ControlResult, String> {
        if !capabilities.branch_environment {
            return Err("Runtime cannot create a Candidate Environment".into());
        }
        let AgentCommand::StartCandidate {
            parent_branch_id,
            branch_id,
            ..
        } = command
        else {
            return Err("Establish requires a StartCandidate command".into());
        };
        let parent = Self::environment_for(tree, parent_branch_id)?;
        use crate::protocol::contract::EnvironmentBase;
        let environment_base = tree.branch_proposal(branch_id).map_or(EnvironmentBase::Parent, |proposal| proposal.environment_base);
        let base_mark_id = (environment_base == EnvironmentBase::Parent).then(|| {
            tree.branches.get(branch_id).and_then(|branch| branch.chance_id.as_ref())
                .and_then(|id| tree.chances.get(id)).and_then(|chance| chance.base_mark_id.clone())
        }).flatten();
        let agent = tree.agent_launch_for(branch_id);
        let result = if environment_base == EnvironmentBase::Parent && base_mark_id.is_none() {
            runtime.branch(parent, agent)
        } else {
            runtime.call(parent, Operation::BranchEnvironment { agent, environment_base, base_mark_id })
        }.map_err(|error| error.to_string())?;
        if result.status != crate::protocol::contract::ResultStatus::Completed {
            let reason = result
                .reason
                .unwrap_or_else(|| "Runtime branch failed".into());
            if !result.environment_id.is_empty() && result.environment_id != parent {
                return Ok(ControlResult::EnvironmentFailed(
                    result.environment_id,
                    reason,
                ));
            }
            return Err(reason);
        }
        if result.environment_id.is_empty()
            || tree
                .branches()
                .values()
                .any(|record| record.environment_id() == Some(result.environment_id.as_str()))
        {
            return Err("Runtime returned an empty or already bound Environment identity".into());
        }
        Ok(ControlResult::Environment(
            result.environment_id,
            result.execution_access,
        ))
    }

    fn perform_accept(
        tree: &SpeculativeTree,
        runtime: &dyn Runtime,
        candidate: &str,
        record: &Value,
    ) -> Result<ControlResult, String> {
        use crate::protocol::contract::{Acceptance, PartResult, PartSelection, ResultStatus};
        let branch = tree.branch(candidate).map_err(|error| error.to_string())?;
        let parent = tree
            .chance_parent(branch)
            .ok_or("missing acceptance parent")?;
        let target = Self::environment_for(tree, parent)?;
        let source = Self::environment_for(tree, candidate)?;
        let transfer = || {
            let full = record["full"] == true;
            if tree.transfer_target(branch, !full) != Some(parent)
                || record["part"].get("reuse_tool_result").is_some_and(|reuse| {
                    !tree.valid_tool_reuse(branch, reuse)
                })
            {
                return Ok(ControlResult::Acceptance(
                    None,
                    None,
                    Some("acceptance target is no longer eligible".into()),
                ));
            }
            let part = if let Some(results) = record["part"]["results"].as_array() {
                let results = results
                    .iter()
                    .map(|result| {
                        serde_json::from_value::<PartResult>(json!({
                            "id": result["id"], "files": result["files"],
                        }))
                    })
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|error| error.to_string())?;
                if !PartSelection::valid_results(&results) {
                    return Err("invalid part result dependencies".into());
                }
                Some(PartSelection::Results { results })
            } else {
                record["part"]
                    .get("scopes")
                    .cloned()
                    .map(serde_json::from_value)
                    .transpose()
                    .map_err(|error| error.to_string())?
                    .map(PartSelection::Scopes)
            };
            let result = runtime
                .call(
                    target,
                    Operation::AcceptEnvironment {
                        source_environment_id: source.into(),
                        full,
                        part: part.clone(),
                        target_suspended: true,
                    },
                )
                .map_err(|error| error.to_string())?;
            match result.status {
                ResultStatus::Completed => {
                    let filesystem = result.filesystem.ok_or("Runtime acceptance data missing")?;
                    let kept_source = full && filesystem.acceptance == Some(Acceptance::Full)
                        && result.environment_id == source;
                    if result.environment_id != target && !kept_source {
                        return Err("Runtime accepted an unexpected Environment identity".into());
                    }
                    match &filesystem.acceptance {
                        Some(Acceptance::Full) if !full => {
                            return Err("Runtime returned unapproved full acceptance".into());
                        }
                        Some(Acceptance::Part { scopes })
                            if !matches!(&part, Some(PartSelection::Scopes(approved))
                                if scopes.iter().collect::<std::collections::HashSet<_>>() == approved.iter().collect()
                                    && scopes.len() == approved.len()) =>
                        {
                            return Err("Runtime returned unapproved part acceptance".into());
                        }
                        Some(Acceptance::PartResults { results })
                            if !matches!(&part, Some(PartSelection::Results { results: approved })
                                if !results.is_empty()
                                    && results.iter().collect::<std::collections::BTreeSet<_>>().len() == results.len()
                                    && results.iter().all(|id| approved.iter().any(|result| &result.id == id))) =>
                        {
                            return Err("Runtime returned unapproved part results".into());
                        }
                        _ => {}
                    }
                    if result
                        .execution_access
                        .as_ref()
                        .is_some_and(|access| access.environment_id != result.environment_id)
                    {
                        return Err("Runtime acceptance execution access has the wrong Environment identity".into());
                    }
                    let reason = (!filesystem.conflicts.is_empty())
                        .then(|| format!("Filesystem conflicts: {:?}", filesystem.conflicts));
                    Ok(ControlResult::Acceptance(
                        filesystem.acceptance,
                        result.execution_access,
                        reason,
                    ))
                }
                ResultStatus::Failed | ResultStatus::Unsupported | ResultStatus::NotApplicable => {
                    if result.filesystem.as_ref().is_some_and(|filesystem| filesystem.confirmation.published || filesystem.acceptance.is_some()) {
                        return Err("Runtime reported a failed acceptance with published state".into());
                    }
                    Ok(ControlResult::Acceptance(None, None, result.reason))
                }
                _ => Err(format!(
                    "Runtime acceptance outcome is uncertain: {:?}",
                    result.reason
                )),
            }
        };
        let result = transfer();
        super::execution::runtime_call(runtime, target, Operation::ResumeEnvironment)
            .map_err(|error| format!("Could not resume acceptance target: {error}"))?;
        result
    }

    fn perform_environment_lifecycle(
        tree: &SpeculativeTree,
        runtime: &dyn Runtime,
        branch: &str,
        operation: Operation,
    ) -> Result<ControlResult, String> {
        let branch = tree.branch(branch).map_err(|error| error.to_string())?;
        if let Some(environment) = branch.environment_id() {
            super::execution::runtime_call(runtime, environment, operation)
                .map_err(|error| error.to_string())?;
        }
        Ok(ControlResult::Completed)
    }
}

#[derive(Clone, Default)]
pub struct SpeculationCoordinator {
    provider: Option<Arc<ModelProviderProcess>>,
    cancelled: Arc<AtomicBool>,
    // Each operation runs on its own clone, so it can return timings with its result.
    phase_timings: RefCell<Vec<Value>>,
    state_updates: RefCell<BTreeMap<String, serde_json::Map<String, Value>>>,
}

impl SpeculationCoordinator {
    pub fn with_provider(provider: ModelProviderProcess) -> Self {
        Self {
            provider: Some(Arc::new(provider)),
            ..Self::default()
        }
    }

    pub(super) fn take_phase_timings(&mut self) -> Vec<Value> {
        std::mem::take(self.phase_timings.get_mut())
    }

    pub(super) fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
    }

    pub(super) fn interrupt(&mut self) {
        self.cancel();
        self.cancelled = Arc::default();
    }

    fn evaluate(
        &self,
        engine: &PolicyEngine,
        policy: &CompiledPolicy,
        decision: Decision,
        tree: &SpeculativeTree,
        branch: Option<&str>,
        rule_name: Option<&str>,
        mut data: Value,
    ) -> io::Result<Value> {
        let mut state = branch.and_then(|id| tree.policy_state.get(id)).cloned().unwrap_or_default();
        if let Some(patch) = branch.and_then(|id| self.state_updates.borrow().get(id).cloned()) {
            state.extend(patch);
        }
        data["policy_state"] = Value::Object(state);
        let span = tracing::info_span!(target: "ascout_otel", "ascout.policy.evaluate",
            decision = decision.as_str(), rule_name = rule_name, result = tracing::field::Empty, allowed = tracing::field::Empty,
            result_count = tracing::field::Empty);
        crate::telemetry::parent(&span, crate::telemetry::current());
        let started_at_ms = super::execution::now_ms();
        let started = Instant::now();
        let result = span.in_scope(|| self.evaluate_inner(engine, policy, decision, rule_name, &data)).and_then(|output| {
            let Some(patch) = output.get("policy_state_patch").and_then(Value::as_object) else { return Ok(output) };
            let branch = branch.ok_or_else(|| io::Error::other("Decision has no Branch for Policy state"))?;
            self.state_updates.borrow_mut().entry(branch.into()).or_default().extend(patch.clone());
            Ok(output["result"].clone())
        });
        let ended_at_ms = started_at_ms + started.elapsed().as_millis() as u64;
        if let Ok(value) = &result {
            if let Some(allowed) = value.as_bool() { span.record("allowed", allowed); }
            if let Some(items) = value.as_array() { span.record("result_count", items.len()); }
            let outcome = value["actions"][0]["intent"].as_str()
                .or_else(|| value["verdict"].as_str()).or_else(|| value.as_str());
            if let Some(outcome @ ("Promote" | "PartialPromote" | "Discard" | "Retain" | "compatible" | "incompatible" | "indeterminate" | "continue" | "stop")) = outcome {
                span.record("result", outcome);
            }
        }
        crate::telemetry::finish(&span, &result);
        self.phase_timings.borrow_mut().push(json!({
            "message": "phase_timing",
            "source": "control_plane",
            "decision": decision.as_str(),
            "rule_name": rule_name,
            "phase": "policy_evaluation",
            "started_at_ms": started_at_ms,
            "ended_at_ms": ended_at_ms,
        }));
        result
    }

    fn evaluate_inner(
        &self, engine: &PolicyEngine, policy: &CompiledPolicy,
        decision: Decision, rule_name: Option<&str>, data: &Value,
    ) -> io::Result<Value> {
        if let Some(grant) = policy
            .policy_model_grant()
            .filter(|grant| grant.decisions.contains(&decision))
        {
            let Some(provider) = self.provider.as_ref() else {
                return engine.evaluate(policy, decision, rule_name, data);
            };
            engine.evaluate_with_provider_cancellable(
                policy,
                decision,
                rule_name,
                data,
                &grant.models,
                grant.max_requests,
                provider,
                &self.cancelled,
                Some(Duration::from_millis(grant.timeout_ms)),
            )
        } else {
            engine.evaluate(policy, decision, rule_name, data)
        }
    }
    pub fn select(
        &self,
        tree: &SpeculativeTree,
        policy: &CompiledPolicy,
        engine: &PolicyEngine,
        ids: &[String],
    ) -> Result<Vec<String>, Box<dyn std::error::Error>> {
        let mut frontier: Vec<_> = ids.iter().filter_map(|id| tree.chances.get(id)).collect();
        // The final component is the sequence assigned when the Chance enters the tree.
        frontier.sort_by_key(|chance| chance.chance_id.rsplit('-').next()
            .and_then(|value| value.parse::<u64>().ok()));
        let depth = |chance: &crate::control_plane::speculative_tree::ChanceRecord| {
            tree.branches[&chance.parent_branch_id].assumption_set.len()
        };
        let active = tree.pending_candidates();
        if let Some((order, slots)) = policy.declarative_select(active.len()) {
            let frontier = frontier.into_iter().map(|chance| (depth(chance), &chance.chance_id)).collect();
            return Ok(order.select(frontier, slots).cloned().collect());
        }
        let frontier: Vec<Value> = frontier.into_iter().map(|chance| {
                json!({
                    "chance_id": chance.chance_id,
                    "tool_name": chance.tool_name,
                    "arguments": chance.arguments,
                    "assumption_depth": depth(chance),
                    "rule_name": chance.rule_name,
                    "speculation_kind": chance.speculation_kind,
                })
            })
            .collect();
        let blocked = active.iter().filter(|id| {
            matches!(tree.branches[*id].status, BranchStatus::Blocked(_))
        }).count();
        let pending = tree.chances.values().filter(|chance| {
            chance.stage == crate::control_plane::speculative_tree::ChanceStage::Pending
        }).count();
        let branches: Vec<_> = active.iter().map(|id| candidate_summary(tree, &tree.branches[id])).collect();
        let selected = self.evaluate(
            engine,
            policy,
            Decision::Select, tree, tree.authority_branch_id.as_deref(), None,
            json!({"frontier_view": frontier, "scheduling_context": {
                "active_candidate_count": active.len(),
                "blocked_candidate_count": blocked,
                "pending_chance_count": pending,
                "active_branches": branches,
            }}),
        )?;
        Ok(selected
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|id| id.as_str().map(str::to_string))
            .collect())
    }

    pub fn predict(
        &self,
        tree: &SpeculativeTree,
        policy: &CompiledPolicy,
        engine: &PolicyEngine,
        tool: &ToolPending,
        observation: Option<&Value>,
    ) -> Result<ControlResult, Box<dyn std::error::Error>> {
        let assumptions: Vec<Value> = tree
            .branches
            .get(&tool.branch_id)
            .into_iter()
            .flat_map(|branch| &branch.assumption_set)
            .map(|assumption| {
                json!({
                    "chance_id": assumption.chance_id,
                    "proposal_id": assumption.proposal_id,
                })
            })
            .collect();
        let mut data = json!({
                "chance_context": {
                    "chance_id": tool.chance_id,
                    "tool_name": tool.tool_name,
                    "arguments": tool.arguments,
                    "kind": tree
                        .chances
                        .get(&tool.chance_id)
                        .and_then(|chance| chance.speculation_kind)
                        .map(|kind| format!("{kind:?}").to_lowercase()),
                },
                "process_context": {
                    "workspace": tree.workspace(),
                    "task_id": tree.execution_id(),
                    "observation": observation,
                    "active_branches": tree.pending_candidates().iter()
                        .map(|id| candidate_summary(tree, &tree.branches[id])).collect::<Vec<_>>(),
                    "authority_active_tools": active_tools(tree, tree.authority_branch_id.as_deref()),
                    "is_authority": tree.authority_branch_id.as_deref() == Some(&tool.branch_id),
                    "runtime_backends": tree.capability_view().and_then(|view| view.get("backends")),
                    "task_branches": tree.task_branches.iter().cloned().chain(tree.branches.values().filter(|branch| branch.chance_id.is_some())
                        .map(|branch| tree.candidate_summary(branch))).collect::<Vec<_>>(),
                    "steps_completed": completed_rounds(tree, &tool.branch_id),
                },
                "assumption_set": assumptions,
                "capability_context": {
                    "tool": tool.tool_name,
                    "runtime_capabilities": tree.capability_view(),
                    "prediction_types": ["string", "boolean", "enum"],
                },
        });
        let rule_name = tree.chance(&tool.chance_id)?.rule_name.as_deref();
        if declares_input(policy, Decision::Predict, rule_name, "history") {
            data["history"] = json!(branch_history(tree, &tool.branch_id, &tool.operation_id, policy.history_max_entries(rule_name)));
        }
        let result = self.evaluate(engine, policy, Decision::Predict, tree, Some(&tool.branch_id), rule_name, data)?;
        if result["abstain"] == true {
            return Ok(ControlResult::Abstain(result["reason"].as_str().map(str::to_owned)));
        }
        let Value::Object(mut result) = result else {
            return Err("Predict result is not an object".into());
        };
        let Some(Value::Array(proposals)) = result.remove("proposals") else {
            return Err("Predict result is missing a proposals array".into());
        };
        Ok(ControlResult::Predictions(proposals))
    }

    fn custom_launch_allowed(
        &self,
        tree: &SpeculativeTree,
        policy: &CompiledPolicy,
        engine: &PolicyEngine,
        tool: &ToolPending,
    ) -> Result<bool, Box<dyn std::error::Error>> {
        let authority = tree.branches.get(&tool.branch_id).map_or_else(|| json!({}), |branch| {
            json!({
                "branch_id": branch.branch_id,
                "status": branch.status,
                "assumption_depth": branch.assumption_set.len(),
                "turn_active": branch.execution_state.turn_active,
                "steps_completed": completed_rounds(tree, &tool.branch_id),
            })
        });
        let candidates: Vec<_> = tree
            .pending_candidates()
            .iter()
            .map(|id| candidate_summary(tree, &tree.branches[id]))
            .collect();
        let allowed = self.evaluate(
            engine,
            policy,
            Decision::Launch, tree, Some(&tool.branch_id), tree.chance(&tool.chance_id)?.rule_name.as_deref(),
            json!({
                "chance_context": {
                    "chance_id": tool.chance_id,
                    "tool_name": tool.tool_name,
                    "arguments": tool.arguments,
                    "kind": tree.chances.get(&tool.chance_id).and_then(|chance| chance.speculation_kind),
                },
                "authority_state": authority,
                "candidate_view": candidates
            }),
        )?;
        Ok(allowed == true)
    }

    pub fn rebalance(
        &self,
        tree: &SpeculativeTree,
        policy: &CompiledPolicy,
        engine: &PolicyEngine,
    ) -> Result<Vec<(String, String)>, Box<dyn std::error::Error>> {
        if !policy.rebalance_enabled() {
            return Ok(Vec::new());
        }
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |duration| duration.as_millis() as u64);
        let view = |branch: &crate::control_plane::speculative_tree::BranchRecord| {
            let facts = tree.action_facts.get(&branch.branch_id);
            let count = |status| facts.into_iter().flat_map(|facts| facts.values())
                .filter(|fact| fact.action_kind == ActionKind::ToolExecution && fact.status == status).count();
            let started_at_ms = tree.speculations.get(&branch.branch_id).map_or(0, |branch| branch.started_at_ms);
            let speculation_kind = branch.chance_id.as_ref().and_then(|id| tree.chances.get(id))
                .and_then(|chance| chance.speculation_kind);
            json!({"branch_id": branch.branch_id, "chance_id": branch.chance_id,
                "started_at_ms": started_at_ms,
                "speculation_kind": speculation_kind,
                "steps_completed": completed_rounds(tree, &branch.branch_id),
                "allow_promote": branch.allow_promote,
                "tool_counts": {"succeeded": count(ActionStatus::Succeeded), "failed": count(ActionStatus::Failed)},
                "tokens_used": tree.model_usage.get(&branch.branch_id).into_iter().flatten().map(|usage| usage.tokens_used).sum::<u64>(),
                "age_ms": now.saturating_sub(started_at_ms),
            })
        };
        let candidates = || {
            tree.branches
                .values()
                .filter(|branch| branch.role == BranchRole::Candidate && branch.chance_id.is_some())
        };
        let active: Vec<_> = candidates()
            .filter(|branch| branch.is_running_candidate())
            .map(view)
            .collect();
        let paused: Vec<_> = candidates()
            .filter(|branch| branch.status == BranchStatus::Blocked(BlockedReason::Rebalanced))
            .map(view)
            .collect();
        let authority = tree.authority_branch_id.as_deref();
        let recent_actions = authority.map_or_else(Vec::new, |id| recent_completed_actions(tree, id, "", 30));
        let actions = self.evaluate(
            engine,
            policy,
            Decision::Rebalance, tree, authority, None,
            json!({"active_view": active, "paused_view": paused,
                "scheduling_context": {
                    "waiting_chance": !tree.selectable_chances().is_empty(),
                    "authority_recent_actions": recent_actions,
                    "authority_active_tools": active_tools(tree, authority),
                }}),
        )?;
        Ok(actions
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|item| {
                Some((
                    item["branch_id"].as_str()?.to_string(),
                    item["action"].as_str()?.to_string(),
                ))
            })
            .collect())
    }

    pub fn disposition(
        &self,
        policy: &CompiledPolicy,
        engine: &PolicyEngine,
        tree: &SpeculativeTree,
        candidate_id: &str,
        proposal: &ProposalRecord,
        operation_id: &str,
        evidence: &Value,
        outcome: &Value,
    ) -> Result<
        (
            bool,
            String,
            Option<String>,
            Option<u64>,
            bool,
            Option<Value>,
            Option<Value>,
        ),
        Box<dyn std::error::Error>,
    > {
        self.disposition_for_resolution(policy, engine, tree, candidate_id, proposal, operation_id, evidence, outcome, None)
    }

    fn disposition_for_resolution(
        &self,
        policy: &CompiledPolicy,
        engine: &PolicyEngine,
        tree: &SpeculativeTree,
        candidate_id: &str,
        proposal: &ProposalRecord,
        operation_id: &str,
        evidence: &Value,
        outcome: &Value,
        resolution: Option<&str>,
    ) -> Result<
        (
            bool,
            String,
            Option<String>,
            Option<u64>,
            bool,
            Option<Value>,
            Option<Value>,
        ),
        Box<dyn std::error::Error>,
    > {
        let branch = tree.branch(candidate_id)?;
        let parent = tree.chance_parent(branch);
        let rule_name = branch.chance_id.as_ref().and_then(|id| tree.chances.get(id))
            .and_then(|chance| chance.rule_name.as_deref());
        let proposal_view = json!({"id": proposal.proposal_id, "payload": proposal.payload, "provenance": proposal.provenance, "model_options": proposal.model_options, "allow_promote": proposal.allow_promote, "environment_base": proposal.environment_base});
        let candidate_fact = proposal.payload.is_none().then(|| tree.candidate_model_fact(candidate_id)).flatten();
        let mut data = json!({
                "proposal": proposal_view, "evidence": evidence,
                "match_context": {
                    "operation_id": operation_id,
                    "authority": match_facts(tree, parent, operation_id, Some(outcome), None),
                    "candidate": match_facts(tree, Some(candidate_id), operation_id, proposal.payload.as_ref(), candidate_fact),
                }
        });
        data["match_context"]["candidate"]["full_acceptance_eligible"] =
            json!(tree.transfer_target(branch, false).is_some());
        data["match_context"]["candidate"]["tool_reuse_eligible"] =
            json!(tree.tool_reuse_boundary(branch).is_some());
        if let Some(chance) = branch.chance_id.as_ref().and_then(|id| tree.chances.get(id)) {
            data["match_context"]["authority"]["arguments"] = chance.arguments.clone();
            if let Some(start) = chance.speculation_started_at_ms {
                let parent = &chance.parent_branch_id;
                let tools: Vec<_> = tree.action_facts.get(parent).into_iter().flat_map(|facts| facts.values())
                    .filter(|fact| fact.action_kind == ActionKind::ToolExecution && fact.timestamp_ms >= start)
                    .map(|fact| json!({"tool_name": fact.result.as_ref().and_then(|result| result.get("tool_name")),
                        "status": fact.status, "action_id": fact.action_id})).collect();
                data["match_context"]["authority"]["completed_tools_since_fork"] = json!(tools);
                data["match_context"]["authority"]["active_tools"] = json!(active_tools(tree, Some(parent)));
            }
        }
        if declares_input(policy, Decision::Match, rule_name, "outcome") {
            data["outcome"] = outcome.clone();
        }
        let mut result = Value::Null;
        // Match is the validation operation; Dispose and Promote may take
        // arbitrarily longer. Capture here before either is invoked.
        let validated_at_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()
            .and_then(|duration| u64::try_from(duration.as_millis()).ok());
        let task_prompt: String = parent
            .into_iter()
            .flat_map(|id| tree.transcript_history(id))
            .find(|entry| entry["role"] == "user")
            .map(|entry| {
                let content = &entry["content"];
                match content.as_array() {
                    Some(parts) => parts
                        .iter()
                        .filter(|part| part["type"] == "text")
                        .filter_map(|part| part["text"].as_str())
                        .collect::<Vec<_>>()
                        .join("\n"),
                    None => content.as_str().unwrap_or_default().to_owned(),
                }
            })
            .unwrap_or_default()
            .chars()
            .take(6000)
            .collect();
        let chance_id = &branch.chance_id;
        let sibling_candidate_count = tree
            .pending_candidates()
            .iter()
            .filter(|id| {
                id.as_str() != candidate_id
                    && tree
                        .branch(id)
                        .is_ok_and(|sibling| &sibling.chance_id == chance_id)
            })
            .count();
        data["match_context"]["task_prompt"] = json!(task_prompt);
        data["match_context"]["sibling_candidate_count"] = json!(sibling_candidate_count);
        let candidate_execution = tree.transcript_delta(candidate_id, parent);
        // Terminal disposal sees all results, including work completed after an Authority boundary.
        let boundary = tree.yield_boundary_results.get(candidate_id);
        data["match_context"]["candidate"]["round_boundary"] = json!(boundary.is_some());
        data["match_context"]["candidate_results"] = Value::Array(
            candidate_results(tree, candidate_id, candidate_execution).into_iter().filter(|entry| {
                boundary.is_none_or(|ids| entry["action_id"].as_str().is_some_and(|id| ids.contains(id)))
            }).collect());
        data["match_context"]["workspace"] = json!(tree.workspace());
        // Dispositions read the run history. Match only decides the verdict, so
        // the history stays out of its input and its payload.
        let mut authority_history = Value::Null;
        let mut authority_observations = Value::Null;
        if declares_input(policy, Decision::Predict, rule_name, "history") && let Some(parent) = parent {
            let (history, observations) = dispose_authority_history(tree, parent, policy.history_max_entries(rule_name));
            authority_history = Value::Array(history);
            authority_observations = Value::Array(observations);
        }
        if resolution.is_none() {
            let authority = &data["match_context"]["authority"];
            result = if let Some(exact) = policy.exact_match(rule_name) {
                let calls = candidate_fact.and_then(|fact| fact.tool_calls.as_ref()).unwrap_or(&Value::Null);
                exact.evaluate(proposal.payload.as_ref().unwrap_or(&Value::Null), calls,
                    outcome, evidence, &authority["tool_calls"],
                    authority["status"] == "failed" || (exact == ExactMatch::ToolCalls
                        && candidate_fact.is_some_and(|fact| fact.status == ActionStatus::Failed)))
            } else {
                self.evaluate(engine, policy, Decision::Match, tree, parent, rule_name, data.clone())?
            };
        }
        let allow_promote = branch.allow_promote;
        let verdict = result["verdict"]
            .as_str()
            .unwrap_or("indeterminate")
            .to_string();
        let explicit_resolution = resolution.is_some();
        let resolution = resolution.unwrap_or(match (allow_promote, verdict.as_str()) {
            (false, _) => "rejected",
            (_, "compatible") => "accepted",
            (_, "indeterminate") => "indeterminate",
            (_, "error") => "error",
            _ => "rejected",
        });
        let accepted = resolution == "accepted";
        let disposition = self.evaluate(
            engine,
            policy,
            Decision::Dispose, tree, parent, rule_name,
            json!({
                "branch": {"operation_id": operation_id, "branch_id": candidate_id, "proposal": proposal_view},
                "resolution": resolution,
                "context": {
                    "match": result,
                    "workspace": tree.workspace(),
                    "authority_outcome": outcome,
                    "candidate_proposal": proposal_view,
                    "candidate": data["match_context"]["candidate"],
                    "candidate_results": data["match_context"]["candidate_results"],
                    "authority_history": authority_history,
                    "authority_observations": authority_observations
                }
            }),
        )?;
        let action = &disposition["actions"][0];
        let notification = action["notification"].as_str().map(str::to_owned);
        let full = action["intent"] == "Promote";
        let mut part = resolve_partial_acceptance(tree, candidate_id, action, notification.as_deref(), accepted)?;
        if let Some(reuse) = action.get("reuse_tool_result") {
            if !tree.valid_tool_reuse(branch, reuse) {
                return Err("invalid tool reuse at the current Authority boundary".into());
            }
            let (model_action_id, _) = tree.tool_reuse_boundary(branch).unwrap();
            if let Some(part) = part.as_mut() {
                let mappings = part["reuse_tool_result"].as_array_mut().unwrap();
                for mapping in mappings {
                    mapping["model_action_id"] = json!(model_action_id);
                }
            }
        }
        if proposal.environment_base == crate::protocol::contract::EnvironmentBase::Initial
            && (full || part.as_ref().is_some_and(|part| !part["scopes"].is_null()
                || part["results"].as_array().is_some_and(|items| {
                    items.iter().any(|result| result["files"] != json!([]))
                })))
        {
            return Err("initial workspace candidates may only transfer notifications".into());
        }
        let verdict = if explicit_resolution && action.is_null() {
            "wait".into()
        } else if (explicit_resolution && part.is_none())
            || (action["intent"] == "Discard" && policy.builtin_dispose(rule_name)
                && (!allow_promote || verdict == "indeterminate"))
        {
            "discard".into()
        } else {
            verdict
        };
        let audit = result["details"]["audit"].as_str().map(|finding| {
            json!({
                "finding": finding,
                "model": result["details"]["audit_model"],
                "prompt_chars": result["details"]["audit_prompt_chars"],
                "reply_chars": result["details"]["audit_reply_chars"],
            })
        });
        Ok((
            accepted && (full || part.is_some()),
            verdict,
            notification,
            validated_at_ms,
            full,
            part,
            audit,
        ))
    }
}

fn completed_rounds(tree: &SpeculativeTree, branch: &str) -> usize {
    let Some(facts) = tree.action_facts.get(branch) else { return 0 };
    let active = tree.active_actions.get(branch);
    let active_tools = active.is_some_and(|actions| actions.values().any(|action| action.action_kind == ActionKind::ToolExecution));
    let mut models: Vec<_> = facts.values().filter(|fact| fact.action_kind == ActionKind::ModelInference).collect();
    models.sort_by_key(|fact| (fact.timestamp_ms, &fact.action_id));
    let finished_tool = |id: &str| !active.is_some_and(|actions| actions.contains_key(id)) && facts.get(id)
        .is_some_and(|fact| fact.action_kind == ActionKind::ToolExecution && fact.status != ActionStatus::Cancelled);
    let leading_tools = facts.values().filter(|fact| fact.action_kind == ActionKind::ToolExecution
        && fact.status != ActionStatus::Cancelled
        && models.first().is_none_or(|model| fact.timestamp_ms <= model.timestamp_ms)).count();
    let injected_round = tree.branch_proposal(branch).is_some_and(|proposal| {
        proposal.payload.as_ref().is_some_and(|payload| payload["kind"] == "predicted_tool_calls"
            && payload["tool_calls"].as_array().is_some_and(|calls| !calls.is_empty() && leading_tools >= calls.len()))
            && (!models.is_empty() || !active_tools)
    });
    usize::from(injected_round) + models.iter().enumerate().filter(|(index, model)| {
        model.status != ActionStatus::Cancelled && match model.tool_calls.as_ref().and_then(Value::as_array) {
            Some(calls) => calls.iter().all(|call| call["id"].as_str().is_some_and(finished_tool)),
            None => *index + 1 < models.len() || !active_tools,
        }
    }).count()
}

fn candidate_results(
    tree: &SpeculativeTree,
    candidate_id: &str,
    candidate_execution: &[Value],
) -> Vec<Value> {
    let mut completed: Vec<_> = tree
        .action_facts
        .get(candidate_id)
        .into_iter()
        .flat_map(|facts| facts.values())
        .filter(|fact| {
            matches!(fact.status, ActionStatus::Succeeded | ActionStatus::Failed)
                && matches!(fact.action_kind, ActionKind::ToolExecution | ActionKind::ModelInference)
        })
        .collect();
    completed.sort_by(|a, b| (a.timestamp_ms, &a.action_id).cmp(&(b.timestamp_ms, &b.action_id)));
    let legacy_transcript = !completed.iter().any(|fact| fact.action_kind == ActionKind::ModelInference
        && fact.result.as_ref().is_some_and(|result| result.get("content").is_some()));
    let mut candidate_results: Vec<_> = completed
        .into_iter()
        .map(|fact| {
            let mut entry = json!({"action_id": fact.action_id, "timestamp_ms": fact.timestamp_ms,
                "action_kind": fact.action_kind, "started_at_ms": fact.started_at_ms,
                "status": fact.status, "result": fact.result, "evidence": fact.evidence});
            for key in ["tool_name", "arguments", "details"] {
                if let Some(value) = fact.result.as_ref().and_then(|result| result.get(key)) {
                    entry[key] = value.clone();
                }
            }
            entry
        })
        .collect();
    if legacy_transcript {
        candidate_results.extend(candidate_execution
            .iter()
            .filter(|entry| entry["role"] == "assistant" && entry["stopReason"] == "stop")
            .map(|entry| json!({"result": entry["content"]})));
    }
    candidate_results
}

fn resolve_partial_acceptance(
    tree: &SpeculativeTree,
    candidate_id: &str,
    action: &Value,
    notification: Option<&str>,
    accepted: bool,
) -> Result<Option<Value>, Box<dyn std::error::Error>> {
    if !matches!(action["intent"].as_str(), Some("Salvage" | "Yield")) {
        return Ok(None);
    }
    let mut part = action.clone();
    if let Some(results) = part["results"].as_array_mut() {
        for result in results {
            let fact = tree
                .action_facts
                .get(candidate_id)
                .and_then(|facts| facts.get(result["id"].as_str()?))
                .filter(|fact| {
                    let notification_only = result["files"] == json!([]);
                    match fact.action_kind {
                        ActionKind::ModelInference => notification_only && fact.status == ActionStatus::Succeeded,
                        ActionKind::ToolExecution => fact.status == ActionStatus::Succeeded
                            || (!accepted || action.get("reuse_tool_result").is_some())
                                && fact.status == ActionStatus::Failed && notification_only,
                        _ => false,
                    }
                })
                .ok_or("partial disposition references an ineligible action result")?;
            if result.get("files").is_some() {
                continue;
            }
            let fact = fact.result.as_ref().ok_or("missing tool result")?;
            let files = match fact["tool_name"].as_str() {
                Some("edit" | "write" | "read") => {
                    let path = fact["arguments"]["path"]
                        .as_str()
                        .ok_or("missing result file")?;
                    let path = path.strip_prefix("./").unwrap_or(path);
                    vec![tree.workspace().join(path)]
                }
                Some("bash") => Vec::new(),
                _ => {
                    return Err(
                        "cannot determine the file dependencies of the selected result".into(),
                    );
                }
            };
            result["files"] = json!(files);
        }
    } else if let Some(scopes) = action["scopes"].as_array().filter(|scopes| {
        scopes
            .iter()
            .all(|scope| scope.as_str().is_some_and(|path| path.starts_with('/')))
    }) {
        part = json!({"intent": action["intent"], "results": [{"id": "selected-paths",
            "files": scopes, "notification": notification.unwrap_or("Selected files transferred")}]});
    }
    Ok(Some(part))
}

fn candidate_summary(tree: &SpeculativeTree, branch: &crate::control_plane::speculative_tree::BranchRecord) -> Value {
    let chance = branch.chance_id.as_ref().and_then(|id| tree.chances.get(id));
    json!({
        "branch_id": branch.branch_id,
        "chance_id": branch.chance_id,
        "status": branch.status,
        "speculation_kind": chance.and_then(|chance| chance.speculation_kind),
        "proposal_provenance": tree.branch_proposal(&branch.branch_id).and_then(|proposal| proposal.provenance.as_ref()),
        "allow_promote": branch.allow_promote,
        "active_tools": active_tools(tree, Some(&branch.branch_id)),
        "assumption_depth": branch.assumption_set.len(),
    })
}

fn declares_input(policy: &CompiledPolicy, decision: Decision, rule_name: Option<&str>, input: &str) -> bool {
    policy
        .decision_inputs(decision, rule_name)
        .is_some_and(|inputs| inputs.iter().any(|name| name == input))
}

fn dispose_authority_history(tree: &SpeculativeTree, parent: &str, max_entries: usize) -> (Vec<Value>, Vec<Value>) {
    let mut history = branch_history(tree, parent, "", max_entries);
    let mut observations = candidate_results(tree, parent, &[]);
    observations.retain(|entry| matches!(entry["tool_name"].as_str(), Some("read" | "bash")));
    let observed_ids: HashSet<_> = observations.iter()
        .filter_map(|entry| entry["action_id"].as_str())
        .collect();
    history.retain(|entry| entry["action_id"].as_str().is_none_or(|id| !observed_ids.contains(id)));
    observations.extend(tree.yielded_results.get(parent).into_iter().flatten().cloned());
    (history, observations)
}

fn branch_history(tree: &SpeculativeTree, branch: &str, operation: &str, max_entries: usize) -> Vec<Value> {
    let transcript = tree.recent_transcript(branch, max_entries).map(|entry| (
        entry["timestamp"].as_u64().unwrap_or(0),
        json!({"role": entry["role"].as_str().map(summary), "custom_type": entry["customType"].as_str().map(summary),
            "content": content(&entry["content"])})
    ));
    let actions = recent_completed_actions(tree, branch, operation, max_entries);
    let mut history: Vec<_> = transcript.chain(actions.into_iter().rev().map(|entry| (entry["timestamp_ms"].as_u64().unwrap_or(0), entry))).collect();
    history.sort_by_key(|(timestamp, _)| std::cmp::Reverse(*timestamp));
    history.truncate(max_entries);
    history.into_iter().rev().map(|(timestamp, mut entry)| {
        entry["timestamp_ms"] = json!(timestamp);
        entry
    }).collect()
}

fn summary(text: &str) -> &str {
    &text[..text.floor_char_boundary(1024)]
}

fn content(value: &Value) -> String {
    // Share the text budget across parts so multipart entries stay within the same limit.
    const MAX_BYTES: usize = 8 * 1024;
    if let Some(text) = value.as_str() {
        return text[..text.floor_char_boundary(MAX_BYTES)].to_owned();
    }
    let mut content = String::new();
    for (index, text) in value
        .as_array()
        .into_iter()
        .flatten()
        .take(16)
        .filter_map(|part| part["text"].as_str())
        .enumerate()
    {
        if content.len() == MAX_BYTES {
            break;
        }
        if index > 0 {
            content.push('\n');
        }
        let remaining = MAX_BYTES - content.len();
        let end = text.floor_char_boundary(remaining);
        content.push_str(&text[..end]);
        if end < text.len() {
            break;
        }
    }
    content
}

fn recent_completed_actions(tree: &SpeculativeTree, branch: &str, operation: &str, max_entries: usize) -> Vec<Value> {
    let mut facts: Vec<_> = tree
        .action_facts
        .get(branch)
        .into_iter()
        .flat_map(|facts| facts.values())
        .filter(|fact| fact.action_id != operation && matches!(fact.status, ActionStatus::Succeeded | ActionStatus::Failed))
        .collect();
    facts.sort_by_key(|fact| std::cmp::Reverse((fact.timestamp_ms, &fact.action_id)));
    facts.truncate(max_entries);
    facts.into_iter().rev().map(|fact| {
        let result = fact.result.as_ref().unwrap_or(&Value::Null);
        json!({"action_id": summary(&fact.action_id), "kind": fact.action_kind,
            "timestamp_ms": fact.timestamp_ms, "started_at_ms": fact.started_at_ms, "status": fact.status,
            "tool_name": result["tool_name"].as_str().map(summary),
            "arguments": result.get("arguments"), "is_error": result.get("is_error"),
            "exit_code": result["exit_code"].as_i64().or_else(|| result["details"]["exitCode"].as_i64()),
            "content": content(result.get("content").unwrap_or(&result["payload"]))})
    }).collect()
}

fn active_tools(tree: &SpeculativeTree, branch: Option<&str>) -> Vec<Value> {
    branch.and_then(|id| tree.active_actions.get(id)).into_iter().flat_map(|actions| actions.iter())
        .filter(|(_, action)| action.action_kind == ActionKind::ToolExecution && action.arguments.is_some())
        .map(|(id, action)| json!({"action_id": id, "tool_name": action.name, "arguments": action.arguments, "started_at_ms": action.started_at_ms})).collect()
}

fn match_facts(
    tree: &SpeculativeTree,
    branch_id: Option<&str>,
    operation_id: &str,
    result: Option<&Value>,
    fact: Option<&crate::control_plane::speculative_tree::ActionFinishedFact>,
) -> Value {
    let branch = branch_id.and_then(|id| tree.branches.get(id));
    let usage = branch_id.and_then(|id| tree.model_usage.get(id));
    let fact = fact.or_else(|| branch_id
        .and_then(|id| tree.action_facts.get(id))
        .and_then(|facts| facts.get(operation_id)));
    let fact_result = fact.and_then(|item| item.result.as_ref());
    let fact_evidence = fact.and_then(|item| item.evidence.as_ref());
    let selected_result = result
        .filter(|value| !value.is_null())
        .or(fact_result);
    let selected_evidence =
        fact_evidence.or_else(|| branch_id.and_then(|id| tree.candidate_evidence(id)));
    let selected_tool_calls = fact
        .and_then(|item| item.tool_calls.as_ref())
        .or_else(|| selected_result.and_then(|item| item.get("tool_calls")))
        .or_else(|| selected_evidence.and_then(|item| item.get("tool_calls")));
    let selected_action_id = fact
        .map(|item| item.action_id.as_str())
        .unwrap_or(operation_id);
    let selected_model = usage.and_then(|items| {
        items
            .iter()
            .find(|item| item.action_id.as_deref() == Some(selected_action_id))
            .map(|item| item.model.as_str())
    });
    let speculation_kind = branch_id
        .and_then(|id| tree.branches.get(id))
        .and_then(|branch| branch.chance_id.as_ref())
        .and_then(|id| tree.chances.get(id))
        .and_then(|chance| chance.speculation_kind);
    json!({
        "branch": branch,
        "allow_promote": branch.is_none_or(|branch| branch.allow_promote),
        "yielded_action_ids": branch.map(|branch| &branch.yielded_action_ids),
        "active_tools": active_tools(tree, branch_id),
        "action_id": selected_action_id,
        "action_kind": fact.map(|item| item.action_kind),
        "status": fact.map(|item| item.status),
        "speculation_kind": speculation_kind,
        "model": selected_model,
        "result": selected_result,
        "evidence": selected_evidence,
        "usage": usage,
        "tool_calls": selected_tool_calls,
        "pairing": {"operation_id": operation_id, "action_id": selected_action_id, "branch_id": branch_id},
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control_plane::speculative_tree::{ActionFinishedFact, ActionRecord};

    fn finish(tree: &mut SpeculativeTree, id: &str, kind: ActionKind, time: u64, result: Value) {
        let tool_calls = result.get("tool_calls").cloned();
        tree.action_facts.entry("child".into()).or_default().insert(id.into(), ActionFinishedFact {
            action_id: id.into(), action_kind: kind, status: ActionStatus::Succeeded,
            timestamp_ms: time, started_at_ms: None, result: Some(result), evidence: None, tool_calls,
        });
    }

    #[test]
    fn dispose_history_keeps_only_tools_missing_from_own_observations() {
        let mut tree = SpeculativeTree::new("fixture".into());
        for (time, tool) in ["bash", "read", "edit", "write"].into_iter().enumerate() {
            finish(&mut tree, tool, ActionKind::ToolExecution, time as u64, json!({"tool_name":tool}));
        }
        let yielded = json!({"action_id":"edit", "source_branch_id":"sibling", "tool_name":"bash"});
        tree.yielded_results.insert("child".into(), vec![yielded.clone()]);

        let (history, observations) = dispose_authority_history(&tree, "child", 10);
        let action_ids = |entries: &[Value]| entries.iter().map(|entry| entry["action_id"].clone()).collect::<Vec<_>>();
        assert_eq!(action_ids(&history), vec!["edit", "write"]);
        assert_eq!(action_ids(&observations), vec!["bash", "read", "edit"]);
        assert_eq!(observations[2], yielded);
    }

    #[test]
    fn counts_complete_rounds_and_projects_inflight_tools() {
        let mut tree = SpeculativeTree::new("fixture".into());
        finish(&mut tree, "model-1", ActionKind::ModelInference, 1, json!({"tool_calls": [{"id":"one"},{"id":"two"}]}));
        finish(&mut tree, "one", ActionKind::ToolExecution, 2, json!(null));
        assert_eq!(completed_rounds(&tree, "child"), 0);
        tree.active_actions.entry("child".into()).or_default().insert("two".into(), ActionRecord {
            action_kind: ActionKind::ToolExecution, name: "bash".into(),
            arguments: Some(json!({"command":"pytest"})), parent_action_id: None, started_at_ms: None,
        });
        assert_eq!(active_tools(&tree, Some("child")), vec![json!({"action_id":"two","tool_name":"bash","arguments":{"command":"pytest"},"started_at_ms":null})]);
        assert_eq!(completed_rounds(&tree, "child"), 0);
        tree.active_actions.get_mut("child").unwrap().remove("two");
        finish(&mut tree, "two", ActionKind::ToolExecution, 3, json!(null));
        assert_eq!(completed_rounds(&tree, "child"), 1);
        finish(&mut tree, "model-2", ActionKind::ModelInference, 4, json!({"tool_calls": []}));
        assert_eq!(completed_rounds(&tree, "child"), 2);
    }

    #[test]
    fn model_outputs_can_be_selected_only_as_successful_notifications() {
        let mut tree = SpeculativeTree::new("fixture".into());
        let result = json!({"content":[{"type":"thinking","thinking":"reason"},{"type":"text","text":"answer"}]});
        finish(&mut tree, "model", ActionKind::ModelInference, 1, result.clone());
        let projected = candidate_results(&tree, "child", &[]);
        assert_eq!(projected[0]["action_kind"], "model_inference");
        assert_eq!(projected[0]["result"], result);
        for intent in ["Salvage", "Yield"] {
            let mut action = json!({"intent":intent,"results":[{"id":"model","notification":"answer","files":[]}]});
            assert_eq!(resolve_partial_acceptance(&tree, "child", &action, None, false).unwrap(), Some(action.clone()));
            action["results"][0]["files"] = json!(["edited.txt"]);
            assert!(resolve_partial_acceptance(&tree, "child", &action, None, false).is_err());
        }
        tree.action_facts.get_mut("child").unwrap().get_mut("model").unwrap().status = ActionStatus::Failed;
        let failed = json!({"intent":"Salvage","results":[{"id":"model","notification":"answer","files":[]}]});
        assert!(resolve_partial_acceptance(&tree, "child", &failed, None, false).is_err());
    }
}
