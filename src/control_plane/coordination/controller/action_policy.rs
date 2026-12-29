use super::super::policy_eval::{ActionDecision, ActionTrace};
use super::*;
use crate::control_plane::policy::ToolEffectRules;
use crate::control_plane::speculative_tree::BranchStatus;

pub(in crate::control_plane::coordination) struct ActionInput {
    request: BeforeActionRequest,
    extent: Option<([bool; 2], Option<PolicyInput>)>,
    effect: Option<(ToolEffectRules, PolicyInput)>,
    admit: Option<Vec<(String, AdmitRule)>>,
}

enum AdmitRule {
    StaticMismatch,
    Declarative,
    Python(PolicyInput),
}

impl SpeculationCoordinator {
    pub(in crate::control_plane::coordination) fn prepare_action(
        tree: &SpeculativeTree,
        policy: &CompiledPolicy,
        capabilities: &RuntimeCapabilities,
        request: &BeforeActionRequest,
        is_recheck: bool,
        now_ms: u64,
        only: Option<ActionDecision>,
    ) -> Result<ActionInput, String> {
        let id = request.branch_id.as_str();
        let branch = tree.branch(id).map_err(|error| error.to_string())?;
        let candidate = branch.role == BranchRole::Candidate;
        let rule = if candidate { tree.branch_rule_name(id) } else { None };
        let tool = request.action_kind == ActionKind::ToolExecution;
        let includes = |decision| only.is_none_or(|only| only == decision);
        let input = |decision, rule, mut payload: Value| {
            payload["context"] = json!(ContextBuilder::build_at(
                &ContextScope {
                    tree,
                    policy,
                    decision,
                    rule_name: rule,
                    branch_id: Some(id),
                    parent_branch_id: tree.chance_parent(branch),
                    chance_id: branch.chance_id.as_deref(),
                    operation_id: is_recheck.then_some(request.action_id.as_str()),
                    request: Some(request),
                    runtime_capabilities: Some(capabilities),
                    authority_outcome: None,
                    candidate_id: None,
                },
                now_ms
            ));
            PolicyInput::new(decision, Some(id), rule, payload)
        };
        let steps = branch.progress.steps_completed;
        let extent = (!is_recheck
            && includes(ActionDecision::Extent)
            && candidate
            && !matches!(branch.status, BranchStatus::Blocked(_)))
        .then(|| {
            let (limits, custom) = rule
                .and_then(|rule| policy.before_action_extent(rule, steps, request.action_kind))
                .unwrap_or_default();
            let python = (custom && !limits.contains(&true)).then(|| {
                input(
                    Decision::Extent,
                    rule,
                    json!({
                        "progress": {"steps_completed": steps, "phase": request.action_kind},
                    }),
                )
            });
            (limits, python)
        });
        let effect = (!is_recheck && includes(ActionDecision::Effect) && tool).then(|| {
            let (mut rules, _) = policy.effect_rules(rule, capabilities.effect_protection);
            if candidate && rule.is_none() {
                rules.block_detail = Some("Candidate has no bound effect rules");
            }
            (rules, input(Decision::Effect, rule, json!({
                "effect": {"kind": request.action_kind, "tool": request.name, "arguments": request.arguments},
            })))
        });
        let admit = (includes(ActionDecision::Admit) && (is_recheck ||
            (request.policy_digest.is_some() && request.admit && !branch.yielded))).then(|| {
            let kind = if tool { json!(request.name) } else { json!(request.action_kind) };
            policy.admit_rules(request.action_kind, &request.name, branch.assumption_set.len())
                .map(|(rule, matched)| {
                    let binding = match matched {
                        None => AdmitRule::StaticMismatch,
                        Some(false) => AdmitRule::Declarative,
                        Some(true) => AdmitRule::Python(input(Decision::AdmitCheck, Some(rule), json!({
                            "op": {"kind": kind, "name": request.name, "arguments": request.arguments,
                                "action_id": request.action_id, "branch_id": id,
                                "authority": !candidate, "predicting": false},
                        }))),
                    };
                    (rule.to_owned(), binding)
                }).collect()
        });
        Ok(ActionInput {
            request: request.clone(),
            extent,
            effect,
            admit,
        })
    }

