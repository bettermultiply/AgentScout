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

fn mock_registry(path: &str, request: &'static [u8], response: &'static [u8]) -> Coordinator {
    use crate::runtime::eec::{Description, Invocation, ServiceAdapter};
    struct Mock { path: String, request: &'static [u8], response: &'static [u8] }
    impl ServiceAdapter for Mock {
        fn describe(&mut self) -> io::Result<Description> {
            Ok(serde_json::from_value(json!({"network":[{"domain":"simulation.test","method":"POST","path":self.path}]}))?)
        }
        fn fork(&mut self, _: Option<&str>, _: &str) -> io::Result<()> { Ok(()) }
        fn simulate(&mut self, _: &str, _: &str, invocation: &Invocation) -> io::Result<Value> {
            let Invocation::Http { body, .. } = invocation else { panic!("expected HTTP") };
            assert_eq!(body, self.request);
            Ok(json!({"status":202,"body":self.response}))
        }
        fn commit(&mut self, _: &str) -> io::Result<Vec<String>> { Ok(Vec::new()) }
        fn discard(&mut self, _: &str) -> io::Result<()> { Ok(()) }
    }
    let registry = Coordinator::default();
    registry.register("fixture".into(), Box::new(Mock { path: path.into(), request, response })).unwrap();
    registry.fork(None, "env").unwrap();
    registry
}

