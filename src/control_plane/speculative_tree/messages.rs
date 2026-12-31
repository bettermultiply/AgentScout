
use super::*;
use crate::protocol::contract::Acceptance;

impl SpeculativeTree {
    pub fn handle_message(&mut self, message: AgentMessage) -> io::Result<Vec<AgentCommand>> {
        match message {
            AgentMessage::SessionHistory { .. }
            | AgentMessage::PhaseTiming { .. }
            | AgentMessage::ModelRequest { .. }
            | AgentMessage::EffectWriteHeld { .. }
            | AgentMessage::ActionEffectHeld { .. }
            | AgentMessage::UiPromptRequested { .. }
            | AgentMessage::UiPromptCancelled { .. }
            | AgentMessage::UiNotification { .. }
            | AgentMessage::CommandsListed { .. }
            | AgentMessage::ModelChanged { .. } => Ok(Vec::new()),
            AgentMessage::TurnFailed { branch_id, .. } => {
                if !self.is_stopping() && self.authority_branch_id.as_deref() == Some(&branch_id) {
                    self.fail_task(false);
                }
                Ok(Vec::new())
            }
            AgentMessage::AgentConnected { agent_id, .. } => {
                self.check_agent(&agent_id)?;
                Ok(Vec::new())
            }
            AgentMessage::AgentReady { agent_id, .. }
            | AgentMessage::AgentReleased { agent_id, .. } => {
                self.check_agent(&agent_id)?;
                Ok(Vec::new())
            }
            AgentMessage::AgentDisconnected { agent_id } => {
                self.check_agent(&agent_id)?;
                Err(io::Error::other(
                    "Agent disconnected; session release is not confirmed",
                ))
            }
            AgentMessage::AgentFailed { agent_id, reason } => {
                self.check_agent(&agent_id)?;
                Err(io::Error::other(reason))
            }
            AgentMessage::BranchCreated { branch_id }
            | AgentMessage::BranchReady { branch_id }
            | AgentMessage::EnvironmentRequested { branch_id }
            | AgentMessage::Output { branch_id, .. }
            | AgentMessage::AdapterCapabilityGap { branch_id, .. } => {
                self.branch(&branch_id)?;
                Ok(Vec::new())
            }
            AgentMessage::BranchSuspended {
                branch_id,
                reason,
                detail,
            } => self.handle_branch_suspended(&branch_id, reason, detail.as_deref()),
            AgentMessage::BranchResumed { branch_id } => self.handle_branch_resumed(&branch_id),
            AgentMessage::BranchStarted { branch_id } => self.handle_branch_started(&branch_id),
            AgentMessage::ActionStarted {
                task_id,
                branch_id,
                action_id,
                action_kind,
                name,
                parent_action_id,
                arguments,
                timestamp_ms,
                ..
            } => self.handle_action_started(
                &task_id,
                &branch_id,
                action_id,
                action_kind,
                name,
                parent_action_id,
                arguments,
                timestamp_ms,
            ),
            AgentMessage::ActionProgress {
                task_id,
                branch_id,
                action_id,
                action_kind,
                output_chars,
                output_tokens,
                approx_tokens,
                phase,
                tool_names,
                thinking,
                text,
                toolcall,
                source_truncated,
                timestamp_ms,
            } => self.handle_action_progress(
                &task_id,
                &branch_id,
                &action_id,
                action_kind,
                InFlightProgress {
                    output_chars,
                    output_tokens,
                    approx_tokens,
                    phase,
                    tool_names,
                    thinking,
                    text,
                    toolcall,
                    source_truncated,
                    updated_at_ms: timestamp_ms,
                },
            ),
            AgentMessage::ActionFinished {
                task_id,
                branch_id,
                action_id,
                action_kind,
                status,
                timestamp_ms,
                result,
                evidence,
            } => self.handle_action_finished(
                &task_id,
                branch_id,
                action_id,
                action_kind,
                status,
                timestamp_ms,
                result,
                evidence,
            ),
            AgentMessage::TurnCompleted { branch_id } => self.handle_turn_completed(&branch_id),
            AgentMessage::Transcript {
                branch_id, entry, ..
            } => self.handle_transcript(branch_id, entry),
            AgentMessage::Usage {
                branch_id,
                action_id,
                model,
                usage,
                started_at_ms,
                finished_at_ms,
                ..
            } => self.handle_usage(
                &branch_id,
                action_id,
                model,
                usage,
                started_at_ms,
                finished_at_ms,
            ),
            AgentMessage::BeforeActionRequest(_) => Err(invalid_input(
                "before_action request must be handled by the coordinator",
            )),
            AgentMessage::BranchReleased { branch_id } => self.handle_branch_released(&branch_id),
            AgentMessage::AgentSessionReleased { branch_id } => {
                self.handle_agent_session_released(&branch_id)
            }
            AgentMessage::BranchFailed { branch_id, reason } => {
                self.handle_branch_failed(&branch_id, reason)
            }
            AgentMessage::CommandResult {
                command_id,
                branch_id,
                operation_id,
                operation,
                status,
                generation,
                reason,
            } => self.handle_command_result(
                &command_id,
                &branch_id,
                operation_id.as_deref(),
                operation,
                status,
                generation,
                reason.as_deref(),
            ),
        }
    }

    fn handle_turn_completed(&mut self, branch_id: &str) -> io::Result<Vec<AgentCommand>> {
        self.pending_tool_reuse.remove(branch_id);
        let branch = self.branch_mut(branch_id)?;
        let active = branch.execution_state.turn_active;
        branch.execution_state.turn_active = false;
        branch.progress.close_round();
        if branch.role == BranchRole::Candidate && branch.status == BranchStatus::Running {
            self.change_status(branch_id, BranchStatus::Finished, "Candidate turn completed")?;
        }
        if active && !self.is_stopping() && self.authority_branch_id.as_deref() == Some(branch_id) {
            self.finish_task();
        }
        Ok(Vec::new())
    }

    fn handle_transcript(
        &mut self,
        branch_id: String,
        entry: serde_json::Value,
    ) -> io::Result<Vec<AgentCommand>> {
        self.branch_mut(&branch_id)?
            .execution_position
            .transcript_index += 1;
        self.transcripts.append(branch_id, entry);
        Ok(Vec::new())
    }

    fn handle_usage(
        &mut self,
        branch_id: &str,
        action_id: Option<String>,
        model: String,
        usage: serde_json::Value,
        started_at_ms: u64,
        finished_at_ms: u64,
    ) -> io::Result<Vec<AgentCommand>> {
        let duration_ms = finished_at_ms.checked_sub(started_at_ms);
        let delta = UsageTotals::from_raw(&usage);
        let tokens_used = delta.total_tokens;
        let has_tokens = delta.total_tokens > 0;
        let track_load = self
            .metrics
            .contains(&crate::control_plane::policy::PolicyMetric::InferenceLoad);
        let load_sample = if track_load && has_tokens && let Some(ms) = duration_ms {
            let branch = self.branch(branch_id)?;
            let failed_or_cancelled = action_id
                .as_deref()
                .and_then(|id| branch.action_facts.get(id))
                .is_some_and(|fact| fact.status != ActionStatus::Succeeded);
            if failed_or_cancelled {
                None
            } else {
                let canonical_model = action_id
                    .as_deref()
                    .and_then(|id| {
                        branch
                            .action_facts
                            .get(id)
                            .and_then(|fact| fact.result.as_ref()?.get("model")?.as_str())
                            .or_else(|| {
                                branch
                                    .active_actions
                                    .get(id)
                                    .and_then(|a| a.arguments.as_ref()?.get("model")?.as_str())
                            })
                    })
                    .unwrap_or(&model)
                    .to_owned();
                Some((canonical_model, ms))
            }
        } else {
            None
        };
        let (role, discarded) = {
            let branch = self.branch_mut(branch_id)?;
            branch.usage_totals.add_assign(&delta);
            let usage_totals = usage.as_object().filter(|fields| !fields.is_empty()).map(|_| delta.clone());
            if let Some(fact) = action_id.as_ref().and_then(|id| branch.action_facts.get_mut(id))
                && let Some(reported) = &usage_totals
                && fact.usage.as_ref().is_none_or(|current| reported.output_tokens >= current.output_tokens)
            {
                fact.usage = Some(reported.clone());
            }
            branch.model_usage.push(ModelUsageFact {
                action_id,
                model,
                started_at_ms,
                finished_at_ms,
                duration_ms,
                tokens_used,
                usage: usage_totals,
                cost: usage["cost"]["total"].as_f64().filter(|c| c.is_finite()),
            });
            (branch.role, branch.status.is_discarded())
        };
        self.tree_usage.total.add_assign(&delta);
        match role {
            BranchRole::Authority => self.tree_usage.authority.add_assign(&delta),
            BranchRole::Candidate => {
                self.tree_usage.speculative.add_assign(&delta);
                if discarded {
                    self.tree_usage.speculative_discarded.add_assign(&delta);
                }
            }
        }
        if let Some((canonical_model, ms)) = load_sample {
            self.runtime_metrics
                .inference_load
                .record_usage(&canonical_model, ms);
        }
        Ok(Vec::new())
    }
    fn check_agent(&self, agent_id: &str) -> io::Result<()> {
        if agent_id != self.agent_id {
            return Err(invalid_input("agent id does not match controller"));
        }
        Ok(())
    }

    pub(super) fn handle_branch_suspended(
        &mut self,
        branch_id: &str,
        reason: BlockedReason,
        detail: Option<&str>,
    ) -> io::Result<Vec<AgentCommand>> {
        let branch = self.branch_mut(branch_id)?;
        if matches!(
            branch.status,
            BranchStatus::Running
                | BranchStatus::Promoted
                | BranchStatus::Finished
                | BranchStatus::Blocked(_)
        ) {
            if branch.progress.blocked_action.as_ref().is_some_and(|a| a.reason != reason) {
                branch.progress.blocked_action = None;
            }
            branch.execution_state.agent = AgentExecutionState::Stopped;
            self.change_status(
                branch_id,
                BranchStatus::Blocked(reason),
                &detail.map_or_else(|| format!("Blocked: {reason:?}"), |detail| format!("Blocked: {reason:?}: {detail}")),
            )?;
        }
        Ok(vec![])
    }

    fn handle_branch_resumed(&mut self, branch_id: &str) -> io::Result<Vec<AgentCommand>> {
        let branch = self.branch_mut(branch_id)?;
        if matches!(
            branch.status,
            BranchStatus::Running
                | BranchStatus::Promoted
                | BranchStatus::Finished
                | BranchStatus::Blocked(_)
        ) {
            branch.progress.blocked_action = None;
            branch.execution_state.agent = AgentExecutionState::Running;
            if matches!(branch.status, BranchStatus::Blocked(_)) {
                self.change_status(branch_id, BranchStatus::Running, "Block released")?;
            }
        }
        Ok(vec![])
    }

    fn handle_branch_started(&mut self, branch_id: &str) -> io::Result<Vec<AgentCommand>> {
        let branch = self.branch(branch_id)?;
        // Late or duplicate start facts must not revive a discarded Branch or abort fallback.
        if branch.status == BranchStatus::Running
            && branch.execution_state.agent == AgentExecutionState::StartRequested
        {
            let branch = self.branch_mut(branch_id)?;
            branch.execution_state.agent = AgentExecutionState::Running;
            branch.startup_deadline = None;
            self.epoch += 1;
        }
        Ok(vec![])
    }