    fn stage(&self, stage: &str, value: impl FnOnce() -> Value) {
        if let Some(trace) = self.settlement_trace.borrow_mut().as_mut() {
            trace.stage(stage, value());
        }
    }

    fn action_boundary<T: serde::Serialize>(
        &self,
        decision: ActionDecision,
        execute: impl FnOnce() -> io::Result<T>,
    ) -> io::Result<T> {
        if self.settlement_trace.borrow().is_none() {
            return execute();
        }
        let prior_state = self.state_updates.borrow().clone();
        let start = self
            .settlement_trace
            .borrow()
            .as_ref()
            .unwrap()
            .answers
            .len();
        let result = execute();
        match &result {
            Ok(outcome) => self.stage("outcome", || json!(outcome)),
            Err(error) => self.stage("error", || json!(error.to_string())),
        }
        let mut trace = self.settlement_trace.borrow_mut();
        let trace = trace.as_mut().unwrap();
        let answers = trace.answers.split_off(start);
        trace.actions.push(ActionTrace {
            decision,
            prior_state,
            answers,
        });
        result
    }

    pub(super) fn perform_before_action(
        &self,
        policy: &CompiledPolicy,
        engine: &PolicyEngine,
        input: ActionInput,
    ) -> io::Result<ControlResult> {
        use BeforeActionOutcome::*;
        let ActionInput {
            request,
            extent,
            effect,
            admit,
        } = input;
        if let Some(([max_steps, stop_at], python)) = extent {
            let outcome = self.action_boundary(ActionDecision::Extent, || {
                let stopped = if max_steps || stop_at {
                    self.stage(
                        "hard_limit",
                        || json!({"max_steps": max_steps, "stop_at": stop_at}),
                    );
                    true
                } else if let Some(mut input) = python {
                    let output = self.evaluate(engine, policy, &mut input)?;
                    self.stage("python", || output.clone());
                    output == "stop"
                } else {
                    false
                };
                Ok(if stopped {
                    Suspend {
                        reason: BlockedReason::ExtentReached,
                        detail: None,
                    }
                } else {
                    Allow
                })
            })?;
            if outcome != Allow {
                return Ok(ControlResult::BeforeAction(outcome));
            }
        }
        if let Some((rules, input)) = effect {
            let outcome = self.action_boundary(ActionDecision::Effect, || {
                self.evaluate_tool_effect(policy, engine, &request.name, rules, input)
            })?;
            if outcome != Allow {
                return Ok(ControlResult::BeforeAction(outcome));
            }
        }
        let Some(admit) = admit else { return Ok(ControlResult::BeforeAction(Allow)) };
        // Record the evaluation error before the tree decides whether to let the action run.
        let result = self.action_boundary(ActionDecision::Admit, || {
            self.evaluate_admit(policy, engine, &request, admit, false)
        });
        Ok(match result {
            Ok(outcome) => ControlResult::BeforeAction(outcome),
            Err(error) => ControlResult::AdmitFailed(error.to_string()),
        })
    }

    fn evaluate_tool_effect(
        &self,
        policy: &CompiledPolicy,
        engine: &PolicyEngine,
        name: &str,
        rules: ToolEffectRules,
        mut input: PolicyInput,
    ) -> io::Result<BeforeActionOutcome> {
        use BeforeActionOutcome::*;
        let declared = rules.tools.get(name).copied();
        let mut detail = None;
        let mode = if declared == Some(EffectMode::Deny) {
            EffectMode::Deny
        } else if let Some(reason) = rules.block_detail {
            detail = Some(reason.into());
            EffectMode::Block
        } else if let Some(mode) = declared {
            mode
        } else if rules.custom {
            let result = self.evaluate(engine, policy, &mut input)?;
            detail = result["reason"].as_str().map(str::to_owned);
            match result["mode"].as_str() {
                Some("allow") => EffectMode::Allow,
                Some("deny") => EffectMode::Deny,
                Some("block") => EffectMode::Block,
                Some("simulate") => EffectMode::Simulate,
                _ => rules.default,
            }
        } else {
            rules.default
        };
        self.stage("mode", || json!(mode));
        Ok(match mode {
            EffectMode::Deny => Deny {
                reason: detail.unwrap_or_else(|| "Effect denied by Policy".into()),
            },
            EffectMode::Allow => Allow,
            EffectMode::Simulate if rules.eec => Simulate,
            EffectMode::Simulate => Suspend {
                reason: BlockedReason::EffectGate,
                detail: Some("Runtime has no Service Adapters".into()),
            },
            EffectMode::Block => Suspend {
                reason: BlockedReason::EffectGate,
                detail,
            },
        })
    }

