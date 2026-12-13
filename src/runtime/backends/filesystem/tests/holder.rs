use super::super::*;
use super::support::temp;
use crate::protocol::contract::AgentLaunch;
use crate::runtime::execution_wire::{self as wire, Body, Message};
use crate::runtime::backends::filesystem::process::Processes;
use serde_json::json;
use std::io::BufReader;
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::time::{Duration, Instant};

fn request(socket: UnixStream, value: serde_json::Value) -> serde_json::Value {
    request_message(socket, value.into())
}

fn request_message(mut stream: UnixStream, message: Message) -> serde_json::Value {
    message.write(&mut stream).unwrap();
    let mut reader = BufReader::new(stream);
    loop {
        let event = wire::read(&mut reader, true).unwrap().meta;
        if event.get("exit_code").is_some() || event.get("error").is_some() {
            return event;
        }
    }
}

fn success(socket: UnixStream, command: &str) {
    let result = request(socket, json!({"op":"exec","command":command,"cwd":"/app"}));
    assert_eq!(result["exit_code"], 0, "{command}: {result}");
}

fn launch(backend: &FilesystemBackend, environment: &str, workspace: &Path) -> Processes {
    let launch = AgentLaunch {
        command: "/bin/true".into(),
        args: Vec::new(),
        cwd: workspace.to_path_buf(),
        log: workspace.join("holder-test.log"),
        instance_id: None,
        env: BTreeMap::new(),
    };
    let context = BackendContext {
        environment_id: environment.to_string(),
        ..BackendContext::default()
    };
    let process = Processes::new();
    let fragment = backend.launch_fragment(&context, &launch).unwrap();
    process.launch_holder(&context, &fragment).unwrap();
    process
}

