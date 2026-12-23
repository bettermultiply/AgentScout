use super::interaction::Interaction;
use super::session::{self, Prepared, Session};
use super::policy_eval::{Capture, EvidenceWriter, SettlementTrace};
use super::{ControlActions, ControlResult, SpeculationCoordinator};
use super::{Operation, Runtime, RuntimeCapabilities, RuntimeExecutionState, SpeculativeTree};
use crate::control_plane::gateway::agent::protocol::{ActionKind, AgentCommand, AgentMessage};
use crate::control_plane::gateway::{
    agent,
    ui::{self, Request},
};
use crate::control_plane::ledger::Ledger;
use crate::control_plane::observation::ObservationContent;
use crate::control_plane::policy::{CompiledPolicy, PolicyEngine};
use crate::control_plane::speculative_tree::TreeEvent;
use crate::control_plane::system_log::SystemLog;
use crate::control_plane::ui_projection::UiProjection;
use crate::protocol::contract::{AgentLaunch, OperationResult};
use crate::telemetry::{self, Carrier};
use opentelemetry::{Context, trace::TraceContextExt};
use tracing_opentelemetry::OpenTelemetrySpanExt;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc,
};
use std::thread;
use std::time::{Duration, Instant};

pub fn runtime_call(
    runtime: &dyn Runtime,
    environment: &str,
    operation: Operation,
) -> Result<crate::protocol::contract::OperationResult, Box<dyn std::error::Error>> {
    let result = runtime.call(environment, operation)?;
    if result.status != crate::protocol::contract::ResultStatus::Completed {
        return Err(format!("Runtime request failed: {:?}", result.reason).into());
    }
    Ok(result)
}

fn runtime_cleanup(
    runtime: &dyn Runtime,
    environment: &str,
    branch: &str,
    tree: &mut SpeculativeTree,
) -> Result<(), Box<dyn std::error::Error>> {
    tree.record_runtime_state(branch, RuntimeExecutionState::CleanupRequested)?;
    if let Err(error) = runtime_call(runtime, environment, Operation::CleanupEnvironment) {
        tree.record_runtime_state(branch, RuntimeExecutionState::Failed)?;
        return Err(error);
    }
    tree.record_runtime_state(branch, RuntimeExecutionState::Cleaned)?;
    Ok(())
}

pub fn cleanup(
    runtime: &dyn Runtime,
    _capabilities: &RuntimeCapabilities,
    tree: &mut SpeculativeTree,
) -> Result<(), Box<dyn std::error::Error>> {
    if tree.task_finishing() || tree.authority_branch_id.is_none() {
        return Ok(());
    }
    {
        let ids: Vec<_> = tree
            .branches
            .values()
            .filter(|branch| branch.execution_state.runtime != RuntimeExecutionState::Cleaned)
            .map(|branch| branch.branch_id.clone())
            .collect();
        let mut failures = Vec::new();
        for id in ids {
            let Some(environment) = tree
                .branches
                .get(&id)
                .and_then(|branch| branch.environment_id.clone())
            else {
                continue;
            };
            if let Err(error) = runtime_cleanup(runtime, &environment, &id, tree) {
                failures.push(format!("{id}: {error}"));
            }
        }
        let deferred_envs: Vec<String> = tree
            .chances
            .values_mut()
            .filter_map(|c| c.deferred_fork_env_id.take())
            .collect();
        for env_id in deferred_envs {
            if let Err(error) = runtime_call(runtime, &env_id, Operation::CleanupEnvironment) {
                failures.push(format!("deferred_fork {env_id}: {error}"));
            }
        }
        if !failures.is_empty() {
            return Err(failures.join("; ").into());
        }
    }
    Ok(())
}

pub struct CompletedEvidence(Capture, SettlementTrace);

pub enum Event {
    Interaction(Request, mpsc::Sender<Result<(), String>>),
    Agent(io::Result<Option<AgentMessage>>, Option<Carrier>),
    Request(Request),
    Completed(u64, Result<ControlResult, String>, Vec<Value>, Option<Box<CompletedEvidence>>),
    Materialized(Result<OperationResult, String>),
    Delivered(AgentCommand, io::Result<()>),
    ActionEffectResolution(AgentCommand),
    Timer,
}

pub enum PresentationUpdate<'a> {
    Fork {
        parent: &'a str,
        child: &'a str,
    },
    Output {
        branch_id: &'a str,
        text: &'a str,
    },
    SessionHistory {
        branch_id: &'a str,
        entries: &'a [Value],
    },
    Transcript {
        branch_id: &'a str,
        entry: &'a Value,
    },
    InputStatus {
        sequence: u64,
        ready: bool,
        error: Option<&'a str>,
    },
}

