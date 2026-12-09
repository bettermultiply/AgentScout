pub mod protocol;

use self::protocol::{AdapterCapabilities, AgentCommand, AgentMessage, AgentWireMessage};
use crate::protocol::transport;
use std::collections::HashMap;
use std::io;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

pub struct Listener {
    listener: UnixListener,
}

impl Listener {
    pub fn bind(path: &Path) -> io::Result<Self> {
        use std::os::unix::fs::FileTypeExt;
        match std::fs::symlink_metadata(path) {
            Ok(metadata) if metadata.file_type().is_socket() => std::fs::remove_file(path)?,
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "Agent socket path is not a socket",
                ));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let listener = UnixListener::bind(path)?;
        listener.set_nonblocking(true)?;
        Ok(Self { listener })
    }

    pub fn accept(
        &self,
        expected_agent: &str,
        timeout: Duration,
        requires_speculation: bool,
    ) -> io::Result<Connection> {
        let deadline = Instant::now() + timeout;
        let mut stream = loop {
            match self.listener.accept() {
                Ok((stream, _)) => break stream,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    if Instant::now() >= deadline {
                        return Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "Agent connection timed out; see agent.log",
                        ));
                    }
                    thread::sleep(Duration::from_millis(30));
                }
                Err(error) => return Err(error),
            }
        };
        stream.set_read_timeout(Some(Duration::from_secs(10)))?;
        let models = match transport::read_message(&mut stream)? {
            Some(AgentWireMessage::Message(AgentMessage::AgentConnected {
                agent_id,
                capabilities,
                models,
            })) if agent_id == expected_agent => {
                validate_capabilities(&capabilities, requires_speculation)?;
                models
            }
            _ => return Err(io::Error::other("Agent handshake failed")),
        };
        stream.set_read_timeout(None)?;
        stream.set_write_timeout(Some(Duration::from_secs(5)))?;
        Ok(Connection {
            models,
            channel: Arc::new(Channel {
                writer: Mutex::new(stream.try_clone()?),
                pending: Mutex::new(Some(HashMap::new())),
                replays: Mutex::new(Some(HashMap::new())),
                next_request: AtomicU64::new(1),
            }),
            stream,
            reader: None,
            next_delivery: 0,
            receipts: std::sync::Arc::new((std::sync::Mutex::new(None), std::sync::Condvar::new())),
        })
    }
}

pub struct Connection {
    pub models: Vec<String>,
    channel: Arc<Channel>,
    stream: UnixStream,
    reader: Option<thread::JoinHandle<()>>,
    next_delivery: u64,
    receipts: std::sync::Arc<(std::sync::Mutex<Option<u64>>, std::sync::Condvar)>,
}

impl Connection {
    pub fn delivery_writer(&self) -> io::Result<Self> {
        Ok(Self {
            models: Vec::new(),
            channel: self.channel.clone(),
            stream: self.stream.try_clone()?,
            reader: None,
            next_delivery: self.next_delivery,
            receipts: self.receipts.clone(),
        })
    }

    pub fn send(&mut self, command: AgentCommand) -> io::Result<()> {
        self.send_cancellable(command, &std::sync::atomic::AtomicBool::new(false))
    }

