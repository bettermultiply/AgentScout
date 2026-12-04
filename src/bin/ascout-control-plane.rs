use ascout::control_plane::{coordination::{resume::EndedRun, session}, policy::PolicyRecord};
use std::{
    env, fs,
    path::{Path, PathBuf},
};

#[path = "ascout-control-plane/config.rs"]
mod config;
#[path = "ascout-control-plane/execution.rs"]
mod execution;
#[path = "ascout-control-plane/foreground.rs"]
mod foreground;
#[path = "ascout-control-plane/tui.rs"]
mod tui;
#[path = "ascout-control-plane/ui.rs"]
mod ui;
#[path = "ascout-control-plane/view.rs"]
mod view;
#[path = "ascout-control-plane/web.rs"]
mod web;

const HELP: &str = "\
Usage: ascout [pi-root] [options]
       ascout runs

Start AScout in the terminal UI (TUI) by default. The Pi root is optional
when it can be discovered from ASCOUT_PI_ROOT, config, or a sibling checkout.

Commands:
  runs                    List existing runs

Options:
  -h, --help              Show this help and exit
  --web [<address>]       Use the browser UI on a loopback address (default: 127.0.0.1:8080, configurable)
                          Also accepts --web=<address>
  --agent <pi|dsh>        Select the Agent driver (default: pi)
  --cwd <dir>             Set the workspace (default: current directory)
  --policy <name>         Select a Policy by name
  --backend <name>        Select the backend when no Runtime config is supplied (filesystem by default)
  --runtime <file>        Use an explicit Runtime JSON config
  --resume <run-id>       Reopen an existing run
  --model <provider/model> Select the Agent model
  --models <file>         Load an additional models file
  --thinking <level>      Set the Pi thinking level
";

fn take_option(
    args: &mut Vec<String>,
    name: &str,
    optional_value: bool,
) -> Result<Option<String>, String> {
    if let Some(index) = args
        .iter()
        .position(|arg| arg == name || arg.strip_prefix(name).is_some_and(|v| v.starts_with('=')))
    {
        let token = args.remove(index);
        if let Some(value) = token.strip_prefix(&format!("{name}=")) {
            return Ok(Some(value.to_owned()));
        }
        if optional_value && (index >= args.len() || args[index].starts_with('-')) {
            return Ok(Some(String::new()));
        }
        if index >= args.len() {
            return Err(format!("{name} requires a value"));
        }
        Ok(Some(args.remove(index)))
    } else {
        Ok(None)
    }
}

fn resolve_pi_root(
    config: &config::Config,
    positional: Option<String>,
) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let candidate = positional
        .map(PathBuf::from)
        .or_else(|| env::var_os("ASCOUT_PI_ROOT").map(PathBuf::from))
        .or_else(|| config.pi_root.clone())
        .or_else(|| {
            let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../pi");
            path.is_dir().then_some(path)
        })
        .ok_or(
            "Pi root was not found. Set ASCOUT_PI_ROOT, configure pi_root, or run make install",
        )?;
    fs::canonicalize(&candidate)
        .map_err(|e| format!("Pi root {} cannot be opened: {e}", candidate.display()).into())
}

fn resolve_pi_agent_dir(
    config: &config::Config,
) -> Result<Option<PathBuf>, Box<dyn std::error::Error>> {
    if let Some(value) = env::var_os("PI_CODING_AGENT_DIR").filter(|value| !value.is_empty()) {
        let path = PathBuf::from(value);
        // The Agent runs from the workspace, while the Policy provider runs from the launcher cwd.
        if path.is_absolute()
            || path.starts_with("~")
            || path.as_os_str().as_encoded_bytes().starts_with(b"file://")
        {
            return Ok(Some(path));
        }
        return Ok(Some(env::current_dir()?.join(path)));
    }
    let Some(path) = &config.models else {
        return Ok(None);
    };
    if path.file_name().and_then(|name| name.to_str()) != Some("models.json") {
        return Err("AScout config `models` must point to Pi's main models.json. Use --models for an additional provider file.".into());
    }
    if !path.is_file() {
        return Err(format!("Pi models file {} cannot be opened", path.display()).into());
    }
    // Resolve the directory, preserving models.json as the lookup name even if it is a symlink.
    let directory = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    Ok(Some(fs::canonicalize(directory)?))
}

