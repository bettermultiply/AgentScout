use super::{
    AdapterError, Description, Invocation, ObserveResult, ServiceAdapter, adapter_invocation,
};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Sender};
use std::thread::{self, JoinHandle};
use std::time::Duration;

const MAX_MESSAGE: u64 = 64 * 1024 * 1024;
const RPC_CONFLICT: i64 = -32001;
const RPC_METHOD_NOT_FOUND: i64 = -32601;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServiceAdapterConfig {
    pub id: String,
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default = "default_timeout_ms")]
    pub timeout_ms: u64,
}

fn default_timeout_ms() -> u64 {
    1000
}

type Request = (Value, Sender<Result<Value, AdapterError>>);

pub struct StdioAdapter {
    child: Child,
    sender: Option<Sender<Request>>,
    worker: Option<JoinHandle<()>>,
    timeout: Duration,
    sequence: u64,
}

impl StdioAdapter {
    pub fn spawn(config: &ServiceAdapterConfig) -> io::Result<Self> {
        if !(1..=30_000).contains(&config.timeout_ms) {
            return Err(io::Error::other(
                "Service Adapter timeout_ms must be in 1..=30000",
            ));
        }
        let mut command = Command::new(&config.command);
        command
            .args(&config.args)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .process_group(0);
        // Configured programs are trusted local code, but do not need sockets or io_uring.
        unsafe {
            command.pre_exec(disable_sockets);
        }
        let mut child = command.spawn()?;
        let mut input = child.stdin.take().unwrap();
        let mut output = BufReader::new(child.stdout.take().unwrap());
        let (sender, requests) = mpsc::channel::<Request>();
        let worker = thread::Builder::new()
            .name("ascout-service-adapter".into())
            .spawn(move || {
                for (request, reply) in requests {
                    let result: Result<Value, AdapterError> = (|| {
                        serde_json::to_writer(&mut input, &request)
                            .map_err(|e| AdapterError::Fatal(io::Error::other(e)))?;
                        input.write_all(b"\n")?;
                        let mut line = Vec::new();
                        use std::io::Read;
                        output
                            .by_ref()
                            .take(MAX_MESSAGE)
                            .read_until(b'\n', &mut line)?;
                        if line.last() != Some(&b'\n') {
                            return Err(AdapterError::Fatal(io::Error::other(
                                "invalid Service Adapter response frame",
                            )));
                        }
                        let value: Value = serde_json::from_slice(&line)
                            .map_err(|e| AdapterError::Fatal(io::Error::other(e)))?;
                        if value["jsonrpc"] != "2.0" || value["id"] != request["id"] {
                            return Err(AdapterError::Fatal(io::Error::other(
                                "invalid Service Adapter response identity",
                            )));
                        }
                        match (value.get("result"), value.get("error")) {
                            (Some(result), None) => Ok(result.clone()),
                            (None, Some(error)) => Err(classify_rpc_error(error)),
                            _ => Err(AdapterError::Fatal(io::Error::other(
                                "invalid Service Adapter RPC response",
                            ))),
                        }
                    })();
                    let fatal = matches!(result, Err(AdapterError::Fatal(_)));
                    let _ = reply.send(result);
                    if fatal {
                        break;
                    }
                }
            });
        let worker = match worker {
            Ok(worker) => worker,
            Err(error) => {
                kill_group(&mut child);
                return Err(error);
            }
        };
        Ok(Self {
            child,
            sender: Some(sender),
            worker: Some(worker),
            timeout: Duration::from_millis(config.timeout_ms),
            sequence: 0,
        })
    }

