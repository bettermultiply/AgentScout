use crate::protocol::endpoint::Stream;
use std::collections::{HashMap, VecDeque};
use std::io;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::protocol::contract::{
    AdapterMessage, ControlMessage, Event, Operation, OperationRequest, OperationResult,
    RuntimeCapabilities,
};
use crate::protocol::transport;

const RESULT_WINDOW: usize = 256;
const EVENT_WINDOW: usize = 4096;
const RESULT_TIMEOUT: Duration = Duration::from_secs(30);

fn no_result(request_id: &str) -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, format!("no result for request {request_id}"))
}

pub trait Runtime: Sync {
    fn call(&self, environment_id: &str, operation: Operation) -> io::Result<OperationResult>;
    fn bind_effect_rules(&self, _environment: &str, _branch: &str, _rules: crate::protocol::contract::DomainEffectRules) -> io::Result<()> {
        Ok(())
    }
    fn accept_suspended(
        &self,
        target: &str,
        source_environment_id: String,
        full: bool,
        part: Option<crate::protocol::contract::PartSelection>,
    ) -> io::Result<OperationResult> {
        let accepted = self.call(target, Operation::AcceptEnvironment {
            source_environment_id, full, part, replace: false, target_suspended: true,
        });
        resume_acceptance_target(self, target)?;
        accepted
    }
    fn establish(&self) -> io::Result<OperationResult> {
        self.call("", Operation::EstablishEnvironment)
    }
    fn branch(
        &self,
        parent_environment_id: &str,
        agent: Option<crate::protocol::contract::AgentLaunch>,
    ) -> io::Result<OperationResult> {
        self.call(
            parent_environment_id,
            Operation::BranchEnvironment { agent, base_mark_id: None, lazy: false },
        )
    }
    fn drain_events(&self) -> Vec<Event>;
    fn drain_delivery_errors(&self) -> Vec<String> {
        Vec::new()
    }
}

pub(crate) fn resume_acceptance_target(
    runtime: &(impl Runtime + ?Sized),
    target: &str,
) -> io::Result<()> {
    let result = runtime
        .call(target, Operation::ResumeEnvironment)
        .map_err(|error| {
            io::Error::other(format!("Could not resume acceptance target: {error}"))
        })?;
    if result.status != crate::protocol::contract::ResultStatus::Completed {
        return Err(io::Error::other(format!("Could not resume acceptance target: {:?}", result.reason)));
    }
    Ok(())
}

impl Runtime for ControlSession {
    fn bind_effect_rules(&self, environment: &str, branch: &str, rules: crate::protocol::contract::DomainEffectRules) -> io::Result<()> {
        let result = self.call(environment, Operation::BindEffectRules { branch_id: branch.into(), rules })?;
        if result.status != crate::protocol::contract::ResultStatus::Completed {
            return Err(io::Error::other(result.reason.unwrap_or_else(|| "Runtime rejected effect rules".into())));
        }
        Ok(())
    }
    fn accept_suspended(
        &self,
        target: &str,
        source_environment_id: String,
        full: bool,
        part: Option<crate::protocol::contract::PartSelection>,
    ) -> io::Result<OperationResult> {
        self.accept_then_resume(target, Operation::AcceptEnvironment {
            source_environment_id, full, part, replace: false, target_suspended: true,
        })
    }
    fn drain_delivery_errors(&self) -> Vec<String> {
        self.results
            .0
            .lock()
            .unwrap()
            .diagnostics
            .drain(..)
            .collect()
    }
    fn call(&self, environment_id: &str, operation: Operation) -> io::Result<OperationResult> {
        ControlSession::call(self, environment_id, operation)
    }

    fn branch(
        &self,
        parent_environment_id: &str,
        agent: Option<crate::protocol::contract::AgentLaunch>,
    ) -> io::Result<OperationResult> {
        ControlSession::call(
            self,
            parent_environment_id,
            Operation::BranchEnvironment { agent, base_mark_id: None, lazy: false },
        )
    }

    fn drain_events(&self) -> Vec<Event> {
        ControlSession::drain_events(self)
    }
}

impl Drop for ControlSession {
    fn drop(&mut self) {
        let _ = self.shutdown();
    }
}

#[derive(Default)]
struct ResultStore {
    diagnostics: VecDeque<String>,
    entries: HashMap<String, OperationResult>,
    order: VecDeque<String>,
}

impl ResultStore {
    fn get(&self, request_id: &str) -> Option<OperationResult> {
        self.entries.get(request_id).cloned()
    }