    fn handle_action_finished(
        &mut self,
        task_id: &str,
        branch_id: String,
        action_id: String,
        action_kind: ActionKind,
        status: ActionStatus,
        timestamp_ms: u64,
        result: Value,
        evidence: Option<Value>,
    ) -> io::Result<Vec<AgentCommand>> {
        if task_id != self.execution_id {
            return Err(invalid_input("action task does not match tree"));
        }
        let branch = self.branch(&branch_id)?;
        if let Some(previous) = branch.action_facts.get(&action_id) {
            if previous.status != status
                || previous.action_kind != action_kind
                || previous.result.as_ref() != Some(&result)
                || previous.evidence != evidence
            {
                self.pending_records.push(serde_json::json!({
                    "message": "feedback_conflict", "branch_id": branch_id,
                    "operation_id": action_id, "reason": "conflicting ActionFinished feedback"
                }));
            }
            return Ok(vec![]);
        }
        let tool_calls = result.get("tool_calls").cloned().or_else(|| {
            evidence
                .as_ref()
                .and_then(|value| value.get("tool_calls"))
                .cloned()
        });
        let started_at_ms = branch
            .active_actions
            .get(&action_id)
            .and_then(|action| action.started_at_ms);
        use crate::control_plane::policy::PolicyMetric;
        let writes = self.metrics.contains(&PolicyMetric::ActionWrites);
        let reads = self.metrics.contains(&PolicyMetric::ActionReads);
        let net = self.metrics.contains(&PolicyMetric::ActionNetAccesses);
        let track_task_end = self.task_end_trace.is_some();
        let track_tool_latency = self.metrics.contains(&PolicyMetric::ToolLatency);
        let track_inference_load = self.metrics.contains(&PolicyMetric::InferenceLoad);
        let tool_latency_sample = if track_tool_latency
            && action_kind == ActionKind::ToolExecution
            && status != ActionStatus::Cancelled
        {
            started_at_ms
                .and_then(|start| timestamp_ms.checked_sub(start))
                .and_then(|ms| {
                    branch
                        .active_actions
                        .get(&action_id)
                        .map(|action| (action.name.clone(), ms))
                })
        } else {
            None
        };
        let failed_model = if track_inference_load
            && action_kind == ActionKind::ModelInference
            && matches!(status, ActionStatus::Failed | ActionStatus::TimedOut)
        {
            result
                .get("model")
                .and_then(Value::as_str)
                .or_else(|| {
                    branch
                        .active_actions
                        .get(&action_id)
                        .and_then(|action| action.arguments.as_ref()?.get("model")?.as_str())
                })
                .map(str::to_owned)
        } else {
            None
        };
        if let Some((tool_name, ms)) = tool_latency_sample {
            self.runtime_metrics
                .tool_latency
                .record_tool(&tool_name, ms);
        }
        if let Some(model) = failed_model {
            self.runtime_metrics.inference_load.record_failure(&model);
        }
        let io_mounts = ((writes || reads) && action_kind == ActionKind::ToolExecution)
            .then(|| self.isolated_mounts.clone());
        let branch = self.branch_mut(&branch_id)?;
        branch.progress.pending_hooks.remove(&action_id);
        if branch.progress.blocked_action.as_ref().is_some_and(|a| a.action_id == action_id) {
            branch.progress.blocked_action = None;
        }
        if let Some(action) = branch.active_actions.get(&action_id) {
            use serde_json::json;
            let progress = &mut branch.progress;
            if let Some(mounts) = &io_mounts {
                let resolver = metrics::MountResolver::new(mounts);
                if writes {
                    progress.action_writes.get_or_insert_with(Default::default)
                        .record(&action_id, evidence.as_ref(), &resolver);
                }
                if reads {
                    progress.action_reads.get_or_insert_with(Default::default)
                        .record(&action_id, evidence.as_ref(), &resolver);
                }
            }
            if net && action_kind == ActionKind::ToolExecution
                && let Some(net_evidence) = evidence.as_ref().and_then(|v| v.get("action_net_accesses"))
            {
                progress.action_net_accesses.get_or_insert_with(Default::default)
                    .record(&action_id, Some(net_evidence));
            }
            let is_error = result["is_error"].as_bool().unwrap_or(status == ActionStatus::Failed);
            let summary = json!({"kind":action_kind, "name":action.name, "status":status, "is_error":is_error});
            progress.last_action = Some(summary.clone());
            let mut recent = summary;
            if action_kind == ActionKind::ToolExecution {
                recent["tool_name"] = json!(action.name);
                recent["arguments"] = json!(action.arguments);
                progress.tool_executions += 1;
                let counts = progress.tool_counts.entry(action.name.clone()).or_default();
                if status == ActionStatus::Succeeded && !is_error { counts.0 += 1; }
                else if status == ActionStatus::Failed || is_error { counts.1 += 1; progress.failed_tools += 1; }
                if branch.role == BranchRole::Candidate {
                    let mut completed = recent.clone();
                    completed["action_id"] = json!(action_id);
                    completed["result"] = result.clone();
                    completed["exit_code"] = json!(crate::control_plane::action_exit_code(&result));
                    completed["output_text"] = json!(crate::control_plane::extract_output_text(
                        result.get("content").unwrap_or(&result["payload"])
                    ));
                    completed["started_at_ms"] = json!(started_at_ms);
                    completed["timestamp_ms"] = json!(timestamp_ms);
                    progress.completed_tools.push(completed);
                }
            }
            if progress.recent_actions.len() == 16 { progress.recent_actions.remove(0); }
            progress.recent_actions.push(recent);
            if action_kind == ActionKind::ModelInference { progress.model_inferences += 1; }
            if status != ActionStatus::Cancelled && matches!(action_kind, ActionKind::ModelInference | ActionKind::ToolExecution) {
                progress.round_open = true;
                if action_kind == ActionKind::ModelInference && tool_calls.as_ref().and_then(Value::as_array).is_none_or(Vec::is_empty) {
                    progress.close_round();
                }
            }
        }
        let usage = (action_kind == ActionKind::ModelInference).then(|| {
            let reported = result["usage"].as_object().filter(|fields| !fields.is_empty())
                .map(|_| UsageTotals::from_raw(&result["usage"]))
                .or_else(|| branch.model_usage.iter().rev().find(|usage| usage.action_id.as_deref() == Some(&action_id))?.usage.clone());
            let partial_output = branch.active_actions.get(&action_id)
                .and_then(|action| action.progress.as_ref()?.output_tokens);
            match (reported, partial_output) {
                (Some(mut usage), Some(output)) if status == ActionStatus::Cancelled && usage.output_tokens == 0 => {
                    usage.output_tokens = output;
                    usage.total_tokens = usage.total_tokens.saturating_add(output);
                    Some(usage)
                }
                (None, Some(output)) => Some(UsageTotals::from_raw(&serde_json::json!({"output":output}))),
                (reported, _) => reported,
            }
        }).flatten();
        let fact = ActionFinishedFact {
            usage,
            action_id: action_id.clone(), action_kind, status, timestamp_ms, started_at_ms,
            result: Some(result.clone()), evidence: evidence.clone(), tool_calls,
        };
        let authority_summary = (branch.role == BranchRole::Authority && track_task_end)
            .then(|| fact.task_end_summary(branch.active_actions.get(&action_id)));
        branch.action_facts.insert(action_id.clone(), fact);
        let active = branch.active_actions.contains_key(&action_id);
        if active && action_kind == ActionKind::ToolExecution {
            self.invalidate_session_tool_cache(&branch_id, &action_id);
            self.update_session_tool_cache(&branch_id, &action_id);
        }
        let arbitration_waiting = evidence.as_ref().and_then(|value| value["arbitration_waiting"].as_bool()) == Some(true);
        if let Some(summary) = authority_summary {
            let trace = self.task_end_trace.as_mut().unwrap();
            if trace.actions.len() < 512 { trace.actions.push(summary); }
        }
        if !active {
            return Ok(vec![]);
        }
        let mut pending_commands = Vec::new();
        match (action_kind, status) {
            (ActionKind::ToolExecution, status) => {
                if status == ActionStatus::Succeeded
                    && self.authority_branch_id.as_deref() == Some(branch_id.as_str())
                    && evidence.as_ref().and_then(|v| v.get("simulated")).and_then(Value::as_bool) != Some(true)
                    && evidence.as_ref().and_then(|v| v.get("reused_tool_result")).and_then(Value::as_bool) != Some(true)
                    && let Some(action) = self.branches.get(&branch_id).and_then(|b| b.active_actions.get(&action_id))
                {
                    self.pending_effect_observations.push(ObservedEffect {
                        branch_id: branch_id.clone(),
                        action_id: action_id.clone(),
                        tool: action.name.clone(),
                        arguments: action
                            .arguments
                            .clone()
                            .or_else(|| result.get("arguments").cloned())
                            .unwrap_or_else(|| serde_json::json!({})),
                        result: result.clone(),
                    });
                }
                self.handle_tool_outcome(
                    &branch_id,
                    &action_id,
                    status,
                    &result,
                    evidence.as_ref(),
                    &mut pending_commands,
                )?;
            }
            (ActionKind::ModelInference, ActionStatus::Succeeded) => {
                let accepts_tool_reuse = self.branches.get(&branch_id).is_some_and(|branch| {
                    self.authority_branch_id.as_deref() == Some(branch_id.as_str())
                        && branch.status.is_live_authority()
                        || branch.role == BranchRole::Candidate
                            && branch.is_decidable()
                            && !branch.status.is_discarded()
                });
                if arbitration_waiting && accepts_tool_reuse {
                    let tool_calls = self.branch(&branch_id)?.action_facts[&action_id].tool_calls.as_ref()
                        .and_then(Value::as_array).cloned().unwrap_or_default();
                    self.pending_tool_reuse.insert(branch_id.clone(), PendingToolReuse {
                        parent_branch_id: branch_id.clone(), model_action_id: action_id.clone(), tool_calls,
                        claimed_targets: BTreeSet::new(), evaluated_candidates: BTreeSet::new(),
                        session_matched: false, release_needed: true,
                    });
                }
                self.handle_model_outcome(
                    &branch_id,
                    &action_id,
                    result,
                    evidence.as_ref(),
                    &mut pending_commands,
                )?;
            }
            (ActionKind::ModelInference, status) => {
                self.fail_model_outcome(&branch_id, &action_id, status,
                    evidence.as_ref().and_then(|value| value["arbitration_waiting"].as_bool()), &mut pending_commands)?;
            }
            _ => {}
        }
        self.finish_action(&branch_id, &action_id, action_kind, status, timestamp_ms)?;
        Ok(pending_commands)
    }

    fn handle_tool_outcome(
        &mut self,
        branch_id: &str,
        action_id: &str,
        status: ActionStatus,
        result: &Value,
        evidence: Option<&Value>,
        pending_commands: &mut Vec<AgentCommand>,
    ) -> io::Result<()> {
        let ids: Vec<_> = self
            .chances
            .values()
            .filter(|chance| {
                chance.parent_branch_id == branch_id
                    && chance.operation_id == action_id
                    && chance.authority == AuthorityState::Fetching
            })
            .map(|chance| chance.chance_id.clone())
            .collect();
        for id in ids {
            let chance = self.chance(&id)?.clone();
            let mut actions = ControlActions::default();
            let outcome = if status == ActionStatus::Succeeded
                || (status == ActionStatus::Failed && !result.is_null())
            {
                Ok(ControlResult::Outcome(
                    result.clone(),
                    evidence.cloned().unwrap_or(Value::Null),
                ))
            } else {
                Err(format!("Authority tool {status:?}"))
            };
            self.complete_tool_outcome(
                ToolPending {
                    chance_id: id,
                    branch_id: branch_id.to_owned(),
                    operation_id: action_id.to_owned(),
                    tool_name: chance.tool_name,
                    arguments: chance.arguments,
                },
                outcome,
                &mut actions,
            )?;
            pending_commands.extend(actions.commands);
            self.pending_records.extend(actions.records);
        }
        Ok(())
    }

    fn fail_model_outcome(
        &mut self,
        branch_id: &str,
        action_id: &str,
        status: ActionStatus,
        arbitration_waiting: Option<bool>,
        pending_commands: &mut Vec<AgentCommand>,
    ) -> io::Result<()> {
        let mut actions = ControlActions::default();
        let mut release = false;
        let ids: Vec<_> = self.chances.values().filter(|chance| {
            chance.parent_branch_id == branch_id
                && chance.operation_id == action_id
                && matches!(chance.authority, AuthorityState::NotRequested | AuthorityState::Fetching)
        }).map(|chance| chance.chance_id.clone()).collect();
        let reason = format!("Authority model inference {status:?}");
        for id in ids {
            let chance = self.chance(&id)?;
            release |= chance.authority == AuthorityState::Fetching && self.chance_waiting_live(chance);
            let terminal = chance.stage.is_terminal();
            self.change_authority_state(&id, AuthorityState::Unavailable)?;
            self.finish_chance_wait(&id)?;
            if !terminal {
                self.change_chance_stage(&id, ChanceStage::Discarded(DiscardedReason::Failed), &reason)?;
                if status == ActionStatus::Failed
                    && !self.is_stopping()
                    && !self.task_finishing()
                    && self.authority_branch_id.as_deref() == Some(branch_id)
                    && self.branch(branch_id)?.status.is_live_authority()
                {
                    let chance = self.chance(&id)?.clone();
                    for candidate in chance.branch_ids {
                        if self.branches.get(&candidate).is_some_and(|branch| {
                            branch.status.is_live_candidate() && (branch.yielded || branch.reattached)
                        }) {
                            let branch = self.branch_mut(&candidate)?;
                            branch.yielded = true;
                            branch.reattached = true;
                            branch.deferred_validation = None;
                        }
                    }
                }
                self.discard_chance_candidates(&id, DiscardedReason::Failed, &reason, &mut actions)?;
            }
        }
        if self.pending_model_admission.as_ref().is_some_and(|(parent, operation, _)| {
            parent == branch_id && operation == action_id
        }) {
            self.pending_model_admission = None;
            self.clear_yield_boundaries();
        }
        if self.pending_tool_reuse.get(branch_id).is_some_and(|pending| pending.model_action_id == action_id) {
            self.pending_tool_reuse.remove(branch_id);
        }
        if arbitration_waiting.unwrap_or(release) && self.branch(branch_id)?.status != BranchStatus::Discarded {
            // A failed stream can leave the adapter's post-inference hold in place.
            actions.commands.push(self.resolve_pending(branch_id, action_id, serde_json::json!({"phase":"continue"}))?);
        }
        pending_commands.extend(actions.commands);
        Ok(())
    }

    fn handle_model_outcome(
        &mut self,
        branch_id: &str,
        action_id: &str,
        result: Value,
        evidence: Option<&Value>,
        _pending_commands: &mut Vec<AgentCommand>,
    ) -> io::Result<()> {
        let ids: Vec<_> = self
            .chances
            .values()
            .filter(|c| {
                c.parent_branch_id == branch_id
                    && c.operation_id == action_id
                    && (!c.stage.is_terminal() || c.authority == AuthorityState::Fetching)
            })
            .map(|c| c.chance_id.clone())
            .collect();
        for id in ids {
            self.record_authority_outcome(&id, result.clone(), evidence.cloned())?;
            if self.chance(&id)?.branch_ids.is_empty() {
                self.change_chance_stage(
                    &id,
                    ChanceStage::Discarded(DiscardedReason::NotSelected),
                    "Authority value arrived without a candidate",
                )?;
                continue;
            }
            self.change_chance_stage(&id, ChanceStage::Resolving, "Model authority arrived")?;
        }
        Ok(())
    }

    fn finish_action(
        &mut self,
        branch_id: &str,
        operation_id: &str,
        action_kind: ActionKind,
        status: ActionStatus,
        timestamp_ms: u64,
    ) -> io::Result<()> {
        let Some(actions) = self
            .branches
            .get_mut(branch_id)
            .map(|branch| &mut branch.active_actions)
        else {
            return Ok(());
        };
        let Some(action) = actions.get(operation_id) else {
            return Ok(());
        };
        if action.action_kind != action_kind {
            return Err(invalid_input("action kind does not match start"));
        }
        actions.remove(operation_id);
        self.deferred_admits.remove(&(branch_id.to_owned(), operation_id.to_owned()));
        self.pending_deferred_forks.remove(&(branch_id.to_owned(), operation_id.to_owned()));
        self.branch_mut(branch_id)?;
        if action_kind != ActionKind::ToolExecution {
            let branch = self.branch(branch_id)?;
            if action_kind == ActionKind::ModelInference
                && status == ActionStatus::Succeeded
                && branch.role == BranchRole::Candidate
                && branch.status == BranchStatus::Running
                && branch.execution_state.agent != AgentExecutionState::StartRequested
                && !branch.yielded
            {
                self.change_status(
                    branch_id,
                    BranchStatus::Finished,
                    "Candidate model inference succeeded",
                )?;
            }
            return Ok(());
        }
        // Completed tools update the projected scheduling facts even if no status changed.
        self.select_epoch = None;
        self.rebalance_epoch = None;
        self.branches
            .get_mut(branch_id)
            .unwrap()
            .tool_finished_at_ms
            .insert(operation_id.to_string(), timestamp_ms);
        let ids: Vec<_> = self.chances.values().filter(|chance| {
            chance.parent_branch_id == branch_id && chance.operation_id == operation_id && chance.wait.is_some()
        }).map(|chance| chance.chance_id.clone()).collect();
        for id in ids {
            self.finish_chance_wait(&id)?;
        }
        Ok(())
    }

    fn handle_action_progress(
        &mut self,
        task_id: &str,
        branch_id: &str,
        action_id: &str,
        action_kind: ActionKind,
        mut progress: InFlightProgress,
    ) -> io::Result<Vec<AgentCommand>> {
        if task_id != self.execution_id {
            return Err(invalid_input("action task does not match tree"));
        }
        const MAX_PARTIAL_BYTES: usize = 32 * 1024;
        let branch = self.branch(branch_id)?;
        if branch.status.is_discarded() {
            return Ok(vec![]);
        }
        if let Some(action) = self
            .branches
            .get_mut(branch_id)
            .and_then(|b| b.active_actions.get_mut(action_id))
        {
            if action.action_kind != action_kind {
                return Err(invalid_input("action progress kind does not match start"));
            }
            for content in [&mut progress.thinking, &mut progress.text, &mut progress.toolcall]
                .into_iter()
                .flatten()
            {
                let end = content.floor_char_boundary(MAX_PARTIAL_BYTES);
                progress.source_truncated |= end < content.len();
                content.truncate(end);
            }
            if action.progress.as_ref() == Some(&progress) {
                return Ok(vec![]);
            }
            action.progress = Some(progress);
            if action_kind == ActionKind::ModelInference
                && self.authority_branch_id.as_deref() == Some(branch_id)
                && !self.rebalance_disabled
                && (self.branches.values().any(BranchRecord::is_rebalanceable_active)
                    || self.branches.values().any(|branch| matches!(branch.status, BranchStatus::Blocked(BlockedReason::Rebalanced))))
            {
                self.rebalance_epoch = None;
            }
        }
        Ok(vec![])
    }

    fn handle_action_started(
        &mut self,
        task_id: &str,
        branch_id: &str,
        action_id: String,
        action_kind: ActionKind,
        name: String,
        parent_action_id: Option<String>,
        arguments: Value,
        timestamp_ms: u64,
    ) -> io::Result<Vec<AgentCommand>> {
        if task_id != self.execution_id {
            return Err(invalid_input("action task does not match tree"));
        }
        if action_kind == ActionKind::ModelInference {
            let branch = self.branch_mut(branch_id)?;
            if !branch.action_facts.contains_key(&action_id)
                && branch.active_actions.get(&action_id).is_none_or(|action| action.started_at_ms.is_none())
            {
                branch.progress.close_round();
            }
        }
        if let Ok(branch) = self.branch_mut(branch_id)
            && branch.progress.blocked_action.as_ref().is_some_and(|a| a.action_id == action_id)
        {
            branch.progress.blocked_action = None;
        }
        let result = self.register_action(branch_id, action_id, ActionRecord {
            action_kind, name, parent_action_id, arguments: Some(arguments), started_at_ms: Some(timestamp_ms), progress: None,
        });
        if result.is_ok() {
            let chance_admitted = self
                .branches
                .get(branch_id)
                .and_then(|branch| branch.chance_id.as_deref())
                .and_then(|chance_id| self.chances.get(chance_id))
                .and_then(|chance| chance.timing.admitted_at);
            if let Some(admitted_at) = chance_admitted
                && let Some(speculation) = self.branches.get_mut(branch_id).and_then(|b| b.speculation.as_mut())
                && speculation.timing.first_action_startup_ms.is_none()
            {
                speculation.timing.first_action_startup_ms =
                    u64::try_from(std::time::Instant::now().saturating_duration_since(admitted_at).as_millis()).ok();
            }
        }
        result
    }

