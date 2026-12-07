use ascout::protocol::contract::ExecutionAccess;
use ascout::runtime::execution_wire::{self as wire, Message};
use std::io::{BufReader, Read};
use std::os::unix::net::UnixStream;

use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

use ascout::control_plane::gateway::runtime::ControlSession;
use ascout::protocol::contract::{
    EnvironmentState, EventPayload, Operation, OperationResult, PROTOCOL_VERSION, ResultStatus,
};
use serde_json::{Value, json};

static FIRECRACKER_TEST: Mutex<()> = Mutex::new(());

const ADAPTER_INSTANCE: &str = "firecracker-e2e";

fn serial_test() -> std::sync::MutexGuard<'static, ()> {
    FIRECRACKER_TEST
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

struct Assets {
    firecracker: PathBuf,
    kernel: PathBuf,
    rootfs: PathBuf,
}

impl Assets {
    fn locate() -> Self {
        let directory = workspace().join("assets/firecracker");
        let assets = Self {
            firecracker: directory.join("firecracker"),
            kernel: kernel_path(&directory),
            rootfs: directory.join("rootfs.ext4"),
        };
        assert_file(&assets.firecracker);
        assert_file(&assets.kernel);
        assert_file(&assets.rootfs);
        assert!(Path::new("/dev/kvm").exists(), "/dev/kvm is unavailable");
        assets
    }
}

