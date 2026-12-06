use super::*;
use std::{
    io::{Read, Write},
    net::TcpListener,
    thread,
    time::Duration,
};

fn coordinator() -> Coordinator {
    let config = ServiceAdapterConfig {
        id: "local".into(),
        command: "python3".into(),
        args: vec![format!(
            "{}/tests/fixtures/eec-adapter.py",
            env!("CARGO_MANIFEST_DIR")
        )],
        timeout_ms: 500,
    };
    let coordinator = Coordinator::default();
    coordinator
        .register(
            config.id.clone(),
            Box::new(StdioAdapter::spawn(&config).unwrap()),
        )
        .unwrap();
    coordinator.fork(None, "root").unwrap();
    coordinator
}

fn tool(id: &str, tool: &str, value: &str) -> Invocation {
    Invocation::Tool {
        action_id: id.into(),
        tool: tool.into(),
        arguments: json!({"value": value}),
    }
}

fn http(port: u16, method: &str, body: &str) -> Invocation {
    Invocation::Http {
        scheme: "http",
        host: "127.0.0.1".into(),
        port,
        target_ip: std::net::Ipv4Addr::LOCALHOST.into(),
        method: method.into(),
        path: "/record?query=1".into(),
        headers: vec![
            ("authorization".into(), b"fixture-secret".to_vec()),
            ("x-custom".into(), b"original".to_vec()),
        ],
        body: body.as_bytes().to_vec(),
    }
}

#[test]
fn fork_isolates_writes_and_read_cache_follows_state() {
    let eec = coordinator();
    let read = http(80, "GET", "");
    eec.simulate("root", tool("put", "put", "parent")).unwrap();
    let initial = eec.simulate("root", read.clone()).unwrap();
    eec.fork(Some("root"), "child").unwrap();
    assert_eq!(
        eec.simulate("child", read.clone()).unwrap().op_id,
        initial.op_id
    );
    eec.simulate("child", tool("write", "put", "child"))
        .unwrap();
    let updated = eec.simulate("child", read.clone()).unwrap();
    assert_ne!(updated.op_id, initial.op_id);
    assert_eq!(updated.result["body"], json!(b"child"));
    assert_eq!(
        eec.simulate("root", read).unwrap().result["body"],
        json!(b"parent")
    );
    eec.discard("child");
    assert!(eec.simulate("child", tool("read", "get", "")).is_err());
}

#[test]
fn adapter_crash_timeout_and_bad_json_fail_closed() {
    for (name, kind) in [
        ("crash", io::ErrorKind::Other),
        ("hang", io::ErrorKind::TimedOut),
        ("malformed", io::ErrorKind::InvalidData),
    ] {
        let eec = coordinator();
        assert_eq!(
            eec.simulate("root", tool("a", name, ""))
                .err()
                .unwrap()
                .kind(),
            kind
        );
        assert!(eec.simulate("root", tool("b", "get", "")).is_err());
        let CommitProgress::Finished { report } = eec.commit("root", None).unwrap() else {
            panic!()
        };
        assert!(report.committed_ops.is_empty());
        assert!(report.error.is_some());
    }
}

#[test]
fn conditional_accept_does_not_release_and_tool_failure_stops_http() {
    let upstream = TcpListener::bind("127.0.0.1:0").unwrap();
    upstream.set_nonblocking(true).unwrap();
    let port = upstream.local_addr().unwrap().port();
    let eec = coordinator();
    eec.fork(Some("root"), "outer").unwrap();
    eec.fork(Some("outer"), "inner").unwrap();
    let a = eec.simulate("inner", tool("a", "put", "first")).unwrap();
    let b = eec.simulate("inner", tool("b", "put", "second")).unwrap();
    eec.simulate("inner", http(port, "POST", "third")).unwrap();
    eec.accept("inner", "outer");
    assert_eq!(
        upstream.accept().unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    let CommitProgress::Replay {
        op_id, arguments, ..
    } = eec.commit("outer", None).unwrap()
    else {
        panic!()
    };
    assert_eq!(op_id, a.op_id);
    assert_eq!(arguments, json!({"value":"first"}));
    let CommitProgress::Replay { op_id, .. } = eec
        .commit("outer", Some(ReplayReceipt { op_id, error: None }))
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(op_id, b.op_id);
    let CommitProgress::Finished { report } = eec
        .commit(
            "outer",
            Some(ReplayReceipt {
                op_id,
                error: Some("host failed".into()),
            }),
        )
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(report.committed_ops, [a.op_id]);
    assert_eq!(report.failed_op, Some(b.op_id));
    assert_eq!(report.error.as_deref(), Some("host failed"));
    assert_eq!(
        upstream.accept().unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
}

#[test]
fn http_release_preserves_captured_body_and_headers() {
    let upstream = TcpListener::bind("127.0.0.1:0").unwrap();
    upstream.set_nonblocking(true).unwrap();
    let port = upstream.local_addr().unwrap().port();
    let eec = coordinator();
    eec.fork(Some("root"), "loser").unwrap();
    eec.simulate("loser", http(port, "POST", "discarded"))
        .unwrap();
    eec.discard("loser");
    let op = eec
        .simulate("root", http(port, "POST", "original-body"))
        .unwrap();
    assert_eq!(op.result["headers"], json!([["x-fixture", "local"]]));
    assert_eq!(
        upstream.accept().unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    upstream.set_nonblocking(false).unwrap();
    thread::scope(|scope| {
        let server = scope.spawn(|| {
            let (mut stream, _) = upstream.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"original-body") {
                let mut bytes = [0; 1024];
                let n = stream.read(&mut bytes).unwrap();
                assert_ne!(n, 0);
                request.extend_from_slice(&bytes[..n]);
            }
            stream
                .write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")
                .unwrap();
            let request = String::from_utf8(request).unwrap();
            assert!(request.starts_with("POST /record?query=1 HTTP/1.1\r\n"));
            assert!(request.contains("\r\nauthorization: fixture-secret\r\n"));
            assert!(request.contains("\r\nx-custom: original\r\n"));
        });
        assert!(matches!(
            eec.commit("root", None).unwrap(),
            CommitProgress::Continue
        ));
        let CommitProgress::Finished { report } = eec.commit("root", None).unwrap() else {
            panic!()
        };
        assert_eq!(report.error, None);
        assert_eq!(report.committed_ops, [op.op_id]);
        server.join().unwrap();
    });
}
