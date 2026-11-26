
use super::*;
use crate::runtime::backend::BackendExecution;

impl FilesystemBackend {
    fn transition_state(
        &self,
        id: &str,
        from: &[EnvironmentState],
        to: EnvironmentState,
    ) -> Result<(), BackendError> {
        let (candidate, previous) = {
            let state = self.environment()?;
            let environment = state
                .environments
                .get(id)
                .ok_or_else(|| BackendError::new("unknown filesystem environment"))?;
            if !from.contains(&environment.state) {
                return Err(BackendError::new(format!(
                    "filesystem environment cannot transition from {:?} to {:?}",
                    environment.state, to
                )));
            }
            let previous = environment.state;
            let mut candidate = environment.clone();
            candidate.state = to;
            (candidate, previous)
        };
        // Persist first. If a direct caller races, restore the old metadata.
        self.persist_environment(&candidate)?;
        let mut state = self.environment()?;
        let current = state
            .environments
            .get_mut(id)
            .ok_or_else(|| BackendError::new("unknown filesystem environment"))?;
        if current.state != previous {
            let rollback = current.clone();
            drop(state);
            let _ = self.persist_environment(&rollback);
            return Err(BackendError::new(
                "filesystem environment state changed during transition",
            ));
        }
        current.state = to;
        Ok(())
    }
}

impl Backend for FilesystemBackend {
    fn environment_operation(
        &self,
        context: &BackendContext,
        operation: &str,
        arguments: &crate::runtime::execution_wire::Message,
        cancel: &CancelHandle,
    ) -> Result<crate::runtime::execution_wire::Message, BackendError> {
        self.wait_for_holder(&context.environment_id)?;
        if self.state(&context.environment_id) != Some(EnvironmentState::Available)
            || !self.process.is_running(&context.environment_id)?
        {
            return Err(BackendError::new("filesystem execution is not available"));
        }
        self.execute_environment_operation(context, operation, arguments, cancel)
    }

    fn cancel_tool_writers(&self, context: &BackendContext) -> Result<(), BackendError> {
        self.drain_holder(&context.environment_id, true)
    }

    fn materialize(&self, context: &BackendContext) -> Result<FilesystemResult, BackendError> {
        self.materialize_with_execution(context, &mut || Ok(FilesystemResult::default()))
    }

    fn materialize_after(
        &self,
        context: &BackendContext,
        previous: &mut dyn FnMut() -> Result<FilesystemResult, BackendError>,
    ) -> Result<FilesystemResult, BackendError> {
        self.materialize_with_execution(context, previous)
    }

    fn stop_environment_execution(&self) -> Result<(), BackendError> {
        let _launches = self.launches.lock().map_err(error)?;
        let mut failure = BackendError::new("failed to stop filesystem execution");
        for id in self.environments() {
            let _ = self.wait_for_holder(&id);
            if let Err(error) = self.process.cleanup(&id) {
                failure.add_cleanup_failure(id, error.to_string());
            }
        }
        if failure.cleanup_failures.is_empty() {
            Ok(())
        } else {
            Err(failure)
        }
    }

    fn start_environment_execution(
        &self,
        context: &BackendContext,
        launch: &crate::protocol::contract::AgentLaunch,
    ) -> Result<(), BackendError> {
        if context.parent_environment_id.is_some() {
            self.start_child_holder(context, launch)
        } else {
            self.start_holder(context, launch)
        }
    }

    fn save_runtime(&self, path: &Path) -> Result<(), BackendError> {
        self.save_runtime_after(path, &mut || Ok(()))
    }

    fn save_runtime_after(
        &self,
        path: &Path,
        previous: &mut dyn FnMut() -> Result<(), BackendError>,
    ) -> Result<(), BackendError> {
        let _launches = self.launches.lock().map_err(error)?;
        for id in self.environments() {
            self.wait_for_holder(&id)?;
        }
        self.process.with_frozen(
            |id| self.state(id) != Some(EnvironmentState::Suspended),
            || {
                previous()?;
                self.save_recovery(path)
            },
        )
    }

    fn load_runtime(&self, path: &Path) -> Result<(), BackendError> {
        self.load_recovery(path)
    }