fn kernel_path(directory: &Path) -> PathBuf {
    if let Some(path) = std::env::var_os("ASCOUT_FIRECRACKER_KERNEL") {
        return PathBuf::from(path);
    }
    let mut kernels = fs::read_dir(directory)
        .map(|entries| {
            entries
                .flatten()
                .map(|entry| entry.path())
                .filter(|path| {
                    path.file_name()
                        .and_then(|name| name.to_str())
                        .is_some_and(|name| name.starts_with("vmlinux-"))
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    kernels.sort();
    kernels.pop().unwrap_or_else(|| directory.join("vmlinux"))
}

#[derive(Debug)]
struct NetworkMetadata {
    namespace: String,
    veth_host: String,
    veth_subnet: String,
}

fn environment_network(state_directory: &Path, environment_id: &str) -> Option<NetworkMetadata> {
    let text = fs::read_to_string(state_directory.join(environment_id).join("network")).ok()?;
    let mut lines = text.lines();
    Some(NetworkMetadata {
        namespace: lines.next()?.to_string(),
        veth_host: lines.next()?.to_string(),
        veth_subnet: lines.next()?.to_string(),
    })
}

fn test_subnets(state_directory: &Path) -> Vec<String> {
    fs::read_dir(state_directory)
        .map(|entries| {
            entries
                .flatten()
                .filter_map(|entry| {
                    environment_network(state_directory, &entry.file_name().to_string_lossy())
                })
                .map(|network| network.veth_subnet)
                .collect()
        })
        .unwrap_or_default()
}

struct AdapterHarness {
    session: ControlSession,
    adapter: Child,
    directory: tempfile::TempDir,
    state_directory: PathBuf,
    firecracker: PathBuf,
}

impl AdapterHarness {
    fn start() -> Self {
        let assets = Assets::locate();
        let adapter_binary = built_binary("ascout-runtime-adapter");
        let guest_access_binary = built_binary("ascout-guest-agent");
        assert_file(&adapter_binary);
        assert_file(&guest_access_binary);

        let scratch = tempfile::tempdir().unwrap();
        let directory = scratch.path();
        let state_directory = directory.join("state");
        fs::create_dir(&state_directory).unwrap();
        let config_path = directory.join("adapter.toml");
        fs::write(
            &config_path,
            toml::to_string(&json!({
                "adapter_instance": ADAPTER_INSTANCE,
                "backends": [{"id": "firecracker", "type": "firecracker", "config": {
                    "firecracker_path": assets.firecracker,
                    "kernel_path": assets.kernel,
                    "rootfs_path": assets.rootfs,
                    "guest_access_path": guest_access_binary,
                    "state_directory": state_directory,
                }}],
            }))
            .unwrap(),
        )
        .unwrap();

        let stderr = File::create(directory.join("adapter.stderr.log")).unwrap();
        let mut adapter = Command::new(&adapter_binary)
            .arg("--config")
            .arg(&config_path)
            .args(["--listen", "127.0.0.1:0", "--single-session"])
            .stdout(Stdio::piped())
            .stderr(stderr)
            .spawn()
            .unwrap();

        let (sender, receiver) = std::sync::mpsc::channel();
        let stdout = adapter.stdout.take().unwrap();
        thread::spawn(move || {
            use std::io::BufRead;
            let mut line = String::new();
            let result = std::io::BufReader::new(stdout)
                .read_line(&mut line)
                .map(|_| line);
            let _ = sender.send(result);
        });
        let ready = receiver
            .recv_timeout(Duration::from_secs(5))
            .expect("Runtime Adapter readiness timed out")
            .unwrap();
        let session = ControlSession::connect(
            ready
                .trim_end()
                .strip_prefix("LISTENING ")
                .expect("Runtime readiness line"),
        )
        .unwrap();
        let hello = session
            .wait_for_hello(Duration::from_secs(5))
            .expect("Runtime Adapter did not send hello");
        assert_eq!(hello.protocol_version, PROTOCOL_VERSION);
        assert_eq!(hello.adapter_instance, ADAPTER_INSTANCE);

        Self {
            session,
            adapter,
            directory: scratch,
            state_directory,
            firecracker: Assets::locate().firecracker,
        }
    }

    fn firecracker_process(&self, environment_id: &str) -> ProcessInfo {
        wait_until(Duration::from_secs(5), || {
            let processes = matching_firecracker_processes(
                &self.firecracker,
                environment_id,
                &self.state_directory,
            );
            (processes.len() == 1).then(|| processes[0].clone())
        })
        .unwrap_or_else(|| panic!("no unique Firecracker process for {environment_id}"))
    }

    fn assert_no_firecracker_process(&self, environment_id: &str) {
        assert!(
            wait_until(Duration::from_secs(5), || {
                matching_firecracker_processes(
                    &self.firecracker,
                    environment_id,
                    &self.state_directory,
                )
                .is_empty()
                .then_some(())
            })
            .is_some(),
            "Firecracker process for {environment_id} still exists"
        );
    }

    fn terminate_and_cleanup(&self, environment_id: &str) {
        let _ = self
            .session
            .call(environment_id, Operation::CleanupEnvironment);
    }
}

impl Drop for AdapterHarness {
    fn drop(&mut self) {
        // 测试失败时 cleanup 可能没有执行：先回收残留进程，再清理网络和目录。
        let environments = fs::read_dir(&self.state_directory)
            .map(|entries| {
                entries
                    .flatten()
                    .map(|entry| entry.file_name().to_string_lossy().into_owned())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let state_marker = self.state_directory.to_string_lossy().into_owned();
        for process in all_processes() {
            let command_line = process.arguments.join(" ");
            if command_line.contains("firecracker") && command_line.contains(&state_marker) {
                kill(process.pid);
            }
        }
        for environment in &environments {
            if let Some(network) = environment_network(&self.state_directory, environment) {
                let _ = Command::new("sudo")
                    .args(["-n", "ip", "link", "delete", &network.veth_host])
                    .status();
                let _ = Command::new("sudo")
                    .args(["-n", "ip", "netns", "delete", &network.namespace])
                    .status();
            }
        }
        cleanup_stale_host_rules(&self.state_directory);
        let _ = self.adapter.kill();
        let _ = self.adapter.wait();
    }
}

/// 仅删除本测试子网的规则，同机其他环境也可能使用 `10.213.` 前缀。
fn cleanup_stale_host_rules(state_directory: &Path) {
    let subnets = test_subnets(state_directory);
    if subnets.is_empty() {
        return;
    }
    for (table, chain) in [("filter", "FORWARD"), ("nat", "POSTROUTING")] {
        let output = Command::new("sudo")
            .args(["-n", "iptables", "-t", table, "-S", chain])
            .output();
        let Ok(output) = output else {
            continue;
        };
        for line in String::from_utf8_lossy(&output.stdout).lines() {
            if !line.starts_with("-A ") {
                continue;
            }
            let fields = line.split_whitespace().collect::<Vec<_>>();
            if !fields
                .iter()
                .any(|field| subnets.iter().any(|subnet| subnet == field))
            {
                continue;
            }
            let specification = line[3..].to_string();
            let mut arguments = vec!["-n", "iptables", "-t", table, "-D"];
            arguments.extend(specification.split_whitespace());
            let _ = Command::new("sudo").args(&arguments).status();
        }
    }
}

#[derive(Clone, Debug)]
struct ProcessInfo {
    pid: u32,
    arguments: Vec<String>,
}

#[test]
#[ignore = "requires KVM, rootfs, and passwordless sudo"]
fn pi_sdk_tools_cross_the_real_environment_boundary_without_a_model() {
    let _serial = serial_test();
    let harness = AdapterHarness::start();
    let created = harness
        .session
        .call("", Operation::EstablishEnvironment { isolated_paths: vec![] })
        .unwrap();
    assert_completed_in_state(&created, EnvironmentState::Available);
    let environment = created.environment_id.as_str();
    let second = harness
        .session
        .call("", Operation::EstablishEnvironment { isolated_paths: vec![] })
        .unwrap();
    let output = Command::new("node")
        .arg(workspace().join("tests/fixtures/pi-firecracker-tools.mjs"))
        .env(
            "ASCOUT_TEST_SECOND_ACCESS",
            serde_json::to_string(second.execution_access.as_ref().unwrap()).unwrap(),
        )
        .env(
            "ASCOUT_TEST_ACCESS",
            serde_json::to_string(created.execution_access.as_ref().unwrap()).unwrap(),
        )
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stdout={}\nstderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    println!("{}", String::from_utf8_lossy(&output.stdout));
    harness.terminate_and_cleanup(&second.environment_id);
    harness.terminate_and_cleanup(environment);
    harness.assert_no_firecracker_process(environment);
}

#[test]
#[ignore = "requires KVM, rootfs, and passwordless sudo"]
fn real_microvm_completes_the_full_lifecycle_over_vsock() {
    let _serial = serial_test();
    let harness = AdapterHarness::start();
    let created = harness
        .session
        .call("", Operation::EstablishEnvironment { isolated_paths: vec![] })
        .unwrap();
    assert_completed_in_state(&created, EnvironmentState::Available);
    let environment = created.environment_id.as_str();
    harness.firecracker_process(environment);
    let access = created.execution_access.as_ref().unwrap();
    let generic = |n: u64, operation: &str, arguments: serde_json::Value, body: Option<Vec<u8>>| {
        use ascout::runtime::execution_wire::{self as wire, Body, Message};
        let mut socket = std::os::unix::net::UnixStream::connect(&access.address).unwrap();
        Message {
            meta: json!({"command":"execute","request_id":format!("req-{n}"),"environment_id":environment,"operation_id":format!("generic-{n}"),"operation":operation,"arguments":arguments}),
            body: body.map(Body::bytes),
        }.write(&mut socket).unwrap();
        let mut reader = std::io::BufReader::new(socket);
        loop {
            let event = wire::read(&mut reader, false).unwrap();
            if event.meta["event"] == "terminal" {
                assert_eq!(event.meta["status"], "succeeded", "{}", event.meta);
                return event;
            }
            assert_ne!(event.meta["event"], "rejected", "{}", event.meta);
        }
    };
    assert_eq!(
        generic(
            1,
            "write_file",
            json!({"path":"/root/generic-bytes"}),
            Some(vec![0, 255, 10])
        )
        .meta["value"]["bytes_written"],
        3
    );
    let result = generic(2, "read_file", json!({"path":"/root/generic-bytes"}), None);
    let mut bytes = [0; 3];
    std::io::Read::read_exact(&mut result.body.unwrap().reader(), &mut bytes).unwrap();
    assert_eq!(bytes, [0, 255, 10]);
    assert_eq!(
        generic(
            3,
            "exec",
            json!({"cwd":"/root","command":"test -f generic-bytes; printf generic"}),
            None
        )
        .meta["exit_code"],
        0
    );
    assert_command(
        created.execution_access.as_ref().unwrap(),
        &["sh", "-c", "printf inherited > /root/ascout-state"],
        0,
        "",
    );

    let suspended = harness
        .session
        .call(environment, Operation::SuspendEnvironment)
        .unwrap();
    assert_completed_in_state(&suspended, EnvironmentState::Suspended);
    assert_eq!(
        firecracker_vm_state(&harness.firecracker_process(environment)),
        "Paused"
    );

    let resumed = harness
        .session
        .call(environment, Operation::ResumeEnvironment)
        .unwrap();
    assert_completed_in_state(&resumed, EnvironmentState::Available);
    assert_eq!(
        firecracker_vm_state(&harness.firecracker_process(environment)),
        "Running"
    );
    assert_command(
        created.execution_access.as_ref().unwrap(),
        &["cat", "/root/ascout-state"],
        0,
        "inherited",
    );

    let cleaned = harness
        .session
        .call(environment, Operation::CleanupEnvironment)
        .unwrap();
    assert_completed_in_state(&cleaned, EnvironmentState::Cleaned);
    harness.assert_no_firecracker_process(environment);
    assert_state_directory_has_no_environment(&harness.state_directory, environment);
}

#[test]
#[ignore = "requires KVM, rootfs, and passwordless sudo"]
fn retrying_an_establish_request_does_not_create_a_second_microvm() {
    let _serial = serial_test();
    let harness = AdapterHarness::start();
    let request_id = "establish-retry";

    let result = harness
        .session
        .call_with_id(request_id, "", Operation::EstablishEnvironment { isolated_paths: vec![] })
        .unwrap();
    assert_completed_in_state(&result, EnvironmentState::Available);
    let environment = result.environment_id.as_str();
    harness
        .session
        .send(request_id, "", Operation::EstablishEnvironment { isolated_paths: vec![] })
        .unwrap();
    thread::sleep(Duration::from_millis(300));

    let processes =
        matching_firecracker_processes(&harness.firecracker, environment, &harness.state_directory);
    assert_eq!(
        processes.len(),
        1,
        "retry created another Firecracker process"
    );
    harness.terminate_and_cleanup(environment);
}

#[test]
#[ignore = "requires KVM, rootfs, and passwordless sudo"]
fn cancelling_an_in_flight_guest_operation_allows_suspend() {
    let _serial = serial_test();
    let harness = AdapterHarness::start();
    let created = harness
        .session
        .call("", Operation::EstablishEnvironment { isolated_paths: vec![] })
        .unwrap();
    assert_completed_in_state(&created, EnvironmentState::Available);
    let environment = created.environment_id.as_str();

    let access = created.execution_access.as_ref().unwrap();
    let (id, mut execution) = start_guest_exec(
        access,
        "sleep 30 & echo $! > /tmp/ascout-interrupted-pid; printf ready; wait",
    );
    assert_eq!(
        wire::read(&mut execution, false).unwrap().meta["event"],
        "accepted"
    );
    let ready = wire::read(&mut execution, false).unwrap();
    assert_eq!(ready.meta["event"], "output");
    let mut cancel = UnixStream::connect(&access.address).unwrap();
    cancel
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    wire::write_header(
        &mut cancel,
        &json!({
            "command": "cancel", "operation_id": id, "environment_id": environment,
        }),
    )
    .unwrap();
    assert_eq!(read_guest_exec(execution).0.meta["status"], "cancelled");
    let suspended = harness
        .session
        .call(environment, Operation::SuspendEnvironment)
        .unwrap();
    assert_completed_in_state(&suspended, EnvironmentState::Suspended);
    assert_eq!(
        firecracker_vm_state(&harness.firecracker_process(environment)),
        "Paused"
    );

    assert_completed_in_state(
        &harness
            .session
            .call(environment, Operation::ResumeEnvironment)
            .unwrap(),
        EnvironmentState::Available,
    );
    assert_command(
        created.execution_access.as_ref().unwrap(),
        &[
            "sh",
            "-c",
            "pid=$(cat /tmp/ascout-interrupted-pid) || exit 1; \
             for i in 1 2 3 4 5 6 7 8 9 10; do \
               state=$(awk '{print $3}' /proc/$pid/stat 2>/dev/null); \
               case \"$state\" in ''|Z) exit 0;; esac; sleep 0.1; \
             done; exit 1",
        ],
        0,
        "",
    );

    harness.terminate_and_cleanup(environment);
}

#[test]
#[ignore = "requires KVM, rootfs, and passwordless sudo"]
fn killing_firecracker_emits_an_environment_state_event() {
    let _serial = serial_test();
    let harness = AdapterHarness::start();
    let created = harness
        .session
        .call("", Operation::EstablishEnvironment { isolated_paths: vec![] })
        .unwrap();
    assert_completed_in_state(&created, EnvironmentState::Available);
    let environment = created.environment_id.as_str();

    kill(harness.firecracker_process(environment).pid);
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let event = loop {
        let event = harness
            .session
            .wait_event(deadline.saturating_duration_since(std::time::Instant::now()))
            .expect("no state event after killing Firecracker");
        if matches!(event.payload, EventPayload::EnvironmentStateChanged { .. }) {
            break event;
        }
    };
    assert_eq!(event.environment_id, environment);
    match event.payload {
        EventPayload::EnvironmentStateChanged {
            previous, current, ..
        } => {
            assert_eq!(previous, Some(EnvironmentState::Available));
            assert_eq!(current, EnvironmentState::Terminated);
        }
        _ => unreachable!("filtered to environment state events"),
    }

    let cleaned = harness
        .session
        .call(environment, Operation::CleanupEnvironment)
        .unwrap();
    assert_completed_in_state(&cleaned, EnvironmentState::Cleaned);
}

#[test]
#[ignore = "requires KVM, rootfs, and passwordless sudo"]
fn branch_restores_real_siblings_with_inherited_process_and_disk_state() {
    let _serial = serial_test();
    let harness = AdapterHarness::start();
    let created = harness
        .session
        .call("", Operation::EstablishEnvironment { isolated_paths: vec![] })
        .unwrap();
    assert_completed_in_state(&created, EnvironmentState::Available);
    let parent = created.environment_id.as_str();
    let mut children = Vec::new();
    assert_command(
        created.execution_access.as_ref().unwrap(),
        &[
            "sh",
            "-c",
            "printf inherited > /root/ascout-state; sleep 300 >/dev/null 2>&1 & echo $! > /root/ascout-marker.pid",
        ],
        0,
        "",
    );

    for _ in 0..2 {
        let branch = harness
            .session
            .call(
                parent,
                Operation::BranchEnvironment {
                    agent: None,
                    environment_base: Default::default(),
                    base_mark_id: None,
                },
            )
            .unwrap();
        assert_eq!(branch.status, ResultStatus::Completed, "{branch:?}");
        assert_ne!(branch.environment_id, parent);
        assert!(
            !children
                .iter()
                .any(|previous: &ExecutionAccess| previous.environment_id == branch.environment_id)
        );
        children.push(branch.execution_access.unwrap());
        let child = children.last().unwrap().environment_id.as_str();
        harness.firecracker_process(child);
        assert_command(
            children.last().unwrap(),
            &["cat", "/root/ascout-state"],
            0,
            "inherited",
        );
        assert_command(
            children.last().unwrap(),
            &["sh", "-c", "kill -0 $(cat /root/ascout-marker.pid)"],
            0,
            "",
        );
    }

    let child_a = children[0].environment_id.as_str();
    let child_b = children[1].environment_id.as_str();
    assert_command(
        &children[0],
        &["sh", "-c", "printf child-a > /root/child-a-only"],
        0,
        "",
    );
    for access in [created.execution_access.as_ref().unwrap(), &children[1]] {
        assert_command(access, &["sh", "-c", "test ! -e /root/child-a-only"], 0, "");
    }

    for environment in [parent, child_a, child_b] {
        harness.terminate_and_cleanup(environment);
        harness.assert_no_firecracker_process(environment);
    }
}

#[test]
#[ignore = "requires KVM, rootfs, and passwordless sudo"]
fn ssh_diagnostic_reaches_a_real_microvm() {
    let _serial = serial_test();
    let harness = AdapterHarness::start();
    let created = harness
        .session
        .call("", Operation::EstablishEnvironment { isolated_paths: vec![] })
        .unwrap();
    assert_completed_in_state(&created, EnvironmentState::Available);
    let environment = created.environment_id.as_str();

    let private_key = harness.directory.path().join("ubuntu-24.04.id_rsa");
    fs::copy(
        workspace().join("assets/firecracker/ubuntu-24.04.id_rsa"),
        &private_key,
    )
    .unwrap();
    let mut permissions = fs::metadata(&private_key).unwrap().permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut permissions, 0o600);
    fs::set_permissions(&private_key, permissions).unwrap();

    let namespace = environment_network(&harness.state_directory, environment)
        .expect("environment network metadata is missing")
        .namespace;
    let output = wait_until(Duration::from_secs(30), || {
        ssh_into_network(&namespace, &private_key, "printf ascout-ssh").ok()
    })
    .expect("SSH did not reach the Firecracker guest");
    assert_eq!(output, "ascout-ssh");

    harness.terminate_and_cleanup(environment);
}

#[test]
#[ignore = "requires KVM, rootfs, and passwordless sudo"]
// Also requires a configured external model service.
fn codex_starts_and_reaches_the_model_service() {
    let _serial = serial_test();
    let harness = AdapterHarness::start();
    let created = harness
        .session
        .call("", Operation::EstablishEnvironment { isolated_paths: vec![] })
        .unwrap();
    assert_completed_in_state(&created, EnvironmentState::Available);
    let environment = created.environment_id.as_str();

    let (result, stdout, stderr) = guest_exec(
        created.execution_access.as_ref().unwrap(),
        "cd /root && export HOME=/root && export PATH=$(dirname $(readlink /usr/local/bin/codex)):$PATH && timeout 120 codex exec --skip-git-repo-check \"hi\" </dev/null",
    );
    assert_eq!(result.meta["status"], "succeeded", "{}", result.meta);
    assert_eq!(result.meta["exit_code"], 0, "stderr: {stderr}");
    assert!(!stdout.trim().is_empty(), "codex produced no output");

    harness.terminate_and_cleanup(environment);
}

fn guest_exec(access: &ExecutionAccess, command: &str) -> (Message, String, String) {
    read_guest_exec(start_guest_exec(access, command).1)
}

fn start_guest_exec(access: &ExecutionAccess, command: &str) -> (String, BufReader<UnixStream>) {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let id = format!(
        "guest-test-{}",
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    );
    let mut socket = UnixStream::connect(&access.address).unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(180)))
        .unwrap();
    wire::write_header(
        &mut socket,
        &json!({
            "command": "execute", "request_id": id, "operation_id": id,
            "environment_id": access.environment_id, "operation": "exec",
            "arguments": {"command": command},
        }),
    )
    .unwrap();
    (id, BufReader::new(socket))
}

fn read_guest_exec(mut reader: BufReader<UnixStream>) -> (Message, String, String) {
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    loop {
        let event = wire::read(&mut reader, false).unwrap();
        match event.meta["event"].as_str() {
            Some("terminal") => {
                return (
                    event,
                    String::from_utf8(stdout).unwrap(),
                    String::from_utf8(stderr).unwrap(),
                );
            }
            Some("accepted") => {}
            Some("output") => {
                let buffer = match event.meta["value"]["stream"].as_str() {
                    Some("stdout") => &mut stdout,
                    Some("stderr") => &mut stderr,
                    _ => continue,
                };
                if let Some(body) = event.body {
                    body.reader().read_to_end(buffer).unwrap();
                }
            }
            _ => panic!("unexpected execution event: {}", event.meta),
        }
    }
}

fn assert_command(access: &ExecutionAccess, command: &[&str], exit_code: i32, stdout: &str) {
    let command = command
        .iter()
        .map(|part| format!("'{}'", part.replace('\'', "'\"'\"'")))
        .collect::<Vec<_>>()
        .join(" ");
    let (result, actual, stderr) = guest_exec(access, &command);
    assert_eq!(result.meta["status"], "succeeded", "{}", result.meta);
    assert_eq!(result.meta["exit_code"], exit_code, "stderr: {stderr}");
    assert_eq!(actual, stdout);
}

fn assert_completed_in_state(result: &OperationResult, state: EnvironmentState) {
    assert_eq!(result.status, ResultStatus::Completed, "{result:?}");
    assert_eq!(result.environment_state, Some(state), "{result:?}");
}

fn assert_state_directory_has_no_environment(state_directory: &Path, environment_id: &str) {
    let residue = fs::read_dir(state_directory)
        .unwrap()
        .flatten()
        .any(|entry| entry.file_name().to_string_lossy().contains(environment_id));
    assert!(!residue, "cleanup left resources for {environment_id}");
}

fn firecracker_vm_state(process: &ProcessInfo) -> String {
    let socket = argument_after(&process.arguments, "--api-sock")
        .expect("Firecracker process has no --api-sock argument");
    let output = Command::new("curl")
        .args([
            "--silent",
            "--show-error",
            "--max-time",
            "5",
            "--unix-socket",
            socket,
        ])
        .arg("http://localhost/")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "curl failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let response: Value = serde_json::from_slice(&output.stdout).unwrap();
    response["state"].as_str().unwrap().to_string()
}

fn argument_after<'a>(arguments: &'a [String], name: &str) -> Option<&'a str> {
    arguments
        .windows(2)
        .find(|pair| pair[0] == name)
        .map(|pair| pair[1].as_str())
}

fn matching_firecracker_processes(
    binary: &Path,
    environment_id: &str,
    state_directory: &Path,
) -> Vec<ProcessInfo> {
    let binary = binary
        .canonicalize()
        .unwrap_or_else(|_| binary.to_path_buf());
    let environment_directory = state_directory.join(environment_id);
    let environment_directory = environment_directory.to_string_lossy().into_owned();
    all_processes()
        .into_iter()
        .filter(|process| {
            process
                .arguments
                .first()
                .map(PathBuf::from)
                .and_then(|path| path.canonicalize().ok())
                .is_some_and(|path| path == binary)
                && argument_after(&process.arguments, "--id") == Some(environment_id)
                && process
                    .arguments
                    .iter()
                    .any(|argument| argument.contains(&environment_directory))
        })
        .collect()
}

fn all_processes() -> Vec<ProcessInfo> {
    fs::read_dir("/proc")
        .unwrap()
        .flatten()
        .filter_map(|entry| {
            let pid = entry.file_name().to_string_lossy().parse::<u32>().ok()?;
            let command_line = fs::read(entry.path().join("cmdline")).ok()?;
            let arguments = command_line
                .split(|byte| *byte == 0)
                .filter(|argument| !argument.is_empty())
                .map(|argument| String::from_utf8_lossy(argument).into_owned())
                .collect::<Vec<_>>();
            (!arguments.is_empty()).then_some(ProcessInfo { pid, arguments })
        })
        .collect()
}

fn kill(pid: u32) {
    let _ = Command::new("kill")
        .args(["-KILL", &pid.to_string()])
        .status();
}

fn wait_until<T>(timeout: Duration, mut check: impl FnMut() -> Option<T>) -> Option<T> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(value) = check() {
            return Some(value);
        }
        if Instant::now() >= deadline {
            return None;
        }
        thread::sleep(Duration::from_millis(100));
    }
}

