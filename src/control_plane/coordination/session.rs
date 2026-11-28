use super::*;
use super::{execution::runtime_call, resume::EndedRun, task::Task};
use crate::control_plane::gateway::ui::Request;
use crate::control_plane::policy::{PolicyEngine, PolicyRecord};
use crate::protocol::contract::{AgentLaunch, ResultStatus};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
};

pub struct AgentSettings {
    pub model: Option<String>,
    pub models: Option<PathBuf>,
    pub thinking: Option<String>,
}

pub struct Prepared {
    pub(super) run_dir: PathBuf,
    pub(super) tree: SpeculativeTree,
    pub(super) policy: CompiledPolicy,
    pub(super) engine: PolicyEngine,
    pub(super) coordinator: SpeculationCoordinator,
    session: Option<Value>,
    pub(super) policy_record: PolicyRecord,
    runtime_config: PathBuf,
    settings: AgentSettings,
}

impl Prepared {
    pub fn new(
        run_id: String,
        run_dir: PathBuf,
        ended: Option<EndedRun>,
        selected_policy: PathBuf,
        saved_policy: Option<PolicyRecord>,
        runtime_config: PathBuf,
        mut settings: AgentSettings,
        workspace: PathBuf,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let mut tree = SpeculativeTree::with_workspace_path("agent", &run_dir, workspace)?;
        if let Some(ended) = &ended {
            tree.reopen_execution(&run_id, ended.sequence)?;
        } else {
            tree.set_execution_id(run_id)?;
        }
        let engine = PolicyEngine::default();
        let mut policy = engine.compile(&selected_policy)?;
        if let Some(saved_policy) = &saved_policy {
            policy.apply_parameters(saved_policy)?;
        }
        let policy_record = policy.record(&selected_policy)?;
        let models = run_dir.join("models.json");
        if let Some(source) = &settings.models {
            use std::io::Write;
            let bytes = fs::read(source)?;
            let _: Value = serde_json::from_slice(&bytes)?;
            let mut file = tempfile::NamedTempFile::new_in(&run_dir)?;
            file.write_all(&bytes)?;
            file.persist(&models).map_err(|error| error.error)?;
        }
        settings.models = models.is_file().then_some(models);
        Ok(Self {
            run_dir,
            tree,
            policy,
            engine,
            coordinator: SpeculationCoordinator::default(),
            session: ended.map(|ended| ended.session),
            policy_record,
            runtime_config,
            settings,
        })
    }

    pub fn run_dir(&self) -> &Path {
        &self.run_dir
    }

    pub fn runtime_config(&self) -> &Path {
        &self.runtime_config
    }

    pub fn agent_settings(&self) -> &AgentSettings {
        &self.settings
    }

    pub fn bind_policy_provider(&mut self, provider: crate::control_plane::policy::ModelProviderProcess) {
        self.coordinator = SpeculationCoordinator::with_provider(provider);
    }

    pub fn bind_runtime(
        &mut self,
        capabilities: &RuntimeCapabilities,
    ) -> Result<(), Box<dyn std::error::Error>> {
        self.engine.confirm_backends(&self.policy, capabilities)?;
        self.tree.bind_capabilities(serde_json::to_value(capabilities)?);
        self.tree.bind_local_policy(self.policy.digest());
        Ok(())
    }

    pub fn agent_launch(
        &self,
        capabilities: &RuntimeCapabilities,
        command: String,
        args: Vec<String>,
        mut env: BTreeMap<String, String>,
    ) -> Result<AgentLaunch, Box<dyn std::error::Error>> {
        env.insert(
            "ASCOUT_RUNTIME_TOOLS".into(),
            serde_json::to_string(&capabilities.tools)?,
        );
        env.insert(
            "ASCOUT_TASK_ID".into(),
            self.tree.execution_id().to_string(),
        );
        env.insert(
            "ASCOUT_SESSION_FILE".into(),
            self.run_dir.join("session.jsonl").display().to_string(),
        );
        if let Some(reference) = &self.session {
            env.insert("ASCOUT_OPEN_SESSION".into(), serde_json::to_string(reference)?);
        }
        Ok(AgentLaunch {
            command,
            args,
            env,
            cwd: self.tree.workspace(),
            log: self.run_dir.join("agent.log"),
            instance_id: Some("agent".into()),
        })
    }
}

