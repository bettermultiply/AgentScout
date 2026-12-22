use std::{error::Error, path::{Path, PathBuf}, sync::Arc};

use ascout::runtime::{
    BackendPolicy, BaseRuntime, RuntimeConfig,
    backend_registry::{BackendInterface, BackendRegistry},
    backends::{builtin, resolve_executable},
    eec::StdioAdapter,
    proxy::RuntimeProxy,
};
use serde_json::Value;

pub(super) const PRIVILEGED_LISTEN: &str = "unix:///run/ascout/runtime.sock";
pub(super) const PRIVILEGED_STATE_DIR: &str = "/var/lib/ascout/fs-state";

fn valid_caller((uid, gid): (u32, u32)) -> Option<(u32, u32)> {
    (uid > 0 && gid > 0 && uid != u32::MAX && gid != u32::MAX).then_some((uid, gid))
}

fn sudo_caller() -> Option<(u32, u32)> {
    let uid = std::env::var("SUDO_UID").ok()?.parse::<u32>().ok()?;
    let gid = std::env::var("SUDO_GID").ok()?.parse::<u32>().ok()?;
    valid_caller((uid, gid))
}

pub(super) fn assemble(
    path: &Path,
    config: RuntimeConfig,
    state_dir: Option<PathBuf>,
    caller: Option<(u32, u32)>,
) -> Result<RuntimeProxy, Box<dyn Error>> {
    let mut registry = BackendRegistry::default();
    use BackendInterface::{Environment, Filesystem, Network};
    let default_state = || -> Result<PathBuf, Box<dyn Error>> {
        Ok(path.parent().ok_or("Runtime config must have a parent directory")?.join("fs-state"))
    };
    let policy = match (config.policy, config.backends.as_slice()) {
        (policy, []) if config.main_missing => {
            let state = state_dir.unwrap_or(default_state()?);
            let implementation = builtin::resolve("filesystem", &serde_json::json!({"state_directory": state}))?;
            registry.register("filesystem", implementation, &[Environment, Filesystem])?;
            policy.unwrap_or_else(|| BackendPolicy::single("filesystem"))
        }
        (_, []) => return Err("Runtime config has no Backends".into()),
        (policy, entries) => {
            let filesystem_count = entries.iter().filter(|entry| entry.kind == "filesystem").count();
            for entry in entries {
                let mut backend_config = entry.config.clone();
                let implementation = if entry.kind == "executable" {
                    let mut declaration = entry.options.clone();
                    declaration.insert("config".into(), backend_config);
                    resolve_executable(&entry.source, &Value::Object(declaration))?
                } else {
                    if !entry.options.is_empty() {
                        return Err(format!("Backend {:?} must put built-in options under config", entry.id).into());
                    }
                    if entry.kind == "filesystem" {
                        let options = backend_config.as_object_mut().ok_or("filesystem config must be a table")?;
                        if !options.contains_key("state_directory") {
                            let state = match &state_dir {
                                Some(state) if filesystem_count == 1 => state.clone(),
                                Some(state) => {
                                    // Validate the ID before using it as a directory name.
                                    if entry.id.is_empty() || entry.id == "." || entry.id == ".." || entry.id.contains('/') {
                                        return Err(format!("invalid filesystem Backend ID {:?}", entry.id).into());
                                    }
                                    state.join(&entry.id)
                                }
                                None if filesystem_count == 1 => default_state()?,
                                None => return Err("multiple filesystem Backends require separate state_directory values or --state-dir".into()),
                            };
                            options.insert("state_directory".into(), serde_json::to_value(state)?);
                        }
                    }
                    builtin::resolve(&entry.kind, &backend_config)?
                };
                let required: &[BackendInterface] = match entry.kind.as_str() {
                    "filesystem" => &[Environment, Filesystem],
                    "network" => &[Network],
                    _ => &[Environment],
                };
                registry.register(&entry.id, implementation, required)?;
            }
            policy.unwrap_or_else(|| {
                let mut execution = entries.iter().filter(|entry| entry.kind != "network");
                match (execution.next(), execution.next()) {
                    (Some(entry), None) => BackendPolicy::single(&entry.id),
                    _ => BackendPolicy::default(),
                }
            })
        }
    };
    let registry = Arc::new(registry);
    let runtime = Arc::new(BaseRuntime::from_registry(config.base_runtime, policy, registry.clone())?);
    for adapter in config.service_adapters {
        let process = StdioAdapter::spawn(&adapter)?;
        runtime.eec().register(adapter.id, Box::new(process))?;
    }
    let caller_identity = if unsafe { libc::geteuid() } == 0 {
        Some(
            caller
                .and_then(valid_caller)
                .or_else(sudo_caller)
                .ok_or("privileged adapter requires --caller <uid>:<gid> or running via sudo from the control plane user's account")?,
        )
    } else {
        None
    };
    Ok(RuntimeProxy { adapter_instance: config.adapter_instance, registry, runtime, caller_identity })
}
