
use super::*;

impl SpeculativeTree {
    pub(crate) fn dispatch_checkpoint(&self) -> (u64, u64) {
        (self.next_command_id, self.next_work)
    }

    pub(crate) fn discard_undispatched(&mut self, (first_command, first_work): (u64, u64)) -> Vec<AgentCommand> {
        self.pending_work.split_off(&first_work);

        // A failed event cannot publish its actions. Keep only cleanup commands
        // whose Branches have already entered the corresponding lifecycle state.
        let mut cleanup = Vec::new();
        let workspace = self.workspace();
        self.pending_commands.retain(|id, pending| {
            let sequence = id.strip_prefix("command-")
                .and_then(|suffix| suffix.split_once('-'))
                .and_then(|(sequence, _)| sequence.parse::<u64>().ok());
            if sequence.is_none_or(|sequence| sequence < first_command) {
                return true;
            }
            let branch_id = &pending.branch_id;
            let generation = pending.generation;
            let command_id = id.clone();
            let command = match pending.operation {
                CommandOperation::Discard => Some(AgentCommand::Discard {
                    branch_id: branch_id.clone(), command_id, generation,
                }),
                CommandOperation::Cleanup => Some(AgentCommand::Cleanup {
                    branch_id: branch_id.clone(), workspace: workspace.clone(), command_id, generation,
                }),
                _ => None,
            };
            if let Some(command) = command {
                cleanup.push(command);
                return true;
            }
            false
        });
        cleanup
    }

    pub fn pending_commands(&self) -> bool {
        !self.pending_commands.is_empty()
    }
    pub fn queue_prompt(&mut self, prompt: String) {
        if !prompt.trim().is_empty() {
            self.queued_prompts.push_back(prompt);
        }
    }

    pub fn next_prompt(&mut self) -> io::Result<Option<AgentCommand>> {
        let Some(prompt) = self.queued_prompts.front().cloned() else {
            return Ok(None);
        };
        let command = self.continue_authority(prompt)?;
        if command.is_some() {
            self.queued_prompts.pop_front();
        }
        Ok(command)
    }

    pub fn input_ready(&self) -> bool {
        self.queued_prompts.is_empty() && self.authority_accepts_prompt()
    }

    fn authority_accepts_prompt(&self) -> bool {
        !self.task_finishing()
            && !self.is_stopping()
            && self.authority_ready()
            && !self.authority_running()
            && self.pending_acceptance.is_none()
            && !self.branches.values().any(|branch| branch.status == BranchStatus::Promoting)
    }

    pub fn continue_authority(&mut self, prompt: String) -> io::Result<Option<AgentCommand>> {
        if !self.authority_accepts_prompt() {
            return Ok(None);
        }
        let branch_id = self.authority_branch_id.clone().unwrap();
        self.branch_mut(&branch_id)?.execution_state.turn_active = true;
        Ok(Some(AgentCommand::Prompt { branch_id, prompt }))
    }

    pub(super) fn startup_deadlines(&self) -> impl Iterator<Item = (&str, u64)> {
        self.branches.values().filter_map(|branch| {
            let deadline = branch.startup_deadline?;
            (branch.execution_state.agent == AgentExecutionState::StartRequested
                && !self.work_operations().any(|work| {
                    matches!(work, ControlOperation::Establish(cmd) if cmd.branch_id() == branch.branch_id.as_str())
                }))
                .then_some((branch.branch_id.as_str(), deadline))
        })
    }