pub fn start(
    tree: &mut SpeculativeTree,
    runtime: &dyn Runtime,
    launch: AgentLaunch,
) -> Result<AgentCommand, Box<dyn std::error::Error>> {
    tree.set_agent_launch(launch.clone());
    let authority = tree.reopened_execution_scope().map_or_else(
        || "authority".to_owned(),
        |scope| format!("authority-{scope}"),
    );
    let mut command = tree.create_authority(&authority, "")?;
    let established = runtime.establish()?;
    let environment = established.environment_id;
    if !environment.is_empty() {
        tree.bind_environment(&authority, environment.clone())?;
    }
    if established.status != ResultStatus::Completed || environment.is_empty() {
        return Err("Runtime failed to establish the authority Environment".into());
    }
    let started = runtime_call(
        runtime,
        &environment,
        Operation::OperateEnvironment {
            command: Vec::new(),
            cwd: None,
            agent: Some(launch),
        },
    )?;
    if let AgentCommand::StartBranch { environment_id, execution_access, .. } = &mut command {
        *environment_id = Some(environment);
        *execution_access = started.execution_access;
    }
    Ok(command)
}

pub fn connected(
    tree: &mut SpeculativeTree,
    policy: &CompiledPolicy,
    command: AgentCommand,
) -> Result<Vec<AgentCommand>, Box<dyn std::error::Error>> {
    let authority = tree
        .authority_branch_id
        .clone()
        .ok_or("authority missing")?;
    tree.record_runtime_state(&authority, RuntimeExecutionState::Ready)?;
    let local = [
        Decision::OpportunityPass,
        Decision::FeasibilityPass,
        Decision::Extent,
        Decision::Effect,
    ];
    let decision_inputs = local.into_iter().filter_map(|decision| {
        Some((decision.as_str().to_owned(), policy.decision_inputs(decision)?.to_vec()))
    }).collect();
    let policy_model_grant = policy.policy_model_grant().cloned().and_then(|mut grant| {
        grant.decisions.retain(|decision| local.contains(decision));
        (!grant.decisions.is_empty()).then_some(grant)
    });
    let script = policy.shared_script()?;
    Ok(vec![
        AgentCommand::LocalPolicy {
            branch_id: authority,
            policy_digest: policy.digest().into(),
            has_predictor: policy.has_decision(Decision::Predict),
            script,
            opportunity_rules: policy.opportunity().to_vec(),
            decision_inputs: Some(decision_inputs),
            policy_model_grant,
        },
        command,
    ])
}

pub struct Session {
    lifecycle: Task,
    notice: String,
    input_sequence: u64,
    input_error: Option<String>,
    pending_model: Option<String>,
    model_changing: bool,
    independent_launch: bool,
}

impl Session {
    pub fn notice(&self) -> &str {
        &self.notice
    }
    pub fn input_sequence(&self) -> u64 {
        self.input_sequence
    }
    pub fn input_error(&self) -> &Option<String> {
        &self.input_error
    }

    pub fn new() -> Self {
        Self {
            lifecycle: Task::default(),
            notice: "Starting Agent session…".into(),
            input_sequence: 0,
            input_error: None,
            pending_model: None,
            model_changing: false,
            independent_launch: false,
        }
    }

    pub(super) fn with_policy(mut self, policy: &CompiledPolicy) -> Self {
        self.independent_launch = policy.independent_launch();
        self
    }

    pub fn interaction(
        &mut self,
        tree: &mut SpeculativeTree,
        request: Request,
    ) -> io::Result<Option<AgentCommand>> {
        match request {
            Request::UiPromptAnswer {
                prompt_id,
                answer,
                cancelled,
            } => tree
                .answer_ui_prompt(prompt_id, answer, cancelled)
                .map(Some),
            Request::GetCommands { request_id } => tree.get_commands(request_id),
            _ => Err(io::Error::other("Invalid interaction request")),
        }
    }

    pub fn request(
        &mut self,
        tree: &mut SpeculativeTree,
        request: Request,
    ) -> io::Result<ControlActions> {
        let commands = match request {
            Request::UiPromptAnswer { .. } | Request::GetCommands { .. } => Vec::new(),
            Request::Shutdown | Request::Interrupt => {
                self.notice = "Task cancellation requested".into();
                self.lifecycle
                    .cancel(tree, matches!(request, Request::Shutdown))?
            }
            Request::Model { model, thinking } => {
                if tree.authority_running()
                    || tree.pending_work()
                    || tree.pending_commands()
                    || self.model_changing
                {
                    self.notice = "Model change failed: wait for an idle authority".into();
                } else {
                    self.pending_model = Some(model);
                    if let Some(thinking) = thinking {
                        self.notice = format!("Thinking level queued: {thinking}");
                    }
                }
                Vec::new()
            }
            Request::Prompt { prompt } => {
                let commands = if tree.task_finishing() {
                    self.lifecycle.retry_materialization();
                    self.notice = "Finishing previous task; input deferred".into();
                    tree.retry_cleanup()?
                } else {
                    self.notice = "Agent running".into();
                    Vec::new()
                };
                tree.queue_prompt(prompt);
                self.input_sequence += 1;
                self.input_error = None;
                commands
            }
        };
        Ok(ControlActions {
            commands,
            ..Default::default()
        })
    }

