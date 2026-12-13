use super::*;
use crate::protocol::contract::AgentLaunch;
use crate::runtime::backends::filesystem::process::FreezeMechanism;
use serde_json::Value;
use std::io::{BufRead, Write};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::JoinHandle;

type HolderResult = Result<(), BackendError>;

pub(super) enum HolderRotation {
    NotRunning,
    Busy,
    Stopped(AgentLaunch),
}

pub(super) fn holder_is_idle(pid: u32) -> bool {
    fs::read_dir(format!("/proc/{pid}/task")).is_ok_and(|tasks| {
        tasks.into_iter().all(|task| {
            task.is_ok_and(|task| {
                fs::read_to_string(task.path().join("children"))
                    .is_ok_and(|children| children.trim().is_empty())
            })
        })
    })
}

pub(super) struct HolderStart {
    ready: Mutex<Receiver<HolderResult>>,
    result: std::sync::OnceLock<HolderResult>,
    release: Option<Sender<()>>,
    worker: Option<JoinHandle<()>>,
}

impl HolderStart {
    pub(super) fn wait(&self) -> HolderResult {
        self.result
            .get_or_init(|| {
                self.ready.lock().map_err(error)?.recv().map_err(|_| {
                    BackendError::new("holder startup worker exited without reporting readiness")
                })?
            })
            .clone()
    }
}

