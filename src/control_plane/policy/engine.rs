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
    pub embed_models: &'a [String],
    pub requests: usize,
    pub max_prompt_bytes: Option<usize>,
    pub complete: &'a mut CompleteModel<'a>,
    pub embed: Option<&'a mut CompleteModel<'a>>,
    pub cancelled: Option<&'a AtomicBool>,
    pub timeout: Option<Duration>,
}

pub struct PolicyEngine {
    pub(super) python: PathBuf,
    pub(super) timeout: Duration,
    pub(super) offline: bool,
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
            offline: false,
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
            offline: false,
            worker: Mutex::default(),
        })
    }

    /// Engine for local evaluation without access to model or record capabilities.
    pub fn offline() -> Self {
        Self { python: "/usr/bin/python3".into(), offline: true, ..Self::default() }
    }

    pub fn evaluate(
        &self,
        policy: &CompiledPolicy,
        decision: Decision,
        rule_name: Option<&str>,
        data: &Value,
        capability: Option<ModelCapability<'_>>,
    ) -> io::Result<Value> {
        self.evaluate_observed(policy, decision, rule_name, data, capability, |_| {})
    }

    pub(crate) fn evaluate_observed(
        &self,
        policy: &CompiledPolicy,
        decision: Decision,
        rule_name: Option<&str>,
        data: &Value,
        mut capability: Option<ModelCapability<'_>>,
        rejected: impl FnOnce(&Value),
    ) -> io::Result<Value> {
        let binding = policy.binding(decision, rule_name)
            .ok_or_else(|| invalid(format!("missing Policy Decision {}", decision.route(rule_name))))?;
        validate_data(decision, binding, data)?;
        if let Some(result) = declarative_decision(binding, data) {
            return Ok(result);
        }
        let record_dir = (!self.offline).then(|| policy.record_dir.as_deref()).flatten();
        if self.offline {
            capability = None;
        }
        let deadline = Instant::now() + capability.as_ref().and_then(|grant| grant.timeout).unwrap_or(self.timeout);
        let cancelled = capability.as_ref().and_then(|grant| grant.cancelled);
        let route = decision.route(rule_name);
        let request = json!({"decision": route, "data": data, "capabilities": capability.is_some() || record_dir.is_some()});
        let mut result = self.worker(policy)?.evaluate(
            request,
            deadline,
            &mut |operation, request| {
                match operation {
                    "record_read" | "record_write" | "record_delete" | "record_list" =>
                        return super::record::access(record_dir, policy.run_id.as_deref(), operation, request),
                    "model_embed" | "model_complete" => {},
                    _ => return Err(invalid("unknown Policy capability")),
                }
                let grant = capability.as_mut().ok_or_else(|| invalid("Policy capability denied"))?;
                let provider = request["provider"]
                    .as_str()
                    .ok_or_else(|| invalid("invalid provider"))?;
                let model = request["model"]
                    .as_str()
                    .ok_or_else(|| invalid("invalid model"))?;
                let embedding = operation == "model_embed";
                let input = if embedding {
                    request["input"].as_str().or_else(|| request["prompt"].as_str())
                        .ok_or_else(|| invalid("invalid input"))?
                } else {
                    request["prompt"].as_str().ok_or_else(|| invalid("invalid prompt"))?
                };
                let tokens = request["max_tokens"].as_u64().unwrap_or(0);
                if grant.requests == 0 {
                    return Err(invalid("Policy request budget exhausted"));
                }
                if std::time::Instant::now() >= deadline {
                    return Err(invalid("Policy deadline exceeded"));
                }
                if input.len() > grant.max_prompt_bytes.unwrap_or(128 * 1024) {
                    return Err(invalid("Policy prompt exceeds configured limit"));
                }
                if !embedding && (tokens == 0 || tokens > 16384) {
                    return Err(invalid("Policy max_tokens must be between 1 and 16384"));
                }
                if !embedding
                    && let Some(thinking) = request.get("thinking")
                    && !thinking.is_null()
                    && thinking.as_str().is_none_or(|value| value.trim().is_empty())
                {
                    return Err(invalid("Policy thinking must be a non-empty string"));
                }
                let models = if embedding { grant.embed_models } else { grant.models };
                if !models.contains(&format!("{provider}/{model}")) {
                    return Err(invalid("Policy model is not granted"));
                }
                let callback = if embedding {
                    grant.embed.as_deref_mut().ok_or_else(|| invalid("model_embed is not supported by this policy host"))?
                } else {
                    &mut *grant.complete
                };
                grant.requests -= 1;
                callback(request, deadline)
            },
            cancelled,
        )?;
        if let Err(error) = finish_evaluation(decision, binding, data, &mut result) {
            rejected(&result);
            return Err(error);
        }
        Ok(result)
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
        let worker = Arc::new(Worker::start(&policy.manifest(), &self.python, self.offline)?);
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

fn finish_evaluation(decision: Decision, binding: &Binding, data: &Value, output: &mut Value) -> io::Result<()> {
    check_json(output, 0)?;
    if decision == Decision::OnTaskEnd {
        return validate_result(decision, data, output);
    }
    let result = evaluation_result(data, output)?;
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
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedding_uses_a_separate_allowlist_and_the_shared_budget() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("policy.yaml");
        std::fs::write(dir.path().join("decisions.py"), r#"
def on_task_end(speculations, capabilities):
    request = speculations[0]
    for _ in range(request['calls']):
        assert capabilities.model_embed(request) == {'embedding': [1, 2]}
"#).unwrap();
        std::fs::write(&path, r#"version: 1
language: python
files: [decisions.py]
select: {max_active_candidates: 0}
rebalance: false
rules: []
on_task_end: on_task_end
policy_model_grant:
  decisions: [on_task_end]
  models: [mock/complete]
  embed_models: [mock/embed]
  max_requests: 1
  timeout_ms: 5000
  max_prompt_bytes: 1024
"#).unwrap();
        let engine = PolicyEngine::new("/usr/bin/python3".into(), Duration::from_secs(20)).unwrap();
        let policy = engine.compile(&path).unwrap();
        let grant = policy.policy_model_grant().unwrap();
        for (model, chars, calls, supported, expected_calls, error) in [
            ("embed", 512, 1, true, 1, None),
            ("embed", 512, 2, true, 1, Some("request budget exhausted")),
            ("complete", 512, 1, true, 0, Some("model is not granted")),
            ("embed", 513, 1, true, 0, Some("prompt exceeds configured limit")),
            ("embed", 512, 1, false, 0, Some("model_embed is not supported")),
        ] {
            let mut count = 0;
            let mut embed = |request: &Value, deadline| {
                assert_eq!(request["provider"], "mock");
                assert_eq!(request["model"], "embed");
                assert_eq!(request["input"], "é".repeat(chars));
                assert!(request.get("prompt").is_none());
                assert!(deadline > Instant::now());
                count += 1;
                Ok(json!({"embedding":[1, 2]}))
            };
            let result = engine.evaluate(&policy, Decision::OnTaskEnd, None, &json!({
                "task": {}, "authority_actions": [], "meta": {},
                "speculations": [{"provider":"mock", "model":model, "input":"é".repeat(chars), "calls":calls}],
            }), Some(ModelCapability {
                models: &grant.models, embed_models: &grant.embed_models, requests: grant.max_requests,
                max_prompt_bytes: grant.max_prompt_bytes, timeout: None, cancelled: None,
                complete: &mut |_, _| panic!("embedding must not call completion"),
                embed: if supported { Some(&mut embed) } else { None },
            }));
            assert_eq!(count, expected_calls);
            if let Some(error) = error {
                assert!(result.unwrap_err().to_string().contains(error));
            } else {
                result.unwrap();
            }
        }
    }

    #[test]
    fn model_grant_limits_prompt_bytes_before_calling_provider() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("policy.yaml");
        std::fs::write(dir.path().join("decisions.py"), r#"
def on_task_end(speculations, capabilities):
    assert speculations[0]['proposals'][0]['payload'] == speculations[0]['prediction']
    request = {'provider': 'mock', 'model': 'test',
               'prompt': 'é' * speculations[0]['chars'], 'max_tokens': 1}
    if speculations[0]['include_input']:
        request['input'] = 'ok'
    capabilities.model_complete(request)
"#).unwrap();
        let engine = PolicyEngine::new("/usr/bin/python3".into(), Duration::from_secs(20)).unwrap();
        for (setting, limit) in [("", 128 * 1024), ("  max_prompt_bytes: 262144\n", 256 * 1024)] {
            std::fs::write(&path, format!(r#"version: 1
language: python
files: [decisions.py]
select: {{max_active_candidates: 0}}
rebalance: false
rules: []
on_task_end: on_task_end
policy_model_grant:
  decisions: [on_task_end]
  models: [mock/test]
  max_requests: 1
  timeout_ms: 5000
{setting}"#)).unwrap();
            let policy = engine.compile(&path).unwrap();
            let grant = policy.policy_model_grant().unwrap();
            assert_eq!(grant.max_prompt_bytes, (!setting.is_empty()).then_some(limit));
            for (chars, include_input, allowed) in [
                (limit / 2, false, true),
                (limit / 2 + 1, false, false),
                (limit / 2 + 1, true, false),
            ] {
                let mut called = false;
                let result = engine.evaluate(&policy, Decision::OnTaskEnd, None, &json!({
                    "task": {}, "authority_actions": [], "meta": {},
                    "speculations": [{"chars": chars, "include_input": include_input,
                        "prediction": {"value": 1}, "proposals": [{"payload": {"value": 1}}]}],
                }), Some(ModelCapability {
                    models: &grant.models, embed_models: &grant.embed_models, embed: None, requests: grant.max_requests,
                    max_prompt_bytes: grant.max_prompt_bytes, timeout: None, cancelled: None,
                    complete: &mut |request, _| {
                        assert_eq!(request["prompt"], "é".repeat(chars));
                        called = true;
                        Ok(json!({"text": "ok"}))
                    },
                }));
                assert_eq!(called, allowed, "{result:?}");
                if allowed {
                    result.unwrap();
                } else {
                    assert!(result.unwrap_err().to_string().contains("Policy prompt exceeds configured limit"));
                }
            }
        }
    }

    #[test]
    fn model_complete_passes_thinking_and_allows_up_to_16384_tokens() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("policy.yaml");
        std::fs::write(dir.path().join("decisions.py"), r#"
def on_task_end(speculations, capabilities):
    capabilities.model_complete(speculations[0])
"#).unwrap();
        std::fs::write(&path, r#"version: 1
language: python
files: [decisions.py]
select: {max_active_candidates: 0}
rebalance: false
rules: []
on_task_end: on_task_end
policy_model_grant:
  decisions: [on_task_end]
  models: [mock/strong]
  max_requests: 1
  timeout_ms: 5000
"#).unwrap();
        let engine = PolicyEngine::new("/usr/bin/python3".into(), Duration::from_secs(20)).unwrap();
        let policy = engine.compile(&path).unwrap();
        let grant = policy.policy_model_grant().unwrap();

        let mut seen_thinking = None;
        let mut seen_tokens = None;
        engine.evaluate(&policy, Decision::OnTaskEnd, None, &json!({
            "task": {}, "authority_actions": [], "meta": {},
            "speculations": [{"provider": "mock", "model": "strong", "prompt": "review",
                "max_tokens": 16384, "thinking": "high"}],
        }), Some(ModelCapability {
            models: &grant.models, embed_models: &grant.embed_models, embed: None, requests: grant.max_requests,
            max_prompt_bytes: grant.max_prompt_bytes, timeout: None, cancelled: None,
            complete: &mut |request, _| {
                seen_thinking = request["thinking"].as_str().map(str::to_owned);
                seen_tokens = request["max_tokens"].as_u64();
                Ok(json!({"text": "ok"}))
            },
        })).unwrap();
        assert_eq!(seen_thinking.as_deref(), Some("high"));
        assert_eq!(seen_tokens, Some(16384));

        for (bad_req, expected_err) in [
            (json!({"provider": "mock", "model": "strong", "prompt": "review", "max_tokens": 16385}),
             "Policy max_tokens must be between 1 and 16384"),
            (json!({"provider": "mock", "model": "strong", "prompt": "review", "max_tokens": 2048, "thinking": "   "}),
             "Policy thinking must be a non-empty string"),
        ] {
            let err = engine.evaluate(&policy, Decision::OnTaskEnd, None, &json!({
                "task": {}, "authority_actions": [], "meta": {},
                "speculations": [bad_req],
            }), Some(ModelCapability {
                models: &grant.models, embed_models: &grant.embed_models, embed: None, requests: grant.max_requests,
                max_prompt_bytes: grant.max_prompt_bytes, timeout: None, cancelled: None,
                complete: &mut |_, _| panic!("invalid request must be rejected before callback"),
            })).unwrap_err();
            assert!(err.to_string().contains(expected_err), "{err}");
        }
    }
}
