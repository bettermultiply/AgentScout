use std::{
    env,
    io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, atomic::AtomicBool},
    time::{Duration, Instant},
};

use serde_json::{Value, json};

use super::compile::{
    Binding, CANDIDATE_FIELDS, CompiledPolicy, DisposeBinding, EffectBinding, ExtentBinding,
    LaunchBinding, LaunchMode, MatchBinding, PredictBinding, RebalanceBinding, SelectBinding,
};
use super::decision::Decision;
use super::validation::{check_json, evaluation_result, invalid, nonnegative_usize, require, validate_data, validate_result};
use super::worker::Worker;

type CompleteModel<'a> = dyn FnMut(&Value, Instant) -> io::Result<Value> + 'a;

/// The caller supplies the grant and a completion callback that honors the deadline and cancellation.
pub struct ModelCapability<'a> {
    pub models: &'a [String],
    pub requests: usize,
    pub complete: &'a mut CompleteModel<'a>,
    pub cancelled: Option<&'a AtomicBool>,
    pub timeout: Option<Duration>,
}

pub struct PolicyEngine {
    pub(super) python: PathBuf,
    pub(super) timeout: Duration,
    pub(super) worker: Mutex<Option<(String, Arc<Worker>)>>,
}

impl Default for PolicyEngine {
    fn default() -> Self {
        Self {
            python: env::var_os("ASCOUT_POLICY_PYTHON")
                .map(PathBuf::from)
                .unwrap_or_else(|| {
                    if Path::new("/usr/bin/python3").is_file() {
                        "/usr/bin/python3".into()
                    } else {
                        "python3".into()
                    }
                }),
            timeout: Duration::from_secs(5),
            worker: Mutex::default(),
        }
    }
}

impl PolicyEngine {
    pub fn new(python: PathBuf, timeout: Duration) -> io::Result<Self> {
        require(python.is_absolute(), "Python path must be absolute")?;
        require(
            !timeout.is_zero() && timeout <= Duration::from_secs(300),
            "timeout must be within 0..300 seconds",
        )?;
        Ok(Self {
            python,
            timeout,
            worker: Mutex::default(),
        })
    }

    pub fn evaluate(
        &self,
        policy: &CompiledPolicy,
        decision: Decision,
        rule_name: Option<&str>,
        data: &Value,
        mut capability: Option<ModelCapability<'_>>,
    ) -> io::Result<Value> {
        let binding = policy.binding(decision, rule_name)
            .ok_or_else(|| invalid(format!("missing Policy Decision {}", decision.route(rule_name))))?;
        validate_data(decision, binding, data)?;
        if let Some(result) = declarative_decision(binding, data) {
            return Ok(result);
        }
        let deadline = Instant::now() + capability.as_ref().and_then(|grant| grant.timeout).unwrap_or(self.timeout);
        let cancelled = capability.as_ref().and_then(|grant| grant.cancelled);
        let route = decision.route(rule_name);
        let request = if capability.is_some() {
            json!({"decision": route, "data": data, "capabilities": true})
        } else {
            json!({"decision": route, "data": data})
        };
        let result = self.worker(policy)?.evaluate(
            request,
            deadline,
            &mut |request| {
                let grant = capability.as_mut().ok_or_else(|| invalid("Policy capability denied"))?;
                let provider = request["provider"]
                    .as_str()
                    .ok_or_else(|| invalid("invalid provider"))?;
                let model = request["model"]
                    .as_str()
                    .ok_or_else(|| invalid("invalid model"))?;
                let prompt = request["prompt"]
                    .as_str()
                    .ok_or_else(|| invalid("invalid prompt"))?;
                let tokens = request["max_tokens"].as_u64().unwrap_or(0);
                if grant.requests == 0 {
                    return Err(invalid("Policy request budget exhausted"));
                }
                if std::time::Instant::now() >= deadline {
                    return Err(invalid("Policy deadline exceeded"));
                }
                if prompt.len() > 131072 {
                    return Err(invalid("Policy prompt exceeds 128 KiB limit"));
                }
                if tokens == 0 || tokens > 1024 {
                    return Err(invalid("Policy max_tokens must be between 1 and 1024"));
                }
                if !grant.models.contains(&format!("{provider}/{model}")) {
                    return Err(invalid("Policy model is not granted"));
                }
                grant.requests -= 1;
                (grant.complete)(request, deadline)
            },
            cancelled,
        )?;
        finish_evaluation(decision, binding, data, result)
    }