    pub(crate) fn register_action(
        &mut self,
        branch_id: &str,
        action_id: String,
        action: ActionRecord,
    ) -> io::Result<Vec<AgentCommand>> {
        let branch = self.branch(branch_id)?;
        if branch.status.is_discarded() {
            return Ok(vec![]);
        }
        let existing = branch.active_actions.get(&action_id);
        if existing.is_none_or(|record| {
            record.arguments.is_none() && action.arguments.is_some()
                || record.started_at_ms.is_none() && action.started_at_ms.is_some()
        }) {
            self.branch_mut(branch_id)?;
        }
        let actions = &mut self.branches.get_mut(branch_id).unwrap().active_actions;
        actions.entry(action_id).and_modify(|registered| {
            if registered.arguments.is_none() {
                registered.arguments.clone_from(&action.arguments);
            }
            if registered.started_at_ms.is_none() {
                registered.started_at_ms = action.started_at_ms;
            }
        }).or_insert(action);
        Ok(vec![])
    }

    fn handle_branch_released(&mut self, branch_id: &str) -> io::Result<Vec<AgentCommand>> {
        self.record_session_interruption(Some(branch_id), "Branch released");
        self.deferred_admits.retain(|(b, _), _| b != branch_id);
        self.pending_deferred_forks.retain(|(b, _), _| b != branch_id);
        let branch = self.branch_mut(branch_id)?;
        branch.active_actions.clear();
        branch.startup_deadline = None;
        if branch.execution_state.agent != AgentExecutionState::Released {
            branch.execution_state.agent = AgentExecutionState::Stopped;
        }
        branch.execution_state.turn_active = false;
        Ok(vec![])
    }

    fn handle_agent_session_released(&mut self, branch_id: &str) -> io::Result<Vec<AgentCommand>> {
        self.record_session_interruption(Some(branch_id), "Agent session released");
        self.deferred_admits.retain(|(b, _), _| b != branch_id);
        self.pending_deferred_forks.retain(|(b, _), _| b != branch_id);
        let branch = self.branch_mut(branch_id)?;
        branch.active_actions.clear();
        branch.startup_deadline = None;
        branch.execution_state.agent = AgentExecutionState::Released;
        branch.execution_state.turn_active = false;
        Ok(vec![])
    }

    pub fn delivery_failed(
        &mut self,
        command: &AgentCommand,
        reason: String,
    ) -> io::Result<Vec<AgentCommand>> {
        let value = serde_json::to_value(command)?;
        let branch = value["branch_id"].as_str().unwrap_or_default();
        if matches!(
            command,
            AgentCommand::StartBranch { .. } | AgentCommand::StartCandidate { .. }
        ) && self.branches.get(branch).is_some_and(|branch| branch.startup_deadline.is_none()) {
            return Ok(vec![]);
        }
        if let Some(id) = value["command_id"].as_str() {
            if let Some(pending) = self.pending_commands.get(id).cloned() {
                return self.handle_command_result(
                    id,
                    branch,
                    pending.operation_id.as_deref(),
                    pending.operation,
                    CommandStatus::Failed,
                    pending.generation,
                    Some(&reason),
                );
            }
            // A business result may already have consumed this command.
            if !matches!(command, AgentCommand::StartCandidate { .. }) {
                return Ok(vec![]);
            }
        }
        self.handle_branch_failed(branch, reason)
    }

    pub(super) fn handle_branch_failed(
        &mut self,
        branch_id: &str,
        reason: String,
    ) -> io::Result<Vec<AgentCommand>> {
        self.pending_tool_reuse.remove(branch_id);
        self.record_session_interruption(Some(branch_id), "Branch failed");
        let status = self.branch(branch_id)?.status;
        if status.is_discarded() {
            return Ok(vec![]);
        }
        self.branch_mut(branch_id)?.startup_deadline = None;
        self.branch_mut(branch_id)?.execution_state.agent = AgentExecutionState::Failed;
        self.branch_mut(branch_id)?.execution_state.turn_active = false;
        self.branch_mut(branch_id)?.execution_state.failure = Some(reason.clone());
        if self.authority_branch_id.as_deref() == Some(branch_id) {
            return Ok(vec![]);
        }
        // Promote may already be in flight. Do not discard until the
        // Agent has answered whether the authority switch happened.
        if status == BranchStatus::Promoting {
            return Ok(vec![]);
        }
        self.discard_candidate(
            branch_id,
            DiscardedReason::Failed,
            &format!("Agent Branch failed: {reason}"),
        )
    }

    fn handle_command_result(
        &mut self,
        command_id: &str,
        branch_id: &str,
        operation_id: Option<&str>,
        operation: CommandOperation,
        status: CommandStatus,
        generation: u64,
        reason: Option<&str>,
    ) -> io::Result<Vec<AgentCommand>> {
        let Some(pending) = self.pending_commands.get(command_id).cloned() else {
            return Ok(vec![]);
        };
        if pending.branch_id != branch_id
            || pending.operation != operation
            || pending.operation_id.as_deref() != operation_id
            || pending.generation != generation
        {
            return Ok(vec![]);
        }
        if matches!(status, CommandStatus::Accepted | CommandStatus::Started) {
            return Ok(vec![]);
        }
        self.pending_commands.remove(command_id);
        self.apply_command_result(branch_id, command_id, pending.operation, status, reason)
    }

    pub(in crate::control_plane) fn has_live_environment_dependents(&self, branch: &str) -> bool {
        // A full acceptance retains the source Environment on the retired
        // parent record while the winning session or its descendants use it.
        if !self.retained_source_environments.contains(branch) {
            return false;
        }
        let mut ancestors = vec![branch];
        while let Some(parent) = ancestors.pop() {
            for child in self
                .branches
                .values()
                .filter(|child| child.parent_branch_id.as_deref() == Some(parent))
            {
                if child.cleanup_state != CleanupState::Done
                {
                    return true;
                }
                ancestors.push(&child.branch_id);
            }
        }
        false
    }

    pub(super) fn cancel_acceptance(
        &mut self,
        branch: &str,
        reason: &str,
    ) -> io::Result<Vec<AgentCommand>> {
        self.pending_post_promote.remove(branch);
        let suspended = self.pending_acceptance.take().is_some_and(|pending| matches!(pending.stage, AcceptanceStage::Preparing { .. }));
        let authority_branch_id = self.chance_parent(self.branch(branch)?)
            .ok_or_else(|| invalid_input("missing acceptance parent"))?.to_owned();
        let mut commands =
            self.discard_candidate_subtree(branch, DiscardedReason::Failed, reason, true)?;
        if !self.is_stopping()
            && self
                .branches
                .get(&authority_branch_id)
                .is_some_and(|parent| !parent.status.is_discarded())
        {
            if suspended {
                self.pending_acceptance = Some(PendingAcceptance {
                    branch_id: branch.into(),
                    interrupted: false,
                    reuse_source_branches: BTreeSet::new(),
                    stage: AcceptanceStage::ResumingTarget { parent_branch_id: authority_branch_id },
                });
            } else {
                commands.push(self.make_cancel_acceptance(&authority_branch_id)?);
            }
        }
        Ok(commands)
    }

    fn apply_command_result(
        &mut self,
        branch_id: &str,
        command_id: &str,
        operation: CommandOperation,
        status: CommandStatus,
        reason: Option<&str>,
    ) -> io::Result<Vec<AgentCommand>> {
        let branch_status = self.branch(branch_id)?.status;
        match (operation, status) {
            (CommandOperation::Abort, status) if status != CommandStatus::Applied => {
                Err(io::Error::other(format!(
                    "Agent abort {status:?}: {}",
                    reason.unwrap_or("no reason reported")
                )))
            }
            (CommandOperation::PrepareAcceptance, CommandStatus::Applied)
                if branch_status == BranchStatus::Promoting
                    && self.pending_acceptance.as_ref().is_some_and(|pending| {
                        pending.branch_id == branch_id && !pending.interrupted
                            && matches!(pending.stage, AcceptanceStage::Parking { .. } | AcceptanceStage::Preparing { .. })
                    })
                    && self.transfer_target(self.branch(branch_id)?, self.pending_partial_acceptance(branch_id)).is_some() =>
            {
                if let Some(PendingAcceptance {
                    stage: AcceptanceStage::Parking { acknowledged, .. }
                        | AcceptanceStage::Preparing { acknowledged, .. },
                    ..
                }) = self.pending_acceptance.as_mut() {
                    *acknowledged = true;
                }
                if let Some(speculation) = self.branches.get_mut(branch_id).and_then(|branch| branch.speculation.as_mut()) {
                    speculation.timing.begin_stall(std::time::Instant::now());
                }
                Ok(vec![])
            }
            (CommandOperation::PrepareAcceptance, status)
                if branch_status == BranchStatus::Promoting =>
            {
                self.cancel_acceptance(
                    branch_id,
                    &format!(
                        "Authority progress incompatible or Agent could not pause: {status:?}"
                    ),
                )
            }
            (CommandOperation::CancelAcceptance, CommandStatus::Applied) => Ok(vec![]),
            (CommandOperation::CancelAcceptance, status) => {
                let detail = format!(
                    "Agent acceptance cancellation {status:?}: {}",
                    reason.unwrap_or("no reason reported")
                );
                if self.authority_branch_id.as_deref() != Some(branch_id) {
                    return self.discard_speculative_target(branch_id, &detail);
                }
                Err(io::Error::other(detail))
            }
            (CommandOperation::Promote, status)
                if self
                    .pending_acceptance
                    .as_ref()
                    .is_some_and(|pending| {
                        pending.branch_id == branch_id && matches!(pending.stage, AcceptanceStage::Committing { .. })
                    }) =>
            {
                let Some(PendingAcceptance {
                    stage: AcceptanceStage::Committing { outcome, kept_source_environment, previous_status, accepted, yielded, reuse, model_output, validation_id, yield_options },
                    ..
                }) = self.pending_acceptance.take() else {
                    return Err(io::Error::other("committed Runtime acceptance has no pending state"));
                };
                let old = self.chance_parent(self.branch(branch_id)?)
                    .ok_or_else(|| invalid_input("missing acceptance parent"))?.to_owned();
                if status != CommandStatus::Applied {
                    let reason = reason.unwrap_or("Agent could not apply committed Runtime acceptance");
                    self.pending_post_promote.remove(&old);
                    self.pending_post_promote.remove(branch_id);
                    if self.authority_branch_id.as_deref() == Some(&old) {
                        // Keep both environment bindings for cleanup without selecting a winner.
                        self.discard_candidate_subtree(branch_id, DiscardedReason::Failed, reason, true)?;
                        return Err(io::Error::other(reason));
                    }
                    let commands = if self.branch(&old)?.status.is_live_candidate() {
                        self.discard_candidate_subtree(&old, DiscardedReason::Failed, reason, true)?
                    } else {
                        self.discard_candidate_subtree(branch_id, DiscardedReason::Failed, reason, true)?
                    };
                    return Ok(commands);
                }
                let part = !matches!(outcome, Acceptance::Full);
                let invalidated = self.authority_branch_id.as_deref() != Some(&old)
                    && self.transfer_target(self.branch(branch_id)?, part).is_none();
                if !part && !kept_source_environment {
                    let target = self.branch_mut(&old)?.environment_id.take();
                    let source = std::mem::replace(&mut self.branch_mut(branch_id)?.environment_id, target);
                    if source.is_some() {
                        self.retained_source_environments.insert(old.clone());
                    }
                    self.branch_mut(&old)?.environment_id = source;
                }
                if invalidated {
                    return self.discard_candidate_subtree(
                        branch_id,
                        DiscardedReason::AncestorInvalidated,
                        "Speculative acceptance target was invalidated",
                        true,
                    );
                }
                if let Some(pending) = self.pending_tool_reuse.get_mut(&old) {
                    pending.claimed_targets.extend(reuse.iter().filter(|mapping| mapping.model_action_id.as_deref() == Some(&pending.model_action_id))
                        .map(|mapping| mapping.target_action_id.clone()));
                }
                // Pi has copied the results into the Authority cache before acknowledging Promote.
                for (source, action) in reuse.iter().flat_map(|mapping| mapping.source_ids(branch_id)) {
                    if source != branch_id || yielded.is_some() {
                        if let Some(source) = self.branches.get_mut(source) {
                            source.reused_source_actions.insert(action.to_owned());
                        }
                    }
                }
                let lazy_chance_id = self.lazy_tool_reuse_chance(&old)
                    .filter(|chance| reuse.iter().any(|mapping| chance.tool_calls.iter().any(|call| call["id"] == mapping.target_action_id)))
                    .map(|chance| chance.chance_id.clone());
                if let Some(delivered) = yielded {
                    let mut actions = ControlActions::default();
                    if let Some(chance_id) = lazy_chance_id.as_deref() {
                        self.authorize_authority(chance_id, &mut actions)?;
                    }
                    self.change_status(branch_id, previous_status, "Candidate continues after Yield")?;
                    let chance_id = self.branch(branch_id)?.chance_id.clone().unwrap();
                    self.apply_partial_delivery(branch_id, &chance_id, &delivered, true, false, &mut actions)?;
                    if !self.is_stopping() {
                        actions.commands.extend([self.make_cancel_acceptance(&old)?, self.make_cancel_acceptance(branch_id)?]);
                        self.apply_yield_options(branch_id, yield_options, &mut actions.commands)?;
                    }
                    let snapshot = self.yield_validation_snapshot(branch_id);
                    self.branches.get_mut(branch_id).unwrap().deferred_validation = Some(snapshot);
                    return Ok(actions.commands);
                }
                if part {
                    let mut commands = Vec::new();
                    if let Some(model_output) = model_output
                        && let Some(chance_id) = self.branch(branch_id)?.chance_id.clone()
                    {
                        let mut record = serde_json::json!({
                            "branch_id": branch_id, "validation_id": validation_id,
                            "disposition": "Salvage", "promote_command_id": command_id,
                            "part": {"intent": "Salvage", "results": [], "model_output": model_output,
                                "model_action_id": self.chance(&chance_id)?.operation_id},
                        });
                        self.finish_salvage_with_model_output(
                            branch_id,
                            &chance_id,
                            model_output,
                            accepted,
                            true,
                            &mut commands,
                        )?;
                        super::actions::record_delivery_target(&mut record, &commands);
                        self.pending_records.push(record);
                        return Ok(commands);
                    }
                    if accepted {
                        self.record_accepted_chance(branch_id, "Salvage applied")?;
                        if let Some(chance_id) = self.branch(branch_id)?.chance_id.clone() {
                            self.chance_mut(&chance_id)?
                                .timing
                                .finish_resolve_wait(std::time::Instant::now(), Some(branch_id));
                        }
                    }
                    self.queue_disposition_settlement(branch_id, accepted, "Salvage")?;
                    if let Some(chance_id) = lazy_chance_id.as_deref() {
                        let mut authority_actions = ControlActions::default();
                        self.authorize_authority(chance_id, &mut authority_actions)?;
                        commands.extend(authority_actions.commands);
                    }
                    if !self.is_stopping() {
                        commands.push(self.make_cancel_acceptance(&old)?);
                    }
                    commands.extend(self.discard_candidate_subtree(
                        branch_id,
                        if accepted { DiscardedReason::NotSelected } else { DiscardedReason::MatchRejected },
                        "Salvage",
                        true,
                    )?);
                    let siblings: Vec<_> = self
                        .pending_candidates()
                        .into_iter()
                        .filter(|id| {
                            accepted && self.branches[id].chance_id == self.branches[branch_id].chance_id
                        })
                        .collect();
                    for sibling in siblings {
                        commands.extend(self.discard_candidate(
                            &sibling,
                            DiscardedReason::NotSelected,
                            "Part acceptance selected another candidate",
                        )?);
                    }
                    return Ok(commands);
                }
                let mut commands = if self.authority_branch_id.as_deref() == Some(&old) {
                    let replace = self.branch(branch_id)?.yielded || self.branch(branch_id)?.reattached;
                    self.apply_promote(branch_id, replace)?
                } else {
                    self.apply_local_full_acceptance(branch_id, &old, previous_status)?
                };
                if self.branch(branch_id)?.execution_state.failure.is_some()
                    && self.authority_branch_id.as_deref() != Some(branch_id)
                {
                    commands.extend(self.discard_candidate(
                        branch_id,
                        DiscardedReason::Failed,
                        "Accepted speculative continuation failed",
                    )?);
                } else if !self.is_stopping() {
                    commands.push(self.make_cancel_acceptance(branch_id)?);
                }
                Ok(commands)
            }
            (CommandOperation::Discard, CommandStatus::Applied)
                if branch_status == BranchStatus::Discarded =>
            {
                self.apply_discard(branch_id)
            }
            (CommandOperation::Discard, _) if branch_status.is_discarded() => {
                // Cleanup also stops the Agent and can recover from a failed Discard.
                Ok(vec![self.begin_cleanup(branch_id)?])
            }
            (CommandOperation::Cleanup, CommandStatus::Applied)
                if branch_status.is_discarded() =>
            {
                self.apply_cleanup(branch_id)
            }
            (CommandOperation::Cleanup, _) if branch_status.is_discarded() => {
                self.change_cleanup_state(branch_id, CleanupState::Failed, reason.unwrap_or("Agent cleanup failed"))?;
                Ok(vec![])
            }
            _ => Ok(vec![]),
        }
    }

