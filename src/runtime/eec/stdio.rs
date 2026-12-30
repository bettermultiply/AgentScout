use super::{Description, Invocation, ServiceAdapter, adapter_invocation};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Sender};
use std::thread::{self, JoinHandle};
use std::time::Duration;

const MAX_MESSAGE: u64 = 64 * 1024 * 1024;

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

type Request = (Value, Sender<io::Result<Value>>);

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
                    let result = (|| {
                        serde_json::to_writer(&mut input, &request)?;
                        input.write_all(b"\n")?;
                        let mut line = Vec::new();
                        use std::io::Read;
                        output
                            .by_ref()
                            .take(MAX_MESSAGE)
                            .read_until(b'\n', &mut line)?;
                        if line.last() != Some(&b'\n') {
                            return Err(io::Error::other("invalid Service Adapter response frame"));
                        }
                        let value: Value = serde_json::from_slice(&line)?;
                        if value["jsonrpc"] != "2.0" || value["id"] != request["id"] {
                            return Err(io::Error::other(
                                "invalid Service Adapter response identity",
                            ));
                        }
                        match (value.get("result"), value.get("error")) {
                            (Some(result), None) => Ok(result.clone()),
                            _ => Err(io::Error::other("Service Adapter returned an RPC error")),
                        }
                    })();
                    let failed = result.is_err();
                    let _ = reply.send(result);
                    if failed {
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

    fn call<T: DeserializeOwned>(&mut self, method: &str, params: Value) -> io::Result<T> {
        let Some(sender) = &self.sender else {
            return Err(io::Error::other("Service Adapter unavailable"));
        };
        self.sequence += 1;
        let (tx, rx) = mpsc::channel();
        let result = sender
            .send((
                json!({"jsonrpc":"2.0", "id":self.sequence, "method":method, "params":params}),
                tx,
            ))
            .map_err(|_| io::Error::other("Service Adapter disconnected"))
            .and_then(|()| {
                rx.recv_timeout(self.timeout).map_err(|error| match error {
                    mpsc::RecvTimeoutError::Timeout => {
                        io::Error::new(io::ErrorKind::TimedOut, "Service Adapter timed out")
                    }
                    mpsc::RecvTimeoutError::Disconnected => {
                        io::Error::other("Service Adapter disconnected")
                    }
                })?
            })
            .and_then(|value| serde_json::from_value(value).map_err(io::Error::other));
        if result.is_err() {
            self.stop();
        }
        result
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
    fn commit(&mut self, state: &str) -> io::Result<Vec<String>> {
        #[derive(Deserialize)]
        struct Plan {
            commit_ops: Vec<String>,
        }
        self.call::<Plan>("commit", json!({"state":state}))
            .map(|plan| plan.commit_ops)
    }
    fn discard(&mut self, state: &str) -> io::Result<()> {
        self.call("discard", json!({"state":state}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::eec::{CommitProgress, Coordinator, ReplayReceipt};
    use std::path::PathBuf;

    fn tau2_adapter_script() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tools/tau2-bench/tau2_eec_adapter.py")
    }

    #[test]
    fn stdio_adapter_runs_tau2_airline_end_to_end_under_seccomp() {
        let script = tau2_adapter_script();
        assert!(script.is_file(), "missing {}", script.display());
        let adapter = StdioAdapter::spawn(&ServiceAdapterConfig {
            id: "tau2-airline".into(),
            command: "/usr/bin/python3".into(),
            args: vec![script.to_string_lossy().into_owned(), "--domain".into(), "airline".into()],
            timeout_ms: 5000,
        })
        .expect("spawn tau2_eec_adapter.py under disable_sockets seccomp");

        let coordinator = Coordinator::default();
        coordinator
            .register("tau2-airline".into(), Box::new(adapter))
            .expect("register tau2-airline adapter");
        assert!(coordinator.available());

        // Speculative branch A: read + cancel -> discard leaves authority untouched.
        coordinator.fork(None, "branch-discard").expect("fork branch-discard");
        let sim_cancel = coordinator
            .simulate(
                "branch-discard",
                Invocation::Tool {
                    action_id: "act-1".into(),
                    tool: "cancel_reservation".into(),
                    arguments: json!({"reservation_id": "RES001"}),
                },
            )
            .expect("simulate cancel_reservation");
        assert_eq!(sim_cancel.result["isError"], json!(false));
        assert_eq!(sim_cancel.result["details"]["value"]["status"], json!("cancelled"));
        coordinator.discard("branch-discard");

        // Fork two sibling branches from clean authority; winner commits, stale conflicts.
        coordinator.fork(None, "branch-win").expect("fork branch-win");
        coordinator.fork(None, "branch-stale").expect("fork branch-stale");

        let check_clean = coordinator
            .simulate(
                "branch-win",
                Invocation::Tool {
                    action_id: "act-read".into(),
                    tool: "get_reservation_details".into(),
                    arguments: json!({"reservation_id": "RES001"}),
                },
            )
            .expect("simulate read on clean authority");
        assert_eq!(check_clean.result["details"]["value"]["status"], json!(null));

        let sim_update = coordinator
            .simulate(
                "branch-win",
                Invocation::Tool {
                    action_id: "act-write".into(),
                    tool: "update_reservation_flights".into(),
                    arguments: json!({
                        "reservation_id": "RES001",
                        "cabin": "economy",
                        "flights": [{"flight_number": "HAT101", "date": "2024-05-22"}],
                        "payment_id": "gift_card_2001"
                    }),
                },
            )
            .expect("simulate update_reservation_flights");
        assert_eq!(sim_update.result["isError"], json!(false));

        let _ = coordinator
            .simulate(
                "branch-stale",
                Invocation::Tool {
                    action_id: "act-stale".into(),
                    tool: "cancel_reservation".into(),
                    arguments: json!({"reservation_id": "RES001"}),
                },
            )
            .expect("simulate stale cancel");

        // Commit winner: only the mutating op replays, read-only op does not.
        let step = coordinator.commit("branch-win", None).expect("commit branch-win");
        let CommitProgress::Replay { op_id, tool, arguments } = step else {
            panic!("expected Replay progress, got {step:?}");
        };
        assert_eq!(op_id, sim_update.op_id);
        assert_eq!(tool, "update_reservation_flights");
        assert_eq!(arguments["reservation_id"], json!("RES001"));

        let done = coordinator
            .commit("branch-win", Some(ReplayReceipt { op_id: op_id.clone(), error: None }))
            .expect("finish commit");
        let CommitProgress::Finished { report } = done else {
            panic!("expected Finished progress, got {done:?}");
        };
        assert_eq!(report.error, None);
        assert_eq!(report.committed_ops, vec![op_id]);

        // Stale sibling commit must fail with adapter error (conflict).
        let stale = coordinator.commit("branch-stale", None).expect("commit stale");
        let CommitProgress::Finished { report: stale_report } = stale else {
            panic!("expected Finished error report for stale branch, got {stale:?}");
        };
        assert!(stale_report.error.is_some(), "expected conflict error on stale branch");
    }
}
