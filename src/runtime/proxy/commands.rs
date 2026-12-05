use super::*;
use crate::protocol::contract::ExecutionAccess;
use crate::runtime::backend::{
    BackendAction, BackendActionResult, BackendContext, BackendError, CancelHandle,
};
use crate::runtime::execution_wire::{self as wire, Body, Message};
use serde::Deserialize;
use serde_json::{Value, json};
use std::io::{BufReader, Seek, SeekFrom, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::Condvar;
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Deserialize)]
#[serde(tag = "command", rename_all = "snake_case")]
enum Request {
    CancelEnvironment {
        operation_id: String,
        environment_id: String,
    },
    Execute {
        #[serde(default)]
        generation: u64,
        request_id: String,
        #[serde(default)]
        attempt_id: Option<String>,
        #[serde(default)]
        retry_of: Option<String>,
        #[serde(default)]
        retry_environment: Option<String>,
        #[serde(default)]
        action_id: Option<String>,
        operation_id: String,
        environment_id: String,
        #[serde(default)]
        tool: String,
        #[serde(default)]
        operation: Option<String>,
        arguments: Value,
        #[serde(default)]
        context: Value,
    },
    Cancel {
        operation_id: String,
        environment_id: String,
    },
    Confirm {
        operation_id: String,
        environment_id: String,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::contract::RuntimeCapabilities;
    use crate::runtime::backend::{Backend, BackendExecution};
    use crate::runtime::coordination::Control;

    #[derive(Default)]
    struct Fake(Mutex<HashMap<String, EnvironmentState>>);
    impl Fake {
        fn set(
            &self,
            context: &BackendContext,
            state: EnvironmentState,
        ) -> Result<(), BackendError> {
            self.0
                .lock()
                .unwrap()
                .insert(context.environment_id.clone(), state);
            Ok(())
        }
    }
    impl Backend for Fake {
        fn capabilities(&self) -> RuntimeCapabilities {
            let mut capabilities = RuntimeCapabilities::default();
            capabilities.effect_protection.fs_intercept = true;
            capabilities
        }
        fn environments(&self) -> Vec<String> {
            self.0.lock().unwrap().keys().cloned().collect()
        }
        fn establish(&self, context: &BackendContext) -> Result<(), BackendError> {
            self.set(context, EnvironmentState::Available)
        }
        fn state(&self, environment: &str) -> Option<EnvironmentState> {
            self.0.lock().unwrap().get(environment).copied()
        }
        fn suspend(&self, context: &BackendContext) -> Result<(), BackendError> {
            self.set(context, EnvironmentState::Suspended)
        }
        fn resume(&self, context: &BackendContext) -> Result<(), BackendError> {
            self.set(context, EnvironmentState::Available)
        }
        fn terminate(&self, context: &BackendContext) -> Result<(), BackendError> {
            self.set(context, EnvironmentState::Terminated)
        }
        fn cleanup(&self, context: &BackendContext) -> Result<(), BackendError> {
            self.set(context, EnvironmentState::Cleaned)
        }
        fn branch(&self, context: &BackendContext, _: &str, _: &str) -> Result<(), BackendError> {
            self.establish(context)
        }
        fn execute(
            &self,
            _: &BackendContext,
            action: BackendAction<'_>,
            cancel: &CancelHandle,
        ) -> Result<BackendActionResult, BackendError> {
            if let BackendAction::EnvironmentOperation { operation: "exec", arguments } = &action {
                use std::io::Read;
                let mut input = Vec::new();
                if let Some(body) = &arguments.body {
                    body.reader().read_to_end(&mut input).unwrap();
                }
                let result = if arguments.meta["block"] == true {
                    json!({"effect_blocked":{"retryable":true,"rule_epoch":1,"domain":"fs_write","path":"/x","match_kind":"path"}})
                } else {
                    json!({"exit_code":0,"input":input})
                };
                return Ok(BackendActionResult::Environment(result.into()));
            }
            let BackendAction::InvokeTool { arguments, .. } = action else {
                return Err(action.unsupported());
            };
            cancel.output(json!({"content":[{"type":"text","text":"partial"}]}));
            if arguments["block"] == true {
                while !cancel.is_cancelled() {
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                return Err(BackendError::interrupted());
            }
            Ok(BackendActionResult::Tool(BackendExecution::single(
                self.backend_id(),
                crate::protocol::contract::CommandOutput {
                    exit_code: 0,
                    stdout: "{\"result\":\"done\"}".into(),
                    stderr: String::new(),
                },
            )))
        }
    }
    fn call(commands: &Commands, environment: &str, request: Value) -> Vec<Value> {
        let mut socket = UnixStream::connect(commands.access(environment).address).unwrap();
        send(&mut socket, &request).unwrap();
        let mut events = Vec::new();
        let mut reader = BufReader::new(socket);
        loop {
            let event = wire::read(&mut reader, false).unwrap();
            let done = matches!(
                event.meta["event"].as_str(),
                Some("terminal" | "confirmed" | "rejected")
            );
            events.push(event.meta);
            if done {
                return events;
            }
        }
    }
    #[test]
    fn blocked_retry_moves_retained_stdin_to_receiving_environment_once() {
        let runtime = Arc::new(BaseRuntime::new("test", Arc::new(Fake::default())));
        let source = runtime.create_environment(&BackendContext::default()).unwrap();
        let target = runtime.create_environment(&BackendContext::default()).unwrap();
        let commands = Commands::start(runtime).unwrap();
        let initial = json!({"command":"execute","request_id":"req-1","operation_id":"action",
            "attempt_id":"first","environment_id":source,"operation":"exec","arguments":{"block":true}});
        let mut socket = UnixStream::connect(commands.access(&source).address).unwrap();
        Message { meta: initial.clone(), body: Some(Body::bytes(vec![0, 255, 10])) }.write(&mut socket).unwrap();
        let mut reader = BufReader::new(socket);
        assert_eq!(wire::read(&mut reader, false).unwrap().meta["event"], "accepted");
        let blocked = wire::read(&mut reader, false).unwrap().meta;
        assert_eq!(blocked["effect_blocked"]["attempt_id"], "first");
        let mut retry = json!({"command":"execute","request_id":"req-1","operation_id":"action",
            "attempt_id":"second","retry_of":"first","retry_environment":source,
            "environment_id":target,"operation":"exec","arguments":{}});
        let events = call(&commands, &target, retry.clone());
        assert_eq!(events.last().unwrap()["input"], json!([0, 255, 10]));
        retry["request_id"] = json!("req-2");
        retry["attempt_id"] = json!("third");
        assert_eq!(call(&commands, &target, retry.clone())[0]["event"], "rejected");
        retry["environment_id"] = json!(source);
        assert_eq!(call(&commands, &source, retry)[0]["event"], "rejected");
    }

    #[test]
    fn operation_identity_output_and_retirement_are_enforced() {
        let runtime = Arc::new(BaseRuntime::new("test", Arc::new(Fake::default())));
        let environment = runtime
            .create_environment(&BackendContext::default())
            .unwrap();
        let commands = Commands::start(runtime).unwrap();
        let request = |n| json!({"command":"execute","request_id":format!("req-{n}"),"operation_id":format!("op-{n}"),"environment_id":environment,"tool":"fake","arguments":{}});
        let mut wrong = request(1);
        wrong["operation_id"] = json!("other");
        wrong["command"] = json!("cancel");
        assert_eq!(call(&commands, &environment, wrong)[0]["event"], "rejected");
        for n in 1..1300 {
            let events = call(&commands, &environment, request(n));
            assert_eq!(events[0]["event"], "accepted");
            assert_eq!(events[1]["event"], "output");
            assert_eq!(events[2]["event"], "terminal");
            assert_eq!(
                call(
                    &commands,
                    &environment,
                    json!({"command":"confirm","operation_id":format!("op-{n}"),"environment_id":environment})
                )[0]["event"],
                "confirmed"
            );
        }
        assert_eq!(
            call(&commands, &environment, request(1))[0]["event"],
            "rejected"
        );
        assert!(commands.entries.lock().unwrap().entries.len() < 300);
    }
    #[test]
    fn notification_only_part_accepts_while_source_command_is_running() {
        use crate::protocol::contract::{
            Acceptance, Operation, OperationRequest, PartResult, PartSelection, ResultStatus,
        };
        use std::{sync::mpsc, time::Duration};

        let runtime = Arc::new(BaseRuntime::new("test", Arc::new(Fake::default())));
        let environment = runtime
            .create_environment(&BackendContext::default())
            .unwrap();
        let target = runtime
            .create_environment(&BackendContext::default())
            .unwrap();
        runtime.suspend(&BackendContext::new(&target)).unwrap();
        let (out, _) = mpsc::channel();
        let shared = Arc::new(Shared {
            commands: Some(Commands::start(runtime.clone()).unwrap()),
            runtime,
            out,
            queues: Mutex::default(),
            seen: Mutex::default(),
            known: Mutex::default(),
        });
        let commands = shared.commands.as_ref().unwrap();
        let mut socket = UnixStream::connect(commands.access(&environment).address).unwrap();
        let timeout = Duration::from_secs(5);
        socket.set_read_timeout(Some(timeout)).unwrap();
        send(
            &mut socket,
            &json!({
                "command": "execute", "request_id": "tool-request", "operation_id": "tool-op",
                "environment_id": environment, "tool": "fake", "arguments": {"block": true}
            }),
        )
        .unwrap();
        let mut reader = BufReader::new(socket);
        assert_eq!(
            wire::read(&mut reader, false).unwrap().meta["event"],
            "accepted"
        );
        assert_eq!(
            wire::read(&mut reader, false).unwrap().meta["event"],
            "output"
        );
        let entry = commands.entries.lock().unwrap().entries
            [&(environment.clone(), "tool-op".into())]
            .clone();
        let request = OperationRequest {
            trace_context: None,
            request_id: "accept".into(),
            generation: 0,
            environment_id: target.clone(),
            operation: Operation::AcceptEnvironment {
                source_environment_id: environment.clone(),
                full: false,
                part: Some(PartSelection::Results {
                    results: vec![PartResult {
                        id: "notification".into(),
                        files: Vec::new(),
                    }],
                }),
                target_suspended: true,
            },
            task_id: None,
        };
        let (send_result, receive_result) = mpsc::channel();
        let execution = std::thread::spawn({
            let shared = shared.clone();
            let request = request.clone();
            let target = target.clone();
            move || {
                let result = shared.execute(&target, &request, &CancelHandle::default());
                let _ = send_result.send(result);
            }
        });
        let result = receive_result.recv_timeout(timeout);
        let source_finished = entry.terminal.lock().unwrap().is_some();
        entry.cancel.cancel();
        execution.join().unwrap();
        let assert_accepted = |result: crate::protocol::contract::OperationResult| {
            assert_eq!(
                result.status,
                ResultStatus::Completed,
                "{:?}",
                result.reason
            );
            let receipt = result.filesystem.unwrap();
            assert_eq!(
                receipt.acceptance,
                Some(Acceptance::PartResults {
                    results: vec!["notification".into()],
                })
            );
            assert!(!receipt.confirmation.published);
        };
        assert_accepted(result.expect("acceptance waited for the source command"));
        assert!(!source_finished);
        assert_eq!(
            wire::read(&mut reader, false).unwrap().meta["status"],
            "cancelled"
        );

        {
            let _control = shared
                .runtime
                .control([environment.as_str()], Control::Exclusive)
                .unwrap();
            assert_accepted(shared.execute(&target, &request, &CancelHandle::default()));
        }
        let _command = shared
            .runtime
            .control([environment.as_str()], Control::Drain)
            .unwrap();
        assert_accepted(shared.execute(&target, &request, &CancelHandle::default()));
        for (full, part) in [
            (true, None),
            (
                false,
                Some(PartSelection::Results {
                    results: vec![PartResult {
                        id: "file".into(),
                        files: vec!["/file".into()],
                    }],
                }),
            ),
        ] {
            let request = OperationRequest {
                operation: Operation::AcceptEnvironment {
                    source_environment_id: environment.clone(),
                    full,
                    part,
                    target_suspended: true,
                },
                ..request.clone()
            };
            let result = shared.execute(&target, &request, &CancelHandle::default());
            assert_eq!(result.status, ResultStatus::Failed);
            assert_eq!(
                result.reason.as_deref(),
                Some("environment execution is already gated")
            );
        }
    }

    #[test]
    fn cancellation_fences_admission_until_writers_stop_and_old_generation_stays_dead() {
        struct Draining {
            backend: Fake,
            entered: std::sync::Barrier,
            release: std::sync::Barrier,
            executing: std::sync::Barrier,
            drains: std::sync::atomic::AtomicUsize,
        }
        impl Backend for Draining {
            fn environments(&self) -> Vec<String> {
                self.backend.environments()
            }
            fn establish(
                &self,
                e: &BackendContext,
            ) -> Result<(), crate::runtime::backend::BackendError> {
                self.backend.establish(e)
            }
            fn state(&self, e: &str) -> Option<EnvironmentState> {
                self.backend.state(e)
            }
            fn suspend(
                &self,
                e: &BackendContext,
            ) -> Result<(), crate::runtime::backend::BackendError> {
                self.backend.suspend(e)
            }
            fn resume(
                &self,
                e: &BackendContext,
            ) -> Result<(), crate::runtime::backend::BackendError> {
                self.backend.resume(e)
            }
            fn terminate(
                &self,
                e: &BackendContext,
            ) -> Result<(), crate::runtime::backend::BackendError> {
                self.backend.terminate(e)
            }
            fn cleanup(
                &self,
                e: &BackendContext,
            ) -> Result<(), crate::runtime::backend::BackendError> {
                self.backend.cleanup(e)
            }
            fn branch(
                &self,
                context: &BackendContext,
                parent: &str,
                child: &str,
            ) -> Result<(), BackendError> {
                self.backend.branch(context, parent, child)
            }
            fn execute(
                &self,
                context: &BackendContext,
                action: BackendAction<'_>,
                cancel: &CancelHandle,
            ) -> Result<BackendActionResult, BackendError> {
                if let BackendAction::InvokeTool { arguments, .. } = action
                    && arguments["wait"] == true
                {
                    self.executing.wait();
                    while !cancel.is_cancelled() {
                        std::thread::yield_now();
                    }
                    return Err(BackendError::interrupted());
                }
                self.backend.execute(context, action, cancel)
            }
            fn cancel_tool_writers(
                &self,
                _: &BackendContext,
            ) -> Result<(), crate::runtime::backend::BackendError> {
                if self.drains.fetch_add(1, Ordering::SeqCst) == 0 {
                    self.entered.wait();
                    self.release.wait();
                    return Err(crate::runtime::backend::BackendError::new(
                        "injected writer drain failure",
                    ));
                }
                Ok(())
            }
        }
        let backend = Arc::new(Draining {
            backend: Fake::default(),
            entered: std::sync::Barrier::new(2),
            release: std::sync::Barrier::new(2),
            executing: std::sync::Barrier::new(2),
            drains: std::sync::atomic::AtomicUsize::new(0),
        });
        let runtime = Arc::new(BaseRuntime::new("test", backend.clone()));
        let environment = runtime
            .create_environment(&BackendContext::default())
            .unwrap();
        let commands = Arc::new(Commands::start(runtime).unwrap());
        let active = std::thread::spawn({
            let commands = commands.clone();
            let environment = environment.clone();
            move || {
                call(
                    &commands,
                    &environment,
                    json!({"command":"execute","request_id":"req-4","operation_id":"active","environment_id":environment,"tool":"fake","arguments":{"wait":true}}),
                )
            }
        });
        backend.executing.wait();
        let cancel = std::thread::spawn({
            let commands = commands.clone();
            let environment = environment.clone();
            move || {
                call(
                    &commands,
                    &environment,
                    json!({"command":"cancel_environment","operation_id":"cancel","environment_id":environment}),
                )
            }
        });
        backend.entered.wait();
        let execute = |n, generation| json!({"command":"execute","request_id":format!("req-{n}"),"operation_id":format!("op-{n}"),"environment_id":environment,"generation":generation,"tool":"fake","arguments":{}});
        let during = call(&commands, &environment, execute(1, 0));
        backend.release.wait();
        assert_eq!(
            active.join().unwrap().last().unwrap()["status"],
            "cancelled"
        );
        assert_eq!(cancel.join().unwrap()[0]["event"], "rejected");
        assert_eq!(
            during[0]["event"], "rejected",
            "execution escaped Environment cancellation during writer drain"
        );
        assert_eq!(
            call(&commands, &environment, execute(1, 1))[0]["event"],
            "rejected",
            "failed writer cleanup must keep admission closed"
        );
        let retried = call(
            &commands,
            &environment,
            json!({"command":"cancel_environment","operation_id":"cancel-retry","environment_id":environment}),
        );
        assert_eq!(
            retried[0]["generation"], 1,
            "cleanup retry must retain the same generation"
        );
        assert_eq!(
            call(&commands, &environment, execute(2, 0))[0]["event"],
            "rejected",
            "delayed old work must not revive"
        );
        assert_eq!(
            call(&commands, &environment, execute(3, 1))[0]["event"],
            "accepted",
            "surviving authority can start a new task"
        );
    }
}

struct Entry {
    output: Mutex<Option<Replay>>,
    id: String,
    request: [u8; 32],
    stdin: Mutex<Option<Body>>,
    cancel: CancelHandle,
    terminal: Mutex<Option<Message>>,
    ready: Condvar,
}
// Send snapshots of committed output outside the lock so slow readers cannot block cancel.
struct Replay {
    file: Arc<std::fs::File>,
    length: u64,
}
impl Replay {
    fn append(&mut self, event: &Message) -> std::io::Result<()> {
        let mut writer = &*self.file;
        writer.seek(SeekFrom::Start(self.length))?;
        event.write(&mut writer)?;
        self.length = writer.stream_position()?;
        Ok(())
    }
}

#[derive(Default)]
struct Table {
    entries: HashMap<(String, String), Arc<Entry>>,
    seen: HashMap<String, super::seen_requests::SeenRequests>,
}
type Entries = Mutex<Table>;

pub struct Commands {
    directory: tempfile::TempDir,
    stopped: Arc<AtomicBool>,
    entries: Arc<Entries>,
    listener: Option<std::thread::JoinHandle<()>>,
}

impl Commands {
    pub(super) fn start(runtime: Arc<BaseRuntime>) -> std::io::Result<Self> {
        let directory = tempfile::Builder::new()
            .prefix("ascout-commands-")
            .tempdir()?;
        let listener = UnixListener::bind(directory.path().join("command.sock"))?;
        let stopped = Arc::new(AtomicBool::new(false));
        let stop = stopped.clone();
        let entries = Arc::new(Entries::default());
        let active = entries.clone();
        let listener_thread = std::thread::spawn(move || {
            for connection in listener.incoming() {
                if stop.load(Ordering::Acquire) {
                    break;
                }
                let Ok(connection) = connection else { break };
                let runtime = runtime.clone();
                let entries = entries.clone();
                let stopped = stop.clone();
                std::thread::spawn(move || {
                    let _ = serve(connection, runtime, entries, stopped);
                });
            }
        });
        Ok(Self {
            directory,
            stopped,
            entries: active,
            listener: Some(listener_thread),
        })
    }
    pub(super) fn access(&self, environment: &str) -> ExecutionAccess {
        ExecutionAccess {
            transport: "unix-json-lines".into(),
            address: self
                .directory
                .path()
                .join("command.sock")
                .display()
                .to_string(),
            environment_id: environment.into(),
        }
    }
    pub(super) fn stop(&self) {
        if self.stopped.swap(true, Ordering::AcqRel) {
            return;
        }
        let _ = UnixStream::connect(self.directory.path().join("command.sock"));
        for entry in self.entries.lock().unwrap().entries.values() {
            entry.cancel.cancel();
        }
    }
}
impl Drop for Commands {
    fn drop(&mut self) {
        self.stop();
        if let Some(listener) = self.listener.take() {
            let _ = listener.join();
        }
    }
}

fn send(stream: &mut UnixStream, value: &Value) -> std::io::Result<()> {
    wire::write_header(stream, value)
}

fn serve(
    mut stream: UnixStream,
    runtime: Arc<BaseRuntime>,
    entries: Arc<Entries>,
    stopped: Arc<AtomicBool>,
) -> std::io::Result<()> {
    use std::time::Duration;
    stream.set_read_timeout(Some(Duration::from_secs(30)))?;
    stream.set_write_timeout(Some(Duration::from_secs(30)))?;
    let reject = |stream: &mut UnixStream, error: &dyn std::fmt::Display| {
        send(
            stream,
            &json!({"event":"rejected","reason":error.to_string(),"error_code":"invalid_request"}),
        )
    };
    let mut reader = BufReader::new(stream.try_clone()?);
    let (mut meta, length) = match wire::read_header(&mut reader) {
        Ok(header) => header,
        Err(error) => return reject(&mut stream, &error),
    };
    let carrier = meta
        .as_object_mut()
        .and_then(|fields| fields.remove("trace_context"))
        .and_then(|value| serde_json::from_value::<crate::telemetry::Carrier>(value).ok());
    let span = tracing::info_span!(target: "ascout_otel", "ascout.runtime.tool_rpc");
    if let Some(carrier) = carrier {
        crate::telemetry::parent(&span, carrier.context());
    }
    let _entered = span.enter();
    let request: Request = match serde_json::from_value(meta.clone()) {
        Ok(request) => request,
        Err(error) => return reject(&mut stream, &error),
    };
    if matches!(&request, Request::Execute { operation: Some(operation), .. } if operation == "exec")
        && length.is_some_and(|length| length > 32 * 1024 * 1024)
    {
        return reject(&mut stream, &"exec stdin exceeds the 32 MiB limit");
    }
    let validated = match &request {
        Request::Execute {
            operation: Some(operation),
            arguments,
            ..
        } => crate::runtime::environment::validate_body(operation, arguments, length),
        _ if length.is_some() => Err(wire::invalid("unexpected request body")),
        _ => Ok(()),
    };
    if let Err(error) = validated {
        return reject(&mut stream, &error);
    }
    let (operation, environment) = match &request {
        Request::Execute {
            operation_id,
            environment_id,
            ..
        }
        | Request::CancelEnvironment {
            operation_id,
            environment_id,
        }
        | Request::Cancel {
            operation_id,
            environment_id,
        }
        | Request::Confirm {
            operation_id,
            environment_id,
        } => (operation_id, environment_id),
    };
    if operation.is_empty() || environment.is_empty() {
        return send(
            &mut stream,
            &json!({"event":"rejected","reason":"Operation and Environment are required"}),
        );
    }
    let key = (environment.clone(), operation.clone());
    if matches!(&request, Request::Execute { operation: Some(operation), .. } if operation == "exec")
        && length.is_some_and(|length| length > 32 * 1024 * 1024)
    {
        return reject(&mut stream, &"exec stdin exceeds the 32 MiB limit");
    }
    let body = match length
        .map(|length| wire::spool_body(&mut reader, length))
        .transpose()
    {
        Ok(body) => body,
        Err(error) => return reject(&mut stream, &error),
    };
    let inbound = Message { meta, body };
    let fingerprint = inbound.fingerprint()?;
    let mut body = inbound.body;
    if stopped.load(Ordering::Acquire) {
        return reject(&mut stream, &"Runtime is shutting down");
    }
    match request {
        Request::CancelEnvironment { .. } => {
            for ((environment, _), entry) in &entries.lock().unwrap().entries {
                if environment == &key.0 && entry.terminal.lock().unwrap().as_ref()
                    .is_some_and(|terminal| terminal.meta["effect_blocked"]["retryable"] == true)
                {
                    entry.cancel.cancel();
                }
            }
            let context = BackendContext {
                operation_id: key.1,
                ..BackendContext::new(&key.0)
            };
            match runtime.cancel_environment(&context) {
                Ok(generation) => send(
                    &mut stream,
                    &json!({"event":"terminal","status":"cancelled","generation":generation}),
                ),
                Err(error) => send(
                    &mut stream,
                    &json!({"event":"rejected","reason":error.to_string()}),
                ),
            }
        }
        Request::Execute {
            generation,
            request_id,
            attempt_id,
            retry_of,
            retry_environment,
            action_id,
            tool,
            operation: environment_operation,
            arguments,
            context,
            ..
        } => {
            if environment_operation.as_deref().is_some_and(|operation| {
                !matches!(
                    operation,
                    "read_file" | "write_file" | "replace_text" | "list_directory" | "exec"
                        | "resolve_path" | "stat_path" | "delete_file" | "move_file"
                )
            }) || (environment_operation.is_some() && !tool.is_empty())
                || (environment_operation.is_none() && tool.is_empty())
            {
                return send(
                    &mut stream,
                    &json!({"event":"rejected","reason":"exactly one supported operation or declared tool is required"}),
                );
            }
            if action_id.as_ref().is_some_and(|id| id != &key.1)
                || attempt_id.as_ref().is_some_and(String::is_empty)
            {
                return reject(&mut stream, &"invalid action or attempt identity");
            }
            let attempt_id = attempt_id.unwrap_or_else(|| request_id.clone());
            let context = BackendContext {
                environment_id: key.0.clone(),
                operation_id: key.1.clone(),
                execution_identity: Some(crate::protocol::contract::ExecutionIdentity {
                    branch_id: String::new(),
                    action_id: key.1.clone(),
                    attempt_id: attempt_id.clone(),
                }),
                tool_call_id: context
                    .get("tool_call_id")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                generation,
                task_id: context
                    .get("task_id")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                ..Default::default()
            };
            if retry_of.is_some() && !runtime.fs_intercept_for(&context) {
                return reject(&mut stream, &"receiving Environment has no filesystem interception");
            }
            let (entry, admission) = {
                let mut table = entries.lock().unwrap();
                if stopped.load(Ordering::Acquire) {
                    return reject(&mut stream, &"Runtime is shutting down");
                }
                let prior = table.entries.get(&key);
                let duplicate = prior.filter(|entry| entry.request == fingerprint);
                if let Some(entry) = duplicate {
                    (entry.clone(), None)
                } else {
                    let source_key = (retry_environment.unwrap_or_else(|| key.0.clone()), key.1.clone());
                    let source = table.entries.get(&source_key);
                    let retry = match (source, retry_of.as_deref()) {
                        (None, None) if prior.is_none() && source_key == key => None,
                        (Some(entry), Some(previous)) if (source_key == key || prior.is_none())
                            && environment_operation.as_deref() == Some("exec")
                            && previous != attempt_id && !entry.cancel.is_cancelled()
                            && entry.terminal.lock().unwrap().as_ref().is_some_and(|terminal| {
                                let blocked = &terminal.meta["effect_blocked"];
                                blocked["attempt_id"] == previous && blocked["retryable"] == true
                            }) => {
                                body = entry.stdin.lock().unwrap().clone();
                                Some(entry.clone())
                            },
                        _ => return reject(&mut stream, &"operation identity reused or attempt is not retryable"),
                    };
                    let Table { entries, seen, .. } = &mut *table;
                    let seen = seen.entry(key.0.clone()).or_default();
                    if seen.get(&request_id).is_some() {
                        return send(
                            &mut stream,
                            &json!({"event":"rejected","reason":"request identity already used in Environment"}),
                        );
                    }
                    if let Some(reason) = seen.admission_error(&request_id) {
                        return send(&mut stream, &json!({"event":"rejected","reason":reason}));
                    }
                    let cancel = CancelHandle::default();
                    let admission =
                        match runtime.admit_execution(context, Some(generation), &cancel) {
                            Ok(admission) => admission,
                            Err(error) => {
                                return send(
                                    &mut stream,
                                    &json!({"event":"rejected","reason":error.to_string()}),
                                );
                            }
                        };
                    entries.retain(|(environment, _), entry| {
                        environment != &key.0 || seen.get(&entry.id).is_some()
                    });
                    seen.insert(request_id.clone(), (fingerprint, false));
                    if let Some(previous) = retry {
                        if let Some((_, complete)) = table.seen.get_mut(&source_key.0).and_then(|seen| seen.get_mut(&previous.id)) {
                            *complete = true;
                        }
                        *previous.stdin.lock().unwrap() = None;
                        *previous.terminal.lock().unwrap() = Some(json!({"event":"rejected","reason":"blocked attempt retired for retry"}).into());
                    }
                    let entry = Arc::new(Entry {
                        output: Mutex::new(None),
                        id: request_id,
                        request: fingerprint,
                        stdin: Mutex::new(if environment_operation.as_deref() == Some("exec") { body.clone() } else { None }),
                        cancel,
                        terminal: Mutex::new(None),
                        ready: Condvar::new(),
                    });
                    let action_id = key.1.clone();
                    let weak = Arc::downgrade(&entry);
                    let output_attempt = attempt_id.clone();
                    entry.cancel.observe_output(move |message| {
                        if let Some(entry) = weak.upgrade() {
                            let _terminal = entry.terminal.lock().unwrap();
                            let mut output = entry.output.lock().unwrap();
                            if output.is_none() {
                                *output = Some(Replay {
                                    file: Arc::new(tempfile::tempfile()?),
                                    length: 0,
                                });
                            }
                            let event = Message {
                                meta: json!({"event":"output","attempt_id":output_attempt,"value":message.meta}),
                                body: message.body,
                            };
                            output.as_mut().unwrap().append(&event)?;
                            entry.ready.notify_all();
                        }
                        Ok(())
                    });
                    table.entries.insert(key.clone(), entry.clone());
                    (entry, Some((admission, action_id)))
                }
            };
            if let Some((admission, action_id)) = admission {
                let entry = entry.clone();
                let trace_context = crate::telemetry::current();
                std::thread::spawn(move || {
                    let span = tracing::info_span!(target: "ascout_otel", "ascout.runtime.tool_execute", result = tracing::field::Empty);
                    crate::telemetry::parent(&span, trace_context);
                    let _entered = span.enter();
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            if let Some(operation) = environment_operation {
                                runtime.execute_admitted(
                                    admission,
                                    BackendAction::EnvironmentOperation { operation: &operation, arguments: &Message { meta: arguments, body } },
                                ).and_then(BackendActionResult::into_environment).map(|mut message| {
                                    message.meta["event"] = "terminal".into();
                                    message.meta["status"] = "succeeded".into();
                                    message
                                })
                            } else {
                                runtime.execute_admitted(admission, BackendAction::InvokeTool { name: &tool, arguments: &arguments })
                                    .and_then(BackendActionResult::into_tool)
                                    .and_then(|execution| {
                                        let output = execution.single_output().ok_or_else(|| BackendError::new("ambiguous backend output"))?;
                                        let encode = || -> std::io::Result<Message> {
                                            let mut spool = tempfile::tempfile()?;
                                            spool.write_all(output.stdout.as_bytes())?;
                                            spool.write_all(output.stderr.as_bytes())?;
                                            let length = spool.metadata()?.len();
                                            Ok(Message {
                                                meta: json!({"event":"terminal","status":"succeeded","body_kind":"business_output","stdout_length":output.stdout.len(),"exit_code":output.exit_code}),
                                                body: Some(Body::file(spool, 0, length)),
                                            })
                                        };
                                        encode().map_err(|error| BackendError::new(error.to_string()))
                                    })
                            }
                    }))
                    .unwrap_or_else(|_| Err(BackendError::new("backend panicked during execution")));
                    let mut terminal = result.unwrap_or_else(|error| {
                        json!({"event":"terminal","status":if error.cancelled { "cancelled" } else if error.error_category == "timed_out" { "timed_out" } else { "failed" },"error_category":error.error_category,"reason":error.to_string()}).into()
                    });
                    terminal.meta["action_id"] = json!(action_id);
                    terminal.meta["attempt_id"] = json!(attempt_id);
                    if let Some(block) = terminal.meta.get_mut("effect_blocked").filter(|block| block.is_object()) {
                        block["action_id"] = json!(action_id);
                        block["attempt_id"] = json!(attempt_id);
                        terminal.meta["status"] = json!("failed");
                        terminal.meta["error_category"] = json!("permission_denied");
                        terminal.meta["reason"] = json!("Filesystem execution blocked by policy");
                    }
                    if let Some(status @ ("succeeded" | "cancelled" | "timed_out" | "failed")) =
                        terminal.meta["status"].as_str()
                    {
                        span.record("result", status);
                        if matches!(status, "timed_out" | "failed") {
                            crate::telemetry::finish(&span, &Err::<(), _>(()));
                        }
                    }
                    if terminal.meta["effect_blocked"]["retryable"] != true {
                        *entry.stdin.lock().unwrap() = None;
                    }
                    *entry.terminal.lock().unwrap() = Some(terminal);
                    entry.ready.notify_all();
                });
            }
            send(&mut stream, &json!({"event":"accepted"}))?;
            let mut cursor = 0;
            loop {
                let (output, terminal) = {
                    let terminal = entry
                        .ready
                        .wait_while(entry.terminal.lock().unwrap(), |terminal| {
                            terminal.is_none()
                                && entry
                                    .output
                                    .lock()
                                    .unwrap()
                                    .as_ref()
                                    .is_none_or(|output| output.length == cursor)
                        })
                        .unwrap();
                    let output = entry.output.lock().unwrap().as_ref().and_then(|output| {
                        (output.length > cursor).then(|| Body::File {
                            file: output.file.clone(),
                            offset: cursor,
                            len: output.length - cursor,
                        })
                    });
                    (output, terminal.clone())
                };
                if let Some(output) = output {
                    if std::io::copy(&mut output.reader(), &mut stream)? != output.len() {
                        return Err(wire::invalid("incomplete cached output"));
                    }
                    cursor += output.len();
                }
                if let Some(terminal) = terminal {
                    return terminal.write(&mut stream);
                }
            }
        }
        Request::Cancel { .. } => {
            let entry = {
                let table = entries.lock().unwrap();
                table.entries.get(&key).map(|entry| {
                    entry.cancel.cancel();
                    entry.clone()
                })
            };
            let Some(entry) = entry else {
                return send(
                    &mut stream,
                    &json!({"event":"rejected","reason":"unknown operation"}),
                );
            };
            let terminal = entry
                .ready
                .wait_while(entry.terminal.lock().unwrap(), |value| value.is_none())
                .unwrap();
            // The execute connection carries the output and result. Cancel only acknowledges terminal status.
            let mut receipt = terminal.as_ref().unwrap().meta.clone();
            for field in [
                "value",
                "exit_code",
                "body_kind",
                "stdout_length",
                "subcommands",
                "subcommands_truncated",
                "action_writes",
            ] {
                receipt.as_object_mut().unwrap().remove(field);
            }
            drop(terminal);
            send(&mut stream, &receipt)
        }
        Request::Confirm { .. } => {
            let mut table = entries.lock().unwrap();
            let Some(entry) = table.entries.get(&key).cloned() else {
                return send(
                    &mut stream,
                    &json!({"event":"rejected","reason":"unknown operation"}),
                );
            };
            if entry.terminal.lock().unwrap().is_none() {
                return send(
                    &mut stream,
                    &json!({"event":"rejected","reason":"operation is not terminal"}),
                );
            }
            *entry.terminal.lock().unwrap() = Some(
                json!({"event":"rejected","reason":"operation already confirmed; result released"})
                    .into(),
            );
            *entry.output.lock().unwrap() = None;
            *entry.stdin.lock().unwrap() = None;
            if let Some((_, complete)) = table
                .seen
                .get_mut(&key.0)
                .and_then(|seen| seen.get_mut(&entry.id))
            {
                *complete = true;
            }
            // Keep the bounded identity tombstone: confirmation must not permit replay.
            send(&mut stream, &json!({"event":"confirmed"}))
        }
    }
}