pub trait PresentationUpdates {
    fn update(&self, update: PresentationUpdate<'_>);
}

pub fn ui_connection(projection: UiProjection, events: mpsc::Sender<Event>) -> ui::Connection {
    ui::Connection::new(projection, move |request| {
        let disconnected = || "Control plane disconnected".to_string();
        if matches!(
            request,
            Request::UiPromptAnswer { .. } | Request::GetCommands { .. }
        ) {
            let (reply, receiver) = mpsc::channel();
            events
                .send(Event::Interaction(request, reply))
                .map_err(|_| disconnected())?;
            receiver.recv().map_err(|_| disconnected())?
        } else {
            events
                .send(Event::Request(request))
                .map_err(|_| disconnected())
        }
    })
}

pub fn execute<Guard>(
    prepared: Prepared,
    ledger: Ledger,
    system_log: &SystemLog,
    presentation: &dyn PresentationUpdates,
    runtime: &dyn Runtime,
    capabilities: &RuntimeCapabilities,
    launch: AgentLaunch,
    listener: &agent::Listener,
    channel: (mpsc::Sender<Event>, mpsc::Receiver<Event>),
    before_run: impl FnOnce() -> Result<Guard, Box<dyn std::error::Error>>,
) -> Vec<String> {
    let Prepared {
        run_dir,
        driver_id,
        mut tree,
        policy,
        engine,
        policy_record,
        policy_evidence,
        ..
    } = prepared;
    let mut execution = Execution::new(
        ledger,
        &tree,
        &driver_id,
        system_log,
        presentation,
    );
    let result = (|| {
        let context = execution.trace_context.clone().attach();
        let (mut connection, commands) =
            execution.connect(&mut tree, runtime, launch, listener, &policy, capabilities)?;
        let coordinator = SpeculationCoordinator::with_provider(connection.model_channel());
        drop(context);
        policy_record.save(&run_dir)?;
        let _guard = before_run()?;
        let evidence_log = system_log.clone();
        let evidence_run = tree.run_id().to_owned();
        execution.policy_evidence = EvidenceWriter::start(&run_dir, &policy, policy_evidence,
            move |error| {
                let message = format!("incomplete: {error}");
                if let Err(log_error) = evidence_log.write("WARN", "policy-evidence", Some(&evidence_run), &message) {
                    eprintln!("Policy evidence {message}; logging failed: {log_error}");
                }
            })
            .inspect_err(|error| eprintln!("Policy evidence incomplete: {error}"))
            .ok().flatten();
        execution.run(
            &mut connection,
            &mut tree,
            &policy,
            &engine,
            coordinator,
            runtime,
            capabilities,
            channel,
            commands,
        )
    })();
    execution.finish(runtime, capabilities, &mut tree, result)
}

pub struct Execution<'a> {
    ledger: Ledger,
    system_log: &'a SystemLog,
    presentation: &'a dyn PresentationUpdates,
    run_id: String,
    last_status: Option<ObservationContent>,
    trace: Option<tracing::Span>,
    trace_context: Context,
    interaction: Interaction,
    action_starts: BTreeMap<(String, String), (u64, String)>,
    policy_evidence: Option<EvidenceWriter>,
}

impl<'a> Execution<'a> {
    pub fn new(
        mut ledger: Ledger,
        tree: &SpeculativeTree,
        driver_id: &str,
        system_log: &'a SystemLog,
        presentation: &'a dyn PresentationUpdates,
    ) -> Self {
        ledger.set_system_log(system_log.clone());
        let run_id = tree.run_id().to_owned();
        if let Err(error) = ledger.record(json!({
            "source": "control_plane",
            "message": "run_metadata",
            "task_id": tree.execution_id(),
            "driver": driver_id,
            "run_id": run_id,
            "workspace_path": tree.workspace(),
        })) {
            system_log.history_failure(&run_id, &format!("record append failed: {error}"));
        }
        let last_status = ledger.reader().read_saved_after(0).ok().and_then(|events| {
            events
                .into_iter()
                .rev()
                .map(|event| event.content)
                .find(|content| matches!(content, ObservationContent::RunStatus { .. }))
        });
        Self {
            ledger,
            system_log,
            presentation,
            run_id,
            last_status,
            trace: None,
            trace_context: Context::new(),
            interaction: Interaction::default(),
            action_starts: BTreeMap::new(),
            policy_evidence: None,
        }
    }

    fn start_trace(&mut self) {
        let span = tracing::info_span!(target: "ascout_otel", "ascout.task", result = tracing::field::Empty);
        self.trace_context = span.context();
        self.trace = Some(span);
    }

    pub fn connect(
        &mut self,
        tree: &mut SpeculativeTree,
        runtime: &dyn Runtime,
        launch: AgentLaunch,
        listener: &agent::Listener,
        policy: &CompiledPolicy,
        capabilities: &RuntimeCapabilities,
    ) -> Result<(agent::Connection, Vec<AgentCommand>), Box<dyn std::error::Error>> {
        let command = session::start(tree, runtime, launch, policy, capabilities)?;
        let connection = listener.accept("agent", Duration::from_secs(30), policy.has_speculation_rules())?;
        policy.confirm_models(&connection.models)?;
        let commands = session::connected(tree, policy, capabilities, command)?;
        let _ = self.flush_observations(tree);
        let _ = self.publish(tree.execution_id(), false, false, "Starting Agent session…", None, &[]);
        Ok((connection, commands))
    }

    pub fn finish(
        &mut self,
        runtime: &dyn Runtime,
        capabilities: &RuntimeCapabilities,
        tree: &mut SpeculativeTree,
        result: Result<(), Box<dyn std::error::Error>>,
    ) -> Vec<String> {
        if let Some(span) = self.trace.take() {
            span.record("result", if result.is_err() { "failed" } else { "stopped" });
            telemetry::finish(&span, &result);
        }
        let _context = self.trace_context.clone().attach();
        let runtime_result = cleanup(runtime, capabilities, tree);
        let mut observation_result = self.flush_observations(tree);
        let task_id = tree.execution_id();
        let error = match &self.last_status {
            Some(ObservationContent::RunStatus { error, .. }) => error.clone(),
            _ => None,
        };
        observation_result = observation_result.and(self.publish(task_id, false, false, "Stopped", error.as_deref(), &[]));
        observation_result = observation_result.and(self.append_observation(
            task_id,
            ObservationContent::RunStatus {
                ready: false,
                running: false,
                notice: "Control plane disconnected".into(),
                error,
                connected: false,
                materialization_conflicts: Vec::new(),
            },
        ));
        self.ledger.disconnect_readers();
        let mut errors = Vec::new();
        if let Err(error) = observation_result {
            errors.push(format!("Observation history incomplete: {error}"));
        }
        if let Err(error) = result {
            errors.push(format!("Agent execution/shutdown: {error}"));
        }
        if let Err(error) = runtime_result {
            errors.push(format!("Runtime cleanup: {error}"));
        }
        errors
    }

