
use super::*;

impl SpeculativeTree {
    pub fn drain_ui_commands(&mut self) -> Vec<AgentCommand> {
        std::mem::take(&mut self.ui_commands)
    }

    pub(super) fn close_ui_prompt(&mut self, id: &str, cancelled: bool, reason: Option<String>) {
        if let Some((branch_id, _, visible)) = self.ui_prompts.remove(id) {
            if visible {
                self.pending_observations.push(
                    crate::control_plane::observation::ObservationContent::UiPromptResolved {
                        branch_id,
                        prompt_id: id.into(),
                        cancelled,
                        reason,
                    },
                );
            }
        }
    }

    pub(super) fn cancel_ui_prompts(&mut self, branch: Option<&str>, reason: &str) {
        let ids: Vec<_> = self
            .ui_prompts
            .iter()
            .filter(|(_, (owner, _, _))| branch.is_none_or(|branch| owner == branch))
            .map(|(id, (owner, _, _))| (id.clone(), owner.clone()))
            .collect();
        for (prompt_id, branch_id) in ids {
            self.close_ui_prompt(&prompt_id, true, Some(reason.into()));
            self.ui_commands.push(AgentCommand::UiPromptAnswer {
                branch_id,
                prompt_id,
                answer: Value::Null,
                cancelled: true,
                reason: Some(reason.into()),
            });
        }
    }

    pub fn answer_ui_prompt(
        &mut self,
        prompt_id: String,
        answer: Value,
        cancelled: bool,
    ) -> io::Result<AgentCommand> {
        let (branch_id, prompt, _) = self
            .ui_prompts
            .get(&prompt_id)
            .ok_or_else(|| invalid_input("Unknown, already answered or cancelled prompt_id"))?;
        if self.stopping || self.authority_branch_id.as_ref() != Some(branch_id) {
            return Err(invalid_input(
                "Prompt does not belong to the current authority",
            ));
        }
        if !cancelled
            && !match prompt.kind.as_str() {
                "confirm" => answer.is_boolean(),
                "select" => answer
                    .as_str()
                    .is_some_and(|s| prompt.options.iter().any(|o| o == s)),
                "input" | "editor" => answer.is_string(),
                _ => false,
            }
        {
            return Err(invalid_input("Invalid answer for this prompt"));
        }
        let branch_id = branch_id.clone();
        self.close_ui_prompt(&prompt_id, cancelled, None);
        Ok(AgentCommand::UiPromptAnswer {
            branch_id,
            prompt_id,
            answer,
            cancelled,
            reason: None,
        })
    }

    pub fn get_commands(&mut self, request_id: String) -> io::Result<Option<AgentCommand>> {
        let branch_id = self
            .authority_branch_id
            .clone()
            .ok_or_else(|| invalid_input("No authority session"))?;
        if let Some(commands) = &self.command_catalog {
            self.pending_observations.push(
                crate::control_plane::observation::ObservationContent::CommandsListed {
                    branch_id,
                    request_id,
                    commands: commands.clone(),
                },
            );
        }
        Ok(None)
    }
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
        !self.task_finishing
            && !self.stopping
            && self.queued_prompts.is_empty()
            && self.authority_ready()
            && !self.authority_running()
            && !self
                .branches
                .values()
                .any(|branch| branch.status == BranchStatus::Promoting)
    }

    pub fn continue_authority(&mut self, prompt: String) -> io::Result<Option<AgentCommand>> {
        if self.task_finishing
            || self.stopping
            || !self.authority_ready()
            || self.authority_running()
            || self
                .branches
                .values()
                .any(|branch| branch.status == BranchStatus::Promoting)
        {
            return Ok(None);
        }
        let branch_id = self.authority_branch_id.clone().unwrap();
        self.branch_mut(&branch_id)?.execution_state.turn_active = true;
        Ok(Some(AgentCommand::Prompt { branch_id, prompt }))
    }

    pub fn is_stopping(&self) -> bool {
        self.stopping
    }

    pub(super) fn startup_deadlines(&self) -> impl Iterator<Item = (&str, u64)> {
        self.branches.values().filter_map(|branch| {
            let deadline = branch.startup_deadline?;
            (branch.execution_state.agent == AgentExecutionState::StartRequested
                && !self.work_operations().any(|work| work.branch() == Some(branch.branch_id.as_str())))
                .then_some((branch.branch_id.as_str(), deadline))
        })
    }

    pub fn check_command_deadlines(&mut self) -> io::Result<()> {
        if self
            .shutdown_deadline
            .is_some_and(|deadline| deadline <= now_ms())
        {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "Agent shutdown incomplete: cleanup or connection drain timed out",
            ));
        }
        if self.stopping {
            // Keep accepting late receipts while the shutdown deadline governs draining.
            return Ok(());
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
        if let Some((branch, _)) = self.startup_deadlines().find(|(_, deadline)| *deadline <= now) {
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
        Ok(())
    }

    pub fn interrupt(&mut self) -> io::Result<Vec<AgentCommand>> {
        self.pending_model_admission = None;
        self.yield_boundary_results.clear();
        self.cancel_ui_prompts(None, "Execution interrupted");
        self.queued_prompts.clear();
        if let Some((_, record)) = self.pending_acceptance.as_mut()
            && record.get("outcome").is_none()
        {
            record["interrupted"] = Value::Bool(true);
        }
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
        if let Some(branch_id) = self.authority_branch_id.clone() {
            commands.push(self.make_abort_command(&branch_id)?);
        }
        Ok(commands)
    }

    pub(super) fn acceptance_in_flight(&self) -> bool {
        self.work_operations().any(|work| match work {
            ControlOperation::Promote(_, record) => record.get("full").is_some(),
            ControlOperation::SuspendAcceptance(_) | ControlOperation::ResumeAcceptance(_) => true,
            _ => false,
        })
            || self.pending_acceptance.as_ref().is_some_and(|(_, record)| record.get("outcome").is_some())
    }

    pub fn begin_shutdown(&mut self) -> io::Result<Vec<AgentCommand>> {
        self.cancel_ui_prompts(None, "Session shutdown");
        if !self.stopping {
            self.stopping = true;
            self.shutdown_deadline = Some(now_ms() + 10_000);
            self.queued_prompts.clear();
        }
        self.shutdown_cleanup()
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
            _ => Some(true),
        };
        let configuration = BTreeMap::new();
        self.pending_observations
            .push(ObservationContent::EnvironmentChanged {
                branch_id: branch_id.into(),
                state,
                independent_instance,
                parent_environment: None,
                configuration,
            });
        if state == RuntimeExecutionState::Cleaned {
            self.pending_observations
                .push(ObservationContent::EnvironmentCleaned {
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
