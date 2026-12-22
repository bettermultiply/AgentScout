use std::fs;
use std::path::Path;
use std::time::Instant;

use ascout::protocol::contract::{AgentLaunch, DomainEffectRules, EffectMode};
use ascout::runtime::backend::{Backend, BackendAction, BackendContext, CancelHandle};
use ascout::runtime::backends::filesystem::{FilesystemBackend, FilesystemConfig};
use serde_json::{Value, json};

#[path = "../src/runtime/backends/filesystem/scratch_dir.rs"]
mod scratch_dir;
use scratch_dir::ScratchDir;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

const SCENARIOS: [&str; 4] = [
    "non-isolated-storm",
    "isolated-repeat-read",
    "isolated-many-unique",
    "concurrent-mixed-storm",
];

const STORM: &str = r#"
import itertools, os, sys

def files(base):
    for root, _, names in os.walk(base):
        for name in names:
            yield os.path.join(root, name)

scenario, branch, iteration = sys.argv[1:]
if scenario == "non-isolated-storm":
    paths = list(itertools.islice((p for p in files("/usr/lib") if os.path.isfile(p) and not os.path.islink(p)), 200))
    repeats = 5
elif scenario == "isolated-repeat-read":
    paths, repeats = [f"./repeat/f_{i:02d}.txt" for i in range(32)], 313
elif scenario == "isolated-many-unique":
    paths, repeats = itertools.chain(files("./src"), files("./node_modules")), 1
else:
    paths, repeats = [f"./shared/f_{i:02d}.txt" for i in range(64)], 40

for _ in range(repeats):
    for path in paths:
        try:
            with open(path, "rb") as f:
                f.read(1)
        except OSError:
            if scenario != "non-isolated-storm":
                raise

if scenario == "concurrent-mixed-storm":
    out = f"./out_{branch}_{iteration}"
    os.makedirs(out, exist_ok=True)
    for i in range(8):
        with open(f"{out}/w_{i}.txt", "wb") as f:
            f.write(b"ok")
"#;

fn main() -> Result<()> {
    let iters = env_usize("ASCOUT_BENCH_ITERS", 5)?;
    let unique_files = env_usize("ASCOUT_STORM_UNIQUE_FILES", 5000)?;
    let branches = env_usize("ASCOUT_STORM_BRANCHES", 4)?;
    let filter = std::env::var("ASCOUT_STORM_SCENARIOS").unwrap_or_default();
    println!("scenario,mode,p50_ms,p95_ms,reads_dropped,truncated_rate,avg_paths,avg_bytes");
    for scenario in SCENARIOS.into_iter().filter(|name| name.contains(&filter)) {
        for mode in ["baseline", "no-dedup", "full"] {
            run(scenario, mode, iters, unique_files, branches)?;
        }
    }
    Ok(())
}

fn env_usize(name: &str, default: usize) -> Result<usize> {
    let value = std::env::var(name).map_or(default, |s| s.parse().unwrap_or(default));
    if value == 0 {
        return Err(format!("{name} must be greater than zero").into());
    }
    Ok(value)
}