    fn append_observation(&mut self, task_id: &str, content: ObservationContent) -> io::Result<()> {
        self.ledger
            .append_observation(task_id, content)
            .inspect_err(|error| {
                self.system_log
                    .history_failure(&self.run_id, &format!("observation append failed: {error}"));
            })
    }

    fn observe(&mut self, task_id: &str, content: ObservationContent) {
        let _ = self.append_observation(task_id, content);
    }

    fn publish(
        &mut self,
        task_id: &str,
        ready: bool,
        running: bool,
        notice: &str,
        error: Option<&str>,
        conflicts: &[crate::protocol::contract::MaterializationConflict],
    ) -> io::Result<()> {
        if matches!(&self.last_status, Some(ObservationContent::RunStatus {
            ready: previous_ready, running: previous_running, notice: previous_notice, error: previous_error,
            connected: true, materialization_conflicts: previous_conflicts,
        }) if (ready, running, notice, error, conflicts) == (*previous_ready, *previous_running, previous_notice.as_str(), previous_error.as_deref(), previous_conflicts.as_slice()))
        {
            return Ok(());
        }
        let status = ObservationContent::RunStatus {
            ready,
            running,
            notice: notice.into(),
            error: error.map(str::to_owned),
            connected: true,
            materialization_conflicts: conflicts.to_vec(),
        };
        self.append_observation(task_id, status.clone())?;
        self.last_status = Some(status);
        Ok(())
    }

    fn flush_observations(&mut self, tree: &mut SpeculativeTree) -> io::Result<()> {
        let mut failure = None;
        project_tree_events(tree, &mut self.interaction);
        for content in self.interaction.drain_observations() {
            if let Err(error) = self.append_observation(tree.execution_id(), content) {
                failure.get_or_insert(error);
            }
        }
        failure.map_or(Ok(()), Err)
    }

    fn interaction_request(
        &mut self,
        tree: &mut SpeculativeTree,
        request: Request,
    ) -> io::Result<Option<AgentCommand>> {
        project_tree_events(tree, &mut self.interaction);
        match request {
            Request::UiPromptAnswer {
                prompt_id,
                answer,
                cancelled,
            } => self
                .interaction
                .answer_ui_prompt(tree, prompt_id, answer, cancelled)
                .map(Some),
            Request::GetCommands { request_id } => self
                .interaction
                .get_commands(tree, request_id)
                .map(|()| None),
            _ => Err(io::Error::other("Invalid interaction request")),
        }
    }

    fn agent_observation(&mut self, task_id: &str, message: &AgentMessage) {
        let update = match message {
            AgentMessage::Output {
                branch_id, text, ..
            } => Some((branch_id, PresentationUpdate::Output { branch_id, text })),
            AgentMessage::SessionHistory { branch_id, entries } => Some((
                branch_id,
                PresentationUpdate::SessionHistory { branch_id, entries },
            )),
            AgentMessage::Transcript {
                branch_id, entry, ..
            } => Some((
                branch_id,
                PresentationUpdate::Transcript { branch_id, entry },
            )),
            _ => None,
        };
        if let Some((branch_id, update)) = update {
            self.presentation.update(update);
            self.observe(
                task_id,
                ObservationContent::ConversationUpdated {
                    branch_id: branch_id.clone(),
                },
            );
            return;
        }
        let content = match message {
            AgentMessage::ActionStarted {
                branch_id,
                action_id,
                action_kind,
                name,
                timestamp_ms,
                ..
            } => {
                self.action_starts.insert(
                    (branch_id.clone(), action_id.clone()),
                    (*timestamp_ms, name.clone()),
                );
                Some(ObservationContent::ActionStarted {
                    branch_id: branch_id.clone(),
                    action_id: action_id.clone(),
                    action_kind: *action_kind,
                    name: name.clone(),
                    timestamp_ms: *timestamp_ms,
                })
            }
            AgentMessage::Usage {
                branch_id,
                action_id,
                request_id,
                status,
                synthetic,
                model,
                usage,
                started_at_ms,
                finished_at_ms,
                ..
            } => Some(ObservationContent::ModelUsage {
                branch_id: branch_id.clone(),
                action_id: action_id.clone(),
                request_id: request_id.clone(),
                status: *status,
                synthetic: *synthetic,
                model: model.clone(),
                input_tokens: usage["input"].as_u64(),
                output_tokens: usage["output"].as_u64(),
                cache_read_tokens: usage["cacheRead"].as_u64(),
                cache_write_tokens: usage["cacheWrite"].as_u64(),
                total_tokens: usage["totalTokens"].as_u64(),
                cost: usage["cost"]["total"].as_f64(),
                started_at_ms: Some(*started_at_ms),
                finished_at_ms: Some(*finished_at_ms),
                duration_ms: finished_at_ms.checked_sub(*started_at_ms),
            }),
            AgentMessage::ActionFinished {
                branch_id,
                action_id,
                action_kind: ActionKind::ToolExecution,
                status,
                timestamp_ms,
                ..
            } => {
                let start = self
                    .action_starts
                    .remove(&(branch_id.clone(), action_id.clone()));
                let started_at_ms = start.as_ref().map(|(timestamp, _)| *timestamp);
                let tool_name = start.map(|(_, name)| name);
                Some(ObservationContent::ToolFinished {
                    branch_id: branch_id.clone(),
                    action_id: action_id.clone(),
                    tool_name,
                    status: *status,
                    started_at_ms,
                    finished_at_ms: Some(*timestamp_ms),
                    duration_ms: started_at_ms.and_then(|start| timestamp_ms.checked_sub(start)),
                })
            }
            AgentMessage::ActionFinished {
                branch_id,
                action_id,
                action_kind: ActionKind::ModelInference,
                status,
                timestamp_ms,
                ..
            } => {
                self.action_starts
                    .remove(&(branch_id.clone(), action_id.clone()));
                Some(ObservationContent::ModelFinished {
                    branch_id: branch_id.clone(),
                    action_id: action_id.clone(),
                    status: *status,
                    timestamp_ms: *timestamp_ms,
                })
            }
            AgentMessage::ActionFinished {
                branch_id,
                action_id,
                ..
            } => {
                self.action_starts
                    .remove(&(branch_id.clone(), action_id.clone()));
                None
            }
            _ => None,
        };
        if let Some(content) = content {
            self.observe(task_id, content);
        }
    }
}

