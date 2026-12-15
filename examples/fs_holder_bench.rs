use ascout::protocol::contract::AgentLaunch;
use ascout::runtime::backend::{Backend, BackendAction, BackendContext, CancelHandle};
use ascout::runtime::backends::filesystem::{FilesystemBackend, FilesystemConfig};
use ascout::runtime::execution_wire::Message;
use serde_json::json;
use std::{collections::BTreeMap, fs, path::Path, time::Instant};

#[path = "../src/runtime/backends/filesystem/scratch_dir.rs"]
mod scratch_dir;
use scratch_dir::ScratchDir;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let root = ScratchDir::new("/var/tmp", "ascout-fs-holder-bench-")?;
    let run = benchmark(root.path());
    let cleanup = root.close();
    match (run, cleanup) {
        (run, Ok(())) => run,
        (Ok(()), Err(cleanup)) => Err(cleanup.into()),
        (Err(run), Err(cleanup)) => Err(format!("{run}; {cleanup}").into()),
    }
}

fn benchmark(root: &Path) -> Result<(), Box<dyn std::error::Error>> {
    let workspace = root.join("workspace");
    fs::create_dir(&workspace)?;
    fs::write(workspace.join("first.txt"), "ready")?;
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(root, fs::Permissions::from_mode(0o755))?;
    let config = FilesystemConfig::new(root.join("state"));
    let backend = FilesystemBackend::new(config)?;
    let launch = AgentLaunch {
        command: "/bin/true".into(),
        args: Vec::new(),
        cwd: workspace,
        log: root.join("holder.log"),
        instance_id: None,
        uid: Some(std::env::var("SUDO_UID")?.parse()?),
        gid: Some(std::env::var("SUDO_GID")?.parse()?),
        env: BTreeMap::new(),
    };
    let iters: u32 = std::env::var("ASCOUT_BENCH_ITERS")
        .ok()
        .map(|v| v.parse())
        .transpose()?
        .unwrap_or(10);
    println!("operation,phase,p50_ms,p95_ms");
    for operation in ["establish", "fork"] {
        let mut samples = [Vec::new(), Vec::new(), Vec::new()];
        for iteration in 0..iters.max(1) {
            let id = format!("{operation}-{iteration}");
            let mut context = BackendContext::new(&id);
            if operation == "fork" {
                context.parent_environment_id = Some("establish-0".into());
            }
            let start = Instant::now();
            if operation == "establish" {
                backend.establish(&context)?;
            } else {
                backend.branch(&context, "establish-0", &id)?;
            }
            let data = start.elapsed();
            backend.start_environment_execution(&context, &launch)?;
            let returned = start.elapsed();
            let response = backend
                .execute(
                    &context,
                    BackendAction::EnvironmentOperation {
                        operation: "read_file",
                        arguments: &Message::from(json!({"path":"first.txt"})),
                    },
                    &CancelHandle::default(),
                )?
                .into_environment()?;
            assert_eq!(
                response.meta["value"]["actual_range"]["limit"], 5,
                "{}",
                response.meta
            );
            let complete = start.elapsed();
            for (phase, duration) in [data, returned, complete].into_iter().enumerate() {
                samples[phase].push(duration.as_secs_f64() * 1e3);
            }
            if id != "establish-0" {
                backend.terminate(&BackendContext::new(&id))?;
                backend.cleanup(&BackendContext::new(&id))?;
            }
        }
        for (phase, mut values) in ["data", "returned", "first_read_ready"]
            .into_iter()
            .zip(samples)
        {
            values.sort_by(f64::total_cmp);
            let percentile = |p: usize| values[(p * values.len()).div_ceil(100) - 1];
            println!(
                "{operation},{phase},{:.3},{:.3}",
                percentile(50),
                percentile(95)
            );
        }
    }
    backend.terminate(&BackendContext::new("establish-0"))?;
    backend.cleanup(&BackendContext::new("establish-0"))?;
    Ok(())
}