#[test]
fn namespace_holder_runs_concurrent_commands_in_each_branch_mount_namespace() {
    let root = temp();
    let workspace = root.path().join("workspace");
    fs::create_dir(&workspace).unwrap();
    fs::write(workspace.join("base.txt"), "base").unwrap();
    let mut config = FilesystemConfig::new(root.path().join("state"));
    config.force_overlay = true;
    config.allow_overlapping_state_directory = true;
    config.isolated_paths = Some(vec![workspace.clone()]);
    config.isolated_targets = vec![(workspace.clone(), PathBuf::from("/app"))];
    let backend = Arc::new(FilesystemBackend::new(config).unwrap());
    assert!(backend.usable, "native overlay probe failed");
    backend.establish(&BackendContext::new("authority")).unwrap();
    let authority = launch(&backend, "authority", &workspace);

    success(authority.request("authority").unwrap(), "printf parent > /app/from-parent");
    assert!(!workspace.join("from-parent").exists());
    backend
        .fork("authority", "candidate", &[PathScope::Workspace])
        .unwrap();
    let candidate = launch(&backend, "candidate", &workspace);

    success(
        candidate.request("candidate").unwrap(),
        "test \"$(cat /app/from-parent)\" = parent",
    );
    success(authority.request("authority").unwrap(), "printf later > /app/later");
    success(candidate.request("candidate").unwrap(), "test ! -e /app/later");

    let input = request_message(
        candidate.request("candidate").unwrap(),
        Message {
            meta: json!({"op":"exec","command":"cat > /app/input.txt","cwd":"/app"}),
            body: Some(Body::bytes(b"hello".to_vec())),
        },
    );
    assert_eq!(input["exit_code"], 0);
    success(
        candidate.request("candidate").unwrap(),
        "test \"$(cat /app/input.txt)\" = hello",
    );

    let slow_upper = {
        let state = backend.lock().unwrap();
        state.environments["candidate"]
            .mount_for_path(Path::new("/app"))
            .unwrap()
            .upper
            .clone()
    };
    let slow = std::thread::spawn({
        let socket = candidate.request("candidate").unwrap();
        move || {
            let result = request(
                socket,
                json!({"op":"exec","command":"touch /app/slow.started; while [ ! -e /app/slow.release ]; do sleep 0.01; done; echo slow","cwd":"/app"}),
            );
            assert_eq!(result["exit_code"], 0);
        }
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    while !slow_upper.join("slow.started").exists() {
        assert!(Instant::now() < deadline, "slow command did not start");
        std::thread::sleep(Duration::from_millis(5));
    }
    success(candidate.request("candidate").unwrap(), "echo fast");
    assert!(
        !slow.is_finished(),
        "independent connections must not serialize while slow command holds"
    );
    success(candidate.request("candidate").unwrap(), "touch /app/slow.release");
    slow.join().unwrap();

    success(
        candidate.request("candidate").unwrap(),
        "sleep 10 & echo $! > /app/background.pid",
    );
    let state = backend.lock().unwrap();
    let mount = state.environments["candidate"].mount_for_path(Path::new("/app")).unwrap();
    let pid_file = mount.upper.join("background.pid");
    drop(state);
    let pid: i32 = fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    success(candidate.request("candidate").unwrap(), &format!("kill -0 {pid}"));

    let drained = request(candidate.request("candidate").unwrap(), json!({"op":"drain","cancel":true}));
    assert_eq!(drained["exit_code"], 0, "{drained}");
    let alive = request(
        candidate.request("candidate").unwrap(),
        json!({"op":"exec","command":format!("awk '{{ exit ($3 == \"Z\") }}' /proc/{pid}/stat"),"cwd":"/app"}),
    );
    assert_ne!(
        alive["exit_code"], 0,
        "completed command's background writer must stop before drain confirms"
    );
    success(candidate.request("candidate").unwrap(), "echo holder remains available");
    success(
        candidate.request("candidate").unwrap(),
        "sh -c 'while true; do printf x >> /app/bg.tick; sleep 0.02; done' &",
    );
    let bg_tick = slow_upper.join("bg.tick");
    let tick_deadline = Instant::now() + Duration::from_secs(2);
    while !bg_tick.exists() {
        assert!(Instant::now() < tick_deadline, "background writer did not start");
        std::thread::sleep(Duration::from_millis(5));
    }

    candidate.stop("candidate").unwrap();
    candidate.cleanup("candidate").unwrap();
    authority.stop("authority").unwrap();
    authority.cleanup("authority").unwrap();
    let size_after_cleanup = fs::metadata(&bg_tick).map(|m| m.len()).unwrap_or(0);
    std::thread::sleep(Duration::from_millis(80));
    let size_later = fs::metadata(&bg_tick).map(|m| m.len()).unwrap_or(0);
    assert_eq!(
        size_after_cleanup, size_later,
        "environment cleanup must end background work with the holder"
    );
    backend.terminate(&BackendContext::new("candidate")).unwrap();
    backend.cleanup(&BackendContext::new("candidate")).unwrap();
    backend.terminate(&BackendContext::new("authority")).unwrap();
    backend.cleanup(&BackendContext::new("authority")).unwrap();
    assert!(!workspace.join("from-parent").exists());
}

#[test]
fn mid_action_lazy_fork_real_holder_overlay_and_argv_e2e() {
    check_mid_action_lazy_fork(false);
}

#[test]
fn mid_action_exec_continues_without_a_snapshot_on_process_group_fallback() {
    check_mid_action_lazy_fork(true);
}

fn check_mid_action_lazy_fork(force_process_group: bool) {
    use crate::protocol::contract::{EventPayload, ExecutionIdentity};
    use crate::runtime::backend::{BackendAction, BackendActionResult, CancelHandle};
    use std::sync::Mutex;

    let root = temp();
    let workspace = root.path().join("workspace");
    fs::create_dir(&workspace).unwrap();
    fs::write(workspace.join("app.py"), "v1\n").unwrap();

    let mut config = FilesystemConfig::new(root.path().join("state"));
    config.force_overlay = true;
    config.allow_overlapping_state_directory = true;
    config.isolated_paths = Some(vec![workspace.clone()]);
    config.isolated_targets = vec![(workspace.clone(), PathBuf::from("/app"))];
    let mut backend = FilesystemBackend::new(config).unwrap();
    assert!(backend.usable, "native overlay probe failed");
    if force_process_group {
        backend.process = Arc::new(process::Processes::new_process_group());
    } else if backend.process.freeze_mechanism() != process::FreezeMechanism::Cgroup {
        eprintln!("skipping mid-action snapshot checks: no delegated cgroup freezer");
        return;
    }
    let backend = Arc::new(backend);

    let fork_events: Arc<Mutex<Vec<(String, EventPayload)>>> = Arc::new(Mutex::new(Vec::new()));
    let sink_events = Arc::clone(&fork_events);
    backend.set_fork_point_sink(Some(Arc::new(move |context, _, snapshot| {
        let identity = context.execution_identity.clone().unwrap();
        let forked_env_id = format!("snapshot-{}", identity.action_id);
        snapshot(&forked_env_id)?;
        sink_events.lock().unwrap().push((context.environment_id.clone(), EventPayload::ForkPointReached { identity, forked_env_id }));
        Ok(())
    })));

    let mut auth_ctx = BackendContext::new("authority");
    auth_ctx.execution_identity = Some(ExecutionIdentity {
        branch_id: "auth".into(),
        action_id: "act-e2e-1".into(),
    });
    backend.establish(&auth_ctx).unwrap();

    let mut env_vars = BTreeMap::new();
    env_vars.insert("ASCOUT_ACTION_WRITES".into(), "1".into());
    let agent_launch = AgentLaunch {
        command: "/bin/true".into(),
        args: Vec::new(),
        cwd: workspace.clone(),
        log: workspace.join("holder-e2e.log"),
        instance_id: None,
        env: env_vars,
    };
    backend.start_holder(&auth_ctx, &agent_launch).unwrap();
    let cancel = CancelHandle::default();

    // Case A (T2): Clean RAW resolution — W_pre = {/app/app.py}, W_post = ∅.
    let clean_args = json!({
        "command": "printf '%s\\n' v2 > /app/app.py && /bin/true",
        "cwd": "/app",
        "fork_trigger": {
            "statement_offset": "printf '%s\\n' v2 > /app/app.py && ".len()
        }
    });
    let BackendActionResult::Environment(clean_msg) = backend
        .execute(
            &auth_ctx,
            BackendAction::EnvironmentOperation {
                operation: "exec",
                arguments: &clean_args.into(),
            },
            &cancel,
        )
        .unwrap()
    else {
        panic!("expected Environment result");
    };
    assert_eq!(clean_msg.meta["exit_code"], 0, "clean exec failed: {:?}", clean_msg.meta);
    if force_process_group {
        assert!(fork_events.lock().unwrap().is_empty(), "an unconfirmed freeze must not publish a snapshot");
        let upper = super::support::upper_at(&backend, "authority", Path::new("/app/app.py"));
        assert_eq!(fs::read_to_string(upper).unwrap(), "v2\n");
        backend.terminate(&auth_ctx).unwrap();
        backend.cleanup(&auth_ctx).unwrap();
        return;
    }
    assert_eq!(clean_msg.meta["action_writes_post_fork"]["truncated"], false);
    assert_eq!(
        clean_msg.meta["action_writes_post_fork"]["paths"].as_array().unwrap().len(),
        0,
        "clean case must have W_post == ∅: {:?}",
        clean_msg.meta["action_writes_post_fork"]
    );
    let events_a = std::mem::take(&mut *fork_events.lock().unwrap());
    assert_eq!(events_a.len(), 1);
    let (_, EventPayload::ForkPointReached { forked_env_id: snap_a, .. }) = &events_a[0] else {
        panic!("unexpected event: {:?}", events_a[0]);
    };
    let snap_a_ctx = BackendContext::new(snap_a.clone());
    backend.start_holder(&snap_a_ctx, &agent_launch).unwrap();
    let BackendActionResult::Environment(check_a) = backend
        .execute(
            &snap_a_ctx,
            BackendAction::EnvironmentOperation {
                operation: "exec",
                arguments: &json!({
                    "argv": ["/bin/sh", "-c", "test \"$(cat /app/app.py)\" = v2"],
                    "cwd": "/app"
                }).into(),
            },
            &cancel,
        )
        .unwrap()
    else {
        panic!("expected Environment result");
    };
    assert_eq!(check_a.meta["exit_code"], 0, "S_snap must materialize W_pre (v2)");
    backend.terminate(&snap_a_ctx).unwrap();
    backend.cleanup(&snap_a_ctx).unwrap();

    // Case B (T3): Same-path double write (W_pre ∩ W_post = {/app/app.py}) + separate W_post (/app/tail.log).
    auth_ctx.execution_identity = Some(ExecutionIdentity {
        branch_id: "auth".into(),
        action_id: "act-e2e-2".into(),
    });
    let double_args = json!({
        "command": "printf '%s\\n' v3 > /app/app.py && /bin/true && printf '%s\\n' v4 > /app/app.py && printf '%s\\n' post > /app/tail.log",
        "cwd": "/app",
        "fork_trigger": {
            "statement_offset": "printf '%s\\n' v3 > /app/app.py && ".len()
        }
    });
    let BackendActionResult::Environment(double_msg) = backend
        .execute(
            &auth_ctx,
            BackendAction::EnvironmentOperation {
                operation: "exec",
                arguments: &double_args.into(),
            },
            &cancel,
        )
        .unwrap()
    else {
        panic!("expected Environment result");
    };
    assert_eq!(double_msg.meta["exit_code"], 0, "double-write exec failed: {:?}", double_msg.meta);
    let events_b = std::mem::take(&mut *fork_events.lock().unwrap());
    assert_eq!(events_b.len(), 1);
    let (_, EventPayload::ForkPointReached { forked_env_id: snap_b, .. }) = &events_b[0] else {
        panic!("unexpected event: {:?}", events_b[0]);
    };
    // Verify S_snap saw v3 (NOT v4) and NO tail.log!
    let snap_b_ctx = BackendContext::new(snap_b.clone());
    backend.start_holder(&snap_b_ctx, &agent_launch).unwrap();
    let BackendActionResult::Environment(check_b) = backend
        .execute(
            &snap_b_ctx,
            BackendAction::EnvironmentOperation {
                operation: "exec",
                arguments: &json!({
                    "argv": ["/bin/sh", "-c", "test \"$(cat /app/app.py)\" = v3 && test ! -e /app/tail.log"],
                    "cwd": "/app"
                }).into(),
            },
            &cancel,
        )
        .unwrap()
    else {
        panic!("expected Environment result");
    };
    assert_eq!(check_b.meta["exit_code"], 0, "S_snap must see v3 and isolate v4/tail.log");
    backend.terminate(&snap_b_ctx).unwrap();
    backend.cleanup(&snap_b_ctx).unwrap();

    // Verify action_writes_post_fork recorded BOTH /app/app.py (same-path double write!) and /app/tail.log.
    let post_writes = &double_msg.meta["action_writes_post_fork"];
    assert_eq!(post_writes["truncated"], false, "post_writes: {post_writes}");
    let post_paths: Vec<&str> = post_writes["paths"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert!(
        post_paths.iter().any(|p| p.ends_with("/app.py")),
        "same-path double write /app/app.py must appear in W_post: {post_paths:?}"
    );
    assert!(
        post_paths.iter().any(|p| p.ends_with("/tail.log")),
        "/app/tail.log must appear in W_post: {post_paths:?}"
    );

    // Case C (T7): Short-circuit produces zero ForkPointReached events.
    auth_ctx.execution_identity = Some(ExecutionIdentity {
        branch_id: "auth".into(),
        action_id: "act-e2e-3".into(),
    });
    let short_args = json!({
        "command": "false && /bin/true",
        "cwd": "/app",
        "fork_trigger": {
            "statement_offset": "false && ".len()
        }
    });
    let BackendActionResult::Environment(short_msg) = backend
        .execute(
            &auth_ctx,
            BackendAction::EnvironmentOperation {
                operation: "exec",
                arguments: &short_args.into(),
            },
            &cancel,
        )
        .unwrap()
    else {
        panic!("expected Environment result");
    };
    assert_ne!(short_msg.meta["exit_code"], 0);
    assert!(
        fork_events.lock().unwrap().is_empty(),
        "short-circuit must emit zero ForkPointReached events"
    );

    // Case D (Track 0): Native ExecSpec::Argv preserves special shell characters verbatim.
    let BackendActionResult::Environment(argv_res) = backend
        .execute(
            &auth_ctx,
            BackendAction::EnvironmentOperation {
                operation: "exec",
                arguments: &json!({
                    "argv": ["/bin/sh", "-c", "test \"$1\" = 'hello world' && test \"$2\" = '$HOME;uname'", "--", "hello world", "$HOME;uname"],
                    "cwd": "/app"
                }).into(),
            },
            &cancel,
        )
        .unwrap()
    else {
        panic!("expected Environment result");
    };
    assert_eq!(argv_res.meta["exit_code"], 0, "argv exec failed: {:?}", argv_res.meta);

    backend.terminate(&auth_ctx).unwrap();
    backend.cleanup(&auth_ctx).unwrap();
}
