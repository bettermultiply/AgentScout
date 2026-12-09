use super::*;

impl FilesystemBackend {
    fn transition_state(
        &self,
        id: &str,
        from: &[EnvironmentState],
        to: EnvironmentState,
    ) -> Result<(), BackendError> {
        let mut state = self.environment()?;
        let current = state
            .environments
            .get_mut(id)
            .ok_or_else(|| BackendError::new("unknown filesystem environment"))?;
        if !from.contains(&current.state) {
            return Err(BackendError::new(format!(
                "filesystem environment cannot transition from {:?} to {:?}",
                current.state, to
            )));
        }
        current.state = to;
        Ok(())
    }
}

impl Backend for FilesystemBackend {
    fn configure_network(&self, config: &crate::runtime::backends::network::NetworkConfig) {
        if self.usable {
            self.process.configure_network(config);
        }
    }

    fn set_net_signal_sink(&self, sink: Option<crate::runtime::backends::network::NetSignalSink>) {
        if let Some(network) = self.process.network.get() {
            network.set_sink(sink);
        }
    }
    fn set_first_write_sink(&self, sink: Option<super::FirstWriteSink>) {
        FilesystemBackend::set_first_write_sink(self, sink);
    }
    fn bind_effect_rules(
        &self,
        context: &BackendContext,
        _branch_id: &str,
        rules: &crate::protocol::contract::DomainEffectRules,
    ) -> Result<(), BackendError> {
        let id = &context.environment_id;
        self.wait_for_holder(id)?;
        let environments = self.environment()?;
        if !environments.environments.contains_key(id) {
            return Err(BackendError::new("unknown filesystem environment"));
        }
        drop(environments);
        let mut policies = self.intercept_policies.lock().map_err(error)?;
        let epoch = self.next_token.fetch_add(1, Ordering::Relaxed);
        let policy = intercept::rules::CompiledPolicy::compile(rules, self.process.mount_ids(id)?)
            .map_err(error)?;
        self.process.publish_policy(id, epoch, &policy)?;
        if self.state(id) != Some(EnvironmentState::Suspended)
            && let Err(mut failure) = self.process.send_policy(id, epoch, &policy)
        {
            let (old_epoch, old_rules) = policies.get(id).cloned().unwrap_or_default();
            let rollback =
                intercept::rules::CompiledPolicy::compile(&old_rules, self.process.mount_ids(id)?)
                    .map_err(error)
                    .and_then(|old| {
                        self.process.publish_policy(id, old_epoch, &old)?;
                        self.process.send_policy(id, old_epoch, &old)
                    });
            if let Err(rollback) = rollback {
                failure.add_cleanup_failure(
                    "filesystem",
                    format!("restore filesystem policy: {rollback}"),
                );
                if let Err(stop) = self.process.cleanup(id) {
                    failure.add_cleanup_failure(
                        "filesystem",
                        format!("stop holder with unsynchronized policy: {stop}"),
                    );
                }
            }
            return Err(failure);
        }
        self.process.bind_network(id, epoch, rules)?;
        policies.insert(id.clone(), (epoch, rules.clone()));
        Ok(())
    }
    fn execute(
        &self,
        context: &BackendContext,
        action: BackendAction<'_>,
        cancel: &CancelHandle,
    ) -> Result<BackendActionResult, BackendError> {
        let BackendAction::EnvironmentOperation {
            operation,
            arguments,
        } = action
        else {
            return Err(action.unsupported());
        };
        self.wait_for_holder(&context.environment_id)?;
        if self.state(&context.environment_id) != Some(EnvironmentState::Available)
            || !self.process.is_running(&context.environment_id)?
        {
            return Err(BackendError::new("filesystem execution is not available"));
        }
        self.execute_environment_operation(context, operation, arguments, cancel)
            .map(BackendActionResult::Environment)
    }

    fn cancel_tool_writers(&self, context: &BackendContext) -> Result<(), BackendError> {
        self.drain_holder(&context.environment_id, true)
    }