    fn record_full_promotion(&mut self, branch_id: &str) {
        self.pending_events.push(TreeEvent::FullPromotion { branch_id: branch_id.into() });
    }

    pub(crate) fn hold_write_result(&mut self, branch_id: &str) -> io::Result<()> {
        let Some(branch) = self.branches.get(branch_id) else { return Ok(()) };
        if branch.execution_state.turn_active
            && matches!(branch.status, BranchStatus::Running | BranchStatus::Promoted)
            && !self.is_stopping()
            && !self.pending_commands.values().any(|command| {
                command.branch_id == branch_id && command.operation == CommandOperation::Abort
            })
        {
            self.change_status(branch_id, BranchStatus::Blocked(BlockedReason::EffectWriteHeld), "Filesystem write result held until full promotion")?;
        }
        Ok(())
    }

    fn apply_local_full_acceptance(
        &mut self,
        winner: &str,
        parent: &str,
        previous_status: BranchStatus,
    ) -> io::Result<Vec<AgentCommand>> {
        let parent_record = self.branch(parent)?;
        let parent_operation = parent_record.execution_position.operation_id.clone();
        let outer_chance = parent_record
            .chance_id
            .clone()
            .ok_or_else(|| invalid_input("missing outer Chance"))?;
        let inner_chance = self
            .branch(winner)?
            .chance_id
            .clone()
            .ok_or_else(|| invalid_input("missing inner Chance"))?;
        if let Some(speculation) = self.branches.get_mut(winner).and_then(|branch| branch.speculation.as_mut()) {
            speculation.timing.end_stall(std::time::Instant::now());
        }
        self.record_full_promotion(winner);
        self.record_accepted_chance(winner, "Full acceptance applied within speculative parent")?;
        self.queue_settlement(winner, true)?;

        // The retired parent still owns the source Environment and historical fork links.
        self.chance_mut(&inner_chance)?.branch_ids.retain(|id| id != winner);
        self.chance_mut(&outer_chance)?.branch_ids.push(winner.to_owned());
        let outer_proposal = self.branch(parent)?.proposal_id.clone();
        let branch = self.prediction_mut(winner)?;
        branch.chance_id = Some(outer_chance);
        branch.proposal_id = outer_proposal;
        branch.execution_position.operation_id = parent_operation;
        let status = if matches!(previous_status, BranchStatus::Blocked(reason) if reason != BlockedReason::EffectWriteHeld) {
            previous_status
        } else if branch.execution_state.turn_active {
            BranchStatus::Running
        } else {
            BranchStatus::Finished
        };
        if let Some(speculation) = self.branches.get_mut(parent).unwrap().speculation.take() {
            self.branches.get_mut(winner).unwrap().speculation = Some(speculation);
        }
        self.change_status(winner, status, "Full acceptance applied within speculative parent")?;
        self.transcripts.materialize(winner);
        let mut commands = self.retire_acceptance_parent(winner, parent, false)?;
        let inner_operation_id = self
            .chances
            .get(&inner_chance)
            .map(|c| c.operation_id.clone())
            .unwrap_or_default();
        self.apply_post_promote_followups(winner, &inner_operation_id, &mut commands)?;
        Ok(commands)
    }

    fn apply_promote(&mut self, branch_id: &str, replace: bool) -> io::Result<Vec<AgentCommand>> {
        let old_authority = self
            .authority_branch_id
            .clone()
            .ok_or_else(|| invalid_input("tree has no authority branch"))?;
        if old_authority == branch_id {
            return Ok(vec![]);
        }
        self.record_full_promotion(branch_id);
        self.change_authority(branch_id)?;
        self.change_status(branch_id, BranchStatus::Promoted, "Agent promotion applied")?;
        let branch = self.branch_mut(branch_id)?;
        branch.progress.blocked_action = None;
        if branch.execution_state.agent == AgentExecutionState::Stopped {
            branch.execution_state.agent = AgentExecutionState::Running;
        }
        if !branch.execution_state.turn_active {
            self.finish_task();
        }
        self.record_accepted_chance(branch_id, "Promotion applied")?;
        let preserve_candidates = !replace && !self.is_stopping() && !self.task_finishing()
            && self.queued_prompts.is_empty() && self.branch(branch_id)?.execution_state.turn_active;
        let mut commands = self.retire_acceptance_parent(branch_id, &old_authority, preserve_candidates)?;
        let operation_id = self
            .branch(branch_id)?
            .chance_id
            .as_deref()
            .and_then(|cid| self.chances.get(cid))
            .map(|c| c.operation_id.clone())
            .unwrap_or_default();
        self.apply_post_promote_followups(branch_id, &operation_id, &mut commands)?;
        Ok(commands)
    }

    fn apply_post_promote_followups(
        &mut self,
        winner: &str,
        operation_id: &str,
        commands: &mut Vec<AgentCommand>,
    ) -> io::Result<()> {
        let followups = self.pending_post_promote.remove(winner).unwrap_or_default();
        for followup in followups {
            let native_source = Some(followup.branch_id.as_str());
            let mut references = Vec::new();
            if let Ok(sibling) = self.branch(&followup.branch_id) {
                for result in &followup.part.results {
                    if let Some(fact) = sibling.action_facts.get(result.id.as_str())
                        && let Some(output) = fact.result.as_ref()
                    {
                        let mut reference = serde_json::json!({
                            "tool_name": output["tool_name"],
                            "arguments": output["arguments"],
                            "action_id": result.id,
                            "status": fact.status,
                            "result": output,
                            "started_at_ms": fact.started_at_ms,
                            "timestamp_ms": fact.timestamp_ms,
                            "source_branch_id": followup.branch_id,
                        });
                        if super::actions::keep_reference_notification(&result.notification, output) {
                            reference["notification"] = serde_json::json!(result.notification);
                        }
                        references.push(reference);
                    }
                }
            }
            if !followup.part.results.is_empty() {
                let command = self.resolve_pending(
                    winner,
                    operation_id,
                    serde_json::json!({
                        "phase": "notify",
                        "source_branch_id": native_source,
                        "results": followup.part.results,
                        "yield_candidate": Value::Null,
                    }),
                )?;
                let mut record = serde_json::json!({
                    "branch_id": followup.branch_id, "validation_id": followup.validation_id,
                    "disposition": "Salvage", "part": followup.part.ledger("Salvage"),
                });
                super::actions::record_delivery_target(&mut record, std::slice::from_ref(&command));
                self.pending_records.push(record);
                commands.push(command);
            }
            self.record_policy_deliveries(&followup.branch_id, winner, references.iter());
            if !references.is_empty() {
                self.branch_mut(winner)?.yielded_results.extend(references);
            }
            let _ = self.queue_disposition_settlement(&followup.branch_id, false, "Salvage");
        }
        Ok(())
    }

    fn retire_acceptance_parent(
        &mut self,
        winner: &str,
        parent: &str,
        preserve_candidates: bool,
    ) -> io::Result<Vec<AgentCommand>> {
        self.pending_tool_reuse.remove(parent);
        self.change_status(parent, BranchStatus::Discarded, "Parent continuation replaced")?;
        let mut commands = vec![self.make_discard_command(parent)?];
        let obsolete: Vec<_> = self
            .pending_candidates()
            .into_iter()
            .filter(|id| id != winner && self.chance_parent(&self.branches[id]) == Some(parent))
            .collect();
        for id in obsolete {
            let branch = self.branch(&id)?;
            if !branch.is_pending_candidate() {
                continue;
            }
            if preserve_candidates && (branch.yielded || branch.reattached) && branch.survive_promotion {
                let branch = self.prediction_mut(&id)?;
                branch.parent_branch_id = Some(winner.into());
                branch.yielded = true;
                branch.reattached = true;
                branch.deferred_validation = None;
            } else {
                commands.extend(self.discard_candidate(
                    &id,
                    DiscardedReason::AncestorInvalidated,
                    "Parent continuation replaced",
                )?);
            }
        }
        Ok(commands)
    }

    pub(super) fn finish_salvage_with_model_output(
        &mut self,
        branch_id: &str,
        chance_id: &str,
        model_output: Value,
        accepted: bool,
        release_acceptance: bool,
        commands: &mut Vec<AgentCommand>,
    ) -> io::Result<()> {
        let chance = self.chance(chance_id)?;
        let parent = self.chance_parent(self.branch(branch_id)?)
            .ok_or_else(|| invalid_input("missing acceptance parent"))?.to_owned();
        let operation_id = chance.operation_id.clone();
        self.record_accepted_chance(branch_id, "Salvage applied")?;
        self.chance_mut(chance_id)?
            .timing
            .finish_resolve_wait(std::time::Instant::now(), Some(branch_id));
        self.finish_chance_wait(chance_id)?;
        self.queue_disposition_settlement(branch_id, accepted, "Salvage")?;
        if !self.is_stopping() {
            if release_acceptance {
                commands.push(self.make_cancel_acceptance(&parent)?);
            }
            commands.push(self.resolve_pending(
                &parent,
                &operation_id,
                serde_json::json!({"phase": "reuse_model_output", "model_output": model_output}),
            )?);
        }
        commands.extend(self.discard_candidate_subtree(
            branch_id,
            if accepted { DiscardedReason::NotSelected } else { DiscardedReason::MatchRejected },
            "Salvage",
            true,
        )?);
        let siblings: Vec<_> = self
            .pending_candidates()
            .into_iter()
            .filter(|id| self.branches[id].chance_id.as_deref() == Some(chance_id))
            .collect();
        for sibling in siblings {
            commands.extend(self.discard_candidate(
                &sibling,
                DiscardedReason::NotSelected,
                "Part acceptance selected another candidate",
            )?);
        }
        Ok(())
    }

    fn record_accepted_chance(&mut self, branch_id: &str, reason: &str) -> io::Result<()> {
        let branch = self.branch(branch_id)?;
        if let Some(chance_id) = branch.chance_id.clone()
            && let Some(proposal_id) = branch
                .proposal_id
                .clone()
                .or_else(|| self.own_assumption(branch).map(|assumption| assumption.proposal_id.clone()))
        {
            self.change_chance_stage(
                &chance_id,
                ChanceStage::Accepted(proposal_id),
                reason,
            )?;
        }
        Ok(())
    }

    fn apply_discard(&mut self, branch_id: &str) -> io::Result<Vec<AgentCommand>> {
        self.branch_mut(branch_id)?.execution_state.agent = AgentExecutionState::Stopped;
        self.branch_mut(branch_id)?.execution_state.turn_active = false;
        self.queue_settlement(branch_id, false)?;
        Ok(vec![self.begin_cleanup(branch_id)?])
    }

    fn apply_cleanup(&mut self, branch_id: &str) -> io::Result<Vec<AgentCommand>> {
        self.branch_mut(branch_id)?.execution_state.agent = AgentExecutionState::Released;
        self.branch_mut(branch_id)?.execution_state.turn_active = false;
        self.queue_settlement(branch_id, false)?;
        // Cleanup is terminal even with earlier commands in flight.
        self.pending_commands
            .retain(|_, command| command.branch_id != branch_id);
        self.refresh_cleanup(branch_id)?;
        Ok(vec![])
    }
}

#[cfg(test)]
pub(super) mod delivery_tests {
    use super::*;
    use serde_json::json;

    fn candidate(tree: &mut SpeculativeTree, operation: &str) -> String {
        let chance = tree.admit_chance("authority", operation, "model", None, json!({}), None, Some(100)).unwrap();
        let AgentCommand::StartCandidate { branch_id, .. } = tree.create_candidate(&chance, None, &json!({"kind": "model_output"})).unwrap() else {
            unreachable!()
        };
        branch_id
    }

    #[test]
    fn new_authority_stream_progress_wakes_rebalance_and_preserves_partial_usage() {
        let mut tree = SpeculativeTree::new("agent".into());
        tree.create_authority("authority", "").unwrap();
        let candidate = candidate(&mut tree, "prior");
        let branch = tree.branch_mut(&candidate).unwrap();
        branch.status = BranchStatus::Running;
        branch.execution_state.agent = AgentExecutionState::Running;
        let run = tree.execution_id().to_owned();
        tree.handle_action_started(&run, "authority", "model".into(), ActionKind::ModelInference,
            "model".into(), None, json!({}), 1).unwrap();
        let progress = InFlightProgress { text: Some("partial answer".into()), output_tokens: Some(3), ..Default::default() };
        for (disabled, expected) in [(true, Some(4)), (false, Some(4))] {
            tree.rebalance_disabled = disabled;
            tree.rebalance_epoch = Some(4);
            tree.handle_action_progress(&run, "authority", "model", ActionKind::ModelInference, progress.clone()).unwrap();
            assert_eq!(tree.rebalance_epoch, expected);
        }
        tree.handle_action_progress(&run, "authority", "model", ActionKind::ModelInference,
            InFlightProgress { output_chars: 14, ..progress }).unwrap();
        assert_eq!(tree.rebalance_epoch, None);
        let actions = tree.progress(&crate::protocol::contract::RuntimeCapabilities::default()).unwrap();
        assert!(actions.operations.iter().any(|(_, op)| matches!(op, ControlOperation::Rebalance)));
        tree.handle_message(AgentMessage::ActionFinished {
            task_id: run, branch_id: "authority".into(), action_id: "model".into(),
            action_kind: ActionKind::ModelInference, status: ActionStatus::Cancelled,
            result: json!({}), evidence: None, timestamp_ms: 12,
        }).unwrap();
        let usage = tree.branches["authority"].action_facts["model"].usage.as_ref().unwrap();
        assert_eq!(usage.output_tokens, 3);
    }

