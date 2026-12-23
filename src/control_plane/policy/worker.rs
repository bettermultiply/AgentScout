use super::{MAX_MESSAGE_BYTES, RUNNER, validation::invalid};
use serde_json::{Value, json};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::{
    collections::HashMap,
    io::{self, Read, Write},
    os::{fd::AsRawFd, unix::{net::UnixStream, process::CommandExt}},
    path::Path,
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex, mpsc},
    time::{Duration, Instant},
};

static NEXT_ID: AtomicU64 = AtomicU64::new(0);
type Pending = Mutex<Option<HashMap<u64, mpsc::Sender<Value>>>>;

pub(super) struct Worker {
    child: Child,
    pipe: Mutex<UnixStream>,
    pending: Arc<Pending>,
    _directory: Option<tempfile::TempDir>,
}

impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn runner_script(manifest: &Value) -> io::Result<String> {
    Ok(format!("import json\nMANIFEST = json.loads({})\n{RUNNER}",
        serde_json::to_string(&manifest.to_string())?))
}

impl Worker {
    pub fn start(manifest: &Value, python: &Path, offline: bool) -> io::Result<Self> {
        let script = runner_script(manifest)?;
        let mut directory = None;
        let mut source = None;
        let mut command;
        if offline {
            use std::os::fd::FromRawFd;
            let fd = unsafe { libc::memfd_create(c"ascout-policy".as_ptr(), libc::MFD_CLOEXEC) };
            if fd < 0 { return Err(io::Error::last_os_error()); }
            let mut file = unsafe { std::fs::File::from_raw_fd(fd) };
            file.write_all(include_bytes!("offline.py"))?;
            file.write_all(script.as_bytes())?;
            io::Seek::rewind(&mut file)?;
            command = Command::new("/usr/bin/bwrap");
            command.args(["--unshare-all", "--die-with-parent", "--cap-drop", "ALL", "--new-session",
                "--ro-bind", "/usr", "/usr", "--ro-bind-try", "/lib", "/lib",
                "--ro-bind-try", "/lib64", "/lib64", "--ro-bind-data"])
                .arg(file.as_raw_fd().to_string()).args(["/runner.py", "--remount-ro", "/", "--"])
                .arg(python).args(["-I", "-S", "-B", "/runner.py"]).stderr(Stdio::null());
            unsafe {
                command.pre_exec(move || {
                    if libc::fcntl(fd, libc::F_SETFD, 0) < 0 { return Err(io::Error::last_os_error()); }
                    Ok(())
                });
            }
            source = Some(file);
        } else {
            let temp = tempfile::tempdir()?;
            let path = temp.path().join("runner.py");
            std::fs::write(&path, script)?;
            command = Command::new(python);
            command.args(["-I", "-S", "-B"]).arg(path);
            directory = Some(temp);
        }
        let (pipe, remote) = UnixStream::pair()?;
        let input = remote.try_clone()?;
        let reader = pipe.try_clone()?;
        pipe.set_write_timeout(Some(Duration::from_secs(1)))?;
        let child = command
            .env_clear()
            .stdin(Stdio::from(std::os::fd::OwnedFd::from(input)))
            .stdout(Stdio::from(std::os::fd::OwnedFd::from(remote)))
            .spawn()?;
        drop(source);
        let pending = Arc::new(Mutex::new(Some(HashMap::new())));
        let worker = Self {
            child,
            pipe: Mutex::new(pipe),
            pending,
            _directory: directory,
        };
        let pending = Arc::clone(&worker.pending);
        std::thread::Builder::new()
            .name("policy-responses".into())
            .spawn(move || {
                let _ = Self::receive(reader, &pending);
                pending.lock().unwrap().take();
            })?;
        Ok(worker)
    }