    pub(crate) fn check_command_deadlines(&mut self) -> io::Result<Vec<AgentCommand>> {
        if self
            .shutdown_deadline()
            .is_some_and(|deadline| deadline <= now_ms())
        {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "Agent shutdown incomplete: cleanup or connection drain timed out",
            ));
        }
        if self.is_stopping() {
            // Keep accepting late receipts while the shutdown deadline governs draining.
            return Ok(Vec::new());
        }
        let now = now_ms();
        if let Some(chance) = self.chances.values().find(|chance| {
            chance.wait.is_some_and(|wait| wait.deadline_at <= now)
        }) {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("Tool {} timed out for {}", chance.operation_id, chance.parent_branch_id),
            ));
        }
        if let Some(branch) = &self.authority_branch_id
            && self.startup_deadlines().any(|(id, deadline)| id == branch && deadline <= now)
        {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("Agent startup timed out for {branch}"),
            ));
        }
        if let Some(pending) = self.pending_commands.values().find(|command| command.deadline_at <= now) {
            // A Promote timeout cannot tell us which Branch is now authoritative.
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("{} confirmation timed out for {}", operation_name(pending.operation), pending.branch_id),
            ));
        }
        let expired: Vec<_> = self.startup_deadlines()
            .filter(|(_, deadline)| *deadline <= now)
            .map(|(id, _)| id.to_owned())
            .collect();
        let mut commands = Vec::new();
        for id in expired {
            // Discarding a parent also retires its descendants' startup deadlines.
            if self.branch(&id)?.startup_deadline.is_some() {
                commands.extend(self.handle_branch_failed(&id, "Agent startup timed out".into())?);
            }
        }
        Ok(commands)
    }

    pub fn interrupt(&mut self) -> io::Result<Vec<AgentCommand>> {
        self.queued_prompts.clear();
        self.interrupt_writers()
    }

    pub(super) fn interrupt_writers(&mut self) -> io::Result<Vec<AgentCommand>> {
        self.pending_model_admission = None;
        self.pending_tool_reuse = None;
        self.clear_yield_boundaries();
        self.record_session_interruption(None, "Execution interrupted");
        self.interrupt_acceptance();
        let waits: Vec<_> = self.chances.values().filter(|chance| chance.wait.is_some())
            .map(|chance| chance.chance_id.clone()).collect();
        for id in waits {
            self.finish_chance_wait(&id)?;
        }
        let mut commands = self.retry_cleanup()?;
        for candidate in self.pending_candidates() {
            if self.pending_candidates().contains(&candidate) {
                commands.extend(self.discard_candidate(
                    &candidate,
                    DiscardedReason::Failed,
                    "User interrupted execution",
                )?);
            }
        }
        // An in-flight Promote may already have applied. Cancel both potential writers.
        let promoting: Vec<_> = self
            .branches
            .values()
            .filter(|branch| branch.status == BranchStatus::Promoting)
            .map(|branch| branch.branch_id.clone())
            .collect();
        for branch in promoting {
            commands.push(self.make_abort_command(&branch)?);
        }
        if let Some(branch_id) = self.authority_branch_id.clone()
            && (self.authority_running() || !self.branch(&branch_id)?.active_actions.is_empty())
        {
            commands.push(self.make_abort_command(&branch_id)?);
        }
        Ok(commands)
    }

    pub(super) fn interrupt_acceptance(&mut self) {
        if let Some(pending) = self.pending_acceptance.as_mut()
            && pending.request().is_some()
        {
            pending.interrupted = true;
        }
    }

    pub(super) fn acceptance_in_flight(&self) -> bool {
        self.work_operations().any(|work| matches!(
            work,
            ControlOperation::Promote(_, _)
                | ControlOperation::SuspendAcceptance(_)
                | ControlOperation::ResumeAcceptance(_)
        ))
            || self.pending_acceptance.as_ref().is_some_and(|pending| matches!(pending.stage, AcceptanceStage::Committing { .. }))
    }

    pub(super) fn shutdown_cleanup(&mut self) -> io::Result<Vec<AgentCommand>> {
        if self.acceptance_in_flight() {
            return Ok(Vec::new());
        }
        self.pending_acceptance = None;
        let ids: Vec<_> = self
            .branches
            .values()
            .filter(|branch| !branch.status.is_discarded())
            .map(|branch| branch.branch_id.clone())
            .collect();
        ids.into_iter().map(|id| self.begin_cleanup(&id)).collect()
    }

    pub(crate) fn retry_cleanup(&mut self) -> io::Result<Vec<AgentCommand>> {
        let failed: Vec<_> = self.branches.values()
            .filter(|branch| branch.cleanup_state == CleanupState::Failed)
            .map(|branch| (branch.branch_id.clone(), branch.execution_state.agent))
            .collect();
        let mut commands = Vec::new();
        for (id, agent) in failed {
            if agent == AgentExecutionState::Released {
                self.change_cleanup_state(&id, CleanupState::Pending, "Retrying Runtime cleanup")?;
            } else {
                commands.push(self.begin_cleanup(&id)?);
            }
        }
        Ok(commands)
    }

    pub fn cleanup_pending(&self) -> io::Result<bool> {
        if self.branches.values().any(|branch| branch.cleanup_state == CleanupState::Failed) {
            return Err(io::Error::other("Agent cleanup failed"));
        }
        Ok(self
            .pending_commands
            .values()
            .any(|command| command.operation == CommandOperation::Cleanup))
    }

    pub fn resolve_pending(
        &mut self,
        branch_id: &str,
        operation_id: &str,
        outcome: Value,
    ) -> io::Result<AgentCommand> {
        let generation = self.branch(branch_id)?.generation;
        let command_id = self.register(
            branch_id,
            CommandOperation::ResolvePending,
            Some(operation_id.to_string()),
            generation,
        )?;
        Ok(AgentCommand::ResolvePending {
            branch_id: branch_id.to_string(),
            operation_id: operation_id.to_string(),
            accepted: false,
            outcome: Some(outcome),
            command_id,
            generation,
        })
    }

    pub fn bind_environment(&mut self, branch_id: &str, environment_id: String) -> io::Result<()> {
        self.branch(branch_id)?;
        if environment_id.is_empty()
            || self
                .branches
                .values()
                .any(|record| record.environment_id.as_deref() == Some(&environment_id))
        {
            return Err(io::Error::other(
                "Runtime returned an empty or already bound Environment identity",
            ));
        }
        if self.branch(branch_id)?.environment_id.is_some() {
            return Err(io::Error::other(
                "Branch already has an Environment identity",
            ));
        }
        self.branch_mut(branch_id)?.environment_id = Some(environment_id);
        Ok(())
    }

    /// Releasing an Agent session does not clean its Runtime Environment.
    pub fn record_runtime_state(
        &mut self,
        branch_id: &str,
        state: RuntimeExecutionState,
    ) -> io::Result<()> {
        if self.branch(branch_id)?.execution_state.runtime == state {
            return Ok(());
        }
        self.branch_mut(branch_id)?.execution_state.runtime = state;
        self.emit_environment(branch_id, state)?;
        self.refresh_cleanup(branch_id)
    }

    pub(super) fn emit_environment(
        &mut self,
        branch_id: &str,
        state: RuntimeExecutionState,
    ) -> io::Result<()> {
        use crate::control_plane::observation::ObservationContent;
        let independent_instance = match state {
            RuntimeExecutionState::Unknown
            | RuntimeExecutionState::EnvironmentRequested
            | RuntimeExecutionState::Failed => None,
            RuntimeExecutionState::Cleaned => Some(false),
            _ => Some(self.branch(branch_id)?.environment_id.is_some()),
        };
        let configuration = BTreeMap::new();
        self.observe(ObservationContent::EnvironmentChanged {
                branch_id: branch_id.into(),
                state,
                independent_instance,
                parent_environment: None,
                configuration,
            });
        if state == RuntimeExecutionState::Cleaned {
            self.observe(ObservationContent::EnvironmentCleaned {
                    branch_id: branch_id.into(),
                    succeeded: true,
                    reason: Some("Runtime environment cleanup confirmed".into()),
                });
        }
        Ok(())
    }

    pub fn begin_cleanup(&mut self, branch_id: &str) -> io::Result<AgentCommand> {
        self.branch(branch_id)?;
        let command = self.make_cleanup_command(branch_id)?;
        self.change_status(
            branch_id,
            BranchStatus::Discarded,
            "Agent session cleanup requested",
        )?;
        self.change_cleanup_state(branch_id, CleanupState::Pending, "Agent session cleanup requested")?;
        Ok(command)
    }

    pub fn authority_failure(&self) -> Option<&str> {
        self.authority_branch_id
            .as_ref()
            .and_then(|id| self.branches.get(id))
            .and_then(|branch| branch.execution_state.failure.as_deref())
    }

    pub fn create_authority(
        &mut self,
        branch_id: impl Into<String>,
        prompt: impl Into<String>,
    ) -> io::Result<AgentCommand> {
        let branch_id = branch_id.into();
        if self.authority_branch_id.is_some() {
            return Err(invalid_input("tree already has an authority"));
        }
        self.insert_branch(
            &branch_id,
            None,
            BranchRole::Authority,
            BranchStatus::Running,
            None,
            None,
            (None, None),
        )?;
        self.change_authority(&branch_id)?;
        self.history_root_branch_id = Some(branch_id.clone());
        self.branch_mut(&branch_id)?.execution_state.agent = AgentExecutionState::StartRequested;
        let prompt = prompt.into();
        self.branch_mut(&branch_id)?.execution_state.turn_active = !prompt.is_empty();
        self.branch_mut(&branch_id)?.startup_deadline = Some(now_ms() + COMMAND_TIMEOUT_MS);
        Ok(AgentCommand::StartBranch {
            environment_id: self.branches[&branch_id].environment_id.clone(),
            execution_access: None,
            role: BranchRole::Authority,
            workspace: self.workspace(),
            branch_id,
            prompt,
        })
    }
}
