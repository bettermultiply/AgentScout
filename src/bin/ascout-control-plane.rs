use ascout::control_plane::{coordination::{resume::EndedRun, session}, policy::PolicyRecord};
use std::{
    env, fs,
    io::{self, IsTerminal},
    path::{Path, PathBuf},
};

#[path = "ascout-control-plane/config.rs"]
mod config;
#[path = "ascout-control-plane/doctor.rs"]
mod doctor;
#[path = "ascout-control-plane/driver.rs"]
mod driver;
#[path = "ascout-control-plane/execution.rs"]
mod execution;
#[path = "ascout-control-plane/foreground.rs"]
mod foreground;
#[path = "ascout-control-plane/policy_cmd.rs"]
mod policy_cmd;
#[path = "ascout-control-plane/tui.rs"]
mod tui;
#[path = "ascout-control-plane/ui.rs"]
mod ui;
#[path = "ascout-control-plane/view.rs"]
mod view;
#[path = "ascout-control-plane/web.rs"]
mod web;

pub const DEFAULT_RUNTIME_SOCKET: &str = "/run/ascout/runtime.sock";

const HELP: &str = "\
Usage: ascout [options]
       ascout <command>

Start AScout in the terminal UI (TUI) by default, or pass --web to launch and
open the browser UI. Connects to the local runtime service automatically when
/run/ascout/runtime.sock is available.

Commands:
  runs                      List existing runs
  policy                    Compile, evaluate, calibrate, or compare policies
  doctor                    Check runtime service, dependencies, Pi runtime, and auth
  uninstall [--purge]       Uninstall AScout (add --purge to also remove config and runs)

Common options:
  --web [<address>]         Start and open the browser UI (default: 127.0.0.1:8080, auto-shifts if busy)
  --cwd <dir>               Set the workspace directory (default: current directory)
  --model <provider/model>  Select the Agent model
  --thinking <level>        Set the Pi thinking level
  --resume <run-id>         Reopen an existing run
  --policy <name>           Select a Policy by name
  --no-policy-evidence      Do not save policy settlement evidence
  -h, --help                Show this help and exit