    #[test]
    fn authority_stream_progress_wakes_rebalance_with_only_paused_candidates() {
        let mut tree = SpeculativeTree::new("agent".into());
        tree.create_authority("authority", "").unwrap();
        let candidate = candidate(&mut tree, "prior");
        tree.branch_mut(&candidate).unwrap().status = BranchStatus::Blocked(BlockedReason::Rebalanced);
        assert!(!tree.branches.values().any(BranchRecord::is_rebalanceable_active));
        let run = tree.execution_id().to_owned();
        tree.handle_action_started(&run, "authority", "model".into(), ActionKind::ModelInference,
            "model".into(), None, json!({}), 1).unwrap();
        tree.rebalance_epoch = Some(tree.epoch);
        tree.handle_action_progress(&run, "authority", "model", ActionKind::ModelInference,
            InFlightProgress { text: Some("partial answer".into()), ..Default::default() }).unwrap();
        assert_eq!(tree.rebalance_epoch, None);
        let actions = tree.progress(&crate::protocol::contract::RuntimeCapabilities::default()).unwrap();
        assert!(actions.operations.iter().any(|(_, op)| matches!(op, ControlOperation::Rebalance)));
    }

    #[test]
    fn authority_delivery_receipt_deserializes() {
        let operation: CommandOperation = serde_json::from_str("\"deliver_results\"").unwrap();
        assert_eq!(serde_json::to_string(&operation).unwrap(), "\"deliver_results\"");
    }

    #[test]
    fn yield_appends_completed_authority_reads_once_without_stopping_candidate() {
        let mut tree = SpeculativeTree::new("agent".into());
        tree.create_authority("authority", "").unwrap();
        let branch = candidate(&mut tree, "model");
        let candidate_state = tree.branch_mut(&branch).unwrap();
        candidate_state.environment_id = Some("candidate-env".into());
        candidate_state.yielded = true;
        candidate_state.execution_state.agent = AgentExecutionState::Running;
        tree.branch_mut("authority").unwrap().action_facts.insert("inference".into(), ActionFinishedFact {
            usage: None,
            action_id: "inference".into(), action_kind: ActionKind::ModelInference,
            status: ActionStatus::Succeeded, timestamp_ms: 150, started_at_ms: None,
            result: Some(json!({"content":[{"type":"text", "text":"Not a tool result"}]})),
            evidence: None, tool_calls: None,
        });
        assert!(!tree.candidate_due(&branch));
        for (id, tool, arguments, status) in [
            ("read-1", "read", json!({"path":"file"}), ActionStatus::Succeeded),
            ("bash-1", "bash", json!({"command":"git status --short"}), ActionStatus::Failed),
        ] {
            tree.branch_mut("authority").unwrap().action_facts.insert(id.into(), ActionFinishedFact {
                usage: None,
                action_id: id.into(), action_kind: ActionKind::ToolExecution,
                status, timestamp_ms: 200, started_at_ms: None,
                result: Some(json!({"tool_name":tool,"arguments":arguments,"content":"complete result"})),
                evidence: None, tool_calls: None,
            });
        }
        assert!(tree.candidate_due(&branch));
        let options = YieldOptions {
            authority_results: ["read-1", "bash-1", "not-completed", "inference"].into_iter().map(|id| NotifiedResult {
                id:id.into(), files:Vec::new(), notification:"Authority result".into(), include_assistant_text: false, include_thinking: false,
            }).collect(),
            ..Default::default()
        };
        let mut commands = Vec::new();
        assert!(!tree.apply_yield_options(&branch, options.clone(), &mut commands).unwrap());
        assert!(!tree.apply_yield_options(&branch, options, &mut commands).unwrap());
        let [AgentCommand::DeliverResults { branch_id, source_branch_id, results, command_id, generation }] = commands.as_slice() else {
            panic!("expected one delivery: {commands:?}");
        };
        assert_eq!(branch_id, &branch);
        assert_eq!(source_branch_id, "authority");
        assert_eq!(results.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(), ["read-1", "bash-1"]);
        assert!(results.iter().all(|result| result.notification == "Authority result"));
        assert!(tree.pending_commands.contains_key(command_id));
        assert!(tree.handle_message(AgentMessage::CommandResult {
            branch_id: branch.clone(), operation_id: None, command_id: command_id.clone(),
            generation: *generation, operation: CommandOperation::DeliverResults,
            status: CommandStatus::Applied, reason: None,
        }).unwrap().is_empty());
        assert!(!tree.pending_commands.contains_key(command_id));
        assert!(tree.branch(&branch).unwrap().execution_state.turn_active);
    }

    #[test]
    fn yield_restarts_stopped_candidate_without_promoting_it() {
        for status in [BranchStatus::Finished, BranchStatus::Blocked(BlockedReason::ExtentReached)] {
            let mut tree = SpeculativeTree::new("agent".into());
            tree.create_authority("authority", "").unwrap();
            tree.branch_mut("authority").unwrap().execution_state.turn_active = true;
            let branch = candidate(&mut tree, "model");
            let state = tree.branch_mut(&branch).unwrap();
            state.environment_id = Some("candidate-env".into());
            state.status = status;
            state.execution_state.turn_active = status != BranchStatus::Finished;
            state.progress.steps_completed = 8;
            let mut commands = Vec::new();
            let options = YieldOptions { model: Some("mock/strong".into()), thinking: Some("high".into()),
                candidate_guidance: Some("Verify the current change".into()),
                candidate_policy_state: serde_json::Map::from_iter([("phase".into(), json!("acceptance"))]),
                ..Default::default() };
            assert!(tree.apply_yield_options(&branch, options, &mut commands).unwrap());
            let [AgentCommand::ContinueCandidate { branch_id, model: Some(model), candidate_guidance: Some(guidance), .. }] = commands.as_slice() else {
                panic!("expected one atomic continuation command: {commands:?}");
            };
            assert_eq!(branch_id, &branch);
            assert_eq!(model, "mock/strong");
            assert_eq!(guidance, "Verify the current change");
            let state = tree.branch(&branch).unwrap();
            assert_eq!(state.status, BranchStatus::Running);
            assert_eq!(state.role, BranchRole::Candidate);
            assert_eq!(state.environment_id(), Some("candidate-env"));
            assert!(state.execution_state.turn_active);
            assert_eq!(state.progress.steps_completed, 0);
            assert_eq!(state.policy_state["phase"], "acceptance");
            assert!(!tree.branch("authority").unwrap().policy_state.contains_key("phase"));
            assert_eq!(tree.authority_branch_id.as_deref(), Some("authority"));
            assert!(tree.branch("authority").unwrap().execution_state.turn_active);
        }
    }

    #[test]
    fn promotion_only_retires_yielded_siblings_without_permission_or_on_replacement() {
        for (replace, active, survive) in [(false, true, true), (false, true, false), (true, true, true), (false, false, true)] {
            let mut tree = SpeculativeTree::new("agent".into());
            tree.create_authority("authority", "").unwrap();
            let winner = candidate(&mut tree, "winner-model");
            let sibling = candidate(&mut tree, "trial-model");
            let branch = tree.branch_mut(&sibling).unwrap();
            branch.yielded = true;
            branch.survive_promotion = survive;
            branch.environment_id = Some("trial-env".into());
            branch.execution_state.turn_active = true;
            tree.branch_mut("authority").unwrap().policy_state.insert("trial-phase".into(), json!("acceptance"));
            tree.branch_mut(&winner).unwrap().execution_state.turn_active = active;
            tree.branch_mut(&winner).unwrap().environment_id = Some("winner-env".into());
            if replace { tree.branch_mut(&winner).unwrap().yielded = true; }
            tree.pending_acceptance = Some(PendingAcceptance { branch_id: winner.clone(), interrupted: false, reuse_source_branches: BTreeSet::new(),
                stage: AcceptanceStage::Committing { outcome: Acceptance::Full, kept_source_environment: replace,
                    previous_status: BranchStatus::Running, accepted: true, yielded: None, reuse: vec![],
                    model_output: None, validation_id: 1, yield_options: Default::default() } });
            let commands = tree.apply_command_result(&winner, "promote", CommandOperation::Promote, CommandStatus::Applied, None).unwrap();
            for command in &commands {
                if let AgentCommand::CancelAcceptance { branch_id, command_id, generation } = command {
                    tree.handle_message(AgentMessage::CommandResult {
                        branch_id: branch_id.clone(), command_id: command_id.clone(), generation: *generation,
                        operation_id: None, operation: CommandOperation::CancelAcceptance,
                        status: CommandStatus::Applied, reason: None,
                    }).unwrap();
                }
            }
            if !replace && active && survive {
                let branch = tree.branch(&sibling).unwrap();
                assert!(branch.status.is_live_candidate() && branch.yielded && branch.reattached && branch.survive_promotion);
                assert_eq!(tree.chance_parent(branch), Some(winner.as_str()));
                assert!(!tree.branch(&winner).unwrap().policy_state.contains_key("trial-phase"));
                let old_chance = branch.chance_id.clone().unwrap();
                let branch = tree.branch_mut(&sibling).unwrap();
                branch.status = BranchStatus::Finished;
                branch.execution_state.agent = AgentExecutionState::Running;
                branch.execution_state.turn_active = false;
                assert!(tree.candidate_due(&sibling));
                let mut actions = ControlActions::default();
                let part = PartialDisposition { results: vec![NotifiedResult {
                    id: "observation".into(), notification: "Read-only observation".into(), files: vec![], include_assistant_text: false, include_thinking: false,
                }], ..Default::default() };
                assert!(tree.apply_partial_delivery(&sibling, &old_chance, &part, true, true, &mut actions).unwrap());
                assert!(matches!(actions.commands.as_slice(), [AgentCommand::ResolvePending { branch_id, .. }] if branch_id == &winner));
                assert_eq!(tree.transfer_target(tree.branch(&sibling).unwrap(), false), Some(winner.as_str()));
                let next = tree.admit_chance(&winner, "next-model", "model", None, json!({}), None, Some(200)).unwrap();
                assert_eq!(tree.branch(&sibling).unwrap().chance_id.as_deref(), Some(next.as_str()));
                assert!(matches!(tree.make_promote_command(&sibling, None, false).unwrap(),
                    AgentCommand::Promote { replace: true, parent_branch_id, .. } if parent_branch_id == winner));
            } else {
                assert!(commands.iter().any(|command| matches!(command, AgentCommand::Discard { branch_id, .. } if branch_id == &sibling)));
                assert!(tree.branch(&sibling).unwrap().status.is_discarded());
            }
        }
    }

    #[test]
    fn replacement_receipt_keeps_winner_environment_and_retires_loser() {
        let mut tree = SpeculativeTree::new("agent".into());
        tree.create_authority("authority", "").unwrap();
        tree.branch_mut("authority").unwrap().environment_id = Some("loser-env".into());
        let winner = candidate(&mut tree, "model");
        let branch = tree.branch_mut(&winner).unwrap();
        branch.environment_id = Some("winner-env".into());
        branch.execution_state.turn_active = true;
        branch.yielded = true;
        tree.handle_message(AgentMessage::TurnCompleted { branch_id: winner.clone() }).unwrap();
        let AgentCommand::Promote { replace: true, command_id, generation, .. } = tree.make_promote_command(&winner, None, false).unwrap() else {
            panic!("expected replacement promotion");
        };
        tree.change_status(&winner, BranchStatus::Promoting, "test acceptance").unwrap();
        tree.pending_acceptance = Some(PendingAcceptance { branch_id: winner.clone(), interrupted: false, reuse_source_branches: BTreeSet::new(),
            stage: AcceptanceStage::Committing { outcome: Acceptance::Full, kept_source_environment:true,
                previous_status: BranchStatus::Running, accepted:true, yielded:None, reuse:Vec::new(),
                model_output:None, validation_id:1, yield_options:Default::default() } });
        let commands = tree.handle_message(AgentMessage::CommandResult {
            branch_id: winner.clone(), command_id, generation, operation_id: None,
            operation: CommandOperation::Promote, status: CommandStatus::Applied, reason: None,
        }).unwrap();
        assert_eq!(tree.authority_branch_id.as_deref(), Some(winner.as_str()));
        assert_eq!(tree.branch(&winner).unwrap().environment_id(), Some("winner-env"));
        assert_eq!(tree.branch("authority").unwrap().environment_id(), Some("loser-env"));
        assert!(commands.iter().any(|cmd| matches!(cmd, AgentCommand::Discard { branch_id, .. } if branch_id == "authority")));
        assert!(tree.task_finishing());
        assert!(tree.start_materialization().is_none(), "old Authority still needs to retire");
        let discard = commands.iter().find(|cmd| matches!(cmd, AgentCommand::Discard { branch_id, .. } if branch_id == "authority")).unwrap();
        let AgentCommand::Discard { command_id, generation, .. } = discard else { unreachable!() };
        let cleanup = tree.handle_message(AgentMessage::CommandResult {
            branch_id: "authority".into(), command_id: command_id.clone(), generation: *generation,
            operation_id: None, operation: CommandOperation::Discard, status: CommandStatus::Applied,
            reason: None,
        }).unwrap();
        let [AgentCommand::Cleanup { command_id, generation, .. }] = cleanup.as_slice() else {
            panic!("expected retired Authority cleanup: {cleanup:?}");
        };
        tree.handle_message(AgentMessage::CommandResult {
            branch_id: "authority".into(), command_id: command_id.clone(), generation: *generation,
            operation_id: None, operation: CommandOperation::Cleanup, status: CommandStatus::Applied,
            reason: None,
        }).unwrap();
        let loser = tree.branch_mut("authority").unwrap();
        loser.execution_state.runtime = RuntimeExecutionState::Cleaned;
        tree.refresh_cleanup("authority").unwrap();
        let release = commands.iter().find_map(|cmd| match cmd {
            AgentCommand::CancelAcceptance { command_id, generation, .. } => Some((command_id, generation)),
            _ => None,
        }).unwrap();
        tree.handle_message(AgentMessage::CommandResult {
            branch_id: winner.clone(), command_id: release.0.clone(), generation: *release.1,
            operation_id: None, operation: CommandOperation::CancelAcceptance,
            status: CommandStatus::Applied, reason: None,
        }).unwrap();
        assert!(tree.task_writers_drained());
        assert_eq!(tree.start_materialization().map(|(env, _)| env).as_deref(), Some("winner-env"));
    }

    #[test]
    fn records_read_and_bash_policy_deliveries() {
        let mut tree = SpeculativeTree::new("agent".into());
        tree.create_authority("authority", "").unwrap();
        let results = [
            json!({"tool_name":"read", "arguments":{"path":"file", "offset":10, "limit":20},
                   "action_id":"read-1", "status":"succeeded"}),
            json!({"tool_name":"bash", "arguments":{"command":"sed -n 10,29p file"},
                   "action_id":"bash-1", "status":"succeeded"}),
            json!({"tool_name":"read", "arguments":{"path":"x".repeat(4097)}}),
        ];
        tree.record_policy_deliveries("source", "authority", &results);
        let deliveries = tree.prediction_mut("authority").unwrap().policy_state["delivered_results"]
            .as_array().unwrap();
        assert_eq!(deliveries.len(), 2);
        for (delivery, result) in deliveries.iter().zip(results.iter()) {
            for field in ["tool_name", "arguments", "action_id", "status"] {
                assert_eq!(delivery[field], result[field]);
            }
        }
    }

    #[test]
    fn post_promote_followup_records_actual_delivery() {
        let mut tree = SpeculativeTree::new("agent".into());
        tree.create_authority("authority", "").unwrap();
        let sibling = candidate(&mut tree, "fallback-model");
        let winner = candidate(&mut tree, "fallback-model");
        let part = PartialDisposition { results: vec![NotifiedResult { id: "remaining".into(), files: vec![], notification: "new".into(), include_assistant_text: false, include_thinking: false }],
            reuse: None, model_output: None };
        tree.pending_post_promote.insert(winner.clone(), vec![PostPromoteFollowup {
            branch_id: sibling.clone(), part: part.clone(), validation_id: 17,
        }]);
        let mut commands = Vec::new();
        tree.apply_post_promote_followups(&winner, "inner-model", &mut commands).unwrap();
        let [AgentCommand::ResolvePending { command_id, outcome: Some(outcome), .. }] = commands.as_slice() else { panic!("missing followup") };
        assert_eq!(outcome["results"], json!(part.results));
        let records = tree.drain_records();
        let record = records.iter().find(|record| record["command_id"] == json!(command_id)).unwrap();
        assert_eq!(record["part"], part.ledger("Salvage"));
        assert_eq!(record["branch_id"], json!(sibling));
        assert_eq!(record["target_branch_id"], json!(winner));
        assert_eq!(record["validation_id"], 17);
    }

