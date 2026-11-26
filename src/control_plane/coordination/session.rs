use super::*;
use super::{execution::runtime_call, recovery::Recovery, task::Task};
use crate::control_plane::gateway::ui::Request;
use crate::control_plane::policy::PolicyEngine;
use crate::control_plane::recovery::{self, Resume};
use crate::protocol::contract::{AgentLaunch, ResultStatus};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
};

pub fn prepare(run_dir: &Path, resume: bool, workspace: Option<&Path>) -> io::Result<(SpeculativeTree, Option<Resume>)> {
    if resume {
        let (tree, saved) = crate::control_plane::recovery::load(run_dir)?;
        Ok((tree, Some(saved)))
    } else {
        if run_dir.join("recovery.json").exists() {
            return Err(io::Error::other("Saved execution exists; use --resume"));
        }
        let tree = match workspace {
            Some(workspace) => SpeculativeTree::with_workspace_path("agent", run_dir, workspace)?,
            None => {
                let tree = SpeculativeTree::with_workspace("agent", run_dir)?;
                fs::create_dir_all(tree.workspace())?;
                tree
            }
        };
        Ok((tree, None))
    }
}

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
    pub(super) saved: Option<Resume>,
    pub(super) resume_model: Option<String>,
    runtime_config: PathBuf,
    runtime_digest: String,
    artifact_digest: String,
    settings: AgentSettings,
}

