use super::super::mounts::real_writable_mounts;
use super::super::*;
use super::support::*;

#[test]
#[ignore = "requires root, BPF LSM, cgroup v2 and a mount namespace"]
fn priv_fs_intercept_loads_and_enforces_production_hooks() {
    use crate::protocol::contract::{
        AgentLaunch, DomainEffectRules, EffectMode, ExecutionIdentity,
    };
    use crate::runtime::backend::{BackendAction, CancelHandle};
    use serde_json::json;
    use std::sync::{Arc, mpsc};
    use std::time::Duration;

    let root = temp();
    let workspace = root.path().join("workspace");
    let outside = root.path().join("outside");
    fs::create_dir(&workspace).unwrap();
    fs::create_dir(&outside).unwrap();
    // Seed the overlay's lower layer so these writes exercise file_open.
    fs::write(workspace.join("effect.txt"), "original").unwrap();
    fs::write(workspace.join("effect.txt.bak"), "original").unwrap();
    let outside_file = outside.join("effect.txt");
    fs::write(&outside_file, "original").unwrap();

    let mut config = overlapping_state_config(root.path().join("state"));
    config.force_overlay = true;
    config.isolated_paths = Some(vec![workspace.clone()]);
    config.isolated_targets = vec![(workspace.clone(), PathBuf::from("/app"))];
    config.passthrough_rw = vec![outside];
    let backend = FilesystemBackend::new(config).unwrap();
    assert!(
        backend.capabilities().effect_protection.fs_intercept,
        "the backend must load and attach all production BPF LSM hooks"
    );

    let (sender, signals) = mpsc::channel::<FirstWriteSignal>();
    backend.set_first_write_sink(Some(Arc::new(move |signal| {
        let _ = sender.send(signal);
    })));
    let mut context = BackendContext::new("priv-intercept");
    backend.establish(&context).unwrap();
    backend
        .start_environment_execution(
            &context,
            &AgentLaunch {
                command: "/bin/true".into(),
                args: Vec::new(),
                cwd: workspace.clone(),
                log: root.path().join("holder.log"),
                instance_id: None,
                env: BTreeMap::from([("ASCOUT_ACTION_WRITES".into(), "1".into())]),
            },
        )
        .unwrap();
    context.execution_identity = Some(ExecutionIdentity {
        branch_id: "priv-intercept".into(),
        action_id: "write".into(),
    });

    let bind = |fs_write| {
        backend
            .bind_effect_rules(
                &context,
                "priv-intercept",
                &DomainEffectRules {
                    fs_write: Some(fs_write),
                    ..Default::default()
                },
            )
            .unwrap()
    };
    let exec = |command: String| {
        backend
            .execute(
                &context,
                BackendAction::EnvironmentOperation {
                    operation: "exec",
                    arguments: &json!({"command": command, "cwd": "/app", "timeout": 10}).into(),
                },
                &CancelHandle::default(),
            )
            .unwrap()
            .into_environment()
            .unwrap()
            .meta
    };

    bind(EffectMode::Allow);
    let escaped = outside_file.to_str().unwrap().replace('\'', "'\\''");
    let denied = exec(format!("(printf denied >> '{escaped}'); test $? -ne 0"));
    assert_eq!(denied["exit_code"], 0, "{denied}");
    assert!(denied.get("policy_deny").is_none(), "{denied}");
    assert_eq!(fs::read_to_string(&outside_file).unwrap(), "original");

    let outside_device = exec("printf ok > /dev/null".into());
    assert_eq!(outside_device["exit_code"], 0, "{outside_device}");
    assert!(outside_device.get("filesystem_boundary").is_none(), "{outside_device}");
    assert!(signals.try_recv().is_err());
    assert_eq!(
        outside_device["action_writes"],
        json!({"paths": [], "truncated": false})
    );

    bind(EffectMode::Deny);
    let start = std::time::Instant::now();
    let denied = exec("sleep 10 & (printf denied >> /app/effect.txt) || sleep 10; wait".into());
    assert!(start.elapsed() < Duration::from_secs(5), "{denied}");
    assert_eq!(denied["policy_deny"]["domain"], "fs_write", "{denied}");
    assert!(
        denied["policy_deny"]["message"]
            .as_str()
            .unwrap()
            .contains("terminated because filesystem policy forbids writes")
    );
    assert!(signals.try_recv().is_err());
    assert_eq!(
        exec("test \"$(cat /app/effect.txt)\" = original".into())["exit_code"],
        0
    );

    bind(EffectMode::Block);
    let read = exec("cat /app/effect.txt".into());
    assert_eq!(read["exit_code"], 0, "{read}");
    assert!(read.get("effect_write_held").is_none(), "{read}");
    assert!(signals.try_recv().is_err());
    let held = exec("printf held | dd of=/app/effect.txt oflag=append conv=nocreat,notrunc status=none; test \"$(cat /app/effect.txt)\" = originalheld".into());
    assert_eq!(held["exit_code"], 0, "{held}");
    assert_eq!(held["effect_write_held"]["domain"], "fs_write", "{held}");
    let signal = signals.recv_timeout(Duration::from_secs(2)).unwrap();
    assert_eq!(signal.environment_id, context.environment_id);
    assert_eq!(signal.identity, context.execution_identity);
    assert_eq!(
        signal.rule_epoch,
        held["effect_write_held"]["rule_epoch"].as_u64().unwrap()
    );
    assert_eq!(
        held["action_writes"],
        json!({"paths": ["/app/effect.txt"], "truncated": false})
    );

    bind(EffectMode::Allow);
    let allowed = exec(
        "printf allowed | dd of=/app/effect.txt.bak oflag=append conv=nocreat,notrunc status=none"
            .into(),
    );
    assert_eq!(allowed["exit_code"], 0, "{allowed}");
    assert!(allowed.get("effect_write_held").is_none(), "{allowed}");
    let signal = signals.recv_timeout(Duration::from_secs(2)).unwrap();
    assert_eq!(
        signal.path.as_deref(),
        Some(Path::new("/app/effect.txt.bak"))
    );
    assert_eq!(
        allowed["action_writes"],
        json!({"paths": ["/app/effect.txt.bak"], "truncated": false})
    );
    assert_eq!(
        fs::read_to_string(workspace.join("effect.txt")).unwrap(),
        "original"
    );

    backend.terminate(&context).unwrap();
    backend.cleanup(&context).unwrap();
}