    fn reuse_tree() -> (SpeculativeTree, String, String) {
        let mut tree = SpeculativeTree::new("agent".into());
        tree.create_authority("authority", "").unwrap();
        tree.handle_message(AgentMessage::BranchStarted { branch_id: "authority".into() }).unwrap();
        let selected = candidate(&mut tree, "old-model");
        let donor = candidate(&mut tree, "older-model");
        for (branch, actions) in [(&selected, &["a", "b"][..]), (&donor, &["a"][..])] {
            let record = tree.branch_mut(branch).unwrap();
            record.status = BranchStatus::Finished;
            record.execution_state.agent = AgentExecutionState::Stopped;
            record.yielded = true;
            for &id in actions {
                record.action_facts.insert(id.into(), ActionFinishedFact {
                    usage: None,
                    action_id: id.into(), action_kind: ActionKind::ToolExecution,
                    status: ActionStatus::Succeeded, timestamp_ms: 1, started_at_ms: None,
                    result: Some(json!({"tool_name":"bash"})), evidence: None, tool_calls: None,
                });
            }
        }
        tree.pending_tool_reuse.insert("authority".into(), PendingToolReuse {
            parent_branch_id: "authority".into(), model_action_id: "current".into(),
            tool_calls: vec![json!({"id":"target", "name":"bash"})],
            claimed_targets: BTreeSet::new(), evaluated_candidates: BTreeSet::new(),
            session_matched: false, release_needed: false,
        });
        (tree, selected, donor)
    }

    #[test]
    fn validates_legacy_local_and_cross_branch_reuse() {
        let (mut tree, selected, donor) = reuse_tree();
        let legacy = json!({"sources":[{"action_id":"a"}], "target_action_id":"target"});
        let local = json!({"sources":[{"action_id":"a"},{"action_id":"b"}], "target_action_id":"target"});
        let cross = json!({"sources":[{"action_id":"a"},{"branch_id":donor,"action_id":"a"}], "target_action_id":"target"});
        let valid = |tree: &SpeculativeTree, raw: Value| {
            let reuse = serde_json::from_value(raw).unwrap();
            tree.valid_tool_reuse(tree.branch(&selected).unwrap(), &[reuse])
        };
        assert!(valid(&tree, legacy));
        assert!(valid(&tree, local));
        assert!(valid(&tree, cross.clone()));
        assert_eq!(tree.sibling_tool_sources(tree.branch(&selected).unwrap()).next().unwrap().0, donor);
        for sources in [json!([]), json!([{"action_id":"missing"}]),
            json!([{"action_id":"a"},{"branch_id":selected,"action_id":"a"}]),
            json!([{"branch_id":"other","action_id":"a"}])]
        {
            assert!(!valid(&tree, json!({"sources": sources, "target_action_id":"target"})));
        }
        let reuse: ToolReuse = serde_json::from_value(cross.clone()).unwrap();
        assert!(!tree.valid_tool_reuse(tree.branch(&selected).unwrap(), &[reuse.clone(), reuse]));
        tree.branch_mut(&donor).unwrap().action_facts.get_mut("a").unwrap().result = None;
        assert!(!valid(&tree, cross));
    }

    #[test]
    fn donor_cleanup_waits_for_authority_cache_handoff() {
        let (mut tree, selected, donor) = reuse_tree();
        let reuse: ToolReuse = serde_json::from_value(json!({
            "sources":[{"branch_id":donor,"action_id":"a"}],
            "model_action_id":"current", "target_action_id":"target"
        })).unwrap();
        tree.pending_acceptance = Some(PendingAcceptance {
            branch_id: selected.clone(), interrupted: false, reuse_source_branches: BTreeSet::from([donor.clone()]),
            stage: AcceptanceStage::Committing {
                outcome: Acceptance::PartResults { results: vec![] }, kept_source_environment: false,
                previous_status: BranchStatus::Finished, accepted: false, yielded: None, reuse: vec![reuse.clone()],
                model_output: None, validation_id: 19, yield_options: Default::default(),
            },
        });
        let commands = tree.discard_candidate(&donor, DiscardedReason::NotSelected, "donor discarded").unwrap();
        assert!(commands.is_empty());
        assert!(tree.valid_tool_reuse(tree.branch(&selected).unwrap(), &[reuse]));
        let caps = crate::protocol::contract::RuntimeCapabilities::default();
        assert!(!tree.progress(&caps).unwrap().commands.iter().any(|cmd| cmd.branch_id() == donor));
        tree.apply_command_result(&selected, "part-promote", CommandOperation::Promote, CommandStatus::Applied, None).unwrap();
        assert!(tree.branch(&donor).unwrap().reused_source_actions.contains("a"));
        assert!(tree.progress(&caps).unwrap().commands.iter().any(|cmd| matches!(cmd, AgentCommand::Cleanup { branch_id, .. } if branch_id == &donor)));
    }

    #[test]
    fn no_live_candidate_releases_arbitration_immediately() {
        let mut tree = SpeculativeTree::new("agent".into());
        tree.create_authority("authority", "").unwrap();
        tree.pending_tool_reuse.insert("authority".into(), PendingToolReuse {
            parent_branch_id: "authority".into(), model_action_id: "model".into(),
            tool_calls: vec![json!({"id":"target","name":"bash"})],
            claimed_targets: BTreeSet::new(), evaluated_candidates: BTreeSet::new(),
            session_matched: false, release_needed: true,
        });
        let mut actions = ControlActions::default();
        tree.flush_tool_reuse(&mut actions).unwrap();
        assert!(actions.commands.iter().any(|command| matches!(command,
            AgentCommand::ResolvePending { branch_id, operation_id, outcome: Some(outcome), .. }
            if branch_id == "authority" && operation_id == "model" && outcome["phase"] == "continue")));
    }

    #[test]
    fn session_cache_matches_after_source_release_and_releases_on_miss() {
        let (mut tree, selected, donor) = reuse_tree();
        tree.session_tool_reuse_enabled = true;
        tree.discard_candidate(&donor, DiscardedReason::NotSelected, "old turn").unwrap();
        tree.apply_cleanup(&donor).unwrap();
        tree.discard_candidate(&selected, DiscardedReason::NotSelected, "old turn").unwrap();
        tree.apply_cleanup(&selected).unwrap();
        assert!(tree.pending_candidates().is_empty());
        let other = candidate(&mut tree, "unrelated-model");
        let branch = tree.branch_mut(&other).unwrap();
        branch.rule_name = Some("sandbox_trial".into());
        branch.status = BranchStatus::Finished;
        branch.yielded = true;
        assert!(tree.pending_candidates().contains(&other));
        tree.session_reusable_tools.push_back(SessionReusableTool {
            started_at_ms: None,
            branch_id: donor.clone(), action_id: "a".into(), tool_name: "bash".into(),
            arguments: json!({"command":"pytest"}), exit_code: Some(0), is_error: false,
            output_text: "ok".into(), source_truncated: false, preview_truncated: false, truncated: false,
            action_reads: json!({"paths":["/work/a"],"truncated":true}),
            read_paths: BTreeSet::from(["/work/a".into()]), read_dirs: BTreeSet::new(), reads_incomplete: true,
        });
        let pending = tree.pending_tool_reuse.get_mut("authority").unwrap();
        pending.release_needed = true;
        for hit in [true, false] {
            let mut tree = tree.clone();
            let mut actions = ControlActions::default();
            tree.flush_tool_reuse(&mut actions).unwrap();
            let [(work, ControlOperation::SessionToolMatch(_, _))] = actions.operations.as_slice() else { panic!("expected session match") };
            assert!(actions.commands.is_empty());
            let mut repeated = ControlActions::default();
            tree.flush_tool_reuse(&mut repeated).unwrap();
            assert!(repeated.operations.is_empty() && repeated.commands.is_empty());
            let mappings = if hit { json!([{"sources":[{"branch_id":donor,"action_id":"a"}], "target_action_id":"target"}]) } else { json!([]) };
            let outcome = serde_json::from_value(json!({"verdict":"incompatible", "reusable_tools":mappings})).unwrap();
            let actions = tree.complete_work(*work, Ok(ControlResult::Match(outcome))).unwrap();
            assert!(tree.pending_tool_reuse.is_empty());
            assert!(actions.commands.iter().any(|command| matches!(command,
                AgentCommand::ResolvePending { branch_id, operation_id, outcome: Some(outcome), .. }
                if branch_id == "authority" && operation_id == "current" && outcome["phase"] == "continue"
                    && outcome["reuse_tool_result"].as_array().map_or(0, Vec::len) == usize::from(hit))));
            assert!(actions.operations.iter().all(|(_, work)| !matches!(work, ControlOperation::SessionToolMatch(..))));
        }
    }

    #[test]
    fn session_cache_admits_scratch_writes_but_rejects_and_invalidates_workspace_writes() {
        use crate::control_plane::policy::PolicyMetric;
        let root = "/var/tmp/ascout-live/work/output";
        let workspace = format!("{root}/workspace");
        let read = format!("{workspace}/test_app.py");
        let mut tree = SpeculativeTree::with_workspace_path("agent", format!("{root}/run"), &workspace).unwrap();
        tree.isolated_mounts = vec![MountSpec { target: workspace.clone(), publish: true }];
        tree.metrics.extend([PolicyMetric::ActionReads, PolicyMetric::ActionWrites]);
        tree.create_authority("authority", "").unwrap();
        let parent = candidate(&mut tree, "old-model");
        let inner = tree.admit_chance(&parent, "nested-model", "model", None, json!({}), None, Some(110)).unwrap();
        let AgentCommand::StartCandidate { branch_id: donor, .. } = tree.create_candidate(&inner, None, &json!({"kind":"model_output"})).unwrap() else { unreachable!() };
        let scratch_write = "/var/tmp/ascout-live/work/home/.cache/pylint/check.stats".to_owned();
        let benchmarks = format!("{workspace}/.benchmarks");
        let git_index = format!("{workspace}/.git/index");
        for (branch, id, at, writes, truncated, retained) in [
            ("authority", "pre-fork-edit", 20, vec![read.as_str()], false, vec![]),
            (donor.as_str(), "test", 120, vec![scratch_write.as_str(), &benchmarks, &git_index], false, vec!["test"]),
            ("authority", "disjoint", 140, vec!["/tmp/other", &format!("{workspace}/unrelated.py")], false, vec!["test"]),
            ("authority", "state", 160, vec![&format!("{root}/run/state.json")], false, vec!["test", "state"]),
            ("authority", "overlap", 180, vec![scratch_write.as_str(), read.as_str()], false, vec![]),
            ("authority", "unknown", 200, vec![scratch_write.as_str()], true, vec![]),
        ] {
            let task_id = tree.execution_id.clone();
            tree.handle_message(AgentMessage::ActionStarted {
                task_id: task_id.clone(), branch_id: branch.into(), action_id: id.into(),
                action_kind: ActionKind::ToolExecution, name: "bash".into(), arguments: json!({}),
                parent_action_id: None, checkpoint: None, timestamp_ms: at - 5,
            }).unwrap();
            tree.handle_message(AgentMessage::ActionFinished {
                task_id, branch_id: branch.into(), action_id: id.into(),
                action_kind: ActionKind::ToolExecution, status: ActionStatus::Succeeded,
                result: json!({"tool_name":"bash", "arguments":{"command":"python -m pytest"}, "exit_code":0}),
                timestamp_ms: at, evidence: Some(json!({
                    "action_reads":{"paths":[read], "truncated":false},
                    "action_writes":{"paths":writes, "truncated":truncated},
                })),
            }).unwrap();
            assert_eq!(tree.session_reusable_tools.iter().map(|tool| tool.action_id.as_str()).collect::<Vec<_>>(), retained, "{id}");
        }
    }

    #[test]
    fn session_cache_ignores_verification_artifact_writes() {
        use crate::control_plane::policy::PolicyMetric;
        let mut tree = SpeculativeTree::with_workspace_path("agent", "/run", "/work").unwrap();
        tree.metrics.extend([PolicyMetric::ActionReads, PolicyMetric::ActionWrites]);
        tree.create_authority("authority", "").unwrap();
        let artifacts = ["/work/.pytest_cache/v/cache/nodeids", "/work/.benchmarks/", "/work/.git/index", "/work/tests/a.pyc", "/work/.git/index/subpath"];
        let full_reads = json!({"paths":["/work/tests/test_app.py", "/work/.git/index"], "truncated":false});
        let capped_reads = json!({"paths":["/work/tests/test_app.py"], "truncated":true});
        for (id, writes, reads, expected) in [
            ("first", artifacts.as_slice(), full_reads, vec!["first"]),
            ("second", artifacts.as_slice(), capped_reads, vec!["first", "second"]),
            ("missing", artifacts.as_slice(), Value::Null, vec!["first", "second", "missing"]),
            ("unrelated-edit", ["/work/unrelated.py"].as_slice(), Value::Null, vec!["first"]),
            ("edit", ["/work/tests/test_app.py"].as_slice(), Value::Null, vec![]),
        ] {
            tree.handle_message(AgentMessage::ActionStarted {
                task_id: String::new(), branch_id: "authority".into(), action_id: id.into(),
                action_kind: ActionKind::ToolExecution, name: "bash".into(), arguments: json!({}),
                parent_action_id: None, checkpoint: None, timestamp_ms: 10,
            }).unwrap();
            tree.handle_message(AgentMessage::ActionFinished {
                task_id: String::new(), branch_id: "authority".into(), action_id: id.into(),
                action_kind: ActionKind::ToolExecution, status: ActionStatus::Succeeded,
                result: json!({"tool_name":"bash", "arguments":{"command":"python -m pytest"}}),
                timestamp_ms: 20, evidence: Some(json!({
                    "action_reads":reads,
                    "reused_tool_result":id == "edit",
                    "action_writes":{"paths":writes, "truncated":false},
                })),
            }).unwrap();
            assert_eq!(tree.session_reusable_tools.iter().map(|tool| tool.action_id.as_str()).collect::<Vec<_>>(), expected);
        }
    }

    #[test]
    fn session_cache_preserves_proven_unchanged_workspace_only() {
        for (flag, retained) in [(Some(json!(true)), true), (Some(json!(false)), false),
                                  (Some(json!("true")), false), (None, false)] {
            let mut tree = SpeculativeTree::with_workspace_path("agent", "/run", "/work").unwrap();
            tree.create_authority("authority", "").unwrap();
            tree.session_reusable_tools.push_back(SessionReusableTool {
                started_at_ms: None,
                branch_id: "old".into(), action_id: "test".into(), tool_name: "bash".into(),
                arguments: Value::Null, exit_code: Some(0), is_error: false, output_text: String::new(),
                source_truncated: false, preview_truncated: false, truncated: false, action_reads: Value::Null, read_paths: BTreeSet::from(["/work/a".into()]),
                read_dirs: BTreeSet::new(), reads_incomplete: false,
            });
            let mut evidence = json!({"action_writes":{"paths":["/work/a"],"truncated":true}});
            if let Some(flag) = flag { evidence["workspace_unchanged"] = flag; }
            tree.branch_mut("authority").unwrap().action_facts.insert("stash".into(), ActionFinishedFact {
                usage: None,
                action_id: "stash".into(), action_kind: ActionKind::ToolExecution, status: ActionStatus::Succeeded,
                timestamp_ms: 20, started_at_ms: None, result: None, tool_calls: None, evidence: Some(evidence),
            });
            tree.invalidate_session_tool_cache("authority", "stash");
            assert_eq!(!tree.session_reusable_tools.is_empty(), retained);
        }
    }

