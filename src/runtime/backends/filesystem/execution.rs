use super::*;
use crate::protocol::contract::AgentLaunch;
use crate::runtime::backends::filesystem::process::FreezeMechanism;
use serde_json::Value;
use std::io::{BufRead, Write};
use std::os::fd::AsRawFd;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::JoinHandle;

type HolderResult = Result<(), BackendError>;

pub(super) struct HolderStart {
    ready: Mutex<Receiver<HolderResult>>,
    result: std::sync::OnceLock<HolderResult>,
    release: Option<Sender<()>>,
    worker: Option<JoinHandle<()>>,
}

impl HolderStart {
    pub(super) fn wait(&self) -> HolderResult {
        self.result.get_or_init(|| {
            self.ready.lock().map_err(error)?.recv()
                .map_err(|_| BackendError::new("holder startup worker exited without reporting readiness"))?
        }).clone()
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
        let context = context.clone();
        let (sender, ready) = mpsc::channel();
        let (release, finished) = mpsc::channel();
        let worker = std::thread::Builder::new().name("ascout-holder".into()).spawn(move || {
            let result = Self::launch_holder(&process, &context, &fragment);
            let running = result.is_ok();
            let _ = sender.send(result);
            // The spawning thread's exit triggers the holder's parent-death signal.
            if running {
                let _ = finished.recv();
            }
        }).map_err(error)?;
        starts.insert(id.clone(), Arc::new(HolderStart {
            ready: Mutex::new(ready),
            result: Default::default(),
            release: Some(release),
            worker: Some(worker),
        }));
        launches.insert(id.clone(), Self::holder_launch(launch));
        Ok(())
    }

    fn holder_launch(launch: &AgentLaunch) -> (AgentLaunch, Option<Arc<Mutex<action_writes::Watch>>>) {
        let watch = (launch.env.get("ASCOUT_ACTION_WRITES").map(String::as_str) == Some("1"))
            .then(|| Arc::new(Mutex::new(action_writes::Watch::new())));
        (launch.clone(), watch)
    }

    fn launch_holder(
        process: &crate::runtime::backends::filesystem::process::Processes,
        context: &BackendContext,
        fragment: &LaunchFragment,
    ) -> HolderResult {
        if let Err(mut failure) = process.launch_holder(context, fragment) {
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
            self.process.stop(id)?;
            self.holder_starts.lock().map_err(error)?.remove(id);
            let fragment = self.holder_fragment(context, launch)?;
            Self::launch_holder(&self.process, context, &fragment)?;
        }
        launches.insert(id.clone(), Self::holder_launch(launch));
        Ok(())
    }

    pub(super) fn drain_holder(&self, id: &str, cancel: bool) -> Result<(), BackendError> {
        self.wait_for_holder(id)?;
        if !self.process.is_running(id)? {
            return Ok(());
        }
        let directory = fs::File::open(self.config.state_directory.join("holder-sockets").join(id))
            .map_err(error)?;
        let mut socket = std::os::unix::net::UnixStream::connect(format!(
            "/proc/self/fd/{}/cmd.sock",
            directory.as_raw_fd()
        ))
        .map_err(error)?;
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
        let launch = self.launches.lock().map_err(error)?.get(id).map(|(launch, _)| launch.clone());
        if launch.is_some() {
            if self.state(id) != Some(EnvironmentState::Available) {
                return Err(BackendError::new(
                    "filesystem environment is not available for materialization",
                ));
            }
            self.drain_holder(id, false)?;
            self.process.stop(id)?;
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
            Self::launch_holder(&self.process, &context, &fragment)?;
            self.process.freeze(&old.id)
        };
        self.process.cleanup(&old.id).map_err(|mut failure| {
            failure.add_cleanup_failure("filesystem", "stop suspended namespace holder");
            failure
        })?;
        self.holder_starts.lock().map_err(error)?.remove(&old.id);
        if let Err(mut failure) = restart(next) {
            if let Err(restore) = self.process.cleanup(&old.id).and_then(|()| restart(old)) {
                failure.add_cleanup_failure("filesystem", format!("restore suspended namespace holder: {restore}"));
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
        let id = &context.environment_id;
        let watcher = if matches!(operation, "exec" | "write_file" | "replace_text") {
            self.launches.lock().map_err(error)?.get(id).and_then(|(_, watch)| watch.clone())
        } else {
            None
        };
        let (workspace, host, watch_scope) = {
            let state = self.lock()?;
            let environment = state.environments.get(id).ok_or_else(|| BackendError::new("unknown filesystem environment"))?;
            let workspace = environment.workspace_root.clone();
            let host = workspace.as_deref().and_then(|workspace| {
                let mount = environment.mount_for_path(workspace)?;
                let relative = workspace.strip_prefix(&mount.target).ok()?;
                mount.base.as_ref().map(|base| base.join(relative))
            });
            let watch_scope = watcher.as_ref().and_then(|_| {
                let workspace = workspace.as_deref()?;
                let mount = environment.mount_for_path(workspace)?;
                let prefix = workspace.strip_prefix(&mount.target).ok()?;
                Some((mount.upper.clone(), prefix.to_owned()))
            });
            (workspace, host, watch_scope)
        };
        let directory = fs::File::open(self.config.state_directory.join("holder-sockets").join(id)).map_err(error)?;
        let mut socket = std::os::unix::net::UnixStream::connect(format!(
            "/proc/self/fd/{}/cmd.sock",
            directory.as_raw_fd()
        ))
        .map_err(|e| BackendError::new(e.to_string()))?;
        let mut request = arguments.meta.clone();
        {
            if let (Some(host), Some(target)) = (
                host.as_deref(),
                workspace.as_deref(),
            ) {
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
        if let Some(watcher) = &watcher {
            watcher.lock().map_err(error)?.begin(watch_scope);
        }
        let mut result = (|| {
            crate::runtime::execution_wire::Message {
                meta: request,
                body: arguments.body.clone(),
            }
            .write(&mut socket)
            .map_err(io_error)?;
            socket
                .set_read_timeout(Some(std::time::Duration::from_millis(50)))
                .map_err(io_error)?;
            crate::runtime::execution_wire::operation_result(&socket, &socket, cancel)
        })();
        if let Some(watcher) = watcher {
            let writes = watcher.lock().map_err(error)?.finish();
            if let Ok(message) = &mut result {
                message.meta["action_writes"] = serde_json::json!(writes);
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