#[test]
#[ignore = "requires root, BPF LSM, cgroup v2 and a mount namespace"]
fn priv_fs_intercept_records_negative_lookup_reads() {
    use crate::protocol::contract::{AgentLaunch, DomainEffectRules, EffectMode, ExecutionIdentity};
    use crate::runtime::backend::{BackendAction, CancelHandle};
    use serde_json::json;

    let root = temp();
    let workspace = root.path().join("workspace");
    fs::create_dir_all(workspace.join("sub/deep")).unwrap();
    std::os::unix::fs::symlink("real.toml", workspace.join("dangling.toml")).unwrap();
    std::os::unix::fs::symlink("sub/deep", workspace.join("link")).unwrap();

    let mut config = overlapping_state_config(root.path().join("state"));
    config.force_overlay = true;
    config.isolated_paths = Some(vec![workspace.clone()]);
    config.isolated_targets = vec![(workspace.clone(), PathBuf::from("/app"))];
    let backend = FilesystemBackend::new(config).unwrap();
    assert!(
        backend.capabilities().effect_protection.fs_intercept,
        "the backend must load and attach all production BPF hooks"
    );

    let mut context = BackendContext::new("priv-neg-lookup");
    backend.establish(&context).unwrap();
    backend
        .start_environment_execution(
            &context,
            &AgentLaunch {
                command: "/bin/true".into(),
                args: Vec::new(),
                cwd: workspace,
                log: root.path().join("holder.log"),
                instance_id: None,
                env: BTreeMap::from([("ASCOUT_ACTION_READS".into(), "1".into())]),
            },
        )
        .unwrap();
    context.execution_identity = Some(ExecutionIdentity {
        branch_id: "priv-neg-lookup".into(),
        action_id: "probe".into(),
    });
    backend
        .bind_effect_rules(
            &context,
            "priv-neg-lookup",
            &DomainEffectRules {
                fs_write: Some(EffectMode::Allow),
                ..Default::default()
            },
        )
        .unwrap();

    let meta = backend
        .execute(
            &context,
            BackendAction::EnvironmentOperation {
                operation: "exec",
                arguments: &json!({
                    "command": format!(
                        "test -f local.config || true;                          cat ./sub/../missing.toml 2>/dev/null || true;                          cat /app/dangling.toml 2>/dev/null || true;                          cat /app/link/../via_link.cfg 2>/dev/null || true;                          test -f /usr/lib/ascout_nonexistent_probe.so || true;                          test -f /usr/lib/{}/overlong.so || true",
                        "x".repeat(520)
                    ),
                    "cwd": "/app",
                    "timeout": 10
                })
                .into(),
            },
            &CancelHandle::default(),
        )
        .unwrap()
        .into_environment()
        .unwrap()
        .meta;

    assert_eq!(meta["exit_code"], 0, "{meta}");
    assert_eq!(meta["action_reads"]["truncated"], false, "{meta}");
    let paths: Vec<&str> = meta["action_reads"]["paths"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert!(paths.contains(&"/app/local.config"), "missing stat probe in {paths:?}");
    assert!(paths.contains(&"/app/missing.toml"), "missing open probe in {paths:?}");
    assert!(paths.contains(&"/app/dangling.toml"), "missing dangling symlink in {paths:?}");
    assert!(paths.contains(&"/app/real.toml"), "missing dangling target in {paths:?}");
    assert!(paths.contains(&"/app/link"), "missing traversed dir symlink in {paths:?}");
    assert!(paths.contains(&"/app/sub/via_link.cfg"), "missing symlink+parent target in {paths:?}");
    assert!(
        !paths.iter().any(|p| p.contains("ascout_nonexistent_probe") || p.contains("overlong.so")),
        "out-of-scope negative lookup leaked into {paths:?}"
    );

    backend.terminate(&context).unwrap();
    backend.cleanup(&context).unwrap();
}

fn path_fs_type(path: &Path) -> String {
    Command::new("stat")
        .args(["-f", "-c", "%T"])
        .arg(path)
        .output()
        .ok()
        .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_string())
        .unwrap_or_default()
}