    #[test]
    fn session_cache_evicts_intersecting_writes_but_keeps_disjoint_writes() {
        let mut tree = SpeculativeTree::with_workspace_path("agent", "/run", "/work").unwrap();
        tree.session_reusable_tools.push_back(SessionReusableTool {
            started_at_ms: None,
            branch_id: "old".into(), action_id: "a".into(), tool_name: "bash".into(),
            arguments: Value::Null, exit_code: Some(0), is_error: false, output_text: "".into(),
            source_truncated: false, preview_truncated: false, truncated: false, action_reads: json!({}),
            read_paths: BTreeSet::from(["/work/a".into()]), read_dirs: BTreeSet::new(), reads_incomplete: false,
        });
        tree.create_authority("authority", "").unwrap();
        let metadata = candidate(&mut tree, "metadata-model");
        let disjoint = candidate(&mut tree, "disjoint-model");
        let overlap = candidate(&mut tree, "overlap-model");
        let mut incomplete = tree.session_reusable_tools[0].clone();
        incomplete.action_id = "pytest".into();
        incomplete.reads_incomplete = true;
        tree.session_reusable_tools.push_back(incomplete);
        for (donor, path, retained) in [
            (metadata, "/work/.benchmarks/", vec!["a", "pytest"]),
            (disjoint, "/work/b", vec!["a"]),
            (overlap, "/work/a", vec![]),
        ] {
            tree.branch_mut(&donor).unwrap().action_facts.insert(path.into(), ActionFinishedFact {
                usage: None,
                action_id: path.into(), action_kind: ActionKind::ToolExecution, status: ActionStatus::Succeeded,
                timestamp_ms: 20, started_at_ms: None, result: None, tool_calls: None,
                evidence: Some(json!({"action_writes":{"paths":[path],"truncated":false}})),
            });
            tree.change_authority(&donor).unwrap();
            assert_eq!(tree.session_reusable_tools.iter().map(|tool| tool.action_id.as_str()).collect::<Vec<_>>(), retained);
        }
    }

    pub(crate) fn lazy_tool_reuse_tree() -> (SpeculativeTree, String) {
        let mut tree = SpeculativeTree::new("agent".into());
        tree.create_authority("authority", "").unwrap();
        tree.handle_message(AgentMessage::BranchStarted { branch_id: "authority".into() }).unwrap();
        let model_chance = tree.admit_chance("authority", "model", "model", None, json!({}), None, Some(1)).unwrap();
        let AgentCommand::StartCandidate { branch_id: winner, .. } = tree.create_candidate(&model_chance, None, &json!({"kind":"predicted_tool_calls"})).unwrap() else { unreachable!() };
        {
            let branch = tree.branch_mut(&winner).unwrap();
            branch.status = BranchStatus::Finished;
            branch.execution_state.agent = AgentExecutionState::Stopped;
            branch.yielded = true;
            branch.environment_id = Some("winner-env".into());
            branch.action_facts.insert("source".into(), ActionFinishedFact {
                usage: None, action_id: "source".into(), action_kind: ActionKind::ToolExecution,
                status: ActionStatus::Succeeded, timestamp_ms: 2, started_at_ms: None,
                result: Some(json!({"tool_name":"bash", "content":"source result"})), evidence: None, tool_calls: None,
            });
        }
        let model = tree.chance_mut(&model_chance).unwrap();
        model.speculation_kind = Some(ActionKind::ModelInference);
        model.authority = AuthorityState::Arrived;
        model.authority_outcome = Some(json!({"tool_calls": []}));
        tree.register_action("authority", "target".into(), ActionRecord {
            action_kind: ActionKind::ToolExecution, name: "bash".into(), parent_action_id: None,
            arguments: Some(json!({})), started_at_ms: None, progress: None,
        }).unwrap();
        let lazy = tree.admit_chance("authority", "target", "bash", None, json!({}), None, Some(3)).unwrap();
        assert_eq!(tree.chance(&lazy).unwrap().authority, AuthorityState::NotRequested);
        let boundary = tree.tool_reuse_boundary(tree.branch(&winner).unwrap()).unwrap();
        assert_eq!(boundary.0, "target");
        assert_eq!(boundary.1[0]["id"], "target");
        assert!(tree.cross_boundary_tool_reuse_due(tree.branch(&winner).unwrap()));
        (tree, winner)
    }

    #[test]
    fn progress_matches_yielded_candidate_at_lazy_tool_boundary() {
        let (mut tree, winner) = lazy_tool_reuse_tree();
        assert!(tree.pending_tool_reuse.is_empty());

        let actions = tree.progress(&crate::protocol::contract::RuntimeCapabilities::default()).unwrap();

        assert!(actions.operations.iter().any(|(_, operation)| matches!(operation,
            ControlOperation::Match(branch_id) if branch_id == &winner)));
    }

    #[test]
    fn empty_yield_does_not_dispose_again_at_the_same_lazy_boundary() {
        let (mut tree, winner) = lazy_tool_reuse_tree();
        let caps = crate::protocol::contract::RuntimeCapabilities::default();
        let match_id = tree.progress(&caps).unwrap().operations.into_iter().find_map(|(id, op)|
            matches!(op, ControlOperation::Match(branch) if branch == winner).then_some(id)).unwrap();
        let matched = serde_json::from_value(json!({"verdict":"incompatible"})).unwrap();
        tree.complete_work(match_id, Ok(ControlResult::Match(matched))).unwrap();
        let dispose_id = tree.progress(&caps).unwrap().operations.into_iter().find_map(|(id, op)|
            matches!(op, ControlOperation::Dispose(parent, branches) if parent == "authority" && branches == [winner.clone()]).then_some(id)).unwrap();
        let outcome = BranchDispositionOutcome { branch_id: winner.clone(), outcome: ValidationOutcome {
            compatible: false, verdict: "incompatible".into(), validated_at_ms: None, validation_duration_ms: None,
            intent: DispositionIntent::Yield(PartialDisposition::default(), YieldOptions::default()),
            audit: None, policy_error: None,
        }};
        tree.complete_work(dispose_id, Ok(ControlResult::Dispositions(vec![outcome]))).unwrap();
        assert!(tree.lazy_tool_reuse_chance("authority").unwrap().lazy_evaluated_candidates.contains(&winner));
        assert!(!tree.cross_boundary_tool_reuse_due(tree.branch(&winner).unwrap()));
        assert!(!tree.progress(&caps).unwrap().operations.iter().any(|(_, op)|
            matches!(op, ControlOperation::Match(branch) if branch == &winner)
            || matches!(op, ControlOperation::Dispose(_, branches) if branches.contains(&winner))));
    }

    #[test]
    fn lazy_tool_boundary_releases_pending_tool_after_salvage_reuse() {
        assert_lazy_tool_reuse_releases_pending_tool(false);
    }

    #[test]
    fn lazy_tool_boundary_releases_pending_tool_after_yield_reuse() {
        assert_lazy_tool_reuse_releases_pending_tool(true);
    }

    fn assert_lazy_tool_reuse_releases_pending_tool(yielded: bool) {
        let (mut tree, winner) = lazy_tool_reuse_tree();
        let reuse: ToolReuse = serde_json::from_value(json!({
            "sources":[{"action_id":"source"}], "target_action_id":"target",
            "model_action_id":"target", "derived_output":"reused output"
        })).unwrap();
        let part = PartialDisposition { results: vec![], reuse: Some(vec![reuse.clone()]), model_output: None };
        let outcome = BranchDispositionOutcome { branch_id: winner.clone(), outcome: ValidationOutcome {
            compatible: false, verdict: "incompatible".into(), validated_at_ms: None, validation_duration_ms: None,
            intent: if yielded { DispositionIntent::Yield(part.clone(), YieldOptions::default()) } else { DispositionIntent::Salvage(part.clone()) },
            audit: None, policy_error: None,
        }};
        let mut actions = ControlActions::default();
        tree.schedule(ControlOperation::Dispose("authority".into(), vec![winner.clone()]), &mut actions);
        let (work_id, _) = actions.operations.pop().unwrap();
        let actions = tree.complete_work(work_id, Ok(ControlResult::Dispositions(vec![outcome]))).unwrap();
        assert_eq!(tree.pending_acceptance.as_ref().map(|pending| &pending.branch_id), Some(&winner));
        assert!(actions.commands.iter().any(|command| matches!(command,
            AgentCommand::PrepareAcceptance { branch_id, reuse_tool_result: Some(mappings), .. }
                if branch_id == &winner && mappings[0]["target_action_id"] == "target")));
        tree.pending_acceptance.as_mut().unwrap().stage = AcceptanceStage::Committing {
            outcome: Acceptance::PartResults { results: vec![] }, kept_source_environment: false,
            previous_status: BranchStatus::Finished, accepted: !yielded, yielded: yielded.then_some(part),
            reuse: vec![reuse], model_output: None, validation_id: work_id, yield_options: YieldOptions::default(),
        };
        let commands = tree.apply_command_result(&winner, "part-promote", CommandOperation::Promote, CommandStatus::Applied, None).unwrap();
        assert!(commands.iter().any(|command| matches!(command,
            AgentCommand::ResolvePending { branch_id, operation_id, outcome: Some(outcome), .. }
                if branch_id == "authority" && operation_id == "target" && outcome["phase"] == "execute")));
    }

    #[test]
    fn unrelated_reuse_does_not_release_a_lazy_tool() {
        for yielded in [false, true] {
            let (mut tree, winner) = lazy_tool_reuse_tree();
            let reuse = serde_json::from_value(json!({
                "sources":[{"action_id":"source"}], "target_action_id":"other-target",
                "model_action_id":"other-model", "derived_output":"reused output"
            })).unwrap();
            // The adapter acknowledged reuse at a different boundary.
            tree.pending_acceptance = Some(PendingAcceptance {
                branch_id: winner.clone(), interrupted: false, reuse_source_branches: BTreeSet::new(),
                stage: AcceptanceStage::Committing {
                    outcome: Acceptance::PartResults { results: vec![] }, kept_source_environment: false,
                    previous_status: BranchStatus::Finished, accepted: !yielded,
                    yielded: yielded.then(PartialDisposition::default), reuse: vec![reuse],
                    model_output: None, validation_id: 1, yield_options: YieldOptions::default(),
                },
            });
            let commands = tree.apply_command_result(&winner, "part-promote", CommandOperation::Promote, CommandStatus::Applied, None).unwrap();
            assert!(!commands.iter().any(|command| matches!(command,
                AgentCommand::ResolvePending { branch_id, operation_id, .. }
                    if branch_id == "authority" && operation_id == "target")), "yielded={yielded}");
            assert_eq!(tree.lazy_tool_reuse_chance("authority").unwrap().authority, AuthorityState::NotRequested);
        }
    }

    #[test]
    fn mixed_salvage_records_model_command_after_agent_promote() {
        let mut tree = SpeculativeTree::new("agent".into());
        tree.create_authority("authority", "").unwrap();
        tree.handle_message(AgentMessage::BranchStarted { branch_id: "authority".into() }).unwrap();
        let source = candidate(&mut tree, "held-model-action");
        let output = json!({"kind":"text", "text":"answer"});
        tree.pending_acceptance = Some(PendingAcceptance { branch_id: source.clone(), interrupted: false, reuse_source_branches: BTreeSet::new(),
            stage: AcceptanceStage::Committing {
                outcome: Acceptance::PartResults { results: vec!["file-action".into()] }, kept_source_environment: false,
                previous_status: BranchStatus::Finished, accepted: true, yielded: None, reuse: vec![],
                model_output: Some(output.clone()), validation_id: 18, yield_options: YieldOptions::default(),
            },
        });
        let commands = tree.apply_command_result(&source, "part-promote", CommandOperation::Promote, CommandStatus::Applied, None).unwrap();
        let (command_id, operation_id) = commands.iter().find_map(|command| match command {
            AgentCommand::ResolvePending { command_id, operation_id, outcome: Some(outcome), .. }
                if outcome["model_output"] == output => Some((command_id, operation_id)),
            _ => None,
        }).unwrap();
        let records = tree.drain_records();
        let record = records.iter().find(|record| record["command_id"] == json!(command_id)).unwrap();
        assert_eq!(record["promote_command_id"], "part-promote");
        assert_eq!(record["validation_id"], 18);
        assert_eq!(record["target_action_id"], json!(operation_id));
        assert_eq!(record["part"]["model_action_id"], "held-model-action");
    }

    #[test]
    fn candidate_establish_waits_for_pending_authority_observe_effect() {
        for observe_result in [Ok(ControlResult::Completed), Err("observe failed".into())] {
            let mut tree = SpeculativeTree::new("agent".into());
            tree.set_execution_id("task-1".into()).unwrap();
            tree.create_authority("authority", "").unwrap();
            tree.bind_environment("authority", "env-auth".into()).unwrap();
            tree.handle_message(AgentMessage::BranchStarted { branch_id: "authority".into() }).unwrap();
            tree.handle_message(AgentMessage::ActionStarted {
                task_id: "task-1".into(), branch_id: "authority".into(), action_id: "tool-1".into(),
                action_kind: ActionKind::ToolExecution, name: "cancel_reservation".into(),
                parent_action_id: None, arguments: json!({"reservation_id": "R1"}), checkpoint: None, timestamp_ms: 1,
            }).unwrap();
            tree.handle_message(AgentMessage::ActionFinished {
                task_id: "task-1".into(), branch_id: "authority".into(), action_id: "tool-1".into(),
                action_kind: ActionKind::ToolExecution, status: ActionStatus::Succeeded,
                result: json!({"is_error": false}), evidence: None, timestamp_ms: 2,
            }).unwrap();

            let mut caps = crate::protocol::contract::RuntimeCapabilities::default();
            caps.effect_protection.eec = true;
            let observe_id = tree.progress(&caps).unwrap().operations.iter()
                .find_map(|(id, op)| matches!(op, ControlOperation::ObserveEffect { .. }).then_some(*id))
                .expect("expected ObserveEffect");

            tree.register_action("authority", "model-2".into(), ActionRecord {
                action_kind: ActionKind::ModelInference, name: "model".into(),
                parent_action_id: None, arguments: None, started_at_ms: Some(3), progress: None,
            }).unwrap();
            let chance_id = tree.admit_chance("authority", "model-2", "model", None, json!({}), None, Some(3)).unwrap();
            tree.change_chance_stage(&chance_id, ChanceStage::Running, "Selected").unwrap();
            let mut predict_actions = ControlActions::default();
            tree.schedule(ControlOperation::Predict(ToolPending {
                chance_id, branch_id: "authority".into(), operation_id: "model-2".into(),
                tool_name: "model".into(), arguments: json!({}),
            }), &mut predict_actions);
            let after_predict = tree.complete_work(
                predict_actions.operations[0].0,
                Ok(ControlResult::Predictions(vec![json!({"kind": "model_output"})])),
            ).unwrap();
            assert!(!after_predict.operations.iter().any(|(_, op)| matches!(op, ControlOperation::Establish(_))));
            assert!(!tree.progress(&caps).unwrap().operations.iter().any(|(_, op)| matches!(op, ControlOperation::Establish(_))));

            tree.complete_work(observe_id, observe_result).unwrap();
            assert!(tree.progress(&caps).unwrap().operations.iter().any(|(_, op)| matches!(op, ControlOperation::Establish(_))));
        }
    }

