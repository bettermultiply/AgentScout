use super::*;

use super::result::{can_accept, result as make_result};
use crate::protocol::contract::*;
use crate::runtime::backend::*;

fn operation_context(environment_id: &str, request: &OperationRequest) -> BackendContext {
    BackendContext {
        session_id: None,
        execution_identity: None,
        tool_call_id: None,
        operation_id: request.request_id.clone(),
        generation: request.generation,
        task_id: request.task_id.clone(),
        environment_id: environment_id.to_string(),
        parent_environment_id: None,
        base_mark_id: match &request.operation {
            Operation::BranchEnvironment { base_mark_id, .. } => base_mark_id.clone(),
            _ => None,
        },
        target_mount_pid: None,
        target_mount_namespace: None,
    }
}

impl Shared {
    pub(super) fn dispatch(self: &Arc<Self>, mut request: OperationRequest) {
        use sha2::{Digest, Sha256};
        let carrier = request.trace_context.take();
        let fingerprint: [u8; 32] =
            Sha256::digest(serde_json::to_vec(&request).expect("operation requests serialize"))
                .into();
        request.trace_context = carrier;
        {
            let mut seen = self.seen.lock().unwrap();
            if let Some((original, _)) = seen.get(&request.request_id) {
                if original != &fingerprint {
                    let _ = self.out.send(AdapterMessage::Rejected {
                        request_id: request.request_id.clone(),
                        reason: "request id reused with different content".into(),
                    });
                    return;
                }
                // The original result is delivered to the control plane on this connection.
                let _ = self.out.send(AdapterMessage::Received {
                    request_id: request.request_id.clone(),
                });
                return;
            }
            if let Some(reason) = seen.admission_error(&request.request_id) {
                let _ = self.out.send(AdapterMessage::Rejected {
                    request_id: request.request_id.clone(),
                    reason: reason.into(),
                });
                return;
            }
            seen.insert(request.request_id.clone(), (fingerprint, false));
            let _ = self.out.send(AdapterMessage::Received {
                request_id: request.request_id.clone(),
            });
        }
        let preempt = matches!(
            &request.operation,
            Operation::SuspendEnvironment | Operation::CleanupEnvironment
        );
        let environment_id = request.environment_id.clone();
        let mut queues = self.queues.lock().unwrap();
        if self.is_cleaned(&environment_id) {
            drop(queues);
            Queue::process(self, &environment_id, &request, &CancelHandle::default());
        } else {
            queues
                .entry(environment_id.clone())
                .or_insert_with(|| Queue::start(self.clone(), environment_id))
                .enqueue(request, preempt);
        }
    }

    pub(super) fn is_cleaned(&self, environment_id: &str) -> bool {
        self.known.lock().unwrap().get(environment_id) == Some(&EnvironmentState::Cleaned)
    }

    pub(super) fn set_known(&self, environment_id: &str, state: EnvironmentState) {
        self.known
            .lock()
            .unwrap()
            .insert(environment_id.to_string(), state);
    }

