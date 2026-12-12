use super::*;

impl FilesystemBackend {
    pub fn mark(
        &self,
        snapshot: &str,
        mark_id: &str,
        scope: &[PathScope],
    ) -> Result<FilesystemResult, BackendError> {
        let scopes = normalize_scopes(scope)?;
        let mut profile = Profile::new("mark");
        let (environment, existing, existing_snapshot) = profile.run("resolve", || {
            let state = self.lock()?;
            let environment = Self::resolve_environment(&state, snapshot)?;
            let existing = environment.marks.get(mark_id).cloned();
            let record = existing
                .as_ref()
                .and_then(|id| state.snapshots.get(id))
                .cloned();
            Ok::<_, BackendError>((environment, existing, record))
        })?;
        if let Some(snapshot_id) = existing {
            let verified = existing_snapshot
                .as_ref()
                .is_some_and(|record| path_exists(&record.path));
            if !verified {
                return Err(BackendError::new(format!(
                    "replayed mark {mark_id} could not verify the snapshot"
                )));
            }
            let mut result = Self::snapshot_result(snapshot_id);
            result.confirmation.snapshot_created = true;
            result.confirmation.metadata_durable = true;
            return Ok(result);
        }
        if environment.state == EnvironmentState::Terminated {
            return Err(BackendError::new(
                "terminated filesystem environment cannot be marked",
            ));
        }
        let snapshot_id = Self::mark_snapshot_id(&environment, mark_id);
        let layer_path = self.layer_path_for(&snapshot_id);
        if path_exists(&layer_path) {
            return Err(BackendError::new(format!(
                "filesystem mark snapshot {snapshot_id} already exists"
            )));
        }

        let selected = profile.run("scan", || environment.selected_mounts(&scopes))?;
        let produced = profile.run("plan", || self.fork_producers(&selected));
        let mut updated = environment.clone();
        let can_rotate = self.mechanism == FilesystemMechanism::Overlay
            && self.fork_cost == ForkCost::Copy
            && !produced.is_empty()
            && selected.iter().all(|mount| {
                !produced.contains_key(&mount.target.display().to_string())
                    || !self.config.state_directory.starts_with(&mount.target)
            });

        let rotated = if can_rotate {
            self.try_rotate_overlay_mark(
                &environment,
                &mut updated,
                &selected,
                &produced,
                &layer_path,
                &mut profile,
            )?
        } else {
            false
        };

        if !rotated {
            let created = (|| -> Result<(), BackendError> {
                match self.mechanism {
                    FilesystemMechanism::Btrfs => {
                        fs::create_dir_all(&layer_path).map_err(error)?;
                        let mut chains = Vec::new();
                        for mount in &selected {
                            let key = mount.target.display().to_string();
                            if produced.get(&key) != Some(&ForkProducer::Snapshot) {
                                continue;
                            }
                            chains.push(vec![ForkTask::SnapshotLayer {
                                source: mount.volume()?.to_path_buf(),
                                target: layer_path.join(&mount.layer_key),
                            }]);
                        }
                        self.run_fork_chains(&mut profile, chains)?;
                    }
                    FilesystemMechanism::Overlay => {
                        let staging = staging_path(&layer_path);
                        let built = (|| -> Result<(), BackendError> {
                            fs::create_dir_all(&staging).map_err(error)?;
                            let mut chains = Vec::new();
                            for mount in &selected {
                                let key = mount.target.display().to_string();
                                let Some(producer) = produced.get(&key) else {
                                    continue;
                                };
                                let chain = match producer {
                                    ForkProducer::Snapshot => {
                                        let parent_volume = mount.upper.parent().ok_or_else(|| {
                                            BackendError::new(
                                                "snapshot-copy mount upper has no volume parent",
                                            )
                                        })?;
                                        vec![ForkTask::SnapshotLayer {
                                            source: parent_volume.to_path_buf(),
                                            target: staging.join(&mount.layer_key),
                                        }]
                                    }
                                    ForkProducer::Clone => vec![ForkTask::CloneLayer {
                                        source: mount.upper.clone(),
                                        target: mount.layer_upper(&staging),
                                        reflink: self.reflink_available,
                                    }],
                                };
                                chains.push(chain);
                            }
                            self.run_fork_chains(&mut profile, chains)?;
                            Ok(())
                        })();
                        if let Err(error) = built {
                            let _ = remove_directory_force(&staging);
                            return Err(error);
                        }
                        profile.run("finalize", || finalize_staging(&staging, &layer_path))?;
                    }
                }
                Ok(())
            })();
            if let Err(error) = created {
                let _ = remove_path(
                    &self.config.btrfs_path,
                    &layer_path,
                    self.uses_btrfs_storage(),
                );
                return Err(error);
            }
        }

        let mut record_lower: BTreeMap<String, Vec<PathBuf>> = if rotated {
            updated
                .mounts
                .iter()
                .map(|(key, mount)| (key.clone(), mount.lower.clone()))
                .collect()
        } else {
            environment
                .mounts
                .iter()
                .map(|(key, mount)| {
                    let mut chain = mount.lower.clone();
                    if produced.contains_key(key) {
                        chain.push(layer_path.clone());
                    }
                    (key.clone(), chain)
                })
                .collect()
        };
        for mount in &selected {
            record_lower
                .entry(mount.target.display().to_string())
                .or_default();
        }

        let record = SnapshotRecord {
            snapshot_id: snapshot_id.clone(),
            path: layer_path,
            read_only: true,
            lower: record_lower,
            refs: BTreeSet::new(),
        };
        let garbage = profile.run("state_refs", || {
            let mut state = self.lock()?;
            state.snapshots.insert(snapshot_id.clone(), record.clone());
            updated
                .marks
                .insert(mark_id.to_string(), snapshot_id.clone());
            state
                .environments
                .insert(updated.id.clone(), updated.clone());
            if rotated {
                let active_mark_paths: BTreeSet<PathBuf> = updated
                    .marks
                    .values()
                    .filter_map(|id| state.snapshots.get(id).map(|snap| snap.path.clone()))
                    .collect();
                self.maybe_spawn_compaction(&updated, &active_mark_paths);
            }
            self.refresh_references(&mut state)
        })?;
        profile.run("gc", || self.schedule_gc(garbage))?;
        profile.finish();
        let mut result = Self::snapshot_result(snapshot_id);
        result.confirmation.snapshot_created = true;
        result.confirmation.metadata_durable = true;
        result.confirmation.refs_updated = true;
        result.confirmation.writers_quiesced = false;
        Ok(result)
    }