    #[test]
    fn simulated_tool_resolution_marks_speculation_skipped() {
        let mut tree = SpeculativeTree::new("agent".into());
        tree.set_execution_id("task-1".into()).unwrap();
        tree.create_authority("authority", "").unwrap();
        let cand = candidate(&mut tree, "model-1");
        let req = crate::control_plane::gateway::agent::protocol::BeforeActionRequest {
            task_id: "task-1".into(),
            policy_digest: None,
            branch_id: cand.clone(),
            action_id: "pred-cand-0".into(),
            action_kind: ActionKind::ToolExecution,
            name: "update_reservation_flights".into(),
            arguments: json!({"reservation_id": "R1"}),
            checkpoint: Some(json!({"kind": "checkpoint", "adapter": "pi", "opaqueId": "c:0"})),
            workspace: None,
            collect_yield: false,
            admit: true,
            timestamp_ms: 10,
        };
        let (work_id, _) = tree.before_action(req).unwrap().operations.pop().unwrap();
        let actions = tree
            .complete_work(
                work_id,
                Ok(ControlResult::BeforeAction(
                    crate::control_plane::speculative_tree::actions::BeforeActionOutcome::Simulate,
                )),
            )
            .unwrap();
        let [AgentCommand::ResolvePending { branch_id, operation_id, outcome: Some(outcome), .. }] =
            actions.commands.as_slice()
        else {
            panic!("expected single ResolvePending for simulated tool, got {:?}", actions.commands);
        };
        assert_eq!(branch_id, &cand);
        assert_eq!(operation_id, "pred-cand-0");
        assert_eq!(outcome["phase"], "simulate");
        assert_eq!(outcome["speculation_skipped"], true);
    }

    fn nested_candidate_tree() -> (SpeculativeTree, String, String, String) {
        let mut tree = SpeculativeTree::new("agent".into());
        tree.set_execution_id("task-1".into()).unwrap();
        tree.create_authority("authority", "/work").unwrap();
        tree.bind_environment("authority", "env-auth".into()).unwrap();
        tree.handle_message(AgentMessage::BranchStarted { branch_id: "authority".into() }).unwrap();

        // Depth-1 candidate B1 (e.g., specagent_cow) under Authority's held model_inference.
        let b1 = candidate(&mut tree, "auth-model-1");
        tree.bind_environment(&b1, "env-b1".into()).unwrap();
        tree.handle_message(AgentMessage::BranchStarted { branch_id: b1.clone() }).unwrap();
        tree.branch_mut(&b1).unwrap().status = BranchStatus::Running;

        // Depth-2 candidate B2 (e.g., tomasullm_model_runahead) under B1's model_inference.
        tree.register_action(&b1, "b1-model-2".into(), ActionRecord {
            action_kind: ActionKind::ModelInference, name: "model".into(),
            parent_action_id: None, arguments: None, started_at_ms: Some(110), progress: None,
        }).unwrap();
        let inner_chance = tree.admit_chance(&b1, "b1-model-2", "model", None, json!({}), None, Some(110)).unwrap();
        let AgentCommand::StartCandidate { branch_id: b2, .. } = tree
            .create_candidate(&inner_chance, None, &json!({"kind": "predicted_tool_calls"}))
            .unwrap()
        else {
            unreachable!()
        };
        tree.bind_environment(&b2, "env-b2".into()).unwrap();
        tree.handle_message(AgentMessage::BranchStarted { branch_id: b2.clone() }).unwrap();
        let b2_rec = tree.branch_mut(&b2).unwrap();
        b2_rec.status = BranchStatus::Finished;
        b2_rec.execution_state.turn_active = false;
        b2_rec.action_facts.insert("b2-test".into(), ActionFinishedFact {
            action_id: "b2-test".into(),
            action_kind: ActionKind::ToolExecution,
            status: ActionStatus::Succeeded,
            timestamp_ms: 120,
            started_at_ms: Some(115),
            result: Some(json!({"tool_name": "bash", "arguments": {"command": "pytest tests/test_a.py"}, "content": [{"type": "text", "text": "1 passed"}]})),
            evidence: None,
            tool_calls: None,
            usage: None,
        });
        (tree, b1, b2, inner_chance)
    }

    #[test]
    fn nested_tool_reuse_into_active_candidate_parent() {
        let (mut tree, b1, b2, inner_chance) = nested_candidate_tree();
        // B1's model_inference finishes with tool_calls and arbitration_waiting=true.
        tree.handle_message(AgentMessage::ActionFinished {
            task_id: "task-1".into(),
            branch_id: b1.clone(),
            action_id: "b1-model-2".into(),
            action_kind: ActionKind::ModelInference,
            status: ActionStatus::Succeeded,
            result: json!({"tool_calls": [{"id": "b1-call-1", "name": "bash", "arguments": {"command": "pytest tests/test_a.py"}}]}),
            evidence: Some(json!({"arbitration_waiting": true})),
            timestamp_ms: 125,
        }).unwrap();

        // Per-branch pending_tool_reuse opened for B1 (not Authority).
        assert!(tree.pending_tool_reuse.contains_key(&b1));
        assert!(!tree.pending_tool_reuse.contains_key("authority"));

        // B2 gets a valid tool_reuse_boundary targeting B1's model_inference tool_calls.
        let boundary = tree.tool_reuse_boundary(tree.branch(&b2).unwrap()).expect("nested model_inference reuse boundary");
        assert_eq!(boundary.0, "b1-model-2");
        assert_eq!(boundary.1[0]["id"], "b1-call-1");
        let reuse: ToolReuse = serde_json::from_value(json!({
            "sources": [{"action_id": "b2-test"}],
            "model_action_id": "b1-model-2",
            "target_action_id": "b1-call-1"
        })).unwrap();
        assert!(tree.valid_tool_reuse(tree.branch(&b2).unwrap(), &[reuse.clone()]));

        // Authority-level session_reusable_tools MUST NOT be reused into a candidate parent with COW state.
        tree.session_reusable_tools.push_back(SessionReusableTool {
            started_at_ms: None,
            branch_id: "retired-auth-cand".into(),
            action_id: "auth-read".into(),
            tool_name: "bash".into(),
            arguments: json!({"command": "pytest tests/test_a.py"}),
            exit_code: Some(0),
            is_error: false,
            output_text: "ok".into(),
            source_truncated: false,
            preview_truncated: false,
            truncated: false,
            action_reads: Value::Null,
            read_paths: BTreeSet::new(),
            read_dirs: BTreeSet::new(),
            reads_incomplete: false,
        });
        let stale_session_reuse: ToolReuse = serde_json::from_value(json!({
            "sources": [{"branch_id": "retired-auth-cand", "action_id": "auth-read"}],
            "model_action_id": "b1-model-2",
            "target_action_id": "b1-call-1"
        })).unwrap();
        assert!(!tree.valid_tool_reuse(tree.branch(&b2).unwrap(), &[stale_session_reuse]));

        // Complete partial Promote of B2 into B1, verify claimed_targets recorded on B1 and B1 releases cleanly.
        tree.pending_acceptance = Some(PendingAcceptance {
            branch_id: b2.clone(),
            interrupted: false,
            reuse_source_branches: BTreeSet::new(),
            stage: AcceptanceStage::Committing {
                outcome: Acceptance::PartResults { results: vec![] },
                kept_source_environment: false,
                previous_status: BranchStatus::Finished,
                accepted: false,
                yielded: None,
                reuse: vec![reuse],
                model_output: None,
                validation_id: 21,
                yield_options: YieldOptions::default(),
            },
        });
        let post_promote_cmds = tree.apply_command_result(&b2, "part-promote-b2", CommandOperation::Promote, CommandStatus::Applied, None).unwrap();
        assert!(tree.pending_tool_reuse[&b1].claimed_targets.contains("b1-call-1"));
        assert!(!tree.tool_reuse_target_available(&b1, "b1-model-2", "b1-call-1"));
        // Acknowledge cancel_acceptance on B1 via handle_command_result so pending_commands clears.
        for cmd in post_promote_cmds {
            if let AgentCommand::CancelAcceptance { branch_id, command_id, generation } = cmd {
                tree.handle_command_result(&command_id, &branch_id, None, CommandOperation::CancelAcceptance, CommandStatus::Applied, generation, None).unwrap();
            }
        }

        // Release B1's arbitration gate once B2 is discarded and chance wait finishes.
        let _ = tree.finish_chance_wait(&inner_chance);
        let mut flush_actions = ControlActions::default();
        tree.flush_tool_reuse(&mut flush_actions).unwrap();
        assert!(!tree.pending_tool_reuse.contains_key(&b1));
        assert!(flush_actions.commands.iter().any(|cmd| matches!(cmd,
            AgentCommand::ResolvePending { branch_id, operation_id, outcome: Some(outcome), .. }
            if branch_id == &b1 && operation_id == "b1-model-2" && outcome["phase"] == "continue")));

        // Also verify lazy tool_execution boundary on candidate parent B1.
        let (mut tree2, b1_2, b2_2, _) = nested_candidate_tree();
        tree2.branch_mut(&b2_2).unwrap().yielded = true;
        tree2.register_action(&b1_2, "b1-tool-3".into(), ActionRecord {
            action_kind: ActionKind::ToolExecution, name: "bash".into(),
            parent_action_id: None, arguments: Some(json!({"command": "pytest tests/test_a.py"})),
            started_at_ms: Some(130), progress: None,
        }).unwrap();
        let _lazy = tree2.admit_chance(&b1_2, "b1-tool-3", "bash", None, json!({"command": "pytest tests/test_a.py"}), None, Some(130)).unwrap();
        let lazy_boundary = tree2.tool_reuse_boundary(tree2.branch(&b2_2).unwrap()).expect("nested lazy tool_execution reuse boundary");
        assert_eq!(lazy_boundary.0, "b1-tool-3");
        assert_eq!(lazy_boundary.1[0]["id"], "b1-tool-3");
    }

    #[test]
    fn nested_partial_delivery_allows_same_assumptions_and_blocks_cross_ancestor() {
        let (mut tree, b1, b2, inner_chance) = nested_candidate_tree();
        let part = PartialDisposition {
            results: vec![NotifiedResult {
                id: "b2-test".into(),
                files: vec![],
                notification: "Verified speculative observation (bash pytest tests/test_a.py) [exit=0]".into(),
                include_assistant_text: false,
                include_thinking: false,
            }],
            reuse: None,
            model_output: None,
        };
        let mut actions = ControlActions::default();
        assert!(tree.apply_partial_delivery(&b2, &inner_chance, &part, false, true, &mut actions).unwrap());
        assert!(actions.commands.iter().any(|cmd| matches!(cmd,
            AgentCommand::ResolvePending { branch_id, operation_id, outcome: Some(outcome), .. }
            if branch_id == &b1 && operation_id == "b1-model-2"
                && outcome["results"].as_array().is_some_and(|arr| arr.len() == 1))));

        // Cross-ancestor unresolved assumption (extra assumption not held by target B1) MUST still be blocked!
        let (mut tree2, _b1_2, b2_2, inner_chance_2) = nested_candidate_tree();
        tree2.branch_mut(&b2_2).unwrap().assumption_set.push(Assumption {
            chance_id: "unrelated-unresolved-chance".into(),
            proposal_id: "unrelated-proposal".into(),
        });
        let mut blocked_actions = ControlActions::default();
        assert!(!tree2.apply_partial_delivery(&b2_2, &inner_chance_2, &part, false, true, &mut blocked_actions).unwrap());
        assert!(blocked_actions.commands.is_empty());
    }

    #[test]
    fn per_branch_pending_tool_reuse_cleans_up_on_discard_and_promote() {
        let (mut tree, b1, _b2, _) = nested_candidate_tree();
        tree.pending_tool_reuse.insert("authority".into(), PendingToolReuse {
            parent_branch_id: "authority".into(), model_action_id: "auth-model-1".into(),
            tool_calls: vec![json!({"id": "auth-call", "name": "bash"})],
            claimed_targets: BTreeSet::new(), evaluated_candidates: BTreeSet::new(),
            session_matched: false, release_needed: true,
        });
        tree.pending_tool_reuse.insert(b1.clone(), PendingToolReuse {
            parent_branch_id: b1.clone(), model_action_id: "b1-model-2".into(),
            tool_calls: vec![json!({"id": "b1-call", "name": "bash"})],
            claimed_targets: BTreeSet::new(), evaluated_candidates: BTreeSet::new(),
            session_matched: false, release_needed: true,
        });

        // Discarding B1 removes B1's entry while leaving Authority's entry intact.
        let mut tree_discard = tree.clone();
        tree_discard.discard_candidate(&b1, DiscardedReason::MatchRejected, "discard b1").unwrap();
        assert!(!tree_discard.pending_tool_reuse.contains_key(&b1));
        assert!(tree_discard.pending_tool_reuse.contains_key("authority"));

        // Promoting B1 to Authority retires old Authority's pending_tool_reuse cleanly.
        let mut tree_promote = tree;
        tree_promote.apply_promote(&b1, false).unwrap();
        assert!(!tree_promote.pending_tool_reuse.contains_key("authority"));
    }

    #[test]
    fn nested_tool_reuse_rejected_on_stale_write_conflict() {
        let (mut tree, b1, b2, inner_chance) = nested_candidate_tree();
        // Record that B2 read /work/app.py during a tool call via real ActionStarted + ActionFinished,
        // while B1 wrote /work/app.py after the fork.
        tree.branch_mut(&b2).unwrap().status = BranchStatus::Running;
        tree.branch_mut(&b2).unwrap().execution_state.turn_active = true;
        tree.handle_message(AgentMessage::ActionStarted {
            task_id: "task-1".into(),
            branch_id: b2.clone(),
            action_id: "b2-read-app".into(),
            action_kind: ActionKind::ToolExecution,
            name: "bash".into(),
            parent_action_id: None,
            arguments: json!({"command": "pytest tests/test_a.py"}),
            checkpoint: None,
            timestamp_ms: 121,
        }).unwrap();
        tree.handle_message(AgentMessage::ActionFinished {
            task_id: "task-1".into(),
            branch_id: b2.clone(),
            action_id: "b2-read-app".into(),
            action_kind: ActionKind::ToolExecution,
            status: ActionStatus::Succeeded,
            result: json!({"tool_name": "bash", "arguments": {"command": "pytest tests/test_a.py"}, "content": [{"type": "text", "text": "1 passed"}]}),
            evidence: Some(json!({"action_reads": {"paths": ["/work/app.py"], "truncated": false}})),
            timestamp_ms: 122,
        }).unwrap();
        tree.branch_mut(&b2).unwrap().status = BranchStatus::Finished;
        tree.branch_mut(&b2).unwrap().execution_state.turn_active = false;
        let inner = tree.chance_mut(&inner_chance).unwrap();
        inner.deferred_forked = true;
        inner.authority_evidence = Some(json!({
            "action_writes_post_fork": {"paths": ["/work/app.py"], "truncated": false}
        }));
        tree.handle_message(AgentMessage::ActionFinished {
            task_id: "task-1".into(),
            branch_id: b1.clone(),
            action_id: "b1-model-2".into(),
            action_kind: ActionKind::ModelInference,
            status: ActionStatus::Succeeded,
            result: json!({"tool_calls": [{"id": "b1-call-1", "name": "bash", "arguments": {"command": "pytest tests/test_a.py"}}]}),
            evidence: Some(json!({"arbitration_waiting": true})),
            timestamp_ms: 125,
        }).unwrap();

        let (w_post, complete_post) = tree.deferred_fork_post_writes(&inner_chance, &[]).unwrap();
        let (unsalvageable, _) = tree.branch(&b2).unwrap().progress.deferred_reuse(&w_post, complete_post);
        assert!(unsalvageable.contains("b2-read-app"), "stale post-fork write on depth-1 parent must mark depth-2 tool unsalvageable");

        // And sibling reuse from a stale sibling is also excluded by unsafe_sibling_tool_sources.
        let b2_sibling = {
            let AgentCommand::StartCandidate { branch_id, .. } = tree
                .create_candidate(&inner_chance, None, &json!({"kind": "model_output"}))
                .unwrap()
            else { unreachable!() };
            branch_id
        };
        let offered: Vec<_> = tree.sibling_tool_sources(tree.branch(&b2_sibling).unwrap())
            .map(|(_, fact)| fact.action_id.clone())
            .collect();
        assert!(
            !offered.contains(&"b2-read-app".to_string()),
            "stale depth-2 sibling tool with conflicting post-fork write must not be offered for reuse"
        );
    }
}