    pub(super) fn execute(
        &self,
        environment_id: &str,
        request: &OperationRequest,
        cancel: &CancelHandle,
    ) -> OperationResult {
        let establishing = matches!(request.operation, Operation::EstablishEnvironment)
            && environment_id.is_empty();
        let owns = |id: &str| self.runtime.owns_environment(self.session_id, id);
        if (!establishing && !owns(environment_id) && !self.is_cleaned(environment_id))
            || matches!(&request.operation, Operation::AcceptEnvironment { source_environment_id, .. } if !owns(source_environment_id))
        {
            let mut result = make_result(request, ResultStatus::Failed, None, false);
            result.reason = Some("Environment does not belong to this control session".into());
            return result;
        }
        if self.is_cleaned(environment_id) {
            let state = Some(EnvironmentState::Cleaned);
            return if matches!(request.operation, Operation::CleanupEnvironment) {
                self.success(request, state, false)
            } else {
                self.not_applicable(request, state, "environment has been cleaned")
            };
        }
        let _operation = match self.runtime.enter_operation() {
            Ok(operation) => operation,
            Err(reason) => return self.reasoned_failure(request, None, reason),
        };
        let mut context = operation_context(environment_id, request);
        context.session_id = self.session_id;
        // Cleanup must cancel writers before querying a Backend's state.
        let state = if matches!(request.operation, Operation::CleanupEnvironment) {
            None
        } else {
            self.runtime.state(environment_id)
        };
        match &request.operation {
            Operation::MaterializeAuthority { resolution } => match self.runtime.materialize(&context, *resolution) {
                Ok(filesystem) => {
                    let mut result = self.success(request, state, can_accept(state));
                    if !filesystem.materialization_conflicts.is_empty() {
                        result.status = ResultStatus::Failed;
                        result.can_accept_operations = false;
                        result.reason = Some(if *resolution == MaterializationResolution::Overwrite
                            && filesystem.materialization_conflicts.iter().any(|conflict| !conflict.overwritable)
                        {
                            "a redirect source is missing or no longer a directory. Select skip or discard"
                        } else {
                            "host writeback conflicts require resolution"
                        }.into());
                    }
                    result.filesystem = Some(filesystem);
                    result
                }
                Err(error) => self.backend_error(request, environment_id, error),
            },
            Operation::EstablishEnvironment => {
                self.execute_establish(environment_id, request, state, &context)
            }
            Operation::BindEffectRules { branch_id, rules } => {
                match self.runtime.bind_effect_rules(&context, branch_id, rules) {
                    Ok(()) => self.success(request, state, can_accept(state)),
                    Err(error) => self.backend_error(request, environment_id, error),
                }
            }
            Operation::CommitEffects { receipt } => {
                let outcome = self
                    .runtime
                    .control(
                        [environment_id],
                        crate::runtime::coordination::Control::Drain,
                    )
                    .and_then(|_guard| {
                        self.runtime
                            .eec()
                            .commit(environment_id, receipt.clone())
                            .map_err(|error| BackendError::new(error.to_string()))
                    });
                match outcome {
                    Ok(progress) => {
                        let mut result = self.success(request, state, can_accept(state));
                        result.output = Some(CommandOutput { exit_code: 0,
                            stdout: serde_json::to_string(&progress).unwrap(), stderr: String::new() });
                        result
                    }
                    Err(error) => self.backend_error(request, environment_id, error),
                }
            }
            Operation::ObserveEffect {
                action_id,
                tool,
                arguments,
                result,
            } => {
                let invocation = crate::runtime::eec::Invocation::Tool {
                    action_id: action_id.clone(),
                    tool: tool.clone(),
                    arguments: arguments.clone(),
                };
                match self.runtime.eec().observe(invocation, result.clone()) {
                    Ok(()) => self.success(request, state, can_accept(state)),
                    Err(error) => {
                        self.backend_error(request, environment_id, BackendError::new(error.to_string()))
                    }
                }
            }
            Operation::LaunchAgent { agent } => {
                self.execute_launch_agent(environment_id, request, state, &context, agent)
            }
            Operation::BranchEnvironment { agent, lazy, .. } => {
                self.execute_branch(environment_id, request, state, &context, agent.as_ref(), *lazy)
            }
            Operation::AcceptEnvironment {
                source_environment_id,
                full,
                part,
                replace,
                target_suspended,
            } => {
                match self.runtime.accept_environment(
                    &context,
                    source_environment_id,
                    *full,
                    part.as_ref(),
                    *replace,
                    *target_suspended,
                ) {
                    Ok((accepted, filesystem)) => {
                        let actual = self.runtime.state(accepted);
                        let mut result = self.success_for_environment(
                            request,
                            accepted,
                            actual,
                            can_accept(actual),
                        );
                        result.filesystem = Some(filesystem);
                        result
                    }
                    Err(error) => self.backend_error(request, environment_id, error),
                }
            }
            Operation::SuspendEnvironment => {
                self.execute_suspend(environment_id, request, state, &context)
            }
            Operation::ResumeEnvironment => {
                self.execute_resume(environment_id, request, state, &context)
            }
            Operation::CleanupEnvironment => {
                self.execute_cleanup(environment_id, request, &context)
            }
            Operation::ToolContext { tool_name } => self.execute_tool_context(
                environment_id,
                request,
                state,
                &context,
                tool_name,
                cancel,
            ),
            Operation::MarkEnvironment { mark_id } => match self
                .runtime
                .mark_environment(&context, mark_id)
            {
                Ok(true) => self.success(request, state, can_accept(state)),
                Ok(false) => {
                    self.unsupported(request, state, "environment does not support marks".into())
                }
                Err(error) => self.backend_error(request, environment_id, error),
            },
            Operation::ReleaseMark { mark_id } => {
                match self.runtime.release_mark(&context, mark_id) {
                    Ok(()) => self.success(request, state, can_accept(state)),
                    Err(error) => self.backend_error(request, environment_id, error),
                }
            }
            Operation::ComparePaths {
                source_environment_id,
                files,
                dirs,
            } => match self
                .runtime
                .compare_paths(&context, source_environment_id, files, dirs)
            {
                Ok(comparison) => {
                    let mut response = self.success(request, state, can_accept(state));
                    response.filesystem = Some(crate::protocol::contract::FilesystemResult {
                        path_comparison: Some(comparison),
                        ..Default::default()
                    });
                    response
                }
                Err(error) => self.backend_error(request, environment_id, error),
            },
        }
    }

