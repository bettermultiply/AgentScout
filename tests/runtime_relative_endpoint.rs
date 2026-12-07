use ascout::{
    control_plane::gateway::runtime::ControlSession,
    protocol::contract::{AgentLaunch, Operation},
    runtime::{
        BaseRuntime,
        backend::BackendContext,
        backends::filesystem::{FilesystemBackend, FilesystemConfig},
        execution_wire::{self as wire, Message},
        proxy::RuntimeProxy,
    },
};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    io::{BufReader, Read, Write},
    os::unix::net::UnixStream,
    sync::Arc,
    time::Duration,
};

#[test]
fn unified_filesystem_endpoint_binds_relative_operations_to_target_workspace() {
    verify_endpoint(false);
}

#[test]
fn filesystem_endpoint_attributes_workspaces_writes_to_individual_operations() {
    verify_endpoint(true);
}

fn verify_endpoint(action_writes: bool) {
    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    let mut config = FilesystemConfig::new(root.path().join("state"));
    config.force_overlay = true;
    config.allow_overlapping_state_directory = true;
    config.isolated_paths = Some(vec![workspace.clone()]);
    config.isolated_targets = vec![(workspace.clone(), "/app".into())];
    let plane = Arc::new(FilesystemBackend::new(config).unwrap());
    let runtime = Arc::new(BaseRuntime::new("runtime", plane.clone()));
    let environment = runtime
        .create_environment(&BackendContext::default())
        .unwrap();
    let launch = AgentLaunch {
        command: "/bin/sleep".into(),
        args: vec!["30".into()],
        cwd: workspace.clone(),
        log: workspace.join("agent.log"),
        instance_id: Some("host".into()),
        env: if action_writes {
            BTreeMap::from([("ASCOUT_ACTION_WRITES".into(), "1".into())])
        } else {
            BTreeMap::new()
        },
    };
    let server = ascout::protocol::endpoint::Listener::bind("127.0.0.1:0").unwrap();
    let address = server.endpoint().unwrap();
    let worker = std::thread::spawn(move || {
        RuntimeProxy {
            adapter_instance: "relative".into(),
            registry: Arc::default(),
            runtime,
        }
        .serve(server.accept().unwrap())
        .unwrap()
    });
    let session = ControlSession::connect(&address).unwrap();
    session.wait_for_hello(Duration::from_secs(5)).unwrap();
    let started = session
        .call(&environment, Operation::LaunchAgent { agent: launch })
        .unwrap();
    assert_eq!(
        started.status,
        ascout::protocol::contract::ResultStatus::Completed,
        "{:?}",
        started.reason
    );
    let access = started.execution_access.unwrap();
    let request = |id: u64, operation: &str, arguments: Value| json!({"command":"execute","request_id":format!("req-{id}"),"operation_id":format!("op-{id}"),"environment_id":environment,"operation":operation,"arguments":arguments});
    let terminal = |socket: UnixStream| {
        let mut reader = BufReader::new(socket);
        loop {
            let event = wire::read(&mut reader, false).unwrap();
            if matches!(
                event.meta["event"].as_str(),
                Some("terminal" | "rejected" | "confirmed")
            ) {
                return event;
            }
            assert_eq!(event.meta["event"], "accepted");
        }
    };
    let call = |request: &Value, bytes: Option<&[u8]>| {
        let mut socket = UnixStream::connect(&access.address).unwrap();
        match bytes {
            Some(bytes) => {
                wire::write_body(&mut socket, request, bytes.len() as u64, bytes).unwrap()
            }
            None => wire::write_header(&mut socket, request).unwrap(),
        }
        terminal(socket)
    };
    fn bytes(event: Message) -> Vec<u8> {
        assert_eq!(event.meta["status"], "succeeded", "{}", event.meta);
        let mut bytes = Vec::new();
        event
            .body
            .unwrap()
            .reader()
            .read_to_end(&mut bytes)
            .unwrap();
        bytes
    }
    let path = json!({"path":"relative-file"});
    let write = request(1, "write_file", path.clone());
    let read = |id| request(id, "read_file", path.clone());
    let original = vec![255; 33 * 1024 * 1024 + 17];
    let written = call(&write, Some(&original));
    assert_eq!(written.meta["value"]["bytes_written"], original.len());
    let expected_writes = |paths: &[&str]| {
        if action_writes {
            json!({"paths":paths,"truncated":false})
        } else {
            Value::Null
        }
    };
    assert_eq!(
        written.meta["action_writes"],
        expected_writes(&["/app/relative-file"])
    );
    assert_eq!(bytes(call(&read(2), None)), original);

    // Failures must leave the request identity available for a complete upload.
    let mut socket = UnixStream::connect(&access.address).unwrap();
    let mut damaged = request(3, "write_file", path.clone());
    damaged["body_length"] = 5.into();
    wire::write_header(&mut socket, &damaged).unwrap();
    for part in [&[0, 0][..], &[0, 5], b"ab"] {
        socket.write_all(part).unwrap();
    }
    socket.shutdown(std::net::Shutdown::Write).unwrap();
    assert_eq!(terminal(socket).meta["event"], "rejected");
    assert_eq!(bytes(call(&read(4), None)), original);

    // Change frame boundaries to verify that retry identity follows content.
    let mut socket = UnixStream::connect(&access.address).unwrap();
    damaged["body_length"] = 2.into();
    let mut encoded = Vec::new();
    wire::write_header(&mut encoded, &damaged).unwrap();
    encoded.extend_from_slice(b"\0\0\0\x01a\0\0\0\x01b\0\0\0\0");
    for byte in encoded {
        socket.write_all(&[byte]).unwrap();
    }
    assert_eq!(terminal(socket).meta["value"]["bytes_written"], 2);
    let replaced = call(
        &request(
            5,
            "replace_text",
            json!({"path":"relative-file","replacements":[{"old_length":2,"new_length":2}]}),
        ),
        Some(b"abcd"),
    );
    assert_eq!(replaced.meta["value"]["counts"], json!([1]));
    assert_eq!(
        replaced.meta["action_writes"],
        expected_writes(&["/app/relative-file"])
    );
    let replay = request(3, "write_file", path.clone());
    assert_eq!(call(&replay, Some(b"ab")).meta["value"]["bytes_written"], 2);
    let conflict = call(&replay, Some(b"ef"));
    assert_eq!(conflict.meta["event"], "rejected");
    assert!(
        conflict.meta["reason"]
            .as_str()
            .unwrap()
            .contains("different content")
    );
    assert_eq!(bytes(call(&read(6), None)), b"cd");
    let confirmation =
        json!({"command":"confirm","operation_id":"op-3","environment_id":environment});
    assert_eq!(call(&confirmation, None).meta["event"], "confirmed");
    assert_eq!(call(&replay, Some(b"ab")).meta["event"], "rejected");

    let listing = bytes(call(
        &request(7, "list_directory", json!({"path":"."})),
        None,
    ));
    let listing: Value = serde_json::from_slice(&listing).unwrap();
    assert!(
        listing["entries"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v["name"] == "relative-file")
    );
    for (id, args) in [
        (
            8,
            json!({"command":"test \"$PWD\" = /app && test \"$(cat relative-file)\" = cd"}),
        ),
        (9, json!({"cwd":"/tmp","command":"test \"$PWD\" = /tmp"})),
    ] {
        assert_eq!(call(&request(id, "exec", args), None).meta["exit_code"], 0);
    }
    let exec = request(10, "exec", json!({"command": "printf '\\377\\000'"}));
    let read_binary_output = || {
        let mut socket = UnixStream::connect(&access.address).unwrap();
        wire::write_header(&mut socket, &exec).unwrap();
        let mut execution = BufReader::new(socket);
        assert_eq!(
            wire::read(&mut execution, false).unwrap().meta["event"],
            "accepted"
        );
        let output = wire::read(&mut execution, false).unwrap();
        assert_eq!(output.meta["event"], "output");
        assert_eq!(output.meta["value"]["stream"], "stdout");
        let mut chunk = Vec::new();
        output
            .body
            .unwrap()
            .reader()
            .read_to_end(&mut chunk)
            .unwrap();
        assert_eq!(chunk, [255, 0]);
        assert_eq!(
            wire::read(&mut execution, false).unwrap().meta["status"],
            "succeeded"
        );
    };
    read_binary_output();
    read_binary_output();
    let confirm = |id| json!({"command":"confirm","operation_id":format!("op-{id}"),"environment_id":environment});
    assert_eq!(call(&confirm(10), None).meta["event"], "confirmed");
    assert_eq!(call(&exec, None).meta["event"], "rejected");

    // Cancellation can happen as soon as the operation is accepted.
    let exec = request(11, "exec", json!({"command": "sleep 30"}));
    let mut socket = UnixStream::connect(&access.address).unwrap();
    wire::write_header(&mut socket, &exec).unwrap();
    let mut execution = BufReader::new(socket);
    assert_eq!(
        wire::read(&mut execution, false).unwrap().meta["event"],
        "accepted"
    );
    let cancel = json!({"command":"cancel","operation_id":"op-11","environment_id":environment});
    assert_eq!(call(&cancel, None).meta["status"], "cancelled");
    assert_eq!(
        wire::read(&mut execution, false).unwrap().meta["status"],
        "cancelled"
    );
    assert_eq!(call(&confirm(11), None).meta["event"], "confirmed");

    let bash = call(
        &request(
            20,
            "exec",
            json!({"command":"mkdir nested; printf hi > nested/by-bash"}),
        ),
        None,
    );
    assert_eq!(bash.meta["exit_code"], 0);
    assert_eq!(
        bash.meta["action_writes"],
        expected_writes(&["/app/nested/by-bash"])
    );
    let later = call(
        &request(21, "exec", json!({"command":"printf bye > second"})),
        None,
    );
    assert_eq!(later.meta["exit_code"], 0);
    assert_eq!(
        later.meta["action_writes"],
        expected_writes(&["/app/second"])
    );

    assert!(!workspace.join("relative-file").exists());
    session.shutdown().unwrap();
    worker.join().unwrap();
}
