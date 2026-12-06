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
