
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
    pub fn cleanup_state(&self) -> CleanupState {
        self.cleanup_state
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
    pub fn active_actions(&self) -> BTreeMap<String, &BTreeMap<String, ActionRecord>> {
        self.branches
            .values()
            .filter(|branch| !branch.active_actions.is_empty())
            .map(|branch| (branch.branch_id.clone(), &branch.active_actions))
            .collect()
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
        if self.authority_branch_id.is_some() {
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

    pub fn task_writers_drained(&self) -> bool {
        !self.pending_work()
            && !self.pending_commands()
            && self.branches.values().all(|branch| {
                let exhausted_candidate = branch.role == BranchRole::Candidate
                    && branch.status.is_discarded()
                    && branch.cleanup_state == CleanupState::Failed
                    && branch.cleanup_attempts >= 2
                    && !self.has_live_environment_dependents(&branch.branch_id);
                (exhausted_candidate || branch.active_actions.is_empty())
                    && (exhausted_candidate
                        || (!branch.status.is_discarded() && branch.role == BranchRole::Authority)
                        || branch.cleanup_state == CleanupState::Done
                        || (branch.cleanup_state == CleanupState::Pending
                            && branch.execution_state.agent == AgentExecutionState::Released
                            && self.has_live_environment_dependents(&branch.branch_id)))
            })
    }
    pub fn branch_id_for_environment(&self, env_id: &str) -> Option<&str> {
        self.branches
            .values()
            .find(|b| b.environment_id.as_deref() == Some(env_id))
            .map(|b| b.branch_id.as_str())
    }

    pub(crate) fn drain_events(&mut self) -> Vec<TreeEvent> {
        std::mem::take(&mut self.pending_events)
    }

    pub(super) fn observe(&mut self, content: ObservationContent) {
        self.pending_events.push(TreeEvent::Observation(content));
    }

    pub(super) fn record_session_interruption(&mut self, branch_id: Option<&str>, reason: &'static str) {
        self.pending_events.push(TreeEvent::SessionInterrupted {
            branch_id: branch_id.map(str::to_owned),
            reason,
        });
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
        if status.is_discarded() {
            self.deferred_admits.retain(|(branch, _), _| branch != id);
            self.pending_deferred_forks.retain(|(branch, _), _| branch != id);
            self.record_session_interruption(Some(id), "Branch is closing");
        }
        let current = self.branch(id)?;
        if current.status == status {
            return Ok(());
        }
        let clear_yield_boundary = current.role == BranchRole::Candidate && current.yielded
            && (status == BranchStatus::Blocked(BlockedReason::ExtentReached)
                || status == BranchStatus::Finished && !current.execution_state.turn_active);
        let discard_usage = (status.is_discarded() && current.role == BranchRole::Candidate)
            .then(|| current.usage_totals.clone());
        let policy_changed = status.is_discarded() && !current.policy_state.is_empty();
        if current.role == BranchRole::Candidate && current.chance_id.is_some()
            && !current.status.is_live_candidate() && status.is_live_candidate()
        {
            advance_version(&mut self.candidate_version);
        }
        let branch = if policy_changed {
            self.prediction_mut(id)?
        } else {
            self.branch_mut(id)?
        };
        branch.status = status;
        if clear_yield_boundary {
            branch.yield_boundary_results = None;
        }
        if let Some(speculation) = branch.speculation.as_mut() {
            let now = std::time::Instant::now();
            if matches!(status, BranchStatus::Blocked(_))
                || (status == BranchStatus::Finished && !branch.execution_state.turn_active)
            {
                speculation.timing.begin_stall(now);
            } else if matches!(status, BranchStatus::Running | BranchStatus::Promoted) {
                speculation.timing.end_stall(now);
            }
        }
        if status.is_discarded() {
            branch.startup_deadline = None;
            branch.policy_state.clear();
            branch.candidate_policy_keys.clear();
        }
        if let Some(usage) = discard_usage {
            self.tree_usage.speculative_discarded.add_assign(&usage);
        }
        self.epoch += 1;
        if status.is_discarded() {
            self.invalidate_chances_on_branch(id, reason)?;
        }
        self.observe(
            crate::control_plane::observation::ObservationContent::StatusChanged {
                branch_id: id.into(),
                status,
                reason: Some(reason.into()),
            },
        );
        if status == BranchStatus::Promoted {
            self.queue_settlement(id, true)?;
        } else if status == BranchStatus::Discarded {
            self.change_cleanup_state(id, CleanupState::Pending, reason)?;
        }
        Ok(())
    }

    pub(super) fn change_cleanup_state(
        &mut self,
        id: &str,
        state: CleanupState,
        reason: &str,
    ) -> io::Result<()> {
        if self.branch(id)?.cleanup_state != state {
            self.branch_mut(id)?.cleanup_state = state;
            self.observe(
                crate::control_plane::observation::ObservationContent::CleanupStateChanged {
                    branch_id: id.into(),
                    cleanup_state: state,
                    reason: Some(reason.into()),
                },
            );
        }
        Ok(())
    }

    pub(super) fn agent_cleanup_confirmed(&self, branch: &BranchRecord) -> bool {
        branch.execution_state.agent == AgentExecutionState::Released
            && !self.pending_commands.values().any(|command| {
                command.branch_id == branch.branch_id && command.operation == CommandOperation::Cleanup
            })
    }

    pub(super) fn refresh_cleanup(&mut self, id: &str) -> io::Result<()> {
        let branch = self.branch(id)?;
        if branch.cleanup_state == CleanupState::Pending
            && self.agent_cleanup_confirmed(branch)
            && (branch.execution_state.runtime == RuntimeExecutionState::Cleaned
                || (branch.environment_id.is_none()
                    && !self.work_operations().any(|work| {
                        matches!(work, ControlOperation::Establish(cmd) if cmd.branch_id() == id)
                    })))
        {
            self.change_cleanup_state(id, CleanupState::Done, "Branch resources released")?;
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
        if previous.is_some() {
            self.invalidate_session_tool_cache_on_promote(id);
        }
        let inherited_progress = previous
            .as_deref()
            .and_then(|old| self.branches.get(old))
            .map(|old| old.progress.clone());
        if let Some(old) = &previous {
            self.prediction_mut(old)?.role = BranchRole::Candidate;
            self.record_session_interruption(Some(old), "Branch is no longer the authority");
        }
        {
            let promoted = self.prediction_mut(id)?;
            promoted.role = BranchRole::Authority;
            promoted.env_fork_started_at_ms = None;
            promoted.unclosed_ancestor_writes = UnclosedAncestorWrites::default();
            if let Some(old_progress) = inherited_progress {
                promoted.progress.inherit_authority_io(&old_progress);
            }
        }
        self.observe(
            crate::control_plane::observation::ObservationContent::AuthorityChanged {
                branch_id: id.into(),
                previous_authority: previous,
            },
        );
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

    #[cfg(test)]
    pub(crate) fn with_workspace(
        agent_id: impl Into<String>,
        root: impl Into<PathBuf>,
    ) -> io::Result<Self> {
        let mut tree = Self::new(agent_id.into());
        tree.workspace_root = root.into();
        Ok(tree)
    }

    pub(crate) fn reopen_execution(&mut self, run_id: &str, sequence: usize) -> io::Result<()> {
        self.run_id = Some(run_id.into());
        self.set_execution_id(format!("{run_id}:{sequence}"))
    }

    pub fn workspace(&self) -> PathBuf {
        self.workspace_path
            .clone()
            .unwrap_or_else(|| self.workspace_root.join("workspace"))
    }

    pub fn workspace_path(&self) -> Option<&Path> {
        self.workspace_path.as_deref()
    }

    pub fn bind_filesystem_mounts(&mut self) {
        self.isolated_mounts = vec![MountSpec { target: "/".to_owned(), publish: true }];
    }

    pub(crate) fn mount_resolver(&self) -> metrics::MountResolver<'_> {
        metrics::MountResolver::new(&self.isolated_mounts)
    }

    pub(crate) fn can_promote_unclosed(&self, branch: &BranchRecord) -> bool {
        let u = &branch.unclosed_ancestor_writes;
        if !u.published.is_empty() || u.truncated || u.ephemeral_read_tainted {
            return false;
        }
        if u.ephemeral.is_empty() {
            return true;
        }
        if branch
            .active_actions
            .values()
            .any(|action| action.action_kind == ActionKind::ToolExecution)
        {
            return false;
        }
        match branch.progress.action_reads.as_deref() {
            Some(reads) => !reads.is_truncated() && !reads.overlaps_writes(&u.ephemeral),
            None => {
                self.metrics
                    .contains(&crate::control_plane::policy::PolicyMetric::ActionReads)
                    || branch.progress.tool_executions == 0
            }
        }
    }


    pub fn authority_ready(&self) -> bool {
        self.authority_branch_id
            .as_ref()
            .and_then(|id| self.branches.get(id))
            .is_some_and(|branch| {
                branch.execution_state.agent == AgentExecutionState::Running
                    && !branch.status.is_discarded()
            })
    }

    pub fn authority_running(&self) -> bool {
        self.authority_branch_id
            .as_ref()
            .and_then(|id| self.branches.get(id))
            .is_some_and(|branch| branch.execution_state.turn_active)
    }

    pub fn next_deadline(&self) -> Option<u64> {
        if self.is_stopping() {
            return self.shutdown_deadline();
        }
        self.startup_deadlines()
            .map(|(_, deadline)| deadline)
            .chain(self.pending_commands.values().map(|command| command.deadline_at))
            .chain(self.deferred_admits.values()
                .filter(|deferred| self.recheck_eligible(&deferred.request, deferred.admitted))
                .map(|deferred| deferred.recheck_at_ms))
            .chain((!self.pending_deferred_forks.is_empty()).then(|| now_ms().saturating_add(10)))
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
        rule_name: Option<String>,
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
        let policy_state = parent_branch_id
            .as_ref()
            .and_then(|id| self.branches.get(id))
            .map(|branch| branch.policy_state.iter()
                .filter(|(key, _)| !branch.candidate_policy_keys.contains(*key))
                .map(|(key, value)| (key.clone(), value.clone())).collect())
            .unwrap_or_default();
        if role == BranchRole::Candidate {
            advance_version(&mut self.candidate_version);
        }
        self.branches.insert(
            branch_id.to_string(),
            BranchRecord {
                progress: BranchProgress { started_at_ms: now_ms(), ..Default::default() },
                active_actions: Default::default(),
                action_facts: Default::default(),
                speculation: speculation_started_at_ms.map(|started_at_ms| SpeculationRecord {
                    started_at_ms,
                    kind: speculation_kind,
                    settled: false,
                    validation_duration_ms: None,
                    reused_tool_duration_ms: None,
                    timing: CandidateTiming::default(),
                }),
                model_usage: Default::default(),
                usage_totals: Default::default(),
                tool_finished_at_ms: Default::default(),
                policy_state,
                candidate_policy_keys: Default::default(),
                synced_authority_actions: Default::default(),
                yielded_results: Default::default(),
                yield_boundary_results: Default::default(),
                deferred_validation: Default::default(),
                cached_match: None,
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
                predict_chance_id: None,
                rule_name,
                proposal_id: None,
                assumption_set: Vec::new(),
                env_fork_started_at_ms: None,
                unclosed_ancestor_writes: UnclosedAncestorWrites::default(),
                yielded_action_ids: BTreeSet::new(),
                yielded_files: BTreeSet::new(),
                reused_source_actions: BTreeSet::new(),
                yielded: false,
                reattached: false,
                survive_promotion: false,
                preempted: false,
                startup_deadline: None,
                cleanup_state: CleanupState::NotNeeded,
                cleanup_attempts: 0,
                execution_state: Default::default(),
            },
        );
        self.observe(
            crate::control_plane::observation::ObservationContent::BranchCreated {
                branch_id: branch_id.into(),
                parent_branch_id: self.branch(branch_id)?.parent_branch_id.clone(),
                role,
                chance_id,
                speculation_kind,
                speculation_started_at_ms,
            },
        );
        self.epoch += 1;
        self.observe(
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
            keep_candidate: self.pending_acceptance.as_ref().and_then(PendingAcceptance::request)
                .is_some_and(|request| request.keep_candidate),
            reuse_tool_result: self.pending_acceptance.as_ref()
                .filter(|pending| pending.branch_id == branch_id)
                .and_then(PendingAcceptance::request)
                .and_then(|request| match &request.kind {
                    AcceptanceKind::Part(part) => part.reuse.as_ref().map(|reuse| serde_json::json!(reuse)),
                    AcceptanceKind::Full => None,
                }),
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
        if !part && !self.can_promote_unclosed(branch) {
            return Err(invalid_input("Branch cannot be promoted"));
        }
        let parent_branch_id = self
            .chance_parent(branch)
            .ok_or_else(|| invalid_input("missing acceptance parent"))?
            .to_owned();
        let generation = branch.generation;
        let replace = !part && (branch.yielded || branch.reattached);
        let command_id = self.register(branch_id, CommandOperation::Promote, None, generation)?;
        Ok(AgentCommand::Promote {
            branch_id: branch_id.to_string(),
            parent_branch_id,
            replace,
            notification,
            execution_access: None,
            part,
            results: Vec::new(),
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

#[cfg(test)]
mod fork_anchor_tests {
    use super::*;
    use crate::control_plane::policy::PolicyMetric;
    use serde_json::json;

    fn spawn_candidate(tree: &mut SpeculativeTree, parent: &str, op: &str, ts: u64) -> (String, String) {
        let chance_id = tree
            .admit_chance(parent, op, "model", None, json!({}), None, Some(ts))
            .unwrap();
        let AgentCommand::StartCandidate { branch_id, .. } = tree
            .create_candidate(&chance_id, None, &json!({"kind": "model_output"}))
            .unwrap()
        else {
            unreachable!()
        };
        (chance_id, branch_id)
    }

    #[test]
    fn promoted_authority_clears_fork_anchor_for_subsequent_candidates() {
        let mut tree = SpeculativeTree::new("agent-1".into());
        tree.execution_id = "task-1".into();
        tree.metrics.push(PolicyMetric::ActionWrites);
        tree.create_authority("authority", "").unwrap();
        tree.handle_message(AgentMessage::BranchStarted { branch_id: "authority".into() }).unwrap();

        let (_c1_id, c1) = spawn_candidate(&mut tree, "authority", "model-1", 100);
        assert_eq!(tree.branches[&c1].env_fork_started_at_ms, Some(100));

        tree.branch_mut(&c1).unwrap().unclosed_ancestor_writes.ephemeral.insert("/tmp/ephem".into());
        tree.change_authority(&c1).unwrap();
        assert_eq!(tree.branches[&c1].env_fork_started_at_ms, None);
        assert_eq!(tree.branches[&c1].unclosed_ancestor_writes, UnclosedAncestorWrites::default());

        tree.handle_message(AgentMessage::ActionStarted {
            task_id: "task-1".into(),
            branch_id: c1.clone(),
            action_id: "edit-1".into(),
            action_kind: ActionKind::ToolExecution,
            name: "edit".into(),
            arguments: json!({}),
            parent_action_id: None,
            checkpoint: None,
            timestamp_ms: 140,
        }).unwrap();
        tree.handle_message(AgentMessage::ActionFinished {
            task_id: "task-1".into(),
            branch_id: c1.clone(),
            action_id: "edit-1".into(),
            action_kind: ActionKind::ToolExecution,
            status: ActionStatus::Succeeded,
            result: json!({"tool_name": "edit", "payload": "ok"}),
            evidence: Some(json!({"action_writes": {"paths": ["/work/test.py"], "truncated": false}})),
            timestamp_ms: 150,
        }).unwrap();

        let (c2_id, c2) = spawn_candidate(&mut tree, &c1, "model-2", 200);
        assert_eq!(tree.branches[&c2].env_fork_started_at_ms, Some(200));

        let suffix = crate::control_plane::coordination::extract_authority_suffix(
            &tree, Some(&c2_id), Some(&c1), Some(&c2),
        );
        assert_eq!(suffix["action_writes"], json!({"by_action": [], "mounts": {}, "truncated": false}));
    }

    #[test]
    fn deferred_promote_requires_complete_disjoint_post_fork_io() {
        for (read, write, dir, truncated, expected) in [
            ("/work/read", "/work/write", "/work", "", true),
            ("/tmp/change", "/work/write", "/work", "", false),
            ("/work/read", "/tmp/change", "/work", "", false),
            ("/work/read", "/work/write", "/tmp", "", false),
            ("/work/read", "/work/write", "/work", "reads", false),
            ("/work/read", "/work/write", "/work", "writes", false),
            ("/work/read", "/work/write", "/work", "post", false),
        ] {
            let mut tree = SpeculativeTree::new("agent-1".into());
            tree.execution_id = "task-1".into();
            tree.metrics.extend([PolicyMetric::ActionReads, PolicyMetric::ActionWrites]);
            tree.create_authority("authority", "").unwrap();
            let (chance_id, branch_id) = spawn_candidate(&mut tree, "authority", "model", 100);
            let chance = tree.chance_mut(&chance_id).unwrap();
            chance.deferred_forked = true;
            chance.authority_evidence = Some(json!({"action_writes_post_fork": {
                "paths": ["/tmp/change"], "truncated": truncated == "post"
            }}));
            tree.handle_message(AgentMessage::ActionStarted {
                task_id: "task-1".into(), branch_id: branch_id.clone(), action_id: "tool".into(),
                action_kind: ActionKind::ToolExecution, name: "bash".into(), arguments: json!({}),
                parent_action_id: None, checkpoint: None, timestamp_ms: 110,
            }).unwrap();
            assert!(!tree.can_promote_after_fork(&tree.branches[&branch_id]));
            tree.handle_message(AgentMessage::ActionFinished {
                task_id: "task-1".into(), branch_id: branch_id.clone(), action_id: "tool".into(),
                action_kind: ActionKind::ToolExecution, status: ActionStatus::Succeeded,
                result: json!({}), timestamp_ms: 120,
                evidence: Some(json!({
                    "action_reads": {"paths": [read], "dir_listings": [dir], "truncated": truncated == "reads"},
                    "action_writes": {"paths": [write], "truncated": truncated == "writes"},
                })),
            }).unwrap();
            assert_eq!(tree.can_promote_after_fork(&tree.branches[&branch_id]), expected,
                "read={read}, write={write}, dir={dir}, truncated={truncated}");
            tree.ignore_globs.push("/tmp/change".into());
            assert_eq!(tree.can_promote_after_fork(&tree.branches[&branch_id]), truncated != "post");
        }
    }

    #[test]
    fn nested_candidate_uses_own_fork_timestamp_relative_to_parent() {
        let mut tree = SpeculativeTree::new("agent-1".into());
        tree.create_authority("authority", "").unwrap();
        let (_c1_id, b1) = spawn_candidate(&mut tree, "authority", "model-1", 100);
        let (_c2_id, b2) = spawn_candidate(&mut tree, &b1, "model-2", 200);

        assert_eq!(tree.branches[&b1].env_fork_started_at_ms, Some(100));
        assert_eq!(tree.branches[&b2].env_fork_started_at_ms, Some(200));

        tree.change_authority(&b1).unwrap();
        assert_eq!(tree.branches[&b1].env_fork_started_at_ms, None);
        assert_eq!(tree.branches[&b2].env_fork_started_at_ms, Some(200));
    }

    #[test]
    fn promoted_authority_inherits_previous_authority_action_io() {
        let mut tree = SpeculativeTree::new("agent-1".into());
        tree.execution_id = "task-1".into();
        tree.metrics.push(PolicyMetric::ActionWrites);
        tree.metrics.push(PolicyMetric::ActionReads);
        tree.create_authority("authority", "").unwrap();
        tree.handle_message(AgentMessage::BranchStarted {
            branch_id: "authority".into(),
        })
        .unwrap();

        tree.handle_message(AgentMessage::ActionStarted {
            task_id: "task-1".into(),
            branch_id: "authority".into(),
            action_id: "edit-1".into(),
            action_kind: ActionKind::ToolExecution,
            name: "edit".into(),
            arguments: json!({}),
            parent_action_id: None,
            checkpoint: None,
            timestamp_ms: 50,
        })
        .unwrap();
        tree.handle_message(AgentMessage::ActionFinished {
            task_id: "task-1".into(),
            branch_id: "authority".into(),
            action_id: "edit-1".into(),
            action_kind: ActionKind::ToolExecution,
            status: ActionStatus::Succeeded,
            result: json!({"tool_name": "edit", "payload": "ok"}),
            evidence: Some(json!({
                "action_writes": {"paths": ["/work/app.py"], "truncated": false},
                "action_reads": {"paths": ["/work/app.py"], "truncated": false}
            })),
            timestamp_ms: 60,
        })
        .unwrap();

        let (_c1_id, c1) = spawn_candidate(&mut tree, "authority", "bash-1", 100);
        tree.change_authority(&c1).unwrap();

        let writes = tree.branches[&c1].progress.action_io_json(true, None);
        let reads = tree.branches[&c1].progress.action_io_json(false, None);
        assert_eq!(writes["by_action"].as_array().unwrap().len(), 1);
        assert_eq!(writes["by_action"][0]["action_id"], "edit-1");
        assert_eq!(reads["by_action"].as_array().unwrap().len(), 1);
        assert_eq!(reads["by_action"][0]["action_id"], "edit-1");
    }
}