    fn backend_id(&self) -> &str {
        "filesystem"
    }

    fn capabilities(&self) -> RuntimeCapabilities {
        RuntimeCapabilities {
            backends: vec![self.backend_id().to_string()],
            branch_environment: self.usable,
            tools: Vec::new(),
            filesystem_fast_delete: Some(self.fast_delete),
            filesystem_fork_cost: Some(self.fork_cost.as_str().to_string()),
            filesystem_btrfs_incremental_diff: Some(self.btrfs_incremental_diff),
            filesystem_passthrough: Some(
                self.config
                    .passthrough_rw
                    .iter()
                    .map(|path| path.display().to_string())
                    .collect(),
            ),
            freeze_mechanism: Some(self.process.freeze_mechanism().as_str().into()),
            state_directory_overlaps_mount: Some(
                self.state_overlap_mounts()
                    .iter()
                    .map(|path| path.display().to_string())
                    .collect(),
            ),
        }
    }

    fn establish(&self, id: &str) -> Result<(), BackendError> {
        validate_component(id)?;
        if !self.usable {
            return Err(BackendError::new(
                "no usable filesystem data plane (bubblewrap overlay probe failed)",
            ));
        }
        let root = self.paths(id);
        let scopes = vec![PathScope::Workspace, PathScope::Tmp];
        {
            let state = self.environment()?;
            if state.environments.contains_key(id) {
                return Err(BackendError::new("filesystem environment already exists"));
            }
        }
        self.ensure_state_directory_outside_isolated_mounts(self.overlayable_mounts())?;
        fs::create_dir_all(&root).map_err(error)?;
        let mut mounts = BTreeMap::new();
        for target in self.overlayable_mounts() {
            if !target.is_dir() {
                continue;
            }
            let sandbox = self
                .config
                .sandbox_target(&target)
                .unwrap_or_else(|| target.clone());
            let key = sandbox.display().to_string();
            let layer_key = if self.uses_btrfs_storage() {
                format!("mounts/{}/volume", short_hash(&key))
            } else {
                format!("mounts/{}", short_hash(&key))
            };
            mounts.insert(
                key,
                MountUnit {
                    target: sandbox.clone(),
                    base: (sandbox != target).then_some(target),
                    saved_base: None,
                    upper: root.join(&layer_key).join("upper"),
                    work: root.join(&layer_key).join("work"),
                    lower: Vec::new(),
                    layer_key,
                    volume_is_subvolume: self.uses_btrfs_storage(),
                },
            );
        }
        let units: Vec<MountUnit> = mounts.values().cloned().collect();
        if self.uses_btrfs_storage() {
            for mount in &units {
                let volume = mount.volume()?;
                if let Some(parent) = volume.parent() {
                    fs::create_dir_all(parent).map_err(error)?;
                }
                if let Err(error) = self.btrfs_create(volume) {
                    let _ = remove_path(&self.config.btrfs_path, &root, true);
                    return Err(error);
                }
            }
        }
        if let Err(error) = Self::prepare_mount_dirs(&units) {
            let _ = remove_path(&self.config.btrfs_path, &root, self.uses_btrfs_storage());
            return Err(error);
        }
        let environment = Environment {
            id: id.to_string(),
            root,
            state: EnvironmentState::Available,
            snapshot_id: Self::snapshot_id_for_child(id),
            parent_snapshot_id: None,
            base_snapshot_id: None,
            scopes,
            mounts,
            marks: BTreeMap::new(),
            workspace_root: None,
        };
        {
            let mut state = self.environment()?;
            state
                .environments
                .insert(id.to_string(), environment.clone());
        }
        if let Err(error) = self.persist_environment(&environment) {
            let mut state = self.environment()?;
            state.environments.remove(id);
            drop(state);
            let _ = remove_path(
                &self.config.btrfs_path,
                &environment.root,
                self.uses_btrfs_storage(),
            );
            return Err(error);
        }
        Ok(())
    }

    fn branch(&self, parent: &str, child: &str) -> Result<(), BackendError> {
        let scopes = {
            let state = self.environment()?;
            Self::resolve_environment(&state, parent)?.scopes
        };
        let operation = Operation::FilesystemFork {
            parent_snapshot_id: parent.into(),
            child_snapshot_id: child.into(),
            path_scope: scopes.clone(),
        };
        self.with_filesystem_execution(&BackendContext::new(parent), &operation, |_| {
            self.fork(parent, child, &scopes)
        })
        .map(|_| ())
    }

