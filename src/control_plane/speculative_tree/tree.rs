
use super::*;
use std::path::Path;

impl BranchRecord {
    pub fn branch_id(&self) -> &str {
        &self.branch_id
    }
    pub fn environment_id(&self) -> Option<&str> {
        self.environment_id.as_deref()
    }
    pub fn parent_branch_id(&self) -> Option<&str> {
        self.parent_branch_id.as_deref()
    }
    pub fn role(&self) -> BranchRole {
        self.role
    }
    pub fn status(&self) -> BranchStatus {
        self.status
    }
    pub fn generation(&self) -> u64 {
        self.generation
    }
    pub fn execution_position(&self) -> &ExecutionPosition {
        &self.execution_position
    }
    pub fn chance_id(&self) -> Option<&str> {
        self.chance_id.as_deref()
    }
    pub fn assumption_set(&self) -> &[Assumption] {
        &self.assumption_set
    }
    pub fn execution_state(&self) -> &BranchExecutionState {
        &self.execution_state
    }
}

impl SpeculativeTree {
    pub fn agent_id(&self) -> &str {
        &self.agent_id
    }
    pub fn execution_id(&self) -> &str {
        &self.execution_id
    }
    pub fn run_id(&self) -> &str {
        self.run_id.as_deref().unwrap_or(&self.execution_id)
    }
    pub(crate) fn validate_recovery_identity(&self, run_id: Option<&str>) -> io::Result<()> {
        if Some(self.run_id()) != run_id
            || self.run_id.as_ref().is_some_and(|id| {
                self.execution_id
                    .strip_prefix(id)
                    .and_then(|suffix| suffix.strip_prefix(':'))
                    .and_then(|sequence| sequence.parse::<usize>().ok())
                    .is_none()
            })
        {
            return Err(io::Error::other("Recovery task identity mismatch"));
        }
        Ok(())
    }

    pub(crate) fn reopened_execution_scope(&self) -> Option<&str> {
        self.run_id.as_ref()?;
        self.execution_id.rsplit_once(':').map(|(_, scope)| scope)
    }
    pub fn history_root_branch_id(&self) -> Option<&str> {
        self.history_root_branch_id.as_deref()
    }
    pub fn authority_branch_id(&self) -> Option<&str> {
        self.authority_branch_id.as_deref()
    }
    pub fn branches(&self) -> &BTreeMap<String, BranchRecord> {
        &self.branches
    }
    pub fn chances(&self) -> &BTreeMap<String, ChanceRecord> {
        &self.chances
    }
    pub fn active_actions(&self) -> &BTreeMap<String, BTreeMap<String, ActionRecord>> {
        &self.active_actions
    }
    pub fn policy_binding(&self) -> Option<&Value> {
        self.policy_binding.as_ref()
    }
    pub fn runtime_binding(&self) -> Option<&Value> {
        self.runtime_binding.as_ref()
    }
    pub fn capability_view(&self) -> Option<&Value> {
        self.capability_view.as_ref()
    }
    pub fn local_policy_digest(&self) -> Option<&str> {
        self.local_policy_digest.as_deref()
    }
    pub fn workspace_root(&self) -> &Path {
        &self.workspace_root
    }

    pub fn set_execution_id(&mut self, execution_id: String) -> io::Result<()> {
        if self.authority_branch_id.is_some() && !self.recovering {
            return Err(invalid_input(
                "execution identity cannot change during execution",
            ));
        }
        self.execution_id = execution_id;
        Ok(())
    }

    pub fn set_agent_launch(&mut self, launch: crate::protocol::contract::AgentLaunch) {
        self.agent_launch = Some(launch);
    }

    pub fn agent_launch_for(&self, branch: &str) -> Option<crate::protocol::contract::AgentLaunch> {
        let mut launch = self.agent_launch.clone()?;
        launch.instance_id = Some(branch.to_string());
        launch
            .env
            .insert("ASCOUT_AGENT_BRANCH".into(), branch.into());
        Some(launch)
    }

    pub fn recovering(&self) -> bool {
        self.recovering
    }

