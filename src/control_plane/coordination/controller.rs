
use super::*;

mod action_policy;
use action_policy::ActionInput;
use super::context::{ContextBuilder, ContextScope};
use super::policy_eval::{Comparison, SettlementTrace};
use crate::protocol::contract::PathComparison;
use crate::control_plane::gateway::agent::protocol::{ActionKind, ActionStatus, BeforeActionRequest, BlockedReason, BranchRole};
use crate::control_plane::gateway::agent::Channel;
use crate::control_plane::policy::{EffectMode, ExactMatch, ModelCapability};
use crate::control_plane::speculative_tree::{
    AcceptanceKind, AuthorityState, BeforeActionOutcome, DispositionIntent, MidInferenceAdmitOutcome, NotifiedResult, PartialDisposition,
    BranchDispositionOutcome, MatchOutcome, ToolReuse, ValidationOutcome,
    ValidationVerdict,
};
use crate::protocol::contract::{
    Acceptance, AgentLaunch, PartSelection, ResultStatus,
};
use serde::Deserialize;
use std::{
    cell::RefCell,
    collections::{BTreeMap, HashSet},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

pub(super) enum DispatchedOperation {
    BeforeAction(Box<ActionInput>),
    MidInferenceAdmit(Box<ActionInput>),
    Ready(ControlResult),
    Runtime {
        environment: String,
        operation: Operation,
    },
    Mark {
        environment: String,
        mark_id: String,
    },
    Establish {
        parent: String,
        agent: Option<AgentLaunch>,
        mark_id: Option<String>,
        lazy: bool,
        bind_interception: bool,
        effect: (String, crate::protocol::contract::DomainEffectRules),
    },
    Accept {
        target: String,
        transfer: Result<AcceptanceTransfer, String>,
        commit: Option<String>,
        effect: Option<(String, crate::protocol::contract::DomainEffectRules)>,
    },
    Evaluate(PolicyInput),
    DeclarativeSelect {
        active: usize,
        frontier: Vec<(usize, String)>,
    },
    Predict {
        input: PolicyInput,
        tool_context: Option<(String, String)>,
    },
    Match(Box<MatchWorkInput>),
    Dispose(Box<CohortDisposeInput>),
}

pub(super) enum AcceptanceTransfer {
    Ineligible,
    CacheOnly,
    Eligible {
        source: String,
        full: bool,
        part: Option<PartSelection>,
        replace: bool,
    },
}

pub(super) struct PolicyInput {
    decision: Decision,
    branch: Option<String>,
    rule_name: Option<String>,
    data: Value,
}

impl PolicyInput {
    fn new(
        decision: Decision,
        branch: Option<&str>,
        rule_name: Option<&str>,
        data: Value,
    ) -> Self {
        Self {
            decision,
            branch: branch.map(str::to_owned),
            rule_name: rule_name.map(str::to_owned),
            data,
        }
    }
}

pub(super) struct MatchWorkInput {
    matching: MatchInput,
    overlap_check: Option<OverlapCheck>,
    freshness: Option<FreshnessInputs>,
}

impl MatchWorkInput {
    pub(super) fn probe(
        &mut self, compare: impl FnOnce(OverlapCheck) -> Option<PathComparison>, ignore_globs: &[String],
        vary: impl FnOnce(&mut Value),
    ) {
        let paths = self.overlap_check.take().and_then(compare);
        apply_comparison(&mut self.matching.input.data["context"], self.freshness.take(), paths, ignore_globs);
        vary(&mut self.matching.input.data["context"]);
    }
}

pub(super) struct CohortDisposeInput {
    parent_branch_id: String,
    candidates_json: Vec<Value>,
    candidates: Vec<CohortCandidateMeta>,
    rule_groups: Vec<(Option<String>, Vec<usize>, serde_json::Map<String, Value>)>,
    global_ctx: Option<serde_json::Map<String, Value>>,
    overlap_checks: Vec<(usize, OverlapCheck)>,
    freshness_checks: BTreeMap<usize, FreshnessInputs>,
}

use crate::control_plane::speculative_tree::conflict::{self, FreshnessInputs, compute_action_freshness};

struct CohortCandidateMeta {
    branch_id: String,
    chance_id: String,
    rule_name: Option<String>,
    verdict: String,
    match_policy_error: Option<String>,
    yielded: bool,
    promote_replace: bool,
    yielded_action_ids: std::collections::BTreeSet<String>,
    full_acceptance_eligible: bool,
    action_writer_conflicts: BTreeMap<String, Vec<String>>,
    results: BTreeMap<String, ResultMetadata>,
    tool_reuse: Option<ToolReuseBoundary>,
    model_output_eligible: bool,
}

struct ToolReuseBoundary {
    model_action_id: String,
    targets: HashSet<String>,
    claimed_targets: HashSet<String>,
    sibling_sources: BTreeMap<String, HashSet<String>>,
}

impl CohortCandidateMeta {
    fn conflicts_with(&self, action_id: &str, writer_branch_id: &str) -> bool {
        self.action_writer_conflicts
            .get(action_id)
            .is_some_and(|writers| writers.iter().any(|w| w == writer_branch_id))
    }
}

pub(super) struct OverlapCheck {
    pub target_environment_id: String,
    pub source_environment_id: String,
    pub files: Vec<String>,
    pub dirs: Vec<String>,
}

pub(super) struct MatchInput {
    input: PolicyInput,
    exact: Option<(ExactMatch, Value, Value, bool)>,
}

struct ResultMetadata {
    kind: ActionKind,
    status: ActionStatus,
    has_result: bool,
    default_files: Result<Vec<std::path::PathBuf>, &'static str>,
    allowed_files: Result<std::collections::BTreeSet<std::path::PathBuf>, &'static str>,
}

impl SpeculationCoordinator {
    pub(super) fn prepare(
        tree: &SpeculativeTree,
        policy: &CompiledPolicy,
        capabilities: &RuntimeCapabilities,
        work: &ControlOperation,
        now_ms: u64,
    ) -> Result<DispatchedOperation, String> {
        use DispatchedOperation::*;
        let call = |branch, operation| {
            Ok(Runtime {
                environment: Self::environment_for(tree, branch)?.into(),
                operation,
            })
        };
        match work {
            ControlOperation::EvaluateBeforeAction(request) => Self::prepare_action(tree, policy, capabilities, request, false, now_ms, None)
                .map(|input| DispatchedOperation::BeforeAction(Box::new(input))),
            ControlOperation::EvaluateMidInferenceAdmit(request, ..) => Self::prepare_action(tree, policy, capabilities, request, true, now_ms, None)
                .map(|input| DispatchedOperation::MidInferenceAdmit(Box::new(input))),
            ControlOperation::Select(ids) => Ok(Self::prepare_select(tree, policy, ids)),
            ControlOperation::Predict(tool) => {
                let tool_context = capabilities
                    .tools
                    .iter()
                    .any(|declared| declared.name == tool.tool_name)
                    .then(|| {
                        Ok::<_, String>((
                            Self::environment_for(tree, &tool.branch_id)?.to_owned(),
                            tool.tool_name.clone(),
                        ))
                    })
                    .transpose()?;
                let input =
                    Self::prepare_predict(tree, policy, tool).map_err(|error| error.to_string())?;
                Ok(Predict {
                    input,
                    tool_context,
                })
            }
            ControlOperation::Launch(tool) => Self::prepare_launch(tree, policy, tool)
                .map(Evaluate)
                .map_err(|error| error.to_string()),
            ControlOperation::Mark(tool) if capabilities.branch_environment => Ok(Mark {
                environment: Self::environment_for(tree, &tool.branch_id)?.into(),
                mark_id: tool.chance_id.clone(),
            }),
            ControlOperation::Mark(_) => Ok(Ready(ControlResult::Mark(None))),
            ControlOperation::ReleaseMark(branch, id) => call(
                branch,
                Operation::ReleaseMark {
                    mark_id: id.clone(),
                },
            ),
            ControlOperation::Rebalance => Ok(Self::prepare_rebalance(tree, policy)),
            ControlOperation::SessionToolMatch(parent, model) => {
                let rule = policy.session_tool_reuse_rule()
                    .ok_or("No session tool reuse rule configured")?;
                let pending = tree.pending_tool_reuse.get(parent).filter(|pending| {
                    pending.model_action_id == *model
                }).ok_or("Session tool reuse boundary expired")?;
                let mut context = ContextBuilder::build_at(&ContextScope {
                    tree, policy, decision: Decision::Match, rule_name: Some(rule),
                    branch_id: Some(parent), parent_branch_id: Some(parent), chance_id: None,
                    operation_id: Some(model), request: None, runtime_capabilities: None,
                    authority_outcome: None, candidate_id: None,
                }, now_ms);
                context.insert("operation_id".into(), json!(model));
                context.insert("authority".into(), json!({"tool_calls":pending.tool_calls, "claimed_targets":pending.claimed_targets}));
                context.insert("candidate".into(), json!({"tool_reuse_eligible":true, "session_reusable_tools":session_tool_facts(tree)}));
                context.insert("authority_suffix".into(), json!({}));
                context.insert("candidate_results".into(), json!([]));
                context.insert("action_freshness".into(), json!({}));
                Ok(DispatchedOperation::Match(Box::new(MatchWorkInput {
                    matching: MatchInput { input: PolicyInput::new(Decision::Match, Some(parent), Some(rule),
                        json!({"proposal":{}, "evidence":{}, "context":context})), exact: None },
                    overlap_check: None, freshness: None,
                })))
            }
            ControlOperation::Match(candidate) => {
                Self::prepare_match_work(tree, policy, candidate, now_ms)
            }
            ControlOperation::Dispose(parent_branch_id, entries) => {
                Self::prepare_cohort_dispose(tree, policy, parent_branch_id, entries, now_ms)
            }
            ControlOperation::Establish(command) => {
                Self::prepare_establish(tree, policy, capabilities, command)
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
            ControlOperation::Promote(candidate, request) => {
                Self::prepare_accept(tree, policy, candidate, &request.kind, capabilities.effect_protection.eec)
            }
            ControlOperation::ObserveEffect {
                branch_id,
                action_id,
                tool,
                arguments,
                result,
            } => call(
                branch_id,
                Operation::ObserveEffect {
                    action_id: action_id.clone(),
                    tool: tool.clone(),
                    arguments: arguments.clone(),
                    result: result.clone(),
                },
            ),
            ControlOperation::Cleanup(branch) => Ok(
                match tree
                    .branch(branch)
                    .map_err(|error| error.to_string())?
                    .environment_id()
                {
                    Some(environment) => Runtime {
                        environment: environment.into(),
                        operation: Operation::CleanupEnvironment,
                    },
                    None => Ready(ControlResult::Completed),
                },
            ),
            ControlOperation::DiscardDeferredFork(env_id) => Ok(Runtime {
                environment: env_id.clone(),
                operation: Operation::CleanupEnvironment,
            }),
        }
    }

    pub(super) fn perform(
        &self,
        policy: &CompiledPolicy,
        engine: &PolicyEngine,
        runtime: &dyn Runtime,
        work: DispatchedOperation,
    ) -> Result<ControlResult, String> {
        self.state_updates.borrow_mut().clear();
        let result = self.perform_operation(policy, engine, runtime, work)?;
        let updates = std::mem::take(&mut *self.state_updates.borrow_mut());
        Ok(if updates.is_empty() || matches!(result, ControlResult::AdmitFailed(_)) { result } else {
            ControlResult::WithPolicyState { result: Box::new(result), updates }
        })
    }

    fn perform_operation(
        &self,
        policy: &CompiledPolicy,
        engine: &PolicyEngine,
        runtime: &dyn Runtime,
        work: DispatchedOperation,
    ) -> Result<ControlResult, String> {
        use DispatchedOperation::*;
        match work {
            BeforeAction(input) => self.perform_before_action(policy, engine, *input)
                .map_err(|error| error.to_string()),
            MidInferenceAdmit(input) => self.perform_mid_inference_admit(policy, engine, *input)
                .map(ControlResult::MidInferenceAdmit).map_err(|error| error.to_string()),
            Ready(result) => Ok(result),
            Runtime {
                environment,
                operation,
            } => super::execution::runtime_call(runtime, &environment, operation)
                .map(|_| ControlResult::Completed)
                .map_err(|error| error.to_string()),
            Mark {
                environment,
                mark_id,
            } => {
                let result = runtime
                    .call(
                        &environment,
                        Operation::MarkEnvironment {
                            mark_id: mark_id.clone(),
                        },
                    )
                    .map_err(|error| error.to_string())?;
                match result.status {
                    ResultStatus::Completed => Ok(ControlResult::Mark(Some(mark_id))),
                    ResultStatus::NotApplicable | ResultStatus::Unsupported => Ok(ControlResult::Mark(None)),
                    _ => Err(result.reason.unwrap_or("Runtime mark failed".into())),
                }
            }
            Establish {
                parent,
                agent,
                mark_id,
                lazy,
                bind_interception,
                effect,
            } => Self::perform_establish(runtime, &parent, agent, mark_id, lazy, bind_interception, effect),
            Accept { target, transfer, effect, commit } => self.perform_accept(runtime, &target, transfer, effect, commit),
            Evaluate(input) => self
                .perform_evaluation(engine, policy, input)
                .map_err(|error| error.to_string()),
            DeclarativeSelect { active, frontier } => {
                let (order, slots) = policy
                    .declarative_select(active)
                    .expect("prepared declarative Select");
                Ok(ControlResult::Selected(
                    order.select(frontier, slots).collect(),
                ))
            }
            Predict {
                mut input,
                tool_context,
            } => {
                if let Some((environment, tool_name)) = tool_context {
                    let observation = super::execution::runtime_call(
                        runtime,
                        &environment,
                        Operation::ToolContext { tool_name },
                    )
                    .ok()
                    .and_then(|result| result.output)
                    .and_then(|output| serde_json::from_str(&output.stdout).ok());
                    input.data["context"]["observation"] =
                        observation.unwrap_or(Value::Null);
                }
                self.perform_evaluation(engine, policy, input)
                    .map_err(|error| error.to_string())
            }
            work @ (Match(_) | Dispose(_)) => self.settle(policy, engine, work,
                |_, check| Comparison::query(runtime, check)),
        }
    }

    pub(super) fn settle(
        &self,
        policy: &CompiledPolicy,
        engine: &PolicyEngine,
        work: DispatchedOperation,
        mut compare: impl FnMut(&str, OverlapCheck) -> Comparison,
    ) -> Result<ControlResult, String> {
        match work {
            DispatchedOperation::Match(mut input) => {
                if let Some(check) = input.overlap_check.take() {
                    let comparison = compare("match", check);
                    apply_comparison(&mut input.matching.input.data["context"], input.freshness.take(),
                        comparison.paths(), &policy.ignore_globs);
                    if let Some(trace) = self.settlement_trace.borrow_mut().as_mut() {
                        trace.comparisons.insert("match".into(), comparison);
                    }
                } else if let Some(trace) = self.settlement_trace.borrow_mut().as_mut() {
                    trace.comparisons.insert("match".into(), Comparison::NotCalled);
                }
                self.perform_match(policy, engine, input.matching)
                    .map(ControlResult::Match).map_err(|error| error.to_string())
            }
            DispatchedOperation::Dispose(mut input) => {
                if let Some(trace) = self.settlement_trace.borrow_mut().as_mut() {
                    trace.stage("candidate_order", json!(input.candidates.iter().map(|meta| &meta.branch_id).collect::<Vec<_>>()));
                    trace.comparisons.extend(input.candidates.iter().map(|meta| (meta.branch_id.clone(), Comparison::NotCalled)));
                }
                for (idx, check) in std::mem::take(&mut input.overlap_checks) {
                    let key = &input.candidates[idx].branch_id;
                    let comparison = compare(key, check);
                    apply_comparison(&mut input.candidates_json[idx], input.freshness_checks.remove(&idx),
                        comparison.paths(), &policy.ignore_globs);
                    if let Some(trace) = self.settlement_trace.borrow_mut().as_mut() {
                        trace.comparisons.insert(key.clone(), comparison);
                    }
                }
                self.perform_cohort_dispose(policy, engine, *input)
                    .map(ControlResult::Dispositions).map_err(|error| error.to_string())
            }
            _ => Err("Not a Match or Dispose operation".into()),
        }
    }

    pub(super) fn held_action_input(
        tree: &SpeculativeTree, policy: &CompiledPolicy, branch_id: &str, descriptor: Value,
    ) -> Option<PolicyInput> {
        let branch = tree.branches.get(branch_id)?;
        let rule = tree.branch_rule_name(branch_id);
        if !policy.effect_rules(rule, Default::default()).0.custom {
            return None;
        }
        let ctx = ContextBuilder::build(&ContextScope {
            tree,
            policy,
            decision: Decision::Effect,
            rule_name: rule,
            branch_id: Some(branch_id),
            parent_branch_id: tree.chance_parent(branch),
            chance_id: branch.chance_id.as_deref(),
            operation_id: None,
            request: None,
            runtime_capabilities: None,
            authority_outcome: None,
            candidate_id: None,
        });
        Some(PolicyInput::new(
            Decision::Effect,
            Some(branch_id),
            rule,
            json!({"effect": descriptor, "context": ctx}),
        ))
    }

    pub(super) fn resolve_held_action(
        &self, policy: &CompiledPolicy, engine: &PolicyEngine, input: Option<PolicyInput>,
    ) -> crate::control_plane::gateway::agent::protocol::ActionEffectResolution {
        use crate::control_plane::gateway::agent::protocol::ActionEffectResolution;
        let Some(mut input) = input else { return ActionEffectResolution::Discard };
        match self.evaluate(engine, policy, &mut input)
            .and_then(|output| serde_json::from_value(output).map_err(io::Error::other)) {
            Ok(resolution) => resolution,
            Err(error) => {
                tracing::warn!(%error, "Policy did not resolve a held network action");
                ActionEffectResolution::Discard
            }
        }
    }

    fn environment_for<'a>(tree: &'a SpeculativeTree, branch: &str) -> Result<&'a str, String> {
        tree.branch(branch)
            .ok()
            .and_then(|record| record.environment_id())
            .ok_or_else(|| format!("unknown Branch {branch}"))
    }

    pub(super) fn prepare_match_work(
        tree: &SpeculativeTree,
        policy: &CompiledPolicy,
        candidate: &str,
        now_ms: u64,
    ) -> Result<DispatchedOperation, String> {
        let branch = tree.branch(candidate).map_err(|error| error.to_string())?;
        let Some(chance_id) = branch.chance_id.as_ref() else {
            return Ok(DispatchedOperation::Ready(ControlResult::Match(MatchOutcome {
                verdict: "incompatible".into(),
                reusable_tools: Vec::new(), salvageable_results: Vec::new(), details: Value::Null,
                audit: None,
                policy_error: None,
                validated_at_ms: None,
                validation_duration_ms: None,
            })));
        };
        let chance = tree.chances.get(chance_id).ok_or("candidate Chance is missing")?;
        let proposal = tree.branch_proposal(candidate).ok_or("candidate Proposal is missing")?;
        Self::prepare_match(
            policy,
            tree,
            candidate,
            proposal,
            &chance.operation_id,
            tree.candidate_evidence(candidate).unwrap_or(&Value::Null),
            tree.candidate_outcome(candidate).unwrap_or(&Value::Null),
            now_ms,
        )
        .map(|input| DispatchedOperation::Match(Box::new(input)))
        .map_err(|error| error.to_string())
    }

    fn prepare_cohort_dispose(
        tree: &SpeculativeTree,
        policy: &CompiledPolicy,
        parent_branch_id: &str,
        entries: &[String],
        now_ms: u64,
    ) -> Result<DispatchedOperation, String> {
        Self::prepare_dispose(policy, tree, parent_branch_id, entries, now_ms, false)
            .map(|input| DispatchedOperation::Dispose(Box::new(input)))
            .map_err(|error| error.to_string())
    }

    fn prepare_establish(
        tree: &SpeculativeTree,
        policy: &CompiledPolicy,
        capabilities: &RuntimeCapabilities,
        command: &AgentCommand,
    ) -> Result<DispatchedOperation, String> {
        if !capabilities.branch_environment {
            return Err("Runtime cannot create a Candidate Environment".into());
        }
        let AgentCommand::StartCandidate {
            parent_branch_id,
            branch_id,
            rule_name,
            ..
        } = command
        else {
            return Err("Establish requires a StartCandidate command".into());
        };
        let base_chance_id = tree.branch_proposal(branch_id).and_then(|proposal| proposal.base_chance_id.as_deref());
        let candidate_chance = tree
            .branches
            .get(branch_id)
            .and_then(|branch| branch.chance_id.as_deref())
            .and_then(|id| tree.chances.get(id));
        let (parent, base_mark_id, lazy) = if base_chance_id.is_none()
            && let Some(deferred_env) = candidate_chance.and_then(|c| c.deferred_fork_env_id.as_deref())
        {
            (deferred_env, None, false)
        } else {
            let parent = Self::environment_for(tree, parent_branch_id)?;
            let mark = if base_chance_id == Some("initial") {
                Some("initial".to_string())
            } else {
                let target_chance = base_chance_id
                    .or_else(|| tree.branches.get(branch_id).and_then(|branch| branch.chance_id.as_deref()))
                    .and_then(|id| tree.chances.get(id));
                target_chance.and_then(|chance| {
                    chance.base_mark_id.clone().or_else(|| {
                        (chance.speculation_kind == Some(ActionKind::ToolExecution)
                            && Some(chance.chance_id.as_str())
                                == tree.branches.get(branch_id).and_then(|b| b.chance_id.as_deref()))
                            .then(|| chance.chance_id.clone())
                    })
                })
            };
            (parent, mark, true)
        };
        let agent = tree.agent_launch_for(branch_id);
        Ok(DispatchedOperation::Establish {
            parent: parent.into(),
            agent,
            mark_id: base_mark_id,
            lazy,
            bind_interception: capabilities.effect_protection.fs_intercept,
            effect: (branch_id.clone(), policy.domain_effect_rules(rule_name.as_deref())),
        })
    }

    fn perform_establish(
        runtime: &dyn Runtime,
        parent: &str,
        agent: Option<AgentLaunch>,
        base_mark_id: Option<String>,
        lazy: bool,
        bind_interception: bool,
        (branch, rules): (String, crate::protocol::contract::DomainEffectRules),
    ) -> Result<ControlResult, String> {
        let bind_before_launch = bind_interception || !rules.is_empty();
        let launch = if bind_before_launch { None } else { agent.clone() };
        let result = runtime
            .call(parent, Operation::BranchEnvironment { agent: launch, base_mark_id, lazy })
            .map_err(|error| error.to_string())?;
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
        if result.environment_id.is_empty() {
            return Err("Runtime returned an empty or already bound Environment identity".into());
        }
        let environment = result.environment_id;
        let mut access = result.execution_access;
        if bind_before_launch {
            if let Err(error) = runtime.bind_effect_rules(&environment, &branch, rules) {
                return Ok(ControlResult::EnvironmentFailed(environment, error.to_string()));
            }
            if let Some(agent) = agent {
                match super::execution::runtime_call(runtime, &environment, Operation::LaunchAgent { agent }) {
                    Ok(started) => access = started.execution_access.or(access),
                    Err(error) => return Ok(ControlResult::EnvironmentFailed(environment, error.to_string())),
                }
            }
        }
        Ok(ControlResult::Environment(environment, access))
    }

    fn promotes_to_authority(tree: &SpeculativeTree, candidate: &str) -> bool {
        tree.branch(candidate).ok().is_some_and(|branch| {
            tree.chance_parent(branch).is_some_and(|parent| tree.authority_branch_id.as_deref() == Some(parent))
                && !tree.ancestor_assumptions_unresolved(branch)
        })
    }

    fn prepare_accept(
        tree: &SpeculativeTree,
        policy: &CompiledPolicy,
        candidate: &str,
        kind: &AcceptanceKind,
        eec: bool,
    ) -> Result<DispatchedOperation, String> {
        let branch = tree.branch(candidate).map_err(|error| error.to_string())?;
        let parent = tree
            .chance_parent(branch)
            .ok_or("missing acceptance parent")?;
        let target = Self::environment_for(tree, parent)?;
        let source = Self::environment_for(tree, candidate)?;
        let transfer = || {
            let (full, part) = match kind {
                AcceptanceKind::Full => (true, None),
                AcceptanceKind::Part(part) => (false, Some(part)),
            };
            if tree.transfer_target(branch, !full) != Some(parent)
                || part.and_then(|part| part.reuse.as_deref()).is_some_and(|reuse| {
                    !tree.valid_tool_reuse(branch, reuse)
                })
                || part.is_some_and(|part| {
                    part.model_output.is_some() && tree.model_output_boundary(branch).is_none()
                })
            {
                return Ok(AcceptanceTransfer::Ineligible);
            }
            if part.is_some_and(|part| part.results.is_empty() && part.reuse.is_some()) {
                return Ok(AcceptanceTransfer::CacheOnly);
            }
            let part = part.map(PartialDisposition::runtime_selection);
            if matches!(&part, Some(PartSelection { results }) if !PartSelection::valid_results(results)) {
                return Err("invalid part result dependencies".into());
            }
            Ok(AcceptanceTransfer::Eligible {
                source: source.into(),
                full,
                part,
                replace: full && (branch.yielded || branch.reattached),
            })
        };
        Ok(DispatchedOperation::Accept {
            target: target.into(),
            transfer: transfer(),
            commit: (eec && matches!(kind, AcceptanceKind::Full) && Self::promotes_to_authority(tree, candidate))
                .then(|| candidate.into()),
            effect: matches!(kind, AcceptanceKind::Full).then(|| {
                let parent_rule = tree.branches.get(parent).filter(|branch| branch.role == BranchRole::Candidate)
                    .and_then(|_| tree.branch_rule_name(parent));
                let next = policy.domain_effect_rules(parent_rule);
                let previous = tree.branch_rule_name(candidate);
                (!next.is_empty() || !policy.domain_effect_rules(previous).is_empty())
                    .then(|| (candidate.into(), next))
            }).flatten(),
        })
    }

    fn commit_effects(&self, runtime: &dyn Runtime, environment: &str, branch: &str) -> Option<crate::runtime::eec::CommitReport> {
        use crate::runtime::eec::{CommitProgress, CommitReport, ReplayReceipt};
        let mut receipt: Option<ReplayReceipt> = None;
        let mut acknowledged_tools = Vec::new();
        loop {
            let progress = super::execution::runtime_call(runtime, environment, Operation::CommitEffects { receipt: receipt.take() })
                .map_err(|error| error.to_string())
                .and_then(|result| result.output.ok_or_else(|| "Runtime effect commit receipt missing".to_owned()))
                .and_then(|output| serde_json::from_str::<CommitProgress>(&output.stdout).map_err(|error| error.to_string()));
            match progress {
                Err(error) => return Some(CommitReport { committed_ops: acknowledged_tools, failed_op: None, error: Some(error) }),
                Ok(CommitProgress::Continue) => continue,
                Ok(CommitProgress::Replay { op_id, tool, arguments }) => {
                    let replay = self.provider.as_ref().ok_or_else(|| io::Error::other("Host tool replay unavailable"))
                        .and_then(|channel| channel.replay_effect(branch.into(), op_id.clone(), tool, arguments));
                    if replay.is_ok() { acknowledged_tools.push(op_id.clone()); }
                    receipt = Some(ReplayReceipt { op_id, error: replay.err().map(|error| error.to_string()) });
                }
                Ok(CommitProgress::Finished { report }) => return report.error.is_some().then_some(report),
            }
        }
    }

    fn perform_accept(
        &self,
        runtime: &dyn Runtime,
        target: &str,
        transfer: Result<AcceptanceTransfer, String>,
        effect: Option<(String, crate::protocol::contract::DomainEffectRules)>,
        commit: Option<String>,
    ) -> Result<ControlResult, String> {
        let (source, full, part, replace) = match transfer {
            Ok(AcceptanceTransfer::Eligible { source, full, part, replace }) => (source, full, part, replace),
            Ok(AcceptanceTransfer::CacheOnly) => {
                crate::control_plane::gateway::runtime::resume_acceptance_target(runtime, target)
                    .map_err(|error| error.to_string())?;
                return Ok(ControlResult::Acceptance(Some(Acceptance::PartResults { results: Vec::new() }), None, None));
            }
            other => {
                crate::control_plane::gateway::runtime::resume_acceptance_target(runtime, target)
                    .map_err(|error| error.to_string())?;
                other?;
                return Ok(ControlResult::Acceptance(
                    None,
                    None,
                    Some("acceptance target is no longer eligible".into()),
                ));
            }
        };
        let result = if commit.is_some() || replace {
            runtime.call(target, Operation::AcceptEnvironment { source_environment_id: source.clone(), full, part: part.clone(), replace, target_suspended: true })
        } else { runtime.accept_suspended(target, source.clone(), full, part.clone()) }
            .map_err(|error| error.to_string())?;
        match result.status {
            ResultStatus::Completed => {
                let filesystem = result.filesystem.ok_or("Runtime acceptance data missing")?;
                let kept_source = full && filesystem.acceptance == Some(Acceptance::Full)
                    && result.environment_id == source;
                if replace && !kept_source || !replace && result.environment_id != target && !kept_source {
                    return Err("Runtime accepted an unexpected Environment identity".into());
                }
                match &filesystem.acceptance {
                    Some(Acceptance::Full) if !full => {
                        return Err("Runtime returned unapproved full acceptance".into());
                    }
                    Some(Acceptance::PartResults { results })
                        if !matches!(&part, Some(PartSelection { results: approved })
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
                if filesystem.acceptance == Some(Acceptance::Full) && let Some((branch, rules)) = effect {
                    runtime.bind_effect_rules(&result.environment_id, &branch, rules).map_err(|error| error.to_string())?;
                }
                if let Some(branch) = &commit {
                    if filesystem.acceptance == Some(Acceptance::Full)
                        && let Some(report) = self.commit_effects(runtime, &result.environment_id, branch) {
                        return Ok(ControlResult::EffectCommitFailed(report));
                    }
                    if !replace {
                        crate::control_plane::gateway::runtime::resume_acceptance_target(runtime, target).map_err(|error| error.to_string())?;
                    }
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
                if commit.is_some() || replace {
                    crate::control_plane::gateway::runtime::resume_acceptance_target(runtime, target).map_err(|error| error.to_string())?;
                }
                Ok(ControlResult::Acceptance(None, None, result.reason))
            }
            _ => Err(format!(
                "Runtime acceptance outcome is uncertain: {:?}",
                result.reason
            )),
        }
    }

}

#[derive(Clone, Default)]
pub struct SpeculationCoordinator {
    provider: Option<Arc<Channel>>,
    offline: bool,
    cancelled: Arc<AtomicBool>,
    // Each operation runs on its own clone, so it can return timings with its result.
    phase_timings: RefCell<Vec<Value>>,
    state_updates: RefCell<BTreeMap<String, serde_json::Map<String, Value>>>,
    pub(super) settlement_trace: RefCell<Option<SettlementTrace>>,
}

impl SpeculationCoordinator {
    pub(super) fn offline() -> Self {
        Self { offline: true, settlement_trace: RefCell::new(Some(SettlementTrace::default())), ..Self::default() }
    }

    pub(super) fn with_provider(provider: Arc<Channel>) -> Self {
        Self {
            provider: Some(provider),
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
        input: &mut PolicyInput,
    ) -> io::Result<Value> {
        let branch = input.branch.as_deref();
        if let Some(patch) = branch.and_then(|id| self.state_updates.borrow().get(id).cloned())
            && let Some(state) = input.data["context"].get_mut("policy_state").and_then(Value::as_object_mut)
        {
            state.extend(patch);
        }
        self.evaluate_with(input, || {
            let output = self.evaluate_inner(
                engine,
                policy,
                input.decision,
                input.rule_name.as_deref(),
                &input.data,
            )?;
            let Some(patch) = output.get("policy_state_patch").and_then(Value::as_object) else {
                return Ok(output);
            };
            let branch = branch
                .ok_or_else(|| io::Error::other("Decision has no Branch for Policy state"))?;
            if let Some(trace) = self.settlement_trace.borrow_mut().as_mut() {
                trace.stage("policy_state_patch", json!({"branch_id":branch, "decision":input.decision.as_str(), "patch":patch}));
            }
            self.state_updates
                .borrow_mut()
                .entry(branch.into())
                .or_default()
                .extend(patch.clone());
            Ok(output["result"].clone())
        })
    }

    fn evaluate_with(
        &self,
        input: &PolicyInput,
        evaluate: impl FnOnce() -> io::Result<Value>,
    ) -> io::Result<Value> {
        if self.offline {
            return evaluate();
        }
        let decision = input.decision;
        let rule_name = input.rule_name.as_deref();
        let span = tracing::info_span!(target: "ascout_otel", "ascout.policy.evaluate",
            decision = decision.as_str(), rule_name = rule_name, result = tracing::field::Empty, allowed = tracing::field::Empty,
            result_count = tracing::field::Empty);
        crate::telemetry::parent(&span, crate::telemetry::current());
        let started_at_ms = super::execution::now_ms();
        let started = Instant::now();
        let result = span.in_scope(evaluate);
        let ended_at_ms = started_at_ms + started.elapsed().as_millis() as u64;
        let mut timing = json!({
            "message": "phase_timing",
            "source": "control_plane",
            "decision": decision.as_str(),
            "rule_name": rule_name,
            "phase": "policy_evaluation",
            "started_at_ms": started_at_ms,
            "ended_at_ms": ended_at_ms,
        });
        if let Some(branch_id) = input.branch.as_deref().filter(|id| !id.is_empty()) {
            timing["branch_id"] = json!(branch_id);
        }
        if let Some(chance_id) = [&input.data["chance_id"], &input.data["chance"]["chance_id"]]
            .into_iter()
            .filter_map(Value::as_str)
            .find(|id| !id.is_empty())
        {
            timing["chance_id"] = json!(chance_id);
        }
        match &result {
            Ok(value) => record_policy_outcome(&span, &mut timing, decision, value),
            Err(err) => timing["error"] = json!(err.to_string()),
        }
        crate::telemetry::finish(&span, &result);
        self.phase_timings.borrow_mut().push(timing);
        result
    }

    pub(super) fn evaluate_inner(
        &self, engine: &PolicyEngine, policy: &CompiledPolicy,
        decision: Decision, rule_name: Option<&str>, data: &Value,
    ) -> io::Result<Value> {
        let rejected = |output: &Value| {
            if let Some(trace) = self.settlement_trace.borrow_mut().as_mut() {
                trace.stage(format!("rejected/{}", decision.route(rule_name)), output.clone());
            }
        };
        if let Some((grant, provider)) = policy.policy_model_grant()
            .filter(|grant| grant.decisions.contains(&decision))
            .zip(self.provider.as_ref())
        {
            engine.evaluate_observed(policy, decision, rule_name, data, Some(ModelCapability {
                models: &grant.models,
                embed_models: &grant.embed_models,
                embed: None,
                requests: grant.max_requests,
                max_prompt_bytes: grant.max_prompt_bytes,
                complete: &mut |request, deadline| {
                    let started_at_ms = super::execution::now_ms();
                    let (result, usage) = provider.complete(request, deadline, &self.cancelled);
                    let finished_at_ms = super::execution::now_ms();
                    let p = request["provider"].as_str().unwrap_or_default();
                    let m = request["model"].as_str().unwrap_or_default();
                    let model = if p.is_empty() { m.to_owned() } else { format!("{p}/{m}") };
                    self.phase_timings.borrow_mut().push(json!({
                        "source": "control_plane", "message": "policy_model_usage",
                        "decision": decision.as_str(), "model": model, "usage": usage,
                        "status": if result.is_ok() { "succeeded" } else { "failed" },
                        "started_at_ms": started_at_ms, "finished_at_ms": finished_at_ms,
                        "duration_ms": finished_at_ms.saturating_sub(started_at_ms),
                    }));
                    result
                },
                cancelled: Some(&self.cancelled),
                timeout: Some(Duration::from_millis(grant.timeout_ms)),
            }), rejected)
        } else {
            engine.evaluate_observed(policy, decision, rule_name, data, None, rejected)
        }
    }
    fn prepare_select(
        tree: &SpeculativeTree,
        policy: &CompiledPolicy,
        ids: &[String],
    ) -> DispatchedOperation {
        let mut frontier: Vec<_> = ids.iter().filter_map(|id| tree.chances.get(id)).collect();
        // The final component is the sequence assigned when the Chance enters the tree.
        frontier.sort_by_key(|chance| chance.chance_id.rsplit('-').next()
            .and_then(|value| value.parse::<u64>().ok()));
        let depth = |chance: &crate::control_plane::speculative_tree::ChanceRecord| {
            tree.branches[&chance.parent_branch_id].assumption_set.len()
        };
        let active = tree.active_candidates();
        if policy.declarative_select(active.len()).is_some() {
            let frontier = frontier
                .into_iter()
                .map(|chance| (depth(chance), chance.chance_id.clone()))
                .collect();
            return DispatchedOperation::DeclarativeSelect {
                active: active.len(),
                frontier,
            };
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
        let ctx = ContextBuilder::build(&ContextScope {
            tree,
            policy,
            decision: Decision::Select,
            rule_name: None,
            branch_id: tree.authority_branch_id.as_deref(),
            parent_branch_id: None,
            chance_id: None,
            operation_id: None,
            request: None,
            runtime_capabilities: None,
            authority_outcome: None,
            candidate_id: None,
        });
        DispatchedOperation::Evaluate(PolicyInput::new(
            Decision::Select,
            tree.authority_branch_id.as_deref(),
            None,
            json!({"pending_chances": frontier, "context": ctx}),
        ))
    }

    fn prepare_predict(
        tree: &SpeculativeTree,
        policy: &CompiledPolicy,
        tool: &ToolPending,
    ) -> io::Result<PolicyInput> {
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
        let rule_name = tree.chance(&tool.chance_id)?.rule_name.as_deref();
        let mut ctx = ContextBuilder::build(&ContextScope {
            tree,
            policy,
            decision: Decision::Predict,
            rule_name,
            branch_id: Some(&tool.branch_id),
            parent_branch_id: None,
            chance_id: Some(&tool.chance_id),
            operation_id: Some(&tool.operation_id),
            request: None,
            runtime_capabilities: None,
            authority_outcome: None,
            candidate_id: None,
        });
        ctx.insert("task_id".into(), json!(tree.execution_id()));
        ctx.insert("observation".into(), Value::Null);
        ctx.insert(
            "active_branches".into(),
            json!(tree.pending_candidates().iter().map(|id| candidate_summary(tree, &tree.branches[id])).collect::<Vec<_>>()),
        );
        ctx.insert("authority_active_tools".into(), json!(active_tools(tree, tree.authority_branch_id.as_deref())));
        ctx.insert("is_authority".into(), json!(tree.authority_branch_id.as_deref() == Some(&tool.branch_id)));
        ctx.insert("runtime_backends".into(), json!(tree.capability_view().and_then(|view| view.get("backends"))));
        ctx.insert(
            "task_branches".into(),
            json!(tree.task_branches.iter().cloned().chain(tree.branches.values().filter(|branch| branch.chance_id.is_some())
                .map(|branch| tree.candidate_summary(branch))).collect::<Vec<_>>()),
        );
        ctx.insert("steps_completed".into(), json!(completed_rounds(tree, &tool.branch_id)));
        let speculation_kind = tree
            .chances
            .get(&tool.chance_id)
            .and_then(|chance| chance.speculation_kind);
        let legacy_kind = speculation_kind.map(|kind| format!("{kind:?}").to_lowercase());
        let data = json!({
            "chance": {
                "chance_id": tool.chance_id,
                "tool_name": tool.tool_name,
                "arguments": tool.arguments,
                "kind": legacy_kind,
                "operation_id": tool.operation_id,
                "action_kind": speculation_kind,
                "speculation_kind": speculation_kind,
                "parent_branch_id": tool.branch_id,
                "assumption_depth": tree
                    .branches
                    .get(&tool.branch_id)
                    .map_or(0, |branch| branch.assumption_set.len()),
            },
            "assumption_set": assumptions,
            "context": ctx,
        });
        Ok(PolicyInput::new(
            Decision::Predict,
            Some(&tool.branch_id),
            rule_name,
            data,
        ))
    }

    fn prepare_launch(tree: &SpeculativeTree, policy: &CompiledPolicy, tool: &ToolPending) -> io::Result<PolicyInput> {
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
        let rule_name = tree.chance(&tool.chance_id)?.rule_name.as_deref();
        let ctx = ContextBuilder::build(&ContextScope {
            tree,
            policy,
            decision: Decision::Launch,
            rule_name,
            branch_id: Some(&tool.branch_id),
            parent_branch_id: None,
            chance_id: Some(&tool.chance_id),
            operation_id: Some(&tool.operation_id),
            request: None,
            runtime_capabilities: None,
            authority_outcome: None,
            candidate_id: None,
        });
        Ok(PolicyInput::new(
            Decision::Launch,
            Some(&tool.branch_id),
            rule_name,
            json!({
                "chance": {
                    "chance_id": tool.chance_id,
                    "tool_name": tool.tool_name,
                    "arguments": tool.arguments,
                    "kind": tree.chances.get(&tool.chance_id).and_then(|chance| chance.speculation_kind),
                },
                "authority": authority,
                "candidates": candidates,
                "context": ctx,
            }),
        ))
    }

    fn prepare_rebalance(tree: &SpeculativeTree, policy: &CompiledPolicy) -> DispatchedOperation {
        if !policy.rebalance_enabled() {
            return DispatchedOperation::Ready(ControlResult::Rebalance(Vec::new()));
        }
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |duration| duration.as_millis() as u64);
        let view = |branch: &crate::control_plane::speculative_tree::BranchRecord| {
            let count = |status| {
                branch
                    .action_facts
                    .values()
                    .filter(|fact| {
                        fact.action_kind == ActionKind::ToolExecution && fact.status == status
                    })
                    .count()
            };
            let started_at_ms = branch
                .speculation
                .as_ref()
                .map_or(0, |branch| branch.started_at_ms);
            let speculation_kind = branch
                .chance_id
                .as_ref()
                .and_then(|id| tree.chances.get(id))
                .and_then(|chance| chance.speculation_kind);
            json!({"branch_id": branch.branch_id, "chance_id": branch.chance_id,
                "started_at_ms": started_at_ms,
                "speculation_kind": speculation_kind,
                "base_chance_id": tree.branch_proposal(&branch.branch_id).and_then(|proposal| proposal.base_chance_id.as_deref()),
                "steps_completed": completed_rounds(tree, &branch.branch_id),
                "yielded": branch.yielded,
                "tool_counts": {"succeeded": count(ActionStatus::Succeeded), "failed": count(ActionStatus::Failed)},
                "usage": branch.usage_totals,
                "age_ms": now.saturating_sub(started_at_ms),
            })
        };
        let candidates = || {
            tree.branches
                .values()
                .filter(|branch| branch.role == BranchRole::Candidate && branch.chance_id.is_some())
        };
        let active: Vec<_> = candidates()
            .filter(|branch| branch.is_rebalanceable_active())
            .map(view)
            .collect();
        let paused: Vec<_> = candidates()
            .filter(|branch| !branch.preempted && branch.status == BranchStatus::Blocked(BlockedReason::Rebalanced))
            .map(view)
            .collect();
        let authority = tree.authority_branch_id.as_deref();
        let ctx = ContextBuilder::build(&ContextScope {
            tree,
            policy,
            decision: Decision::Rebalance,
            rule_name: None,
            branch_id: authority,
            parent_branch_id: None,
            chance_id: None,
            operation_id: None,
            request: None,
            runtime_capabilities: None,
            authority_outcome: None,
            candidate_id: None,
        });
        DispatchedOperation::Evaluate(PolicyInput::new(
            Decision::Rebalance,
            authority,
            None,
            json!({"active": active, "paused": paused, "context": ctx}),
        ))
    }

    fn perform_evaluation(
        &self,
        engine: &PolicyEngine,
        policy: &CompiledPolicy,
        mut input: PolicyInput,
    ) -> Result<ControlResult, Box<dyn std::error::Error>> {
        let decision = input.decision;
        let mut result = self.evaluate(engine, policy, &mut input)?;
        Ok(match decision {
            Decision::Select => ControlResult::Selected(
                result
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|id| id.as_str().map(str::to_owned))
                    .collect(),
            ),
            Decision::Rebalance => ControlResult::Rebalance(
                result
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|item| {
                        Some((
                            item["branch_id"].as_str()?.to_owned(),
                            item["action"].as_str()?.to_owned(),
                        ))
                    })
                    .collect(),
            ),
            Decision::Launch => ControlResult::Launch(result == true),
            Decision::Predict if result["abstain"] == true => {
                ControlResult::Abstain(result["reason"].as_str().map(str::to_owned))
            }
            Decision::Predict => {
                let Value::Object(ref mut result) = result else {
                    return Err("Predict result is not an object".into());
                };
                let Some(Value::Array(proposals)) = result.remove("proposals") else {
                    return Err("Predict result is missing a proposals array".into());
                };
                ControlResult::Predictions(proposals)
            }
            _ => unreachable!("decision uses its own evaluation path"),
        })
    }

    pub(super) fn prepare_match(
        policy: &CompiledPolicy,
        tree: &SpeculativeTree,
        candidate_id: &str,
        proposal: &ProposalRecord,
        operation_id: &str,
        evidence: &Value,
        outcome: &Value,
        now_ms: u64,
    ) -> Result<MatchWorkInput, Box<dyn std::error::Error>> {
        let branch = tree.branch(candidate_id)?;
        let parent = tree.chance_parent(branch);
        let rule_name = tree.branch_rule_name(candidate_id);
        let chance_id = branch.chance_id.as_deref();
        let reuse_boundary = tree.tool_reuse_boundary(branch);
        let (proposal_view, candidate_fact, mut candidate_facts, ..) =
            build_candidate_facts_view(tree, branch, chance_id, operation_id, proposal, &policy.ignore_globs);
        candidate_facts["sibling_outputs"] = Value::Array(tree.sibling_outputs(branch).filter_map(|sibling| {
            let proposal = tree.branch_proposal(&sibling.branch_id)?;
            let result = proposal.payload.as_ref().or_else(|| {
                tree.candidate_model_fact(&sibling.branch_id)?.result.as_ref()
            }).unwrap_or(&Value::Null);
            let (output_text, preview_truncated) = content_with_truncated(
                result.get("content").or_else(|| result.get("payload")).unwrap_or(result),
            );
            let source_truncated = [result, &result["details"], &result["payload"]].iter()
                .any(|value| value["truncated"].as_bool() == Some(true)
                    || value["source_truncated"].as_bool() == Some(true));
            Some(json!({"branch_id": sibling.branch_id, "proposal_id": proposal.proposal_id,
                "provenance": proposal.provenance, "status": sibling.status.status_fields().0,
                "is_finished": tree.is_candidate_finished(sibling), "output_text": output_text,
                "source_truncated": source_truncated, "preview_truncated": preview_truncated,
                "truncated": source_truncated || preview_truncated}))
        }).collect());
        if reuse_boundary.is_some() {
            let sources: Vec<_> = tree.sibling_tool_sources(branch).map(|(branch_id, fact)| {
                let result = fact.result.as_ref().unwrap_or(&Value::Null);
                let exit_code = crate::control_plane::action_exit_code(result);
                let (output_text, preview_truncated) = content_with_truncated(
                    result.get("content").unwrap_or(&result["payload"]),
                );
                let source_truncated = [result, &result["details"], &result["payload"]].iter()
                    .any(|fields| fields["truncated"].as_bool() == Some(true));
                json!({"branch_id": branch_id, "action_id": fact.action_id, "status": fact.status,
                    "tool_name": result["tool_name"], "arguments": result["arguments"],
                    "exit_code": exit_code, "is_error": result["is_error"], "output_text": output_text,
                    "result": {"exit_code": exit_code, "source_truncated": source_truncated,
                        "preview_truncated": preview_truncated, "truncated": preview_truncated || source_truncated}})
            }).collect();
            candidate_facts["sibling_reusable_tools"] = json!(sources);
            candidate_facts["session_reusable_tools"] = if parent == tree.authority_branch_id.as_deref() {
                session_tool_facts(tree)
            } else {
                json!([])
            };
        }
        let active_tool_batch = tree.tool_reuse_boundary(branch)
            .filter(|_| branch.yielded || chance_id.and_then(|id| tree.chances.get(id)).is_some_and(|c|
                c.speculation_kind == Some(ActionKind::ToolExecution) && c.authority == AuthorityState::NotRequested))
            .map(|(model_action_id, tool_calls)| (model_action_id, tool_calls));
        let authority_action = active_tool_batch.map_or(operation_id, |(id, _)| id);
        let reuse_outcome = active_tool_batch.map(|(id, calls)| {
            let mut current = parent.and_then(|parent| tree.branches.get(parent))
                .and_then(|parent| parent.action_facts.get(id))
                .and_then(|fact| fact.result.as_ref()).and_then(Value::as_object)
                .cloned().unwrap_or_default();
            current.insert("model_action_id".into(), json!(id));
            current.insert("tool_calls".into(), json!(calls));
            Value::Object(current)
        });
        let chance = chance_id.and_then(|id| tree.chances.get(id));
        let current_chance = chance.filter(|chance| parent == Some(chance.parent_branch_id.as_str()));
        let policy_outcome = reuse_outcome.as_ref().unwrap_or(if current_chance.is_some() { outcome } else { &Value::Null });
        let mut authority_facts = match_facts(tree, parent, authority_action, Some(policy_outcome), None);
        if let Some((model_action_id, tool_calls)) = active_tool_batch {
            authority_facts["tool_calls"] = json!(tool_calls);
            authority_facts["claimed_targets"] = json!(tool_calls.iter().filter_map(|call| call["id"].as_str())
                .filter(|target| parent.is_some_and(|p| !tree.tool_reuse_target_available(p, model_action_id, target)))
                .collect::<Vec<_>>());
        } else if let Some((model_action_id, tool_calls)) = reuse_boundary {
            authority_facts["claimed_targets"] = json!(tool_calls.iter().filter_map(|call| call["id"].as_str())
                .filter(|target| parent.is_some_and(|p| !tree.tool_reuse_target_available(p, model_action_id, target)))
                .collect::<Vec<_>>());
        } else if current_chance.is_none() {
            authority_facts["tool_calls"] = json!([]);
        }
        if let Some(chance) = current_chance {
            authority_facts["arguments"] = chance.arguments.clone();
        }
        if let Some(chance) = chance {
            if let (Some(start), Some(p)) = (chance.speculation_started_at_ms, parent) {
                let tools: Vec<_> = tree
                    .branches
                    .get(p)
                    .map(|b| &b.action_facts)
                    .into_iter()
                    .flat_map(|facts| facts.values())
                    .filter(|fact| {
                        fact.action_kind == ActionKind::ToolExecution && fact.timestamp_ms >= start
                    })
                    .map(|fact| {
                        json!({
                            "tool_name": fact.result.as_ref().and_then(|result| result.get("tool_name")),
                            "status": fact.status,
                            "action_id": fact.action_id,
                        })
                    })
                    .collect();
                authority_facts["completed_tools_since_fork"] = json!(tools);
                authority_facts["active_tools"] = json!(active_tools(tree, Some(p)));
            }
        }


        let sibling_candidate_count = tree
            .pending_candidates()
            .iter()
            .filter(|id| {
                id.as_str() != candidate_id
                    && tree
                        .branch(id)
                        .is_ok_and(|sibling| sibling.chance_id.as_deref() == chance_id)
            })
            .count();

        let mut match_ctx = ContextBuilder::build_at(&ContextScope {
            tree,
            policy,
            decision: Decision::Match,
            rule_name,
            branch_id: parent,
            parent_branch_id: parent,
            chance_id,
            operation_id: Some(authority_action),
            request: None,
            runtime_capabilities: None,
            authority_outcome: Some(policy_outcome),
            candidate_id: Some(candidate_id),
        }, now_ms);
        match_ctx.insert("operation_id".into(), json!(authority_action));
        match_ctx.insert("authority".into(), authority_facts.clone());
        match_ctx.insert("candidate".into(), candidate_facts);
        match_ctx.insert("sibling_candidate_count".into(), json!(sibling_candidate_count));

        let want_freshness = policy
            .active_context_fields(Decision::Match, rule_name)
            .contains(&crate::control_plane::policy::ContextField::ActionFreshness);
        let freshness_inputs = if want_freshness {
            let candidate_results = super::context::extract_candidate_results(tree, candidate_id);
            let inputs = build_freshness_inputs(
                branch,
                &candidate_results,
                super::context::extract_authority_write_summary(tree, chance_id, parent, Some(candidate_id)),
            );
            match_ctx.insert(
                "action_freshness".into(),
                compute_action_freshness(&inputs, &[], &[], &policy.ignore_globs),
            );
            Some(inputs)
        } else {
            None
        };

        let match_data = json!({
            "proposal": proposal_view,
            "evidence": compact_evidence(evidence),
            "context": match_ctx,
        });
        let exact = policy.exact_match(rule_name).map(|exact| {
            let failed = authority_facts["status"] == "failed"
                || (exact == ExactMatch::ToolCalls
                    && candidate_fact.is_some_and(|fact| fact.status == ActionStatus::Failed));
            (
                exact,
                candidate_fact
                    .and_then(|fact| fact.tool_calls.clone())
                    .unwrap_or(Value::Null),
                policy_outcome.clone(),
                failed,
            )
        });
        let match_fields = policy.active_context_fields(Decision::Match, rule_name);
        let need_overlap = match_fields.contains(&crate::control_plane::policy::ContextField::UnchangedOverlaps)
            || match_fields.contains(&crate::control_plane::policy::ContextField::ActionFreshness);
        let overlap_check = build_overlap_check_if(need_overlap, policy, tree, branch, parent, chance_id);
        let freshness = if overlap_check.is_some() { freshness_inputs } else { None };
        Ok(MatchWorkInput {
            matching: MatchInput {
                input: PolicyInput::new(Decision::Match, parent, rule_name, match_data),
                exact,
            },
            overlap_check,
            freshness,
        })
    }

    pub(super) fn perform_match(
        &self,
        policy: &CompiledPolicy,
        engine: &PolicyEngine,
        matching: MatchInput,
    ) -> Result<MatchOutcome, Box<dyn std::error::Error>> {
        let validation_started = Instant::now();
        let validated_at_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()
            .and_then(|duration| u64::try_from(duration.as_millis()).ok());
        let MatchInput { mut input, exact } = matching;
        let result = match exact {
            Some((exact, calls, authority_outcome, failed)) => {
                input.rule_name.get_or_insert_with(|| "exact".into());
                self.evaluate_with(&input, || {
                    Ok(exact.evaluate(
                        &input.data["proposal"]["payload"],
                        &calls,
                        &authority_outcome,
                        &input.data["evidence"],
                        &input.data["context"]["authority"]["tool_calls"],
                        failed,
                    ))
                })?
            }
            None => self.evaluate(engine, policy, &mut input)?,
        };
        if let Some(trace) = self.settlement_trace.borrow_mut().as_mut() {
            trace.stage("match", result.clone());
        }
        let verdict = result["verdict"]
            .as_str()
            .unwrap_or("incompatible")
            .to_owned();
        let reusable_tools = result
            .get("reusable_tools")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let salvageable_results = result
            .get("salvageable_results")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let details = result.get("details").cloned().unwrap_or(Value::Null);
        let audit = result["details"]["audit"].as_str().map(|finding| {
            json!({
                "finding": finding,
                "model": result["details"]["audit_model"],
                "prompt_chars": result["details"]["audit_prompt_chars"],
                "reply_chars": result["details"]["audit_reply_chars"],
            })
        });
        let validation_duration_ms = u64::try_from(validation_started.elapsed().as_millis()).ok();
        Ok(MatchOutcome {
            verdict,
            reusable_tools,
            salvageable_results,
            details,
            audit,
            policy_error: None,
            validated_at_ms,
            validation_duration_ms,
        })
    }

    pub(super) fn prepare_dispose(
        policy: &CompiledPolicy,
        tree: &SpeculativeTree,
        parent_or_chance_id: &str,
        entries: &[String],
        now_ms: u64,
        rule_only: bool,
    ) -> Result<CohortDisposeInput, Box<dyn std::error::Error>> {
        if entries.is_empty() {
            return Err("dispose cohort must contain at least one candidate".into());
        }
        let mut ordered_ids: Vec<String> = entries.to_vec();
        ordered_ids.sort_by_key(|bid| {
            let branch = tree.branches.get(bid);
            let rule_name = tree.branch_rule_name(bid);
            (policy.rule_order(rule_name), branch.map_or(u64::MAX, |b| b.generation))
        });

        let first_branch = tree.branch(&ordered_ids[0])?;
        let first_chance_id = first_branch.chance_id.as_deref().ok_or("candidate Chance ID is missing")?;
        let parent_branch_id = if tree.branches.contains_key(parent_or_chance_id) {
            parent_or_chance_id.to_owned()
        } else {
            tree.chance_parent(first_branch).ok_or("candidate parent is missing")?.to_owned()
        };
        let parent = Some(parent_branch_id.as_str());

        let global_dispose = !rule_only && policy.has_global_dispose();
        let mut union_fields = if global_dispose {
            policy.active_context_fields(Decision::Dispose, None)
        } else {
            std::collections::BTreeSet::new()
        };
        let workspace = tree.workspace();
        let mut all_meta = Vec::with_capacity(ordered_ids.len());
        let mut cohort_writes = Vec::with_capacity(ordered_ids.len());

        for cid_branch in &ordered_ids {
            let branch = tree.branch(cid_branch)?;
            if tree.chance_parent(branch) != parent {
                return Err("all candidates in a Dispose cohort must share parent_branch_id".into());
            }
            union_fields.extend(policy.active_context_fields(Decision::Dispose, tree.branch_rule_name(cid_branch)));
            let meta = result_metadata(branch, &workspace);
            let write_summary = branch.progress.write_summary().or_else(|| {
                let paths: std::collections::BTreeSet<String> = meta
                    .values()
                    .filter_map(|rm| rm.allowed_files.as_ref().ok())
                    .flatten()
                    .filter_map(|p| p.to_str().map(str::to_owned))
                    .collect();
                (!paths.is_empty()).then_some((paths, false))
            });
            if let Some((paths, truncated)) = write_summary {
                cohort_writes.push((cid_branch.as_str(), paths, truncated));
            }
            all_meta.push(meta);
        }

        let want_writes = union_fields.contains(&crate::control_plane::policy::ContextField::ActionWrites);
        let want_reads = union_fields.contains(&crate::control_plane::policy::ContextField::ActionReads);
        let want_overlaps = union_fields.contains(&crate::control_plane::policy::ContextField::UnchangedOverlaps);
        let want_freshness = union_fields.contains(&crate::control_plane::policy::ContextField::ActionFreshness);

        let mut candidates_json = Vec::with_capacity(ordered_ids.len());
        let mut candidates_meta = Vec::with_capacity(ordered_ids.len());
        let mut overlap_checks = Vec::new();
        let mut freshness_checks = BTreeMap::new();
        let mut rule_group_indices: Vec<(Option<String>, Vec<usize>, String)> = Vec::new();

        for (idx, (candidate_id, mut results)) in ordered_ids.iter().zip(all_meta).enumerate() {
            let branch = tree.branch(candidate_id)?;
            let chance_id = branch.chance_id.as_deref().ok_or("candidate Chance ID is missing")?;
            let chance = tree.chances.get(chance_id).ok_or("candidate Chance is missing")?;
            let rule_name = tree.branch_rule_name(candidate_id);
            let proposal = tree.branch_proposal(candidate_id).ok_or("candidate Proposal is missing")?;
            let cached = tree.cached_match(candidate_id).ok_or("candidate Match outcome is missing before Dispose")?;

            let (
                proposal_view,
                _,
                candidate_facts,
                full_acceptance_eligible,
                model_output_eligible,
                deferred_post,
                deferred_unsalvageable,
                deferred_model_safe,
            ) = build_candidate_facts_view(tree, branch, Some(chance_id), &chance.operation_id, proposal, &policy.ignore_globs);

            let mut match_json = json!({"verdict": cached.verdict});
            if !cached.reusable_tools.is_empty() {
                match_json["reusable_tools"] = json!(cached.reusable_tools);
            }
            if !cached.salvageable_results.is_empty() {
                match_json["salvageable_results"] = json!(cached.salvageable_results);
            }
            if !cached.details.is_null() {
                match_json["details"] = cached.details.clone();
            }

            let mut action_writer_conflicts: BTreeMap<String, Vec<String>> = BTreeMap::new();
            let no_tracked_writes = branch.progress.write_summary().is_none();
            for (writer_id, write_paths, writes_truncated) in &cohort_writes {
                if *writer_id == candidate_id.as_str() {
                    continue;
                }
                for action_id in branch.progress.actions_conflicting_with_writes(write_paths, *writes_truncated) {
                    action_writer_conflicts.entry(action_id).or_default().push((*writer_id).to_owned());
                }
                if no_tracked_writes {
                    for (aid, rm) in &results {
                        if let Ok(allowed) = &rm.allowed_files {
                            let paths: std::collections::BTreeSet<String> =
                                allowed.iter().filter_map(|p| p.to_str().map(str::to_owned)).collect();
                            if (*writes_truncated && !paths.is_empty()) || conflict::paths_overlap(&paths, write_paths) {
                                let list = action_writer_conflicts.entry(aid.clone()).or_default();
                                if !list.iter().any(|w| w == *writer_id) {
                                    list.push((*writer_id).to_owned());
                                }
                            }
                        }
                    }
                }
            }

            let mut entry = json!({
                "branch_id": candidate_id,
                "chance_id": chance_id,
                "rule_name": rule_name,
                "operation_id": chance.operation_id,
                "proposal": proposal_view,
                "match": match_json,
                "is_finished": tree.is_candidate_finished(branch),
                "yielded": branch.yielded,
                "candidate": candidate_facts,
                "candidate_results": super::context::extract_candidate_results(tree, candidate_id),
                "usage": branch.usage_totals,
                "action_writer_conflicts": action_writer_conflicts,
            });
            if want_writes {
                entry["action_writes"] = branch.progress.action_io_json(true, None);
            }
            if want_reads {
                entry["action_reads"] = branch.progress.action_io_json(false, None);
            }
            let freshness_inputs = want_freshness.then(|| {
                let inputs = build_freshness_inputs(
                    branch,
                    entry["candidate_results"].as_array().map(Vec::as_slice).unwrap_or(&[]),
                    super::context::extract_authority_write_summary(tree, Some(chance_id), parent, Some(candidate_id)),
                );
                entry["action_freshness"] = compute_action_freshness(&inputs, &[], &[], &policy.ignore_globs);
                inputs
            });
            if want_overlaps {
                entry["unchanged_overlaps"] = json!({"files": [], "dirs": []});
            }
            let mut rule_fields = policy.active_context_fields(Decision::Dispose, rule_name);
            if global_dispose {
                rule_fields.extend(policy.active_context_fields(Decision::Dispose, None));
            }
            let need_overlap = rule_fields.contains(&crate::control_plane::policy::ContextField::UnchangedOverlaps)
                || rule_fields.contains(&crate::control_plane::policy::ContextField::ActionFreshness);
            if let Some(check) = build_overlap_check_if(need_overlap, policy, tree, branch, parent, Some(chance_id)) {
                overlap_checks.push((idx, check));
                if let Some(inputs) = freshness_inputs {
                    freshness_checks.insert(idx, inputs);
                }
            }
            if let Some((w_post, complete_post)) = deferred_post {
                entry["deferred_fork_post_writes"] = json!({
                    "paths": w_post,
                    "complete": complete_post,
                    "empty": w_post.is_empty(),
                    "promote_eligible": tree.can_promote_after_fork(branch),
                });
                if let Some(unsalvageable) = deferred_unsalvageable {
                    entry["deferred_unsalvageable_actions"] = json!(unsalvageable);
                }
                entry["deferred_model_output_safe"] = json!(deferred_model_safe);
            }
            candidates_json.push(entry);

            if let Some((_, indices, _)) = rule_group_indices.iter_mut().find(|(r, _, _)| r.as_deref() == rule_name) {
                indices.push(idx);
            } else {
                rule_group_indices.push((rule_name.map(str::to_owned), vec![idx], chance_id.to_owned()));
            }

            results.retain(|id, _| !branch.reused_source_actions.contains(id));
            let tool_reuse = tree.tool_reuse_boundary(branch).map(|(id, calls)| {
                let (mut targets, mut repeated) = (HashSet::new(), HashSet::new());
                for target in calls.iter().filter_map(|call| call["id"].as_str()) {
                    if !targets.insert(target) {
                        repeated.insert(target);
                    }
                }
                let mut sibling_sources = BTreeMap::<String, HashSet<String>>::new();
                for (source, fact) in tree.sibling_tool_sources(branch) {
                    sibling_sources.entry(source.to_owned()).or_default().insert(fact.action_id.clone());
                }
                if parent == tree.authority_branch_id.as_deref() {
                    for tool in &tree.session_reusable_tools {
                        sibling_sources.entry(tool.branch_id.clone()).or_default().insert(tool.action_id.clone());
                    }
                }
                let (targets, claimed_targets) = targets.difference(&repeated)
                    .map(|target| (*target).to_owned())
                    .partition(|target| parent.is_some_and(|p| tree.tool_reuse_target_available(p, id, target)));
                ToolReuseBoundary {
                    model_action_id: id.to_owned(),
                    targets,
                    claimed_targets,
                    sibling_sources,
                }
            });
            candidates_meta.push(CohortCandidateMeta {
                branch_id: candidate_id.clone(),
                chance_id: chance_id.to_owned(),
                rule_name: rule_name.map(str::to_owned),
                verdict: cached.verdict.clone(),
                match_policy_error: cached.policy_error.clone(),
                yielded: branch.yielded,
                promote_replace: branch.yielded || branch.reattached,
                yielded_action_ids: branch.yielded_action_ids.clone(),
                full_acceptance_eligible,
                action_writer_conflicts,
                results,
                tool_reuse,
                model_output_eligible,
            });
        }

        let build_dispose_ctx = |r_name: Option<&str>, cid: &str| -> Result<serde_json::Map<String, Value>, Box<dyn std::error::Error>> {
            let ch = tree.chances.get(cid).ok_or("candidate Chance is missing")?;
            Ok(ContextBuilder::build_at(&ContextScope {
                tree,
                policy,
                decision: Decision::Dispose,
                rule_name: r_name,
                branch_id: parent,
                parent_branch_id: parent,
                chance_id: Some(cid),
                operation_id: Some(ch.operation_id.as_str()),
                request: None,
                runtime_capabilities: None,
                authority_outcome: Some(ch.authority_outcome.as_ref().unwrap_or(&Value::Null)),
                candidate_id: None,
            }, now_ms))
        };

        let mut rule_groups = Vec::with_capacity(rule_group_indices.len());
        for (rule_name, indices, rep_chance_id) in rule_group_indices {
            let ctx = build_dispose_ctx(rule_name.as_deref(), &rep_chance_id)?;
            rule_groups.push((rule_name, indices, ctx));
        }
        let global_ctx = if global_dispose {
            Some(build_dispose_ctx(None, first_chance_id)?)
        } else {
            None
        };

        Ok(CohortDisposeInput {
            parent_branch_id,
            candidates_json,
            candidates: candidates_meta,
            rule_groups,
            global_ctx,
            overlap_checks,
            freshness_checks,
        })
    }

    pub(super) fn perform_cohort_dispose(
        &self,
        policy: &CompiledPolicy,
        engine: &PolicyEngine,
        input: CohortDisposeInput,
    ) -> Result<Vec<BranchDispositionOutcome>, Box<dyn std::error::Error>> {
        let CohortDisposeInput {
            parent_branch_id,
            candidates_json,
            candidates,
            rule_groups,
            global_ctx,
            ..
        } = input;
        let validation_started = Instant::now();
        let validated_at_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()
            .and_then(|d| u64::try_from(d.as_millis()).ok());

        // Stage 1: Evaluate rule.dispose per rule group (rule.match >= rule.dispose).
        let mut local_dispositions = serde_json::Map::new();
        for (rule_name, indices, rule_ctx) in rule_groups {
            let group_candidates: Vec<Value> = indices.iter().map(|&idx| candidates_json[idx].clone()).collect();
            let mut rule_input = PolicyInput::new(
                Decision::Dispose,
                Some(&parent_branch_id),
                rule_name.as_deref(),
                json!({"parent_branch_id": parent_branch_id, "candidates": group_candidates, "context": rule_ctx}),
            );
            let out = self.evaluate(engine, policy, &mut rule_input)
                .map_err(|e| format!("rule.dispose ({}): {e}", rule_name.as_deref().unwrap_or("default")))?;
            if let Some(trace) = self.settlement_trace.borrow_mut().as_mut() {
                trace.stage(format!("rule.dispose/{}", rule_name.as_deref().unwrap_or("default")), out.clone());
            }
            for (bid, val) in out.as_object().ok_or("rule dispose output must be a branch disposition map")? {
                local_dispositions.insert(bid.clone(), val.clone());
            }
        }

        // Stage 2: Optional top-level global dispose (rule.dispose >= global.dispose).
        let raw_dispositions = if let Some(g_ctx) = global_ctx {
            let mut global_candidates = candidates_json;
            for entry in &mut global_candidates {
                let bid = entry["branch_id"].as_str().ok_or("dispose candidate missing branch_id")?;
                entry["local_disposition"] = local_dispositions
                    .get(bid)
                    .ok_or_else(|| format!("rule dispose output missing candidate {bid}"))?
                    .clone();
            }
            let mut global_input = PolicyInput::new(
                Decision::Dispose,
                Some(&parent_branch_id),
                None,
                json!({"parent_branch_id": parent_branch_id, "candidates": global_candidates, "context": g_ctx}),
            );
            let out = self.evaluate(engine, policy, &mut global_input)
                .map_err(|e| format!("global_dispose: {e}"))?;
            if let Some(trace) = self.settlement_trace.borrow_mut().as_mut() {
                trace.stage("global_dispose", out.clone());
            }
            out.as_object()
                .ok_or("global dispose output must be a branch disposition map")?
                .clone()
        } else {
            local_dispositions
        };

        let validation_duration_ms = u64::try_from(validation_started.elapsed().as_millis()).ok();

        let mut resolved = Vec::with_capacity(candidates.len());
        let mut explicit_result_ids = Vec::with_capacity(candidates.len());
        for meta in &candidates {
            let action = raw_dispositions
                .get(&meta.branch_id)
                .ok_or_else(|| format!("dispose output missing candidate {}", meta.branch_id))?;
            explicit_result_ids.push(
                action["results"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|r| r["id"].as_str().map(str::to_owned))
                    .collect::<std::collections::BTreeSet<_>>(),
            );
            let premise_ok = meta.verdict == "compatible";
            let intent = match action["intent"].as_str() {
                Some("Promote") if premise_ok && meta.full_acceptance_eligible => DispositionIntent::Promote {
                    notification: action["notification"].as_str().map(str::to_owned),
                },
                Some("Promote") => DispositionIntent::Discard { notification: None },
                Some(intent @ ("Salvage" | "Yield")) => {
                    let is_salvage = intent == "Salvage";
                    let part = resolve_partial_acceptance(
                        &meta.results,
                        &meta.branch_id,
                        action,
                        premise_ok && is_salvage,
                        meta.tool_reuse.as_ref(),
                        is_salvage && meta.model_output_eligible,
                    )?;
                    match part {
                        None => DispositionIntent::Discard { notification: None },
                        Some(part) if is_salvage => DispositionIntent::Salvage(part),
                        Some(part) => DispositionIntent::Yield(part, crate::control_plane::speculative_tree::YieldOptions {
                            model: action["model"].as_str().map(str::to_owned),
                            thinking: action["thinking"].as_str().map(str::to_owned),
                            candidate_guidance: action["candidate_guidance"].as_str().map(str::to_owned),
                            survive_promotion: action["survive_promotion"].as_bool().unwrap_or(false),
                            authority_results: action["authority_results"].as_array().into_iter().flatten().filter_map(|result| {
                                Some(NotifiedResult {
                                    id: result["id"].as_str()?.to_owned(),
                                    files: Vec::new(),
                                    notification: result["notification"].as_str()?.to_owned(),
                                    include_assistant_text: result["include_assistant_text"].as_bool().unwrap_or(false),
                                    include_thinking: result["include_thinking"].as_bool().unwrap_or(false),
                                })
                            }).collect(),
                            candidate_policy_state: action["candidate_policy_state"].as_object().cloned().unwrap_or_default(),
                        }),
                    }
                }
                Some("Discard") => DispositionIntent::Discard { notification: action["notification"].as_str().map(str::to_owned) },
                _ => DispositionIntent::Wait,
            };
            resolved.push(intent);
        }

        if let Some(trace) = self.settlement_trace.borrow_mut().as_mut() {
            trace.pre_pruning = resolved.iter().map(|intent| json!(intent)).collect();
        }
        // Stage 3: Unified priority-ordered mechanical physical pruning across the parent cohort.
        let priority_tier = |intent: &DispositionIntent| -> u8 {
            match intent {
                DispositionIntent::Promote { .. } => 0,
                DispositionIntent::Salvage(p) if p.model_output.is_some() => 1,
                DispositionIntent::Salvage(p) | DispositionIntent::Yield(p, _)
                    if p.reuse.is_some() || p.results.iter().any(|r| !r.files.is_empty()) => 2,
                DispositionIntent::Salvage(_) | DispositionIntent::Yield(..) => 3,
                DispositionIntent::Wait => 4,
                DispositionIntent::Discard { .. } => 5,
            }
        };
        let mut order: Vec<usize> = (0..resolved.len()).collect();
        order.sort_by_key(|&idx| (priority_tier(&resolved[idx]), idx));
        let mut promote_winner: Option<String> = None;
        let mut promote_replace = false;
        let mut model_output_winner_chance: Option<String> = None;
        let mut writer_branch: Option<String> = None;
        let mut accepted_actions: Vec<(usize, String)> = Vec::new();
        let mut claimed_reuse_targets = std::collections::BTreeSet::new();

        for idx in order {
            let current = std::mem::replace(&mut resolved[idx], DispositionIntent::Discard { notification: None });
            resolved[idx] = match current {
                DispositionIntent::Promote { notification } if promote_winner.is_none() => {
                    let wid = candidates[idx].branch_id.clone();
                    promote_winner = Some(wid.clone());
                    promote_replace = candidates[idx].promote_replace;
                    writer_branch = Some(wid);
                    DispositionIntent::Promote { notification }
                }
                DispositionIntent::Yield(_, mut options)
                    if promote_winner.is_some() && !promote_replace && options.survive_promotion =>
                {
                    options.authority_results.clear();
                    DispositionIntent::Yield(PartialDisposition::default(), options)
                }
                DispositionIntent::Salvage(mut part) | DispositionIntent::Yield(mut part, _)
                    if promote_winner.is_some() =>
                {
                    let wid = promote_winner.as_deref().unwrap();
                    part.model_output = None;
                    part.reuse = None;
                    part.results.retain(|r| {
                        explicit_result_ids[idx].contains(&r.id)
                            && r.files.is_empty()
                            && !candidates[idx].conflicts_with(&r.id, wid)
                    });
                    if part.results.is_empty() { DispositionIntent::Discard { notification: None } } else { DispositionIntent::Salvage(part) }
                }
                DispositionIntent::Salvage(mut part) => {
                    if part.model_output.is_some() && model_output_winner_chance.is_none() {
                        model_output_winner_chance = Some(candidates[idx].chance_id.clone());
                    } else {
                        part.model_output = None;
                    }
                    prune_partial_for_cohort(
                        idx, &mut part, &candidates, &explicit_result_ids[idx],
                        &mut writer_branch, &mut accepted_actions, &mut claimed_reuse_targets,
                    );
                    if part.results.is_empty() && part.reuse.is_none() && part.model_output.is_none() {
                        DispositionIntent::Discard { notification: None }
                    } else {
                        DispositionIntent::Salvage(part)
                    }
                }
                DispositionIntent::Yield(mut part, options) => {
                    let proposed_reuse = part.reuse.is_some();
                    prune_partial_for_cohort(
                        idx, &mut part, &candidates, &explicit_result_ids[idx],
                        &mut writer_branch, &mut accepted_actions, &mut claimed_reuse_targets,
                    );
                    if proposed_reuse && part.reuse.is_none() && part.results.is_empty() && options == Default::default() {
                        DispositionIntent::Discard { notification: None }
                    } else {
                        DispositionIntent::Yield(part, options)
                    }
                }
                DispositionIntent::Wait
                    if promote_winner.is_none()
                        && model_output_winner_chance.as_deref() != Some(candidates[idx].chance_id.as_str()) =>
                {
                    DispositionIntent::Wait
                }
                DispositionIntent::Discard { notification } => DispositionIntent::Discard { notification },
                _ => DispositionIntent::Discard { notification: None },
            };
        }

        if let Some(trace) = self.settlement_trace.borrow_mut().as_mut() {
            trace.stage("physical_pruning", json!(candidates.iter().zip(&resolved).map(|(meta, intent)|
                (&meta.branch_id, intent)).collect::<Vec<_>>()));
        }
        let has_promote = promote_winner.is_some();
        let outcomes: Vec<_> = candidates
            .into_iter()
            .zip(resolved)
            .map(|(meta, mut intent)| {
                if has_promote && let DispositionIntent::Salvage(part) = &mut intent {
                    part.results.retain(|r| !meta.yielded_action_ids.contains(&r.id));
                    if part.results.is_empty() {
                        intent = DispositionIntent::Discard { notification: None };
                    }
                }
                let builtin_dispose = if policy.has_global_dispose() {
                    policy.builtin_dispose(None)
                } else {
                    policy.builtin_dispose(meta.rule_name.as_deref())
                };
                let premise_ok = meta.verdict == "compatible";
                let full = matches!(intent, DispositionIntent::Promote { .. });
                let partial = matches!(intent, DispositionIntent::Salvage(_) | DispositionIntent::Yield(..));
                let accepted = premise_ok && (full || (!has_promote && matches!(intent, DispositionIntent::Salvage(_))));
                let verdict = if matches!(intent, DispositionIntent::Wait) {
                    ValidationVerdict::Wait
                } else if matches!(intent, DispositionIntent::Discard { .. }) && builtin_dispose && meta.yielded {
                    ValidationVerdict::Discard
                } else {
                    meta.verdict.as_str().into()
                };
                BranchDispositionOutcome {
                    branch_id: meta.branch_id,
                    outcome: ValidationOutcome {
                        compatible: accepted && (full || partial),
                        verdict,
                        validated_at_ms,
                        validation_duration_ms,
                        intent,
                        audit: None,
                        policy_error: meta.match_policy_error,
                    },
                }
            })
            .collect();
        if let Some(trace) = self.settlement_trace.borrow_mut().as_mut() {
            trace.stage("final_disposition", json!(outcomes.iter().map(|entry| json!({
                "branch_id": entry.branch_id, "compatible": entry.outcome.compatible,
                "verdict": entry.outcome.verdict, "policy_error": entry.outcome.policy_error,
                "intent": entry.outcome.intent,
            })).collect::<Vec<_>>()));
        }
        Ok(outcomes)
    }
}

fn completed_rounds(tree: &SpeculativeTree, branch: &str) -> usize {
    let Some(facts) = tree.branches.get(branch).map(|branch| &branch.action_facts) else {
        return 0;
    };
    let active = tree
        .branches
        .get(branch)
        .map(|branch| &branch.active_actions);
    let active_tools = active.is_some_and(|actions| {
        actions
            .values()
            .any(|action| action.action_kind == ActionKind::ToolExecution)
    });
    let mut models: Vec<_> = facts
        .values()
        .filter(|fact| fact.action_kind == ActionKind::ModelInference)
        .collect();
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

pub(super) fn candidate_results(
    tree: &SpeculativeTree,
    candidate_id: &str,
) -> Vec<Value> {
    let mut completed: Vec<_> = tree
        .branches
        .get(candidate_id)
        .map(|branch| &branch.action_facts)
        .into_iter()
        .flat_map(|facts| facts.values())
        .filter(|fact| {
            (matches!(fact.status, ActionStatus::Succeeded | ActionStatus::Failed)
                || fact.action_kind == ActionKind::ModelInference && fact.usage.is_some())
                && matches!(fact.action_kind, ActionKind::ToolExecution | ActionKind::ModelInference)
        })
        .collect();
    completed.sort_by(|a, b| (a.timestamp_ms, &a.action_id).cmp(&(b.timestamp_ms, &b.action_id)));
    completed
        .into_iter()
        .map(|fact| {
            let result = fact.result.as_ref().unwrap_or(&Value::Null);
            let output_text = crate::control_plane::extract_output_text(
                result.get("content").unwrap_or(&result["payload"]),
            );
            let mut entry = json!({
                "action_id": fact.action_id,
                "timestamp_ms": fact.timestamp_ms,
                "action_kind": fact.action_kind,
                "started_at_ms": fact.started_at_ms,
                "usage": fact.usage,
                "status": fact.status,
                "exit_code": crate::control_plane::action_exit_code(result),
                "output_text": output_text,
                "result": fact.result,
                "evidence": fact.evidence.as_ref().map(compact_evidence),
            });
            for key in ["tool_name", "arguments", "details"] {
                if let Some(value) = fact.result.as_ref().and_then(|result| result.get(key)) {
                    entry[key] = value.clone();
                }
            }
            entry
        })
        .collect()
}

fn result_metadata(
    branch: &crate::control_plane::speculative_tree::BranchRecord,
    workspace: &std::path::Path,
) -> BTreeMap<String, ResultMetadata> {
    let to_path = |path: &str| workspace.join(path.strip_prefix("./").unwrap_or(path));
    branch
        .action_facts
        .iter()
        .map(|(id, fact)| {
            let (default_files, allowed_files) = match fact.result.as_ref() {
                None => (Err("missing tool result"), Err("missing tool result")),
                Some(result) => match branch.progress.action_write_selection(id) {
                    Some(Ok((published, all))) => (
                        Ok(published.iter().map(|p| to_path(p)).collect()),
                        Ok(all.iter().map(|p| to_path(p)).collect()),
                    ),
                    Some(Err(reason)) => (Err(reason), Err(reason)),
                    None => match result["tool_name"].as_str() {
                        Some("edit" | "write") => match result["arguments"]["path"].as_str() {
                            Some(path) => {
                                let joined = to_path(path);
                                (
                                    Ok(vec![joined.clone()]),
                                    Ok(std::collections::BTreeSet::from([joined])),
                                )
                            }
                            None => (Err("missing result file"), Err("missing result file")),
                        },
                        Some("read") => (Ok(Vec::new()), Ok(std::collections::BTreeSet::new())),
                        _ => (
                            Err("cannot determine the file dependencies of the selected result"),
                            Err("cannot determine the file dependencies of the selected result"),
                        ),
                    },
                },
            };
            (
                id.clone(),
                ResultMetadata {
                    kind: fact.action_kind,
                    status: fact.status,
                    has_result: fact.result.is_some(),
                    default_files,
                    allowed_files,
                },
            )
        })
        .collect()
}

#[derive(Deserialize)]
struct PolicyPartialSelection {
    #[serde(default)]
    results: Vec<PolicyPartResult>,
    reuse_tool_result: Option<Vec<ToolReuse>>,
    model_output: Option<Value>,
}

#[derive(Deserialize)]
struct PolicyPartResult {
    id: String,
    files: Option<Vec<String>>,
    notification: String,
    #[serde(default)]
    include_assistant_text: bool,
    #[serde(default)]
    include_thinking: bool,
}

fn resolve_partial_acceptance(
    facts: &BTreeMap<String, ResultMetadata>,
    candidate: &str,
    action: &Value,
    accepted: bool,
    tool_reuse: Option<&ToolReuseBoundary>,
    model_output_eligible: bool,
) -> Result<Option<PartialDisposition>, Box<dyn std::error::Error>> {
    let PolicyPartialSelection { results, reuse_tool_result, model_output } = PolicyPartialSelection::deserialize(action)?;
    if model_output.is_some() && (!model_output_eligible || reuse_tool_result.is_some()) {
        return Err("invalid model output handoff at the current Authority boundary".into());
    }
    let mut results = results.into_iter().map(|PolicyPartResult { id, files, notification, include_assistant_text, include_thinking }| {
        let notification_only = files.as_ref().is_some_and(Vec::is_empty);
        if notification_only && !notification.trim().is_empty() && !facts.contains_key(&id)
            && id.split_once(':').is_some_and(|(namespace, source)| {
                !namespace.trim().is_empty() && facts.get(source).is_some_and(|fact| {
                    matches!(fact.kind, ActionKind::ModelInference | ActionKind::ToolExecution)
                        && matches!(fact.status, ActionStatus::Succeeded | ActionStatus::Failed)
                })
            })
        {
            return Ok(NotifiedResult { id, files: Vec::new(), notification, include_assistant_text, include_thinking });
        }
        let fact = facts.get(&id).filter(|fact| match fact.kind {
            ActionKind::ModelInference => notification_only && fact.status == ActionStatus::Succeeded,
            ActionKind::ToolExecution => fact.status == ActionStatus::Succeeded
                || (!accepted || reuse_tool_result.is_some())
                    && fact.status == ActionStatus::Failed && notification_only,
            _ => false,
        }).ok_or("partial disposition references an ineligible action result")?;
        let files = match files {
            Some(files) if files.is_empty() => files,
            Some(files) => {
                let allowed = fact.allowed_files.as_ref().map_err(|reason| *reason)?;
                let mut seen = HashSet::with_capacity(files.len());
                if fact.kind != ActionKind::ToolExecution
                    || !files.iter().all(|file| {
                        seen.insert(file.as_str()) && allowed.contains(std::path::Path::new(file))
                    })
                {
                    return Err("partial disposition file selection does not match the action");
                }
                files
            }
            None => fact.default_files.as_ref().map_err(|reason| *reason)?.iter().map(|path| {
                path.to_str().map(str::to_owned).ok_or("result file is not valid UTF-8")
            }).collect::<Result<_, _>>()?,
        };
        Ok::<_, &str>(NotifiedResult { id, files, notification, include_assistant_text, include_thinking })
    }).collect::<Result<Vec<_>, _>>()?;
    let mut lost_claim = false;
    let mut retained = Vec::new();
    if let Some(mappings) = reuse_tool_result {
        let Some(ToolReuseBoundary { model_action_id, targets, claimed_targets, sibling_sources }) = tool_reuse else {
            return Err("invalid tool reuse at the current Authority boundary".into());
        };
        for mut mapping in mappings {
            let claimed = claimed_targets.contains(&mapping.target_action_id);
            if !(claimed || targets.contains(&mapping.target_action_id)) || !mapping.valid_sources(candidate) {
                return Err("invalid tool reuse at the current Authority boundary".into());
            }
            for (branch, action) in mapping.source_ids(candidate) {
                if branch != candidate {
                    if !sibling_sources.get(branch).is_some_and(|sources| sources.contains(action)) {
                        return Err("invalid sibling tool reuse source".into());
                    }
                    continue;
                }
                if !facts.get(action).is_some_and(|fact| {
                    fact.kind == ActionKind::ToolExecution
                        && matches!(fact.status, ActionStatus::Succeeded | ActionStatus::Failed)
                        && fact.has_result
                }) {
                    return Err("invalid tool reuse at the current Authority boundary".into());
                }
                if !claimed && !results.iter().any(|result| result.id == action) {
                    // The synthetic result carries output, not filesystem changes.
                    results.push(NotifiedResult {
                        id: action.to_owned(), files: Vec::new(),
                        notification: "Matching tool result transferred.".into(),
                        include_assistant_text: false, include_thinking: false,
                    });
                }
            }
            if claimed {
                lost_claim = true;
            } else {
                mapping.model_action_id = Some(model_action_id.clone());
                retained.push(mapping);
            }
        }
    }
    if lost_claim && retained.is_empty() && results.is_empty() {
        return Ok(None);
    }
    let reuse = (!retained.is_empty()).then_some(retained);
    Ok(Some(PartialDisposition { results, reuse, model_output }))
}

pub(super) fn candidate_summary(tree: &SpeculativeTree, branch: &crate::control_plane::speculative_tree::BranchRecord) -> Value {
    let chance = branch.chance_id.as_ref().and_then(|id| tree.chances.get(id));
    let (status, blocked_reason) = branch.status.status_fields();
    json!({
        "branch_id": branch.branch_id,
        "chance_id": branch.chance_id,
        "status": status,
        "blocked_reason": blocked_reason,
        "speculation_kind": chance.and_then(|chance| chance.speculation_kind),
        "proposal_provenance": tree.branch_proposal(&branch.branch_id).and_then(|proposal| proposal.provenance.as_ref()),
        "yielded": branch.yielded,
        "active_tools": active_tools(tree, Some(&branch.branch_id)),
        "assumption_depth": branch.assumption_set.len(),
        "usage": branch.usage_totals,
    })
}

pub(super) fn dispose_authority_history(tree: &SpeculativeTree, parent: &str, max_entries: usize) -> (Vec<Value>, Vec<Value>) {
    let mut history = branch_history(tree, parent, "", max_entries);
    let mut observations = candidate_results(tree, parent);
    let observed_ids: HashSet<_> = observations.iter()
        .filter_map(|entry| entry["action_id"].as_str())
        .collect();
    history.retain(|entry| {
        entry["action_id"]
            .as_str()
            .is_none_or(|id| !observed_ids.contains(id))
    });
    observations.extend(
        tree.branches
            .get(parent)
            .map(|branch| &branch.yielded_results)
            .into_iter()
            .flatten()
            .cloned(),
    );
    (history, observations)
}

pub(super) fn branch_history(tree: &SpeculativeTree, branch: &str, operation: &str, max_entries: usize) -> Vec<Value> {
    let transcript = tree.recent_transcript(branch, max_entries).map(|entry| {
        let text = content(&entry["content"]);
        (
            entry["timestamp"].as_u64().unwrap_or(0),
            json!({"role": entry["role"].as_str().map(summary), "custom_type": entry["customType"].as_str().map(summary),
                "output_text": text, "content": text}),
        )
    });
    let actions = recent_completed_actions(tree, branch, operation, max_entries);
    let mut history: Vec<_> = transcript.chain(actions.into_iter().rev().map(|entry| (entry["timestamp_ms"].as_u64().unwrap_or(0), entry))).collect();
    history.sort_by_key(|(timestamp, _)| std::cmp::Reverse(*timestamp));
    history.truncate(max_entries);
    history.into_iter().rev().map(|(timestamp, mut entry)| {
        entry["timestamp_ms"] = json!(timestamp);
        entry
    }).collect()
}

pub(super) fn summary(text: &str) -> &str {
    &text[..text.floor_char_boundary(1024)]
}

pub(super) fn content_with_truncated(value: &Value) -> (String, bool) {
    crate::control_plane::extract_output_text_with_truncated(value)
}

fn content(value: &Value) -> String {
    crate::control_plane::extract_output_text(value)
}

pub(super) fn recent_completed_actions(
    tree: &SpeculativeTree,
    branch: &str,
    operation: &str,
    max_entries: usize,
) -> Vec<Value> {
    let mut facts: Vec<_> = tree
        .branches
        .get(branch)
        .map(|branch| &branch.action_facts)
        .into_iter()
        .flat_map(|facts| facts.values())
        .filter(|fact| fact.action_id != operation && (matches!(fact.status, ActionStatus::Succeeded | ActionStatus::Failed)
            || fact.action_kind == ActionKind::ModelInference && fact.usage.is_some()))
        .collect();
    facts.sort_by_key(|fact| std::cmp::Reverse((fact.timestamp_ms, &fact.action_id)));
    facts.truncate(max_entries);
    facts.into_iter().rev().map(|fact| {
        let result = fact.result.as_ref().unwrap_or(&Value::Null);
        json!({"action_id": summary(&fact.action_id), "kind": fact.action_kind,
            "timestamp_ms": fact.timestamp_ms, "started_at_ms": fact.started_at_ms, "status": fact.status,
            "usage": fact.usage,
            "tool_name": result["tool_name"].as_str().map(summary),
            "arguments": result.get("arguments"), "is_error": result.get("is_error"),
            "exit_code": crate::control_plane::action_exit_code(result),
            "output_text": crate::control_plane::extract_output_text(result.get("content").unwrap_or(&result["payload"])),
            "content": crate::control_plane::extract_output_text(result.get("content").unwrap_or(&result["payload"]))})
    }).collect()
}

pub(super) fn active_tools(tree: &SpeculativeTree, branch: Option<&str>) -> Vec<Value> {
    branch.and_then(|id| tree.branches.get(id).map(|branch| &branch.active_actions)).into_iter().flat_map(|actions| actions.iter())
        .filter(|(_, action)| action.action_kind == ActionKind::ToolExecution && action.arguments.is_some())
        .map(|(id, action)| json!({"action_id": id, "tool_name": action.name, "arguments": action.arguments, "started_at_ms": action.started_at_ms})).collect()
}

pub(super) fn session_tool_facts(tree: &SpeculativeTree) -> Value {
    Value::Array(tree.session_reusable_tools.iter().map(|tool| {
        json!({"branch_id": tool.branch_id, "action_id": tool.action_id,
            "tool_name": tool.tool_name, "arguments": tool.arguments, "started_at_ms": tool.started_at_ms,
            "status": if tool.is_error { ActionStatus::Failed } else { ActionStatus::Succeeded },
            "exit_code": tool.exit_code, "is_error": tool.is_error,
            "output_text": tool.output_text,
            "result": {"exit_code": tool.exit_code, "source_truncated": tool.source_truncated,
                "preview_truncated": tool.preview_truncated, "truncated": tool.truncated},
            "action_reads": tool.action_reads})
    }).collect())
}

fn match_facts(
    tree: &SpeculativeTree,
    branch_id: Option<&str>,
    operation_id: &str,
    result: Option<&Value>,
    fact: Option<&crate::control_plane::speculative_tree::ActionFinishedFact>,
) -> Value {
    let branch = branch_id.and_then(|id| tree.branches.get(id));
    let usage = branch_id.and_then(|id| tree.branches.get(id).map(|branch| &branch.model_usage));
    let fact = fact.or_else(|| {
        branch_id
            .and_then(|id| tree.branches.get(id).map(|branch| &branch.action_facts))
            .and_then(|facts| facts.get(operation_id))
    });
    let fact_result = fact.and_then(|item| item.result.as_ref());
    let fact_evidence = fact.and_then(|item| item.evidence.as_ref());
    let selected_result = result
        .filter(|value| !value.is_null())
        .or(fact_result);
    // Keep candidate/branch evidence scoped to this branch's own action fact; never fall
    // back to chance.authority_evidence (which would leak authority.tool_calls into an
    // in-flight candidate before its own model_inference finishes).
    let selected_evidence = fact_evidence;
    let selected_tool_calls = fact
        .and_then(|item| item.tool_calls.as_ref())
        .or_else(|| selected_result.and_then(|item| item.get("tool_calls")))
        .or_else(|| selected_evidence.and_then(|item| item.get("tool_calls")));
    let selected_action_id = fact
        .map(|item| item.action_id.as_str())
        .unwrap_or(operation_id);
    let selected_model = selected_result.and_then(|item| item["model"].as_str()).or_else(|| usage.and_then(|items| {
        items.iter().find(|item| item.action_id.as_deref() == Some(selected_action_id))
            .or_else(|| items.last())
            .map(|item| item.model.as_str())
    }));
    let speculation_kind = branch_id
        .and_then(|id| tree.branches.get(id))
        .and_then(|branch| branch.chance_id.as_ref())
        .and_then(|id| tree.chances.get(id))
        .and_then(|chance| chance.speculation_kind);
    let branch_view = branch.map(|record| {
        let (status, blocked_reason) = record.status.status_fields();
        json!({
            "version": record.version,
            "prediction_version": record.prediction_version,
            "branch_id": record.branch_id,
            "environment_id": record.environment_id,
            "parent_branch_id": record.parent_branch_id,
            "role": record.role,
            "is_candidate": record.role == BranchRole::Candidate,
            "status": status,
            "blocked_reason": blocked_reason,
            "generation": record.generation,
            "execution_position": record.execution_position,
            "chance_id": record.chance_id,
            "proposal_id": record.proposal_id,
            "assumption_set": record.assumption_set,
            "assumption_depth": record.assumption_set.len(),
            "env_fork_started_at_ms": record.env_fork_started_at_ms,
            "yielded_action_ids": record.yielded_action_ids,
            "yielded_files": record.yielded_files,
            "reused_source_actions": record.reused_source_actions,
            "yielded": record.yielded,
            "reattached": record.reattached,
            "policy_state": record.policy_state,
            "preempted": record.preempted,
            "startup_deadline": record.startup_deadline,
            "cleanup_state": record.cleanup_state,
            "execution_state": record.execution_state,
            "usage_totals": record.usage_totals,
        })
    });
    let blocked_action = branch.and_then(|record| {
        let blocked = record.progress.blocked_action.as_ref()?;
        (record.status == BranchStatus::Blocked(blocked.reason)
            && record.progress.pending_hooks.contains(&blocked.action_id))
        .then(|| {
            json!({
                "action_id": blocked.action_id,
                "action_kind": blocked.action_kind,
                "tool_name": (blocked.action_kind == ActionKind::ToolExecution).then_some(blocked.name.as_str()),
                "name": blocked.name,
                "arguments": blocked.arguments,
                "reason": blocked.reason,
                "detail": blocked.detail,
            })
        })
    });
    json!({
        "branch": branch_view,
        "yielded": branch.is_some_and(|branch| branch.yielded),
        "yielded_action_ids": branch.map(|branch| &branch.yielded_action_ids),
        "reused_source_actions": branch.map(|branch| &branch.reused_source_actions),
        "active_tools": active_tools(tree, branch_id),
        "blocked_action": blocked_action,
        "action_id": selected_action_id,
        "action_kind": fact.map(|item| item.action_kind),
        "status": fact.map(|item| item.status),
        "speculation_kind": speculation_kind,
        "model": selected_model,
        "result": selected_result,
        "evidence": selected_evidence.map(compact_evidence),
        "usage": fact.and_then(|item| item.usage.as_ref()),
        "tool_calls": selected_tool_calls,
        "pairing": {"operation_id": operation_id, "action_id": selected_action_id, "branch_id": branch_id},
    })
}

fn compact_evidence(evidence: &Value) -> Value {
    let Some(obj) = evidence.as_object() else {
        return evidence.clone();
    };
    let mut compacted = serde_json::Map::with_capacity(obj.len());
    for (k, v) in obj {
        if !matches!(
            k.as_str(),
            "action_reads" | "action_writes" | "action_writes_post_fork"
        ) {
            compacted.insert(k.clone(), v.clone());
        }
    }
    Value::Object(compacted)
}


fn parse_admit_result(result: &Value) -> (bool, Option<u64>) {
    if let Some(admitted) = result.as_bool() {
        return (admitted, None);
    }
    let admitted = result["admit"].as_bool().unwrap_or(false);
    let recheck_after_ms = result.get("recheck_after_ms").and_then(Value::as_u64);
    (admitted, recheck_after_ms)
}

fn prune_partial_for_cohort(
    idx: usize,
    part: &mut PartialDisposition,
    candidates: &[CohortCandidateMeta],
    explicit_ids: &std::collections::BTreeSet<String>,
    writer_branch: &mut Option<String>,
    accepted_actions: &mut Vec<(usize, String)>,
    claimed_reuse_targets: &mut std::collections::BTreeSet<String>,
) {
    let branch_id = candidates[idx].branch_id.as_str();
    let wants_write = part.results.iter().any(|r| !r.files.is_empty());
    let can_write = if wants_write {
        let allowed = match writer_branch.as_deref() {
            Some(existing) => existing == branch_id,
            None => !accepted_actions
                .iter()
                .any(|(prev_idx, prev_aid)| candidates[*prev_idx].conflicts_with(prev_aid, branch_id)),
        };
        if allowed {
            *writer_branch = Some(branch_id.to_owned());
        }
        allowed
    } else {
        writer_branch.as_deref() == Some(branch_id)
    };

    let mut stripped_reuse_sources = std::collections::BTreeSet::new();
    if let Some(mut reuses) = part.reuse.take() {
        reuses.retain(|m| {
            let source_writes_files = m.source_ids(branch_id).any(|(source, action)| {
                source == branch_id && part.results.iter().any(|r| r.id == action && !r.files.is_empty())
            });
            let conflicts_writer = writer_branch.as_deref().is_some_and(|writer| {
                m.source_ids(branch_id).any(|(source, action)| source != writer
                    && candidates.iter().find(|meta| meta.branch_id == source)
                        .is_some_and(|meta| meta.conflicts_with(action, writer)))
            });
            let keep = !(source_writes_files && !can_write)
                && !conflicts_writer
                && claimed_reuse_targets.insert(m.target_action_id.clone());
            if !keep {
                stripped_reuse_sources.extend(m.source_ids(branch_id)
                    .filter(|(source, _)| *source == branch_id).map(|(_, action)| action.to_owned()));
            }
            keep
        });
        if !reuses.is_empty() {
            part.reuse = Some(reuses);
        }
    }

    part.results.retain(|r| {
        let retained_source = part.reuse.iter().flatten().any(|m| m.source_ids(branch_id)
            .any(|(source, action)| source == branch_id && action == r.id));
        let auto_only_for_stripped_reuse = stripped_reuse_sources.contains(&r.id)
            && !explicit_ids.contains(&r.id) && !retained_source;
        let conflicts_writer = writer_branch
            .as_deref()
            .is_some_and(|w| w != branch_id && candidates[idx].conflicts_with(&r.id, w));
        !auto_only_for_stripped_reuse && (r.files.is_empty() || can_write) && !conflicts_writer
    });

    for r in &part.results {
        accepted_actions.push((idx, r.id.clone()));
    }
    if let Some(reuses) = &part.reuse {
        for m in reuses {
            for (source, action) in m.source_ids(branch_id) {
                if let Some(source_idx) = candidates.iter().position(|meta| meta.branch_id == source) {
                    accepted_actions.push((source_idx, action.to_owned()));
                }
            }
        }
    }
}

fn build_candidate_facts_view<'a>(
    tree: &'a SpeculativeTree,
    branch: &'a crate::control_plane::speculative_tree::BranchRecord,
    chance_id: Option<&str>,
    operation_id: &str,
    proposal: &ProposalRecord,
    ignore_globs: &[String],
) -> (
    Value,
    Option<&'a crate::control_plane::speculative_tree::ActionFinishedFact>,
    Value,
    bool,
    bool,
    Option<(std::collections::BTreeSet<String>, bool)>,
    Option<std::collections::BTreeSet<String>>,
    bool,
) {
    let proposal_view = json!({
        "id": proposal.proposal_id,
        "payload": proposal.payload,
        "provenance": proposal.provenance,
        "model_options": proposal.model_options,
        "base_chance_id": proposal.base_chance_id,
    });
    let candidate_fact = proposal
        .payload
        .is_none()
        .then(|| tree.candidate_model_fact(&branch.branch_id))
        .flatten();
    let mut candidate_facts = match_facts(
        tree,
        Some(&branch.branch_id),
        operation_id,
        proposal.payload.as_ref(),
        candidate_fact,
    );
    let deferred_post = chance_id.and_then(|cid| tree.deferred_fork_post_writes(cid, ignore_globs));
    let (mut deferred_model_safe, mut deferred_unsalvageable) = (true, None);
    if let Some((ref w_post, complete_post)) = deferred_post {
        let (unsalvageable, model_safe) = branch.progress.deferred_reuse(w_post, complete_post);
        deferred_model_safe = model_safe && branch.active_actions.is_empty();
        deferred_unsalvageable = Some(unsalvageable);
    }
    let full_eligible = !branch.preempted && tree.transfer_target(branch, false).is_some();
    let model_eligible = tree.model_output_boundary(branch).is_some() && deferred_model_safe && !branch.preempted;
    candidate_facts["full_acceptance_eligible"] = json!(full_eligible);
    candidate_facts["model_output_eligible"] = json!(model_eligible);
    candidate_facts["reattached"] = json!(branch.reattached);
    candidate_facts["tool_reuse_eligible"] = json!(tree.tool_reuse_boundary(branch).is_some());
    candidate_facts["round_boundary"] = json!(branch.yield_boundary_results.is_some());
    (
        proposal_view,
        candidate_fact,
        candidate_facts,
        full_eligible,
        model_eligible,
        deferred_post,
        deferred_unsalvageable,
        deferred_model_safe,
    )
}

fn apply_comparison(context: &mut Value, freshness: Option<FreshnessInputs>, paths: Option<PathComparison>, ignore_globs: &[String]) {
    let Some(paths) = paths else { return };
    if context.get("unchanged_overlaps").is_some() {
        context["unchanged_overlaps"] = json!({"files": paths.unchanged_files, "dirs": paths.unchanged_dirs});
    }
    if let Some(inputs) = freshness {
        context["action_freshness"] = compute_action_freshness(&inputs, &paths.unchanged_files, &paths.unchanged_dirs, ignore_globs);
    }
}

fn build_overlap_check_if(
    need_overlap: bool,
    policy: &CompiledPolicy,
    tree: &SpeculativeTree,
    branch: &crate::control_plane::speculative_tree::BranchRecord,
    parent: Option<&str>,
    chance_id: Option<&str>,
) -> Option<OverlapCheck> {
    if !need_overlap {
        return None;
    }
    let (read_paths, dir_listings) = branch.progress.action_reads()?;
    let target_env = parent
        .and_then(|id| tree.branches.get(id))
        .and_then(|b| b.environment_id.as_deref())?;
    let source_env = branch.environment_id.as_deref()?;
    let auth_writes = super::context::extract_authority_write_summary(
        tree,
        chance_id,
        parent,
        Some(branch.branch_id.as_str()),
    );
    let filtered_writes: std::collections::BTreeSet<String> = auth_writes
        .paths
        .into_iter()
        .filter(|p| !crate::control_plane::policy::path_matches_any_glob(p, &policy.ignore_globs))
        .collect();
    if !auth_writes.available || filtered_writes.is_empty() {
        return None;
    }
    let (files, dirs) = conflict::matching_overlaps(&read_paths, &dir_listings, &filtered_writes);
    if files.is_empty() && dirs.is_empty() {
        return None;
    }
    Some(OverlapCheck {
        target_environment_id: target_env.to_owned(),
        source_environment_id: source_env.to_owned(),
        files,
        dirs,
    })
}

fn build_freshness_inputs(
    branch: &crate::control_plane::speculative_tree::BranchRecord,
    candidate_results: &[Value],
    authority_writes: conflict::AuthorityWriteSummary,
) -> FreshnessInputs {
    let action_ids = candidate_results
        .iter()
        .filter_map(|item| item.get("action_id").and_then(Value::as_str).map(str::to_owned))
        .collect();
    FreshnessInputs {
        action_ids,
        action_reads: branch.progress.action_read_entries(),
        action_writes: branch.progress.action_write_entries(),
        authority_writes,
    }
}

fn policy_span_result(decision: Decision, value: &Value) -> Option<String> {
    if decision == Decision::Dispose {
        let dispositions = value.as_object()?;
        let intents: Vec<&str> = ["Promote", "Salvage", "Yield", "Wait", "Discard"]
            .into_iter()
            .filter(|&expected| {
                dispositions
                    .values()
                    .any(|entry| entry["intent"].as_str() == Some(expected))
            })
            .collect();
        return (!intents.is_empty()).then(|| intents.join(","));
    }
    let outcome = value["verdict"]
        .as_str()
        .or_else(|| value["mode"].as_str())
        .or_else(|| value.as_str());
    match outcome {
        Some(
            outcome @ ("compatible"
            | "incompatible"
            | "allow"
            | "block"
            | "deny"
            | "simulate"
            | "continue"
            | "stop"),
        ) => Some(outcome.to_owned()),
        _ => None,
    }
}

fn record_policy_outcome(
    span: &tracing::Span,
    timing: &mut Value,
    decision: Decision,
    value: &Value,
) {
    if let Some(allowed) = value.as_bool().or_else(|| value["admit"].as_bool()) {
        span.record("allowed", allowed);
        timing["allowed"] = json!(allowed);
    }
    let result_count = match value {
        Value::Array(items) => Some(items.len()),
        Value::Object(dispositions) if decision == Decision::Dispose => Some(dispositions.len()),
        _ => None,
    };
    if let Some(count) = result_count {
        span.record("result_count", count);
        timing["result_count"] = json!(count);
    }
    if let Some(outcome) = policy_span_result(decision, value) {
        span.record("result", outcome.as_str());
        timing["result"] = Value::String(outcome);
    }
    if let Some(reason) = value["reason"].as_str().filter(|reason| !reason.is_empty()) {
        timing["reason"] = json!(reason);
    }
}

#[cfg(test)]
mod partial_acceptance_tests {
    use super::*;

    fn resolve(
        id: &str,
        files: Option<Vec<&str>>,
        notification: &str,
        kind: ActionKind,
        status: ActionStatus,
    ) -> Result<PartialDisposition, Box<dyn std::error::Error>> {
        let facts = BTreeMap::from([(
            "completed".into(),
            ResultMetadata {
                kind,
                status,
                has_result: true,
                default_files: Ok(vec!["a.py".into()]),
                allowed_files: Ok(["a.py".into()].into()),
            },
        )]);
        let mut result = json!({"id": id, "notification": notification});
        if let Some(files) = files {
            result["files"] = json!(files);
        }
        Ok(resolve_partial_acceptance(&facts, "candidate", &json!({"results": [result]}), true, None, false)?
            .expect("no tool reuse claim"))
    }

    #[test]
    fn curated_notification_accepts_completed_model_and_tool_actions() {
        let id = "sandbox_trial:completed";
        for kind in [ActionKind::ModelInference, ActionKind::ToolExecution] {
            for status in [ActionStatus::Succeeded, ActionStatus::Failed] {
                let partial = resolve(id, Some(vec![]), "summary", kind, status).unwrap();
                assert_eq!(partial.results.len(), 1);
                assert_eq!(partial.results[0].id, id);
                assert!(partial.results[0].files.is_empty());
                assert_eq!(partial.results[0].notification, "summary");
            }
        }
    }

    #[test]
    fn output_only_tool_reuse_does_not_materialize_scratch_directories() {
        let scratch = "/var/tmp/ascout-live/work/output/tmp/pytest-of-nobody";
        let facts = BTreeMap::from([("source".into(), ResultMetadata {
            kind: ActionKind::ToolExecution,
            status: ActionStatus::Succeeded,
            has_result: true,
            default_files: Ok(vec![scratch.into()]),
            allowed_files: Ok([scratch.into()].into()),
        })]);
        let boundary = ToolReuseBoundary {
            model_action_id: "model".into(),
            targets: HashSet::from(["target".into()]),
            claimed_targets: HashSet::new(),
            sibling_sources: BTreeMap::new(),
        };
        for results in [json!([]), json!([{"id":"source", "files":[], "notification":"passed"}])] {
            let partial = resolve_partial_acceptance(&facts, "candidate", &json!({
                "results": results,
                "reuse_tool_result": [{"sources":[{"action_id":"source"}], "target_action_id":"target"}],
            }), false, Some(&boundary), false).unwrap().unwrap();
            let selection = partial.runtime_selection();
            assert!(selection.is_notification_only());
            assert_eq!(selection.results.len(), 1);
            assert_eq!(partial.reuse.unwrap().len(), 1);
        }
    }

    #[test]
    fn claimed_reuse_is_discarded_without_hiding_invalid_sources() {
        let facts = BTreeMap::from([("source".into(), ResultMetadata {
            kind: ActionKind::ToolExecution,
            status: ActionStatus::Succeeded,
            has_result: true,
            default_files: Ok(vec![]),
            allowed_files: Ok(Default::default()),
        })]);
        let boundary = ToolReuseBoundary {
            model_action_id: "model".into(),
            targets: HashSet::from(["open".into()]),
            claimed_targets: HashSet::from(["claimed".into()]),
            sibling_sources: BTreeMap::new(),
        };
        let resolve = |mappings| resolve_partial_acceptance(&facts, "candidate", &json!({
            "reuse_tool_result": mappings,
        }), false, Some(&boundary), false);
        let claimed = json!({"sources":[{"action_id":"source"}], "target_action_id":"claimed"});
        // An empty selection resolves to Discard, not a failed policy evaluation.
        assert!(resolve(json!([claimed])).unwrap().is_none());
        let partial = resolve(json!([claimed, {"sources":[{"action_id":"source"}], "target_action_id":"open"}]))
            .unwrap().unwrap();
        assert_eq!(partial.results.len(), 1);
        let reuse = partial.reuse.unwrap();
        assert_eq!(reuse.len(), 1);
        assert_eq!(reuse[0].target_action_id, "open");
        assert!(resolve(json!([{"sources":[{"action_id":"missing"}], "target_action_id":"claimed"}])).is_err());
        assert!(resolve(json!([{"sources":[{"action_id":"source"}], "target_action_id":"not-a-target"}])).is_err());
    }

    #[test]
    fn curated_notification_rejects_invalid_selections() {
        for (id, files, notification) in [
            ("sandbox_trial:completed", None, "summary"),
            ("sandbox_trial:completed", Some(vec!["a.py"]), "summary"),
            (":completed", Some(vec![]), "summary"),
            ("  :completed", Some(vec![]), "summary"),
            ("sandbox_trial:missing", Some(vec![]), "summary"),
            ("forged", Some(vec![]), "summary"),
            ("sandbox_trial:completed", Some(vec![]), ""),
            ("sandbox_trial:completed", Some(vec![]), " \t"),
        ] {
            assert!(
                resolve(id, files, notification, ActionKind::ToolExecution, ActionStatus::Succeeded).is_err(),
                "{id:?}: {notification:?}"
            );
        }
        for (kind, status) in [
            (ActionKind::ToolExecution, ActionStatus::Cancelled),
            (ActionKind::ModelInference, ActionStatus::TimedOut),
            (ActionKind::Other, ActionStatus::Succeeded),
        ] {
            assert!(resolve("sandbox_trial:completed", Some(vec![]), "summary", kind, status).is_err());
        }
    }
}

#[cfg(test)]
mod policy_span_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn match_only_projects_outputs_from_siblings_in_the_same_predict_batch() {
        let policy = PolicyEngine::offline().compile(&std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("assets/policy/coding/policy.yaml")).unwrap();
        let mut tree = SpeculativeTree::new("agent".into());
        tree.create_authority("root", "").unwrap();
        let chance = tree.admit_chance("root", "inference", "model", None, json!({}), None, Some(1)).unwrap();
        let other = tree.admit_chance("root", "inference", "model", None, json!({}), None, Some(2)).unwrap();
        let add = |tree: &mut SpeculativeTree, chance, text: &str| {
            let AgentCommand::StartCandidate { branch_id, .. } = tree.create_candidate(chance, None,
                &json!({"payload":{"content":text, "truncated":true}, "provenance":{"label":"mock"}})).unwrap()
            else { unreachable!() };
            branch_id
        };
        let candidate = add(&mut tree, &chance, "self");
        let sibling = add(&mut tree, &chance, "sibling");
        let outsider = add(&mut tree, &other, "outsider");
        let lookup = |tree: &SpeculativeTree| {
            let proposal = tree.branch_proposal(&candidate).unwrap();
            let mut prepared = SpeculationCoordinator::prepare_match(&policy, tree, &candidate, proposal,
                "inference", &Value::Null, &Value::Null, 3).unwrap();
            let mut output = Value::Null;
            prepared.probe(|_| None, &[], |ctx| output = ctx["candidate"]["sibling_outputs"].clone());
            output
        };
        let outputs = lookup(&tree);
        assert_eq!(outputs.as_array().unwrap().len(), 1);
        assert_eq!(outputs[0]["branch_id"], sibling);
        assert_eq!(outputs[0]["output_text"], "sibling");
        assert_eq!(outputs[0]["provenance"]["label"], "mock");
        assert_eq!(outputs[0]["source_truncated"], true);
        assert_eq!(outputs[0]["preview_truncated"], false);
        // A candidate moved into this Chance has a different batch of origin.
        tree.branches.get_mut(&outsider).unwrap().chance_id = Some(chance.clone());
        tree.chance_mut(&chance).unwrap().branch_ids.push(outsider);
        assert_eq!(lookup(&tree), outputs);
    }

    #[test]
    fn prepare_match_exposes_lazy_tool_calls_to_yielded_candidates() {
        use crate::control_plane::speculative_tree::lazy_tool_reuse_tree;

        let policy = PolicyEngine::offline().compile(&std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("assets/policy/coding/policy.yaml")).unwrap();
        let (tree, branch_id) = lazy_tool_reuse_tree();
        assert!(tree.pending_tool_reuse.is_empty());
        let mut work = SpeculationCoordinator::prepare_match(&policy, &tree, &branch_id,
            tree.branch_proposal(&branch_id).unwrap(), "model", &Value::Null, &Value::Null, 3).unwrap();
        work.probe(|_| None, &[], |context| {
            assert_eq!(context["authority"]["tool_calls"], json!([{"id":"target", "name":"bash", "arguments":{}}]));
        });
    }

    #[test]
    fn prepare_match_exposes_lazy_tool_calls_to_candidates_on_the_tool_chance() {
        use crate::control_plane::speculative_tree::lazy_tool_reuse_tree;

        let policy = PolicyEngine::offline().compile(&std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("assets/policy/coding/policy.yaml")).unwrap();
        let (mut tree, _) = lazy_tool_reuse_tree();
        let chance_id = tree.lazy_tool_reuse_chance("authority").unwrap().chance_id.clone();
        let AgentCommand::StartCandidate { branch_id, .. } = tree.create_candidate(
            &chance_id, None, &json!({"kind":"tool_result"}),
        ).unwrap() else { unreachable!() };
        assert!(!tree.branch(&branch_id).unwrap().yielded);
        assert!(tree.pending_tool_reuse.is_empty());
        let mut work = SpeculationCoordinator::prepare_match(&policy, &tree, &branch_id,
            tree.branch_proposal(&branch_id).unwrap(), "target", &Value::Null, &Value::Null, 3).unwrap();
        work.probe(|_| None, &[], |context| {
            assert_eq!(context["authority"]["tool_calls"], json!([{"id":"target", "name":"bash", "arguments":{}}]));
        });
    }

    #[test]
    fn physical_pruning_preserves_discard_notification() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("decisions.py"), r#"
def dispose(candidates):
    return {candidates[0].branch_id: {'intent': 'Discard', 'notification': 'reason'}}
"#).unwrap();
        let path = dir.path().join("policy.yaml");
        std::fs::write(&path, r#"version: 1
language: python
files: [decisions.py]
select: {max_active_candidates: 0}
rebalance: false
rules: []
dispose: dispose
"#).unwrap();
        let engine = PolicyEngine::new("/usr/bin/python3".into(), Duration::from_secs(20)).unwrap();
        let policy = engine.compile(&path).unwrap();
        let outcome = SpeculationCoordinator::offline().perform_cohort_dispose(&policy, &engine, CohortDisposeInput {
            parent_branch_id: "root".into(),
            candidates_json: vec![json!({"branch_id":"candidate", "chance_id":"chance", "is_finished":true, "yielded":false,
                "match":{"verdict":"incompatible"}, "candidate":{}})],
            candidates: vec![CohortCandidateMeta {
                branch_id: "candidate".into(), chance_id: "chance".into(), rule_name: None,
                verdict: "incompatible".into(), match_policy_error: None, yielded: false, promote_replace: false,
                yielded_action_ids: Default::default(), full_acceptance_eligible: false,
                action_writer_conflicts: Default::default(), results: Default::default(), tool_reuse: None,
                model_output_eligible: false,
            }],
            rule_groups: vec![(None, vec![0], Default::default())], global_ctx: None,
            overlap_checks: vec![], freshness_checks: Default::default(),
        }).unwrap();
        assert!(matches!(&outcome[0].outcome.intent,
            DispositionIntent::Discard { notification: Some(reason) } if reason == "reason"));
    }

    #[test]
    fn prepare_predict_populates_chance_protocol_fields() {
        let policy = PolicyEngine::offline().compile(&std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("assets/policy/coding/policy.yaml")).unwrap();
        let mut tree = SpeculativeTree::new("agent".into());
        tree.create_authority("root", "").unwrap();
        let model_chance = tree.admit_chance("root", "model-op", "model", None, json!({}), None, Some(1)).unwrap();
        let tool_chance = tree.admit_chance("root", "tool-op", "bash", None, json!({"command":"pwd"}), None, Some(2)).unwrap();
        tree.chance_mut(&model_chance).unwrap().speculation_kind = Some(ActionKind::ModelInference);
        tree.chance_mut(&tool_chance).unwrap().speculation_kind = Some(ActionKind::ToolExecution);

        for (chance_id, operation_id, expected_kind) in [
            (model_chance, "model-op", "model_inference"),
            (tool_chance, "tool-op", "tool_execution"),
        ] {
            let prepared = SpeculationCoordinator::prepare_predict(&tree, &policy, &ToolPending {
                chance_id,
                branch_id: "root".into(),
                operation_id: operation_id.into(),
                tool_name: "action".into(),
                arguments: json!({}),
            }).unwrap();
            let chance = &prepared.data["chance"];
            assert_eq!(chance["action_kind"], expected_kind);
            assert_eq!(chance["operation_id"], operation_id);
            assert_eq!(chance["parent_branch_id"], "root");
            assert_eq!(chance["assumption_depth"], 0);
        }
    }

    #[test]
    fn effect_gate_blocked_action_is_exposed_to_match_without_leaking_unrelated_actions() {
        use crate::control_plane::gateway::agent::protocol::AgentMessage;
        let policy = PolicyEngine::offline().compile(&std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("assets/policy/specagent/policy.yaml")).unwrap();
        let mut tree = SpeculativeTree::new("agent".into());
        tree.set_execution_id("task-effect-gate".into()).unwrap();
        tree.create_authority("root", "/workspace").unwrap();
        let chance_id = tree.admit_chance("root", "model-1", "model", Some("specagent".into()), json!({}), None, Some(10)).unwrap();
        tree.chance_mut(&chance_id).unwrap().speculation_kind = Some(ActionKind::ModelInference);
        let AgentCommand::StartCandidate { branch_id: candidate, .. } = tree
            .create_candidate(&chance_id, None, &json!({"provenance": {"source": "draft_model"}}))
            .unwrap()
        else {
            unreachable!()
        };
        tree.handle_message(AgentMessage::BranchStarted { branch_id: candidate.clone() }).unwrap();

        let run_before_action = |tree: &mut SpeculativeTree, action_id: &str, name: &str, arguments: Value, outcome: BeforeActionOutcome| {
            let actions = tree.before_action(BeforeActionRequest {
                task_id: "task-effect-gate".into(),
                policy_digest: None,
                branch_id: candidate.clone(),
                action_id: action_id.into(),
                name: name.into(),
                action_kind: ActionKind::ToolExecution,
                arguments,
                checkpoint: None,
                workspace: Some("/workspace".into()),
                collect_yield: false,
                admit: false,
                timestamp_ms: 20,
            }).unwrap();
            let (work_id, _) = actions.operations.into_iter().next().unwrap();
            tree.complete_work(work_id, Ok(ControlResult::BeforeAction(outcome))).unwrap();
        };

        // 1. An allowed and finished read-only tool must NOT appear as blocked_action.
        run_before_action(&mut tree, "read-1", "read", json!({"path": "a.py"}), BeforeActionOutcome::Allow);
        tree.handle_message(AgentMessage::ActionStarted {
            task_id: "task-effect-gate".into(),
            branch_id: candidate.clone(),
            action_id: "read-1".into(),
            action_kind: ActionKind::ToolExecution,
            name: "read".into(),
            arguments: json!({"path": "a.py"}),
            parent_action_id: None,
            checkpoint: None,
            timestamp_ms: 21,
        }).unwrap();
        tree.handle_message(AgentMessage::ActionFinished {
            task_id: "task-effect-gate".into(),
            branch_id: candidate.clone(),
            action_id: "read-1".into(),
            action_kind: ActionKind::ToolExecution,
            status: ActionStatus::Succeeded,
            timestamp_ms: 22,
            result: json!({"tool_name": "read", "arguments": {"path": "a.py"}, "content": "hello"}),
            evidence: None,
        }).unwrap();

        // 2. A denied tool must NOT appear as blocked_action.
        run_before_action(
            &mut tree,
            "deny-1",
            "bash",
            json!({"command": "rm -rf /"}),
            BeforeActionOutcome::Deny { reason: "forbidden".into() },
        );
        let DispatchedOperation::Match(before_block) =
            SpeculationCoordinator::prepare_match_work(&tree, &policy, &candidate, 30).unwrap()
        else {
            unreachable!()
        };
        assert_eq!(before_block.matching.input.data["context"]["candidate"]["blocked_action"], Value::Null);

        // 3. A tool suspended at EffectGate IS exposed to match() with exact metadata.
        let edit_args = json!({"path": "a.py", "edits": [{"oldText": "hello", "newText": "world"}]});
        run_before_action(
            &mut tree,
            "edit-1",
            "edit",
            edit_args.clone(),
            BeforeActionOutcome::Suspend {
                reason: BlockedReason::EffectGate,
                detail: Some("specagent_pending_strong_review".into()),
            },
        );
        let DispatchedOperation::Match(while_blocked) =
            SpeculationCoordinator::prepare_match_work(&tree, &policy, &candidate, 40).unwrap()
        else {
            unreachable!()
        };
        let blocked = &while_blocked.matching.input.data["context"]["candidate"]["blocked_action"];
        assert_eq!(blocked["action_id"], "edit-1");
        assert_eq!(blocked["action_kind"], "tool_execution");
        assert_eq!(blocked["tool_name"], "edit");
        assert_eq!(blocked["name"], "edit");
        assert_eq!(blocked["arguments"], edit_args);
        assert_eq!(blocked["reason"], "effect_gate");
        assert_eq!(blocked["detail"], "specagent_pending_strong_review");

        // 4. Resuming the branch clears blocked_action so stale actions never leak.
        tree.handle_message(AgentMessage::BranchResumed { branch_id: candidate.clone() }).unwrap();
        let DispatchedOperation::Match(after_resume) =
            SpeculationCoordinator::prepare_match_work(&tree, &policy, &candidate, 50).unwrap()
        else {
            unreachable!()
        };
        assert_eq!(after_resume.matching.input.data["context"]["candidate"]["blocked_action"], Value::Null);
    }

    #[test]
    fn policy_span_result_formats_cohort_dispose_dictionary() {
        assert_eq!(
            policy_span_result(
                Decision::Dispose,
                &json!({
                    "candidate-2": {"intent": "Discard"},
                    "candidate-1": {"intent": "Promote"},
                    "candidate-3": {"intent": "Discard"},
                })
            )
            .as_deref(),
            Some("Promote,Discard")
        );
        assert_eq!(
            policy_span_result(
                Decision::Dispose,
                &json!({"candidate-1": {"intent": "Yield"}})
            )
            .as_deref(),
            Some("Yield")
        );
        assert_eq!(
            policy_span_result(Decision::Dispose, &json!({})),
            None
        );
        assert_eq!(
            policy_span_result(Decision::Effect, &json!({"mode": "simulate"})).as_deref(),
            Some("simulate")
        );
    }

    #[test]
    fn in_flight_candidate_match_facts_does_not_echo_authority_tool_calls() {
        let mut tree = SpeculativeTree::new("agent".into());
        tree.create_authority("root", "").unwrap();
        let chance_id = tree
            .admit_chance("root", "model-1", "model", Some("model_action_draft".into()), json!({}), None, Some(1))
            .unwrap();
        tree.chance_mut(&chance_id).unwrap().speculation_kind = Some(ActionKind::ModelInference);
        let proposal = json!({"provenance": {"source": "draft_model", "label": "model_action_draft"}});
        let AgentCommand::StartCandidate { branch_id, .. } =
            tree.create_candidate(&chance_id, Some("model_action_draft".into()), &proposal).unwrap()
        else {
            panic!("expected StartCandidate");
        };
        let authority_calls = json!([{
            "id": "auth-call-1",
            "name": "bash",
            "arguments": {"command": "pytest tests/test_core.py"},
        }]);
        tree.record_authority_outcome(
            &chance_id,
            json!({"model_action_id": "model-1", "tool_calls": authority_calls}),
            Some(json!({"tool_calls": authority_calls})),
        )
        .unwrap();

        let branch = tree.branch(&branch_id).unwrap();
        let proposal_rec = tree.branch_proposal(&branch_id).unwrap();
        let (_, _, candidate_facts, ..) = build_candidate_facts_view(
            &tree,
            branch,
            Some(&chance_id),
            "model-1",
            proposal_rec,
            &[],
        );
        assert!(candidate_facts["tool_calls"].is_null(), "in-flight candidate must not echo authority tool_calls: {candidate_facts}");
        assert!(candidate_facts["evidence"].is_null(), "in-flight candidate must not echo authority evidence: {candidate_facts}");
        assert_eq!(candidate_facts["active_tools"], json!([]));
    }
}