    fn branch_with_context(
        &self,
        context: &BackendContext,
        parent: &str,
        child: &str,
    ) -> Result<(), BackendError> {
        self.branch(parent, child)?;
        let Some(workspace) = &context.workspace else { return Ok(()) };
        let workspace = self.config.sandbox_target(workspace).unwrap_or_else(|| workspace.clone());
        let mut environment = self.lock()?.environments[child].clone();
        let covering = environment.mounts.values()
            .filter(|mount| workspace.starts_with(&mount.target))
            .max_by_key(|mount| mount.target.components().count())
            .ok_or_else(|| BackendError::new("workspace is outside the isolated mounts"))?;
        if covering.target != workspace {
            let relative = workspace.strip_prefix(&covering.target).map_err(error)?;
            let base = covering.base.as_ref().unwrap_or(&covering.target).join(relative);
            let key = workspace.display().to_string();
            let layer_key = format!("workspace/{}", short_hash(&key));
            let mount = MountUnit {
                target: workspace.clone(), base: Some(base), saved_base: None,
                upper: environment.root.join(&layer_key).join("upper"),
                work: environment.root.join(&layer_key).join("work"),
                lower: Vec::new(), layer_key, volume_is_subvolume: false,
            };
            Self::prepare_mount_dirs(std::slice::from_ref(&mount))?;
            environment.mounts.insert(key, mount);
        }
        for mount in environment.mounts.values_mut().filter(|mount| mount.target.starts_with(&workspace)) {
            let source = mount.saved_base.as_ref().or(mount.base.as_ref()).unwrap_or(&mount.target);
            let saved = environment.root.join(&mount.layer_key).join("initial-base");
            clone_upper(source, &saved, self.reflink_available)?;
            mount.saved_base = Some(saved);
        }
        self.persist_environment(&environment)?;
        self.lock()?.environments.insert(child.into(), environment);
        Ok(())
    }

    fn operate(
        &self,
        id: &str,
        command: &[String],
        cancel: &CancelHandle,
    ) -> Result<crate::protocol::contract::CommandOutput, BackendError> {
        self.operate_with_context(&BackendContext::new(id), command, cancel)?
            .single_output().ok_or_else(|| BackendError::new("filesystem command produced no output"))
    }

    fn operate_with_context(
        &self,
        context: &BackendContext,
        command: &[String],
        cancel: &CancelHandle,
    ) -> Result<BackendExecution, BackendError> {
        let id = &context.environment_id;
        if cancel.is_cancelled() {
            return Err(BackendError::interrupted());
        }
        if !self.usable {
            return Err(BackendError::new(
                "no usable filesystem data plane (bubblewrap overlay probe failed)",
            ));
        }
        let environment = {
            let state = self.environment()?;
            state
                .environments
                .get(id)
                .cloned()
                .ok_or_else(|| BackendError::new("unknown filesystem environment"))?
        };
        if environment.state != EnvironmentState::Available {
            return Err(BackendError::new(format!(
                "filesystem environment is not available: {:?}",
                environment.state
            )));
        }
        let mut spec = MountSpec {
            chdir: Some(context.workspace.as_ref().map_or_else(|| PathBuf::from("/"), |workspace| {
                self.config.sandbox_target(workspace).unwrap_or_else(|| workspace.clone())
            })),
            json_status_fd: None,
            ..MountSpec::default()
        };
        spec.entries.push(MountEntry::RoBind {
            source: PathBuf::from("/"),
            target: PathBuf::from("/"),
        });
        spec.entries.push(MountEntry::Proc {
            target: PathBuf::from("/proc"),
        });
        spec.entries.push(MountEntry::Dev {
            target: PathBuf::from("/dev"),
        });
        let mut mounts: Vec<MountUnit> = environment.mounts.values().cloned().collect();
        mounts.sort_by_key(|mount| mount.target.components().count());
        for mount in &mounts {
            if !mount.target.is_dir() && mount.base.is_none() {
                continue;
            }
            ensure_overlay_disjoint(&mount.target, &mount.upper)?;
            fs::create_dir_all(&mount.upper).map_err(error)?;
            reset_dir(&mount.work)?;
            ensure_overlay_work(&mount.upper, &mount.work)?;
            let lowers = self.launch_lowers(mount);
            spec.entries.push(MountEntry::Overlay {
                lowers,
                upper: mount.upper.clone(),
                work: mount.work.clone(),
                target: mount.target.clone(),
            });
        }
        spec.entries.push(MountEntry::Tmpfs {
            target: self.config.state_directory.clone(),
        });
        spec.entries.push(MountEntry::RemountRo {
            target: self.config.state_directory.clone(),
        });
        let mut wrapped = Command::new(&self.config.bubblewrap_path);
        spec.apply(&mut wrapped);
        wrapped.arg("--").args(command);
        let output = wrapped.output().map_err(error)?;
        Ok(BackendExecution::single(self.backend_id(), crate::protocol::contract::CommandOutput {
            exit_code: output.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        }))
    }