pub(crate) fn project_tree_events(tree: &mut SpeculativeTree, interaction: &mut Interaction) {
    for event in tree.drain_events() {
        match event {
            TreeEvent::Observation(content) => {
                let authority = match &content {
                    ObservationContent::AuthorityChanged { branch_id, .. } => Some(branch_id.clone()),
                    _ => None,
                };
                interaction.observations.push(content);
                if let Some(branch_id) = authority {
                    interaction.reveal_prompts(&branch_id);
                }
            }
            TreeEvent::FullPromotion { branch_id } => {
                interaction.full_promotions.push(branch_id);
            }
            TreeEvent::SessionInterrupted { branch_id, reason } => {
                interaction.cancel_ui_prompts(branch_id.as_deref(), reason);
            }
            TreeEvent::AuthorityToolOutcome {
                branch_id,
                action_id,
                evidence,
            } => {
                interaction
                    .observations
                    .extend(nle_map_action(branch_id, action_id, &evidence));
            }
        }
    }
}

fn nle_map_action(
    branch_id: String,
    action_id: String,
    evidence: &Value,
) -> Option<ObservationContent> {
    let action = evidence.get("action")?.as_u64()?;
    let before = evidence.get("before")?;
    let after = evidence.get("after")?;
    let public_observation = |observation: &Value| {
        let chars = observation.get("chars")?.as_array()?;
        let blstats = observation.get("blstats")?.as_array()?;
        if !chars.iter().all(Value::is_string) || !blstats.iter().all(Value::is_number) {
            return None;
        }
        let mut value = serde_json::Map::new();
        value.insert("chars".into(), Value::Array(chars.clone()));
        value.insert("blstats".into(), Value::Array(blstats.clone()));
        if let Some(message) = observation.get("message").and_then(Value::as_str) {
            value.insert("message".into(), Value::String(message.into()));
        }
        Some(Value::Object(value))
    };
    Some(ObservationContent::NleMapAction {
        branch_id,
        action_id,
        action,
        before: public_observation(before)?,
        after: public_observation(after)?,
    })
}

struct Task<'a, 'b> {
    tree: &'a mut SpeculativeTree,
    connection: &'a mut agent::Connection,
    capabilities: &'a RuntimeCapabilities,
    execution: &'a mut Execution<'b>,
    started: Instant,
    draining: bool,
    delivery_failed: bool,
    control: Session,
    promotions: std::collections::HashMap<String, u64>,
    first_writes: std::collections::HashSet<(String, String)>,
    task_start: Option<(u64, String)>,
}