    fn call_raw<T: DeserializeOwned>(
        &mut self,
        method: &str,
        params: Value,
    ) -> Result<T, AdapterError> {
        let Some(sender) = &self.sender else {
            return Err(AdapterError::Fatal(io::Error::other(
                "Service Adapter unavailable",
            )));
        };
        self.sequence += 1;
        let (tx, rx) = mpsc::channel();
        let result = sender
            .send((
                json!({"jsonrpc":"2.0", "id":self.sequence, "method":method, "params":params}),
                tx,
            ))
            .map_err(|_| AdapterError::Fatal(io::Error::other("Service Adapter disconnected")))
            .and_then(|()| {
                rx.recv_timeout(self.timeout).map_err(|error| {
                    AdapterError::Fatal(match error {
                        mpsc::RecvTimeoutError::Timeout => {
                            io::Error::new(io::ErrorKind::TimedOut, "Service Adapter timed out")
                        }
                        mpsc::RecvTimeoutError::Disconnected => {
                            io::Error::other("Service Adapter disconnected")
                        }
                    })
                })?
            })
            .and_then(|value| {
                serde_json::from_value(value).map_err(|e| AdapterError::Fatal(io::Error::other(e)))
            });
        if matches!(result, Err(AdapterError::Fatal(_))) {
            self.stop();
        }
        result
    }

    fn call<T: DeserializeOwned>(&mut self, method: &str, params: Value) -> io::Result<T> {
        self.call_raw(method, params).map_err(AdapterError::into_io)
    }

    fn stop(&mut self) {
        if let Some(worker) = self.worker.take() {
            self.sender.take();
            kill_group(&mut self.child);
            // Closing all of the child's pipe writers unblocks the bridge.
            let _ = worker.join();
        }
    }
}

fn classify_rpc_error(error: &Value) -> AdapterError {
    let code = error.get("code").and_then(Value::as_i64);
    let message = error
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("Service Adapter returned an RPC error");
    match code {
        Some(RPC_CONFLICT) => AdapterError::Conflict(message.to_owned()),
        Some(RPC_METHOD_NOT_FOUND) => AdapterError::Unsupported(message.to_owned()),
        Some(other) => AdapterError::Fatal(io::Error::other(format!(
            "Service Adapter RPC error ({other}): {message}"
        ))),
        None => AdapterError::Fatal(io::Error::other(message.to_owned())),
    }
}

impl Drop for StdioAdapter {
    fn drop(&mut self) {
        self.stop();
    }
}

fn kill_group(child: &mut Child) {
    unsafe {
        libc::kill(-(child.id() as libc::pid_t), libc::SIGKILL);
    }
    let _ = child.wait();
}

fn disable_sockets() -> io::Result<()> {
    const LOAD_SYSCALL: u16 = 0x20;
    const JEQ: u16 = 0x15;
    const RETURN: u16 = 0x06;
    let stmt = |code, k| libc::sock_filter {
        code,
        jt: 0,
        jf: 0,
        k,
    };
    let mut filter = vec![stmt(LOAD_SYSCALL, 0)];
    for syscall in [
        libc::SYS_socket,
        libc::SYS_socketpair,
        libc::SYS_io_uring_setup,
    ] {
        filter.push(libc::sock_filter {
            code: JEQ,
            jt: 0,
            jf: 1,
            k: syscall as u32,
        });
        filter.push(stmt(RETURN, libc::SECCOMP_RET_ERRNO | libc::EPERM as u32));
    }
    filter.push(stmt(RETURN, libc::SECCOMP_RET_ALLOW));
    let program = libc::sock_fprog {
        len: filter.len() as u16,
        filter: filter.as_mut_ptr(),
    };
    if unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) } != 0
        || unsafe { libc::prctl(libc::PR_SET_SECCOMP, libc::SECCOMP_MODE_FILTER, &program) } != 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