impl Drop for HolderStart {
    fn drop(&mut self) {
        self.release.take();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl FilesystemBackend {
    pub(super) fn wait_for_holder(&self, id: &str) -> HolderResult {
        let start = self.holder_starts.lock().map_err(error)?.get(id).cloned();
        start.map_or(Ok(()), |start| start.wait())
    }

    pub(super) fn start_child_holder(
        &self,
        context: &BackendContext,
        launch: &AgentLaunch,
    ) -> HolderResult {
        let id = &context.environment_id;
        let mut launches = self.launches.lock().map_err(error)?;
        let mut starts = self.holder_starts.lock().map_err(error)?;
        if starts.contains_key(id) || self.process.is_running(id)? {
            return Ok(());
        }
        let fragment = self.holder_fragment(context, launch)?;
        let process = Arc::clone(&self.process);
        let policies = Arc::clone(&self.intercept_policies);
        let context = context.clone();
        let (sender, ready) = mpsc::channel();
        let (release, finished) = mpsc::channel();
        let worker = std::thread::Builder::new()
            .name("ascout-holder".into())
            .spawn(move || {
                let result = Self::launch_holder(&process, &policies, &context, &fragment);
                let running = result.is_ok();
                let _ = sender.send(result);
                // The spawning thread's exit triggers the holder's parent-death signal.
                if running {
                    let _ = finished.recv();
                }
            })
            .map_err(error)?;
        starts.insert(
            id.clone(),
            Arc::new(HolderStart {
                ready: Mutex::new(ready),
                result: Default::default(),
                release: Some(release),
                worker: Some(worker),
            }),
        );
        launches.insert(id.clone(), Self::holder_launch(launch));
        Ok(())
    }

    fn holder_launch(
        launch: &AgentLaunch,
    ) -> (AgentLaunch, Option<Arc<Mutex<action_writes::Watch>>>) {
        let watch = (launch.env.get("ASCOUT_ACTION_WRITES").map(String::as_str) == Some("1"))
            .then(|| Arc::new(Mutex::new(action_writes::Watch::new())));
        (launch.clone(), watch)
    }

    fn launch_holder(
        process: &crate::runtime::backends::filesystem::process::Processes,
        policies: &Mutex<HashMap<String, (u64, crate::protocol::contract::DomainEffectRules)>>,
        context: &BackendContext,
        fragment: &LaunchFragment,
    ) -> HolderResult {
        let result = process.launch_holder(context, fragment).and_then(|()| {
            let policies = policies.lock().map_err(error)?;
            let (epoch, rules) = policies
                .get(&context.environment_id)
                .cloned()
                .unwrap_or_default();
            process.bind_network(&context.environment_id, epoch, &rules)?;
            if process
                .intercept
                .as_ref()
                .is_some_and(intercept::Instance::enabled)
                || epoch != 0
            {
                let id = &context.environment_id;
                let policy =
                    intercept::rules::CompiledPolicy::compile(&rules, process.mount_ids(id)?)
                        .map_err(error)?;
                process.publish_policy(id, epoch, &policy)?;
                process.send_policy(id, epoch, &policy)?;
            }
            Ok(())
        });
        if let Err(mut failure) = result {
            if let Err(cleanup) = process.cleanup(&context.environment_id) {
                failure.add_cleanup_failure("filesystem", format!("stop failed holder: {cleanup}"));
            }
            return Err(failure);
        }
        Ok(())
    }
    pub(super) fn start_holder(
        &self,
        context: &BackendContext,
        launch: &AgentLaunch,
    ) -> Result<(), BackendError> {
        let id = &context.environment_id;
        let mut launches = self.launches.lock().map_err(error)?;
        let _ = self.wait_for_holder(id);
        if !self.process.is_running(id)? {
            self.process.cleanup(id)?;
            self.holder_starts.lock().map_err(error)?.remove(id);
            let fragment = self.holder_fragment(context, launch)?;
            Self::launch_holder(&self.process, &self.intercept_policies, context, &fragment)?;
        }
        launches.insert(id.clone(), Self::holder_launch(launch));
        Ok(())
    }

    pub(super) fn drain_holder(&self, id: &str, cancel: bool) -> Result<(), BackendError> {
        self.wait_for_holder(id)?;
        if !self.process.is_running(id)? {
            return Ok(());
        }
        let mut socket = self.process.request(id)?;
        let request = if cancel {
            "{\"op\":\"drain\",\"cancel\":true}\n"
        } else {
            "{\"op\":\"drain\"}\n"
        };
        socket.write_all(request.as_bytes()).map_err(error)?;
        let mut reply = String::new();
        std::io::BufReader::new(socket)
            .read_line(&mut reply)
            .map_err(error)?;
        let reply: Value = serde_json::from_str(&reply).map_err(error)?;
        if reply["exit_code"] != 0 {
            return Err(BackendError::new(format!(
                "holder writers did not drain: {reply}"
            )));
        }
        Ok(())
    }

    pub(super) fn materialize_with_execution(
        &self,
        context: &BackendContext,
    ) -> Result<FilesystemResult, BackendError> {
        let id = &context.environment_id;
        self.wait_for_holder(id)?;
        let launch = self
            .launches
            .lock()
            .map_err(error)?
            .get(id)
            .map(|(launch, _)| launch.clone());
        if launch.is_some() {
            if self.state(id) != Some(EnvironmentState::Available) {
                return Err(BackendError::new(
                    "filesystem environment is not available for materialization",
                ));
            }
            self.drain_holder(id, false)?;
            self.process.cleanup(id)?;
        }
        let result = self.materialize_authority(id);
        match (
            result,
            launch.map_or(Ok(()), |launch| self.start_holder(context, &launch)),
        ) {
            (Err(mut original), Err(restart)) => {
                original.add_cleanup_failure(
                    "filesystem",
                    format!("restart namespace holder: {restart}"),
                );
                Err(original)
            }
            (Err(error), _) | (Ok(_), Err(error)) => Err(error),
            (Ok(result), Ok(())) => Ok(result),
        }
    }


    pub(super) fn prepare_holder_for_rotation(
        &self,
        id: &str,
    ) -> Result<HolderRotation, BackendError> {
        self.wait_for_holder(id)?;
        if !self.process.is_running(id)? {
            return Ok(HolderRotation::NotRunning);
        }
        let Some(handle) = self.process.process_handle(id) else {
            return Ok(HolderRotation::Busy);
        };
        if !holder_is_idle(handle.inner_pid) {
            return Ok(HolderRotation::Busy);
        }
        let Some(launch) = self
            .launches
            .lock()
            .map_err(error)?
            .get(id)
            .map(|(launch, _)| launch.clone())
        else {
            return Ok(HolderRotation::Busy);
        };
        self.process.cleanup(id)?;
        self.holder_starts.lock().map_err(error)?.remove(id);
        Ok(HolderRotation::Stopped(launch))
    }

    pub(super) fn restart_holder_after_rotation(
        &self,
        environment: &Environment,
        launch: &AgentLaunch,
    ) -> Result<(), BackendError> {
        let context = BackendContext::new(&environment.id);
        let fragment = self.fragment_for_environment(environment, launch, true)?;
        Self::launch_holder(&self.process, &self.intercept_policies, &context, &fragment)?;
        if environment.state == EnvironmentState::Suspended {
            self.process.freeze(&environment.id)?;
        }
        Ok(())
    }

    pub(super) fn replace_suspended_holder(
        &self,
        old: &Environment,
        next: &Environment,
        launch: &AgentLaunch,
    ) -> Result<(), BackendError> {
        let context = BackendContext::new(&old.id);
        // Restart only after the replacement upper has been staged. Each
        // holder launch resets its work directories after the prior mount exits.
        let restart = |environment: &Environment| {
            let fragment = self.fragment_for_environment(environment, launch, true)?;
            Self::launch_holder(&self.process, &self.intercept_policies, &context, &fragment)?;
            self.process.freeze(&old.id)
        };
        self.process.cleanup(&old.id).map_err(|mut failure| {
            failure.add_cleanup_failure("filesystem", "stop suspended namespace holder");
            failure
        })?;
        self.holder_starts.lock().map_err(error)?.remove(&old.id);
        if let Err(mut failure) = restart(next) {
            if let Err(restore) = self.process.cleanup(&old.id).and_then(|()| restart(old)) {
                failure.add_cleanup_failure(
                    "filesystem",
                    format!("restore suspended namespace holder: {restore}"),
                );
            }
            return Err(failure);
        }
        Ok(())
    }

    pub(super) fn transition_execution(
        &self,
        id: &str,
        paused: bool,
        transition: impl FnOnce() -> Result<(), BackendError>,
    ) -> Result<(), BackendError> {
        self.wait_for_holder(id)?;
        if !self.process.is_running(id)? {
            return transition();
        }
        if paused {
            self.process.freeze(id)?;
        } else {
            self.process.thaw(id)?;
            let synchronize = (|| -> HolderResult {
                let policies = self.intercept_policies.lock().map_err(error)?;
                if let Some((epoch, rules)) = policies.get(id) {
                    self.process.bind_policy(id, *epoch, rules)?;
                }
                Ok(())
            })();
            if let Err(mut failure) = synchronize {
                if let Err(rollback) = self.process.freeze(id) {
                    failure.add_cleanup_failure(
                        "filesystem",
                        format!("refreeze after rule synchronization: {rollback}"),
                    );
                }
                return Err(failure);
            }
        }
        if let Err(mut error) = transition() {
            let rollback = if paused {
                self.process.thaw(id)
            } else {
                self.process.freeze(id)
            };
            if let Err(failure) = rollback {
                error.add_cleanup_failure(
                    "filesystem",
                    format!("restore execution state: {failure}"),
                );
            }
            return Err(error);
        }
        Ok(())
    }

    pub(super) fn execute_environment_operation(
        &self,
        context: &BackendContext,
        operation: &str,
        arguments: &crate::runtime::execution_wire::Message,
        cancel: &CancelHandle,
    ) -> Result<crate::runtime::execution_wire::Message, BackendError> {
        if !matches!(
            operation,
            "exec"
                | "read_file"
                | "list_directory"
                | "stat_path"
                | "resolve_path"
                | "write_file"
                | "replace_text"
                | "delete_file"
                | "move_file"
        ) {
            return Err(BackendError::new("unsupported filesystem operation"));
        }
        let id = &context.environment_id;
        let bpf = self
            .process
            .intercept
            .as_ref()
            .filter(|instance| operation == "exec" && instance.enabled());
        let launch = self.launches.lock().map_err(error)?;
        let record = launch.get(id).is_some_and(|(launch, _)| {
            launch
                .env
                .get("ASCOUT_ACTION_WRITES")
                .is_some_and(|value| value == "1")
        });
        let record_reads = launch.get(id).is_some_and(|(launch, _)| {
            launch
                .env
                .get("ASCOUT_ACTION_READS")
                .is_some_and(|value| value == "1")
        });
        let watcher = if bpf.is_none() && operation == "exec" {
            launch.get(id).and_then(|(_, watch)| watch.clone())
        } else {
            None
        };
        drop(launch);
        let (workspace, host, watch_scope) = {
            let state = self.lock()?;
            let environment = state
                .environments
                .get(id)
                .ok_or_else(|| BackendError::new("unknown filesystem environment"))?;
            let workspace = environment.workspace_root.clone();
            let host = workspace.as_deref().and_then(|workspace| {
                let mount = environment.mount_for_path(workspace)?;
                let relative = workspace.strip_prefix(&mount.target).ok()?;
                mount.base.as_ref().map(|base| base.join(relative))
            });
            let watch_scope = if watcher.is_some() {
                environment
                    .selected_mounts(&environment.scopes)?
                    .into_iter()
                    .map(|mount| (mount.upper, mount.target))
                    .collect()
            } else {
                Vec::new()
            };
            (workspace, host, watch_scope)
        };
        let mut socket = self.process.request(id)?;
        let mut request = arguments.meta.clone();
        {
            if let (Some(host), Some(target)) = (host.as_deref(), workspace.as_deref()) {
                for field in ["path", "source", "cwd"] {
                    if let Some(path) = request[field].as_str() {
                        if let Ok(relative) = std::path::Path::new(path).strip_prefix(host) {
                            request[field] = Value::String(
                                std::path::Path::new(target)
                                    .join(relative)
                                    .display()
                                    .to_string(),
                            );
                        }
                    }
                }
            }
        }
        request["op"] = Value::String(operation.into());
        request["bound_cwd"] = serde_json::json!(workspace);
        if operation == "exec" && request["cwd"].is_null() {
            request["cwd"] = request["bound_cwd"].clone();
        }
        let io_error = |error: std::io::Error| BackendError::new(error.to_string());
        socket
            .set_write_timeout(Some(std::time::Duration::from_secs(30)))
            .map_err(io_error)?;
        // Admission metadata is generated by the runtime, never by tool arguments.
        let fields = request
            .as_object_mut()
            .ok_or_else(|| BackendError::new("invalid operation arguments"))?;
        fields.remove("_command_admission");
        fields.remove("_fs_intercept");
        fields.remove("_fork_trigger");
        let fork_trigger: Option<crate::protocol::contract::ForkTrigger> = fields
            .remove("fork_trigger")
            .and_then(|v| serde_json::from_value(v).ok());
        fields.insert("_record_writes".into(), Value::Bool(record));
        fields.insert("_record_reads".into(), Value::Bool(record_reads));
        let deadline = request["timeout"]
            .as_f64()
            .and_then(|seconds| std::time::Duration::try_from_secs_f64(seconds).ok())
            .filter(|timeout| !timeout.is_zero())
            .and_then(|timeout| std::time::Instant::now().checked_add(timeout));
        let cmd_id = self.next_token.fetch_add(1, Ordering::Relaxed);
        let mut command_groups = if operation == "exec" {
            self.process.command_cgroup(id, cmd_id)?
        } else {
            None
        };
        let active_fork_trigger = if operation == "exec"
            && self.process.freeze_mechanism() != FreezeMechanism::None
        {
            fork_trigger
        } else {
            None
        };
        if command_groups.is_some() || active_fork_trigger.is_some() {
            request["_command_admission"] = Value::Bool(true);
        }
        if active_fork_trigger.is_some() {
            request["_fork_trigger"] = Value::Bool(true);
        }
        if let Some(watcher) = &watcher {
            watcher.lock().map_err(error)?.begin(watch_scope);
        }
        let command_path = command_groups.as_ref().map(|(path, _)| path.clone());
        if bpf.is_some() {
            if command_groups.is_none() {
                return Err(BackendError::new("filesystem command cgroup unavailable"));
            }
            request["_fs_intercept"] = Value::Bool(true);
        }
        let mut command = None;
        let mut net_command = None;
        let network = self.process.network.get().filter(|_| operation == "exec");
        if network.is_some() && command_path.is_none() {
            return Err(BackendError::new("network command cgroup unavailable"));
        }
        let mut buffered = Vec::new();
        let mut result = (|| {
            crate::runtime::execution_wire::Message {
                meta: request,
                body: arguments.body.clone(),
            }
            .write(&mut socket)
            .map_err(io_error)?;
            let mut admitted_gate = None;
            let mut listener_fd = None;
            if command_path.is_some() || active_fork_trigger.is_some() {
                let (lfd, gate) = crate::runtime::process::ProcessCgroupManager::admit_with_listener(
                    &socket,
                    command_path.as_deref(),
                    cancel,
                    active_fork_trigger.is_some(),
                    || {
                        if let Some(path) = &command_path {
                            if let Some(network) = network {
                                net_command = Some(network.register(id, path, cmd_id, context.execution_identity.clone())?);
                            }
                            if let Some(instance) = bpf {
                                let (_, bg) = command_groups.as_ref().unwrap();
                                let record_reads_mode = if !record_reads {
                                    0
                                } else if self.config.action_reads_no_dedup {
                                    2
                                } else {
                                    1
                                };
                                command = Some(instance.command(
                                    id,
                                    context.execution_identity.clone(),
                                    cmd_id,
                                    path.clone(),
                                    bg.clone(),
                                    record,
                                    record_reads_mode,
                                    cancel.clone(),
                                    deadline,
                                )?);
                                command_groups = None;
                            }
                        }
                        Ok(())
                    },
                )?;
                listener_fd = lfd;
                admitted_gate = Some(gate);
            }
            std::thread::scope(|scope| {
                let listener = if let (Some(lfd), Some(trigger)) = (listener_fd, active_fork_trigger) {
                    let command_ref = command.as_ref();
                    let watcher_ref = watcher.as_ref();
                    let env_id = id.as_str();
                    let exec_identity = context
                        .execution_identity
                        .clone()
                        .map(|mut id| {
                            if let Some(tool_call_id) = &context.tool_call_id {
                                id.action_id = tool_call_id.clone();
                            }
                            id
                        })
                        .or_else(|| {
                            context.tool_call_id.clone().map(|action_id| {
                                crate::protocol::contract::ExecutionIdentity {
                                    branch_id: String::new(),
                                    action_id,
                                }
                            })
                        });
                    Some(
                        crate::runtime::process::seccomp_notify::ScopedExecNotifyListener::spawn(
                            scope,
                            lfd,
                            trigger,
                            move |_, _| {
                                use crate::runtime::process::seccomp_notify::TriggerBarrierOutcome;
                                // Exact 5-step quiesced lazy-fork barrier:
                                // 1. Freeze cgroup with 70ms fail-open timeout.
                                if self
                                    .process
                                    .freeze_with_timeout(env_id, std::time::Duration::from_millis(70))
                                    .is_err()
                                {
                                    return TriggerBarrierOutcome::AbortedFailOpen;
                                }
                                // 2. Rotate write epoch while frozen=1.
                                if let Some(cmd) = command_ref {
                                    let _ = cmd.rotate_write_epoch();
                                }
                                if let Some(w) = watcher_ref {
                                    if let Ok(mut guard) = w.lock() {
                                        guard.rotate_write_epoch();
                                    }
                                }
                                // 3. Fork quiescent OverlayFS snapshot S_snap.
                                let token = self.next_token.fetch_add(1, Ordering::Relaxed);
                                let forked_env_id = format!("{env_id}-lazy-{token}");
                                let scopes = self
                                    .lock()
                                    .ok()
                                    .and_then(|s| s.environments.get(env_id).map(|e| e.scopes.clone()))
                                    .unwrap_or_default();
                                let forked = self.fork(env_id, &forked_env_id, &scopes).is_ok();
                                // 4. Thaw environment (kernel restarts execve via -ERESTARTSYS -> notif #2).
                                let _ = self.process.thaw(env_id);
                                // 5. Emit ForkPointReached asynchronously (zero-leak discard if unroutable).
                                if forked {
                                    let emitted = if let (Some(identity), Ok(guard)) =
                                        (exec_identity.clone(), self.fork_point_sink.lock())
                                    {
                                        if let Some(sink) = guard.as_ref() {
                                            sink(
                                                env_id.to_owned(),
                                                crate::protocol::contract::EventPayload::ForkPointReached {
                                                    identity,
                                                    forked_env_id: forked_env_id.clone(),
                                                },
                                            );
                                            true
                                        } else {
                                            false
                                        }
                                    } else {
                                        false
                                    };
                                    if !emitted {
                                        let _ = self.discard(&forked_env_id, &scopes);
                                    }
                                }
                                TriggerBarrierOutcome::Forked
                            },
                        )
                        .map_err(io_error)?,
                    )
                } else {
                    None
                };
                if let Some(gate) = admitted_gate {
                    gate.release()?;
                }
                socket
                    .set_read_timeout(Some(std::time::Duration::from_millis(50)))
                    .map_err(io_error)?;
                let op_result = if command.is_some() || network.is_some() {
                    crate::runtime::execution_wire::operation_result_with_output(
                        &socket,
                        &socket,
                        cancel,
                        |event| {
                            buffered.push(event);
                            Ok(())
                        },
                    )
                } else {
                    crate::runtime::execution_wire::operation_result(&socket, &socket, cancel)
                };
                // Red line: on cancel/error, kill command cgroup FIRST so any racing NOTIF_RECV returns ENOENT.
                if let Some(listener) = listener {
                    if op_result.is_err() || cancel.is_cancelled() {
                        if let Some(path) = &command_path {
                            let _ = crate::runtime::process::cgroup::kill(path);
                        }
                    }
                    listener.stop();
                }
                op_result
            })
        })();
        let finalize = |rejected| {
            if let Some(command) = command {
                result = command.finish(result, cancel, rejected);
            }
            if let Some((path, background)) = command_groups {
                use crate::runtime::process::cgroup;
                let cleanup = if result.is_ok() && !rejected && !cancel.is_cancelled() {
                    cgroup::move_residuals(
                        &path, &background,
                        std::time::Instant::now() + std::time::Duration::from_secs(2),
                    ).and_then(|()| fs::remove_dir(&path))
                } else {
                    cgroup::remove_tree(&path)
                };
                if let Err(failure) = cleanup {
                    result = Err(BackendError::new(format!("command cgroup {}: {failure}", path.display())));
                }
            }
            result
        };
        let mut result = if let (Some(network), Some(group)) = (network, net_command) {
            Ok(network.finish(group, |rejected| {
                let result = finalize(rejected);
                let available = result.as_ref().is_ok_and(|message| message.meta.get("policy_deny").is_none());
                let message = result.unwrap_or_else(|failure| {
                    serde_json::json!({"error":failure.to_string(), "error_category":failure.error_category,
                        "cancelled":failure.cancelled}).into()
                });
                (message, available)
            }))
        } else {
            finalize(false)
        };
        if result.as_ref().is_ok_and(|message| message.meta.get("policy_deny").is_none_or(|deny| deny["domain"] == "net_access")) {
            for event in buffered {
                cancel.output_message(event)?;
            }
        }
        if let Ok(message) = &mut result
            && let Some(epoch) = message
                .meta
                .as_object_mut()
                .and_then(|fields| fields.remove("_first_write_epoch"))
                .and_then(|epoch| epoch.as_u64())
            && let Some(instance) = &self.process.intercept
        {
            instance.report_first_write(FirstWriteSignal {
                environment_id: id.clone(),
                identity: context.execution_identity.clone(),
                cmd_id,
                rule_epoch: epoch,
                path: None,
            });
        }
        if let Some(watcher) = watcher {
            let (writes, post_fork) = watcher.lock().map_err(error)?.finish_epochs();
            if let Ok(message) = &mut result {
                message.meta["action_writes"] = serde_json::json!(writes);
                if let Some(post) = post_fork {
                    message.meta["action_writes_post_fork"] = serde_json::json!(post);
                }
            }
        }
        if bpf.is_none() && operation == "exec" && record_reads {
            if let Ok(message) = &mut result {
                message.meta["action_reads"] = serde_json::json!({"paths": [], "truncated": true});
            }
        }
        result
    }
    pub(super) fn with_quiesced_writers(
        &self,
        target: &str,
        apply: impl FnOnce() -> Result<FilesystemResult, BackendError>,
    ) -> Result<FilesystemResult, BackendError> {
        let Some(environment) = ({
            let state = self.environment()?;
            Self::resolve_environment(&state, target).ok()
        }) else {
            return apply();
        };
        let id = &environment.id;
        self.wait_for_holder(id)?;
        let running = self.process.is_running(id)?;
        let paused = running && environment.state == EnvironmentState::Suspended;
        let frozen = running && !paused && self.process.freeze_mechanism() != FreezeMechanism::None;
        if frozen {
            self.process.freeze(id)?;
        }
        let result = apply();
        let thaw = if frozen {
            self.process.thaw(id).err()
        } else {
            None
        };
        match result {
            Ok(mut result) => {
                if (frozen || paused) && thaw.is_none() {
                    result.confirmation.writers_quiesced = true;
                }
                if let Some(error) = thaw {
                    let mut error = BackendError::new(format!(
                        "filesystem operation succeeded but process thaw failed: {error}"
                    ));
                    error.add_cleanup_failure("filesystem", "thaw after filesystem operation");
                    return Err(error);
                }
                Ok(result)
            }
            Err(mut error) => {
                if let Some(thaw) = thaw {
                    error.add_cleanup_failure("filesystem", format!("thaw: {thaw}"));
                }
                Err(error)
            }
        }
    }
}
