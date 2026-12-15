use super::*;

impl FilesystemBackend {
    pub fn mark(
        &self,
        snapshot: &str,
        mark_id: &str,
    ) -> Result<FilesystemResult, BackendError> {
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

        let selected = profile.run("scan", || environment.managed_mounts())?;
        let produced = profile.run("plan", || Self::changed_mounts(&selected));
        let mut updated = environment.clone();
        let created = (|| {
            fs::create_dir_all(&layer_path).map_err(error)?;
            let mut chains = Vec::new();
            for mount in &selected {
                if produced.contains(&mount.target.display().to_string()) {
                    chains.push(vec![ForkTask::SnapshotLayer {
                        source: mount.volume()?.to_path_buf(),
                        target: layer_path.join(&mount.layer_key),
                    }]);
                }
            }
            self.run_fork_chains(&mut profile, chains)
        })();
        if let Err(failure) = created {
            let _ = remove_path(&self.config.btrfs_path, &layer_path);
            return Err(failure);
        }
        let mut record_lower: BTreeMap<_, _> = environment.mounts.iter().map(|(key, mount)| {
            let mut chain = mount.lower.clone();
            if produced.contains(key) {
                chain.push(layer_path.clone());
            }
            (key.clone(), chain)
        }).collect();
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
}