    fn materialize(&self, context: &BackendContext) -> Result<FilesystemResult, BackendError> {
        self.materialize_with_execution(context)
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

    fn backend_id(&self) -> &str {
        "filesystem"
    }

    fn capabilities(&self) -> RuntimeCapabilities {
        RuntimeCapabilities {
            backends: vec![self.backend_id().to_string()],
            branch_environment: self.usable,
            effect_protection: crate::protocol::contract::EffectProtection {
                fs_cow: self.usable,
                fs_intercept: self.fs_intercept(),
                net_intercept: self.process.network.get().is_some_and(crate::runtime::backends::network::Interceptor::ready),
                eec: false,
            },
            tools: Vec::new(),
            features: Vec::new(),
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

    fn establish(&self, context: &BackendContext) -> Result<(), BackendError> {
        let id = context.environment_id.as_str();
        validate_component(id)?;
        let mount_specs = self.establish_mounts(&context.isolated_paths)?;
        if !self.usable {
            return Err(BackendError::new(
                "no usable filesystem data plane (native overlay probe failed)",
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
        fs::create_dir_all(&root).map_err(error)?;
        let mut mounts = BTreeMap::new();
        for (target, sandbox, publish) in mount_specs {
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
                    publish,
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
        let mut state = self.environment()?;
        if let Some(instance) = &self.process.intercept {
            if let Err(failure) = instance.reserve(id) {
                let _ = remove_path(
                    &self.config.btrfs_path,
                    &environment.root,
                    self.uses_btrfs_storage(),
                );
                return Err(error(failure));
            }
        }
        state.environments.insert(id.to_string(), environment);
        Ok(())
    }

    fn branch(
        &self,
        context: &BackendContext,
        parent: &str,
        child: &str,
    ) -> Result<(), BackendError> {
        if context.environment_base == crate::protocol::contract::EnvironmentBase::Parent
            && context.base_mark_id.is_none()
        {
            let scopes = {
                let state = self.environment()?;
                Self::resolve_environment(&state, parent)?.scopes
            };
            return self
                .with_quiesced_writers(parent, || self.fork(parent, child, &scopes))
                .map(|_| ());
        }
        self.fork_from_base(
            parent,
            child,
            context.environment_base,
            context.base_mark_id.as_deref(),
        )
    }

    fn drain_acceptance(&self, context: &BackendContext) -> Result<(), BackendError> {
        self.drain_holder(&context.environment_id, false)
    }

    fn supports_state_transfer(&self) -> bool {
        true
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

    fn promote(&self, context: &BackendContext) -> Result<(), BackendError> {
        let id = context.environment_id.as_str();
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

    fn suspend(&self, context: &BackendContext) -> Result<(), BackendError> {
        self.transition_execution(&context.environment_id, true, || {
            self.transition_state(
                &context.environment_id,
                &[EnvironmentState::Available],
                EnvironmentState::Suspended,
            )
        })
    }

    fn resume(&self, context: &BackendContext) -> Result<(), BackendError> {
        self.transition_execution(&context.environment_id, false, || {
            self.transition_state(
                &context.environment_id,
                &[EnvironmentState::Suspended],
                EnvironmentState::Available,
            )
        })
    }

    fn terminate(&self, context: &BackendContext) -> Result<(), BackendError> {
        let id = &context.environment_id;
        let mut launches = self.launches.lock().map_err(error)?;
        let _ = self.wait_for_holder(id);
        self.process.cleanup(id)?;
        if let Some(instance) = &self.process.intercept {
            instance.release(id, true).map_err(error)?;
        }
        if self.state(id) != Some(EnvironmentState::Terminated) {
            self.transition_state(
                id,
                &[EnvironmentState::Available, EnvironmentState::Suspended],
                EnvironmentState::Terminated,
            )?;
        }
        launches.remove(id);
        Ok(())
    }

    fn cleanup(&self, context: &BackendContext) -> Result<(), BackendError> {
        let id = context.environment_id.as_str();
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
            state.remove_environment(id);
            let garbage = self.refresh_references(&mut state)?;
            (environment, garbage)
        };
        self.holder_starts.lock().map_err(error)?.remove(id);
        self.intercept_policies.lock().map_err(error)?.remove(id);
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

    fn mark_environment(
        &self,
        context: &BackendContext,
        mark_id: &str,
    ) -> Result<bool, BackendError> {
        let name = "mark_environment";
        if let Some(record) = self.replay(&context.operation_id, name, context.generation)? {
            if record.status == "failed" {
                return Err(BackendError::new(
                    record
                        .reason
                        .unwrap_or_else(|| "filesystem operation failed".to_string()),
                ));
            }
            return Ok(record.result.confirmation.metadata_durable);
        }
        let result = self.with_quiesced_writers(&context.environment_id, || {
            self.mark(&context.environment_id, mark_id, &[])
        });
        match result {
            Ok(result) => {
                if let Err(error) = self.remember(context, name, &result, None) {
                    let mut error = BackendError::new(format!(
                        "filesystem operation {name} was applied but its operation record was not persisted: {error}"
                    ));
                    error.add_cleanup_failure("filesystem", "operation record persistence");
                    return Err(error);
                }
                Ok(result.confirmation.metadata_durable)
            }
            Err(mut error) => {
                if let Err(remember) = self.remember(
                    context,
                    name,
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
    fn release_mark(&self, context: &BackendContext, mark_id: &str) -> Result<(), BackendError> {
        let snapshot = self
            .lock()?
            .environments
            .get(&context.environment_id)
            .and_then(|environment| environment.marks.get(mark_id))
            .cloned();
        if let Some(snapshot) = snapshot {
            self.discard(&snapshot, &[])?;
        }
        Ok(())
    }

    fn compare_paths(
        &self,
        context: &BackendContext,
        source_environment_id: &str,
        files: &[String],
        dirs: &[String],
    ) -> Result<crate::protocol::contract::PathComparison, BackendError> {
        FilesystemBackend::compare_paths(
            self,
            source_environment_id,
            &context.environment_id,
            files,
            dirs,
        )
    }
}
