use std::collections::BTreeMap;
use std::{
    env,
    fs::{self, File},
    io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use serde_json::{Value, json};

use super::compile::{Binding, CANDIDATE_FIELDS, CompiledPolicy, Definition, LaunchDefinition, LaunchMode, Rule};
use super::decision::Decision;
use super::validation::{
    check_yaml, invalid, nonnegative_usize, open_source, read_limited, require, source_path,
    validate_data, validate_evaluation, validate_fidelity,
};
use super::worker::Worker;
use super::{MAX_BYTES, MAX_FILES};

pub struct PolicyEngine {
    python: PathBuf,
    timeout: Duration,
    worker: Mutex<Option<(String, Arc<Worker>)>>,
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

    pub fn confirm_contract(
        &self,
        policy: &CompiledPolicy,
        capabilities: &crate::protocol::contract::RuntimeCapabilities,
        models: &[String],
    ) -> io::Result<()> {
        for model in &policy.requires.models {
            require(models.contains(model), &format!("Policy requires unavailable model: {model}"))?;
        }
        for feature in &policy.requires.runtime_features {
            require(capabilities.features.contains(feature) || (feature == "branch_environment" && capabilities.branch_environment),
                &format!("Policy requires unavailable Runtime feature: {feature}"))?;
        }
        self.confirm_backends(policy, capabilities)
    }

    pub fn confirm_backends(
        &self,
        policy: &CompiledPolicy,
        capabilities: &crate::protocol::contract::RuntimeCapabilities,
    ) -> io::Result<()> {
        let Some(path) = policy.runtime_config_path() else {
            return Ok(());
        };
        let config: Value = serde_json::from_slice(&fs::read(path)?).map_err(invalid)?;
        let identities: Vec<&str> =
            if let Some(backends) = config.get("backends").and_then(Value::as_array) {
                backends
                    .iter()
                    .filter_map(|backend| backend.get("id").and_then(Value::as_str))
                    .collect()
            } else {
                config
                    .get("backend")
                    .and_then(Value::as_str)
                    .into_iter()
                    .collect()
            };
        for backend in identities {
            require(
                capabilities.backends.iter().any(|id| id == backend),
                &format!("Policy requires unavailable backend: {backend}"),
            )?;
        }
        Ok(())
    }

    pub fn compile(&self, path: &Path) -> io::Result<CompiledPolicy> {
        let source_cwd = env::current_dir()?;
        let source_path_absolute = if path.is_absolute() {
            path.to_path_buf()
        } else {
            source_cwd.join(path)
        };
        let root = File::open(
            path.parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(Path::new(".")),
        )?;
        let filename = path
            .file_name()
            .and_then(|v| v.to_str())
            .ok_or_else(|| invalid("invalid YAML filename"))?;
        let text = open_source(&root, filename)
            .and_then(|file| read_limited(file, MAX_BYTES))
            .map_err(|e| {
                io::Error::new(e.kind(), format!("Policy YAML {}: {e}", path.display()))
            })?;
        let text = std::str::from_utf8(&text).map_err(invalid)?;
        check_yaml(text)?;
        let definition: Definition = serde_yaml::from_str(text).map_err(invalid)?;
        require(
            definition.version == 1 && definition.language == "python",
            "only version 1 / python is supported",
        )?;
        validate_fidelity(&definition.fidelity, definition.rules.iter().any(|rule|
            matches!(rule.launch, LaunchDefinition::Mode(LaunchMode::Absent))))?;
        require(
            definition
                .runtime
                .as_deref()
                .is_none_or(|runtime| !runtime.trim().is_empty()),
            "runtime must not be empty",
        )?;
        require(
            !definition.files.is_empty() && definition.files.len() <= MAX_FILES,
            "invalid files list",
        )?;
        let mut files = BTreeMap::new();
        let mut total = 0;
        for name in definition.files {
            source_path(&name)?;
            super::compile::reserve_builtin_path(&name)?;
            let source = open_source(&root, &name)
                .and_then(|file| read_limited(file, MAX_BYTES - total))
                .map_err(|e| {
                    io::Error::new(
                        e.kind(),
                        format!("Policy source {name} ({}): {e}", path.display()),
                    )
                })?;
            total += source.len();
            let source = String::from_utf8(source).map_err(invalid)?;
            require(files.insert(name, source).is_none(), "duplicate file")?;
        }
        let decisions = BTreeMap::from([
            (Decision::Select, definition.select),
            (Decision::Rebalance, definition.rebalance.into_binding()?),
        ]);
        let rules = definition.rules.into_iter().map(|rule| {
            let mut decisions = BTreeMap::from([
                (Decision::Launch, rule.launch.into_binding()?), (Decision::Predict, rule.predict),
                (Decision::Extent, rule.extent), (Decision::Effect, rule.effect.into()),
                (Decision::Match, rule.r#match), (Decision::Dispose, rule.dispose.into_binding()?),
            ]);
            if let Some(check) = rule.admit.check {
                decisions.insert(Decision::AdmitCheck, check);
            }
            for binding in decisions.values_mut() {
                project_inputs(binding);
            }
            Ok(Rule { name: rule.name, include: rule.admit.include, exclude: rule.admit.exclude, decisions })
        }).collect::<io::Result<_>>()?;
        let mut policy = CompiledPolicy {
            source: source_path_absolute,
            definition: text.to_owned(),
            runtime_config_path: definition.runtime.as_ref().map(|runtime| {
                let path = PathBuf::from(runtime);
                if path.is_absolute() {
                    path
                } else {
                    source_cwd.join(path)
                }
            }),
            version: 1,
            python: String::new(),
            files,
            builtin_files: super::compile::builtin_sources(),
            runtime: definition.runtime,
            decisions,
            rules,
            requires: definition.requires,
            digest: String::new(),
            policy_model_grant: definition.policy_model_grant,
        };
        policy.digest = policy.content_digest()?;
        policy.validate()?;
        let mut slot = self.worker.lock().unwrap();
        Self::clear_worker(&mut slot)?;
        let worker = Worker::start(&policy.manifest(false), &self.python)?;
        let version = worker.evaluate(
            json!({"check":true}),
            Instant::now() + self.timeout,
            &mut denied,
            None,
        )?;
        policy.python = version
            .as_str()
            .ok_or_else(|| invalid("invalid Python identity"))?
            .into();
        policy.digest = policy.content_digest()?;
        *slot = Some((policy.digest.clone(), Arc::new(worker)));
        Ok(policy)
    }

    pub fn evaluate(
        &self,
        policy: &CompiledPolicy,
        decision: Decision,
        rule_name: Option<&str>,
        data: &Value,
    ) -> io::Result<Value> {
        let binding = policy.binding(decision, rule_name)
            .ok_or_else(|| invalid(format!("missing Policy Decision {}", decision.route(rule_name))))?;
        validate_data(decision, binding, data)?;
        if let Some(result) = declarative_decision(decision, binding, data) {
            return Ok(result);
        }
        let result = self.worker(policy)?.evaluate(
            json!({"decision": decision.route(rule_name), "data": data}),
            Instant::now() + self.timeout,
            &mut denied,
            None,
        )?;
        finish_evaluation(decision, binding, data, result)
    }

    pub fn evaluate_with_provider(
        &self,
        policy: &CompiledPolicy,
        decision: Decision,
        rule_name: Option<&str>,
        data: &Value,
        models: &[String],
        requests: usize,
        provider: &super::ModelProviderProcess,
    ) -> io::Result<Value> {
        self.evaluate_with_capabilities(
            policy,
            decision,
            rule_name,
            data,
            models,
            requests,
            &mut |request, deadline| provider.complete(request, deadline),
        )
    }

    /// The host grant callback must honor its deadline.
    pub fn evaluate_with_capabilities(
        &self,
        policy: &CompiledPolicy,
        decision: Decision,
        rule_name: Option<&str>,
        data: &Value,
        models: &[String],
        requests: usize,
        complete: &mut dyn FnMut(&Value, std::time::Instant) -> io::Result<Value>,
    ) -> io::Result<Value> {
        self.evaluate_capability_request(
            policy,
            decision,
            rule_name,
            data,
            models,
            requests,
            complete,
            None,
            self.timeout,
        )
    }

    /// Cancellation revokes this request and reaps its provider process.
    pub fn evaluate_with_provider_cancellable(
        &self,
        policy: &CompiledPolicy,
        decision: Decision,
        rule_name: Option<&str>,
        data: &Value,
        models: &[String],
        requests: usize,
        provider: &super::ModelProviderProcess,
        cancelled: &std::sync::atomic::AtomicBool,
        timeout: Option<Duration>,
    ) -> io::Result<Value> {
        self.evaluate_capability_request(
            policy,
            decision,
            rule_name,
            data,
            models,
            requests,
            &mut |request, deadline| {
                provider.complete_cancellable(request, deadline, Some(cancelled))
            },
            Some(cancelled),
            timeout.unwrap_or(self.timeout),
        )
    }

    fn evaluate_capability_request(
        &self,
        policy: &CompiledPolicy,
        decision: Decision,
        rule_name: Option<&str>,
        data: &Value,
        models: &[String],
        requests: usize,
        complete: &mut dyn FnMut(&Value, Instant) -> io::Result<Value>,
        cancelled: Option<&std::sync::atomic::AtomicBool>,
        timeout: Duration,
    ) -> io::Result<Value> {
        let binding = policy.binding(decision, rule_name)
            .ok_or_else(|| invalid(format!("missing Policy Decision {}", decision.route(rule_name))))?;
        validate_data(decision, binding, data)?;
        if let Some(result) = declarative_decision(decision, binding, data) {
            return Ok(result);
        }
        let deadline = Instant::now() + timeout;
        let mut remaining = requests;
        let result = self.worker(policy)?.evaluate(
            json!({"decision": decision.route(rule_name), "data":data,"capabilities":true}),
            deadline,
            &mut |request| {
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
                if remaining == 0 {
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
                if !models.contains(&format!("{provider}/{model}")) {
                    return Err(invalid("Policy model is not granted"));
                }
                remaining -= 1;
                complete(request, deadline)
            },
            cancelled,
        )?;
        finish_evaluation(decision, binding, data, result)
    }

    fn clear_worker(slot: &mut Option<(String, Arc<Worker>)>) -> io::Result<()> {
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

fn declarative_decision(decision: Decision, binding: &Binding, data: &Value) -> Option<Value> {
    if binding.disabled {
        return Some(json!([]));
    }
    if let Some(exact) = binding.exact {
        let authority = &data["match_context"]["authority"];
        let candidate = &data["match_context"]["candidate"];
        let outcome = data.get("outcome").unwrap_or(&authority["result"]);
        return Some(exact.evaluate(&data["proposal"]["payload"], &candidate["tool_calls"],
            outcome, &data["evidence"], &authority["tool_calls"],
            authority["status"] == "failed" || (exact == super::ExactMatch::ToolCalls
                && data["proposal"]["payload"].is_null() && candidate["status"] == "failed")));
    }
    if decision == Decision::Effect {
        let mode = data["effect_descriptor"]["tool"].as_str().and_then(|tool| binding.tools.get(tool).copied())
            .or_else(|| (!binding.has_function()).then(|| binding.default.unwrap_or_default()));
        return mode.map(|mode| json!({"mode": mode}));
    }
    if let Some(mode) = binding.launch_mode {
        return Some(json!(mode == LaunchMode::Eager));
    }
    if let Some(mut draft) = binding.draft.clone() {
        if draft.get("provenance").is_none() {
            draft["provenance"] = json!({});
        }
        draft["provenance"].as_object_mut().unwrap().entry("source")
            .or_insert_with(|| json!("draft_model"));
        return Some(json!({"generation":"batch", "proposals":[draft]}));
    }
    if decision == Decision::Dispose && !binding.has_function() {
        let actions = match data["resolution"].as_str() {
            Some("extent_reached") => json!([]),
            Some("accepted") => json!([{"intent": "Promote"}]),
            _ => json!([{"intent": "Discard"}]),
        };
        return Some(json!({"actions": actions}));
    }
    if decision == Decision::Extent {
        let state = &data["process_state"];
        if binding.max_steps.is_some_and(|max| state["steps_completed"].as_u64().is_some_and(|steps| steps >= max))
            || binding.stop_at.is_some_and(|phase| state["phase"] == json!(phase)) {
            return Some(json!("stop"));
        }
        return (!binding.has_function()).then(|| json!("continue"));
    }
    if decision != Decision::Select || !binding.declarative_select() {
        return None;
    }
    let active = nonnegative_usize(&data["scheduling_context"]["active_candidate_count"]).unwrap();
    let frontier = data["frontier_view"].as_array().unwrap().iter().map(|chance| (
        nonnegative_usize(&chance["assumption_depth"]).unwrap(), chance["chance_id"].clone(),
    )).collect();
    Some(Value::Array(binding.order.unwrap_or_default().select(frontier, binding.select_slots(active)).collect()))
}

fn finish_evaluation(decision: Decision, binding: &Binding, data: &Value, mut output: Value) -> io::Result<Value> {
    if decision == Decision::Predict {
        let result = if output.get("policy_state_patch").is_some() && output.get("result").is_some() {
            &mut output["result"]
        } else {
            &mut output
        };
        if let Some(proposals) = result.get_mut("proposals").and_then(Value::as_array_mut) {
            for proposal in proposals.iter_mut().filter_map(Value::as_object_mut) {
                for (key, value) in &binding.defaults {
                    if !proposal.contains_key(key) {
                        proposal.insert(key.clone(), value.clone());
                    }
                }
            }
        }
    }
    validate_evaluation(decision, data, &output)?;
    if decision == Decision::Predict {
        let result = if output.get("policy_state_patch").is_some() { &mut output["result"] } else { &mut output };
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
    if decision == Decision::Select && binding.max_active_candidates.is_some() {
        let active = nonnegative_usize(&data["scheduling_context"]["active_candidate_count"]).unwrap();
        let result = if output.is_object() { &mut output["result"] } else { &mut output };
        result.as_array_mut().unwrap().truncate(binding.select_slots(active));
    }
    Ok(output)
}

fn project_inputs(binding: &mut Binding) {
    if binding.history.is_some() {
        binding.inputs.push("history".into());
    }
    if binding.outcome.is_some() {
        binding.inputs.push("outcome".into());
    }
}

fn denied(_: &Value) -> io::Result<Value> {
    Err(invalid("Policy capability denied"))
}

#[cfg(test)]
mod tests {
    use super::*;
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
        assert_eq!(resumed.instrumentation_rules(), original.instrumentation_rules());
        let engine = PolicyEngine::new(dir.path().join("missing-python"), Duration::from_secs(1)).unwrap();
        assert_eq!(engine.evaluate(&resumed, Decision::Rebalance, None,
            &json!({"active_view":[{"branch_id":"candidate"}], "paused_view":[], "scheduling_context":{}})).unwrap(), json!([]));
        let expected = json!([{"id":"left", "name":"read", "arguments":{"path":"a", "options":{"x":1,"y":2}}}]);
        let actual: Value = serde_json::from_str(r#"[{"name":"read","arguments":{"options":{"y":2,"x":1},"path":"a"},"id":"right"}]"#).unwrap();
        let check = |name, payload, candidate, result, evidence, verdict| {
            let data = json!({"proposal":{"payload":payload}, "evidence":evidence,
                "match_context":{"candidate":{"tool_calls":candidate},"authority":{"result":result}}});
            assert_eq!(engine.evaluate(&resumed, Decision::Match, Some(name), &data).unwrap(), json!({"verdict":verdict}));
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
                    assert_eq!(engine.evaluate(policy, Decision::Dispose, rule, &data).unwrap(), json!({"actions":expected}));
                    assert_eq!(engine.evaluate_with_capabilities(policy, Decision::Dispose, rule, &data, &[], 0,
                        &mut |_, _| panic!("unexpected provider call")).unwrap(), json!({"actions":expected}));
                }
            }
            let data = json!({"chance_context":{}, "assumption_set":[], "process_context":{}, "capability_context":{}});
            let result = compiler.evaluate(&resumed, Decision::Predict, rule, &data).unwrap();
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
        let result = engine.evaluate_with_capabilities(&resumed, Decision::Predict, Some(rule), &data, &[], 1,
            &mut |_, _| panic!("draft must not invoke a model provider")).unwrap();
        assert_eq!(result, json!({"generation":"batch", "proposals":[{"thinking":"low", "provenance":{
            "source":"draft_model", "label":"fixed", "confidence":0.5, "extra":{"key":"value"}
        }}]}));
        assert_eq!(resumed.instrumentation_rules()[0]["extent"], json!({"max_steps":20, "stop_at":null, "custom":false}));
        assert!(resumed.manifest(false)["decisions"].get(&Decision::Predict.route(Some(rule))).is_none());
        assert!(resumed.manifest(true)["decisions"].get(&Decision::Extent.route(Some(rule))).is_none());
    }
}