impl<'a> Task<'a, '_> {
    fn next_event(&self, receiver: &mpsc::Receiver<Event>) -> io::Result<Event> {
        let disconnected = || io::Error::other("Control event channel disconnected");
        let tree_wait = self.tree.next_deadline().map(|deadline| Duration::from_millis(deadline.saturating_sub(now_ms())));
        match tree_wait {
            Some(wait) => match receiver.recv_timeout(wait) {
                Ok(event) => Ok(event),
                Err(mpsc::RecvTimeoutError::Timeout) => Ok(Event::Timer),
                Err(mpsc::RecvTimeoutError::Disconnected) => Err(disconnected()),
            },
            None => receiver.recv().map_err(|_| disconnected()),
        }
    }

    fn record_runtime_updates(&mut self, runtime: &dyn Runtime) -> io::Result<ControlActions> {
        let mut combined = ControlActions::default();
        for error in runtime.drain_delivery_errors() {
            self.execution.system_log.write(
                "ERROR",
                "runtime",
                Some(self.tree.run_id()),
                &error,
            )?;
        }
        for event in runtime.drain_events() {
            match &event.payload {
                crate::protocol::contract::EventPayload::FirstWrite { identity, .. } => {
                    if !self.first_writes.insert((event.environment_id.clone(), identity.action_id.clone())) {
                        continue;
                    }
                }
                crate::protocol::contract::EventPayload::ForkPointReached { identity, forked_env_id } => {
                    let branch_id = if identity.branch_id.is_empty() {
                        self.tree
                            .branch_id_for_environment(&event.environment_id)
                            .unwrap_or("")
                            .to_owned()
                    } else {
                        identity.branch_id.clone()
                    };
                    let triggered = self.tree.on_fork_point_reached(
                        &branch_id,
                        &identity.action_id,
                        forked_env_id.clone(),
                    )?;
                    let progressed = self.progress(triggered)?;
                    combined.commands.extend(progressed.commands);
                    combined.operations.extend(progressed.operations);
                    combined.records.extend(progressed.records);
                }
                _ => {}
            }
            self.record(json!({"source":"runtime","message":"runtime_event","event":event}))?;
        }
        Ok(combined)
    }

    fn trace_prompts(&mut self, commands: &[AgentCommand]) -> io::Result<()> {
        for command in commands {
            if let AgentCommand::Prompt { branch_id, prompt } = command {
                if self.tree.task_end_trace.is_some() {
                    self.tree.task_end_trace = Some(Default::default());
                    self.task_start = Some((now_ms(), super::controller::summary(prompt).into()));
                }
                self.execution.start_trace();
                let mut row = json!({"message":"task_started","task_id":self.tree.execution_id(),"branch_id":branch_id});
                let span = self.execution.trace_context.span();
                if span.span_context().is_valid() {
                    row["trace_id"] = json!(span.span_context().trace_id().to_string());
                }
                self.execution.ledger.record_durable(row)?;
            }
        }
        Ok(())
    }

    fn spawn_operations<'scope>(
        &self,
        scope: &'scope thread::Scope<'scope, '_>,
        events: &mpsc::Sender<Event>,
        coordinator: &SpeculationCoordinator,
        policy: &'scope CompiledPolicy,
        engine: &'scope PolicyEngine,
        runtime: &'scope dyn Runtime,
        incoming: Option<&Context>,
        operations: Vec<(u64, super::ControlOperation)>,
    ) where
        'a: 'scope,
    {
        let capabilities = self.capabilities;
        for (id, operation) in operations {
            let at_ms = now_ms();
            let evidence = self.execution.policy_evidence.as_ref()
                .and_then(|writer| writer.capture(self.tree, &operation, id, at_ms));
            let prepared = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                SpeculationCoordinator::prepare(self.tree, policy, capabilities, &operation, at_ms)
            }))
            .unwrap_or_else(|_| Err("Control operation preparation panicked".into()));
            let task_id = self.tree.execution_id().to_owned();
            let run_id = self.tree.run_id().to_owned();
            let mut coordinator = coordinator.clone();
            let sender = events.clone();
            let context = incoming
                .filter(|context| context.has_active_span())
                .cloned()
                .unwrap_or_else(telemetry::current);
            scope.spawn(move || {
                let _context = context.attach();
                let span = tracing::info_span!(target: "ascout_otel", "ascout.control.operation");
                telemetry::parent(&span, telemetry::current());
                let _entered = span.enter();
                if evidence.as_ref().is_some_and(Capture::has_scene) {
                    *coordinator.settlement_trace.borrow_mut() = Some(SettlementTrace::default());
                }
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    prepared.and_then(|operation| {
                        coordinator.perform(policy, engine, runtime, operation)
                    })
                }))
                .unwrap_or_else(|_| Err("Control operation panicked".into()));
                let mut phase_timings = coordinator.take_phase_timings();
                for timing in &mut phase_timings {
                    timing["task_id"] = json!(task_id);
                    timing["run_id"] = json!(run_id);
                }
                telemetry::finish(&span, &result);
                let evidence = evidence.map(|capture| {
                    let mut trace = coordinator.settlement_trace.take().unwrap_or_default();
                    trace.finish(&result);
                    Box::new(CompletedEvidence(capture, trace))
                });
                let _ = sender.send(Event::Completed(id, result, phase_timings, evidence));
            });
        }
    }

    fn dispatch_task_end<'scope>(
        &mut self,
        scope: &'scope thread::Scope<'scope, '_>,
        policy: &'scope CompiledPolicy,
        engine: &'scope PolicyEngine,
        outcome: &str,
        reason: Option<&str>,
    ) {
        let Some((started, prompt)) = self.task_start.take() else { return };
        let decision = crate::control_plane::policy::Decision::OnTaskEnd;
        if !policy.has_on_task_end() { return; }
        let payload = super::context::task_end(self.tree, policy, started, prompt, outcome, reason);
        let coordinator = SpeculationCoordinator::with_provider(self.connection.model_channel());
        let log = self.execution.system_log.clone();
        let run_id = self.tree.run_id().to_owned();
        scope.spawn(move || {
            if let Err(error) = coordinator.evaluate_inner(engine, policy, decision, None, &payload) {
                let _ = log.write("ERROR", "policy", Some(&run_id), &format!("on_task_end: {error}"));
            }
        });
    }

    fn settle<'scope>(
        &mut self,
        scope: &'scope thread::Scope<'scope, '_>,
        events: &mpsc::Sender<Event>,
        runtime: &'scope dyn Runtime,
        policy: &'scope CompiledPolicy,
        engine: &'scope PolicyEngine,
    ) -> io::Result<(Vec<AgentCommand>, bool, bool)> {
        if let Some((environment, resolution)) = self.tree.start_materialization() {
            self.flush_records()?;
            let sender = events.clone();
            let context = telemetry::current();
            scope.spawn(move || {
                let _context = context.attach();
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let result = runtime.call(&environment, Operation::MaterializeAuthority { resolution })
                        .map_err(|error| error.to_string())?;
                    if result.status == crate::protocol::contract::ResultStatus::Completed
                        || result.filesystem.as_ref().is_some_and(|fs| !fs.materialization_conflicts.is_empty())
                    {
                        Ok(result)
                    } else {
                        Err(result.reason.unwrap_or_else(|| "Runtime writeback failed".into()))
                    }
                }))
                .unwrap_or_else(|_| Err("Materialization panicked".into()));
                let _ = sender.send(Event::Materialized(result));
            });
        }
        let terminating = self.tree.task_terminating();
        let (commands, wake, result) = match self
            .tree
            .finish_materialization(self.control.input_error().is_some())?
        {
            Some((commands, wake, result)) => (commands, wake, Some(result)),
            None => (Vec::new(), false, None),
        };
        self.flush_records()?;
        match &result {
            Some(Ok(())) => {
                let reason = self.control.input_error().clone();
                let outcome = if reason.is_some() { "failed" } else if terminating { "aborted" } else { "completed" };
                self.dispatch_task_end(scope, policy, engine, outcome, reason.as_deref());
            }
            Some(Err(error)) => self.dispatch_task_end(scope, policy, engine, "failed", Some(error)),
            None => {}
        }
        self.control
            .update_task_notice(self.tree, result, terminating);
        let finish = !self.draining && self.tree.shutdown_ready()?;
        Ok((commands, wake, finish))
    }

    fn archive_branches(&mut self) -> io::Result<()> {
        loop {
            let ids = self.tree.evictable_branches();
            if ids.is_empty() {
                break;
            }
            for id in ids {
                let _ = self.execution.ledger.archive_branch(
                    self.tree.take_archivable_branch(&id)?,
                    self.tree.run_id(),
                    self.execution.system_log,
                );
            }
        }
        Ok(())
    }

    fn record(&mut self, mut value: Value) -> io::Result<()> {
        value["t_ms"] = json!(self.started.elapsed().as_millis() as u64);
        if value.get("task_id").is_none() {
            value["task_id"] = json!(self.tree.execution_id());
        }
        if let Err(error) = self.execution.ledger.record(value.clone()) {
            self.execution.system_log.history_failure(
                self.tree.run_id(),
                &format!("record append failed: {error}"),
            );
        }
        if value["message"] == "candidate_created"
            && let (Some(parent), Some(child)) =
                (value["parent"].as_str(), value["branch_id"].as_str())
        {
            self.execution
                .presentation
                .update(PresentationUpdate::Fork { parent, child });
            self.execution.observe(
                self.tree.execution_id(),
                ObservationContent::ConversationUpdated {
                    branch_id: child.into(),
                },
            );
        }
        Ok(())
    }

    fn progress(&mut self, actions: ControlActions) -> io::Result<ControlActions> {
        let interaction = &mut self.execution.interaction;
        self.control
            .progress(self.tree, self.capabilities, actions, |tree| {
                project_tree_events(tree, interaction);
                interaction.drain_ui_commands()
            })
    }

    fn handle(&mut self, event: Event) -> io::Result<Option<ControlActions>> {
        let mut actions = match event {
            Event::Interaction(request, reply) => {
                let result = self.execution.interaction_request(self.tree, request);
                match result {
                    Ok(command) => {
                        let _ = reply.send(Ok(()));
                        ControlActions {
                            commands: command.into_iter().collect(),
                            ..Default::default()
                        }
                    }
                    Err(error) => {
                        let _ = reply.send(Err(error.to_string()));
                        ControlActions::default()
                    }
                }
            }
            Event::Request(request) => self.control.request(self.tree, request)?,
            Event::Completed(id, result, timings, evidence) => {
                for timing in timings {
                    if timing["message"] == "policy_model_usage" {
                        self.tree.record_policy_model_usage(&timing["usage"]);
                    }
                    self.record(timing)?;
                }
                let actions = self.tree.complete_work(id, result)?;
                if (actions.settlement_applied || actions.settlement_partial)
                    && let (Some(writer), Some(evidence)) = (&mut self.execution.policy_evidence, evidence)
                {
                    let CompletedEvidence(capture, mut trace) = *evidence;
                    if actions.settlement_partial {
                        trace.stage("settlement_not_fully_applied", json!("candidate eligibility or available assets changed before application"));
                    }
                    writer.record(capture, trace, self.tree);
                }
                actions
            }
            Event::Materialized(result) => {
                self.tree.materialized(result);
                ControlActions::default()
            }
            Event::Delivered(command, result) => match result {
                Err(error) if error.kind() != io::ErrorKind::Interrupted => {
                    let commands = self.tree.delivery_failed(&command, error.to_string())?;
                    if self.tree.authority_failure().is_some() && !self.delivery_failed {
                        self.delivery_failed = true;
                        self.control.fail_and_exit(self.tree, &error)?
                    } else {
                        ControlActions {
                            commands,
                            ..Default::default()
                        }
                    }
                }
                _ => ControlActions::default(),
            },
            Event::Timer => ControlActions::default(),
            Event::ActionEffectResolution(command) => ControlActions { commands: vec![command], ..Default::default() },
            Event::Agent(message, _) => {
                let message = match message {
                    Ok(Some(message)) => message,
                    result => {
                        if self.draining {
                            return Ok(None);
                        }
                        let error = result.err().unwrap_or_else(|| {
                            io::Error::other("Agent disconnected; cleanup is not confirmed")
                        });
                        self.delivery_failed = true;
                        let actions = self.control.fail_and_exit(self.tree, &error)?;
                        return Ok(Some(self.progress(actions)?));
                    }
                };
                let actions = match &message {
                    AgentMessage::EffectWriteHeld { branch_id, promotion, .. } => {
                        if self.promotions.get(branch_id).copied().unwrap_or(0) == *promotion {
                            self.tree.hold_write_result(branch_id)?;
                        }
                        ControlActions::default()
                    }
                    AgentMessage::UiPromptRequested { .. }
                    | AgentMessage::UiPromptCancelled { .. }
                    | AgentMessage::UiNotification { .. }
                    | AgentMessage::CommandsListed { .. } => {
                        project_tree_events(self.tree, &mut self.execution.interaction);
                        ControlActions {
                            commands: self.execution.interaction.agent(self.tree, message.clone()),
                            ..Default::default()
                        }
                    }
                    _ => self.control.agent(self.tree, &message)?,
                };
                let _ = self.execution.flush_observations(self.tree);
                self.execution
                    .agent_observation(self.tree.execution_id(), &message);
                if !matches!(
                    message,
                    AgentMessage::Output { .. } | AgentMessage::SessionHistory { .. } | AgentMessage::ActionProgress { .. }
                ) {
                    let mut fact = serde_json::to_value(&message)?;
                    if let AgentMessage::Transcript { entry, .. } = &message {
                        if let Value::Object(fields) = &mut fact
                            && let Some(role) = entry.get("role").and_then(Value::as_str)
                        {
                            fields.insert("role".into(), json!(role));
                        }
                    }
                    fact["source"] = json!("agent_adapter");
                    self.record(fact)?;
                }
                actions
            }
        };
        actions = self.progress(actions)?;
        for branch_id in std::mem::take(&mut self.execution.interaction.full_promotions) {
            let promotion = self.promotions.entry(branch_id.clone()).or_default();
            *promotion += 1;
            actions.commands.push(AgentCommand::ReleaseWriteResults { branch_id, promotion: *promotion });
        }
        Ok(Some(actions))
    }

    fn flush_records(&mut self) -> io::Result<()> {
        for record in self.tree.drain_records() {
            if matches!(
                record["message"].as_str(),
                Some(
                    "materialization_started"
                        | "materialization_completed"
                        | "materialization_failed"
                        | "task_completed"
                )
            ) {
                if let Some(status) = record["status"].as_str()
                    && let Some(span) = self.execution.trace.take()
                {
                    span.record("result", status);
                    if status == "failed" {
                        telemetry::finish(&span, &Err::<(), _>(()));
                    }
                }
                self.record(record)?;
                continue;
            }
            if record["message"] == "feedback_conflict" {
                if let Err(error) = self.execution.system_log.write(
                    "ERROR",
                    "coordinator",
                    Some(self.tree.run_id()),
                    &record.to_string(),
                ) {
                    eprintln!("System log write failed: {error}; {record}");
                }
            }
            if let Err(error) = self.execution.ledger.record(record) {
                self.execution.system_log.history_failure(
                    self.tree.run_id(),
                    &format!("record append failed: {error}"),
                );
            }
        }
        Ok(())
    }

    fn publish(&mut self) -> io::Result<()> {
        let _ = self.execution.flush_observations(self.tree);
        self.flush_records()?;
        self.execution
            .presentation
            .update(PresentationUpdate::InputStatus {
                sequence: self.control.input_sequence(),
                ready: self.control.input_ready(self.tree),
                error: self.control.input_error().as_deref(),
            });
        let _ = self.execution.publish(
            self.tree.execution_id(),
            self.tree.authority_ready()
                && !self.tree.shutdown_requested()
                && self.tree.materialization_conflicts().is_empty(),
            self.tree.authority_running(),
            self.control.notice(),
            self.control.input_error().as_deref(),
            self.tree.materialization_conflicts(),
        );
        Ok(())
    }
}

