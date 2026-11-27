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

use super::compile::{Binding, CompiledPolicy, Definition};
use super::decision::Decision;
use super::validation::{
    check_yaml, invalid, open_source, read_limited, require, source_path, validate_binding,
    validate_data, validate_evaluation,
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
        require(
            definition.fidelity == "Best-effort",
            "only Best-effort is supported; stronger guarantees are not implemented",
        )?;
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
        let mut decisions = BTreeMap::new();
        let mut raw = definition.decisions;
        for decision in Decision::ALL {
            let value = match decision {
                Decision::OpportunityPass | Decision::FeasibilityPass => {
                    let admit = raw
                        .get_mut("admit")
                        .and_then(Value::as_object_mut)
                        .ok_or_else(|| invalid("missing admit"))?;
                    admit
                        .remove(decision.as_str().split('.').nth(1).unwrap())
                        .ok_or_else(|| invalid(format!("missing {}", decision.as_str())))?
                }
                _ => raw
                    .remove(decision.as_str())
                    .ok_or_else(|| invalid(format!("missing {}", decision.as_str())))?,
            };
            let mut binding: Binding = serde_json::from_value(value).map_err(invalid)?;
            if let Some(history) = &binding.history {
                require(
                    decision == Decision::Predict
                        && history.mode == "transcript_tail"
                        && (1..=64).contains(&history.max_entries),
                    "invalid history projection",
                )?;
                binding.inputs.push("history".into());
            }
            if let Some(outcome) = &binding.outcome {
                require(
                    decision == Decision::Match && outcome == "tool_output",
                    "invalid outcome projection",
                )?;
                binding.inputs.push("outcome".into());
            }
            validate_binding(decision, &binding, &files)?;
            decisions.insert(decision, binding);
        }
        require(
            raw.remove("admit")
                .and_then(|v| v.as_object().map(|v| v.is_empty()))
                == Some(true)
                && raw.is_empty(),
            "unknown Decision or admit entry",
        )?;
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
            digest: String::new(),
            policy_model_grant: definition.policy_model_grant,
        };
        if let Some(grant) = policy.policy_model_grant() {
            super::validation::validate_model_grant(grant)?;
        }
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
        data: &Value,
    ) -> io::Result<Value> {
        let binding = &policy.decisions[&decision];
        validate_data(decision, binding, data)?;
        if decision == Decision::OpportunityPass {
            return Ok(json!(policy.opportunity().iter().any(|rule| {
                rule.iter()
                    .all(|(key, expected)| data["op"].get(key) == Some(expected))
            })));
        }
        let result = self.worker(policy)?.evaluate(
            json!({"decision": decision.as_str(), "data": data}),
            Instant::now() + self.timeout,
            &mut denied,
            None,
        )?;
        validate_evaluation(decision, data, &result)?;
        Ok(result)
    }

    pub fn evaluate_with_provider(
        &self,
        policy: &CompiledPolicy,
        decision: Decision,
        data: &Value,
        models: &[String],
        requests: usize,
        provider: &super::ModelProviderProcess,
    ) -> io::Result<Value> {
        self.evaluate_with_capabilities(
            policy,
            decision,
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
        data: &Value,
        models: &[String],
        requests: usize,
        complete: &mut dyn FnMut(&Value, std::time::Instant) -> io::Result<Value>,
    ) -> io::Result<Value> {
        self.evaluate_capability_request(
            policy,
            decision,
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
        data: &Value,
        models: &[String],
        requests: usize,
        complete: &mut dyn FnMut(&Value, Instant) -> io::Result<Value>,
        cancelled: Option<&std::sync::atomic::AtomicBool>,
        timeout: Duration,
    ) -> io::Result<Value> {
        validate_data(decision, &policy.decisions[&decision], data)?;
        let deadline = Instant::now() + timeout;
        let mut remaining = requests;
        if decision == Decision::OpportunityPass {
            return self.evaluate(policy, decision, data);
        }
        let result = self.worker(policy)?.evaluate(
            json!({"decision": decision.as_str(), "data":data,"capabilities":true}),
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
        validate_evaluation(decision, data, &result)?;
        Ok(result)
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

fn denied(_: &Value) -> io::Result<Value> {
    Err(invalid("Policy capability denied"))
}