    fn drain_acceptance(&self, source: &str) -> Result<(), BackendError> {
        self.drain_holder(source, false)?;
        if self.process.writer_active(source)? {
            return Err(BackendError::new(
                "source still has Runtime-managed writers",
            ));
        }
        Ok(())
    }

    fn accept_state(
        &self,
        target: &BackendContext,
        source: &str,
        full: bool,
        part: Option<&crate::protocol::contract::PartSelection>,
    ) -> Result<FilesystemResult, BackendError> {
        self.accept_environment_state(target, source, full, part)
    }

    fn promote(&self, id: &str) -> Result<(), BackendError> {
        let state = self.environment()?;
        let environment = state
            .environments
            .get(id)
            .ok_or_else(|| BackendError::new("unknown filesystem environment"))?;
        if environment.state != EnvironmentState::Available {
            return Err(BackendError::new(format!(
                "filesystem environment cannot be promoted from {:?}",
                environment.state
            )));
        }
        Ok(())
    }

    fn suspend(&self, id: &str) -> Result<(), BackendError> {
        self.suspend_after(&BackendContext::new(id), &mut || Ok(()))
    }

    fn suspend_after(
        &self,
        context: &BackendContext,
        previous: &mut dyn FnMut() -> Result<(), BackendError>,
    ) -> Result<(), BackendError> {
        self.transition_execution(&context.environment_id, true, || {
            previous()?;
            self.transition_state(
                &context.environment_id,
                &[EnvironmentState::Available],
                EnvironmentState::Suspended,
            )
        })
    }

    fn resume(&self, id: &str) -> Result<(), BackendError> {
        self.resume_after(&BackendContext::new(id), &mut || Ok(()))
    }

    fn resume_after(
        &self,
        context: &BackendContext,
        previous: &mut dyn FnMut() -> Result<(), BackendError>,
    ) -> Result<(), BackendError> {
        self.transition_execution(&context.environment_id, false, || {
            previous()?;
            self.transition_state(
                &context.environment_id,
                &[EnvironmentState::Suspended],
                EnvironmentState::Available,
            )
        })
    }

    fn terminate(&self, id: &str) -> Result<(), BackendError> {
        self.terminate_after(&BackendContext::new(id), &mut || Ok(()))
    }

    fn terminate_after(
        &self,
        context: &BackendContext,
        previous: &mut dyn FnMut() -> Result<(), BackendError>,
    ) -> Result<(), BackendError> {
        let id = &context.environment_id;
        let mut launches = self.launches.lock().map_err(error)?;
        let _ = self.wait_for_holder(id);
        let stopped = self.process.stop(id);
        let preceding = previous();
        if let Err(mut error) = stopped {
            if let Err(other) = preceding {
                error.add_cleanup_failure("inner", other.to_string());
            }
            return Err(error);
        }
        if self.state(id) != Some(EnvironmentState::Terminated) {
            self.transition_state(
                id,
                &[EnvironmentState::Available, EnvironmentState::Suspended],
                EnvironmentState::Terminated,
            )?;
        }
        launches.remove(id);
        preceding
    }