impl ServiceAdapter for StdioAdapter {
    fn describe(&mut self) -> io::Result<Description> {
        self.call("describe", json!({}))
    }
    fn fork(&mut self, parent: Option<&str>, child: &str) -> io::Result<()> {
        self.call("fork", json!({"parent_state":parent, "child_state":child}))
    }
    fn simulate(&mut self, state: &str, op_id: &str, invocation: &Invocation) -> io::Result<Value> {
        self.call(
            "simulate",
            json!({"state":state, "op_id":op_id, "invocation":adapter_invocation(invocation)}),
        )
    }
    fn commit(&mut self, state: &str) -> Result<Vec<String>, AdapterError> {
        #[derive(Deserialize)]
        struct Plan {
            commit_ops: Vec<String>,
        }
        self.call_raw::<Plan>("commit", json!({"state":state}))
            .map(|plan| plan.commit_ops)
    }
    fn discard(&mut self, state: &str) -> io::Result<()> {
        self.call("discard", json!({"state":state}))
    }
    fn observe(
        &mut self,
        op_id: &str,
        invocation: &Invocation,
        result: &Value,
    ) -> Result<ObserveResult, AdapterError> {
        self.call_raw::<Option<ObserveResult>>(
            "observe",
            json!({
                "op_id": op_id,
                "invocation": adapter_invocation(invocation),
                "result": result,
            }),
        )
        .map(Option::unwrap_or_default)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::eec::{CommitProgress, Coordinator, ReplayReceipt};

    #[test]
    fn stdio_adapter_observe_conflict_and_commit_under_seccomp() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("db.json");
        std::fs::write(&db_path, serde_json::to_vec(&json!({
            "flights": {"F1": {"flight_number": "F1", "origin": "SFO", "destination": "JFK",
                "scheduled_departure_time_est": "08:00:00", "scheduled_arrival_time_est": "16:30:00",
                "dates": {"2024-05-20": {"status": "available", "available_seats": {"economy": 5}, "prices": {"economy": 200}}}}},
            "users": {"u1": {"user_id": "u1", "name": {"first_name": "A", "last_name": "B"},
                "payment_methods": {"gc1": {"source": "gift_card", "id": "gc1", "amount": 200}}, "reservations": ["R1"]}},
            "reservations": {"R1": {"reservation_id": "R1", "user_id": "u1", "origin": "SFO", "destination": "JFK",
                "flight_type": "one_way", "cabin": "economy", "created_at": "2024-05-01T00:00:00",
                "flights": [{"origin": "SFO", "destination": "JFK", "flight_number": "F1", "date": "2024-05-20", "price": 200}],
                "passengers": [{"first_name": "A", "last_name": "B", "dob": "1990-01-01"}],
                "payment_history": [{"payment_id": "gc1", "amount": 200}],
                "total_baggages": 1, "nonfree_baggages": 0, "insurance": "no"}}
        })).unwrap()).unwrap();
        let script = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tools/tau2-bench/tau2_eec_adapter.py");
        let adapter = StdioAdapter::spawn(&ServiceAdapterConfig {
            id: "tau2-airline".into(), command: "/usr/bin/python3".into(), timeout_ms: 5000,
            args: vec![script.to_string_lossy().into(), "--domain".into(), "airline".into(),
                "--db-path".into(), db_path.to_string_lossy().into()],
        }).unwrap();
        let coordinator = Coordinator::default();
        coordinator.register("tau2-airline".into(), Box::new(adapter)).unwrap();
        coordinator.fork(None, "auth").unwrap();
        coordinator.fork(Some("auth"), "stale").unwrap();
        let call = |id: &str, tool: &str, arguments: Value| Invocation::Tool {
            action_id: id.into(), tool: tool.into(), arguments,
        };
        coordinator.simulate("stale", call("s1", "cancel_reservation", json!({"reservation_id": "R1"}))).unwrap();
        coordinator.observe(call("a1", "update_reservation_baggages", json!({
            "reservation_id": "R1", "total_baggages": 2, "nonfree_baggages": 1, "payment_id": "gc1"
        })), json!({"is_error": false})).unwrap();
        let CommitProgress::Finished { report } = coordinator.commit("stale", None).unwrap() else { panic!() };
        assert!(report.error.is_some());

        // Adapter stays alive after conflict; post-observe fork sees updated baggages and commits.
        coordinator.fork(Some("auth"), "fresh").unwrap();
        let read = coordinator.simulate("fresh", call("s2", "get_reservation_details", json!({"reservation_id": "R1"}))).unwrap();
        assert_eq!(read.result["details"]["value"]["total_baggages"], json!(2));
        let cancel = coordinator.simulate("fresh", call("s3", "cancel_reservation", json!({"reservation_id": "R1"}))).unwrap();
        let CommitProgress::Replay { op_id, .. } = coordinator.commit("fresh", None).unwrap() else { panic!() };
        assert_eq!(op_id, cancel.op_id);
        let CommitProgress::Finished { report } = coordinator
            .commit("fresh", Some(ReplayReceipt { op_id: op_id.clone(), error: None })).unwrap() else { panic!() };
        assert_eq!(report.error, None);
        assert_eq!(report.committed_ops, vec![op_id]);
    }
}