fn mount_of(path: &Path) -> String {
    if let Ok(output) = Command::new("findmnt")
        .args(["-n", "-o", "TARGET,FSTYPE", "-T"])
        .arg(path)
        .output()
        && output.status.success()
    {
        let value = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if !value.is_empty() {
            return value;
        }
    }
    real_writable_mounts()
        .into_iter()
        .filter(|target| path.starts_with(target))
        .max_by_key(|target| target.as_os_str().len())
        .map(|target| target.display().to_string())
        .unwrap_or_else(|| "unknown".to_string())
}

fn layout_diagnostic(backend: &FilesystemBackend, workspace: &Path) -> String {
    let state = &backend.config.state_directory;
    let isolated = backend.overlayable_mounts();
    format!(
        "invalid privileged layout:\n\
             - ASCOUT_PRIV_STATE_DIR state directory: {} (mount: {})\n\
             - ASCOUT_PRIV_WORKSPACE_DIR workspace: {} (mount: {})\n\
             - isolated mounts: {:?}\n\
             The state directory must be on btrfs but outside every mount the backend \
             isolates; the workspace must be on a different writable mount (for example \
             /tmp). On a host where every writable btrfs mount is isolated, put the state \
             directory directly on the btrfs filesystem mounted at /.",
        state.display(),
        mount_of(state),
        workspace.display(),
        mount_of(workspace),
        isolated
    )
}

