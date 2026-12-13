use std::{
    env,
    io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, atomic::AtomicBool},
    time::{Duration, Instant},
};

use serde_json::{Value, json};

use super::compile::{
    Binding, CANDIDATE_FIELDS, CompiledPolicy, EffectBinding, ExtentBinding,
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
        validate_data(decision, binding, &policy.metrics, data)?;
        if let Some(result) = declarative_decision(binding, data) {
            return Ok(result);
        }
        let deadline = Instant::now() + capability.as_ref().and_then(|grant| grant.timeout).unwrap_or(self.timeout);
        let cancelled = capability.as_ref().and_then(|grant| grant.cancelled);
        let route = decision.route(rule_name);
        let request = json!({"decision": route, "data": data, "capabilities": capability.is_some() || policy.record_dir.is_some()});
        let result = self.worker(policy)?.evaluate(
            request,
            deadline,
            &mut |operation, request| {
                match operation {
                    "record_read" | "record_write" | "record_delete" | "record_list" =>
                        return super::record::access(policy.record_dir.as_deref(), operation, request),
                    "model_complete" => {},
                    _ => return Err(invalid("unknown Policy capability")),
                }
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
            let authority = &data["context"]["authority"];
            let candidate = &data["context"]["candidate"];
            let outcome = data["context"].get("authority_outcome").unwrap_or(&authority["result"]);
            Some(exact.evaluate(&data["proposal"]["payload"], &candidate["tool_calls"],
                outcome, &data["evidence"], &authority["tool_calls"],
                authority["status"] == "failed" || (*exact == super::ExactMatch::ToolCalls
                    && data["proposal"]["payload"].is_null() && candidate["status"] == "failed")))
        }
        Binding::Effect(effect) => {
            let tool = data["effect"]["tool"].as_str();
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
        Binding::Dispose(binding) if binding.is_builtin() => {
            let mut dispositions = serde_json::Map::new();
            if let Some(candidates) = data["candidates"].as_array() {
                let can_promote = |entry: &Value| {
                    entry["match"]["verdict"].as_str() == Some("compatible")
                        && entry["yielded"].as_bool() == Some(false)
                        && entry["candidate"]["full_acceptance_eligible"].as_bool() == Some(true)
                        && entry
                            .get("local_disposition")
                            .filter(|v| !v.is_null())
                            .is_none_or(|local| local["intent"].as_str() == Some("Promote"))
                };
                let can_wait = |entry: &Value| {
                    entry["is_finished"].as_bool() == Some(false)
                        && entry["match"]["verdict"].as_str() == Some("compatible")
                        && entry
                            .get("local_disposition")
                            .filter(|v| !v.is_null())
                            .is_none_or(|local| local["intent"].as_str() == Some("Wait"))
                };
                let has_promote = candidates.iter().any(can_promote);
                let mut winner_chosen = false;
                for entry in candidates {
                    let Some(branch_id) = entry["branch_id"].as_str() else { continue };
                    let disposition = if !winner_chosen && can_promote(entry) {
                        winner_chosen = true;
                        json!({"intent": "Promote"})
                    } else if !has_promote && can_wait(entry) {
                        json!({"intent": "Wait"})
                    } else {
                        json!({"intent": "Discard"})
                    };
                    dispositions.insert(branch_id.to_owned(), disposition);
                }
            }
            Some(Value::Object(dispositions))
        }
        Binding::Extent(extent) => {
            let limits = extent.limits();
            let state = &data["progress"];
            if limits.max_steps.is_some_and(|max| state["steps_completed"].as_u64().is_some_and(|steps| steps >= max))
                || limits.stop_at.is_some_and(|phase| state["phase"] == json!(phase)) {
                Some(json!("stop"))
            } else {
                matches!(extent, ExtentBinding::Builtin(_)).then(|| json!("continue"))
            }
        }
        Binding::Select(SelectBinding::Builtin { max_active_candidates, order }) => {
            let active = nonnegative_usize(&data["context"]["scheduling"]["active_candidate_count"]).unwrap();
            let frontier = data["pending_chances"].as_array().unwrap().iter().map(|chance| (
                nonnegative_usize(&chance["assumption_depth"]).unwrap(), chance["chance_id"].clone(),
            )).collect();
            Some(Value::Array(order.unwrap_or_default().select(frontier, max_active_candidates.saturating_sub(active)).collect()))
        }
        _ => None,
    }
}

fn finish_evaluation(decision: Decision, binding: &Binding, data: &Value, mut output: Value) -> io::Result<Value> {
    check_json(&output, 0)?;
    if decision == Decision::OnTaskEnd {
        validate_result(decision, data, &output)?;
        return Ok(output);
    }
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
            let active = nonnegative_usize(&data["context"]["scheduling"]["active_candidate_count"]).unwrap();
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

    #[test]
    fn task_end_binding_and_record_capability_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = dir.path().join("policy.yaml");
        fs::write(dir.path().join("entry.py"), r#"
def finish(task, policy_config, capabilities):
    op = task.reason
    key = task.task_id
    if op == 'no_proxy':
        assert capabilities is None
    elif op == 'write':
        capabilities.record_write(key, policy_config['value'])
    elif op == 'read':
        return {'value': capabilities.record_read(key), 'keys': capabilities.record_list('task/')}
    elif op == 'delete':
        return {'deleted': [capabilities.record_delete(key), capabilities.record_delete(key)]}
"#).unwrap();
        let engine = PolicyEngine::default();
        let compile = |record: &str, function: &str| {
            fs::write(&yaml, format!("version: 1\nlanguage: python\nfiles: [entry.py]\nselect: {{max_active_candidates: 1}}\nrebalance: false\nrules: []\n{record}\non_task_end: {{function: {function}, policy_config: {{value: [1, true]}}}}\npolicy_model_grant: {{decisions: [on_task_end], models: [mock/test], max_requests: 1, timeout_ms: 1000}}\n")).unwrap();
            engine.compile(&yaml)
        };
        let eval = |engine: &PolicyEngine, policy: &CompiledPolicy, op: &str, key: &str, model_proxy: bool| {
            let mut complete = |_: &Value, _: Instant| panic!("unexpected model call");
            let grant = model_proxy.then_some(ModelCapability { models: &[], requests: 0,
                complete: &mut complete, cancelled: None, timeout: None });
            engine.evaluate(policy, Decision::OnTaskEnd, None,
                &json!({"task":{"task_id":key,"reason":op},"authority_actions":[],"speculations":[],"meta":{}}), grant)
        };
        assert!(compile("record: true", "missing").unwrap_err().to_string().contains("on_task_end binding"));
        let disabled = compile("record: false", "finish").unwrap();
        assert_eq!(eval(&engine, &disabled, "no_proxy", "", false).unwrap(), Value::Null);
        for op in ["read", "write"] {
            assert!(eval(&engine, &disabled, op, "task/a", true).unwrap_err().to_string().contains("record capability denied"));
        }
        let enabled = compile("record: true", "finish").unwrap();
        assert!(enabled.has_on_task_end());
        assert_eq!(enabled.policy_model_grant().unwrap().decisions, [Decision::OnTaskEnd]);
        for key in ["task/z", "outside", "task/a"] {
            eval(&engine, &enabled, "write", key, false).unwrap();
        }
        let state = dir.path().join(".state");
        let mut names = fs::read_dir(&state).unwrap().map(|e| e.unwrap().file_name()).collect::<Vec<_>>();
        names.sort();
        assert_eq!(names, ["records.json", "records.lock"]);
        let disk: Value = serde_json::from_reader(fs::File::open(state.join("records.json")).unwrap()).unwrap();
        assert_eq!(disk["task/a"], json!([1, true]));
        let fresh = PolicyEngine::default();
        assert_eq!(eval(&fresh, &enabled, "read", "task/a", false).unwrap(),
            json!({"value":[1,true],"keys":["task/a","task/z"]}));
        assert_eq!(eval(&fresh, &enabled, "delete", "task/a", false).unwrap(), json!({"deleted":[true,false]}));
        assert_eq!(eval(&engine, &enabled, "read", "task/a", false).unwrap(),
            json!({"value":null,"keys":["task/z"]}));
    }

    #[test]
    fn compile_rejects_inconsistent_rule_configurations() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("policy.yaml");
        let engine = PolicyEngine::default();
        fs::write(dir.path().join("decisions.py"), "def decide():\n    return {}\n").unwrap();
        let compile = |rules: &str| {
            let yaml = format!(
                "version: 1\nlanguage: python\nfiles: [decisions.py]\nselect: {{max_active_candidates: 2}}\nrebalance: false\nrules:\n{rules}"
            );
            fs::write(&path, yaml).unwrap();
            engine.compile(&path)
        };
        let py = "decide";

        // Rule 1: launch: absent conflicts with exact match and match.outcome, but allows plain Python match.
        let err = compile(
            "  - name: r1\n    admit: {include: [{kind: model_inference}]}\n    launch: absent\n    predict: {draft: {thinking: low}}\n    extent: {max_steps: 1}\n    match: {exact: tool_calls}\n",
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("r1") && err.contains("launch: absent"), "{err}");
        let err = compile(
            "  - name: r1_out\n    admit: {include: [{kind: tool}]}\n    launch: absent\n    predict: {draft: {thinking: low}}\n    extent: {max_steps: 1}\n    match: {function: decide, outcome: tool_output}\n",
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("r1_out") && err.contains("match.outcome"), "{err}");
        compile(&format!(
            "  - name: r1_ok\n    admit: {{include: [{{kind: tool}}]}}\n    launch: absent\n    predict: {{draft: {{thinking: low}}}}\n    extent: {{max_steps: 1}}\n    match: {py}\n"
        )).unwrap();

        // Rule 2: admit.include kind vs match.exact mismatch, without rejecting wildcard include.
        let err = compile(
            "  - name: r2_model\n    admit: {include: [{kind: model_inference}]}\n    predict: {draft: {thinking: low}}\n    extent: {max_steps: 1}\n    match: {exact: tool_output}\n"
        ).unwrap_err().to_string();
        assert!(err.contains("r2_model") && err.contains("tool_output"), "{err}");
        let err = compile(
            "  - name: r2_tool\n    admit: {include: [{kind: tool, name: bash}]}\n    predict: {draft: {thinking: low}}\n    extent: {max_steps: 1}\n    match: {exact: tool_calls}\n"
        ).unwrap_err().to_string();
        assert!(err.contains("r2_tool") && err.contains("tool_calls"), "{err}");
        compile(
            "  - name: r2_wild\n    admit: {include: [{}]}\n    predict: {draft: {thinking: low}}\n    extent: {max_steps: 1}\n    match: {exact: tool_calls}\n"
        ).unwrap();

        // Rule 4: unconditional catch-all rule shadows subsequent rules, but is allowed last.
        let err = compile(&format!(
            "  - name: r4_catchall\n    admit: {{include: [{{}}]}}\n    predict: {{draft: {{thinking: low}}}}\n    extent: {{max_steps: 1}}\n    match: {py}\n  - name: r4_after\n    admit: {{include: [{{kind: tool}}]}}\n    predict: {{draft: {{thinking: low}}}}\n    extent: {{max_steps: 1}}\n    match: {py}\n"
        )).unwrap_err().to_string();
        assert!(err.contains("r4_catchall") && err.contains("shadows"), "{err}");
        compile(&format!(
            "  - name: r4_first\n    admit: {{include: [{{kind: tool}}]}}\n    predict: {{draft: {{thinking: low}}}}\n    extent: {{max_steps: 1}}\n    match: {py}\n  - name: r4_last\n    admit: {{include: [{{}}]}}\n    predict: {{draft: {{thinking: low}}}}\n    extent: {{max_steps: 1}}\n    match: {py}\n"
        )).unwrap();
    }


    #[test]
    fn compile_resolves_flat_namespace_same_name_defaults_and_opt_in_global_dispose() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("policy.yaml");
        let engine = PolicyEngine::default();
        fs::write(dir.path().join("a.py"), r#"
def rebalance(): return []
def admit(): return True
def predict(): return {"abstain": True}
def extent(): return "continue"
def effect(): return {"mode": "allow"}
def match(): return {"verdict": "compatible"}
def dispose(): return {}
def custom_match(): return {"verdict": "compatible"}
"#).unwrap();
        fs::write(dir.path().join("b.py"), r#"
def alt_effect(): return {"mode": "block"}
def global_dispose(candidates): return {c.branch_id: c.local_disposition.to_dict() for c in candidates}
"#).unwrap();

        // Same-name defaults across multi-file flat namespace + BuiltinImpl override + scalar shorthand + opt-in top-level effect & dispose.
        fs::write(&path, r#"
version: 1
language: python
files: [a.py, b.py]
select: {max_active_candidates: 2}
rules:
  - name: implicit_all
    admit: {include: [{kind: tool}]}
    extent: {max_steps: 4}
  - name: overrides
    admit: {include: [{kind: model_inference}]}
    launch: lazy
    predict: {draft: {thinking: low}}
    effect: alt_effect
    match: custom_match
    dispose: promote_or_discard
"#).unwrap();
        let compiled = engine.compile(&path).unwrap();
        assert!(compiled.rebalance_enabled());
        // Opt-in top-level effect and top-level dispose stay unbound even though def effect / def dispose exist in a.py!
        assert!(!compiled.effect_rules(None, Default::default()).0.custom);
        assert!(!compiled.has_global_dispose());
        // Rule 1 binds all same-name functions automatically (including omitted effect/predict/match/dispose and flattened admit).
        assert!(compiled.effect_rules(Some("implicit_all"), Default::default()).0.custom);
        assert_eq!(compiled.before_action_extent("implicit_all", 0, crate::control_plane::gateway::agent::protocol::ActionKind::ModelInference), Some((false, true)));
        assert!(!compiled.builtin_dispose(Some("implicit_all")));
        // Rule 2 BuiltinImpl overrides do not bind Python rebalance/predict/dispose; scalar shorthand resolves across b.py.
        assert!(compiled.builtin_dispose(Some("overrides")));
        assert!(compiled.effect_rules(Some("overrides"), Default::default()).0.custom);

        // Explicit top-level dispose binds global_dispose cleanly.
        fs::write(&path, r#"
version: 1
language: python
files: [a.py, b.py]
select: {max_active_candidates: 2}
dispose: global_dispose
rules:
  - name: implicit_all
    admit: {include: [{kind: tool}]}
    extent: {max_steps: 4}
"#).unwrap();
        let with_global = engine.compile(&path).unwrap();
        assert!(with_global.has_global_dispose());
        assert!(!with_global.builtin_dispose(None));

        // Legacy `match: indeterminate` is rejected.
        fs::write(&path, "version: 1\nlanguage: python\nfiles: [a.py]\nselect: {max_active_candidates: 1}\nrules:\n  - name: r\n    admit: {include: [{kind: tool}]}\n    predict: {draft: {thinking: low}}\n    extent: {max_steps: 1}\n    match: indeterminate\n").unwrap();
        assert!(engine.compile(&path).is_err());

        // Legacy per-decision `file:` and nested `admit.check:` are rejected.
        fs::write(&path, "version: 1
language: python
files: [a.py]
select: {max_active_candidates: 1}
rules:
  - name: r
    admit: {include: [{kind: tool}]}
    effect: {file: a.py, function: effect}
").unwrap();
        assert!(engine.compile(&path).is_err());
        fs::write(&path, "version: 1
language: python
files: [a.py]
select: {max_active_candidates: 1}
rules:
  - name: r
    admit: {include: [{kind: tool}], check: admit}
").unwrap();
        assert!(engine.compile(&path).is_err());

        // Ambiguous function across files is rejected.
        fs::write(dir.path().join("b.py"), "def effect(): return {'mode': 'block'}
").unwrap();
        fs::write(&path, "version: 1
language: python
files: [a.py, b.py]
select: {max_active_candidates: 1}
rules:
  - name: r
    admit: {include: [{kind: tool}]}
").unwrap();
        let err = engine.compile(&path).unwrap_err().to_string();
        assert!(err.contains("ambiguous function 'effect'"), "{err}");

        // Python fields without matching function are rejected.
        fs::write(dir.path().join("c.py"), "def helper(): pass
").unwrap();
        fs::write(&path, "version: 1
language: python
files: [c.py]
select: {max_active_candidates: 1}
rules:
  - name: r
    admit: {include: [{kind: tool}], policy_config: {k: 1}}
    predict: {draft: {thinking: low}}
    extent: {max_steps: 1}
    match: {exact: tool_output}
").unwrap();
        assert!(engine.compile(&path).unwrap_err().to_string().contains("admit"));
    }

    #[test]
    fn compile_accepts_all_builtin_policies() {
        let engine = PolicyEngine::new(PathBuf::from("/usr/bin/python3"), Duration::from_secs(5)).unwrap();
        let mut count = 0;
        for entry in fs::read_dir("assets/policy").unwrap() {
            for child in fs::read_dir(entry.unwrap().path()).unwrap() {
                let path = child.unwrap().path();
                if path.extension().and_then(|e| e.to_str()) != Some("yaml") {
                    continue;
                }
                engine
                    .compile(&path)
                    .unwrap_or_else(|e| panic!("failed to compile {}: {e}", path.display()));
                count += 1;
            }
        }
        assert!(count >= 6);
    }

    #[test]
    fn signature_validation_and_declarative_exact_match_and_builtin_dispose() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("policy.yaml");
        let engine = PolicyEngine::default();
        let no_python = PolicyEngine::new(dir.path().join("no-python"), Duration::from_secs(1)).unwrap();

        // 1. history parameter without explicit history config in policy.yaml is rejected.
        fs::write(dir.path().join("d.py"), "import ascout_policy as ap
def admit(history: ap.History) -> bool:
    return False
").unwrap();
        fs::write(&path, "version: 1
language: python
files: [d.py]
select: {max_active_candidates: 1}
rebalance: false
rules:
  - name: r
    admit: {include: [{kind: tool}], function: admit}
    predict: {draft: {thinking: low}}
    extent: {max_steps: 1}
    match: {exact: tool_output}
").unwrap();
        let err = engine.compile(&path).unwrap_err().to_string();
        assert!(err.contains("history"), "{err}");

        // 2. Unknown parameter is rejected at compile time via Rust-supplied allowed_params.
        fs::write(dir.path().join("d.py"), "def admit(not_a_real_param) -> bool:
    return False
").unwrap();
        let err = engine.compile(&path).unwrap_err().to_string();
        assert!(err.contains("not_a_real_param") && err.contains("not allowed"), "{err}");

        // 3. Valid typed signature + WithState + declarative exact match (missing output -> incompatible) + builtin promote_or_discard.
        fs::write(
            dir.path().join("d.py"),
            "import ascout_policy as ap
def admit(branch: ap.BranchView) -> bool:
    return not branch.is_candidate
def predict() -> ap.WithState[ap.PredictBatch]:
    return ap.WithState(ap.PredictBatch([ap.Proposal(payload=ap.ToolOutput('ok'))]), {'seen': True})
",
        ).unwrap();
        fs::write(&path, "version: 1
language: python
files: [d.py]
select: {max_active_candidates: 1}
rebalance: false
rules:
  - name: r
    admit: {include: [{kind: tool}], function: admit}
    predict: {function: predict}
    extent: {max_steps: 1}
    match: {exact: tool_output}
").unwrap();
        let policy = engine.compile(&path).unwrap();
        let out = engine
            .evaluate(&policy, Decision::Predict, Some("r"), &json!({"chance": {"kind": "tool", "name": "bash"}, "assumption_set": [], "context": {"policy_state": {}}}), None)
            .unwrap();
        assert_eq!(out["policy_state_patch"], json!({"seen": true}));
        assert_eq!(out["result"]["generation"], "batch");
        let match_out = no_python
            .evaluate(&policy, Decision::Match, Some("r"), &json!({"proposal": {}, "evidence": {}, "context": {"operation_id": "op-1", "authority": {}, "candidate": {}}}), None)
            .unwrap();
        assert_eq!(match_out, json!({"verdict": "incompatible"}));

        // Builtin promote_or_discard never returns Wait for is_finished == true (e.g. extent_reached),
        // returns Wait only for !is_finished && compatible when no Promote winner exists, and Promotes first eligible.
        let wait_and_discard = no_python
            .evaluate(
                &policy,
                Decision::Dispose,
                Some("r"),
                &json!({
                    "parent_branch_id": "auth",
                    "candidates": [
                        {
                            "branch_id": "in_flight_ok",
                            "chance_id": "c1",
                            "match": {"verdict": "compatible"},
                            "is_finished": false,
                            "yielded": false,
                            "candidate": {"full_acceptance_eligible": false}
                        },
                        {
                            "branch_id": "extent_stopped",
                            "chance_id": "c1",
                            "match": {"verdict": "compatible"},
                            "is_finished": true,
                            "yielded": false,
                            "candidate": {"full_acceptance_eligible": false}
                        }
                    ],
                    "context": {}
                }),
                None,
            )
            .unwrap();
        assert_eq!(wait_and_discard["in_flight_ok"], json!({"intent": "Wait"}));
        assert_eq!(wait_and_discard["extent_stopped"], json!({"intent": "Discard"}));
    }

    #[test]
    fn with_state_list_and_abstract_collection_annotations() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("policy.yaml");
        fs::write(
            dir.path().join("d.py"),
            "from __future__ import annotations
from collections.abc import Mapping, Sequence
import ascout_policy as ap

def rebalance(active: Sequence[ap.CandidateSummary]) -> ap.WithState[list[ap.RebalanceAction]]:
    actions = [ap.RebalanceAction(branch_id=b.branch_id, action=ap.RebalanceOp.PAUSE) for b in active]
    return ap.WithState(actions, {'paused': len(actions)})

def match() -> ap.Match:
    return ap.Match.incompatible()

def dispose(
    parent_branch_id: str,
    candidates: list[ap.DisposeCandidate],
    history: Sequence[ap.ToolRecord],
    action_writes: Mapping[str, ap.ActionWrites],
) -> ap.Dispose:
    assert parent_branch_id == 'auth'
    assert all(c.match.verdict == ap.MatchVerdict.INCOMPATIBLE for c in candidates)
    return ap.Dispose({c.branch_id: ap.Discard() for c in candidates})
",
        ).unwrap();
        fs::write(
            &path,
            "version: 1
language: python
files: [d.py]
select: {max_active_candidates: 2}
rebalance: {function: rebalance}
rules:
  - name: r
    admit: {include: [{kind: tool}]}
    predict: {draft: {thinking: low}}
    extent: {max_steps: 1}
    match: match
    dispose: {function: dispose, history: {mode: transcript_tail, max_entries: 10}}
",
        ).unwrap();
        let engine = PolicyEngine::default();
        let policy = engine.compile(&path).unwrap();
        let out = engine
            .evaluate(
                &policy,
                Decision::Rebalance,
                None,
                &json!({
                    "active": [{"branch_id": "b1", "chance_id": "c1", "assumption_depth": 1, "status": "running"}],
                    "paused": [],
                    "context": {"scheduling": {}, "policy_state": {}}
                }),
                None,
            )
            .unwrap();
        assert_eq!(out["policy_state_patch"], json!({"paused": 1}));
        assert_eq!(out["result"], json!([{"branch_id": "b1", "action": "pause"}]));

        let disp = engine
            .evaluate(
                &policy,
                Decision::Dispose,
                Some("r"),
                &json!({
                    "parent_branch_id": "auth",
                    "candidates": [{
                        "branch_id": "b1",
                        "chance_id": "c1",
                        "rule_name": "r",
                        "operation_id": "op-1",
                        "match": {"verdict": "incompatible"},
                        "is_finished": true,
                        "yielded": false,
                        "candidate": {},
                        "proposal": {},
                        "candidate_results": [],
                        "usage": {},
                        "action_writes": {"mounts": {}, "by_action": [], "truncated": false}
                    }],
                    "context": {"history": []}
                }),
                None,
            )
            .unwrap();
        assert_eq!(disp["b1"], json!({"intent": "Discard"}));
    }
}
