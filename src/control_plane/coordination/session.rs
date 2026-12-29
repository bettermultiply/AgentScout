use super::*;
use super::{execution::runtime_call, resume::EndedRun};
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
    pub(super) driver_id: String,
    pub(super) tree: SpeculativeTree,
    pub(super) policy: CompiledPolicy,
    pub(super) engine: PolicyEngine,
    session: Option<Value>,
    pub(super) policy_record: PolicyRecord,
    pub(super) policy_evidence: bool,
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
        policy_evidence: bool,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let mut tree = SpeculativeTree::with_workspace_path("agent", &run_dir, workspace)?;
        if let Some(ended) = &ended {
            tree.reopen_execution(&run_id, ended.sequence)?;
        } else {
            tree.set_execution_id(run_id)?;
        }
        let engine = PolicyEngine::default();
        let mut policy = engine.compile(&selected_policy)?;
        if policy.record_dir().is_some_and(|dir| dir == selected_policy.parent().unwrap_or(Path::new(".")).join(".state")) {
            let name = selected_policy.file_stem().and_then(|s| s.to_str()).unwrap_or("policy");
            policy.set_record_dir(run_dir.parent().unwrap_or(Path::new(".")).join("policy_state").join(name));
        }
        if let Some(saved_policy) = &saved_policy {
            policy.apply_parameters(saved_policy)?;
        }
        let runtime_config = runtime_config.or_else(|| policy.runtime_config_path().map(Path::to_owned));
        let policy_record = policy.record(&selected_policy)?;
        tree.metrics.clone_from(&policy.metrics);
        tree.ignore_globs.clone_from(&policy.ignore_globs);
        tree.session_tool_reuse_enabled = policy.session_tool_reuse_rule().is_some();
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
            policy_evidence,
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
            uid: Some(unsafe { libc::geteuid() }),
            gid: Some(unsafe { libc::getegid() }),
        })
    }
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
    if capabilities.effect_protection.fs_cow {
        tree.bind_filesystem_mounts();
    }
    let established = runtime.establish()?;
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
            Request::ResolveMaterialization { resolution } => {
                self.notice = match tree.resolve_materialization(resolution) {
                    Ok(()) => "Resolving writeback conflicts…".into(),
                    Err(reason) => reason.into(),
                };
                Vec::new()
            }
            Request::Prompt { prompt } => {
                self.input_sequence += 1;
                if tree.shutdown_requested() {
                    self.input_error = Some("Input rejected: shutdown requested".into());
                    return Ok(ControlActions::default());
                }
                if !tree.materialization_conflicts().is_empty() {
                    self.notice = "Resolve writeback conflicts before sending another prompt".into();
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
            AgentMessage::TurnFailed { branch_id, reason }
                if tree.authority_branch_id.as_ref() == Some(branch_id) =>
            {
                self.input_error = Some(reason.clone());
                self.notice = "Turn failed; session retained".into();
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
            self.notice = "Agent session failed; closing".into();
            self.model_changing = false;
            self.pending_model = None;
            tree.fail_task(true);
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
                self.input_error.get_or_insert_with(|| format!("Materialization failed: {error}"));
                self.notice = if tree.is_stopping() {
                    format!("Materialization failed: {error}")
                } else {
                    format!("Materialization failed; retained for retry: {error}")
                };
            }
            None => {}
        }
        if !tree.task_finishing()
            && self.input_error.is_none()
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control_plane::gateway::agent::protocol::{CommandOperation, CommandStatus};
    use crate::protocol::contract::OperationResult;
    use serde_json::json;

    fn authority(path: &Path) -> SpeculativeTree {
        let mut tree = SpeculativeTree::with_workspace_path("agent", path, path).unwrap();
        tree.create_authority("authority", "").unwrap();
        tree.bind_environment("authority", "env".into()).unwrap();
        tree.handle_message(AgentMessage::BranchStarted { branch_id: "authority".into() }).unwrap();
        assert!(tree.continue_authority("hi".into()).unwrap().is_some());
        tree
    }

    fn progress(session: &mut Session, tree: &mut SpeculativeTree) -> Vec<AgentCommand> {
        session.progress(tree, &RuntimeCapabilities::default(), ControlActions::default(), |_| Vec::new())
            .unwrap().commands
    }

    fn finish_materialization(tree: &mut SpeculativeTree) {
        assert!(tree.start_materialization().is_some());
        let result: OperationResult = serde_json::from_value(json!({
            "request_id": "writeback", "status": "completed", "can_accept_operations": true,
            "follow_up": [], "resources": [], "remaining": []
        })).unwrap();
        tree.materialized(Ok(result));
        assert!(tree.finish_materialization(false).unwrap().unwrap().2.is_ok());
    }

    fn turn_completed(session: &mut Session, tree: &mut SpeculativeTree) {
        session.agent(tree, &AgentMessage::TurnCompleted { branch_id: "authority".into() }).unwrap();
    }

    #[test]
    fn authority_branch_failure_finishes_once() {
        let path = tempfile::tempdir().unwrap();
        let mut tree = authority(path.path());
        let mut session = Session::new();
        session.agent(&mut tree, &AgentMessage::BranchFailed {
            branch_id: "authority".into(), reason: "Pi session failed".into(),
        }).unwrap();
        for command in progress(&mut session, &mut tree) {
            if let AgentCommand::Abort { branch_id, command_id, generation } = command {
                turn_completed(&mut session, &mut tree);
                session.agent(&mut tree, &AgentMessage::CommandResult {
                    branch_id, command_id, generation, operation_id: None,
                    operation: CommandOperation::Abort, status: CommandStatus::Applied, reason: None,
                }).unwrap();
            }
        }
        finish_materialization(&mut tree);
        assert_eq!(session.input_error().as_deref(), Some("Pi session failed"));
        assert!(tree.is_stopping());
        assert!(!session.input_ready(&tree));
        for _ in 0..3 {
            assert!(!progress(&mut session, &mut tree).iter().any(|cmd| matches!(cmd, AgentCommand::Abort { .. })));
            assert!(!tree.task_finishing());
            assert!(tree.start_materialization().is_none());
        }
    }

    #[test]
    fn authority_turn_failure_preserves_error_and_reopens_input() {
        let path = tempfile::tempdir().unwrap();
        let mut tree = authority(path.path());
        let mut session = Session::new();
        session.agent(&mut tree, &AgentMessage::TurnFailed {
            branch_id: "authority".into(), reason: "No API key found".into(),
        }).unwrap();
        assert!(progress(&mut session, &mut tree).is_empty());
        turn_completed(&mut session, &mut tree);
        assert!(progress(&mut session, &mut tree).is_empty());
        finish_materialization(&mut tree);
        assert!(!tree.authority_running());
        assert!(session.input_ready(&tree));
        assert_eq!(session.input_error().as_deref(), Some("No API key found"));
    }
}