    pub fn send_cancellable(
        &mut self,
        command: AgentCommand,
        cancelled: &std::sync::atomic::AtomicBool,
    ) -> io::Result<()> {
        self.next_delivery += 1;
        let id = self.next_delivery;
        let span = tracing::info_span!(target: "ascout_otel", "ascout.agent.send");
        crate::telemetry::parent(&span, crate::telemetry::current());
        let _entered = span.enter();
        let message = AgentWireMessage::Delivery {
            id,
            command,
            trace_context: crate::telemetry::Carrier::current(),
        };
        // A write error can leave a partial frame. Retry only receipt timeouts.
        for _ in 0..3 {
            if cancelled.load(std::sync::atomic::Ordering::Acquire) {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "delivery cancelled; previously sent frames may have executed",
                ));
            }
            self.channel.send(&message)?;
            let deadline = Instant::now() + Duration::from_millis(200);
            let mut receipt = self.receipts.0.lock().unwrap();
            while *receipt != Some(id)
                && Instant::now() < deadline
                && !cancelled.load(std::sync::atomic::Ordering::Acquire)
            {
                receipt = self
                    .receipts
                    .1
                    .wait_timeout(receipt, Duration::from_millis(5))
                    .unwrap()
                    .0;
            }
            if *receipt == Some(id) {
                return Ok(());
            }
        }
        if cancelled.load(std::sync::atomic::Ordering::Acquire) {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "delivery cancelled; previously sent frames may have executed",
            ));
        }
        Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "Agent did not acknowledge reception after 3 attempts",
        ))
    }

    pub(crate) fn model_channel(&self) -> Arc<Channel> {
        self.channel.clone()
    }

    pub fn receive(
        &mut self,
        deliver: impl Fn(io::Result<Option<AgentMessage>>, Option<crate::telemetry::Carrier>) -> bool
        + Send
        + 'static,
    ) -> io::Result<()> {
        if self.reader.is_some() {
            return Err(io::Error::other("Agent reader already started"));
        }
        let mut reader = self.stream.try_clone()?;
        let receipts = self.receipts.clone();
        let channel = self.channel.clone();
        self.reader = Some(thread::spawn(move || {
            loop {
                let mut carrier = None;
                let wire =
                    transport::read_message::<_, serde_json::Value>(&mut reader).and_then(|wire| {
                        wire.map(|mut value| {
                            carrier = value
                                .as_object_mut()
                                .and_then(|fields| fields.remove("trace_context"))
                                .and_then(|value| serde_json::from_value(value).ok());
                            serde_json::from_value::<AgentWireMessage>(value)
                                .map_err(io::Error::other)
                        })
                        .transpose()
                    });
                let message = match wire {
                    Ok(Some(AgentWireMessage::Message(message))) => Ok(Some(message)),
                    Ok(Some(AgentWireMessage::Received { id })) => {
                        let mut receipt = receipts.0.lock().unwrap();
                        *receipt = Some(receipt.unwrap_or(0).max(id));
                        drop(receipt);
                        receipts.1.notify_all();
                        continue;
                    }
                    Ok(Some(AgentWireMessage::ModelResult { request_id, text, usage })) => {
                        if let Some(sender) = channel
                            .pending
                            .lock()
                            .unwrap()
                            .as_mut()
                            .and_then(|p| p.remove(&request_id))
                        {
                            let _ = sender.send((text, usage));
                        }
                        continue;
                    }
                    Ok(Some(AgentWireMessage::ReplayEffectResult { request_id, error })) => {
                        if let Some(sender) = channel.replays.lock().unwrap().as_mut().and_then(|p| p.remove(&request_id)) {
                            let _ = sender.send(error);
                        }
                        continue;
                    }
                    Ok(Some(
                        AgentWireMessage::Command(_)
                        | AgentWireMessage::Delivery { .. }
                        | AgentWireMessage::ModelComplete { .. }
                        | AgentWireMessage::ModelCancel { .. }
                        | AgentWireMessage::ReplayEffect { .. },
                    )) => Err(io::Error::other("Agent sent a control-plane command")),
                    Ok(None) => Ok(None),
                    Err(error) => Err(error),
                };
                let done = !matches!(message, Ok(Some(_)));
                if !deliver(message, carrier) || done {
                    break;
                }
            }
            channel.pending.lock().unwrap().take();
            channel.replays.lock().unwrap().take();
        }));
        Ok(())
    }

    /// Half-close after control logic has confirmed cleanup/save, then drain facts to EOF.
    pub fn finish(&self) -> io::Result<()> {
        self.stream.shutdown(std::net::Shutdown::Write)
    }

    pub fn stop_receiving(&mut self) {
        let _ = self.stream.shutdown(std::net::Shutdown::Read);
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        if self.reader.is_some() {
            let _ = self.stream.shutdown(std::net::Shutdown::Both);
            self.stop_receiving();
        }
    }
}

type PendingModels = HashMap<u64, mpsc::Sender<(Option<String>, Option<serde_json::Value>)>>;
type PendingReplays = HashMap<u64, mpsc::Sender<Option<String>>>;

pub(crate) struct Channel {
    writer: Mutex<UnixStream>,
    pending: Mutex<Option<PendingModels>>,
    replays: Mutex<Option<PendingReplays>>,
    next_request: AtomicU64,
}

impl Channel {
    fn send(&self, message: &AgentWireMessage) -> io::Result<()> {
        let mut writer = self.writer.lock().unwrap();
        transport::write_message(&mut *writer, message).inspect_err(|_| {
            let _ = writer.shutdown(std::net::Shutdown::Both);
        })
    }

    pub(crate) fn replay_effect(&self, branch_id: String, op_id: String, tool: String, arguments: serde_json::Value) -> io::Result<()> {
        let request_id = self.next_request.fetch_add(1, Ordering::Relaxed);
        let (sender, receiver) = mpsc::channel();
        let disconnected = || io::Error::other("Host tool replay disconnected");
        self.replays.lock().unwrap().as_mut().ok_or_else(disconnected)?.insert(request_id, sender);
        let result = self.send(&AgentWireMessage::ReplayEffect { request_id, branch_id, op_id, tool, arguments })
            .and_then(|()| match receiver.recv_timeout(Duration::from_secs(30)) {
                Ok(None) => Ok(()),
                Ok(Some(error)) => Err(io::Error::other(error)),
                Err(mpsc::RecvTimeoutError::Timeout) => Err(io::Error::new(io::ErrorKind::TimedOut, "Host tool replay outcome unknown")),
                Err(mpsc::RecvTimeoutError::Disconnected) => Err(disconnected()),
            });
        if let Some(pending) = self.replays.lock().unwrap().as_mut() { pending.remove(&request_id); }
        result
    }

