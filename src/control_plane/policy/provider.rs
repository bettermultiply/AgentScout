use super::validation::invalid;
use serde_json::Value;
use std::{
    io::{self, Read, Write},
    os::unix::net::UnixStream,
    process::{Command, Stdio},
    time::{Duration, Instant},
};

/// Deployment config selects the executable. The service exchanges one JSON line each way.
/// It must exit without leaving detached descendants that retain provider access.
pub struct ModelProviderProcess {
    pub executable: std::path::PathBuf,
    pub arguments: Vec<String>,
    pub environment: std::collections::BTreeMap<String, String>,
}
impl ModelProviderProcess {
    pub fn configured_models(&self, required: &[String]) -> io::Result<Vec<String>> {
        if required.is_empty() {
            return Ok(Vec::new());
        }
        let response = self.exchange(
            &["--check-models"],
            &serde_json::json!(required),
            Instant::now() + Duration::from_secs(10),
            None,
        ).map_err(|error| io::Error::new(error.kind(), format!("Cannot check Policy model requirements: {error}")))?;
        serde_json::from_value(response).map_err(invalid)
    }

    pub fn complete(&self, request: &Value, deadline: Instant) -> io::Result<Value> {
        self.complete_cancellable(request, deadline, None)
    }
    pub fn complete_cancellable(
        &self,
        request: &Value,
        deadline: Instant,
        cancelled: Option<&std::sync::atomic::AtomicBool>,
    ) -> io::Result<Value> {
        let span = tracing::info_span!(target: "ascout_otel", "ascout.policy.provider");
        crate::telemetry::parent(&span, crate::telemetry::current());
        let now = Instant::now();
        // A request with its own deadline can let the Policy handle provider
        // failure while there is still time to return a fallback decision.
        let request_deadline = request["timeout_ms"].as_u64().filter(|ms| *ms > 0)
            .and_then(|ms| now.checked_add(Duration::from_millis(ms)))
            .filter(|limit| *limit < deadline && deadline.saturating_duration_since(*limit) >= Duration::from_millis(100));
        let result = span.in_scope(|| {
            self.exchange(&[], request, request_deadline.unwrap_or(deadline), cancelled)
        });
        crate::telemetry::finish(&span, &result);
        match result {
            Err(error) if request_deadline.is_some() && error.kind() != io::ErrorKind::Interrupted => {
                Ok(serde_json::json!({"text": null}))
            }
            result => result,
        }
    }

    fn exchange(
        &self, extra_args: &[&str], request: &Value, deadline: Instant,
        cancelled: Option<&std::sync::atomic::AtomicBool>,
    ) -> io::Result<Value> {
        let (mut pipe, remote) = UnixStream::pair()?;
        pipe.set_nonblocking(true)?;
        let mut command = Command::new(&self.executable);
        if let Some(carrier) = crate::telemetry::Carrier::current() {
            carrier.inject_env(&mut command);
        }
        let mut child = command
            .args(&self.arguments)
            .args(extra_args)
            .envs(&self.environment)
            .stdin(Stdio::from(std::os::fd::OwnedFd::from(remote.try_clone()?)))
            .stdout(Stdio::from(std::os::fd::OwnedFd::from(remote)))
            .stderr(Stdio::null())
            .spawn()?;
        let result = (|| {
            let mut input = serde_json::to_vec(request)?;
            input.push(b'\n');
            let mut sent = 0;
            let mut output = Vec::new();
            loop {
                if cancelled.is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Acquire)) {
                    return Err(io::Error::new(
                        io::ErrorKind::Interrupted,
                        "Policy provider cancelled",
                    ));
                }
                if Instant::now() >= deadline {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "Policy provider deadline exceeded",
                    ));
                }
                if sent < input.len() {
                    match pipe.write(&input[sent..]) {
                        Ok(0) => return Err(invalid("provider input closed")),
                        Ok(n) => sent += n,
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                        Err(e) => return Err(e),
                    }
                }
                let mut buffer = [0; 8192];
                match pipe.read(&mut buffer) {
                    Ok(0) => return Err(invalid("provider closed without result")),
                    Ok(n) => output.extend_from_slice(&buffer[..n]),
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                    Err(e) => return Err(e),
                }
                if output.len() > super::MAX_BYTES {
                    return Err(invalid("provider result exceeds limit"));
                }
                if output.ends_with(b"\n") {
                    return serde_json::from_slice(&output).map_err(invalid);
                }
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
        })();
        let _ = child.kill();
        let _ = child.wait();
        result
    }
}