fn built_binary(name: &str) -> PathBuf {
    if name == "ascout-runtime-adapter"
        && let Some(path) = option_env!("CARGO_BIN_EXE_ascout-runtime-adapter")
    {
        return PathBuf::from(path);
    }
    if name == "ascout-guest-agent"
        && let Some(path) = option_env!("CARGO_BIN_EXE_ascout-guest-agent")
    {
        return PathBuf::from(path);
    }
    workspace().join("target/debug").join(name)
}

fn workspace() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn assert_file(path: &Path) {
    assert!(
        path.is_file(),
        "required file is missing: {}",
        path.display()
    );
}

const GUEST_IP: &str = "172.16.0.2";

fn ssh_into_network(namespace: &str, private_key: &Path, command: &str) -> Result<String, String> {
    let output = Command::new("sudo")
        .args(["-n", "ip", "netns", "exec", namespace])
        .args([
            "setpriv",
            "--reuid",
            &current_user(),
            "--regid",
            &current_group(),
            "--init-groups",
        ])
        .args([
            "ssh",
            "-F",
            "/dev/null",
            "-o",
            "BatchMode=yes",
            "-o",
            "ConnectTimeout=2",
            "-o",
            "StrictHostKeyChecking=no",
            "-o",
            "UserKnownHostsFile=/dev/null",
            "-i",
        ])
        .arg(private_key)
        .arg(format!("root@{GUEST_IP}"))
        .arg(command)
        .output()
        .map_err(|error| error.to_string())?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    } else {
        Err(String::from_utf8_lossy(&output.stderr).trim().to_string())
    }
}

fn current_user() -> String {
    String::from_utf8_lossy(&Command::new("id").arg("-un").output().unwrap().stdout)
        .trim()
        .to_string()
}

fn current_group() -> String {
    String::from_utf8_lossy(&Command::new("id").arg("-gn").output().unwrap().stdout)
        .trim()
        .to_string()
}