    pub fn agent(
        &mut self,
        tree: &mut SpeculativeTree,
        message: &AgentMessage,
    ) -> io::Result<ControlActions> {
        match message {
            AgentMessage::TurnFailed {
                branch_id, reason, ..
            } => {
                if tree.authority_branch_id.as_ref() == Some(branch_id) {
                    self.input_error = Some(reason.clone());
                    self.lifecycle.fail(tree);
                }
                self.notice = format!("Turn failed; session retained: {reason}");
            }
            AgentMessage::ModelChanged { model, error, .. } => {
                self.model_changing = false;
                self.notice = match error {
                    Some(error) => format!("Model change failed: {error}"),
                    None => format!("Model changed: {model}"),
                };
            }
            _ => {}
        }
        match message {
            AgentMessage::SpeculativeAdmissionRequest { .. } => tree.speculative_admission(message.clone()),
            _ => Ok(ControlActions { commands: tree.handle_message(message.clone())?, ..Default::default() }),
        }
    }

    pub fn timer(&mut self, tree: &mut SpeculativeTree) -> io::Result<()> {
        tree.check_command_deadlines()
    }

    pub fn progress(
        &mut self,
        tree: &mut SpeculativeTree,
        capabilities: &RuntimeCapabilities,
        mut actions: ControlActions,
    ) -> io::Result<ControlActions> {
        if let Some(reason) = tree.authority_failure()
            && !tree.is_stopping()
        {
            self.input_error = Some(reason.to_string());
            self.lifecycle.fail(tree);
        }
        let progress =
            if self.model_changing || self.pending_model.is_some() {
                ControlActions::default()
            } else {
                tree.progress_with_launch(capabilities, self.independent_launch)?
            };
        actions.commands.extend(progress.commands);
        let mut ui_commands = tree.drain_ui_commands();
        ui_commands.append(&mut actions.commands);
        actions.commands = ui_commands;
        actions.operations.extend(progress.operations);
        actions.records.extend(progress.records);
        actions.commands.extend(self.lifecycle.progress(tree)?);
        // Existing descendants keep their models. New sessions inherit from their own parent.
        let idle = !self.model_changing
            && tree.authority_ready()
            && !tree.authority_running()
            && !tree.pending_work()
            && !tree.pending_commands();
        if idle && let Some(model) = self.pending_model.take() {
            self.model_changing = true;
            actions.commands.push(AgentCommand::Model {
                branch_id: tree.authority_branch_id.clone().unwrap(),
                model,
            });
        }
        Ok(actions)
    }

    pub fn input_ready(&self, tree: &SpeculativeTree) -> bool {
        tree.input_ready() && !self.model_changing && self.pending_model.is_none()
    }

    pub fn fail_and_exit(
        &mut self,
        tree: &mut SpeculativeTree,
        error: &io::Error,
    ) -> io::Result<ControlActions> {
        self.input_error = Some(error.to_string());
        Ok(ControlActions {
            commands: self.lifecycle.fail_and_exit(tree)?,
            ..Default::default()
        })
    }

    pub fn settle(
        &mut self,
        tree: &mut SpeculativeTree,
        draining: bool,
        mut record: impl FnMut(Value) -> io::Result<()>,
        mut materialize: impl FnMut(String),
    ) -> io::Result<(Vec<AgentCommand>, bool, bool)> {
        let mut commands = Vec::new();
        let mut wake = false;
        let terminating = self.lifecycle.terminating;
        if let Some(environment) = self.lifecycle.start_materialization(tree, &mut record)? {
            materialize(environment);
        }
        if let Some((materialization, ready, result)) =
            self.lifecycle
                .materialize(tree, self.input_error.is_some(), record)?
        {
            commands.extend(materialization);
            wake = ready;
            match result {
                Ok(()) => {
                    self.notice = if self.input_error.is_some() || terminating {
                        "Task ended"
                    } else {
                        "Task succeeded"
                    }
                    .into()
                }
                Err(error) => {
                    self.input_error = Some(format!("Materialization failed: {error}"));
                    self.notice = format!("Materialization failed; retained for retry: {error}");
                }
            }
        }
        let finish = !draining && self.lifecycle.finish_ready(tree)?;
        if !tree.task_finishing()
            && !self.notice.starts_with("Turn failed")
            && !self.notice.starts_with("Model ")
        {
            self.notice = if tree.is_stopping() {
                "Stopping"
            } else if tree.authority_running() {
                "Agent running"
            } else {
                "Ready"
            }
            .into();
        }
        Ok((commands, wake, finish))
    }

    pub fn materialized(
        &mut self,
        result: Result<crate::protocol::contract::OperationResult, String>,
    ) {
        self.lifecycle.materialized(result);
    }
}
