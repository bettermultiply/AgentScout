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

    fn spawn_inline_python(script: &str) -> StdioAdapter {
        StdioAdapter::spawn(&ServiceAdapterConfig {
            id: "test-stdio".into(),
            command: "/usr/bin/python3".into(),
            args: vec!["-u".into(), "-c".into(), script.into()],
            timeout_ms: 5000,
        })
        .expect("spawn inline python adapter")
    }

    #[test]
    fn stdio_adapter_preserves_process_on_conflict_and_supports_observe() {
        let script = r#"
import json, sys
auth, ver, branches = 0, 0, {}
for line in sys.stdin:
    req = json.loads(line)
    m, p, rid = req["method"], req.get("params", {}), req["id"]
    try:
        if m == "describe":
            res = {"tools": ["read_v", "write_v"], "network": []}
        elif m == "fork":
            ps, cs = p.get("parent_state"), p["child_state"]
            branches[cs] = [auth, ver, []] if ps is None else [branches[ps][0], branches[ps][1], list(branches[ps][2])]
            res = None
        elif m == "simulate":
            st, op, inv = branches[p["state"]], p["op_id"], p["invocation"]
            if inv["tool"] == "write_v":
                st[0] = inv["arguments"]["v"]
                st[2].append(op)
            res = {"v": st[0]}
        elif m == "observe":
            inv = p["invocation"]
            if inv["tool"] == "write_v":
                auth = inv["arguments"]["v"]
                ver += 1
                res = {"mutated": True, "authority_version": ver}
            else:
                res = {"mutated": False, "authority_version": ver}
        elif m == "commit":
            st = branches[p["state"]]
            if st[1] != ver:
                raise ValueError("conflict")
            if st[2]:
                auth = st[0]
                ver += 1
            res = {"commit_ops": list(st[2])}
        elif m == "discard":
            branches.pop(p["state"], None)
            res = None
        else:
            sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":rid,"error":{"code":-32601,"message":"not found"}}) + "\n")
            sys.stdout.flush()
            continue
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":rid,"result":res}) + "\n")
    except ValueError as e:
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":rid,"error":{"code":-32001,"message":str(e)}}) + "\n")
    sys.stdout.flush()
"#;
        let coordinator = Coordinator::default();
        coordinator
            .register("stdio".into(), Box::new(spawn_inline_python(script)))
            .unwrap();
        coordinator.fork(None, "auth").unwrap();
        coordinator.fork(Some("auth"), "stale").unwrap();
        coordinator
            .simulate(
                "stale",
                Invocation::Tool {
                    action_id: "s1".into(),
                    tool: "write_v".into(),
                    arguments: json!({"v": 5}),
                },
            )
            .unwrap();

        // Direct authority mutation via observe updates authority and invalidates stale branch.
        coordinator
            .observe(
                Invocation::Tool {
                    action_id: "a1".into(),
                    tool: "write_v".into(),
                    arguments: json!({"v": 77}),
                },
                json!({"v": 77}),
            )
            .unwrap();

        let CommitProgress::Finished { report } = coordinator.commit("stale", None).unwrap() else {
            panic!("expected conflict report");
        };
        assert!(report.error.is_some());

        // StdioAdapter process MUST still be alive and reflect updated authority value 77.
        coordinator.fork(Some("auth"), "fresh").unwrap();
        let read = coordinator
            .simulate(
                "fresh",
                Invocation::Tool {
                    action_id: "s2".into(),
                    tool: "read_v".into(),
                    arguments: json!({}),
                },
            )
            .unwrap();
        assert_eq!(read.result["v"], json!(77));
        let write = coordinator
            .simulate(
                "fresh",
                Invocation::Tool {
                    action_id: "s3".into(),
                    tool: "write_v".into(),
                    arguments: json!({"v": 88}),
                },
            )
            .unwrap();
        let CommitProgress::Replay { op_id, .. } = coordinator.commit("fresh", None).unwrap() else {
            panic!("expected Replay");
        };
        assert_eq!(op_id, write.op_id);
        let CommitProgress::Finished { report } = coordinator
            .commit("fresh", Some(ReplayReceipt { op_id, error: None }))
            .unwrap()
        else {
            panic!("expected Finished");
        };
        assert_eq!(report.error, None);
    }

    #[test]
    fn stdio_adapter_marks_diverged_on_unsupported_observe() {
        let script = r#"
import json, sys
for line in sys.stdin:
    req = json.loads(line)
    m, rid = req["method"], req["id"]
    if m == "describe":
        res = {"tools": ["mut_tool"], "network": []}
    elif m in ("fork", "discard"):
        res = None
    elif m == "simulate":
        res = {"ok": True}
    elif m == "commit":
        res = {"commit_ops": []}
    else:
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":rid,"error":{"code":-32601,"message":"observe unsupported"}}) + "\n")
        sys.stdout.flush()
        continue
    sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":rid,"result":res}) + "\n")
    sys.stdout.flush()
"#;
        let coordinator = Coordinator::default();
        coordinator
            .register("legacy".into(), Box::new(spawn_inline_python(script)))
            .unwrap();
        coordinator.fork(None, "cand").unwrap();
        coordinator
            .simulate(
                "cand",
                Invocation::Tool {
                    action_id: "s1".into(),
                    tool: "mut_tool".into(),
                    arguments: json!({}),
                },
            )
            .unwrap();

        // Unsupported observe (-32601) keeps adapter alive but fails closed on subsequent simulate/commit.
        coordinator
            .observe(
                Invocation::Tool {
                    action_id: "a1".into(),
                    tool: "mut_tool".into(),
                    arguments: json!({}),
                },
                json!({}),
            )
            .unwrap();
        assert!(
            coordinator
                .simulate(
                    "cand",
                    Invocation::Tool {
                        action_id: "s2".into(),
                        tool: "mut_tool".into(),
                        arguments: json!({}),
                    },
                )
                .is_err()
        );
        let CommitProgress::Finished { report } = coordinator.commit("cand", None).unwrap() else {
            panic!("expected Finished error");
        };
        assert!(report.error.as_deref().is_some_and(|e| e.contains("diverged")));
    }

    #[test]
    fn stdio_adapter_runs_tau2_airline_end_to_end_under_seccomp() {
        let script = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tools/tau2-bench/tau2_eec_adapter.py");
        assert!(script.is_file(), "missing {}", script.display());
        let adapter = StdioAdapter::spawn(&ServiceAdapterConfig {
            id: "tau2-airline".into(),
            command: "/usr/bin/python3".into(),
            args: vec![
                script.to_string_lossy().into_owned(),
                "--domain".into(),
                "airline".into(),
            ],
            timeout_ms: 5000,
        })
        .expect("spawn tau2_eec_adapter.py under disable_sockets seccomp");

        let coordinator = Coordinator::default();
        coordinator
            .register("tau2-airline".into(), Box::new(adapter))
            .expect("register tau2-airline adapter");

        coordinator.fork(None, "auth").expect("fork auth");
        coordinator.fork(Some("auth"), "branch-stale").expect("fork stale");
        let _ = coordinator
            .simulate(
                "branch-stale",
                Invocation::Tool {
                    action_id: "a-stale".into(),
                    tool: "cancel_reservation".into(),
                    arguments: json!({"reservation_id": "RES001"}),
                },
            )
            .expect("simulate stale cancel");

        // Direct authority mutation via observe updates baseline & invalidates stale branch.
        coordinator
            .observe(
                Invocation::Tool {
                    action_id: "auth-bag".into(),
                    tool: "update_reservation_baggages".into(),
                    arguments: json!({
                        "reservation_id": "RES001",
                        "total_baggages": 2,
                        "nonfree_baggages": 1,
                        "payment_id": "gift_card_2001"
                    }),
                },
                json!({"is_error": false}),
            )
            .expect("observe authority baggage update");

        // Stale branch rejects cleanly with conflict WITHOUT killing the adapter process.
        let CommitProgress::Finished { report: stale_report } =
            coordinator.commit("branch-stale", None).expect("commit stale")
        else {
            panic!("expected conflict report");
        };
        assert!(stale_report.error.is_some());

        // New branch forked from auth sees the observed baggage update (2) and commits cleanly.
        coordinator.fork(Some("auth"), "branch-fresh").expect("fork fresh");
        let read = coordinator
            .simulate(
                "branch-fresh",
                Invocation::Tool {
                    action_id: "a-read".into(),
                    tool: "get_reservation_details".into(),
                    arguments: json!({"reservation_id": "RES001"}),
                },
            )
            .expect("read post-observe reservation");
        assert_eq!(read.result["details"]["value"]["total_baggages"], json!(2));

        let sim_cancel = coordinator
            .simulate(
                "branch-fresh",
                Invocation::Tool {
                    action_id: "a-cancel".into(),
                    tool: "cancel_reservation".into(),
                    arguments: json!({"reservation_id": "RES001"}),
                },
            )
            .expect("simulate cancel on fresh branch");
        let CommitProgress::Replay { op_id, tool, .. } =
            coordinator.commit("branch-fresh", None).expect("commit fresh")
        else {
            panic!("expected Replay progress");
        };
        assert_eq!(op_id, sim_cancel.op_id);
        assert_eq!(tool, "cancel_reservation");
        let CommitProgress::Finished { report } = coordinator
            .commit("branch-fresh", Some(ReplayReceipt { op_id: op_id.clone(), error: None }))
            .expect("finish fresh commit")
        else {
            panic!("expected Finished progress");
        };
        assert_eq!(report.error, None);
        assert_eq!(report.committed_ops, vec![op_id]);
    }
}