    fn evaluate_admit(
        &self,
        policy: &CompiledPolicy,
        engine: &PolicyEngine,
        request: &BeforeActionRequest,
        rules: Vec<(String, AdmitRule)>,
        is_recheck: bool,
    ) -> io::Result<BeforeActionOutcome> {
        use BeforeActionOutcome::*;
        self.stage("rule_order", || {
            json!(rules.iter().map(|(rule, _)| rule).collect::<Vec<_>>())
        });
        let mut min_recheck: Option<u64> = None;
        for (rule_name, binding) in rules {
            match binding {
                AdmitRule::StaticMismatch => self.stage(
                    "rule",
                    || json!({"name":rule_name,"status":"static_mismatch"}),
                ),
                AdmitRule::Declarative if is_recheck => self.stage(
                    "rule",
                    || json!({"name":rule_name,"status":"not_rechecked"}),
                ),
                AdmitRule::Declarative => {
                    self.stage("rule", || json!({"name":rule_name,"status":"declarative"}));
                    return Ok(Admit { rule_name, recheck_after_ms: None });
                }
                AdmitRule::Python(mut input) => {
                    self.stage("rule", || json!({"name":rule_name,"status":"python"}));
                    let result = self.evaluate(engine, policy, &mut input)?;
                    let (admitted, recheck_after_ms) = parse_admit_result(&result);
                    self.stage("python", || json!({"admitted":admitted,"recheck_after_ms":recheck_after_ms,"fork_trigger":result.get("fork_trigger")}));
                    if admitted {
                        if !is_recheck
                            && let Some(raw) = result.get("fork_trigger")
                            && let Ok(trigger) = serde_json::from_value::<
                                crate::protocol::contract::ForkTrigger,
                            >(raw.clone())
                            && trigger.is_valid()
                        {
                            return Ok(AdmitDeferred { rule_name, trigger });
                        }
                        return Ok(Admit { rule_name, recheck_after_ms });
                    }
                    if (is_recheck || request.action_kind == ActionKind::ModelInference)
                        && let Some(delay) = recheck_after_ms
                    {
                        min_recheck = Some(min_recheck.map_or(delay, |prev| prev.min(delay)));
                    }
                }
            }
        }
        Ok(min_recheck.map_or(Allow, |recheck_after_ms| Defer { recheck_after_ms }))
    }

    pub(super) fn perform_mid_inference_admit(
        &self,
        policy: &CompiledPolicy,
        engine: &PolicyEngine,
        input: ActionInput,
    ) -> io::Result<MidInferenceAdmitOutcome> {
        self.action_boundary(ActionDecision::Admit, || {
            Ok(
                match self.evaluate_admit(
                    policy,
                    engine,
                    &input.request,
                    input.admit.unwrap_or_default(),
                    true,
                )? {
                    BeforeActionOutcome::Admit { rule_name, recheck_after_ms } => {
                        MidInferenceAdmitOutcome::Admit { rule_name, recheck_after_ms }
                    }
                    BeforeActionOutcome::Defer { recheck_after_ms } => {
                        MidInferenceAdmitOutcome::Defer { recheck_after_ms }
                    }
                    _ => MidInferenceAdmitOutcome::GiveUp,
                },
            )
        })
    }

    pub(in crate::control_plane::coordination) fn replay_action(
        &self,
        policy: &CompiledPolicy,
        engine: &PolicyEngine,
        input: ActionInput,
        is_recheck: bool,
        prior_state: BTreeMap<String, serde_json::Map<String, Value>>,
    ) {
        *self.state_updates.borrow_mut() = prior_state;
        if is_recheck {
            let _ = self.perform_mid_inference_admit(policy, engine, input);
        } else {
            let _ = self.perform_before_action(policy, engine, input);
        }
    }
}