impl Prepared {
    pub fn new(
        run_id: String,
        run_dir: PathBuf,
        resume: bool,
        selected_policy: Option<PathBuf>,
        runtime_override: Option<PathBuf>,
        settings: AgentSettings,
        workspace: Option<PathBuf>,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let artifact_path = run_dir.join("policy.json");
        if !resume
            && [
                "policy.json",
                "events.jsonl",
                "session.jsonl",
                "recovery.json",
                "agent.sock",
            ]
            .iter()
            .any(|name| run_dir.join(name).symlink_metadata().is_ok())
        {
            return Err("Saved Policy exists; refusing to overwrite run data".into());
        }
        let (mut tree, saved) = prepare(&run_dir, resume, workspace.as_deref())?;
        let recovery_generation = match &saved {
            Some(recovery::Resume::Paused(path)) => Some(path.as_path()),
            _ => None,
        };
        let reopening = matches!(&saved, Some(Resume::Ended(_)));
        let (startup_model, resume_model, models, thinking) = recovery::models(
            &run_dir,
            recovery_generation,
            reopening,
            settings.model,
            settings.models,
            settings.thinking,
        )?;
        let engine = PolicyEngine::default();
        let artifact_bytes = if !resume {
            None
        } else {
            match fs::read(&artifact_path) {
                Ok(bytes) => Some(bytes),
                Err(error) if error.kind() == io::ErrorKind::NotFound => None,
                Err(error) => {
                    return Err(
                        format!("Policy artifact {}: {error}", artifact_path.display()).into(),
                    );
                }
            }
        };
        let policy = if let Some(bytes) = artifact_bytes.as_ref() {
            recovery::validate_policy_artifact(&tree, bytes)?;
            let saved = CompiledPolicy::from_bytes(bytes)?;
            if let Some(path) = selected_policy.as_ref() {
                let supplied = engine.compile(path)?;
                if supplied.digest() != saved.digest() {
                    return Err("Recovery Policy changed".into());
                }
            }
            saved
        } else {
            let path = selected_policy
                .as_ref()
                .ok_or("Saved Policy artifact missing; supply --policy <name> explicitly")?;
            engine.compile(path)?
        };
        // Preserve the configuration's cwd-relative paths when saving inside the run.
        let config_path = runtime_override
            .or_else(|| {
                if resume {
                    tree.runtime_binding()?
                        .get("config_path")?
                        .as_str()
                        .map(std::path::PathBuf::from)
                } else {
                    None
                }
            })
            .or_else(|| policy.runtime_config_path().map(std::path::PathBuf::from))
            .ok_or("no Runtime selected: set runtime in the Policy or ASCOUT_RUNTIME_CONFIG")?;
        if !resume {
            tree.set_execution_id(run_id)?;
        }
        let config_digest = if resume {
            recovery::validate_bindings(&tree, policy.digest(), &config_path)?
        } else {
            recovery::digest(&config_path)?
        };
        let artifact_digest = if let Some(bytes) = artifact_bytes {
            format!("{:x}", Sha256::digest(bytes))
        } else {
            policy.save(&artifact_path)?;
            // Hash the bytes written by save so a concurrent replacement cannot change the digest.
            format!("{:x}", Sha256::digest(serde_json::to_vec_pretty(&policy)?))
        };
        Ok(Self {
            run_dir,
            tree,
            policy,
            engine,
            coordinator: SpeculationCoordinator::default(),
            saved,
            resume_model,
            runtime_config: config_path,
            runtime_digest: config_digest,
            artifact_digest,
            settings: AgentSettings {
                model: startup_model,
                models,
                thinking,
            },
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
        if self.saved.is_some() {
            recovery::validate_capabilities(&self.tree, capabilities)?;
        }
        if self.saved.is_none() {
            self.runtime_digest = recovery::digest(&self.runtime_config)?;
        }
        self.tree.bind_execution(
            json!({"source": self.policy.source(), "artifact": "policy.json", "sha256": self.artifact_digest}),
            json!({"config_path": self.runtime_config, "sha256": self.runtime_digest}),
            serde_json::to_value(capabilities)?,
        );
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
        match &self.saved {
            Some(Resume::Ended(reference)) => {
                env.insert(
                    "ASCOUT_OPEN_SESSION".into(),
                    serde_json::to_string(reference)?,
                );
            }
            Some(Resume::Paused(_)) => {
                env.insert("ASCOUT_LOAD_SESSION".into(), "1".into());
            }
            None => {}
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
    recovery_generation: Option<&Path>,
    baseline_verification: bool,
) -> Result<AgentCommand, Box<dyn std::error::Error>> {
    tree.set_agent_launch(launch.clone());
    let mut command = if let Some(path) = recovery_generation {
        AgentCommand::Load {
            execution_accesses: Default::default(),
            environments: tree
                .branches
                .iter()
                .filter_map(|(id, record)| {
                    record.environment_id.clone().map(|env| (id.clone(), env))
                })
                .collect(),
            branch_id: tree
                .authority_branch_id
                .clone()
                .ok_or("Recovery authority missing")?,
            path: path.join("agent.json"),
        }
    } else {
        let branch = tree.reopened_execution_scope().map_or_else(
            || "authority".to_owned(),
            |scope| format!("authority-{scope}"),
        );
        tree.create_authority(&branch, "")?
    };
    let authority = tree
        .authority_branch_id
        .clone()
        .ok_or("authority missing")?;
    if let Some(path) = recovery_generation {
        runtime_call(
            runtime,
            "",
            Operation::LoadRuntime {
                path: path.join("runtime.json"),
            },
        )?;
    } else {
        let established = runtime.establish()?;
        if !established.environment_id.is_empty() {
            tree.bind_environment(&authority, established.environment_id.clone())?;
        }
        if established.status != ResultStatus::Completed || established.environment_id.is_empty() {
            return Err("Runtime failed to establish the authority Environment".into());
        }
        if let AgentCommand::StartBranch {
            environment_id,
            execution_access,
            ..
        } = &mut command
        {
            *environment_id = Some(established.environment_id);
            *execution_access = established.execution_access;
        }
    }
    let environment = tree.branch(&authority)?.environment_id.clone()
        .ok_or("authority Environment missing")?;
    if recovery_generation.is_none() && baseline_verification {
        let baseline = runtime.call(&environment, Operation::BranchEnvironment {
            agent: None,
            preserve_workspace: Some(tree.workspace()),
        })?;
        if !baseline.environment_id.is_empty() && baseline.environment_id != environment {
            tree.baseline_environment = Some(baseline.environment_id);
        }
        if baseline.status != ResultStatus::Completed || tree.baseline_environment.is_none() {
            return Err("Runtime failed to reserve the initial baseline Environment".into());
        }
    }
    let started = runtime_call(
        runtime,
        &environment,
        Operation::OperateEnvironment {
            command: Vec::new(),
            cwd: None,
            agent: Some(launch.clone()),
        },
    )?;
    if let AgentCommand::StartBranch {
        execution_access, ..
    } = &mut command
    {
        *execution_access = started.execution_access.clone();
    }
    if let AgentCommand::Load {
        execution_accesses, ..
    } = &mut command
    {
        if let Some(access) = started.execution_access {
            execution_accesses.insert(authority.clone(), access);
        }
    }
    if recovery_generation.is_some() {
        for branch in tree.branches.values().filter(|branch| {
            branch.branch_id != authority
                && (branch.status.is_live_candidate() || branch.status.is_live_authority())
        }) {
            if branch.environment_id.is_none() && branch.deferred_environment {
                continue;
            }
            let started = runtime_call(
                runtime,
                branch
                    .environment_id
                    .as_deref()
                    .ok_or("live Branch Environment missing")?,
                Operation::OperateEnvironment {
                    command: Vec::new(),
                    cwd: None,
                    agent: Some(launch.clone()),
                },
            )?;
            if let AgentCommand::Load {
                execution_accesses, ..
            } = &mut command
            {
                if let Some(access) = started.execution_access {
                    execution_accesses.insert(branch.branch_id.clone(), access);
                }
            }
        }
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
    let fast = [Decision::Select, Decision::Launch, Decision::Predict];
    let decision_inputs = local.into_iter().chain(fast).filter_map(|decision| {
        Some((decision.as_str().to_owned(), policy.decision_inputs(decision)?.to_vec()))
    }).collect();
    let policy_model_grant = policy.policy_model_grant().cloned().and_then(|mut grant| {
        grant.decisions.retain(|decision| local.contains(decision) || fast.contains(decision));
        (!grant.decisions.is_empty()).then_some(grant)
    });
    let decisions = local.into_iter()
    .map(|decision| {
        Ok((
            decision.as_str().to_string(),
            json!(policy.script(decision)?),
        ))
    })
    .collect::<Result<serde_json::Map<_, _>, Box<dyn std::error::Error>>>()?;
    Ok(vec![
        AgentCommand::LocalPolicy {
            branch_id: authority,
            policy_digest: policy.digest().into(),
            has_predictor: policy.has_decision(Decision::Predict),
            decisions: Value::Object(decisions),
            pure: local.into_iter().chain(fast).filter_map(|decision| {
                Some((decision.as_str().to_owned(), policy.local_pure_decision(decision)?))
            }).collect(),
            decision_inputs: Some(decision_inputs),
            policy_model_grant,
        },
        command,
    ])
}

pub struct Session {
    recovery: Recovery,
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

    pub fn new(run_dir: &Path, model: Option<String>) -> Self {
        Self {
            recovery: Recovery::new(run_dir),
            lifecycle: Task::default(),
            notice: "Starting Agent session…".into(),
            input_sequence: 0,
            input_error: None,
            pending_model: model,
            model_changing: false,
            independent_launch: false,
        }
    }

    pub(super) fn with_policy(mut self, policy: &CompiledPolicy) -> Self {
        fn ignores_candidates(value: &Value, argument: &Value) -> bool {
            let Some(parts) = value.as_array() else { return true };
            let input = |node: &Value| node[0] == "var" && &node[1] == argument;
            if input(value) {
                return false;
            }
            let receiver = match parts.first().and_then(Value::as_str) {
                Some("index") => Some(1),
                Some("method") if parts.get(1).is_some_and(|method| method == "get") => Some(2),
                _ => None,
            };
            if let Some(receiver) = receiver
                && parts.get(receiver).is_some_and(input)
            {
                let key = &value[receiver + 1];
                return key[0] == "const"
                    && key[1].as_str().is_some_and(|key| {
                        matches!(key, "chance_context" | "authority_state" | "scheduling_context")
                    })
                    && parts[receiver + 2..].iter().all(|part| ignores_candidates(part, argument));
            }
            parts.iter().all(|part| ignores_candidates(part, argument))
        }
        self.independent_launch = policy.pure_decision(Decision::Launch).is_some_and(|program| {
            program.get("argument").is_some_and(|argument| ignores_candidates(&program["body"], argument))
        });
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
        at: u64,
    ) -> io::Result<ControlActions> {
        let commands = match request {
            Request::UiPromptAnswer { .. } | Request::GetCommands { .. } => Vec::new(),
            Request::Pause => {
                if tree.task_finishing() || tree.is_stopping() {
                    Vec::new()
                } else {
                    self.recovery.pause(tree, at)?
                }
            }
            Request::Continue => {
                if !tree.recovering() || tree.task_finishing() || tree.is_stopping() {
                    Vec::new()
                } else if self.recovery.continue_execution(tree, at) {
                    self.notice = "Continuing task".into();
                    vec![AgentCommand::Continue {
                        branch_id: tree.authority_branch_id.clone().unwrap(),
                    }]
                } else {
                    self.notice = "Pause in progress; wait before /continue".into();
                    Vec::new()
                }
            }
            Request::Shutdown | Request::Interrupt => {
                self.notice = "Task cancellation requested".into();
                self.lifecycle
                    .cancel(tree, matches!(request, Request::Shutdown))?
            }
            Request::Model { model, thinking } => {
                if tree.recovering()
                    || tree.authority_running()
                    || tree.pending_work()
                    || tree.recovery_pending_commands()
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
                if prompt.trim() == "/pause" {
                    return self.request(tree, Request::Pause, at);
                }
                if prompt.trim() == "/continue" {
                    return self.request(tree, Request::Continue, at);
                }
                let paused = tree.recovering();
                if tree.task_finishing() {
                    self.lifecycle.retry_materialization();
                    self.notice = "Finishing previous task; input deferred".into();
                }
                tree.queue_prompt(prompt);
                self.input_sequence += 1;
                self.input_error = None;
                self.notice = if paused {
                    "Input queued while paused"
                } else {
                    "Agent running"
                }
                .into();
                Vec::new()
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
        if let Some(notice) = self.recovery.handle(tree, message)? {
            self.notice = notice;
        }
        match message {
            AgentMessage::ModelInferenceBoundary { task_id, branch_id, action_id } => {
                tree.model_inference_boundary(task_id, branch_id, action_id)
            }
            AgentMessage::SpeculativeAdmissionRequest { .. } => tree.speculative_admission(message.clone()),
            _ => Ok(ControlActions { commands: tree.handle_message(message.clone())?, ..Default::default() }),
        }
    }

    pub fn timer(&mut self, tree: &mut SpeculativeTree) -> io::Result<()> {
        if !tree.recovering() {
            tree.check_command_deadlines()?;
        }
        Ok(())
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
            if !tree.recovering() && (self.model_changing || self.pending_model.is_some()) {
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
        let idle = (!tree.recovering() || self.recovery.loaded)
            && !self.model_changing
            && tree.authority_ready()
            && !tree.authority_running()
            && !tree.pending_work()
            && !tree.recovery_pending_commands();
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

    pub fn saved(&self) -> bool {
        self.recovery.saved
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
        runtime: &dyn Runtime,
        _capabilities: &RuntimeCapabilities,
        run_dir: &Path,
        draining: bool,
        mut record: impl FnMut(Value) -> io::Result<()>,
        mut materialize: impl FnMut(String),
    ) -> io::Result<(Vec<AgentCommand>, bool, bool)> {
        let mut commands = Vec::new();
        let mut wake = false;
        if let Some(command) = self.recovery.save_command(tree) {
            commands.push(command);
        }
        if let Some((command, notice)) = self.recovery.publish(tree, runtime, run_dir, draining) {
            commands.push(command);
            self.notice = notice;
        }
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
            && !tree.recovering()
            && !self.notice.starts_with("Save failed")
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