    fn receive(mut pipe: UnixStream, pending: &Pending) -> io::Result<()> {
        loop {
            let mut header = [0; 4];
            pipe.read_exact(&mut header)?;
            let size = u32::from_be_bytes(header) as usize;
            if size > MAX_MESSAGE_BYTES {
                return Err(invalid("Policy response exceeds size limit"));
            }
            let mut bytes = vec![0; size];
            pipe.read_exact(&mut bytes)?;
            let value: Value = serde_json::from_slice(&bytes).map_err(invalid)?;
            let id = value["request_id"]
                .as_u64()
                .ok_or_else(|| invalid("missing Policy request ID"))?;
            if let Some(sender) = pending
                .lock()
                .unwrap()
                .as_ref()
                .and_then(|all| all.get(&id))
            {
                let _ = sender.send(value);
            }
        }
    }

    pub fn alive(&self) -> bool {
        self.pending.lock().unwrap().is_some()
    }

    fn send(&self, value: &Value) -> io::Result<()> {
        let bytes = serde_json::to_vec(value)?;
        if bytes.len() > MAX_MESSAGE_BYTES {
            return Err(invalid("Policy message exceeds size limit"));
        }
        let header = (bytes.len() as u32).to_be_bytes();
        let mut pipe = self.pipe.lock().unwrap();
        if let Err(error) = pipe.write_all(&header).and_then(|()| pipe.write_all(&bytes)) {
            let _ = pipe.shutdown(std::net::Shutdown::Both);
            return Err(error);
        }
        Ok(())
    }

    pub fn evaluate(
        &self,
        mut request: Value,
        deadline: Instant,
        complete: &mut dyn FnMut(&str, &Value) -> io::Result<Value>,
        cancelled: Option<&AtomicBool>,
    ) -> io::Result<Value> {
        let remaining = || {
            if cancelled.is_some_and(|flag| flag.load(Ordering::Acquire)) {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "Policy evaluation cancelled",
                ));
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "Policy deadline exceeded",
                ));
            }
            Ok(remaining)
        };
        remaining()?;
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        request["request_id"] = json!(id);
        let (sender, receiver) = mpsc::channel();
        {
            let mut pending = self.pending.lock().unwrap();
            let pending = pending
                .as_mut()
                .ok_or_else(|| invalid("Policy process closed"))?;
            if pending.len() >= 64 {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "Policy capacity reached",
                ));
            }
            pending.insert(id, sender);
        }
        let outcome = (|| {
            self.send(&request)?;
            loop {
                let wait = remaining()?;
                let wait = if cancelled.is_some() {
                    wait.min(Duration::from_millis(2))
                } else {
                    wait
                };
                let value = match receiver.recv_timeout(wait) {
                    Ok(value) => value,
                    Err(mpsc::RecvTimeoutError::Timeout) => continue,
                    Err(_) => return Err(invalid("Policy process closed")),
                };
                remaining()?;
                match value["type"].as_str() {
                    Some("result") => {
                        return value
                            .get("result")
                            .cloned()
                            .ok_or_else(|| invalid("missing Policy result"));
                    }
                    Some("error") => {
                        return Err(invalid(
                            value["error"]
                                .as_str()
                                .unwrap_or("Policy evaluation failed"),
                        ));
                    }
                    Some("capability") => {
                        let operation = value["capability"].as_str().ok_or_else(|| invalid("invalid Policy capability"))?;
                        let reply = match complete(operation, &value["request"]) {
                            Ok(response) => json!({"response":response}),
                            Err(error) if operation.starts_with("record_") => json!({"error":error.to_string()}),
                            Err(error) => return Err(error),
                        };
                        remaining()?;
                        let mut reply = reply;
                        reply["type"] = json!("capability_result");
                        reply["request_id"] = json!(id);
                        self.send(&reply)?;
                    }
                    _ => return Err(invalid("invalid Policy response")),
                }
            }
        })();
        if let Some(pending) = self.pending.lock().unwrap().as_mut() {
            pending.remove(&id);
        }
        if outcome.is_err() {
            // Unblock a capability waiter without disturbing other evaluations.
            let _ = self.send(&json!({"type":"cancel", "request_id":id}));
        }
        outcome
    }
}