    pub fn task_finishing(&self) -> bool {
        self.task_finishing
    }

    pub fn load_recovery(&mut self) {
        self.recovering = true;
    }

    pub(crate) fn pause_recovery(&mut self, at: u64) -> AgentCommand {
        self.recovering = true;
        self.recovery_paused_at.get_or_insert(at);
        AgentCommand::SuspendRecovery {
            branch_id: self.authority_branch_id.clone().unwrap_or_default(),
        }
    }

    pub(crate) fn continue_recovery(&mut self, at: u64) {
        if let Some(paused) = self.recovery_paused_at.take() {
            let elapsed = at.saturating_sub(paused);
            for branch in self.branches.values_mut() {
                if let Some(deadline) = &mut branch.startup_deadline {
                    *deadline = deadline.saturating_add(elapsed);
                }
            }
            for wait in self.chances.values_mut().filter_map(|chance| chance.wait.as_mut()) {
                wait.deadline_at = wait.deadline_at.saturating_add(elapsed);
            }
            for command in self.pending_commands.values_mut() {
                command.deadline_at = command.deadline_at.saturating_add(elapsed);
            }
        }
        self.recovering = false;
    }

    pub(crate) fn finish_task(&mut self) {
        self.task_finishing = true;
    }

    pub(crate) fn cancel_task(&mut self) -> io::Result<Vec<AgentCommand>> {
        self.recovering = false;
        self.task_finishing = true;
        self.interrupt()
    }

    pub(crate) fn complete_task(&mut self) {
        self.task_finishing = false;
    }

    pub fn task_writers_drained(&self) -> bool {
        self.active_actions
            .values()
            .all(|actions| actions.is_empty())
            && !self.pending_work()
            && !self.recovery_pending_commands()
            && self.branches.values().all(|branch| {
                branch.role == BranchRole::Authority
                    || (branch.status == BranchStatus::Cleaned
                        && (branch.execution_state.runtime == RuntimeExecutionState::Cleaned
                            || self.has_live_environment_dependents(&branch.branch_id)))
            })
    }
    pub fn drain_observations(
        &mut self,
    ) -> Vec<crate::control_plane::observation::ObservationContent> {
        std::mem::take(&mut self.pending_observations)
    }

    pub fn drain_records(&mut self) -> Vec<Value> {
        std::mem::take(&mut self.pending_records)
    }

    pub(crate) fn change_status(
        &mut self,
        id: &str,
        status: BranchStatus,
        reason: &str,
    ) -> io::Result<()> {
        if matches!(
            status,
            BranchStatus::Discarding
                | BranchStatus::Discarded
                | BranchStatus::Cleaning
                | BranchStatus::Cleaned
        ) {
            self.cancel_ui_prompts(Some(id), "Branch is closing");
        }
        let current = self.branch(id)?.clone();
        if current.status == status {
            return Ok(());
        }
        let clear_yield_boundary = current.role == BranchRole::Candidate && current.yield_only
            && (status == BranchStatus::Blocked(BlockedReason::ExtentReached)
                || status == BranchStatus::Finished && !current.execution_state.turn_active);
        if clear_yield_boundary {
            self.yield_boundary_results.remove(id);
        }
        if current.role == BranchRole::Candidate && current.chance_id.is_some()
            && !current.status.is_live_candidate() && status.is_live_candidate()
        {
            advance_version(&mut self.candidate_version);
        }
        let branch = if status.is_discarding_or_later() && self.policy_state.contains_key(id) {
            self.prediction_mut(id)?
        } else {
            self.branch_mut(id)?
        };
        branch.status = status;
        self.epoch += 1;
        if status.is_discarding_or_later() {
            self.policy_state.remove(id);
        }
        if matches!(status, BranchStatus::Discarding | BranchStatus::Discarded) {
            self.invalidate_chances_on_branch(id, reason)?;
        }
        self.pending_observations.push(
            crate::control_plane::observation::ObservationContent::StatusChanged {
                branch_id: id.into(),
                status,
                reason: Some(reason.into()),
            },
        );
        if status == BranchStatus::Promoted {
            self.queue_settlement(id, true)?;
        } else if status == BranchStatus::Discarded {
            self.queue_settlement(id, false)?;
        }
        Ok(())
    }