fn make_runtime_config(
    run_dir: &Path,
    workspace: &Path,
) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let path = run_dir.join("runtime-config.json");
    let run_dir = run_dir.canonicalize()?;
    let mut isolated_paths = vec![serde_json::json!(workspace)];
    let tmp = Path::new("/tmp");
    if tmp.is_dir() && !run_dir.starts_with(tmp) && tmp != workspace {
        isolated_paths.push(serde_json::json!({"path": tmp, "publish": false}));
    }
    if let Some(home) = env::var_os("HOME")
        .and_then(|path| fs::canonicalize(path).ok())
        .filter(|path| path.is_dir() && path.parent().is_some())
    {
        // Keep the overlay's upper and snapshot lowers outside its host lower.
        // With the default run directory, isolate existing writable subdirectories instead.
        if run_dir.starts_with(&home) {
            for relative in [".cache", ".config", ".local/state"] {
                let target = home.join(relative);
                if target != workspace
                    && !run_dir.starts_with(&target)
                    && target.canonicalize().is_ok_and(|path| path == target)
                    && target.is_dir()
                {
                    isolated_paths.push(serde_json::json!({"path": target, "publish": false}));
                }
            }
        } else if home != workspace && home != tmp {
            isolated_paths.push(serde_json::json!({"path": home, "publish": false}));
        }
    }
    let value = serde_json::json!({"backend":"filesystem", "control_address":"127.0.0.1:0", "adapter_instance":"ascout-auto", "filesystem":{"state_directory":run_dir.join("fs-state"), "isolated_paths":isolated_paths}});
    fs::write(&path, serde_json::to_vec_pretty(&value)?).map_err(|e| {
        format!(
            "Cannot write generated Runtime config {}: {e}",
            path.display()
        )
    })?;
    Ok(path)
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let _telemetry = ascout::telemetry::init("ascout-control");
    let mut args: Vec<String> = env::args().skip(1).collect();
    if args.iter().any(|arg| matches!(arg.as_str(), "--help" | "-h")) {
        print!("{HELP}");
        return Ok(());
    }
    execution::install_shutdown_handlers()?;
    let agent = match take_option(&mut args, "--agent", false)?.as_deref() {
        None | Some("pi") => foreground::Agent::Pi,
        Some("dsh") => foreground::Agent::Dsh,
        Some(value) => return Err(format!("Unknown Agent {value:?}. Expected pi or dsh").into()),
    };
    let model = take_option(&mut args, "--model", false)?;
    let thinking = take_option(&mut args, "--thinking", false)?;
    let web_value = take_option(&mut args, "--web", true)?;
    let explicit_models = take_option(&mut args, "--models", false)?
        .map(|value| {
            fs::canonicalize(&value)
                .map_err(|e| format!("Models file {value} cannot be opened: {e}"))
        })
        .transpose()?;
    let runtime_option = take_option(&mut args, "--runtime", false)?;
    let policy_name = take_option(&mut args, "--policy", false)?;
    let resume_id = take_option(&mut args, "--resume", false)?;
    let backend_option = take_option(&mut args, "--backend", false)?;
    let cwd = take_option(&mut args, "--cwd", false)?;
    let resume = resume_id.is_some();
    let config = config::Config::load()?;
    let system_log = ascout::control_plane::system_log::SystemLog::open(&config.log_path)?;
    if args == ["runs"] {
        return config.list();
    }
    if args.len() > 1 {
        return Err("Usage: ascout [pi-root] [options]. See ascout --help.".into());
    }
    let (pi_root, pi_agent_dir) = match agent {
        foreground::Agent::Pi => (
            Some(resolve_pi_root(&config, args.pop())?),
            resolve_pi_agent_dir(&config)?,
        ),
        foreground::Agent::Dsh => {
            if resume || !args.is_empty() || explicit_models.is_some() || thinking.is_some() {
                return Err("--resume, pi-root, --models and --thinking are only supported by the Pi driver".into());
            }
            (None, None)
        }
    };
    let (run_id, run_dir) = config.run(resume_id.as_deref())?;
    let run_lock = foreground::lock_run(&run_id, &run_dir)?;
    let ended = resume.then(|| EndedRun::open(&run_dir)).transpose()?;
    if ended
        .as_ref()
        .is_some_and(|run| run.session["driver"] == "dsh")
    {
        return Err("Resuming a dsh run is not supported".into());
    }
    let workspace = fs::canonicalize(
        cwd.map(PathBuf::from)
            .or_else(|| ended.as_ref().and_then(|ended| ended.workspace.clone()))
            .unwrap_or(env::current_dir()?),
    )
    .map_err(|e| format!("Workspace cannot be opened: {e}"))?;
    let saved_policy = if resume && policy_name.is_none() {
        PolicyRecord::read(&run_dir)?
    } else {
        None
    };
    let policy_name = policy_name
        .or_else(|| saved_policy.as_ref().map(|record| record.name.clone()))
        .or_else(|| {
            (matches!(agent, foreground::Agent::Dsh) && !config.default_policy_configured)
                .then(|| "serial-baseline".into())
        });
    let selected_policy = config.select_policy(policy_name)?;
    if run_dir.starts_with(&workspace) {
        return Err(format!("Workspace {} contains the run directory {}. Choose a project subdirectory or use --cwd so AScout's internal fs-state does not overlap the isolated workspace.", workspace.display(), run_dir.display()).into());
    }
    let runtime_option_resolved = runtime_option
        .map(PathBuf::from)
        .or_else(|| env::var_os("ASCOUT_RUNTIME_CONFIG").map(PathBuf::from))
        .or_else(|| config.runtime_config.clone());
    let effective_backend = backend_option.unwrap_or(config.default_backend);
    let runtime = if let Some(path) = runtime_option_resolved.clone() {
        let value: serde_json::Value = serde_json::from_slice(
            &fs::read(&path)
                .map_err(|e| format!("Runtime config {} cannot be opened: {e}", path.display()))?,
        )
        .map_err(|e| format!("Runtime config {} is not valid JSON: {e}", path.display()))?;
        validate_explicit_runtime_workspace(&path, &value, &workspace)?;
        path
    } else if effective_backend == "filesystem" {
        make_runtime_config(&run_dir, &workspace)?
    } else {
        return Err("No Runtime selected. Configure runtime_config, use --runtime, or select filesystem backend".into());
    };
    let _run_notice = RunNotice::new(&run_id);
    let effective_model = model.or_else(|| pi_root.as_ref().and(config.default_model));
    let effective_thinking = thinking.or_else(|| pi_root.as_ref().and(config.default_thinking));
    let prepared = session::Prepared::new(
        run_id.clone(),
        run_dir,
        ended,
        selected_policy.clone(),
        saved_policy,
        runtime,
        session::AgentSettings {
            model: effective_model.clone(),
            models: explicit_models.clone(),
            thinking: effective_thinking.clone(),
        },
        workspace.clone(),
    )?;
    let web_address = web_value
        .map(|value| {
            if value.is_empty() {
                config.web_address.clone()
            } else {
                value
            }
        })
        .filter(|value| !value.is_empty());
    if let Some(address) = web_address {
        let template = web::WebLaunchTemplate {
            runs_dir: config.runs_dir,
            policy_dir: config.policy_dir,
            default_policy_path: selected_policy,
            agent,
            pi_root,
            pi_agent_dir,
            default_workspace: workspace,
            runtime_option: runtime_option_resolved,
            backend: effective_backend,
            default_model: effective_model,
            default_thinking: effective_thinking,
            explicit_models,
            system_log: system_log.clone(),
            adapter_override: config.runtime_adapter,
        };
        web::run(&address, template, run_id, run_lock, prepared)
    } else {
        let _run_lock = run_lock;
        foreground::run(
            prepared,
            agent,
            pi_root.as_deref(),
            pi_agent_dir.as_deref(),
            &system_log,
            config.runtime_adapter.as_deref(),
        )
    }
}

