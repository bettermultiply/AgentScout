use super::*;
use std::fs;
use std::io::Write;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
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
    let network =
        Interceptor::install(&mut manager, &NetworkConfig::default(), directory.path()).unwrap();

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

#[test]
fn simulated_tls_request_uses_local_certificate_and_never_connects_upstream() {
    use rustls::pki_types::pem::PemObject;
    use std::io::Read;
    use std::os::unix::fs::PermissionsExt;

    struct Mock;
    impl NetSimulator for Mock {
        fn simulate(&self, request: NetRequest<'_>) -> io::Result<SimulatedResponse> {
            assert_eq!(
                (request.host, request.method, request.path, request.body),
                ("simulation.test", "POST", "/v1/check", b"data".as_slice())
            );
            Ok(SimulatedResponse {
                status: 202,
                body: b"mock-result".to_vec(),
            })
        }
    }

    let state_dir = tempfile::tempdir().unwrap();
    let ca = tls::Ca::new(state_dir.path()).unwrap();
    let fragment = ca.holder_fragment();
    let crate::runtime::launch_plan::MountEntry::RoBind { source, .. } = &fragment.mounts[0] else {
        panic!("expected mounted certificate bundle");
    };
    assert_eq!(
        fs::metadata(source.with_file_name("ca.key"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    let mut roots = rustls::RootCertStore::empty();
    roots.add_parsable_certificates(
        rustls::pki_types::CertificateDer::pem_file_iter(source)
            .unwrap()
            .flatten(),
    );
    let mut config = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_root_certificates(roots)
    .with_no_client_auth();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];

    let mut registry = SimulatableRegistry::default();
    registry
        .register("*.TEST", "POST", "/v1", Arc::new(Mock))
        .unwrap();
    assert!(
        registry
            .register("simulation.test", "POST", "/v1/check", Arc::new(Mock))
            .is_err()
    );
    assert_eq!(
        registry.entries().collect::<Vec<_>>(),
        [("*.test", "POST", "/v1")]
    );
    let target = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    target.set_nonblocking(true).unwrap();
    let local = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let client = TcpStream::connect(local.local_addr().unwrap()).unwrap();
    client.set_read_timeout(Some(IO_TIMEOUT)).unwrap();
    client.set_write_timeout(Some(IO_TIMEOUT)).unwrap();
    let (server, _) = local.accept().unwrap();
    let mut state = State::default();
    state.environments.insert(
        "env".into(),
        Environment {
            holder: 0,
            background: 0,
            epoch: 3,
            rules: DomainEffect::Mode(EffectMode::Simulate),
        },
    );
    state.commands.insert(
        1,
        Command {
            environment: "env".into(),
            identity: None,
            cmd_id: 1,
            first: false,
            path: state_dir.path().to_owned(),
            terminal: None,
            accesses: BTreeMap::new(),
            truncated: false,
        },
    );
    state.connections.insert(
        1,
        Connection {
            environment: "env".into(),
            command: Some(1),
            client: server.try_clone().unwrap(),
            upstream: None,
            closed: false,
        },
    );
    let state = Mutex::new(state);
    let target_address = target.local_addr().unwrap();
    thread::scope(|scope| {
        let worker =
            scope.spawn(|| proxy::forward(&state, 1, server, target_address, &ca, &registry));
        let tls =
            rustls::ClientConnection::new(Arc::new(config), "simulation.test".try_into().unwrap())
                .unwrap();
        let mut client = rustls::StreamOwned::new(tls, client);
        client.write_all(b"POST /v1/check HTTP/1.1\r\nHost: Simulation.Test.\r\nContent-Length: 4\r\n\r\ndata").unwrap();
        let mut response = String::new();
        client.read_to_string(&mut response).unwrap();
        assert!(response.starts_with("HTTP/1.1 202"), "{response}");
        assert!(
            response.contains("X-AScout-Source: simulator"),
            "{response}"
        );
        assert!(response.ends_with("mock-result"), "{response}");
        worker.join().unwrap().unwrap();
    });
    assert_eq!(
        target.accept().unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    let command = &state.lock().unwrap().commands[&1];
    assert_eq!(command.accesses.values().next().unwrap()["simulated"], true);
    assert!(command.terminal.is_none());
}

#[test]
fn ambiguous_http_authorities_and_protocol_switches_cannot_be_forwarded() {
    use super::http::{Inspection, Request};
    let inspect = |payload: &[u8]| {
        Request::read_head(
            &mut io::empty(),
            &mut payload.to_vec(),
            std::time::Instant::now() + IO_TIMEOUT,
        )
    };
    assert!(matches!(
        inspect(b"GET / HTTP/1.1\r\nHost: a.test\r\nHost: b.test\r\n\r\n"),
        Inspection::Unsupported
    ));
    assert!(matches!(
        inspect(b"CONNECT a.test:443 HTTP/1.1\r\nHost: a.test\r\n\r\n"),
        Inspection::Unsupported
    ));
    assert!(matches!(
        inspect(b"GET / HTTP/1.1\r\nHost: a.test\r\nConnection: Upgrade\r\n\r\n"),
        Inspection::Unsupported
    ));
    assert!(matches!(
        inspect(b"GET / HTTP/1.1\r\n\r\n"),
        Inspection::Unknown
    ));
}