    pub(super) fn change_authority(&mut self, id: &str) -> io::Result<()> {
        self.branch(id)?;
        if self.authority_branch_id.as_deref() == Some(id) {
            return Ok(());
        }
        self.transcripts.materialize(id);
        advance_version(&mut self.authority_version);
        let previous = self.authority_branch_id.replace(id.into());
        if let Some(old) = &previous {
            self.prediction_mut(old)?.role = BranchRole::Candidate;
            self.cancel_ui_prompts(Some(old), "Branch is no longer the authority");
        }
        self.prediction_mut(id)?.role = BranchRole::Authority;
        self.pending_observations.push(
            crate::control_plane::observation::ObservationContent::AuthorityChanged {
                branch_id: id.into(),
                previous_authority: previous,
            },
        );
        for (prompt_id, (owner, prompt, visible)) in &mut self.ui_prompts {
            if owner == id && !*visible {
                *visible = true;
                self.pending_observations.push(
                    crate::control_plane::observation::ObservationContent::UiPromptRequested {
                        branch_id: id.into(),
                        prompt_id: prompt_id.clone(),
                        prompt: prompt.clone(),
                    },
                );
            }
        }
        Ok(())
    }
    pub fn with_workspace_path(
        agent_id: impl Into<String>,
        run_dir: impl Into<PathBuf>,
        workspace: impl Into<PathBuf>,
    ) -> io::Result<Self> {
        let mut tree = Self::new(agent_id.into());
        tree.workspace_root = run_dir.into();
        tree.workspace_path = Some(workspace.into());
        Ok(tree)
    }

    pub fn with_workspace(
        agent_id: impl Into<String>,
        root: impl Into<PathBuf>,
    ) -> io::Result<Self> {
        let mut tree = Self::new(agent_id.into());
        tree.workspace_root = root.into();
        Ok(tree)
    }

    pub(crate) fn reopen_ended(
        run_dir: &Path,
        run_id: &str,
        sequence: usize,
        bindings: &Value,
    ) -> io::Result<Self> {
        let mut tree = Self::with_workspace_path(
            "agent",
            run_dir,
            bindings
                .get("workspace_path")
                .and_then(Value::as_str)
                .map(PathBuf::from)
                .unwrap_or_else(|| run_dir.join("workspace")),
        )?;
        tree.run_id = Some(run_id.into());
        tree.set_execution_id(format!("{run_id}:{sequence}"))?;
        tree.policy_binding = bindings.get("policy_binding").cloned();
        tree.runtime_binding = bindings.get("runtime_binding").cloned();
        tree.capability_view = bindings.get("capability_view").cloned();
        tree.local_policy_digest = bindings["local_policy_digest"].as_str().map(str::to_owned);
        Ok(tree)
    }

    pub fn workspace(&self) -> PathBuf {
        self.workspace_path
            .clone()
            .unwrap_or_else(|| self.workspace_root.join("workspace"))
    }

    pub fn workspace_path(&self) -> Option<&Path> {
        self.workspace_path.as_deref()
    }

    pub fn can_invoke_tool(&self, branch_id: &str) -> bool {
        self.authority_branch_id.as_deref() == Some(branch_id)
            && self.branches.get(branch_id).is_some_and(|branch| {
                branch.status.is_live_authority()
                    && branch.execution_state.agent == AgentExecutionState::Running
            })
    }

    pub fn authority_ready(&self) -> bool {
        self.authority_branch_id
            .as_ref()
            .and_then(|id| self.branches.get(id))
            .is_some_and(|branch| {
                branch.execution_state.agent == AgentExecutionState::Running
                    && !matches!(
                        branch.status,
                        BranchStatus::Cleaning | BranchStatus::Cleaned
                    )
            })
    }

    pub fn authority_running(&self) -> bool {
        self.authority_branch_id
            .as_ref()
            .and_then(|id| self.branches.get(id))
            .is_some_and(|branch| branch.execution_state.turn_active)
    }