fn btrfs_layout_backend(
    state_base: &Path,
    environment_base: &Path,
    flatten_entry_limit: usize,
) -> (
    ScratchDir,
    ScratchDir,
    FilesystemBackend,
    PathBuf,
) {
    let state = ScratchDir::new(state_base, "priv-btrfs-state-")
        .expect("create privileged state tempdir");
    let workspace = ScratchDir::new(environment_base, "priv-btrfs-workspace-")
        .expect("create privileged workspace tempdir");
    let base = workspace.path().join("base");
    fs::create_dir_all(&base).unwrap();
    let mut config = FilesystemConfig::new(state.path().join("state"));
    config.fork_flatten_entry_limit = flatten_entry_limit;
    let backend = FilesystemBackend::new(config).unwrap();
    assert_eq!(
        backend.mechanism(),
        FilesystemMechanism::Btrfs,
        "ASCOUT_PRIV_TESTS=1 requires the btrfs data plane (mechanism={}, fork_cost={})",
        backend.mechanism().as_str(),
        backend.fork_cost().as_str()
    );
    (state, workspace, backend, base)
}

fn assert_layout_is_separate(backend: &FilesystemBackend, workspace: &Path) {
    let state = &backend.config.state_directory;
    let state_mount = mount_of(state);
    let workspace_mount = mount_of(workspace);
    assert_ne!(
        state_mount,
        workspace_mount,
        "state directory and workspace must be on different mounts\n{}",
        layout_diagnostic(backend, workspace)
    );
    let overlaps = backend.state_overlap_mounts();
    assert!(
        overlaps.is_empty(),
        "state directory is inside an isolated mount\n{}",
        layout_diagnostic(backend, workspace)
    );
    backend.establish(&BackendContext::new("root")).unwrap_or_else(|error| {
        panic!(
            "default config refused to establish the privileged layout: {error}\n{}",
            layout_diagnostic(backend, workspace)
        )
    });
}

fn run_btrfs_layout_test(test_name: &str, flatten_entry_limit: usize) {
    assert_eq!(
        unsafe { libc::geteuid() },
        0,
        "{test_name}: requires root for the btrfs data plane"
    );
    let state_base = priv_state_root();
    let fs_type = path_fs_type(&state_base);
    assert_eq!(
        fs_type,
        "btrfs",
        "{test_name}: ASCOUT_PRIV_STATE_DIR={} must be on btrfs, found {fs_type}",
        state_base.display()
    );
    let environment_base = priv_workspace_root();
    let (state, workspace, backend, base) =
        btrfs_layout_backend(&state_base, &environment_base, flatten_entry_limit);
    assert_layout_is_separate(&backend, &base);
    eprintln!(
        "{test_name}: mechanism={} fast_delete={} limit={} state={} workspace={}",
        backend.mechanism().as_str(),
        backend.fast_delete(),
        flatten_entry_limit,
        backend.config.state_directory.display(),
        base.display()
    );
    layout_diff_accept_scenario(&backend, &base, flatten_entry_limit);
    drop(backend);
    drop(workspace);
    drop(state);
}

#[test]
#[ignore = "requires privileged btrfs/mount environment"]
fn priv_btrfs_chain_layout() {
    run_btrfs_layout_test("priv_btrfs_chain_layout", 0);
}

#[test]
#[ignore = "requires privileged btrfs/mount environment"]
fn priv_btrfs_flatten_layout() {
    run_btrfs_layout_test("priv_btrfs_flatten_layout", usize::MAX);
}

#[test]
#[ignore = "requires privileged btrfs/mount environment"]
fn priv_btrfs_mixed_generations() {
    assert_eq!(
        unsafe { libc::geteuid() },
        0,
        "priv_btrfs_mixed_generations: requires root for the btrfs data plane"
    );
    let state_base = priv_state_root();
    let fs_type = path_fs_type(&state_base);
    assert_eq!(
        fs_type,
        "btrfs",
        "priv_btrfs_mixed_generations: ASCOUT_PRIV_STATE_DIR={} must be on btrfs, found {fs_type}",
        state_base.display()
    );
    let environment_base = priv_workspace_root();
    let (state, workspace, backend, base) = btrfs_layout_backend(&state_base, &environment_base, 32);
    assert_layout_is_separate(&backend, &base);
    mixed_generations_scenario(&backend, &base);
    drop(backend);
    drop(workspace);
    drop(state);
}