impl Execution<'_> {
    pub fn run(
        &mut self,
        connection: &mut agent::Connection,
        tree: &mut SpeculativeTree,
        policy: &CompiledPolicy,
        engine: &PolicyEngine,
        mut coordinator: SpeculationCoordinator,
        runtime: &dyn Runtime,
        capabilities: &RuntimeCapabilities,
        channel: (mpsc::Sender<Event>, mpsc::Receiver<Event>),
        initial_commands: Vec<AgentCommand>,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let (events, receiver) = channel;
        let sender = events.clone();
        connection
            .receive(move |message, carrier| sender.send(Event::Agent(message, carrier)).is_ok())?;
        let mut writer = connection.delivery_writer()?;
        let (deliveries, delivery_queue) = mpsc::channel::<Delivery>();
        let mut pending_deliveries: Vec<(String, std::sync::Arc<AtomicBool>)> = Vec::new();
        tree.task_end_trace = policy.has_on_task_end().then(Default::default);
        let mut task = Task {
            tree,
            connection,
            capabilities,
            execution: self,
            started: Instant::now(),
            draining: false,
            delivery_failed: false,
            control: Session::new(),
            promotions: Default::default(),
            first_writes: Default::default(),
            task_start: None,
        };
        let result = thread::scope(|scope| {
            let completed = events.clone();
            scope.spawn(move || {
                while let Ok((command, cancellation, context)) = delivery_queue.recv() {
                    let _context = context.attach();
                    let result = writer.send_cancellable(command.clone(), &cancellation);
                    if completed.send(Event::Delivered(command, result)).is_err() {
                        break;
                    }
                }
            });
            let mut failure = None;
            let result = (|| -> io::Result<()> {
                task.publish()?;
                task.trace_prompts(&initial_commands)?;
                let mut outstanding = initial_commands.len();
                {
                    let _context = task.execution.trace_context.clone().attach();
                    queue_deliveries(&deliveries, &mut pending_deliveries, initial_commands)?;
                }
                loop {
                    let event = task.next_event(&receiver)?;
                    if let Event::Agent(Ok(Some(message @ AgentMessage::PhaseTiming { .. })), _) = &event {
                        let mut timing = serde_json::to_value(message)?;
                        timing["source"] = json!("agent_adapter");
                        timing["run_id"] = json!(task.tree.run_id());
                        task.record(timing)?;
                        continue;
                    }
                    if matches!(&event, Event::Delivered(..)) {
                        outstanding = outstanding.saturating_sub(1);
                    }
                    match &event {
                        Event::Request(Request::Shutdown) => coordinator.cancel(),
                        Event::Request(Request::Interrupt) if !task.tree.is_stopping() => {
                            coordinator.interrupt()
                        }
                        _ => {}
                    }
                    if matches!(
                        &event,
                        Event::Request(Request::Shutdown | Request::Interrupt)
                    ) {
                        for (_, token) in &pending_deliveries {
                            token.store(true, Ordering::Release);
                        }
                    }
                    let _context = task.execution.trace_context.clone().attach();
                    let incoming = match &event {
                        Event::Agent(_, Some(carrier)) => {
                            let context = carrier.context();
                            let expected = task.execution.trace_context.span();
                            let actual = context.span();
                            (actual.span_context().is_valid()
                                && actual.span_context().trace_id()
                                    == expected.span_context().trace_id())
                            .then_some(context)
                        }
                        _ => None,
                    };
                    if let Event::Agent(Ok(Some(AgentMessage::ActionEffectHeld {
                        branch_id, action_id, generation, effect, action_net_accesses, action_writes,
                    })), _) = event {
                        let input = SpeculationCoordinator::held_action_input(task.tree, policy, &branch_id,
                            json!({"kind":"action_effect_held","action_id":action_id,"generation":generation,
                                "effect":effect,"action_net_accesses":action_net_accesses,"action_writes":action_writes}));
                        let coordinator = coordinator.clone();
                        let events = events.clone();
                        scope.spawn(move || {
                            let resolution = coordinator.resolve_held_action(policy, engine, input);
                            let _ = events.send(Event::ActionEffectResolution(AgentCommand::ActionEffectResolution {
                                branch_id, action_id, generation, resolution,
                            }));
                        });
                        continue;
                    }
                    let checkpoint = task.tree.dispatch_checkpoint();
                    let handled = if let Some(context) =
                        incoming.as_ref().filter(|cx| cx.has_active_span())
                    {
                        let span =
                            tracing::info_span!(target: "ascout_otel", "ascout.agent.receive");
                        telemetry::parent(&span, context.clone());
                        span.in_scope(|| task.handle(event))
                    } else {
                        task.handle(event)
                    };
                    let mut cleanup = if handled.is_err() {
                        task.tree.discard_undispatched(checkpoint)
                    } else {
                        Vec::new()
                    };
                    let mut actions = match handled {
                        Ok(Some(actions)) => actions,
                        Ok(None) => break,
                        Err(error) if task.delivery_failed && !task.tree.is_stopping() => {
                            failure.get_or_insert(error);
                            ControlActions {
                                commands: task.tree.begin_shutdown()?,
                                ..Default::default()
                            }
                        }
                        Err(error) if !task.tree.is_stopping() => {
                            task.delivery_failed = true;
                            task.publish()?;
                            let actions = task.control.fail_and_exit(task.tree, &error)?;
                            failure = Some(error);
                            actions
                        }
                        Err(error) => {
                            task.publish()?;
                            return Err(error);
                        }
                    };
                    if !cleanup.is_empty() {
                        cleanup.append(&mut actions.commands);
                        actions.commands = cleanup;
                    }
                    let runtime_actions = task.record_runtime_updates(runtime)?;
                    actions.commands.extend(runtime_actions.commands);
                    actions.operations.extend(runtime_actions.operations);
                    actions.records.extend(runtime_actions.records);
                    task.publish()?;
                    task.trace_prompts(&actions.commands)?;
                    let _context = task.execution.trace_context.clone().attach();
                    outstanding += actions.commands.len();
                    queue_deliveries(&deliveries, &mut pending_deliveries, actions.commands)?;
                    for record in actions.records {
                        task.record(record)?;
                    }
                    task.spawn_operations(
                        scope,
                        &events,
                        &coordinator,
                        policy,
                        engine,
                        runtime,
                        incoming.as_ref(),
                        actions.operations,
                    );
                    let (commands, wake, finish) = task.settle(scope, &events, runtime, policy, engine)?;
                    outstanding += commands.len();
                    queue_deliveries(&deliveries, &mut pending_deliveries, commands)?;
                    if wake {
                        let _ = events.send(Event::Timer);
                    }
                    task.archive_branches()?;
                    if finish && outstanding == 0 {
                        task.connection.finish()?;
                        task.draining = true;
                    }
                    task.publish()?;
                }
                failure.map_or(Ok(()), Err)
            })();
            if let Err(error) = &result {
                task.dispatch_task_end(scope, policy, engine, "failed", Some(&error.to_string()));
            }
            coordinator.cancel();
            drop(deliveries);
            for (_, token) in &pending_deliveries {
                token.store(true, Ordering::Release);
            }
            task.connection.stop_receiving();
            result
        });
        let _ = task.execution.flush_observations(task.tree);
        let _ = task
            .execution
            .publish(task.tree.execution_id(), false, false, "Stopped", task.control.input_error().as_deref(), &[]);
        result.map_err(Into::into)
    }
}

