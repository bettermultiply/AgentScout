use super::{MAX_MESSAGE_BYTES, RUNNER, validation::invalid};
use serde_json::{Value, json};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::{
    collections::HashMap,
    io::{self, Read, Write},
    os::unix::net::UnixStream,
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
    _directory: tempfile::TempDir,
}

impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

pub(super) fn runner_script(manifest: &Value) -> io::Result<String> {
    Ok(format!("import json\nMANIFEST = json.loads({})\n{RUNNER}",
        serde_json::to_string(&manifest.to_string())?))
}

impl Worker {
    pub fn start(manifest: &Value, python: &Path) -> io::Result<Self> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("runner.py");
        std::fs::write(&path, runner_script(manifest)?)?;
        let (pipe, remote) = UnixStream::pair()?;
        let input = remote.try_clone()?;
        let reader = pipe.try_clone()?;
        pipe.set_write_timeout(Some(Duration::from_secs(1)))?;
        let child = Command::new(python)
            .args(["-I", "-S", "-B"])
            .arg(path)
            .env_clear()
            .stdin(Stdio::from(std::os::fd::OwnedFd::from(input)))
            .stdout(Stdio::from(std::os::fd::OwnedFd::from(remote)))
            .spawn()?;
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
        let mut bytes = serde_json::to_vec(value)?;
        bytes.push(b'\n');
        if bytes.len() > MAX_MESSAGE_BYTES {
            return Err(invalid("Policy message exceeds size limit"));
        }
        let mut pipe = self.pipe.lock().unwrap();
        if let Err(error) = pipe.write_all(&bytes) {
            let _ = pipe.shutdown(std::net::Shutdown::Both);
            return Err(error);
        }
        Ok(())
    }

    pub fn evaluate(
        &self,
        mut request: Value,
        deadline: Instant,
        complete: &mut dyn FnMut(&Value) -> io::Result<Value>,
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
                    Some("capability") if value["capability"] == "model_complete" => {
                        let response = complete(&value["request"])?;
                        remaining()?;
                        self.send(&json!({"type":"capability_result", "request_id":id, "response":response}))?;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn policy_ipc_round_trips_large_messages_and_rejects_oversized_messages() {
        let manifest = json!({
            "python": null,
            "files": {"fixture.py": "def echo(data, *, policy_config, capabilities):\n    return data.get('text', 'x' * data.get('size', 0))\n"},
            "decisions": {"echo": {"file":"fixture.py", "function":"echo", "policy_config":{}}},
        });
        let worker = Worker::start(&manifest, Path::new("python3")).unwrap();
        let evaluate = |data| {
            worker.evaluate(
                json!({"decision":"echo", "data":data}),
                Instant::now() + Duration::from_secs(10),
                &mut |_| panic!("unexpected capability"),
                None,
            )
        };
        let text = json!("x".repeat(1536 * 1024));
        let oversized = 8 * 1024 * 1024 + 1;

        assert_eq!(evaluate(json!({"text":&text})).unwrap(), text);
        assert_eq!(evaluate(json!({"text":"x".repeat(oversized)})).unwrap_err().to_string(),
            "Policy message exceeds size limit");
        assert_eq!(evaluate(json!({"size":oversized})).unwrap_err().to_string(),
            "ValueError: Policy response exceeds size limit");

        let (receiver, mut sender) = UnixStream::pair().unwrap();
        sender.write_all(&(oversized as u32).to_be_bytes()).unwrap();
        drop(sender);
        assert_eq!(
            Worker::receive(receiver, &Mutex::new(None)).unwrap_err().to_string(),
            "Policy response exceeds size limit"
        );
    }

    #[test]
    fn policy_runner_rejects_oversized_input() {
        let mut child = Command::new("python3")
            .arg("-c")
            .arg(format!("MANIFEST = {{'python': None, 'files': {{}}, 'decisions': {{}}}}\n{RUNNER}"))
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut input = vec![b' '; 8 * 1024 * 1024];
        input.push(b'\n');
        child.stdin.take().unwrap().write_all(&input).unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("Policy input exceeds size limit"));
    }
}