    fn execute_establish(
        &self,
        environment_id: &str,
        request: &OperationRequest,
        state: Option<EnvironmentState>,
        context: &BackendContext,
    ) -> OperationResult {
        if !request.environment_id.is_empty() {
            return self.reasoned_failure(
                request,
                state,
                "establish must not supply an Environment identity",
            );
        }
        match self.runtime.create_environment(context) {
            Ok(new_environment_id) => {
                let actual = self.runtime.state(&new_environment_id);
                let mut result = self.success_for_environment(
                    request,
                    &new_environment_id,
                    actual,
                    can_accept(actual),
                );
                result.resources = vec![
                    ResourceNote {
                        content: Content::Process,
                        note: "environment process started".to_string(),
                    },
                    ResourceNote {
                        content: Content::Workspace,
                        note: "environment workspace created".to_string(),
                    },
                ];
                result
            }
            Err(error) => self.backend_error(request, environment_id, error),
        }
    }

    fn execute_launch_agent(
        &self,
        environment_id: &str,
        request: &OperationRequest,
        state: Option<EnvironmentState>,
        context: &BackendContext,
        agent: &AgentLaunch,
    ) -> OperationResult {
        match state {
            Some(EnvironmentState::Available) => {}
            Some(other) => {
                return self.not_applicable(
                    request,
                    Some(other),
                    "environment cannot accept operations",
                );
            }
            None => return self.unknown_environment(request),
        }
        match self.runtime.launch_agent(context, agent) {
            Ok(()) => {
                let actual = self.runtime.state(environment_id);
                self.success(request, actual, can_accept(actual))
            }
            Err(mut error) => {
                error.message = format!("agent launch failed: {}", error.message);
                self.backend_error(request, environment_id, error)
            }
        }
    }

    fn execute_branch(
        &self,
        environment_id: &str,
        request: &OperationRequest,
        state: Option<EnvironmentState>,
        context: &BackendContext,
        agent: Option<&AgentLaunch>,
        lazy: bool,
    ) -> OperationResult {
        match state {
            Some(EnvironmentState::Available | EnvironmentState::Suspended) => {}
            Some(other) => {
                return self.not_applicable(request, Some(other), "environment cannot be branched");
            }
            None => return self.unknown_environment(request),
        }
        match self.runtime.branch_environment(context, agent, lazy) {
            Ok(child_environment_id) => {
                let actual = self.runtime.state(&child_environment_id);
                let mut result = self.success_for_environment(
                    request,
                    &child_environment_id,
                    actual,
                    can_accept(actual),
                );
                result.resources = vec![ResourceNote {
                    content: Content::Process,
                    note: format!("environment {child_environment_id} created"),
                }];
                result
            }
            Err(error) => self.backend_error(request, environment_id, error),
        }
    }

