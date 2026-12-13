use super::*;
use super::{execution::runtime_call, resume::EndedRun};
use crate::control_plane::gateway::ui::Request;
use crate::control_plane::policy::{PolicyEngine, PolicyRecord};
use crate::protocol::contract::{AgentLaunch, IsolatedPathSpec, ResultStatus};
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
    pub(super) driver_id: String,
    pub(super) tree: SpeculativeTree,
    pub(super) policy: CompiledPolicy,
    pub(super) engine: PolicyEngine,
    session: Option<Value>,
    pub(super) policy_record: PolicyRecord,
    runtime_config: Option<PathBuf>,
    runtime_endpoint: Option<String>,
    settings: AgentSettings,
}

impl Prepared {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        run_id: String,
        run_dir: PathBuf,
        driver_id: String,
        ended: Option<EndedRun>,
        selected_policy: PathBuf,
        saved_policy: Option<PolicyRecord>,
        runtime_config: Option<PathBuf>,
        runtime_endpoint: Option<String>,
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
        let runtime_config = runtime_config.or_else(|| policy.runtime_config_path().map(Path::to_owned));
        let policy_record = policy.record(&selected_policy)?;
        tree.metrics.clone_from(&policy.metrics);
        if policy.has_admit_check() {
            use crate::control_plane::policy::PolicyMetric::{ActionReads, ActionWrites};
            for metric in [ActionWrites, ActionReads] {
                if !tree.metrics.contains(&metric) {
                    tree.metrics.push(metric);
                }
            }
        }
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
            driver_id,
            tree,
            policy,
            engine,
            session: ended.map(|ended| ended.session),
            policy_record,
            runtime_config,
            runtime_endpoint,
            settings,
        })
    }

    pub fn run_dir(&self) -> &Path {
        &self.run_dir
    }

    pub fn runtime_endpoint(&self) -> Option<&str> {
        self.runtime_endpoint.as_deref()
    }

    pub fn runtime_config(&self) -> Option<&Path> {
        self.runtime_config.as_deref()
    }

    pub fn agent_settings(&self) -> &AgentSettings {
        &self.settings
    }

    pub fn bind_runtime(
        &mut self,
        capabilities: &RuntimeCapabilities,
    ) -> Result<(), Box<dyn std::error::Error>> {
        self.policy.confirm_runtime(capabilities)?;
        self.tree.bind_capabilities(serde_json::to_value(capabilities)?);
        self.tree.bind_local_policy(self.policy.digest(), self.policy.launch_modes());
        self.tree.rebalance_disabled = !self.policy.rebalance_enabled();
        self.tree.dispose_gather = self.policy.dispose_gathers();
        self.tree.has_global_dispose = self.policy.has_global_dispose();
        self.tree.rule_order = self.policy.launch_modes().keys()
            .map(|name| (name.clone(), self.policy.rule_order(Some(name))))
            .collect();
        Ok(())
    }

    pub fn agent_launch(
        &self,
        capabilities: &RuntimeCapabilities,
        command: String,
        args: Vec<String>,
        mut env: BTreeMap<String, String>,
    ) -> Result<AgentLaunch, Box<dyn std::error::Error>> {
        env.remove("ASCOUT_ACTION_WRITES");
        if self.tree.metrics.contains(&crate::control_plane::policy::PolicyMetric::ActionWrites) {
            env.insert("ASCOUT_ACTION_WRITES".into(), "1".into());
        }
        env.remove("ASCOUT_ACTION_READS");
        if self.tree.metrics.contains(&crate::control_plane::policy::PolicyMetric::ActionReads) {
            env.insert("ASCOUT_ACTION_READS".into(), "1".into());
        }
        env.insert(
            "ASCOUT_RUNTIME_TOOLS".into(),
            serde_json::to_string(&capabilities.tools)?,
        );
        env.insert(
            "ASCOUT_TASK_ID".into(),
            self.tree.execution_id().to_string(),
        );
        env.insert("ASCOUT_POLICY_MODELS".into(), serde_json::to_string(self.policy.required_models())?);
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

fn isolated_paths(workspace: &Path, run_dir: &Path, policy: &CompiledPolicy) -> io::Result<Vec<IsolatedPathSpec>> {
    let mut paths = vec![IsolatedPathSpec { path: workspace.to_owned(), target: None, publish: true }];
    if let Some(extra) = &policy.isolated_paths {
        for spec in extra {
            if spec.path == workspace || spec.path.canonicalize().is_ok_and(|path| path == workspace) {
                return Err(io::Error::other("Policy isolated_paths must not redefine the run workspace"));
            }
            paths.push(spec.clone());
        }
        return Ok(paths);
    }
    let home = std::env::var_os("HOME").and_then(|path| fs::canonicalize(path).ok());
    let tmp = PathBuf::from("/tmp");
    let candidates = std::iter::once(tmp).chain(home.into_iter().filter(|home| home.parent().is_some())
        .flat_map(|home| [".cache", ".config", ".local/state"].map(|name| home.join(name))));
    for path in candidates {
        if path != workspace && !run_dir.starts_with(&path) && !path.starts_with(run_dir)
            && path.is_dir() && path.canonicalize().is_ok_and(|canonical| canonical == path) {
            paths.push(IsolatedPathSpec { path, target: None, publish: false });
        }
    }
    Ok(paths)
}

pub fn start(
    tree: &mut SpeculativeTree,
    runtime: &dyn Runtime,
    launch: AgentLaunch,
    policy: &CompiledPolicy,
    capabilities: &RuntimeCapabilities,
) -> Result<AgentCommand, Box<dyn std::error::Error>> {
    tree.set_agent_launch(launch.clone());
    let authority = tree.reopened_execution_scope().map_or_else(
        || "authority".to_owned(),
        |scope| format!("authority-{scope}"),
    );
    let mut command = tree.create_authority(&authority, "")?;
    let workspace = tree.workspace();
    let run_dir = tree.workspace_root().canonicalize()?;
    let paths = isolated_paths(&workspace, &run_dir, policy)?;
    tree.set_isolated_mounts(&paths);
    let established = runtime.establish(paths)?;
    let environment = established.environment_id;
    if !environment.is_empty() {
        tree.bind_environment(&authority, environment.clone())?;
    }
    if established.status != ResultStatus::Completed || environment.is_empty() {
        return Err(format!("Runtime failed to establish the authority Environment: {}",
            established.reason.as_deref().unwrap_or("no environment returned")).into());
    }
    let rules = policy.domain_effect_rules(None);
    if !rules.is_empty() || capabilities.effect_protection.fs_intercept {
        runtime.bind_effect_rules(&environment, &authority, rules)?;
    }
    let started = runtime_call(
        runtime,
        &environment,
        Operation::LaunchAgent { agent: launch },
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
    capabilities: &RuntimeCapabilities,
    command: AgentCommand,
) -> Result<Vec<AgentCommand>, Box<dyn std::error::Error>> {
    let authority = tree
        .authority_branch_id
        .clone()
        .ok_or("authority missing")?;
    tree.record_runtime_state(&authority, RuntimeExecutionState::Ready)?;
    Ok(vec![
        AgentCommand::LocalPolicy {
            branch_id: authority,
            policy_digest: policy.digest().into(),
            effect: serde_json::to_value(policy.effect_rules(None, capabilities.effect_protection).0)?,
            rules: policy.instrumentation_rules(capabilities.effect_protection),
        },
        command,
    ])
}

pub struct Session {
    notice: String,
    input_sequence: u64,
    input_error: Option<String>,
    pending_model: Option<String>,
    model_changing: bool,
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
            notice: "Starting Agent session…".into(),
            input_sequence: 0,
            input_error: None,
            pending_model: None,
            model_changing: false,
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
                tree.cancel_task(matches!(request, Request::Shutdown))?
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
                self.input_sequence += 1;
                if tree.shutdown_requested() {
                    self.input_error = Some("Input rejected: shutdown requested".into());
                    return Ok(ControlActions::default());
                }
                let commands = if tree.task_finishing() {
                    tree.retry_materialization();
                    self.notice = "Finishing previous task; input deferred".into();
                    tree.retry_cleanup()?
                } else {
                    self.notice = "Agent running".into();
                    Vec::new()
                };
                tree.queue_prompt(prompt);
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
                    tree.fail_task(false);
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
            AgentMessage::BeforeActionRequest(request) => tree.before_action(request.clone()),
            AgentMessage::SpeculativeAdmissionRequest { .. } => {
                tree.speculative_admission(message.clone())
            }
            _ => Ok(ControlActions {
                commands: tree.handle_message(message.clone())?,
                ..Default::default()
            }),
        }
    }

    pub fn progress(
        &mut self,
        tree: &mut SpeculativeTree,
        capabilities: &RuntimeCapabilities,
        mut actions: ControlActions,
        take_ui_commands: impl FnOnce(&mut SpeculativeTree) -> Vec<AgentCommand>,
    ) -> io::Result<ControlActions> {
        if let Some(reason) = tree.authority_failure()
            && !tree.is_stopping()
        {
            self.input_error = Some(reason.to_string());
            tree.fail_task(false);
        }
        let progress =
            if self.model_changing || self.pending_model.is_some() {
                ControlActions { commands: tree.check_command_deadlines()?, ..Default::default() }
            } else {
                tree.progress(capabilities)?
            };
        actions.commands.extend(progress.commands);
        let mut ui_commands = take_ui_commands(tree);
        ui_commands.append(&mut actions.commands);
        actions.commands = ui_commands;
        actions.operations.extend(progress.operations);
        actions.records.extend(progress.records);
        actions.commands.extend(tree.progress_cancellation()?);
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
            commands: tree.fail_task_and_exit()?,
            ..Default::default()
        })
    }

    pub(super) fn update_task_notice(
        &mut self,
        tree: &SpeculativeTree,
        result: Option<Result<(), String>>,
        terminating: bool,
    ) {
        match result {
            Some(Ok(())) => {
                self.notice = if self.input_error.is_some() || terminating {
                    "Task ended"
                } else {
                    "Task succeeded"
                }
                .into();
            }
            Some(Err(error)) => {
                self.input_error = Some(format!("Materialization failed: {error}"));
                self.notice = format!("Materialization failed; retained for retry: {error}");
            }
            None => {}
        }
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
    }
}
