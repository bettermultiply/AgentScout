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