    fn execute_suspend(
        &self,
        environment_id: &str,
        request: &OperationRequest,
        state: Option<EnvironmentState>,
        context: &BackendContext,
    ) -> OperationResult {
        if state != Some(EnvironmentState::Available) {
            return self.not_applicable(request, state, "environment cannot be suspended");
        }
        match self.runtime.suspend(context) {
            Ok(()) => {
                let mut result = self.success(request, self.runtime.state(environment_id), true);
                result.follow_up = vec![FollowUp::Resume];
                result
            }
            Err(error) => self.backend_error(request, environment_id, error),
        }
    }

    fn execute_resume(
        &self,
        environment_id: &str,
        request: &OperationRequest,
        state: Option<EnvironmentState>,
        context: &BackendContext,
    ) -> OperationResult {
        if state != Some(EnvironmentState::Suspended) {
            return self.not_applicable(request, state, "environment cannot be resumed");
        }
        match self.runtime.resume(context) {
            Ok(()) => self.success(request, self.runtime.state(environment_id), true),
            Err(error) => self.backend_error(request, environment_id, error),
        }
    }

    fn execute_cleanup(
        &self,
        environment_id: &str,
        request: &OperationRequest,
        context: &BackendContext,
    ) -> OperationResult {
        match self.runtime.cleanup_environment(context) {
            // Cleanup may remove the backend record. Its receipt suffices to confirm release.
            Ok(()) => self.success(request, Some(EnvironmentState::Cleaned), false),
            Err(error) => self.backend_error(request, environment_id, error),
        }
    }

    fn execute_tool_context(
        &self,
        environment_id: &str,
        request: &OperationRequest,
        state: Option<EnvironmentState>,
        context: &BackendContext,
        tool_name: &str,
        cancel: &CancelHandle,
    ) -> OperationResult {
        if !self.tool_declared(tool_name) {
            return self.unsupported(
                request,
                state,
                format!("runtime does not declare tool {tool_name}"),
            );
        }
        match self
            .runtime
            .execute(
                context,
                BackendAction::ToolContext { name: tool_name },
                cancel,
            )
            .and_then(BackendActionResult::into_tool)
        {
            Ok(execution) => self.execution_result(request, environment_id, execution),
            Err(error) => self.backend_error(request, environment_id, error),
        }
    }

    pub(super) fn tool_declared(&self, tool_name: &str) -> bool {
        self.runtime
            .capabilities()
            .tools
            .iter()
            .any(|tool| tool.name == tool_name)
    }

    pub(super) fn success(
        &self,
        request: &OperationRequest,
        state: Option<EnvironmentState>,
        can_accept_operations: bool,
    ) -> OperationResult {
        let status = if state == Some(EnvironmentState::PartiallyAvailable) {
            ResultStatus::PartiallyCompleted
        } else {
            ResultStatus::Completed
        };
        let can_accept_operations =
            can_accept_operations && state != Some(EnvironmentState::PartiallyAvailable);
        let mut result = make_result(request, status, state, can_accept_operations);
        if status == ResultStatus::PartiallyCompleted {
            result.reason = Some(
                "environment is partially available; not all Backends are consistently available"
                    .to_string(),
            );
        }
        result.backend_states = self.runtime.backend_states(&request.environment_id);
        result.execution_access = self
            .commands
            .as_ref()
            .map(|commands| commands.access(&request.environment_id));
        result
    }