    pub(crate) fn complete(
        &self,
        request: &serde_json::Value,
        deadline: Instant,
        cancelled: &AtomicBool,
    ) -> (io::Result<serde_json::Value>, Option<serde_json::Value>) {
        let span = tracing::info_span!(target: "ascout_otel", "ascout.policy.provider");
        crate::telemetry::parent(&span, crate::telemetry::current());
        let now = Instant::now();
        // Leave enough of the evaluation budget for the Policy to use its fallback.
        let request_deadline = request["timeout_ms"]
            .as_u64()
            .filter(|ms| *ms > 0)
            .and_then(|ms| now.checked_add(Duration::from_millis(ms)))
            .filter(|limit| {
                deadline.saturating_duration_since(*limit) >= Duration::from_millis(100)
            });
        let limit = request_deadline.unwrap_or(deadline);
        let remaining = || {
            if cancelled.load(Ordering::Acquire) {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "Policy model request cancelled",
                ));
            }
            limit
                .checked_duration_since(Instant::now())
                .filter(|left| !left.is_zero())
                .ok_or_else(|| {
                    io::Error::new(io::ErrorKind::TimedOut, "Policy model request timed out")
                })
        };
        let mut usage_out = None;
        let result = span.in_scope(|| {
            let timeout_ms = remaining()?.as_millis().max(1) as u64;
            let request_id = self.next_request.fetch_add(1, Ordering::Relaxed);
            let (sender, receiver) = mpsc::channel();
            let disconnected =
                || io::Error::new(io::ErrorKind::BrokenPipe, "Agent model connection closed");
            self.pending
                .lock()
                .unwrap()
                .as_mut()
                .ok_or_else(disconnected)?
                .insert(request_id, sender);
            let result = self
                .send(&AgentWireMessage::ModelComplete {
                    request_id,
                    provider: request["provider"].as_str().unwrap_or_default().into(),
                    model: request["model"].as_str().unwrap_or_default().into(),
                    prompt: request["prompt"].as_str().unwrap_or_default().into(),
                    max_tokens: request["max_tokens"].as_u64().unwrap_or_default(),
                    timeout_ms,
                    trace_context: crate::telemetry::Carrier::current(),
                })
                .and_then(|()| {
                    loop {
                        match receiver.recv_timeout(remaining()?.min(Duration::from_millis(10))) {
                            Ok((text, usage)) => {
                                usage_out = usage;
                                break text
                                    .filter(|text| text.len() <= 1024 * 1024)
                                    .map(|text| serde_json::json!({"text": text}))
                                    .ok_or_else(|| {
                                        io::Error::other("Agent model completion failed")
                                    });
                            }
                            Err(mpsc::RecvTimeoutError::Timeout) => continue,
                            Err(mpsc::RecvTimeoutError::Disconnected) => break Err(disconnected()),
                        }
                    }
                });
            let pending = self
                .pending
                .lock()
                .unwrap()
                .as_mut()
                .and_then(|p| p.remove(&request_id));
            if pending.is_some() && result.is_err() {
                let _ = self.send(&AgentWireMessage::ModelCancel { request_id });
            }
            result
        });
        crate::telemetry::finish(&span, &result);
        let final_result = match result {
            Err(error)
                if request_deadline.is_some() && error.kind() != io::ErrorKind::Interrupted =>
            {
                Ok(serde_json::json!({"text": null}))
            }
            result => result,
        };
        (final_result, usage_out)
    }
}

fn validate_capabilities(
    capabilities: &AdapterCapabilities,
    requires_speculation: bool,
) -> io::Result<()> {
    if !capabilities.cancel_completion {
        return Err(io::Error::other(
            "Agent Adapter lacks required capability cancelCompletion",
        ));
    }
    if !requires_speculation {
        return Ok(());
    }
    let required = [
        (
            capabilities.pre_execution_interception,
            "preExecutionInterception",
        ),
        (
            capabilities.local_decision_evaluation,
            "localDecisionEvaluation",
        ),
        (
            capabilities.checkpoint_continuation,
            "checkpointContinuation",
        ),
        (
            capabilities.independent_candidate_session,
            "independentCandidateSession",
        ),
        (capabilities.tool_result_injection, "toolResultInjection"),
    ];
    if let Some((_, name)) = required.into_iter().find(|(supported, _)| !supported) {
        return Err(io::Error::other(format!(
            "Agent Adapter lacks required capability {name}"
        )));
    }
    Ok(())
}