fn run(
    scenario: &str,
    mode: &str,
    iters: usize,
    unique_files: usize,
    branches: usize,
) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let root = ScratchDir::new("/var/tmp", "ascout-read-storm-")?;
    fs::set_permissions(root.path(), fs::Permissions::from_mode(0o755))?;
    let state = root.path().join("state");
    let workspace = root.path().join("workspace");
    fs::create_dir(&state)?;
    fs::create_dir(&workspace)?;
    fs::set_permissions(&workspace, fs::Permissions::from_mode(0o777))?;
    seed_workspace(scenario, &workspace, unique_files)?;

    let mut config = FilesystemConfig::new(state);
    config.action_reads_no_dedup = mode == "no-dedup";
    let backend = FilesystemBackend::new(config)?;
    if !backend.capabilities().effect_protection.fs_intercept {
        return Err("filesystem eBPF LSM interception unavailable (requires root, BPF LSM, cgroup v2, and bpffs)".into());
    }

    let mixed = scenario == "concurrent-mixed-storm";
    let mut launch = AgentLaunch {
        command: "/bin/true".into(),
        args: Vec::new(),
        cwd: workspace,
        log: Default::default(),
        instance_id: None,
        uid: Some(std::env::var("SUDO_UID")?.parse()?),
        gid: Some(std::env::var("SUDO_GID")?.parse()?),
        env: Default::default(),
    };
    if mode != "baseline" {
        launch.env.insert("ASCOUT_ACTION_READS".into(), "1".into());
    }
    if mixed {
        launch.env.insert("ASCOUT_ACTION_WRITES".into(), "1".into());
    }
    let rules = DomainEffectRules {
        fs_write: Some(EffectMode::Allow),
        ..Default::default()
    };
    let mut envs = Vec::new();
    let result = (|| -> Result<()> {
        for idx in 0..if mixed { branches } else { 1 } {
            let id = format!("storm-{scenario}-{mode}-{idx}");
            let ctx = BackendContext::new(&id);
            backend.establish(&ctx)?;
            envs.push(ctx);
            let ctx = envs.last().unwrap();
            launch.log = root.path().join(format!("holder-{idx}.log"));
            backend.start_environment_execution(ctx, &launch)?;
            backend.bind_effect_rules(ctx, &id, &rules)?;
        }

        let mut durations = Vec::with_capacity(iters);
        let (mut dropped, mut truncated, mut paths, mut bytes) = (0, 0, 0, 0);
        for iter in 0..iters {
            let start = Instant::now();
            let exec = |idx, ctx: &BackendContext| {
                let command = format!("python3 -c '{STORM}' {scenario} {idx} {iter}");
                exec_in_env(&backend, ctx, &command)
            };
            let metas = if mixed {
                std::thread::scope(|scope| {
                    let handles: Vec<_> = envs
                        .iter()
                        .enumerate()
                        .map(|(idx, ctx)| scope.spawn(move || exec(idx, ctx)))
                        .collect();
                    handles
                        .into_iter()
                        .map(|handle| handle.join().map_err(|_| "storm worker panicked")?)
                        .collect::<Result<Vec<_>>>()
                })?
            } else {
                vec![exec(0, &envs[0])?]
            };
            durations.push(start.elapsed());
            for reads in metas.iter().filter_map(|meta| meta.get("action_reads")) {
                dropped += reads["dropped"].as_u64().unwrap_or(0);
                truncated += usize::from(reads["truncated"] == true);
                paths += reads["paths"].as_array().map_or(0, Vec::len);
                bytes += serde_json::to_vec(reads)?.len();
            }
        }
        durations.sort_unstable();
        let ms =
            |p: f64| durations[((iters - 1) as f64 * p).round() as usize].as_secs_f64() * 1000.0;
        let mean = |total| total as f64 / (iters * envs.len()) as f64;
        let (p50, p95) = (ms(0.50), ms(0.95));
        let (truncated, paths, bytes) = (mean(truncated), mean(paths), mean(bytes));
        println!(
            "{scenario},{mode},{p50:.3},{p95:.3},{dropped},{truncated:.3},{paths:.1},{bytes:.1}"
        );
        Ok(())
    })();
    for ctx in envs {
        let _ = backend.terminate(&ctx);
        let _ = backend.cleanup(&ctx);
    }
    drop(backend);
    let cleanup = root.close();
    result?;
    cleanup.map_err(Into::into)
}

fn seed_workspace(scenario: &str, workspace: &Path, unique_files: usize) -> Result<()> {
    let (directory, files) = match scenario {
        "isolated-repeat-read" => ("repeat", 32),
        "concurrent-mixed-storm" => ("shared", 64),
        "isolated-many-unique" => {
            fs::create_dir(workspace.join("src"))?;
            fs::write(workspace.join("src/main.rs"), b"fn main() {}\n")?;
            fs::write(workspace.join("src/lib.rs"), b"pub fn f() {}\n")?;
            for i in 0..unique_files {
                let pkg = workspace.join(format!("node_modules/pkg_{:04}", i / 50));
                if i % 50 == 0 {
                    fs::create_dir_all(&pkg)?;
                }
                fs::write(pkg.join(format!("f_{:02}.txt", i % 50)), b"x")?;
            }
            return Ok(());
        }
        _ => return Ok(()),
    };
    let dir = workspace.join(directory);
    fs::create_dir(&dir)?;
    for i in 0..files {
        fs::write(dir.join(format!("f_{i:02}.txt")), b"hello\n")?;
    }
    Ok(())
}

fn exec_in_env(backend: &FilesystemBackend, ctx: &BackendContext, command: &str) -> Result<Value> {
    let meta = backend
        .execute(
            ctx,
            BackendAction::EnvironmentOperation {
                operation: "exec",
                arguments: &json!({"command": command, "timeout": 120}).into(),
            },
            &CancelHandle::default(),
        )?
        .into_environment()?
        .meta;
    if meta["exit_code"] != 0 {
        return Err(format!("command failed in {}: {meta}", ctx.environment_id).into());
    }
    Ok(meta)
}