    pub(super) fn clear_worker(slot: &mut Option<(String, Arc<Worker>)>) -> io::Result<()> {
        if slot
            .as_ref()
            .is_some_and(|(_, worker)| Arc::strong_count(worker) != 1)
        {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "another Policy is evaluating",
            ));
        }
        *slot = None;
        Ok(())
    }

    fn worker(&self, policy: &CompiledPolicy) -> io::Result<Arc<Worker>> {
        let mut slot = self.worker.lock().unwrap();
        if let Some((digest, worker)) = slot.as_ref()
            && digest == policy.digest()
            && worker.alive()
        {
            return Ok(Arc::clone(worker));
        }
        Self::clear_worker(&mut slot)?;
        let worker = Arc::new(Worker::start(&policy.manifest(false), &self.python)?);
        *slot = Some((policy.digest.clone(), Arc::clone(&worker)));
        Ok(worker)
    }
}

fn declarative_decision(binding: &Binding, data: &Value) -> Option<Value> {
    match binding {
        Binding::Rebalance(RebalanceBinding::Disabled(_)) => Some(json!([])),
        Binding::Match(MatchBinding::Exact { exact }) => {
            let authority = &data["match_context"]["authority"];
            let candidate = &data["match_context"]["candidate"];
            let outcome = data.get("outcome").unwrap_or(&authority["result"]);
            Some(exact.evaluate(&data["proposal"]["payload"], &candidate["tool_calls"],
                outcome, &data["evidence"], &authority["tool_calls"],
                authority["status"] == "failed" || (*exact == super::ExactMatch::ToolCalls
                    && data["proposal"]["payload"].is_null() && candidate["status"] == "failed")))
        }
        Binding::Effect(effect) => {
            let tool = data["effect_descriptor"]["tool"].as_str();
            let mode = match effect {
                EffectBinding::Mode(mode) => Some(*mode),
                EffectBinding::Builtin(options) => Some(tool.and_then(|tool| options.tools.get(tool).copied())
                    .or(options.default).unwrap_or_default()),
                EffectBinding::Python(binding) => tool.and_then(|tool| binding.options.tools.get(tool).copied()),
            };
            mode.map(|mode| json!({"mode": mode}))
        }
        Binding::Launch(LaunchBinding::Mode(mode)) => Some(json!(*mode == LaunchMode::Eager)),
        Binding::Predict(PredictBinding::Draft { draft }) => {
            let mut draft = draft.clone();
            if draft.get("provenance").is_none() {
                draft["provenance"] = json!({});
            }
            draft["provenance"].as_object_mut().unwrap().entry("source")
                .or_insert_with(|| json!("draft_model"));
            Some(json!({"generation":"batch", "proposals":[draft]}))
        }
        Binding::Dispose(DisposeBinding::Mode(_)) => {
            let actions = match data["resolution"].as_str() {
                Some("extent_reached") => json!([]),
                Some("accepted") => json!([{"intent": "Promote"}]),
                _ => json!([{"intent": "Discard"}]),
            };
            Some(json!({"actions": actions}))
        }
        Binding::Extent(extent) => {
            let limits = extent.limits();
            let state = &data["process_state"];
            if limits.max_steps.is_some_and(|max| state["steps_completed"].as_u64().is_some_and(|steps| steps >= max))
                || limits.stop_at.is_some_and(|phase| state["phase"] == json!(phase)) {
                Some(json!("stop"))
            } else {
                matches!(extent, ExtentBinding::Builtin(_)).then(|| json!("continue"))
            }
        }
        Binding::Select(SelectBinding::Builtin { max_active_candidates, order }) => {
            let active = nonnegative_usize(&data["scheduling_context"]["active_candidate_count"]).unwrap();
            let frontier = data["frontier_view"].as_array().unwrap().iter().map(|chance| (
                nonnegative_usize(&chance["assumption_depth"]).unwrap(), chance["chance_id"].clone(),
            )).collect();
            Some(Value::Array(order.unwrap_or_default().select(frontier, max_active_candidates.saturating_sub(active)).collect()))
        }
        _ => None,
    }
}

