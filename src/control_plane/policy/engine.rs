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
        validate_data(decision, binding, &policy.metrics, data)?;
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
    fn compile_rejects_inconsistent_rule_configurations() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("policy.yaml");
        let engine = PolicyEngine::default();
        fs::write(dir.path().join("decisions.py"), "def decide(data, *, policy_config, capabilities):\n    return {}\n").unwrap();
        let compile = |rules: &str| {
            let yaml = format!(
                "version: 1\nlanguage: python\nfiles: [decisions.py]\nselect: {{max_active_candidates: 2}}\nrebalance: false\nrules:\n{rules}"
            );
            fs::write(&path, yaml).unwrap();
            engine.compile(&path)
        };
        let py = "{file: decisions.py, function: decide}";

        // Rule 1: launch: absent conflicts with exact match and match.outcome, but allows plain Python match.
        let err = compile(&format!(
            "  - name: r1\n    admit: {{include: [{{kind: model_inference}}]}}\n    launch: absent\n    predict: {{draft: {{thinking: low}}}}\n    extent: {{max_steps: 1}}\n    match: {{exact: tool_calls}}\n"
        )).unwrap_err().to_string();
        assert!(err.contains("r1") && err.contains("launch: absent"), "{err}");
        let err = compile(&format!(
            "  - name: r1_out\n    admit: {{include: [{{kind: tool}}]}}\n    launch: absent\n    predict: {{draft: {{thinking: low}}}}\n    extent: {{max_steps: 1}}\n    match: {{file: decisions.py, function: decide, outcome: tool_output}}\n"
        )).unwrap_err().to_string();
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

        // Rule 3: static predict.draft allow_promote: false conflicts with default dispose, but not Python predict/dispose.
        let err = compile(&format!(
            "  - name: r3\n    admit: {{include: [{{kind: model_inference}}]}}\n    predict: {{draft: {{thinking: low, allow_promote: false}}}}\n    extent: {{max_steps: 1}}\n    match: {py}\n"
        )).unwrap_err().to_string();
        assert!(err.contains("r3") && err.contains("allow_promote"), "{err}");
        compile(&format!(
            "  - name: r3_py_predict\n    admit: {{include: [{{kind: model_inference}}]}}\n    predict: {{file: decisions.py, function: decide, defaults: {{thinking: low}}}}\n    extent: {{max_steps: 1}}\n    match: {py}\n"
        )).unwrap();
        compile(&format!(
            "  - name: r3_py_dispose\n    admit: {{include: [{{kind: model_inference}}]}}\n    predict: {{draft: {{thinking: low, allow_promote: false}}}}\n    extent: {{max_steps: 1}}\n    match: {py}\n    dispose: {py}\n"
        )).unwrap();

        // Rule 4: unconditional catch-all rule shadows subsequent rules, but is allowed last.
        let err = compile(&format!(
            "  - name: r4_catchall\n    admit: {{include: [{{}}]}}\n    predict: {{draft: {{thinking: low}}}}\n    extent: {{max_steps: 1}}\n    match: {py}\n  - name: r4_after\n    admit: {{include: [{{kind: tool}}]}}\n    predict: {{draft: {{thinking: low}}}}\n    extent: {{max_steps: 1}}\n    match: {py}\n"
        )).unwrap_err().to_string();
        assert!(err.contains("r4_catchall") && err.contains("shadows"), "{err}");
        compile(&format!(
            "  - name: r4_first\n    admit: {{include: [{{kind: tool}}]}}\n    predict: {{draft: {{thinking: low}}}}\n    extent: {{max_steps: 1}}\n    match: {py}\n  - name: r4_last\n    admit: {{include: [{{}}]}}\n    predict: {{draft: {{thinking: low}}}}\n    extent: {{max_steps: 1}}\n    match: {py}\n"
        )).unwrap();
    }
}
