
use super::*;
use super::context::{ContextBuilder, ContextScope};
use crate::control_plane::gateway::agent::protocol::{ActionKind, ActionStatus, BeforeActionRequest, BlockedReason, BranchRole};
use crate::control_plane::gateway::agent::Channel;
use crate::control_plane::policy::{EffectMode, ExactMatch, ModelCapability, ToolEffectRules};
use crate::control_plane::speculative_tree::{
    AcceptanceKind, BeforeActionOutcome, DispositionIntent, MidInferenceAdmitOutcome, NotifiedResult, PartialDisposition,
    BranchDispositionOutcome, MatchOutcome, Promotion, ToolReuse, ValidationOutcome,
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
    BeforeAction(Box<BeforeActionInput>),
    MidInferenceAdmit(Box<MidInferenceAdmitInput>),
    Ready(ControlResult),
    Runtime {
        environment: String,
        operation: Operation,
    },
    LegacyPromote { environment: String, branch: String, effect: crate::protocol::contract::DomainEffectRules, commit: bool },
    Mark {
        environment: String,
        mark_id: String,
    },
    Establish {
        parent: String,
        agent: Option<AgentLaunch>,
        mark_id: Option<String>,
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
    Eligible {
        source: String,
        full: bool,
        part: Option<PartSelection>,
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

pub(super) struct BeforeActionInput {
    request: BeforeActionRequest,
    extent: Option<PolicyInput>,
    extent_stop: bool,
    admit: Option<BTreeMap<String, PolicyInput>>,
    effect: Option<(ToolEffectRules, PolicyInput)>,
    depth: usize,
}

pub(super) struct MidInferenceAdmitInput {
    request: BeforeActionRequest,
    admit: BTreeMap<String, PolicyInput>,
    depth: usize,
}

pub(super) struct MatchWorkInput {
    matching: MatchInput,
    overlap_check: Option<OverlapCheck>,
    freshness: Option<FreshnessInputs>,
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
    full_acceptance_eligible: bool,
    action_writer_conflicts: BTreeMap<String, Vec<String>>,
    results: BTreeMap<String, ResultMetadata>,
    tool_reuse: Option<(String, HashSet<String>)>,
    model_output_eligible: bool,
}

impl CohortCandidateMeta {
    fn conflicts_with(&self, action_id: &str, writer_branch_id: &str) -> bool {
        self.action_writer_conflicts
            .get(action_id)
            .is_some_and(|writers| writers.iter().any(|w| w == writer_branch_id))
    }
}

pub(super) struct OverlapCheck {
    target_environment_id: String,
    source_environment_id: String,
    files: Vec<String>,
    dirs: Vec<String>,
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
    ) -> Result<DispatchedOperation, String> {
        use DispatchedOperation::*;
        let call = |branch, operation| {
            Ok(Runtime {
                environment: Self::environment_for(tree, branch)?.into(),
                operation,
            })
        };
        match work {
            ControlOperation::EvaluateBeforeAction(request) => Self::prepare_before_action(tree, policy, capabilities, request),
            ControlOperation::EvaluateMidInferenceAdmit(request) => Self::prepare_mid_inference_admit(tree, policy, capabilities, request),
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
            ControlOperation::Match(candidate) => {
                Self::prepare_match_work(tree, policy, candidate)
            }
            ControlOperation::Dispose(parent_branch_id, entries) => {
                Self::prepare_cohort_dispose(tree, policy, parent_branch_id, entries)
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
            ControlOperation::Promote(candidate, Promotion::Suspended(request)) => {
                Self::prepare_accept(tree, policy, candidate, &request.kind, capabilities.effect_protection.eec)
            }
            ControlOperation::Promote(candidate, Promotion::Legacy(_)) => {
                let source_environment_id = Self::environment_for(tree, candidate)?.to_owned();
                Ok(LegacyPromote {
                    environment: source_environment_id,
                    branch: candidate.clone(),
                    effect: policy.domain_effect_rules(None),
                    commit: capabilities.effect_protection.eec && Self::promotes_to_authority(tree, candidate),
                })
            }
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
        Ok(if updates.is_empty() { result } else {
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
                .map(ControlResult::BeforeAction).map_err(|error| error.to_string()),
            MidInferenceAdmit(input) => self.perform_mid_inference_admit(policy, engine, *input)
                .map(ControlResult::MidInferenceAdmit).map_err(|error| error.to_string()),
            Ready(result) => Ok(result),
            Runtime {
                environment,
                operation,
            } => super::execution::runtime_call(runtime, &environment, operation)
                .map(|_| ControlResult::Completed)
                .map_err(|error| error.to_string()),
            LegacyPromote { environment, branch, effect, commit } => {
                super::execution::runtime_call(runtime, &environment, Operation::AcceptEnvironment {
                    source_environment_id: environment.clone(), full: true, part: None, target_suspended: false,
                }).map_err(|error| error.to_string())?;
                if commit && let Some(report) = self.commit_effects(runtime, &environment, &branch) {
                    return Ok(ControlResult::EffectCommitFailed(report));
                }
                runtime.bind_effect_rules(&environment, &branch, effect).map_err(|error| error.to_string())?;
                Ok(ControlResult::Completed)
            }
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
                bind_interception,
                effect,
            } => Self::perform_establish(runtime, &parent, agent, mark_id, bind_interception, effect),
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
            Match(mut input) => {
                if let Some(check) = input.overlap_check.take()
                    && let Ok(result) = super::execution::runtime_call(
                        runtime,
                        &check.target_environment_id,
                        Operation::ComparePaths {
                            source_environment_id: check.source_environment_id,
                            files: check.files,
                            dirs: check.dirs,
                        },
                    )
                    && let Some(comp) = result
                        .filesystem
                        .and_then(|fs| fs.path_comparison)
                        .filter(|c| !c.unchanged_files.is_empty() || !c.unchanged_dirs.is_empty())
                {
                    if input.matching.input.data["context"].get("unchanged_overlaps").is_some() {
                        input.matching.input.data["context"]["unchanged_overlaps"] = json!({
                            "files": comp.unchanged_files,
                            "dirs": comp.unchanged_dirs,
                        });
                    }
                    if let Some(freshness) = input.freshness.take() {
                        input.matching.input.data["context"]["action_freshness"] =
                            compute_action_freshness(
                                &freshness,
                                &comp.unchanged_files,
                                &comp.unchanged_dirs,
                                &policy.ignore_globs,
                            );
                    }
                }
                self.perform_match(policy, engine, input.matching)
                    .map(ControlResult::Match)
                    .map_err(|error| error.to_string())
            }
            Dispose(mut input) => {
                for (idx, check) in std::mem::take(&mut input.overlap_checks) {
                    if let Ok(result) = super::execution::runtime_call(
                        runtime,
                        &check.target_environment_id,
                        Operation::ComparePaths {
                            source_environment_id: check.source_environment_id,
                            files: check.files,
                            dirs: check.dirs,
                        },
                    ) && let Some(comp) = result
                        .filesystem
                        .and_then(|fs| fs.path_comparison)
                        .filter(|c| !c.unchanged_files.is_empty() || !c.unchanged_dirs.is_empty())
                    {
                        if input.candidates_json[idx].get("unchanged_overlaps").is_some() {
                            input.candidates_json[idx]["unchanged_overlaps"] = json!({
                                "files": comp.unchanged_files,
                                "dirs": comp.unchanged_dirs,
                            });
                        }
                        if let Some(freshness) = input.freshness_checks.remove(&idx) {
                            input.candidates_json[idx]["action_freshness"] =
                                compute_action_freshness(
                                    &freshness,
                                    &comp.unchanged_files,
                                    &comp.unchanged_dirs,
                                    &policy.ignore_globs,
                                );
                        }
                    }
                }
                self.perform_cohort_dispose(policy, engine, *input)
                    .map(ControlResult::Dispositions)
                    .map_err(|error| error.to_string())
            }
        }
    }

    fn prepare_before_action(
        tree: &SpeculativeTree, policy: &CompiledPolicy, capabilities: &RuntimeCapabilities, request: &BeforeActionRequest,
    ) -> Result<DispatchedOperation, String> {
        let id = request.branch_id.as_str();
        let branch = tree.branch(id).map_err(|error| error.to_string())?;
        let candidate = branch.role == BranchRole::Candidate;
        let progress = &branch.progress;
        let chance = branch.chance_id.as_ref().and_then(|id| tree.chances.get(id));
        let rule = chance.filter(|_| candidate).and_then(|chance| chance.rule_name.as_deref());
        let (extent_stop, custom) = rule.and_then(|rule| policy.before_action_extent(rule, progress.steps_completed, request.action_kind)).unwrap_or_default();
        let extent = if let Some(rule) = rule.filter(|_| custom && !extent_stop) {
            let ctx = ContextBuilder::build(&ContextScope {
                tree,
                policy,
                decision: Decision::Extent,
                rule_name: Some(rule),
                branch_id: Some(id),
                parent_branch_id: tree.chance_parent(branch),
                chance_id: branch.chance_id.as_deref(),
                operation_id: None,
                request: Some(request),
                runtime_capabilities: Some(capabilities),
                authority_outcome: None,
                candidate_id: None,
            });
            Some(PolicyInput::new(
                Decision::Extent,
                Some(id),
                Some(rule),
                json!({
                    "progress": {"steps_completed": progress.steps_completed, "phase": request.action_kind},
                    "context": ctx,
                }),
            ))
        } else { None };
        let tool = request.action_kind == ActionKind::ToolExecution;
        let kind = if tool { json!(request.name) } else { json!(request.action_kind) };
        let depth = branch.assumption_set.len();
        let admit = (request.policy_digest.is_some() && request.admit && !branch.yielded).then(|| {
            let mut by_rule = BTreeMap::new();
            for (rule_name, checked) in policy.matching_admit_rules(request.action_kind, &request.name, depth) {
                if !checked { continue; }
                let ctx = ContextBuilder::build(&ContextScope {
                    tree,
                    policy,
                    decision: Decision::AdmitCheck,
                    rule_name: Some(rule_name),
                    branch_id: Some(id),
                    parent_branch_id: tree.chance_parent(branch),
                    chance_id: branch.chance_id.as_deref(),
                    operation_id: None,
                    request: Some(request),
                    runtime_capabilities: Some(capabilities),
                    authority_outcome: None,
                    candidate_id: None,
                });
                by_rule.insert(
                    rule_name.to_owned(),
                    PolicyInput::new(
                        Decision::AdmitCheck,
                        Some(id),
                        Some(rule_name),
                        json!({
                            "op": {
                                "kind": kind,
                                "name": request.name,
                                "arguments": request.arguments,
                                "branch_id": id,
                                "authority": !candidate,
                                "predicting": !tool && !request.admit,
                            },
                            "context": ctx,
                        }),
                    ),
                );
            }
            by_rule
        });
        let effect = tool.then(|| {
            let (mut rules, _) = policy.effect_rules(rule, capabilities.effect_protection);
            if candidate && rule.is_none() {
                rules.block_detail = Some("Candidate has no bound effect rules");
            }
            let ctx = ContextBuilder::build(&ContextScope {
                tree,
                policy,
                decision: Decision::Effect,
                rule_name: rule,
                branch_id: Some(id),
                parent_branch_id: tree.chance_parent(branch),
                chance_id: branch.chance_id.as_deref(),
                operation_id: None,
                request: Some(request),
                runtime_capabilities: Some(capabilities),
                authority_outcome: None,
                candidate_id: None,
            });
            (rules, PolicyInput::new(
                Decision::Effect,
                Some(id),
                rule,
                json!({
                    "effect": {"kind": request.action_kind, "tool": request.name, "arguments": request.arguments},
                    "context": ctx,
                }),
            ))
        });
        Ok(DispatchedOperation::BeforeAction(Box::new(BeforeActionInput {
            request: request.clone(), extent, extent_stop, admit, effect, depth,
        })))
    }

    pub(super) fn held_action_input(
        tree: &SpeculativeTree, policy: &CompiledPolicy, branch_id: &str, descriptor: Value,
    ) -> Option<PolicyInput> {
        let branch = tree.branches.get(branch_id)?;
        let rule = branch.chance_id.as_deref().and_then(|id| tree.chance(id).ok())
            .and_then(|chance| chance.rule_name.as_deref());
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

    fn perform_before_action(&self, policy: &CompiledPolicy, engine: &PolicyEngine, input: BeforeActionInput) -> io::Result<BeforeActionOutcome> {
        use BeforeActionOutcome::*;
        let BeforeActionInput { request, extent, extent_stop, admit, effect, depth } = input;
        if extent_stop || match extent {
            Some(mut extent) => self.evaluate(engine, policy, &mut extent)? == "stop",
            None => false,
        } {
            return Ok(Suspend { reason: BlockedReason::ExtentReached, detail: None });
        }
        if let Some((rules, mut effect)) = effect {
            let declared = rules.tools.get(&request.name).copied();
            if declared == Some(EffectMode::Deny) {
                return Ok(Deny { reason: "Effect denied by Policy".into() });
            }
            if let Some(detail) = rules.block_detail {
                return Ok(Suspend { reason: BlockedReason::EffectGate, detail: Some(detail.into()) });
            }
            let default = rules.default;
            let mut detail = None;
            let mode = if let Some(mode) = declared { mode } else if rules.custom {
                let result = self.evaluate(engine, policy, &mut effect)?;
                detail = result["reason"].as_str().map(str::to_owned);
                match result["mode"].as_str() {
                    Some("allow") => EffectMode::Allow,
                    Some("deny") => EffectMode::Deny,
                    Some("block") => EffectMode::Block,
                    Some("simulate") => EffectMode::Simulate,
                    _ => default,
                }
            } else { default };
            match mode {
                EffectMode::Deny => return Ok(Deny { reason: detail.unwrap_or_else(|| "Effect denied by Policy".into()) }),
                EffectMode::Allow => {},
                EffectMode::Simulate if rules.eec => return Ok(Simulate),
                EffectMode::Simulate | EffectMode::Block => {
                    if mode == EffectMode::Simulate {
                        detail = Some("Runtime has no Service Adapters".into());
                    }
                    return Ok(Suspend { reason: BlockedReason::EffectGate, detail });
                }
            }
        }
        let Some(mut admit_by_rule) = admit else { return Ok(Allow) };
        let mut min_recheck: Option<u64> = None;
        for (rule, checked) in policy.matching_admit_rules(request.action_kind, &request.name, depth) {
            if !checked {
                if request.admit {
                    return Ok(Admit { rule_name: rule.into() });
                }
                continue;
            }
            let Some(admit) = admit_by_rule.get_mut(rule) else { continue };
            let result = self.evaluate(engine, policy, admit)?;
            if request.admit {
                let (admitted, recheck_after_ms) = parse_admit_result(&result);
                if admitted {
                    if let Some(raw_trigger) = result.get("fork_trigger")
                        && let Ok(trigger) = serde_json::from_value::<crate::protocol::contract::ForkTrigger>(raw_trigger.clone())
                        && trigger.is_valid()
                    {
                        return Ok(AdmitDeferred { rule_name: rule.into(), trigger });
                    }
                    return Ok(Admit { rule_name: rule.into() });
                }
                if request.action_kind == ActionKind::ModelInference
                    && let Some(delay) = recheck_after_ms
                {
                    min_recheck = Some(min_recheck.map_or(delay, |prev| prev.min(delay)));
                }
            }
        }
        if let Some(recheck_after_ms) = min_recheck {
            return Ok(Defer { recheck_after_ms });
        }
        Ok(Allow)
    }

    fn prepare_mid_inference_admit(
        tree: &SpeculativeTree,
        policy: &CompiledPolicy,
        capabilities: &RuntimeCapabilities,
        request: &BeforeActionRequest,
    ) -> Result<DispatchedOperation, String> {
        let id = request.branch_id.as_str();
        let branch = tree.branch(id).map_err(|error| error.to_string())?;
        let candidate = branch.role == BranchRole::Candidate;
        let depth = branch.assumption_set.len();
        let kind = if request.action_kind == ActionKind::ToolExecution {
            json!(request.name)
        } else {
            json!(request.action_kind)
        };
        let mut admit = BTreeMap::new();
        for (rule_name, checked) in policy.matching_admit_rules(request.action_kind, &request.name, depth) {
            if !checked {
                continue;
            }
            let ctx = ContextBuilder::build(&ContextScope {
                tree,
                policy,
                decision: Decision::AdmitCheck,
                rule_name: Some(rule_name),
                branch_id: Some(id),
                parent_branch_id: tree.chance_parent(branch),
                chance_id: branch.chance_id.as_deref(),
                operation_id: Some(&request.action_id),
                request: Some(request),
                runtime_capabilities: Some(capabilities),
                authority_outcome: None,
                candidate_id: None,
            });
            admit.insert(
                rule_name.to_owned(),
                PolicyInput::new(
                    Decision::AdmitCheck,
                    Some(id),
                    Some(rule_name),
                    json!({
                        "op": {
                            "kind": kind,
                            "name": request.name,
                            "arguments": request.arguments,
                            "branch_id": id,
                            "authority": !candidate,
                            "predicting": false,
                        },
                        "context": ctx,
                    }),
                ),
            );
        }
        Ok(DispatchedOperation::MidInferenceAdmit(Box::new(MidInferenceAdmitInput {
            request: request.clone(),
            admit,
            depth,
        })))
    }

    fn perform_mid_inference_admit(
        &self,
        policy: &CompiledPolicy,
        engine: &PolicyEngine,
        input: MidInferenceAdmitInput,
    ) -> io::Result<MidInferenceAdmitOutcome> {
        let MidInferenceAdmitInput { request, mut admit, depth } = input;
        let mut min_recheck: Option<u64> = None;
        for (rule, checked) in policy.matching_admit_rules(request.action_kind, &request.name, depth) {
            if !checked {
                continue;
            }
            if let Some(input) = admit.get_mut(rule) {
                let result = self.evaluate(engine, policy, input)?;
                let (admitted, recheck_after_ms) = parse_admit_result(&result);
                if admitted {
                    return Ok(MidInferenceAdmitOutcome::Admit { rule_name: rule.into() });
                }
                if let Some(delay) = recheck_after_ms {
                    min_recheck = Some(min_recheck.map_or(delay, |prev| prev.min(delay)));
                }
            }
        }
        Ok(match min_recheck {
            Some(recheck_after_ms) => MidInferenceAdmitOutcome::Defer { recheck_after_ms },
            None => MidInferenceAdmitOutcome::GiveUp,
        })
    }

    fn environment_for<'a>(tree: &'a SpeculativeTree, branch: &str) -> Result<&'a str, String> {
        tree.branch(branch)
            .ok()
            .and_then(|record| record.environment_id())
            .ok_or_else(|| format!("unknown Branch {branch}"))
    }

    fn prepare_match_work(
        tree: &SpeculativeTree,
        policy: &CompiledPolicy,
        candidate: &str,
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
        )
        .map(|input| DispatchedOperation::Match(Box::new(input)))
        .map_err(|error| error.to_string())
    }

    fn prepare_cohort_dispose(
        tree: &SpeculativeTree,
        policy: &CompiledPolicy,
        parent_branch_id: &str,
        entries: &[String],
    ) -> Result<DispatchedOperation, String> {
        Self::prepare_dispose(policy, tree, parent_branch_id, entries)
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
        let (parent, base_mark_id) = if base_chance_id.is_none()
            && let Some(deferred_env) = candidate_chance.and_then(|c| c.deferred_fork_env_id.as_deref())
        {
            (deferred_env, None)
        } else {
            let parent = Self::environment_for(tree, parent_branch_id)?;
            let mark = if base_chance_id == Some("initial") {
                Some("initial".to_string())
            } else {
                base_chance_id
                    .or_else(|| tree.branches.get(branch_id).and_then(|branch| branch.chance_id.as_deref()))
                    .and_then(|id| tree.chances.get(id))
                    .and_then(|chance| chance.base_mark_id.clone())
            };
            (parent, mark)
        };
        let agent = tree.agent_launch_for(branch_id);
        Ok(DispatchedOperation::Establish {
            parent: parent.into(),
            agent,
            mark_id: base_mark_id,
            bind_interception: capabilities.effect_protection.fs_intercept,
            effect: (branch_id.clone(), policy.domain_effect_rules(rule_name.as_deref())),
        })
    }

    fn perform_establish(
        runtime: &dyn Runtime,
        parent: &str,
        agent: Option<AgentLaunch>,
        base_mark_id: Option<String>,
        bind_interception: bool,
        (branch, rules): (String, crate::protocol::contract::DomainEffectRules),
    ) -> Result<ControlResult, String> {
        let bind_before_launch = bind_interception || !rules.is_empty();
        let launch = if bind_before_launch { None } else { agent.clone() };
        let result = match base_mark_id {
            None => runtime.branch(parent, launch),
            Some(_) => runtime.call(parent, Operation::BranchEnvironment { agent: launch, base_mark_id }),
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
            let part = part.map(PartialDisposition::runtime_selection);
            if matches!(&part, Some(PartSelection::Results { results }) if !PartSelection::valid_results(results)) {
                return Err("invalid part result dependencies".into());
            }
            Ok(AcceptanceTransfer::Eligible {
                source: source.into(),
                full,
                part,
            })
        };
        Ok(DispatchedOperation::Accept {
            target: target.into(),
            transfer: transfer(),
            commit: (eec && matches!(kind, AcceptanceKind::Full) && Self::promotes_to_authority(tree, candidate))
                .then(|| candidate.into()),
            effect: matches!(kind, AcceptanceKind::Full).then(|| {
                let parent_rule = tree.branches.get(parent).filter(|branch| branch.role == BranchRole::Candidate)
                    .and_then(|branch| branch.chance_id.as_ref()).and_then(|id| tree.chances.get(id))
                    .and_then(|chance| chance.rule_name.as_deref());
                let next = policy.domain_effect_rules(parent_rule);
                let previous = branch.chance_id.as_ref().and_then(|id| tree.chances.get(id))
                    .and_then(|chance| chance.rule_name.as_deref());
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
        let (source, full, part) = match transfer {
            Ok(AcceptanceTransfer::Eligible { source, full, part }) => (source, full, part),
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
        let result = if commit.is_some() {
            runtime.call(target, Operation::AcceptEnvironment { source_environment_id: source.clone(), full, part: part.clone(), target_suspended: true })
        } else { runtime.accept_suspended(target, source.clone(), full, part.clone()) }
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
                if filesystem.acceptance == Some(Acceptance::Full) && let Some((branch, rules)) = effect {
                    runtime.bind_effect_rules(&result.environment_id, &branch, rules).map_err(|error| error.to_string())?;
                }
                if let Some(branch) = &commit {
                    if filesystem.acceptance == Some(Acceptance::Full)
                        && let Some(report) = self.commit_effects(runtime, &result.environment_id, branch) {
                        return Ok(ControlResult::EffectCommitFailed(report));
                    }
                    crate::control_plane::gateway::runtime::resume_acceptance_target(runtime, target).map_err(|error| error.to_string())?;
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
                if commit.is_some() {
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
    cancelled: Arc<AtomicBool>,
    // Each operation runs on its own clone, so it can return timings with its result.
    phase_timings: RefCell<Vec<Value>>,
    state_updates: RefCell<BTreeMap<String, serde_json::Map<String, Value>>>,
}

impl SpeculationCoordinator {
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
        let decision = input.decision;
        let branch = &input.branch;
        let rule_name = &input.rule_name;
        let data = &mut input.data;
        let branch = branch.as_deref();
        let rule_name = rule_name.as_deref();
        if let Some(patch) = branch.and_then(|id| self.state_updates.borrow().get(id).cloned()) {
            data["policy_state"].as_object_mut().unwrap().extend(patch);
        }
        let span = tracing::info_span!(target: "ascout_otel", "ascout.policy.evaluate",
            decision = decision.as_str(), rule_name = rule_name, result = tracing::field::Empty, allowed = tracing::field::Empty,
            result_count = tracing::field::Empty);
        crate::telemetry::parent(&span, crate::telemetry::current());
        let started_at_ms = super::execution::now_ms();
        let started = Instant::now();
        let result = span
            .in_scope(|| self.evaluate_inner(engine, policy, decision, rule_name, data))
            .and_then(|output| {
                let Some(patch) = output.get("policy_state_patch").and_then(Value::as_object)
                else {
                    return Ok(output);
                };
                let branch = branch
                    .ok_or_else(|| io::Error::other("Decision has no Branch for Policy state"))?;
                self.state_updates
                    .borrow_mut()
                    .entry(branch.into())
                    .or_default()
                    .extend(patch.clone());
                Ok(output["result"].clone())
            });
        let ended_at_ms = started_at_ms + started.elapsed().as_millis() as u64;
        if let Ok(value) = &result {
            if let Some(allowed) = value.as_bool() { span.record("allowed", allowed); }
            if let Some(items) = value.as_array() { span.record("result_count", items.len()); }
            let outcome = value["actions"][0]["intent"].as_str()
                .or_else(|| value["verdict"].as_str()).or_else(|| value.as_str());
            if let Some(outcome @ ("Promote" | "Salvage" | "Yield" | "Wait" | "Discard" | "compatible" | "incompatible" | "continue" | "stop")) = outcome {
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

    pub(super) fn evaluate_inner(
        &self, engine: &PolicyEngine, policy: &CompiledPolicy,
        decision: Decision, rule_name: Option<&str>, data: &Value,
    ) -> io::Result<Value> {
        if let Some((grant, provider)) = policy.policy_model_grant()
            .filter(|grant| grant.decisions.contains(&decision))
            .zip(self.provider.as_ref())
        {
            engine.evaluate(policy, decision, rule_name, data, Some(ModelCapability {
                models: &grant.models,
                requests: grant.max_requests,
                complete: &mut |request, deadline| {
                    let started_at_ms = super::execution::now_ms();
                    let (result, usage) = provider.complete(request, deadline, &self.cancelled);
                    if let Some(usage) = usage {
                        let finished_at_ms = super::execution::now_ms();
                        let p = request["provider"].as_str().unwrap_or_default();
                        let m = request["model"].as_str().unwrap_or_default();
                        let model = if p.is_empty() { m.to_owned() } else { format!("{p}/{m}") };
                        self.phase_timings.borrow_mut().push(json!({
                            "source": "control_plane", "message": "policy_model_usage",
                            "decision": decision.as_str(), "model": model, "usage": usage,
                            "started_at_ms": started_at_ms, "finished_at_ms": finished_at_ms,
                            "duration_ms": finished_at_ms.saturating_sub(started_at_ms),
                        }));
                    }
                    result
                },
                cancelled: Some(&self.cancelled),
                timeout: Some(Duration::from_millis(grant.timeout_ms)),
            }))
        } else {
            engine.evaluate(policy, decision, rule_name, data, None)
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
        let data = json!({
            "chance": {
                "chance_id": tool.chance_id,
                "tool_name": tool.tool_name,
                "arguments": tool.arguments,
                "kind": tree
                    .chances
                    .get(&tool.chance_id)
                    .and_then(|chance| chance.speculation_kind)
                    .map(|kind| format!("{kind:?}").to_lowercase()),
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
    ) -> Result<MatchWorkInput, Box<dyn std::error::Error>> {
        let branch = tree.branch(candidate_id)?;
        let parent = tree.chance_parent(branch);
        let rule_name = branch
            .chance_id
            .as_ref()
            .and_then(|id| tree.chances.get(id))
            .and_then(|chance| chance.rule_name.as_deref());
        let chance_id = branch.chance_id.as_deref();
        let reuse_boundary = tree.tool_reuse_boundary(branch);
        let (proposal_view, candidate_fact, candidate_facts, ..) =
            build_candidate_facts_view(tree, branch, chance_id, operation_id, proposal);
        let cross_boundary = reuse_boundary.filter(|_| branch.yielded);
        let authority_action = cross_boundary.map_or(operation_id, |(id, _)| id);
        let reuse_outcome = cross_boundary.map(|(id, calls)| {
            let mut current = parent.and_then(|parent| tree.branches.get(parent))
                .and_then(|parent| parent.action_facts.get(id))
                .and_then(|fact| fact.result.as_ref()).and_then(Value::as_object)
                .cloned().unwrap_or_default();
            current.insert("model_action_id".into(), json!(id));
            current.insert("tool_calls".into(), json!(calls));
            Value::Object(current)
        });
        let policy_outcome = reuse_outcome.as_ref().unwrap_or(outcome);
        let mut authority_facts = match_facts(tree, parent, authority_action, Some(policy_outcome), None);
        if let Some((id, calls)) = cross_boundary {
            authority_facts["tool_calls"] = json!(calls);
            authority_facts["claimed_targets"] = json!(calls.iter().filter_map(|call| call["id"].as_str())
                .filter(|target| !tree.tool_reuse_target_available(id, target)).collect::<Vec<_>>());
        }
        if let Some(chance) = chance_id.and_then(|id| tree.chances.get(id)) {
            authority_facts["arguments"] = chance.arguments.clone();
            if let Some(start) = chance.speculation_started_at_ms {
                let p = &chance.parent_branch_id;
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

        let mut match_ctx = ContextBuilder::build(&ContextScope {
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
        });
        match_ctx.insert("operation_id".into(), json!(authority_action));
        match_ctx.insert("authority".into(), authority_facts.clone());
        match_ctx.insert("candidate".into(), candidate_facts);
        match_ctx.insert("sibling_candidate_count".into(), json!(sibling_candidate_count));

        let want_freshness = policy
            .active_context_fields(Decision::Match, rule_name)
            .contains(&crate::control_plane::policy::ContextField::ActionFreshness);
        let freshness_inputs = if want_freshness {
            let candidate_results = super::context::extract_candidate_results(tree, candidate_id, parent);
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
            "evidence": evidence,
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
            Some((exact, calls, authority_outcome, failed)) => exact.evaluate(
                &input.data["proposal"]["payload"],
                &calls,
                &authority_outcome,
                &input.data["evidence"],
                &input.data["context"]["authority"]["tool_calls"],
                failed,
            ),
            None => self.evaluate(engine, policy, &mut input)?,
        };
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
    ) -> Result<CohortDisposeInput, Box<dyn std::error::Error>> {
        if entries.is_empty() {
            return Err("dispose cohort must contain at least one candidate".into());
        }
        let mut ordered_ids: Vec<String> = entries.to_vec();
        ordered_ids.sort_by_key(|bid| {
            let branch = tree.branches.get(bid);
            let rule_name = branch
                .and_then(|b| b.chance_id.as_ref())
                .and_then(|cid| tree.chances.get(cid))
                .and_then(|c| c.rule_name.as_deref());
            (policy.rule_order(rule_name), branch.map_or(u64::MAX, |b| b.generation))
        });

        let first_chance_id = tree.branch(&ordered_ids[0])?.chance_id.as_deref().ok_or("candidate Chance ID is missing")?;
        let first_chance = tree.chances.get(first_chance_id).ok_or("candidate Chance is missing")?;
        let parent_branch_id = if tree.branches.contains_key(parent_or_chance_id) {
            parent_or_chance_id.to_owned()
        } else {
            first_chance.parent_branch_id.clone()
        };
        let parent = Some(parent_branch_id.as_str());

        let mut union_fields = if policy.has_global_dispose() {
            policy.active_context_fields(Decision::Dispose, None)
        } else {
            std::collections::BTreeSet::new()
        };
        let workspace = tree.workspace();
        let mut all_meta = Vec::with_capacity(ordered_ids.len());
        let mut cohort_writes = Vec::with_capacity(ordered_ids.len());

        for cid_branch in &ordered_ids {
            let branch = tree.branch(cid_branch)?;
            let chance_id = branch.chance_id.as_deref().ok_or("candidate Chance ID is missing")?;
            let chance = tree.chances.get(chance_id).ok_or("candidate Chance is missing")?;
            if chance.parent_branch_id != parent_branch_id {
                return Err("all candidates in a Dispose cohort must share parent_branch_id".into());
            }
            union_fields.extend(policy.active_context_fields(Decision::Dispose, chance.rule_name.as_deref()));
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
            let rule_name = chance.rule_name.as_deref();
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
            ) = build_candidate_facts_view(tree, branch, Some(chance_id), &chance.operation_id, proposal);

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
                "rule_name": chance.rule_name,
                "operation_id": chance.operation_id,
                "proposal": proposal_view,
                "match": match_json,
                "is_finished": tree.is_candidate_finished(branch),
                "yielded": branch.yielded,
                "candidate": candidate_facts,
                "candidate_results": super::context::extract_candidate_results(tree, candidate_id, parent),
                "usage": branch.usage_totals,
                "action_writer_conflicts": action_writer_conflicts,
            });
            if want_writes {
                entry["action_writes"] = branch.progress.action_writes_json();
            }
            if want_reads {
                entry["action_reads"] = branch.progress.action_reads_json();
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
            if policy.has_global_dispose() {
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
                });
                if let Some(unsalvageable) = deferred_unsalvageable {
                    entry["deferred_unsalvageable_actions"] = json!(unsalvageable);
                }
                entry["deferred_model_output_safe"] = json!(deferred_model_safe);
            }
            candidates_json.push(entry);

            if let Some((_, indices, _)) = rule_group_indices.iter_mut().find(|(r, _, _)| *r == chance.rule_name) {
                indices.push(idx);
            } else {
                rule_group_indices.push((chance.rule_name.clone(), vec![idx], chance_id.to_owned()));
            }

            results.retain(|id, _| !branch.reused_source_actions.contains(id));
            let tool_reuse = tree.tool_reuse_boundary(branch).map(|(id, calls)| {
                let (mut targets, mut repeated) = (HashSet::new(), HashSet::new());
                for target in calls.iter().filter_map(|call| call["id"].as_str()) {
                    if !targets.insert(target) {
                        repeated.insert(target);
                    }
                }
                (
                    id.to_owned(),
                    targets
                        .difference(&repeated)
                        .filter(|target| tree.tool_reuse_target_available(id, target))
                        .map(|target| (*target).to_owned())
                        .collect(),
                )
            });
            candidates_meta.push(CohortCandidateMeta {
                branch_id: candidate_id.clone(),
                chance_id: chance_id.to_owned(),
                rule_name: chance.rule_name.clone(),
                verdict: cached.verdict.clone(),
                match_policy_error: cached.policy_error.clone(),
                yielded: branch.yielded,
                full_acceptance_eligible,
                action_writer_conflicts,
                results,
                tool_reuse,
                model_output_eligible,
            });
        }

        let build_dispose_ctx = |r_name: Option<&str>, cid: &str| -> Result<serde_json::Map<String, Value>, Box<dyn std::error::Error>> {
            let ch = tree.chances.get(cid).ok_or("candidate Chance is missing")?;
            Ok(ContextBuilder::build(&ContextScope {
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
            }))
        };

        let mut rule_groups = Vec::with_capacity(rule_group_indices.len());
        for (rule_name, indices, rep_chance_id) in rule_group_indices {
            let ctx = build_dispose_ctx(rule_name.as_deref(), &rep_chance_id)?;
            rule_groups.push((rule_name, indices, ctx));
        }
        let global_ctx = if policy.has_global_dispose() {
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
            let out = self.evaluate(engine, policy, &mut rule_input)?;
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
            self.evaluate(engine, policy, &mut global_input)?
                .as_object()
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
            let premise_ok = meta.verdict == "compatible" && !meta.yielded;
            let intent = match action["intent"].as_str() {
                Some("Promote") if premise_ok && meta.full_acceptance_eligible => DispositionIntent::Promote {
                    notification: action["notification"].as_str().map(str::to_owned),
                },
                Some("Promote") => DispositionIntent::Discard,
                Some(intent @ ("Salvage" | "Yield")) => {
                    let is_salvage = intent == "Salvage";
                    let part = resolve_partial_acceptance(
                        &meta.results,
                        action,
                        premise_ok && is_salvage,
                        meta.tool_reuse.clone(),
                        is_salvage && meta.model_output_eligible,
                    )?;
                    if is_salvage { DispositionIntent::Salvage(part) } else { DispositionIntent::Yield(part) }
                }
                Some("Discard") => DispositionIntent::Discard,
                _ => DispositionIntent::Wait,
            };
            resolved.push(intent);
        }

        // Stage 3: Unified priority-ordered mechanical physical pruning across the parent cohort.
        let priority_tier = |intent: &DispositionIntent| -> u8 {
            match intent {
                DispositionIntent::Promote { .. } => 0,
                DispositionIntent::Salvage(p) if p.model_output.is_some() => 1,
                DispositionIntent::Salvage(p) | DispositionIntent::Yield(p)
                    if p.reuse.is_some() || p.results.iter().any(|r| !r.files.is_empty()) => 2,
                DispositionIntent::Salvage(_) | DispositionIntent::Yield(_) => 3,
                DispositionIntent::Wait => 4,
                DispositionIntent::Discard | DispositionIntent::LegacyPromote { .. } => 5,
            }
        };
        let mut order: Vec<usize> = (0..resolved.len()).collect();
        order.sort_by_key(|&idx| (priority_tier(&resolved[idx]), idx));
        let mut promote_winner: Option<String> = None;
        let mut model_output_winner_chance: Option<String> = None;
        let mut writer_branch: Option<String> = None;
        let mut accepted_actions: Vec<(usize, String)> = Vec::new();
        let mut claimed_reuse_targets = std::collections::BTreeSet::new();

        for idx in order {
            let current = std::mem::replace(&mut resolved[idx], DispositionIntent::Discard);
            resolved[idx] = match current {
                DispositionIntent::Promote { notification } if promote_winner.is_none() => {
                    let wid = candidates[idx].branch_id.clone();
                    promote_winner = Some(wid.clone());
                    writer_branch = Some(wid);
                    DispositionIntent::Promote { notification }
                }
                DispositionIntent::Salvage(mut part) | DispositionIntent::Yield(mut part)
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
                    if part.results.is_empty() { DispositionIntent::Discard } else { DispositionIntent::Salvage(part) }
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
                        DispositionIntent::Discard
                    } else {
                        DispositionIntent::Salvage(part)
                    }
                }
                DispositionIntent::Yield(mut part) => {
                    prune_partial_for_cohort(
                        idx, &mut part, &candidates, &explicit_result_ids[idx],
                        &mut writer_branch, &mut accepted_actions, &mut claimed_reuse_targets,
                    );
                    DispositionIntent::Yield(part)
                }
                DispositionIntent::Wait
                    if promote_winner.is_none()
                        && model_output_winner_chance.as_deref() != Some(candidates[idx].chance_id.as_str()) =>
                {
                    DispositionIntent::Wait
                }
                _ => DispositionIntent::Discard,
            };
        }

        let has_promote = promote_winner.is_some();
        Ok(candidates
            .into_iter()
            .zip(resolved)
            .map(|(meta, intent)| {
                let builtin_dispose = if policy.has_global_dispose() {
                    policy.builtin_dispose(None)
                } else {
                    policy.builtin_dispose(meta.rule_name.as_deref())
                };
                let premise_ok = meta.verdict == "compatible" && !meta.yielded;
                let full = matches!(intent, DispositionIntent::Promote { .. });
                let partial = matches!(intent, DispositionIntent::Salvage(_) | DispositionIntent::Yield(_));
                let accepted = premise_ok && (full || (!has_promote && matches!(intent, DispositionIntent::Salvage(_))));
                let verdict = if matches!(intent, DispositionIntent::Wait) {
                    ValidationVerdict::Wait
                } else if matches!(intent, DispositionIntent::Discard) && builtin_dispose && meta.yielded {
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
            .collect())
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
    candidate_execution: &[Value],
) -> Vec<Value> {
    let mut completed: Vec<_> = tree
        .branches
        .get(candidate_id)
        .map(|branch| &branch.action_facts)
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
            let result = fact.result.as_ref().unwrap_or(&Value::Null);
            let output_text = crate::control_plane::extract_output_text(
                result.get("content").unwrap_or(&result["payload"]),
            );
            let mut entry = json!({
                "action_id": fact.action_id,
                "timestamp_ms": fact.timestamp_ms,
                "action_kind": fact.action_kind,
                "started_at_ms": fact.started_at_ms,
                "status": fact.status,
                "exit_code": crate::control_plane::action_exit_code(result),
                "output_text": output_text,
                "result": fact.result,
                "evidence": fact.evidence,
            });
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
            .map(|entry| json!({
                "result": entry["content"],
                "output_text": crate::control_plane::extract_output_text(&entry["content"]),
            })));
    }
    candidate_results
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
}

fn resolve_partial_acceptance(
    facts: &BTreeMap<String, ResultMetadata>,
    action: &Value,
    accepted: bool,
    tool_reuse: Option<(String, HashSet<String>)>,
    model_output_eligible: bool,
) -> Result<PartialDisposition, Box<dyn std::error::Error>> {
    let PolicyPartialSelection { results, reuse_tool_result, model_output } = PolicyPartialSelection::deserialize(action)?;
    if model_output.is_some() && (!model_output_eligible || reuse_tool_result.is_some()) {
        return Err("invalid model output handoff at the current Authority boundary".into());
    }
    let mut results = results.into_iter().map(|PolicyPartResult { id, files, notification }| {
        let notification_only = files.as_ref().is_some_and(Vec::is_empty);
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
        Ok::<_, &str>(NotifiedResult { id, files, notification })
    }).collect::<Result<Vec<_>, _>>()?;
    let reuse = if let Some(mut mappings) = reuse_tool_result {
        let Some((model_action_id, targets)) = tool_reuse else {
            return Err("invalid tool reuse at the current Authority boundary".into());
        };
        for mapping in &mut mappings {
            if !targets.contains(&mapping.target_action_id)
                || !facts.get(&mapping.source_action_id).is_some_and(|fact| {
                    fact.kind == ActionKind::ToolExecution
                        && matches!(fact.status, ActionStatus::Succeeded | ActionStatus::Failed)
                        && fact.has_result
                })
            {
                return Err("invalid tool reuse at the current Authority boundary".into());
            }
            if !results.iter().any(|result| result.id == mapping.source_action_id) {
                let fact = &facts[&mapping.source_action_id];
                let files = fact.default_files.as_ref().map_err(|reason| *reason)?.iter().map(|path| {
                    path.to_str().map(str::to_owned).ok_or("result file is not valid UTF-8")
                }).collect::<Result<_, _>>()?;
                results.push(NotifiedResult {
                    id: mapping.source_action_id.clone(), files,
                    notification: "Matching tool result transferred.".into(),
                });
            }
            mapping.model_action_id = Some(model_action_id.clone());
        }
        Some(mappings)
    } else {
        None
    };
    Ok(PartialDisposition { results, reuse, model_output })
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
    let mut observations = candidate_results(tree, parent, &[]);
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
    let branch_view = branch.map(|record| {
        let mut value = json!(record);
        let (status, blocked_reason) = record.status.status_fields();
        if let Some(obj) = value.as_object_mut() {
            obj.insert("status".into(), json!(status));
            obj.insert("blocked_reason".into(), json!(blocked_reason));
        }
        value
    });
    json!({
        "branch": branch_view,
        "yielded": branch.is_some_and(|branch| branch.yielded),
        "yielded_action_ids": branch.map(|branch| &branch.yielded_action_ids),
        "reused_source_actions": branch.map(|branch| &branch.reused_source_actions),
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
            let source_writes_files = part
                .results
                .iter()
                .any(|r| r.id == m.source_action_id && !r.files.is_empty());
            let conflicts_writer = writer_branch
                .as_deref()
                .is_some_and(|w| w != branch_id && candidates[idx].conflicts_with(&m.source_action_id, w));
            let keep = !(source_writes_files && !can_write)
                && !conflicts_writer
                && claimed_reuse_targets.insert(m.target_action_id.clone());
            if !keep {
                stripped_reuse_sources.insert(m.source_action_id.clone());
            }
            keep
        });
        if !reuses.is_empty() {
            part.reuse = Some(reuses);
        }
    }

    part.results.retain(|r| {
        let auto_only_for_stripped_reuse =
            stripped_reuse_sources.contains(&r.id) && !explicit_ids.contains(&r.id);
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
            accepted_actions.push((idx, m.source_action_id.clone()));
        }
    }
}

fn build_candidate_facts_view<'a>(
    tree: &'a SpeculativeTree,
    branch: &'a crate::control_plane::speculative_tree::BranchRecord,
    chance_id: Option<&str>,
    operation_id: &str,
    proposal: &ProposalRecord,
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
    let deferred_post = chance_id.and_then(|cid| tree.deferred_fork_post_writes(cid));
    let (mut deferred_model_safe, mut deferred_unsalvageable) = (true, None);
    if let Some((ref w_post, complete_post)) = deferred_post {
        let (unsalvageable, model_safe) = branch.progress.deferred_reuse(w_post, complete_post);
        deferred_model_safe = model_safe && branch.active_actions.is_empty();
        deferred_unsalvageable = Some(unsalvageable);
    }
    let full_eligible = !branch.reattached && !branch.preempted && tree.transfer_target(branch, false).is_some();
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


#[cfg(test)]
mod overlap_tests {
    use super::{
        ActionKind, ActionStatus, FreshnessInputs, ResultMetadata, compute_action_freshness,
        conflict::{ActionPathEntry, AuthorityWriteSummary, matching_overlaps},
        resolve_partial_acceptance,
    };

    fn path_set(items: &[&str]) -> BTreeSet<String> {
        items.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn action_freshness_tracks_direct_unchanged_and_forward_taint() {
        let inputs = FreshnessInputs {
            action_ids: vec!["a1".into(), "a2".into(), "a3".into()],
            action_reads: vec![
                ActionPathEntry { action_id: "a1".into(), paths: path_set(&["/work/a.py"]), ..Default::default() },
                ActionPathEntry { action_id: "a2".into(), paths: path_set(&["/work/b.py"]), ..Default::default() },
                ActionPathEntry { action_id: "a3".into(), paths: path_set(&["/work/c.py"]), ..Default::default() },
            ],
            action_writes: vec![
                ActionPathEntry {
                    action_id: "a1".into(),
                    paths: path_set(&["/work/b.py"]),
                    published_paths: path_set(&["/work/b.py"]),
                    ..Default::default()
                },
            ],
            authority_writes: AuthorityWriteSummary {
                available: true,
                paths: path_set(&["/work/a.py"]),
                truncated: false,
            },
        };

        let tainted = compute_action_freshness(&inputs, &[], &[], &[]);
        assert_eq!(tainted["available"], json!(true));
        assert_eq!(tainted["statuses"]["a1"], json!("tainted"));
        assert_eq!(tainted["statuses"]["a2"], json!("tainted"));
        assert_eq!(tainted["statuses"]["a3"], json!("fresh"));

        let cleared = compute_action_freshness(&inputs, &["/work/a.py".into()], &[], &[]);
        assert_eq!(cleared["statuses"]["a1"], json!("fresh"));
        assert_eq!(cleared["statuses"]["a2"], json!("fresh"));
        assert_eq!(cleared["statuses"]["a3"], json!("fresh"));
    }
    use serde_json::json;
    use std::collections::{BTreeMap, BTreeSet};

    #[test]
    fn explicit_empty_files_skip_side_products() {
        let facts = BTreeMap::from([("source".into(), ResultMetadata {
            kind: ActionKind::ToolExecution, status: ActionStatus::Succeeded,
            has_result: true,
            default_files: Ok(vec!["/work/cache".into()]),
            allowed_files: Ok(BTreeSet::from(["/work/cache".into(), "/tmp/scratch".into()])),
        })]);
        let boundary = || Some(("model-2".into(), ["target".into()].into_iter().collect()));
        let mut action = json!({
            "intent":"Yield", "results":[{"id":"source","files":[],"notification":"reused"}],
            "reuse_tool_result":[{"source_action_id":"source","target_action_id":"target"}]
        });
        let part = resolve_partial_acceptance(&facts, &action, false, boundary(), false).unwrap();
        assert!(part.results[0].files.is_empty());
        assert_eq!(part.reuse.unwrap()[0].model_action_id.as_deref(), Some("model-2"));
        assert!(resolve_partial_acceptance(&facts, &action, false, Some(("model-2".into(), Default::default())), false).is_err());
        assert!(resolve_partial_acceptance(&BTreeMap::new(), &action, false, boundary(), false).is_err());
        action["results"][0]["files"] = json!(["/work/other"]);
        assert!(resolve_partial_acceptance(&facts, &action, false, boundary(), false).is_err());
        action["results"][0].as_object_mut().unwrap().remove("files");
        let part = resolve_partial_acceptance(&facts, &action, false, boundary(), false).unwrap();
        assert_eq!(part.results[0].files, ["/work/cache"]);
        action.as_object_mut().unwrap().remove("reuse_tool_result");
        action["results"][0]["files"] = json!([]);
        let part = resolve_partial_acceptance(&facts, &action, false, boundary(), false).unwrap();
        assert!(part.results[0].files.is_empty());
    }

    #[test]
    fn partial_acceptance_validates_subset_and_defaults_none_to_published_mounts() {
        let facts = BTreeMap::from([
            ("mixed".into(), ResultMetadata {
                kind: ActionKind::ToolExecution,
                status: ActionStatus::Succeeded,
                has_result: true,
                default_files: Ok(vec!["/work/a.rs".into(), "/work/b.rs".into()]),
                allowed_files: Ok(BTreeSet::from([
                    "/work/a.rs".into(),
                    "/work/b.rs".into(),
                    "/tmp/rustc/rmeta".into(),
                ])),
            }),
            ("tmp_only".into(), ResultMetadata {
                kind: ActionKind::ToolExecution,
                status: ActionStatus::Succeeded,
                has_result: true,
                default_files: Ok(vec![]),
                allowed_files: Ok(BTreeSet::from(["/tmp/out.json".into()])),
            }),
            ("truncated".into(), ResultMetadata {
                kind: ActionKind::ToolExecution,
                status: ActionStatus::Succeeded,
                has_result: true,
                default_files: Err("action write tracking was truncated"),
                allowed_files: Err("action write tracking was truncated"),
            }),
        ]);

        // files omitted -> strictly publish: true written files (tmp_only -> [])
        let omitted = resolve_partial_acceptance(
            &facts,
            &json!({"results": [
                {"id": "mixed", "notification": "ok"},
                {"id": "tmp_only", "notification": "ok"}
            ]}),
            false,
            None,
            false,
        ).unwrap();
        assert_eq!(omitted.results[0].files, vec!["/work/a.rs", "/work/b.rs"]);
        assert!(omitted.results[1].files.is_empty());

        // Proper subset of published files OR explicit opt-in of /tmp file succeeds
        let subset = resolve_partial_acceptance(
            &facts,
            &json!({"results": [
                {"id": "mixed", "files": ["/work/a.rs"], "notification": "sub"},
                {"id": "tmp_only", "files": ["/tmp/out.json"], "notification": "tmp"}
            ]}),
            false,
            None,
            false,
        ).unwrap();
        assert_eq!(subset.results[0].files, vec!["/work/a.rs"]);
        assert_eq!(subset.results[1].files, vec!["/tmp/out.json"]);

        // Non-subset or duplicate file is rejected
        assert!(resolve_partial_acceptance(
            &facts,
            &json!({"results": [{"id": "mixed", "files": ["/work/unwritten.rs"], "notification": "bad"}]}),
            false,
            None,
            false,
        ).is_err());
        assert!(resolve_partial_acceptance(
            &facts,
            &json!({"results": [{"id": "mixed", "files": ["/work/a.rs", "/work/a.rs"], "notification": "dup"}]}),
            false,
            None,
            false,
        ).is_err());

        // Truncated action rejects non-empty files and None, but allows explicit []
        assert!(resolve_partial_acceptance(
            &facts,
            &json!({"results": [{"id": "truncated", "files": ["/work/a.rs"], "notification": "bad"}]}),
            false,
            None,
            false,
        ).is_err());
        let empty_on_truncated = resolve_partial_acceptance(
            &facts,
            &json!({"results": [{"id": "truncated", "files": [], "notification": "stdout only"}]}),
            false,
            None,
            false,
        ).unwrap();
        assert!(empty_on_truncated.results[0].files.is_empty());
    }

    #[test]
    fn action_freshness_taints_reads_of_unclosed_ephemeral_mount_writes() {
        let inputs = FreshnessInputs {
            action_ids: vec!["a1".into(), "a2".into()],
            action_reads: vec![
                ActionPathEntry { action_id: "a1".into(), paths: path_set(&["/tmp/out.json"]), ..Default::default() },
                ActionPathEntry {
                    action_id: "a2".into(),
                    paths: path_set(&["/work/clean.py"]),
                    dir_listings: path_set(&["/work"]),
                    ..Default::default()
                },
            ],
            action_writes: vec![],
            authority_writes: AuthorityWriteSummary {
                available: true,
                paths: path_set(&["/tmp/out.json"]),
                truncated: false,
            },
        };
        let out = compute_action_freshness(&inputs, &[], &[], &[]);
        assert_eq!(out["statuses"]["a1"], json!("tainted"));
        assert_eq!(out["statuses"]["a2"], json!("fresh"));
    }

    #[test]
    fn separates_exact_file_and_direct_dir_overlaps() {
        let read_paths = path_set(&["/workspace/src/foo.py", "/workspace/vendor/"]);
        let dir_listings = path_set(&["/workspace/src", "/workspace"]);
        let writes = path_set(&[
            "/workspace/src/foo.py",
            "/workspace/src/bar.py",
            "/workspace/vendor/dep.py",
            "/workspace/other/x.py",
        ]);

        let (files, dirs) = matching_overlaps(&read_paths, &dir_listings, &writes);
        assert_eq!(files, vec!["/workspace/src/foo.py"]);
        // /workspace/src is direct parent of foo.py & bar.py; /workspace is NOT direct parent of any write.
        assert_eq!(dirs, vec!["/workspace/src"]);
    }

    #[test]
    fn action_freshness_respects_policy_ignore_globs_without_exempting_git_state() {
        let inputs = FreshnessInputs {
            action_ids: vec!["a1".into(), "a2".into()],
            action_reads: vec![
                ActionPathEntry { action_id: "a1".into(), paths: path_set(&["/work/__pycache__/mod.cpython-311.pyc"]), ..Default::default() },
                ActionPathEntry { action_id: "a2".into(), paths: path_set(&["/work/.git/objects/ab/cd"]), ..Default::default() },
            ],
            action_writes: vec![],
            authority_writes: AuthorityWriteSummary {
                available: true,
                paths: path_set(&[
                    "/work/__pycache__/mod.cpython-311.pyc",
                    "/work/.git/objects/ab/cd",
                ]),
                truncated: false,
            },
        };
        let default_out = compute_action_freshness(&inputs, &[], &[], &[]);
        assert_eq!(default_out["statuses"]["a1"], "tainted");
        assert_eq!(default_out["statuses"]["a2"], "tainted");

        let globs = vec!["**/__pycache__/**".to_owned(), "**/.pytest_cache/**".to_owned()];
        let filtered_out = compute_action_freshness(&inputs, &[], &[], &globs);
        assert_eq!(filtered_out["statuses"]["a1"], "fresh");
        assert_eq!(filtered_out["statuses"]["a2"], "tainted");
    }
}