    pub fn next_deadline(&self) -> Option<u64> {
        if self.stopping {
            return self.shutdown_deadline;
        }
        self.startup_deadlines()
            .map(|(_, deadline)| deadline)
            .chain(self.chances.values().filter_map(|chance| chance.wait.map(|wait| wait.deadline_at)))
            .chain(self.pending_commands.values().map(|command| command.deadline_at))
            .min()

    }

    pub(super) fn work_operations(&self) -> impl Iterator<Item = &ControlOperation> {
        self.pending_work.values().map(|work| &work.operation)
    }

    pub(super) fn insert_branch(
        &mut self,
        branch_id: &str,
        parent_branch_id: Option<String>,
        role: BranchRole,
        status: BranchStatus,
        chance_id: Option<String>,
        (speculation_kind, speculation_started_at_ms): (Option<ActionKind>, Option<u64>),
    ) -> io::Result<()> {
        if self.branches.contains_key(branch_id) {
            return Err(invalid_input("branch id already exists"));
        }
        let generation = self.next_generation;
        self.next_generation = self
            .next_generation
            .checked_add(1)
            .ok_or_else(|| invalid_input("generation counter exhausted"))?;
        if let Some(state) = parent_branch_id.as_ref().and_then(|id| self.policy_state.get(id)) {
            self.policy_state.insert(branch_id.into(), state.clone());
        }
        if role == BranchRole::Candidate {
            advance_version(&mut self.candidate_version);
        }
        self.branches.insert(
            branch_id.to_string(),
            BranchRecord {
                version: 0,
                prediction_version: 0,
                branch_id: branch_id.to_string(),
                environment_id: None,
                parent_branch_id,
                role,
                status,
                generation,
                execution_position: Default::default(),
                chance_id: chance_id.clone(),
                assumption_set: Vec::new(),
                yield_only: false,
                yielded_action_ids: BTreeSet::new(),
                startup_deadline: None,
                cleanup_failed: false,
                execution_state: Default::default(),
            },
        );
        self.pending_observations.push(
            crate::control_plane::observation::ObservationContent::BranchCreated {
                branch_id: branch_id.into(),
                parent_branch_id: self.branch(branch_id)?.parent_branch_id.clone(),
                role,
                chance_id,
                speculation_kind,
                speculation_started_at_ms,
            },
        );
        if let Some(started_at_ms) = speculation_started_at_ms {
            self.speculations.insert(
                branch_id.to_string(),
                SpeculationRecord {
                    started_at_ms,
                    kind: speculation_kind,
                    settled: false,
                },
            );
        }
        self.epoch += 1;
        self.pending_observations.push(
            crate::control_plane::observation::ObservationContent::StatusChanged {
                branch_id: branch_id.into(),
                status,
                reason: Some("Branch created".into()),
            },
        );
        self.emit_environment(branch_id, RuntimeExecutionState::Unknown)?;
        Ok(())
    }

    pub fn branch(&self, branch_id: &str) -> io::Result<&BranchRecord> {
        self.branches
            .get(branch_id)
            .ok_or_else(|| invalid_input("branch does not exist"))
    }

    pub(crate) fn branch_mut(&mut self, branch_id: &str) -> io::Result<&mut BranchRecord> {
        let branch = self.branches.get_mut(branch_id)
            .ok_or_else(|| invalid_input("branch does not exist"))?;
        advance_version(&mut branch.version);
        if branch.is_pending_candidate() {
            advance_version(&mut self.candidate_version);
        }
        Ok(branch)
    }

    // Predict can run alongside execution of its originating action. Its
    // assumptions, role and Policy state must stay stable, but execution can move.
    pub(super) fn prediction_mut(&mut self, branch_id: &str) -> io::Result<&mut BranchRecord> {
        let branch = self.branch_mut(branch_id)?;
        advance_version(&mut branch.prediction_version);
        Ok(branch)
    }

    pub(super) fn command_id(&mut self, operation: CommandOperation) -> io::Result<String> {
        let id = format!(
            "command-{}-{}",
            self.next_command_id,
            operation_name(operation)
        );
        self.next_command_id = self
            .next_command_id
            .checked_add(1)
            .ok_or_else(|| invalid_input("command counter exhausted"))?;
        Ok(id)
    }