    pub(super) fn success_for_environment(
        &self,
        request: &OperationRequest,
        environment_id: &str,
        state: Option<EnvironmentState>,
        can_accept_operations: bool,
    ) -> OperationResult {
        let mut result = self.success(request, state, can_accept_operations);
        result.environment_id = environment_id.to_string();
        result.backend_states = self.runtime.backend_states(environment_id);
        result.execution_access = self
            .commands
            .as_ref()
            .map(|commands| commands.access(environment_id));
        if state.is_none() {
            result.status = ResultStatus::Failed;
            result.can_accept_operations = false;
            result.reason = Some(
                "Runtime creation returned an identity without a registered Environment".into(),
            );
        }
        result
    }

    pub(super) fn execution_result(
        &self,
        request: &OperationRequest,
        environment_id: &str,
        execution: BackendExecution,
    ) -> OperationResult {
        let state = self.runtime.state(environment_id);
        let mut result = self.success(request, state, can_accept(state));
        result.output = execution.single_output();
        result.outputs = execution.outputs;
        if result.output.is_none() {
            result.status = ResultStatus::PartiallyCompleted;
            result.reason = Some(
                "multiple or missing Backend outputs; configure an explicit output_backend"
                    .to_string(),
            );
        }
        result
    }

    pub(super) fn backend_error(
        &self,
        request: &OperationRequest,
        environment_id: &str,
        error: BackendError,
    ) -> OperationResult {
        let environment_id = error
            .created_environment_id
            .as_deref()
            .unwrap_or(environment_id);
        let state = self.runtime.state(environment_id);
        let status = if error.is_partial() {
            ResultStatus::PartiallyCompleted
        } else {
            ResultStatus::Failed
        };
        let mut result = make_result(request, status, state, can_accept(state));
        result.environment_id = environment_id.to_string();
        result.reason = Some(error.to_string());
        result.backend_states = self.runtime.backend_states(environment_id);
        let error = error.into_inner();
        result.outputs = error.outputs;
        result
            .resources
            .extend(error.completed.into_iter().map(|backend_id| ResourceNote {
                content: Content::Resource,
                note: format!("Backend {backend_id} completed"),
            }));
        result
            .remaining
            .extend(error.remaining.into_iter().map(|backend_id| ResourceNote {
                content: Content::Resource,
                note: format!("Backend {backend_id} was not completed"),
            }));
        result.remaining.extend(
            error
                .cleanup_failures
                .into_iter()
                .map(|failure| ResourceNote {
                    content: Content::Resource,
                    note: format!("cleanup incomplete: {failure}"),
                }),
        );
        result
    }

    pub(super) fn reasoned_failure(
        &self,
        request: &OperationRequest,
        state: Option<EnvironmentState>,
        reason: impl Into<String>,
    ) -> OperationResult {
        let mut result = make_result(request, ResultStatus::Failed, state, can_accept(state));
        result.reason = Some(reason.into());
        result.backend_states = self.runtime.backend_states(&request.environment_id);
        result
    }

    pub(super) fn not_applicable(
        &self,
        request: &OperationRequest,
        state: Option<EnvironmentState>,
        reason: &str,
    ) -> OperationResult {
        let mut result = make_result(request, ResultStatus::NotApplicable, state, false);
        result.reason = Some(reason.to_string());
        result.backend_states = self.runtime.backend_states(&request.environment_id);
        result
    }

    pub(super) fn unsupported(
        &self,
        request: &OperationRequest,
        state: Option<EnvironmentState>,
        reason: String,
    ) -> OperationResult {
        let mut result = make_result(request, ResultStatus::Unsupported, state, false);
        result.reason = Some(reason);
        result.backend_states = self.runtime.backend_states(&request.environment_id);
        result
    }

    pub(super) fn unknown_environment(&self, request: &OperationRequest) -> OperationResult {
        let mut result = make_result(request, ResultStatus::Failed, None, false);
        result.reason = Some("unknown environment".to_string());
        result.backend_states = self.runtime.backend_states(&request.environment_id);
        result
    }
}