#[test]
fn simulated_tls_request_uses_local_certificate_and_never_connects_upstream() {
    use rustls::pki_types::pem::PemObject;
    use std::io::Read;
    use std::os::unix::fs::PermissionsExt;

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

    let registry = mock_registry("/v1/check", b"data", b"mock-result");
    let target = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    target.set_nonblocking(true).unwrap();
    let local = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let client = std::net::TcpStream::connect(local.local_addr().unwrap()).unwrap();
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
    let (cancellation, closed) = watch::channel(false);
    state.connections.insert(
        1,
        Connection {
            environment: "env".into(),
            command: Some(1),
            cancellation,
        },
    );
    let state = Arc::new(Mutex::new(state));
    let proxy = proxy::Proxy {
        shared: state.clone(),
        key: 1,
        target: target.local_addr().unwrap(),
        ca: Arc::new(ca),
        registry: Arc::new(registry),
        requests: Arc::new(Semaphore::new(32)),
    };
    server.set_nonblocking(true).unwrap();
    thread::scope(|scope| {
        let worker = scope.spawn(|| {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(async {
                    proxy
                        .forward(tokio::net::TcpStream::from_std(server).unwrap(), closed)
                        .await;
                });
        });
        let tls =
            rustls::ClientConnection::new(Arc::new(config), "simulation.test".try_into().unwrap())
                .unwrap();
        let mut client = rustls::StreamOwned::new(tls, client);
        client.write_all(b"POST /v1/check HTTP/1.1\r\nHost: Simulation.Test.\r\nConnection: close\r\nContent-Length: 4\r\n\r\ndata").unwrap();
        let mut response = String::new();
        client.read_to_string(&mut response).unwrap();
        assert!(response.starts_with("HTTP/1.1 202"), "{response}");
        assert!(
            response
                .to_ascii_lowercase()
                .contains("x-ascout-source: simulator"),
            "{response}"
        );
        assert!(response.ends_with("mock-result"), "{response}");
        worker.join().unwrap();
    });
    assert_eq!(
        target.accept().unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    let command = &state.lock().unwrap().commands[&1];
    assert_eq!(command.accesses.values().next().unwrap()["simulated"], true);
    assert!(command.terminal.is_none());
}

#[tokio::test]
async fn multiplexed_h2_tls_only_sends_allowed_stream_upstream() {
    use http_body_util::{BodyExt, Full};
    use hyper::body::{Bytes, Incoming};
    use hyper_util::rt::{TokioExecutor, TokioIo};
    use rustls::pki_types::pem::PemObject;
    use tokio::net::{TcpListener, TcpStream};
    use tokio_rustls::{TlsAcceptor, TlsConnector};

    tokio::time::timeout(IO_TIMEOUT * 2, async {
        let directory = tempfile::tempdir().unwrap();
        let mut ca = tls::Ca::new(directory.path()).unwrap();
        let fragment = ca.holder_fragment();
        let crate::runtime::launch_plan::MountEntry::RoBind { source, .. } = &fragment.mounts[0]
        else {
            panic!("expected CA bundle");
        };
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
        config.alpn_protocols = vec![b"h2".to_vec()];
        ca.client = Arc::new(config);
        let client_config = ca.client.clone();
        let upstream_config = ca.server("simulation.test").unwrap();
        let registry = mock_registry("/simulate", b"private", b"local");
        let target = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let local = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let client = TcpStream::connect(local.local_addr().unwrap())
            .await
            .unwrap();
        let (server, _) = local.accept().await.unwrap();
        let mut state = State::default();
        state.environments.insert(
            "env".into(),
            Environment {
                holder: 0,
                background: 0,
                epoch: 3,
                rules: serde_json::from_value(json!([
                    {"method": "POST", "mode": "simulate"},
                    {"method": "DELETE", "mode": "block"}
                ]))
                .unwrap(),
            },
        );
        let (cancellation, closed) = watch::channel(false);
        state.connections.insert(
            1,
            Connection {
                environment: "env".into(),
                command: None,
                cancellation,
            },
        );
        let state = Arc::new(Mutex::new(state));
        let proxy = proxy::Proxy {
            shared: state.clone(),
            key: 1,
            target: target.local_addr().unwrap(),
            ca: Arc::new(ca),
            registry: Arc::new(registry),
            requests: Arc::new(Semaphore::new(32)),
        };
        let proxy_task = tokio::spawn(proxy.forward(server, closed));
        let (get_arrived, get_seen) = oneshot::channel();
        let (release_get, hold_get) = oneshot::channel();
        let observed = Arc::new(Mutex::new(Vec::new()));
        let upstream_observed = observed.clone();
        let upstream_task = tokio::spawn(async move {
            let (socket, _) = target.accept().await.unwrap();
            let stream = TlsAcceptor::from(upstream_config)
                .accept(socket)
                .await
                .unwrap();
            assert_eq!(stream.get_ref().1.alpn_protocol(), Some(b"h2".as_slice()));
            let gate = Mutex::new(Some((get_arrived, hold_get)));
            let service = hyper::service::service_fn(|request: hyper::Request<Incoming>| {
                upstream_observed
                    .lock()
                    .unwrap()
                    .push((request.method().clone(), request.uri().path().to_owned()));
                let gate = gate.lock().unwrap().take();
                async move {
                    if let Some((get_arrived, hold_get)) = gate {
                        get_arrived.send(()).unwrap();
                        hold_get.await.unwrap();
                    }
                    Ok::<_, io::Error>(hyper::Response::new(Full::new(Bytes::from_static(
                        b"upstream",
                    ))))
                }
            });
            let _ = hyper::server::conn::http2::Builder::new(TokioExecutor::new())
                .serve_connection(TokioIo::new(stream), service)
                .await;
            target
        });
        let stream = TlsConnector::from(client_config)
            .connect("simulation.test".try_into().unwrap(), client)
            .await
            .unwrap();
        assert_eq!(stream.get_ref().1.alpn_protocol(), Some(b"h2".as_slice()));
        let (mut sender, connection) =
            hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(stream))
                .await
                .unwrap();
        let client_task = tokio::spawn(connection);
        let request = |method: &str, path: &str, body| {
            hyper::Request::builder()
                .method(method)
                .version(hyper::Version::HTTP_2)
                .uri(format!("https://simulation.test{path}"))
                .body(Full::new(Bytes::from_static(body)))
                .unwrap()
        };
        let get = sender.send_request(request("GET", "/allowed", b""));
        get_seen.await.unwrap();
        let response = sender
            .send_request(request("POST", "/simulate", b"private"))
            .await
            .unwrap();
        assert_eq!(response.status(), 202);
        assert_eq!(response.headers()["x-ascout-source"], "simulator");
        assert_eq!(
            response.into_body().collect().await.unwrap().to_bytes(),
            "local"
        );
        assert!(
            sender
                .send_request(request("DELETE", "/blocked", b"secret"))
                .await
                .is_err()
        );
        release_get.send(()).unwrap();
        assert_eq!(
            get.await
                .unwrap()
                .into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes(),
            "upstream"
        );
        let target = upstream_task.await.unwrap();
        assert_eq!(
            *observed.lock().unwrap(),
            [(hyper::Method::GET, "/allowed".into())]
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(100), target.accept())
                .await
                .is_err(),
            "a simulated or blocked stream opened an upstream socket"
        );
        state
            .lock()
            .unwrap()
            .connections
            .get_mut(&1)
            .unwrap()
            .close();
        proxy_task.await.unwrap();
        let _ = client_task.await;
    })
    .await
    .unwrap();
}

#[test]
fn ambiguous_http_authorities_and_protocol_switches_cannot_be_forwarded() {
    use super::http::Request;
    let mut request = hyper::Request::builder()
        .uri("/")
        .header("host", "a.test")
        .header("host", "b.test")
        .body(())
        .unwrap();
    assert!(Request::inspect(&request, false).is_none());
    request.headers_mut().remove("host");
    assert!(Request::inspect(&request, false).is_none());
    request
        .headers_mut()
        .insert("host", "a.test".parse().unwrap());
    *request.method_mut() = hyper::Method::CONNECT;
    assert!(Request::inspect(&request, false).is_none());
    *request.method_mut() = hyper::Method::GET;
    request
        .headers_mut()
        .insert("connection", "Upgrade".parse().unwrap());
    assert!(Request::inspect(&request, false).is_none());
}
