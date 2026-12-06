use super::*;
use std::fs;
use std::io::Write;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::os::unix::process::CommandExt;
use std::process::Command as ChildCommand;

#[test]
#[ignore = "requires delegated cgroup v2 and privileged BPF attachment"]
fn priv_net_intercept_redirects_both_families_and_enforces_udp() {
    let directory = tempfile::tempdir().unwrap();
    let mut manager = ProcessCgroupManager::new(directory.path()).unwrap();
    assert!(manager.interception_ready());
    let environment = manager.root.as_ref().unwrap().join("env");
    ProcessCgroupManager::prepare_environment(&environment).unwrap();
    let network = NetworkBackend::install(&mut manager, &NetworkConfig::default()).unwrap();

    for (index, ip) in [
        IpAddr::from(Ipv4Addr::LOCALHOST),
        IpAddr::from(Ipv6Addr::LOCALHOST),
    ]
    .into_iter()
    .enumerate()
    {
        let listener = TcpListener::bind(SocketAddr::new(ip, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let responder = thread::spawn(move || {
            let deadline = std::time::Instant::now() + IO_TIMEOUT;
            loop {
                match listener.accept() {
                    Ok((mut socket, _)) => {
                        socket
                            .write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")
                            .unwrap();
                        break;
                    }
                    Err(error)
                        if error.kind() == io::ErrorKind::WouldBlock
                            && std::time::Instant::now() < deadline =>
                    {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(error) => panic!("echo accept: {error}"),
                }
            }
        });
        let mode = DomainEffect::Mode(EffectMode::Allow);
        network.bind("env", &environment, 1, Some(&mode)).unwrap();
        let (path, _) = ProcessCgroupManager::prepare_command(&environment, index as u64)
            .unwrap()
            .unwrap();
        let group = network.register("env", &path, index as u64, None).unwrap();
        let result = run_in(&path, &["tcp", &ip.to_string(), &port.to_string()]);
        assert!(result.success());
        responder.join().unwrap();
        let message = network.finish(group, |rejected| {
            assert!(!rejected);
            (json!({}).into(), false)
        });
        assert_eq!(
            message.meta["action_net_accesses"]["accesses"][0]["port"],
            port
        );
        cgroup::remove_tree(&path).unwrap();
    }

    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port().to_string();
    network
        .bind(
            "env",
            &environment,
            2,
            Some(&DomainEffect::Mode(EffectMode::Deny)),
        )
        .unwrap();
    for (cmd_id, protocol) in ["tcp", "udp"].into_iter().enumerate() {
        let (path, _) = ProcessCgroupManager::prepare_command(&environment, cmd_id as u64)
            .unwrap()
            .unwrap();
        let group = network.register("env", &path, cmd_id as u64, None).unwrap();
        assert!(!run_in(&path, &[protocol, "127.0.0.1", &port]).success());
        let message = network.finish(group, |rejected| {
            assert!(rejected);
            (json!({}).into(), false)
        });
        assert_eq!(message.meta["policy_deny"]["rule_epoch"], 2);
        cgroup::remove_tree(&path).unwrap();
    }
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    network.release("env").unwrap();
}

fn run_in(path: &Path, arguments: &[&str]) -> std::process::ExitStatus {
    let mut procs = fs::OpenOptions::new()
        .write(true)
        .open(path.join("cgroup.procs"))
        .unwrap();
    let mut command = ChildCommand::new("/usr/bin/python3");
    command
        .arg("-c")
        .arg(
            r#"
import socket, sys, time
transport, ip, port = sys.argv[1:]
family = socket.AF_INET6 if ':' in ip else socket.AF_INET
if transport == 'udp':
    with socket.socket(family, socket.SOCK_DGRAM) as sock:
        try:
            sock.sendto(b'local test', (ip, int(port)))
        except PermissionError:
            time.sleep(3)
        raise SystemExit(1)
with socket.socket(family, socket.SOCK_STREAM) as sock:
    sock.settimeout(3)
    sock.connect((ip, int(port)))
    sock.sendall(b'GET / HTTP/1.1\r\nHost: localhost\r\n\r\n')
    assert sock.recv(1024).startswith(b'HTTP/1.1 204')
"#,
        )
        .args(arguments);
    unsafe {
        command.pre_exec(move || procs.write_all(b"0"));
    }
    command.status().unwrap()
}