    fn insert(&mut self, request_id: String, result: OperationResult) {
        if let Some(previous) = self.entries.get(&request_id) {
            if previous != &result {
                self.diagnostics.push_back(format!(
                    "conflicting Runtime result for request {request_id}"
                ));
            }
            return;
        }
        if self.entries.insert(request_id.clone(), result).is_none() {
            self.order.push_back(request_id);
        }
        while self.order.len() > RESULT_WINDOW {
            if let Some(old) = self.order.pop_front() {
                self.entries.remove(&old);
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelloInfo {
    pub protocol_version: u32,
    pub adapter_instance: String,
    pub capabilities: RuntimeCapabilities,
    pub backend_ids: Vec<String>,
}

pub struct ControlSession {
    writer: Mutex<Stream>,
    next_request: AtomicU64,
    result_timeout: Duration,
    #[allow(clippy::type_complexity)]
    hello: Arc<(Mutex<Option<HelloInfo>>, Condvar)>,
    results: Arc<(Mutex<ResultStore>, Condvar)>,
    receipts: Arc<(Mutex<HashMap<String, Option<Result<(), String>>>>, Condvar)>,
    events: Arc<(Mutex<VecDeque<Event>>, Condvar)>,
    /// A closed reader must wake callers before their request deadlines.
    disconnected: Arc<AtomicBool>,
    event_waker: Arc<Mutex<Option<Box<dyn Fn() + Send + Sync>>>>,
    reader: Mutex<Option<thread::JoinHandle<()>>>,
}

impl ControlSession {
    pub fn set_event_waker(&self, wake: impl Fn() + Send + Sync + 'static) {
        *self.event_waker.lock().unwrap() = Some(Box::new(wake));
    }
    pub fn shutdown(&self) -> io::Result<()> {
        let result = self
            .writer
            .lock()
            .unwrap()
            .shutdown(std::net::Shutdown::Both);
        let joined = self
            .reader
            .lock()
            .unwrap()
            .take()
            .map(|reader| reader.join());
        if joined.is_some_and(|result| result.is_err()) {
            return Err(io::Error::other("Runtime reader panicked"));
        }
        match result {
            Err(error) if error.kind() == io::ErrorKind::NotConnected => Ok(()),
            result => result,
        }
    }
    pub fn connect(endpoint: &str) -> io::Result<Self> {
        Self::start(Stream::connect(endpoint)?)
    }

    fn start(stream: Stream) -> io::Result<Self> {
        stream.prepare()?;
        let mut reader = stream.try_clone()?;
        let session = Self {
            writer: Mutex::new(stream),
            next_request: AtomicU64::new(1),
            result_timeout: RESULT_TIMEOUT,
            hello: Arc::new((Mutex::new(None), Condvar::new())),
            results: Arc::new((Mutex::new(ResultStore::default()), Condvar::new())),
            receipts: Arc::new((Mutex::new(HashMap::new()), Condvar::new())),
            events: Arc::new((Mutex::new(VecDeque::new()), Condvar::new())),
            disconnected: Arc::new(AtomicBool::new(false)),
            event_waker: Arc::new(Mutex::new(None)),
            reader: Mutex::new(None),
        };

        let hello = session.hello.clone();
        let results = session.results.clone();
        let receipts = session.receipts.clone();
        let events = session.events.clone();
        let disconnected = session.disconnected.clone();
        let event_waker = session.event_waker.clone();
        let reader = thread::Builder::new()
            .name("runtime-reader".into())
            .spawn(move || {
                loop {
                    let message = match transport::read_message::<_, AdapterMessage>(&mut reader) {
                        Ok(message) => message,
                        Err(error) => {
                            eprintln!("control plane: failed to read Adapter message: {error}");
                            break;
                        }
                    };
                    match message {
                        Some(AdapterMessage::Hello {
                            protocol_version,
                            adapter_instance,
                            capabilities,
                            backend_ids,
                        }) => {
                            *hello.0.lock().unwrap() = Some(HelloInfo {
                                protocol_version,
                                adapter_instance,
                                capabilities,
                                backend_ids,
                            });
                            hello.1.notify_all();
                        }
                        Some(AdapterMessage::Received { request_id }) => {
                            if let Some(received) = receipts.0.lock().unwrap().get_mut(&request_id)
                            {
                                if received.is_none() {
                                    *received = Some(Ok(()));
                                }
                            }
                            receipts.1.notify_all();
                        }
                        Some(AdapterMessage::Rejected { request_id, reason }) => {
                            results.0.lock().unwrap().diagnostics.push_back(format!(
                                "runtime rejected request {request_id}: {reason}"
                            ));
                            if let Some(wake) = event_waker.lock().unwrap().as_ref() {
                                wake();
                            }
                            // Rejecting reuse does not resolve the original request.
                            if let Some(received) = receipts.0.lock().unwrap().get_mut(&request_id)
                            {
                                *received = Some(Err(reason));
                            }
                            receipts.1.notify_all();
                        }
                        Some(AdapterMessage::Result(result)) => {
                            if let Some(received) =
                                receipts.0.lock().unwrap().get_mut(&result.request_id)
                            {
                                if received.is_none() {
                                    *received = Some(Ok(()));
                                }
                            }
                            receipts.1.notify_all();
                            results
                                .0
                                .lock()
                                .unwrap()
                                .insert(result.request_id.clone(), *result);
                            results.1.notify_all();
                            if let Some(wake) = event_waker.lock().unwrap().as_ref() {
                                wake();
                            }
                        }
                        Some(AdapterMessage::Event(event)) => {
                            let mut queue = events.0.lock().unwrap();
                            queue.push_back(event);
                            while queue.len() > EVENT_WINDOW {
                                queue.pop_front();
                            }
                            drop(queue);
                            events.1.notify_all();
                            if let Some(wake) = event_waker.lock().unwrap().as_ref() {
                                wake();
                            }
                        }
                        None => break,
                    }
                }
                // Hold the mutex used by wait_result so the disconnect cannot
                // be missed between checking the flag and going to sleep.
                {
                    let _results = results.0.lock().unwrap();
                    disconnected.store(true, Ordering::SeqCst);
                }
                results.1.notify_all();
                hello.1.notify_all();
                events.1.notify_all();
            })?;
        *session.reader.lock().unwrap() = Some(reader);

        Ok(session)
    }

    pub fn is_disconnected(&self) -> bool {
        self.disconnected.load(Ordering::SeqCst)
    }

    pub fn wait_for_hello(&self, timeout: Duration) -> Option<HelloInfo> {
        let deadline = Instant::now() + timeout;
        let mut hello = self.hello.0.lock().unwrap();
        loop {
            if let Some(value) = hello.clone() {
                return Some(value);
            }
            if self.disconnected.load(Ordering::SeqCst) {
                return None;
            }
            let now = Instant::now();
            if now >= deadline {
                return None;
            }
            let (guard, _) = self.hello.1.wait_timeout(hello, deadline - now).unwrap();
            hello = guard;
        }
    }

    pub fn send(
        &self,
        request_id: &str,
        environment_id: &str,
        operation: Operation,
    ) -> io::Result<()> {
        let message = ControlMessage::Request(OperationRequest {
            trace_context: crate::telemetry::Carrier::current(),
            request_id: request_id.to_string(),
            generation: 0,
            environment_id: environment_id.to_string(),
            operation,
            task_id: None,
        });
        self.receipts
            .0
            .lock()
            .unwrap()
            .insert(request_id.to_owned(), None);
        for _ in 0..3 {
            {
                let mut writer = self.writer.lock().unwrap();
                if let Err(error) = transport::write_message(&mut *writer, &message) {
                    let _ = writer.shutdown(std::net::Shutdown::Both);
                    self.receipts.0.lock().unwrap().remove(request_id);
                    return Err(error);
                }
            }
            let (mut receipts, _) = self
                .receipts
                .1
                .wait_timeout_while(
                    self.receipts.0.lock().unwrap(),
                    Duration::from_millis(200),
                    |receipts| matches!(receipts.get(request_id), Some(None)),
                )
                .unwrap();
            if let Some(Some(result)) = receipts.get(request_id).cloned() {
                receipts.remove(request_id);
                return result.map_err(io::Error::other);
            }
            if self.disconnected.load(Ordering::SeqCst) {
                break;
            }
        }
        self.receipts.0.lock().unwrap().remove(request_id);
        Err(io::Error::new(
            io::ErrorKind::TimedOut,
            format!("no reception receipt for request {request_id} after at most 3 attempts"),
        ))
    }

    pub fn call_with_id(
        &self,
        request_id: &str,
        environment_id: &str,
        operation: Operation,
    ) -> io::Result<OperationResult> {
        let timeout = match operation {
            // Once accepted, writeback can change the real workspace.
            Operation::MaterializeAuthority { .. } => None,
            _ => Some(self.result_timeout),
        };
        self.send(request_id, environment_id, operation)?;
        self.wait_result(request_id, timeout).ok_or_else(|| {
            if timeout.is_none() {
                io::Error::new(
                    io::ErrorKind::NotConnected,
                    format!("Runtime disconnected while waiting for request {request_id}"),
                )
            } else {
                no_result(request_id)
            }
        })
    }

    fn next_request_id(&self) -> String {
        format!("req-{}", self.next_request.fetch_add(1, Ordering::SeqCst))
    }

    fn accept_then_resume(
        &self,
        target: &str,
        operation: Operation,
    ) -> io::Result<OperationResult> {
        let id = self.next_request_id();
        let sent = self.send(&id, target, operation);
        let accepted = self.wait_result(
            &id,
            if sent.is_ok() { None } else { Some(Duration::ZERO) },
        );
        resume_acceptance_target(self, target)?;
        // Resume is queued on the same target. Its receipt follows the original
        // terminal result even if Accept outlasted the first wait.
        accepted.or_else(|| self.wait_result(&id, Some(Duration::ZERO)))
            .ok_or_else(|| sent.err().unwrap_or_else(|| no_result(&id)))
    }

    pub fn call(&self, environment_id: &str, operation: Operation) -> io::Result<OperationResult> {
        self.call_with_id(&self.next_request_id(), environment_id, operation)
    }

    fn wait_result(&self, request_id: &str, timeout: Option<Duration>) -> Option<OperationResult> {
        let deadline = timeout.map(|limit| Instant::now() + limit);
        let mut results = self.results.0.lock().unwrap();
        loop {
            if let Some(result) = results.get(request_id) {
                return Some(result);
            }
            if self.disconnected.load(Ordering::SeqCst) {
                return None;
            }
            results = if let Some(deadline) = deadline {
                let now = Instant::now();
                if now >= deadline {
                    return None;
                }
                self.results
                    .1
                    .wait_timeout(results, deadline - now)
                    .unwrap()
                    .0
            } else {
                self.results.1.wait(results).unwrap()
            };
        }
    }

    pub fn drain_events(&self) -> Vec<Event> {
        let mut events = self.events.0.lock().unwrap();
        events.drain(..).collect()
    }

    pub fn wait_event(&self, timeout: Duration) -> Option<Event> {
        let deadline = Instant::now() + timeout;
        let mut events = self.events.0.lock().unwrap();
        loop {
            if let Some(event) = events.pop_front() {
                return Some(event);
            }
            if self.disconnected.load(Ordering::SeqCst) {
                return None;
            }
            let now = Instant::now();
            if now >= deadline {
                return None;
            }
            let (guard, _) = self.events.1.wait_timeout(events, deadline - now).unwrap();
            events = guard;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::contract::ResultStatus;
    use std::os::unix::net::UnixStream;
    use std::sync::mpsc;

    const REQUEST_ID: &str = "req-1";
    const ENVIRONMENT_ID: &str = "env-1";
    const TEST_TIMEOUT: Duration = Duration::from_millis(50);
    const WATCHDOG: Duration = Duration::from_millis(500);

    fn with_received_call<T>(
        operation: Operation,
        finish: impl FnOnce(UnixStream) -> T,
    ) -> io::Result<OperationResult> {
        let (stream, mut peer) = UnixStream::pair().unwrap();
        peer.set_read_timeout(Some(WATCHDOG)).unwrap();
        let mut session = ControlSession::start(Stream::Unix(stream)).unwrap();
        session.result_timeout = TEST_TIMEOUT;
        let session = Arc::new(session);
        let caller = Arc::clone(&session);
        let (completed, result) = mpsc::channel();
        let call = thread::spawn(move || {
            let _ = completed.send(caller.call_with_id(REQUEST_ID, ENVIRONMENT_ID, operation));
        });
        let ControlMessage::Request(request) = transport::read_message(&mut peer).unwrap().unwrap();
        assert_eq!(request.request_id, REQUEST_ID);
        transport::write_message(
            &mut peer,
            &AdapterMessage::Received {
                request_id: request.request_id,
            },
        )
        .unwrap();

        // Start the peer delay after the caller has consumed the receipt.
        let deadline = Instant::now() + WATCHDOG;
        while session.receipts.0.lock().unwrap().contains_key(REQUEST_ID) {
            assert!(Instant::now() < deadline, "caller did not consume receipt");
            thread::sleep(Duration::from_millis(1));
        }
        let _peer = finish(peer);
        let result = result
            .recv_timeout(WATCHDOG)
            .expect("caller did not wake after the peer responded");
        call.join().unwrap();
        result
    }

    fn materialize() -> Operation {
        Operation::MaterializeAuthority {
            resolution: Default::default(),
        }
    }

    fn completed_result_for(request_id: &str) -> OperationResult {
        OperationResult {
            request_id: request_id.into(),
            environment_id: ENVIRONMENT_ID.into(),
            execution_access: None,
            status: ResultStatus::Completed,
            environment_state: None,
            can_accept_operations: true,
            follow_up: Vec::new(),
            resources: Vec::new(),
            remaining: Vec::new(),
            backend_states: Vec::new(),
            outputs: Vec::new(),
            reason: None,
            output: None,
            filesystem: None,
        }
    }

    fn completed_result() -> OperationResult {
        completed_result_for(REQUEST_ID)
    }

    fn send_late_result(mut peer: UnixStream) -> UnixStream {
        thread::sleep(TEST_TIMEOUT * 3);
        transport::write_message(
            &mut peer,
            &AdapterMessage::Result(Box::new(completed_result())),
        )
        .unwrap();
        peer
    }

    #[test]
    fn acceptance_waits_for_result_before_resuming_target() {
        let (stream, mut peer) = UnixStream::pair().unwrap();
        peer.set_read_timeout(Some(WATCHDOG)).unwrap();
        let mut session = ControlSession::start(Stream::Unix(stream)).unwrap();
        session.result_timeout = TEST_TIMEOUT;
        let session = Arc::new(session);
        let caller = Arc::clone(&session);
        let call = thread::spawn(move || {
            caller.accept_suspended(
                ENVIRONMENT_ID,
                "source-1".into(),
                true,
                None,
            )
        });

        let ControlMessage::Request(accept) = transport::read_message(&mut peer).unwrap().unwrap();
        assert_eq!(accept.request_id, "req-1");
        transport::write_message(&mut peer, &AdapterMessage::Received {
            request_id: accept.request_id.clone(),
        }).unwrap();
        thread::sleep(TEST_TIMEOUT * 2);

        // The acceptance result is late, but must be observed before resume is sent.
        peer.set_read_timeout(Some(TEST_TIMEOUT)).unwrap();
        let early = transport::read_message::<_, ControlMessage>(&mut peer);
        assert!(matches!(early, Err(ref error) if matches!(error.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut)), "resume was sent before acceptance completed: {early:?}");
        peer.set_read_timeout(Some(WATCHDOG)).unwrap();
        transport::write_message(&mut peer, &AdapterMessage::Result(Box::new(
            completed_result_for(&accept.request_id),
        ))).unwrap();
        let ControlMessage::Request(resume) = transport::read_message(&mut peer).unwrap().unwrap();
        assert_eq!(resume.request_id, "req-2");
        assert!(matches!(resume.operation, Operation::ResumeEnvironment));
        transport::write_message(&mut peer, &AdapterMessage::Received {
            request_id: resume.request_id.clone(),
        }).unwrap();
        transport::write_message(&mut peer, &AdapterMessage::Result(Box::new(
            completed_result_for(&resume.request_id),
        ))).unwrap();

        let result = call.join().unwrap().unwrap();
        assert_eq!(result.request_id, accept.request_id);
    }

    #[test]
    fn resume_times_out_waiting_for_a_late_result() {
        let error = with_received_call(Operation::ResumeEnvironment, send_late_result).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert_eq!(error.to_string(), no_result(REQUEST_ID).to_string());
    }

    #[test]
    fn materialize_waits_for_a_late_result() {
        let result = with_received_call(materialize(), send_late_result).unwrap();
        assert_eq!(result, completed_result());
    }

    #[test]
    fn materialize_wakes_on_eof() {
        let error = with_received_call(materialize(), |peer| {
            thread::sleep(Duration::from_millis(10));
            drop(peer);
        })
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotConnected);
    }

    #[test]
    fn materialize_wakes_on_invalid_message() {
        let error = with_received_call(materialize(), |mut peer| {
            thread::sleep(Duration::from_millis(10));
            transport::write_message(&mut peer, &"not an AdapterMessage").unwrap();
            // Leave the connection open: the invalid message, not EOF, must wake the caller.
            peer
        })
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotConnected);
    }
}