    fn cleanup(&self, id: &str) -> Result<(), BackendError> {
        let _launches = self.launches.lock().map_err(error)?;
        let _ = self.wait_for_holder(id);
        self.process.cleanup(id)?;
        let (environment, garbage) = {
            let mut state = self.environment()?;
            let environment = state
                .environments
                .get(id)
                .cloned()
                .ok_or_else(|| BackendError::new("unknown filesystem environment"))?;
            if environment.state != EnvironmentState::Terminated {
                return Err(BackendError::new(
                    "filesystem cleanup requires a terminated environment",
                ));
            }
            self.retain_retired_root(&mut state, &environment.root)?;
            state.environments.remove(id);
            let garbage = self.refresh_references(&mut state)?;
            (environment, garbage)
        };
        self.persist_all_snapshots()?;
        self.remove_environment_metadata(&environment.id)?;
        self.holder_starts.lock().map_err(error)?.remove(id);
        let _ = fs::remove_dir_all(
            self.config
                .state_directory
                .join("holder-sockets")
                .join(&environment.id),
        );
        self.schedule_gc(garbage)?;
        Ok(())
    }

    fn state(&self, id: &str) -> Option<EnvironmentState> {
        self.state
            .lock()
            .ok()?
            .environments
            .get(id)
            .map(|value| value.state)
    }

    fn environments(&self) -> Vec<String> {
        self.state
            .lock()
            .map(|state| state.environments.keys().cloned().collect())
            .unwrap_or_default()
    }

    fn filesystem_operation(
        &self,
        context: &BackendContext,
        operation: &Operation,
        cancel: &CancelHandle,
    ) -> Result<FilesystemResult, BackendError> {
        if cancel.is_cancelled() {
            return Err(BackendError::interrupted());
        }
        let name = Self::operation_name(operation);
        if let Some(record) = self.replay(&context.operation_id, name, context.generation)? {
            if record.status == "failed" {
                return Err(BackendError::new(
                    record
                        .reason
                        .unwrap_or_else(|| "filesystem operation failed".to_string()),
                ));
            }
            return Ok(record.result);
        }
        let result =
            self.with_filesystem_execution(context, operation, |context| match operation {
                Operation::FilesystemFork {
                    parent_snapshot_id,
                    child_snapshot_id,
                    path_scope,
                } => self.fork(parent_snapshot_id, child_snapshot_id, path_scope),
                Operation::FilesystemMark {
                    snapshot_id,
                    mark_id,
                    path_scope,
                } => self.mark(snapshot_id, mark_id, path_scope),
                Operation::FilesystemDiff {
                    base_snapshot_id,
                    source_snapshot_id,
                    path_scope,
                } => self.diff(base_snapshot_id, source_snapshot_id, path_scope),
                Operation::FilesystemAccept {
                    base_snapshot_id,
                    source_snapshot_id,
                    target_snapshot_id,
                    path_scope,
                } => self.accept(
                    base_snapshot_id,
                    source_snapshot_id,
                    target_snapshot_id,
                    path_scope,
                    context.target_mount_pid,
                    context.target_mount_namespace,
                ),
                Operation::FilesystemDiscard {
                    snapshot_id,
                    path_scope,
                } => self.discard(snapshot_id, path_scope),
                _ => {
                    return Err(BackendError::new(
                        "filesystem dispatch requires a filesystem operation",
                    ));
                }
            });
        match result {
            Ok(result) => {
                if let Err(error) = self.remember(
                    &context.operation_id,
                    name,
                    context.generation,
                    &result,
                    None,
                ) {
                    let mut error = BackendError::new(format!(
                        "filesystem operation {name} was applied but its operation record was not persisted: {error}"
                    ));
                    error.add_cleanup_failure("filesystem", "operation record persistence");
                    return Err(error);
                }
                Ok(result)
            }
            Err(mut error) => {
                if let Err(remember) = self.remember(
                    &context.operation_id,
                    name,
                    context.generation,
                    &FilesystemResult::default(),
                    Some(error.to_string()),
                ) {
                    error.add_cleanup_failure(
                        "filesystem",
                        format!("failed operation record persistence: {remember}"),
                    );
                }
                Err(error)
            }
        }
    }
}