    fn try_rotate_overlay_mark(
        &self,
        original: &Environment,
        updated: &mut Environment,
        selected: &[MountUnit],
        produced: &BTreeMap<String, ForkProducer>,
        layer_path: &Path,
        profile: &mut Profile,
    ) -> Result<bool, BackendError> {
        let holder = profile.run("rotate_stop", || {
            self.prepare_holder_for_rotation(&original.id)
        })?;
        let launch = match holder {
            execution::HolderRotation::Busy => return Ok(false),
            execution::HolderRotation::NotRunning => None,
            execution::HolderRotation::Stopped(launch) => Some(launch),
        };

        let staging = staging_path(layer_path);
        let mut renamed: Vec<(PathBuf, PathBuf, PathBuf)> = Vec::new();
        let staged = profile.run("rotate_upper", || -> Result<(), BackendError> {
            fs::create_dir_all(&staging).map_err(error)?;
            for mount in selected {
                let key = mount.target.display().to_string();
                if !produced.contains_key(&key) {
                    continue;
                }
                let perms = fs::metadata(&mount.upper).map_err(error)?.permissions();
                let staged_upper = mount.layer_upper(&staging);
                if let Some(parent) = staged_upper.parent() {
                    fs::create_dir_all(parent).map_err(error)?;
                }
                fs::rename(&mount.upper, &staged_upper).map_err(error)?;
                renamed.push((mount.upper.clone(), staged_upper, mount.work.clone()));
                fs::create_dir_all(&mount.upper).map_err(error)?;
                fs::set_permissions(&mount.upper, perms).map_err(error)?;
                reset_dir(&mount.work)?;
                ensure_overlay_work(&mount.upper, &mount.work)?;
            }
            Ok(())
        });

        let restore_renamed = |pairs: &[(PathBuf, PathBuf, PathBuf)]| {
            for (orig_upper, moved_upper, orig_work) in pairs.iter().rev() {
                let _ = remove_directory_force(orig_upper);
                let _ = fs::rename(moved_upper, orig_upper);
                let _ = reset_dir(orig_work);
            }
        };

        if let Err(mut failure) = staged {
            restore_renamed(&renamed);
            let _ = remove_directory_force(&staging);
            if let Some(launch) = &launch
                && let Err(restore) = self.restart_holder_after_rotation(original, launch)
            {
                failure.add_cleanup_failure("filesystem", format!("restore holder: {restore}"));
            }
            return Err(failure);
        }

        if let Err(mut failure) = profile.run("finalize", || finalize_staging(&staging, layer_path))
        {
            restore_renamed(&renamed);
            let _ = remove_directory_force(&staging);
            if let Some(launch) = &launch
                && let Err(restore) = self.restart_holder_after_rotation(original, launch)
            {
                failure.add_cleanup_failure("filesystem", format!("restore holder: {restore}"));
            }
            return Err(failure);
        }

        for (key, mount) in updated.mounts.iter_mut() {
            if produced.contains_key(key) {
                mount.lower.push(layer_path.to_path_buf());
            }
        }
        profile.run("compact_splice", || {
            self.apply_ready_compaction(updated, true);
            Ok::<_, BackendError>(())
        })?;

        if let Some(launch) = &launch
            && let Err(mut failure) = profile.run("rotate_start", || {
                self.restart_holder_after_rotation(updated, launch)
            })
        {
            let finalized: Vec<_> = selected
                .iter()
                .filter(|mount| produced.contains_key(&mount.target.display().to_string()))
                .map(|mount| {
                    (
                        mount.upper.clone(),
                        mount.layer_upper(layer_path),
                        mount.work.clone(),
                    )
                })
                .collect();
            restore_renamed(&finalized);
            let _ = remove_directory_force(layer_path);
            if let Err(restore) = self.restart_holder_after_rotation(original, launch) {
                failure.add_cleanup_failure("filesystem", format!("restore holder: {restore}"));
            }
            return Err(failure);
        }

        Ok(true)
    }
}