type Delivery = (AgentCommand, std::sync::Arc<AtomicBool>, Context);

fn queue_deliveries(
    sender: &mpsc::Sender<Delivery>,
    pending: &mut Vec<(String, std::sync::Arc<AtomicBool>)>,
    commands: Vec<AgentCommand>,
) -> io::Result<()> {
    pending.retain(|(_, token)| std::sync::Arc::strong_count(token) > 1);
    for command in commands {
        let branch = command.branch_id();
        if matches!(
            &command,
            AgentCommand::Abort { .. }
                | AgentCommand::Discard { .. }
                | AgentCommand::Cleanup { .. }
        ) {
            for (id, token) in pending.iter() {
                if id == branch {
                    token.store(true, Ordering::Release);
                }
            }
        }
        let token = std::sync::Arc::new(AtomicBool::new(false));
        if matches!(
            &command,
            AgentCommand::StartCandidate { .. }
                | AgentCommand::StartBranch { .. }
                | AgentCommand::Prompt { .. }
                | AgentCommand::ResolvePending { .. }
                | AgentCommand::ReleaseWriteResults { .. }
                | AgentCommand::ActionEffectResolution { .. }
        ) {
            pending.push((branch.to_owned(), token.clone()));
        }
        sender
            .send((command, token, telemetry::current()))
            .map_err(|_| io::Error::other("Agent delivery worker stopped"))?;
    }
    Ok(())
}

pub(super) fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}