    pub(super) fn register(
        &mut self,
        branch_id: &str,
        operation: CommandOperation,
        operation_id: Option<String>,
        generation: u64,
    ) -> io::Result<String> {
        self.branch(branch_id)?;
        let id = self.command_id(operation)?;
        self.pending_commands.insert(
            id.clone(),
            PendingCommand {
                branch_id: branch_id.to_string(),
                operation,
                operation_id,
                generation,
                deadline_at: now_ms() + COMMAND_TIMEOUT_MS,
            },
        );
        Ok(id)
    }

    pub(super) fn make_abort_command(&mut self, branch_id: &str) -> io::Result<AgentCommand> {
        let generation = self.branch(branch_id)?.generation;
        let command_id = self.register(branch_id, CommandOperation::Abort, None, generation)?;
        Ok(AgentCommand::Abort {
            branch_id: branch_id.into(),
            command_id,
            generation,
        })
    }

    pub(super) fn make_cancel_acceptance(
        &mut self,
        authority_branch_id: &str,
    ) -> io::Result<AgentCommand> {
        let generation = self.branch(authority_branch_id)?.generation;
        let command_id = self.register(
            authority_branch_id,
            CommandOperation::CancelAcceptance,
            None,
            generation,
        )?;
        Ok(AgentCommand::CancelAcceptance {
            branch_id: authority_branch_id.into(),
            command_id,
            generation,
        })
    }

    pub(super) fn make_prepare_acceptance(
        &mut self,
        branch_id: &str,
        target_suspended: bool,
        part: bool,
    ) -> io::Result<AgentCommand> {
        let generation = self.branch(branch_id)?.generation;
        let authority_branch_id = self
            .transfer_target(self.branch(branch_id)?, part)
            .ok_or_else(|| invalid_input("acceptance target is no longer eligible"))?
            .to_owned();
        let command_id = self.register(
            branch_id,
            CommandOperation::PrepareAcceptance,
            None,
            generation,
        )?;
        Ok(AgentCommand::PrepareAcceptance {
            branch_id: branch_id.into(),
            authority_branch_id,
            target_suspended,
            part,
            reuse_tool_result: self.pending_acceptance.as_ref()
                .filter(|(candidate, _)| candidate == branch_id)
                .and_then(|(_, record)| record["part"].get("reuse_tool_result"))
                .cloned(),
            command_id,
            generation,
        })
    }

    pub(super) fn make_promote_command(
        &mut self,
        branch_id: &str,
        notification: Option<String>,
        part: bool,
    ) -> io::Result<AgentCommand> {
        let branch = self.branch(branch_id)?;
        if branch.yield_only && !part {
            return Err(invalid_input("Yield-only branch cannot be promoted"));
        }
        let generation = branch.generation;
        let command_id = self.register(branch_id, CommandOperation::Promote, None, generation)?;
        Ok(AgentCommand::Promote {
            branch_id: branch_id.to_string(),
            reuse_parent_environment: false,
            notification,
            parent_branch_id: None,
            execution_access: None,
            part,
            reuse_tool_result: None,
            command_id,
            generation,
        })
    }

    pub(super) fn make_discard_command(&mut self, branch_id: &str) -> io::Result<AgentCommand> {
        let generation = self.branch(branch_id)?.generation;
        let command_id = self.register(branch_id, CommandOperation::Discard, None, generation)?;
        Ok(AgentCommand::Discard {
            branch_id: branch_id.to_string(),
            command_id,
            generation,
        })
    }

    pub(super) fn make_cleanup_command(&mut self, branch_id: &str) -> io::Result<AgentCommand> {
        let generation = self.branch(branch_id)?.generation;
        let command_id = self.register(branch_id, CommandOperation::Cleanup, None, generation)?;
        Ok(AgentCommand::Cleanup {
            branch_id: branch_id.to_string(),
            workspace: self.workspace(),
            command_id,
            generation,
        })
    }
}