Advanced options:
  --agent <pi|dsh>          Select the Agent driver (default: pi)
  --backend <name>          Select the backend when no Runtime config is supplied (default: filesystem)
  --runtime-endpoint <addr> Connect to a specific Runtime endpoint (TCP or unix://)
  --runtime-config <file>   Use an explicit Runtime TOML config in managed mode
  --models <file>           Load an additional provider models file
";

const UNINSTALL_HELP: &str = "\
Usage: ascout uninstall [--purge]

Uninstall AScout binaries, runtime service, and bundled assets without touching
your own ~/.pi/agent directory.

Options:
  --purge     Also remove ~/.config/ascout, logs, runs, and isolated Pi state
  -h, --help  Show this help and exit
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

fn run_uninstall(rest: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    use std::os::unix::process::CommandExt;
    let mut purge = false;
    for arg in rest {
        match arg.as_str() {
            "--purge" => purge = true,
            "-h" | "--help" => {
                print!("{UNINSTALL_HELP}");
                return Ok(());
            }
            other => {
                return Err(format!("Unknown option for uninstall: {other}. See `ascout uninstall --help`.").into());
            }
        }
    }
    let home = env::var_os("HOME").filter(|v| !v.is_empty()).ok_or("HOME is not set")?;
    let script = PathBuf::from(home).join(".local/share/ascout/uninstall.sh");
    if !script.is_file() {
        return Err(format!(
            "Uninstall script not found at {}. If installed from source, run `make {}`; otherwise run `curl -fsSL https://raw.githubusercontent.com/bettermultiply/AgentScout/main/scripts/install.sh | sh -s -- --uninstall{}`.",
            script.display(),
            if purge { "purge" } else { "uninstall" },
            if purge { " --purge" } else { "" }
        )
        .into());
    }
    let mut cmd = std::process::Command::new("sh");
    cmd.arg(&script);
    if purge {
        cmd.arg("--purge");
    }
    let err = cmd.exec();
    Err(format!("Failed to run {}: {err}", script.display()).into())
}

fn main() -> std::process::ExitCode {
    match run() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("Error: {error}");
            std::process::ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    let mut args: Vec<String> = env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("policy") {
        return policy_cmd::run(&args[1..]);
    }
    let _telemetry = ascout::telemetry::init("ascout-control");
    if args.first().map(String::as_str) == Some("uninstall") {
        return run_uninstall(&args[1..]);
    }
    if args.iter().any(|arg| matches!(arg.as_str(), "--help" | "-h")) {
        print!("{HELP}");
        return Ok(());
    }
    let config = config::Config::load()?;
    if args == ["doctor"] {
        return doctor::run(&config);
    }
    let requested_agent = take_option(&mut args, "--agent", false)?;
    let model = take_option(&mut args, "--model", false)?;
    let thinking = take_option(&mut args, "--thinking", false)?;
    let web_option = take_option(&mut args, "--web", true)?;
    let models_option = take_option(&mut args, "--models", false)?;
    let runtime_option = take_option(&mut args, "--runtime-config", false)?;
    let endpoint_option = take_option(&mut args, "--runtime-endpoint", false)?;
    let policy_name = take_option(&mut args, "--policy", false)?;
    let no_policy_evidence = args.iter().position(|arg| arg == "--no-policy-evidence")
        .map(|index| args.remove(index)).is_some();
    let policy_evidence = config.policy_evidence && !no_policy_evidence;
    let resume_id = take_option(&mut args, "--resume", false)?;
    let backend_option = take_option(&mut args, "--backend", false)?;
    let cwd = take_option(&mut args, "--cwd", false)?;
    if args == ["runs"] {
        return config.list();
    }
    if let Some(arg) = args.iter().find(|arg| arg.starts_with('-')) {
        return Err(format!("Unknown option: {arg}. See 'ascout --help'.").into());
    }
    if args.len() > 1 {
        return Err("Usage: ascout [pi-root] [options]. See ascout --help.".into());
    }
    if web_option.is_none() && !(io::stdin().is_terminal() && io::stdout().is_terminal()) {
        return Err("Interactive TUI requires a terminal (TTY). Use 'ascout --web' in non-interactive environments.".into());
    }
    let (existing_run, ended, saved_policy) = if let Some(id) = resume_id {
        let dir = config.reopen_run(&id)?;
        let lock = foreground::lock_run(&id, &dir)?;
        let ended = EndedRun::open(&dir)?;
        let policy = if policy_name.is_none() {
            PolicyRecord::read(&dir)?
        } else {
            None
        };
        (Some((id, dir, lock)), Some(ended), policy)
    } else {
        (None, None, None)
    };
    let web_address = web_option
        .map(|value| {
            if value.is_empty() {
                config.web_address.parse()
            } else {
                value.parse()
            }
        })
        .transpose()?;
    let explicit_models = models_option
        .map(|value| {
            fs::canonicalize(&value)
                .map_err(|e| format!("Models file {value} cannot be opened: {e}"))
        })
        .transpose()?;
    let (runtime_option_resolved, mut runtime_endpoint) = match (runtime_option, endpoint_option) {
        (Some(_), Some(_)) => return Err("--runtime-endpoint conflicts with --runtime-config".into()),
        (Some(path), None) => (Some(PathBuf::from(path)), None),
        (None, Some(endpoint)) => (None, Some(endpoint)),
        (None, None) => match (env::var_os("ASCOUT_RUNTIME_CONFIG"), env::var("ASCOUT_RUNTIME_ENDPOINT").ok()) {
            (Some(_), Some(_)) => return Err("ASCOUT_RUNTIME_ENDPOINT conflicts with ASCOUT_RUNTIME_CONFIG".into()),
            (Some(path), None) => (Some(PathBuf::from(path)), None),
            (None, Some(endpoint)) => (None, Some(endpoint)),
            (None, None) => (config.runtime_config.clone(), config.runtime_endpoint.clone()),
        },
    };
    let effective_backend = backend_option.unwrap_or_else(|| config.default_backend.clone());
    if runtime_endpoint.is_none() && runtime_option_resolved.is_none() {
        if effective_backend != "filesystem" {
            return Err("No Runtime selected. Configure runtime_config, use --runtime-config, or select filesystem backend".into());
        }
        if Path::new(DEFAULT_RUNTIME_SOCKET).exists() {
            runtime_endpoint = Some(format!("unix://{DEFAULT_RUNTIME_SOCKET}"));
        } else if unsafe { libc::geteuid() } != 0 {
            return Err(format!(
                "Runtime service is not running at {DEFAULT_RUNTIME_SOCKET}. Start it with: {}\nRun `ascout doctor` to inspect your setup.",
                doctor::runtime_start_command()
            )
            .into());
        }
    }
    let driver_id = requested_agent
        .as_deref()
        .or_else(|| ended.as_ref().and_then(|run| run.driver.as_deref()))
        .unwrap_or("pi");
    let manifest = driver::lookup(driver_id)?;
    let workspace = match cwd
        .map(PathBuf::from)
        .or_else(|| ended.as_ref().and_then(|run| run.workspace.clone()))
    {
        Some(path) => path,
        None => env::current_dir()?,
    };
    let workspace = fs::canonicalize(&workspace)
        .map_err(|e| format!("Workspace cannot be opened: {}: {e}", workspace.display()))?;
    if !workspace.is_dir() {
        return Err(format!("Workspace {} is not a directory.", workspace.display()).into());
    }
    let runs_dir = config::canonicalize_missing(&config.runs_dir)
        .map_err(|e| format!("Cannot open runs directory {}: {e}", config.runs_dir.display()))?;
    let driver_context = driver::DriverContext::from_config(&config, args.pop());
    let resolved_driver = manifest.resolve(&driver_context)?;
    let policy_name = policy_name
        .or_else(|| saved_policy.as_ref().map(|record| record.name.clone()))
        .or_else(|| {
            (!config.default_policy_configured)
                .then_some(manifest.default_policy)
                .flatten()
                .map(str::to_owned)
        });
    let default_policy = policy_name.unwrap_or_else(|| config.default_policy.clone());
    let selected_policy = config.select_policy(Some(default_policy.clone()))?;
    execution::install_shutdown_handlers()?;
    let system_log = ascout::control_plane::system_log::SystemLog::open(&config.log_path)?;
    let effective_model = model.or_else(|| {
        resolved_driver
            .use_config_model_defaults
            .then_some(config.default_model)
            .flatten()
    });
    let effective_thinking = thinking.or_else(|| {
        resolved_driver
            .use_config_model_defaults
            .then_some(config.default_thinking)
            .flatten()
    });
    if let Some(address) = web_address {
        let template = web::WebLaunchTemplate {
            runs_dir: runs_dir.clone(),
            policy_dir: config.policy_dir,
            default_policy: default_policy
                .strip_suffix("/policy")
                .unwrap_or(&default_policy)
                .to_owned(),
            default_policy_path: selected_policy.clone(),
            policy_evidence,
            default_driver: resolved_driver.clone(),
            driver_context,
            default_workspace: workspace.clone(),
            runtime_option: runtime_option_resolved.clone(),
            runtime_endpoint: runtime_endpoint.clone(),
            default_model: effective_model.clone(),
            default_thinking: effective_thinking.clone(),
            explicit_models: explicit_models.clone(),
            log_path: config.log_path,
            system_log,
            adapter_override: config.runtime_adapter,
        };
        // Without --resume the Web UI starts on a new-conversation draft and
        // creates the run on the first message, so no directory or lock is taken here.
        let initial = match existing_run {
            Some((run_id, run_dir, run_lock)) => {
                let prepared = session::Prepared::new(
                    run_id.clone(),
                    run_dir,
                    resolved_driver.id.to_owned(),
                    ended,
                    selected_policy,
                    saved_policy,
                    runtime_option_resolved,
                    runtime_endpoint,
                    session::AgentSettings {
                        model: effective_model,
                        models: explicit_models,
                        thinking: effective_thinking,
                    },
                    workspace,
                    policy_evidence,
                )?;
                eprintln!("Run id: {run_id}");
                Some((run_id, run_lock, prepared))
            }
            None => None,
        };
        return web::run(address, template, initial);
    }
    // Keep new directories temporary until policy compilation and model-file validation pass.
    let mut new_run = None;
    let (run_id, run_dir, run_lock) = match existing_run {
        Some(run) => run,
        None => {
            fs::create_dir_all(&runs_dir).map_err(|e| {
                format!("Cannot create runs directory {}: {e}", runs_dir.display())
            })?;
            let directory = tempfile::Builder::new()
                .prefix("run-")
                .tempdir_in(&runs_dir)?;
            let dir = directory.path().to_path_buf();
            let id = dir.file_name().unwrap().to_str().unwrap().to_owned();
            let lock = foreground::lock_run(&id, &dir)?;
            new_run = Some(directory);
            (id, dir, lock)
        }
    };
    let prepared = session::Prepared::new(
        run_id.clone(),
        run_dir,
        resolved_driver.id.to_owned(),
        ended,
        selected_policy,
        saved_policy,
        runtime_option_resolved,
        runtime_endpoint,
        session::AgentSettings {
            model: effective_model,
            models: explicit_models,
            thinking: effective_thinking,
        },
        workspace,
        policy_evidence,
    )?;
    if let Some(directory) = new_run {
        let _ = directory.keep();
    }
    eprintln!("Run id: {run_id}");
    let _run_lock = run_lock;
    foreground::run(
        prepared,
        &resolved_driver,
        &system_log,
        config.runtime_adapter.as_deref(),
    )
}