fn validate_explicit_runtime_workspace(
    path: &Path,
    config: &serde_json::Value,
    workspace: &Path,
) -> Result<(), Box<dyn std::error::Error>> {
    if config.get("filesystem").is_none() {
        return Ok(());
    }
    let entries = config
        .get("filesystem")
        .and_then(|value| value.get("isolated_paths"))
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| {
            format!(
                "Runtime config {} must list workspace {} in filesystem.isolated_paths",
                path.display(),
                workspace.display()
            )
        })?;
    let contains_workspace = entries.iter().any(|entry| {
        let candidate = entry.as_str().map(PathBuf::from).or_else(|| {
            entry
                .get("path")
                .and_then(serde_json::Value::as_str)
                .map(PathBuf::from)
        });
        candidate.is_some_and(|candidate| candidate == workspace)
    });
    if !contains_workspace {
        return Err(format!(
            "Runtime config {} does not isolate workspace {}. Add that path to filesystem.isolated_paths so the Agent workspace is available.",
            path.display(), workspace.display()
        ).into());
    }
    Ok(())
}

struct RunNotice(String);
impl RunNotice {
    fn new(run_id: &str) -> Self {
        eprintln!("Run id: {run_id}");
        Self(run_id.into())
    }
}
impl Drop for RunNotice {
    fn drop(&mut self) {
        eprintln!("Run id: {}", self.0);
    }
}