fn finish_evaluation(decision: Decision, binding: &Binding, data: &Value, mut output: Value) -> io::Result<Value> {
    check_json(&output, 0)?;
    let result = evaluation_result(data, &mut output)?;
    if let Binding::Predict(PredictBinding::Python(binding)) = binding
        && let Some(proposals) = result.get_mut("proposals").and_then(Value::as_array_mut) {
        for proposal in proposals.iter_mut().filter_map(Value::as_object_mut) {
            for (key, value) in &binding.options.defaults {
                if !proposal.contains_key(key) {
                    proposal.insert(key.clone(), value.clone());
                }
            }
        }
    }
    validate_result(decision, data, result)?;
    match binding {
        Binding::Predict(PredictBinding::Python(_)) => {
            if let Some(proposals) = result.get_mut("proposals").and_then(Value::as_array_mut) {
                for proposal in proposals.iter_mut().filter_map(Value::as_object_mut) {
                    for key in CANDIDATE_FIELDS {
                        if proposal.get(key).is_some_and(Value::is_null) {
                            proposal.remove(key);
                        }
                    }
                }
            }
        }
        Binding::Select(select) if let Some(max) = select.max_active_candidates() => {
            let active = nonnegative_usize(&data["scheduling_context"]["active_candidate_count"]).unwrap();
            result.as_array_mut().unwrap().truncate(max.saturating_sub(active));
        }
        _ => {}
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use crate::control_plane::policy::compile::PolicyRecord;

    #[test]
    fn exact_matches_and_disabled_rebalance_work_without_python_after_resume() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("policy.yaml");
        let source = include_str!("../../../assets/policy/nle/policy.yaml");
        let start = source.find("    match:\n").unwrap();
        let end = start + source[start..].find("    dispose:").unwrap();
        let rule = source.split_once("  - name: movement\n").unwrap().1;
        let rules = format!("{}    match: {{exact: tool_calls}}\n{}", &source[..start], &source[end..]);
        let output_rule = format!("  - name: output\n{}    match: {{exact: tool_output}}\n{}",
            rule.split_once("    match:\n").unwrap().0, &source[end..]);
        let yaml = format!("{rules}{output_rule}").replace("effect: block", "effect: {tools: {read: allow}, default: deny}");
        fs::write(&path, yaml).unwrap();
        fs::write(dir.path().join("decisions.py"), include_str!("../../../assets/policy/nle/decisions.py")).unwrap();
        let compiler = PolicyEngine::default();
        let original = compiler.compile(&path).unwrap();
        assert_eq!(original.shared_script().unwrap(), "");
        original.record(&path).unwrap().save(dir.path()).unwrap();
        let changed = format!("{source}  - name: output\n{rule}");
        fs::write(&path, changed).unwrap();
        let mut resumed = compiler.compile(&path).unwrap();
        resumed.apply_parameters(&PolicyRecord::read(dir.path()).unwrap().unwrap()).unwrap();
        assert_eq!(resumed.instrumentation_rules(Default::default()), original.instrumentation_rules(Default::default()));
        let engine = PolicyEngine::new(dir.path().join("missing-python"), Duration::from_secs(1)).unwrap();
        assert_eq!(engine.evaluate(&resumed, Decision::Rebalance, None,
            &json!({"active_view":[{"branch_id":"candidate"}], "paused_view":[], "scheduling_context":{}}), None).unwrap(), json!([]));
        let expected = json!([{"id":"left", "name":"read", "arguments":{"path":"a", "options":{"x":1,"y":2}}}]);
        let actual: Value = serde_json::from_str(r#"[{"name":"read","arguments":{"options":{"y":2,"x":1},"path":"a"},"id":"right"}]"#).unwrap();
        let check = |name, payload, candidate, result, evidence, verdict| {
            let data = json!({"proposal":{"payload":payload}, "evidence":evidence,
                "match_context":{"candidate":{"tool_calls":candidate},"authority":{"result":result}}});
            assert_eq!(engine.evaluate(&resumed, Decision::Match, Some(name), &data, None).unwrap(), json!({"verdict":verdict}));
        };
        check("movement", json!({"tool_calls":expected}), Value::Null, json!({"tool_calls":actual}), Value::Null, "compatible");
        check("movement", Value::Null, expected.clone(), json!({"tool_calls":actual}), Value::Null, "compatible");
        check("movement", Value::Null, expected.clone(), json!({"tool_calls":[]}), Value::Null, "incompatible");
        check("movement", Value::Null, expected, Value::Null, Value::Null, "indeterminate");
        check("movement", Value::Null, Value::Null, json!({"tool_calls":actual, "is_error":true}), Value::Null, "incompatible");
        check("output", json!("ok"), Value::Null, Value::Null, json!({"payload":"ok"}), "compatible");
        check("output", json!("ok"), Value::Null, json!("other"), Value::Null, "incompatible");
        check("output", json!("ok"), Value::Null, json!({"payload":"ok","is_error":true}), Value::Null, "incompatible");
        check("output", json!("ok"), Value::Null, Value::Null, Value::Null, "indeterminate");
    }

    #[test]
    fn dispose_modes_and_predict_defaults_survive_resume() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("policy.yaml");
        let source = include_str!("../../../assets/policy/nle/policy.yaml");
        let yaml = source.replacen("      function: predict\n", concat!(
            "      function: predict\n",
            "      defaults: {model: fixture/fast, thinking: low, candidate_guidance: inspect}\n",
        ), 1);
        fs::write(dir.path().join("decisions.py"), r#"
def predict(data, *, policy_config, capabilities):
    return {'generation': 'batch', 'proposals': [
        {}, {'model': 'fixture/override', 'thinking': 'high', 'candidate_guidance': 'verify'},
        {'model': None, 'thinking': None, 'candidate_guidance': None},
        {'payload': 'tool output', 'thinking': None},
    ]}

def match_proposal(data, *, policy_config, capabilities):
    return {'verdict': 'compatible'}

def dispose(data, *, policy_config, capabilities):
    raise AssertionError('saved built-in dispose must not call Python')
"#).unwrap();
        let compiler = PolicyEngine::default();
        for candidate_yaml in [yaml.clone(), yaml.replace("    dispose: promote_or_discard\n", "")] {
            fs::write(&path, candidate_yaml).unwrap();
            let original = compiler.compile(&path).unwrap();
            original.record(&path).unwrap().save(dir.path()).unwrap();
            fs::write(&path, yaml.replace("model: fixture/fast", "model: fixture/changed")
                .replace("dispose: promote_or_discard", "dispose: {file: decisions.py, function: dispose}")).unwrap();
            let mut resumed = compiler.compile(&path).unwrap();
            resumed.apply_parameters(&PolicyRecord::read(dir.path()).unwrap().unwrap()).unwrap();

            let rule = Some("movement");
            let engine = PolicyEngine::new(dir.path().join("missing-python"), Duration::from_secs(1)).unwrap();
            for (resolution, expected) in [
                ("extent_reached", json!([])), ("accepted", json!([{"intent":"Promote"}])),
                ("rejected", json!([{"intent":"Discard"}])), ("indeterminate", json!([{"intent":"Discard"}])),
                ("error", json!([{"intent":"Discard"}])), ("preempted", json!([{"intent":"Discard"}])),
                ("cancelled", json!([{"intent":"Discard"}])), ("failed", json!([{"intent":"Discard"}])),
            ] {
                for policy in [&original, &resumed] {
                    let data = json!({"branch":{}, "resolution":resolution, "context":{}});
                    assert_eq!(engine.evaluate(policy, Decision::Dispose, rule, &data, None).unwrap(), json!({"actions":expected}));
                    assert_eq!(engine.evaluate(policy, Decision::Dispose, rule, &data, Some(ModelCapability {
                        models: &[], requests: 0, complete: &mut |_, _| panic!("unexpected provider call"),
                        cancelled: None, timeout: None,
                    })).unwrap(), json!({"actions":expected}));
                }
            }
            let data = json!({"chance_context":{}, "assumption_set":[], "process_context":{}, "capability_context":{}});
            let result = compiler.evaluate(&resumed, Decision::Predict, rule, &data, None).unwrap();
            assert_eq!(result["proposals"], json!([
                {"model":"fixture/fast", "thinking":"low", "candidate_guidance":"inspect"},
                {"model":"fixture/override", "thinking":"high", "candidate_guidance":"verify"},
                {}, {"payload":"tool output", "model":"fixture/fast", "candidate_guidance":"inspect"},
            ]));
        }
    }

    #[test]
    fn draft_predicts_without_python_and_resumes_saved_parameters() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("policy.yaml");
        let yaml = include_str!("../../../assets/policy/nle/policy.yaml");
        let start = yaml.find("    predict:\n").unwrap();
        let end = start + yaml[start..].find("    extent:").unwrap();
        let definition = format!("{}    predict: {{draft: {{thinking: low, provenance: {{label: fixed, confidence: 0.5, extra: {{key: value}}}}}}}}\n{}", &yaml[..start], &yaml[end..]);
        fs::write(&path, &definition).unwrap();
        fs::write(dir.path().join("decisions.py"), include_str!("../../../assets/policy/nle/decisions.py")).unwrap();
        let compiler = PolicyEngine::default();
        let original = compiler.compile(&path).unwrap();
        original.record(&path).unwrap().save(dir.path()).unwrap();
        fs::write(&path, definition.replace("thinking: low", "thinking: high").replace("max_steps: 20", "max_steps: 3")).unwrap();
        let mut resumed = compiler.compile(&path).unwrap();
        resumed.apply_parameters(&PolicyRecord::read(dir.path()).unwrap().unwrap()).unwrap();
        let rule = resumed.rules[0].name.as_str();
        let engine = PolicyEngine::new(dir.path().join("missing-python"), Duration::from_secs(1)).unwrap();
        let data = json!({"chance_context":{}, "process_context":{}, "capability_context":{}, "assumption_set":[]});
        let result = engine.evaluate(&resumed, Decision::Predict, Some(rule), &data, Some(ModelCapability {
            models: &[], requests: 1, complete: &mut |_, _| panic!("draft must not invoke a model provider"),
            cancelled: None, timeout: None,
        })).unwrap();
        assert_eq!(result, json!({"generation":"batch", "proposals":[{"thinking":"low", "provenance":{
            "source":"draft_model", "label":"fixed", "confidence":0.5, "extra":{"key":"value"}
        }}]}));
        assert_eq!(resumed.instrumentation_rules(Default::default())[0]["extent"], json!({"stop_at":null, "check_before_action":true}));
        assert!(resumed.manifest(false)["decisions"].get(&Decision::Predict.route(Some(rule))).is_none());
        assert!(resumed.manifest(true)["decisions"].get(&Decision::Extent.route(Some(rule))).is_none());
    }

    #[test]
    fn launch_binding_defaults_and_resume_preserves_builtin_mode() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("policy.yaml");
        let engine = PolicyEngine::default();
        std::fs::write(root.path().join("decisions.py"), "def decide(data, *, policy_config, capabilities):\n    return policy_config.get('allowed', False)\n").unwrap();
        let write_policy = |launch: &str, fidelity: &str| {
            let binding = "{file: decisions.py, function: decide}";
            std::fs::write(&path, format!("version: 1\nlanguage: python\nfiles: [decisions.py]\nfidelity: {fidelity}\nselect: {binding}\nrebalance: {binding}\nrules:\n  - name: default\n    admit: {{include: []}}\n    predict: {binding}\n    extent: {binding}\n    effect: {binding}\n    match: {binding}\n    dispose: {binding}\n{launch}")).unwrap();
        };
        use crate::control_plane::policy::{Decision, Launch, LaunchMode, PolicyRecord};
        let data = json!({"chance_context": {}, "authority_state": {}, "candidate_view": []});
        let evaluate = |policy: &CompiledPolicy| engine.evaluate(policy, Decision::Launch, Some("default"), &data, None).unwrap();
        write_policy("", "Best-effort");
        let eager = engine.compile(&path).unwrap();
        assert_eq!(eager.launch_modes()["default"], Launch::Builtin(LaunchMode::Eager));
        assert_eq!(evaluate(&eager), true);

        write_policy("    launch: absent\n", "Trajectory-equivalent");
        assert!(engine.compile(&path).unwrap_err().to_string().contains("launch: absent is incompatible"));
        write_policy("    launch: absent\n", "Best-effort");
        let absent = engine.compile(&path).unwrap();
        assert_eq!(evaluate(&absent), false);
        absent.record(&path).unwrap().save(root.path()).unwrap();
        let saved = PolicyRecord::read(root.path()).unwrap().unwrap();

        write_policy("    launch: {file: decisions.py, function: decide, independent: true, policy_config: {allowed: true}}\n", "Best-effort");
        let mut custom = engine.compile(&path).unwrap();
        assert_eq!(custom.launch_modes()["default"], Launch::Custom(true));
        assert_eq!(evaluate(&custom), true);
        custom.apply_parameters(&saved).unwrap();
        assert_eq!(custom.launch_modes()["default"], Launch::Builtin(LaunchMode::Absent));
        assert_eq!(evaluate(&custom), false);
    }
}
