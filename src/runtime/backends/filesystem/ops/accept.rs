
use super::*;

fn regular_file(node: &Node) -> Result<(), BackendError> {
    if node.kind == NodeKind::File && !node.metacopy && !node.opaque
        && node.redirect.is_none() && node.mode & 0o7000 == 0
        && let Some(path) = &node.source
        && fs::symlink_metadata(path).map_err(error)?.nlink() == 1
    {
        Ok(())
    } else {
        Err(BackendError::new("selective acceptance requires a plain regular file"))
    }
}

fn same_file(left: Option<&Node>, right: &Node) -> Result<bool, BackendError> {
    use std::io::{BufRead, BufReader};
    let Some(left) = left else { return Ok(false) };
    if left.kind != right.kind || left.mode != right.mode || left.size != right.size {
        return Ok(false);
    }
    let (Some(left_source), Some(right_source)) = (&left.source, &right.source) else {
        return Ok(false);
    };
    let mut left = BufReader::new(fs::File::open(left_source).map_err(error)?);
    let mut right = BufReader::new(fs::File::open(right_source).map_err(error)?);
    loop {
        let a = left.fill_buf().map_err(error)?;
        let b = right.fill_buf().map_err(error)?;
        let count = a.len().min(b.len());
        if count == 0 {
            return Ok(a.is_empty() && b.is_empty());
        }
        if a[..count] != b[..count] {
            return Ok(false);
        }
        left.consume(count);
        right.consume(count);
    }
}

fn check_replay_attributes(path: &Path, allowed: &[&str]) -> Result<(), BackendError> {
    use std::os::unix::ffi::OsStrExt;
    let name = std::ffi::CString::new(path.as_os_str().as_bytes()).map_err(error)?;
    let mut attributes = [0_u8; 512];
    let count = unsafe { libc::llistxattr(name.as_ptr(), attributes.as_mut_ptr().cast(), attributes.len()) };
    if count < 0 {
        return Err(error(std::io::Error::last_os_error()));
    }
    for attribute in attributes[..count as usize].split(|byte| *byte == 0).filter(|value| !value.is_empty()) {
        let supported = [b"user.overlay.".as_slice(), b"trusted.overlay.".as_slice()].iter().any(|prefix| {
            attribute.strip_prefix(*prefix).is_some_and(|suffix| {
                matches!(suffix, b"origin" | b"impure") || allowed.iter().any(|name| suffix == name.as_bytes())
            })
        });
        if !supported {
            return Err(BackendError::new(format!("unsupported replay attribute {} at {}", String::from_utf8_lossy(attribute), path.display())));
        }
    }
    Ok(())
}

fn same_upper(base: &View, target: &View) -> Result<bool, BackendError> {
    if base.len() != target.len() {
        return Ok(false);
    }
    for (path, node) in base {
        let other = target.get(path);
        if !equivalent(Some(node), other) || node.kind == NodeKind::File && !same_file(other, node)? {
            return Ok(false);
        }
        if let (Some(base), Some(target)) = (node.source.as_deref(), other.and_then(|node| node.source.as_deref())) {
            check_replay_attributes(base, &["opaque"])?;
            check_replay_attributes(target, &["opaque"])?;
            let base = fs::symlink_metadata(base).map_err(error)?;
            let target = fs::symlink_metadata(target).map_err(error)?;
            if (base.uid(), base.gid(), base.nlink()) != (target.uid(), target.gid(), target.nlink()) {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

fn selected_file_delta(
    paths: &[String],
    base_layers: &[PathBuf],
    source: &MountUnit,
    target: &MountUnit,
) -> Result<(View, Vec<crate::protocol::contract::FilesystemConflict>), BackendError> {
    let mut delta = View::new();
    let mut conflicts = Vec::new();
    for path in paths {
        for parent in ancestors(path) {
            for entry in [resolve_path_in_layers(base_layers, source, &parent)?,
                resolve_path_in_environment(source, &parent)?,
                resolve_path_in_environment(target, &parent)?] {
                if !entry.is_some_and(|node| node.kind == NodeKind::Dir && !node.opaque && node.redirect.is_none()) {
                    return Err(BackendError::new(format!("unsupported parent directory for {path}: {parent}")));
                }
            }
        }
        let base = resolve_path_in_layers(base_layers, source, path)?;
        let ours = resolve_path_in_environment(target, path)?;
        let theirs = resolve_path_in_environment(source, path)?.ok_or_else(|| {
            BackendError::new(format!("selected source file missing: {path}"))
        })?;
        for node in base.iter().chain(ours.iter()).chain(std::iter::once(&theirs)) {
            regular_file(node).map_err(|error| BackendError::new(format!("{path}: {error}")))?;
        }
        if same_file(ours.as_ref(), &theirs)? {
            continue;
        }
        let target_matches_base = match &base {
            Some(base) => same_file(ours.as_ref(), base)?,
            None => ours.is_none(),
        };
        if !target_matches_base {
            conflicts.push(crate::protocol::contract::FilesystemConflict {
                path: path.clone(),
                kind: "content".into(),
                reason: "selected file differs from both fork base and candidate".into(),
                ..Default::default()
            });
        } else {
            delta.insert(path.clone(), theirs);
        }
    }
    Ok((delta, conflicts))
}

impl FilesystemBackend {
    fn check_acceptance_writers(&self, id: &str) -> Result<(), BackendError> {
        self.wait_for_holder(id)?;
        if self.process.writer_active(id)? {
            return Err(BackendError::new("environment still has a Runtime-managed writer"));
        }
        if !self.process.is_running(id)? {
            return Ok(());
        }
        let handle = self.process.process_handle(id)
            .ok_or_else(|| BackendError::new("namespace holder is unavailable"))?;
        // Admission is closed. The holder is a subreaper, so surviving detached
        // commands also have an ancestor among its children. The target holder
        // may itself be frozen and cannot answer a drain request.
        for task in fs::read_dir(format!("/proc/{}/task", handle.inner_pid)).map_err(error)? {
            let children = fs::read_to_string(task.map_err(error)?.path().join("children")).map_err(error)?;
            if !children.trim().is_empty() {
                return Err(BackendError::new("environment still has namespace holder children"));
            }
        }
        Ok(())
    }

    pub(in crate::runtime::backends::filesystem) fn accept_environment_state(
        &self,
        target: &BackendContext,
        source: &str,
        full: bool,
        part: Option<&crate::protocol::contract::PartSelection>,
    ) -> Result<FilesystemResult, BackendError> {
        use crate::protocol::contract::{Acceptance, PartSelection};
        let source_environment = Self::resolve_environment(&*self.lock()?, source)?;
        let base = source_environment
            .base_snapshot_id
            .as_deref()
            .ok_or_else(|| BackendError::new("source has no fork base"))?;
        self.wait_for_holder(&target.environment_id)?;
        self.wait_for_holder(source)?;
        let handle = self.process.process_handle(&target.environment_id);
        if self.process.is_running(&target.environment_id)? && handle.is_none() {
            return Err(BackendError::new("target mount namespace is unavailable"));
        }
        let merge = |scopes: &[PathScope]| {
            self.accept(
                base,
                source,
                &target.environment_id,
                scopes,
                handle.as_ref().map(|h| h.inner_pid),
                handle.as_ref().map(|h| h.mount_namespace),
            )
        };
        let selective = |files: &[String], preflight| {
            self.accept_selection(
                base,
                source,
                &target.environment_id,
                &[],
                handle.as_ref().map(|h| (h.inner_pid, h.mount_namespace)),
                Some(files),
                preflight,
                None,
            )
        };
        if let Some(PartSelection::SingleScope { single_scope }) = part {
            if full || single_scope.is_empty() {
                return Err(BackendError::new("invalid single-scope acceptance"));
            }
            if self.config.passthrough_rw.iter().any(|path| path.exists()) {
                return Err(BackendError::new("single-scope acceptance requires isolated writable paths"));
            }
            self.check_acceptance_writers(source)?;
            self.check_acceptance_writers(&target.environment_id)?;
            return self.accept_selection(
                base,
                source,
                &target.environment_id,
                &[],
                handle.as_ref().map(|h| (h.inner_pid, h.mount_namespace)),
                None,
                false,
                Some(single_scope),
            );
        }
        if let Some(PartSelection::Results { results }) = part {
            if !PartSelection::valid_results(results) {
                return Err(BackendError::new("invalid part result dependencies"));
            }
            for result in results.iter().filter(|result| !result.files.is_empty()) {
                selective(&result.files, true)?;
            }
        }
        let mut report = FilesystemResult::default();
        if full {
            match merge(&[]) {
                Ok(mut result) if result.confirmation.published => {
                    result.acceptance = Some(Acceptance::Full);
                    return Ok(result);
                }
                Ok(result) => report = result,
                Err(error) if part.is_some() && !error.is_partial() => {
                    report
                        .conflicts
                        .push(crate::protocol::contract::FilesystemConflict {
                            kind: "accept".into(),
                            reason: error.to_string(),
                            ..Default::default()
                        });
                }
                Err(error) => return Err(error),
            }
        }
        let scopes = match part {
            None => return Ok(report),
            Some(PartSelection::SingleScope { .. }) => unreachable!("handled above"),
            Some(PartSelection::Scopes(scopes)) => scopes,
            Some(PartSelection::Results { results }) => {
                let mut committed = Vec::new();
                for result in results {
                    if result.files.is_empty() {
                        committed.push(result.id.clone());
                        continue;
                    }
                    match selective(&result.files, false) {
                        Ok(receipt) if receipt.confirmation.published => {
                            report.confirmation.published = true;
                            committed.push(result.id.clone());
                        }
                        Ok(receipt) => report.conflicts.extend(receipt.conflicts),
                        Err(error) if !error.is_partial() => report.conflicts.push(
                            crate::protocol::contract::FilesystemConflict {
                                kind: "accept".into(),
                                reason: format!("result {}: {error}", result.id),
                                ..Default::default()
                            },
                        ),
                        Err(error) => return Err(error),
                    }
                }
                if !committed.is_empty() {
                    report.acceptance = Some(Acceptance::PartResults { results: committed });
                }
                return Ok(report);
            }
        };
        let mut committed = Vec::new();
        for scope in scopes.iter().copied() {
            if committed.contains(&scope) {
                continue;
            }
            if source_environment
                .scope_target(scope)
                .and_then(|path| source_environment.mount_by_target(&path))
                .is_none()
            {
                continue;
            }
            match merge(&[scope]) {
                Ok(result) if result.confirmation.published => committed.push(scope),
                Ok(result) => report.conflicts.extend(result.conflicts),
                Err(error) if error.cleanup_failures.is_empty() => {
                    report
                        .conflicts
                        .push(crate::protocol::contract::FilesystemConflict {
                            kind: "accept".into(),
                            reason: error.to_string(),
                            ..Default::default()
                        });
                }
                Err(error) => return Err(error),
            }
        }
        if scopes.is_empty() || !committed.is_empty() {
            report.confirmation.published = !committed.is_empty();
            report.acceptance = Some(Acceptance::Part { scopes: committed });
        }
        Ok(report)
    }

    pub fn accept(
        &self,
        base: &str,
        source: &str,
        target: &str,
        scope: &[PathScope],
        target_mount_pid: Option<u32>,
        target_mount_namespace: Option<u64>,
    ) -> Result<FilesystemResult, BackendError> {
        let mount = match (target_mount_pid, target_mount_namespace) {
            (Some(pid), Some(namespace)) => Some((pid, namespace)),
            (None, _) => None,
            _ => return Err(BackendError::new("target environment has no recorded sandbox mount namespace")),
        };
        self.accept_selection(base, source, target, scope, mount, None, false, None)
    }

    fn accept_selection(
        &self,
        base: &str,
        source: &str,
        target: &str,
        scope: &[PathScope],
        target_mount: Option<(u32, u64)>,
        files: Option<&[String]>,
        preflight: bool,
        single_scope: Option<&[PathScope]>,
    ) -> Result<FilesystemResult, BackendError> {
        let scopes = normalize_scopes(scope)?;
        let target_environment = {
            let state = self.lock()?;
            Self::resolve_environment(&state, target)?
        };
        if target_environment.state != EnvironmentState::Suspended {
            return Err(BackendError::new(
                "target filesystem environment must be suspended before accept",
            ));
        }
        let safe_root = match target_mount {
            Some((pid, expected)) => {
                let actual = fs::metadata(format!("/proc/{pid}/ns/mnt"))
                    .map_err(error)?
                    .ino();
                let host = fs::metadata("/proc/self/ns/mnt").map_err(error)?.ino();
                if actual == host {
                    return Err(BackendError::new(
                        "target_mount_pid is in the host mount namespace. \
                         Pass the recorded namespace holder PID",
                    ));
                }
                if actual != expected {
                    return Err(BackendError::new(
                        "target_mount_pid mount namespace does not match the recorded target environment",
                    ));
                }
                Some(SafeRoot::open(pid)?)
            }
            None => None,
        };
        // With no target PID, the caller vouches that no process has this Environment mounted.

        let (base_record, source_environment) = {
            let state = self.lock()?;
            let base = Self::resolve_snapshot(&state, base)?;
            let source = Self::resolve_environment(&state, source)?;
            (base, source)
        };
        let mut selected_paths = BTreeMap::<PathBuf, Vec<String>>::new();
        let mounts = if let Some(files) = files {
            for file in files {
                let path = Path::new(file);
                let source_mount = source_environment.mount_for_path(path);
                let target_mount = target_environment.mount_for_path(path);
                let mount = source_mount.filter(|source| {
                    target_mount.is_some_and(|target| target.target == source.target)
                }).ok_or_else(|| BackendError::new(format!("unmatched managed mount for {file}")))?;
                let relative = path
                    .strip_prefix(&mount.target)
                    .map_err(|_| {
                        BackendError::new(format!(
                            "selected file is outside its managed mount: {file}"
                        ))
                    })?
                    .to_str()
                    .ok_or_else(|| {
                        BackendError::new(format!("selected file path is not UTF-8: {file}"))
                    })?;
                if relative.is_empty() {
                    return Err(BackendError::new(format!(
                        "cannot accept a mount point as a file: {file}"
                    )));
                }
                selected_paths
                    .entry(mount.target.clone())
                    .or_default()
                    .push(relative.into());
            }
            selected_paths
                .keys()
                .map(|path| {
                    source_environment
                        .mount_by_target(path)
                        .cloned()
                        .ok_or_else(|| {
                            BackendError::new(format!(
                                "source environment does not manage mount {}",
                                path.display()
                            ))
                        })
                })
                .collect::<Result<Vec<_>, _>>()?
        } else {
            source_environment.selected_mounts(&scopes)?
        };
        if single_scope.is_some() && (source_environment.parent_snapshot_id.as_ref() != Some(&target_environment.snapshot_id)
            || source_environment.mounts.keys().ne(target_environment.mounts.keys()))
        {
            return Err(BackendError::new("single-scope acceptance requires the original parent and matching mounts"));
        }
        let overwrite = files.is_none() && scopes.is_empty() && single_scope.is_none();
        let mut conflicts = Vec::new();
        let mut prepared = Vec::new();
        for mount in &mounts {
            let target_mount = target_environment
                .mount_by_target(&mount.target)
                .ok_or_else(|| {
                    BackendError::new(format!(
                        "target environment does not manage mount {}",
                        mount.target.display()
                    ))
                })?;
            let base_layers = Self::snapshot_mount_layers(&base_record, &source_environment, mount);
            if single_scope.is_some() {
                if mount.base != target_mount.base || mount.saved_base != target_mount.saved_base
                    || source_environment.workspace_root != target_environment.workspace_root
                {
                    return Err(BackendError::new("candidate and target execution roots differ"));
                }
                let mut fork_lower = base_layers.as_slice();
                if fork_lower.last() == Some(&base_record.path) {
                    fork_lower = &fork_lower[..fork_lower.len() - 1];
                }
                // The kernel gives each overlay its own UUID. It is mount bookkeeping.
                check_replay_attributes(&mount.upper, &["uuid"])?;
                check_replay_attributes(&target_mount.upper, &["uuid"])?;
                let candidate_root = fs::metadata(&mount.upper).map_err(error)?;
                let parent_root = fs::metadata(&target_mount.upper).map_err(error)?;
                if (candidate_root.mode(), candidate_root.uid(), candidate_root.gid())
                    != (parent_root.mode(), parent_root.uid(), parent_root.gid())
                {
                    return Err(BackendError::new("candidate and target mount root metadata differs"));
                }
                let fork_upper = read_layer_if_exists(&mount.layer_upper(&base_record.path))?;
                let parent_upper = read_layer(&target_mount.upper)?;
                if target_mount.lower != fork_lower || !same_upper(&fork_upper, &parent_upper)? {
                    return Err(BackendError::new(format!("acceptance target changed since fork: {}", mount.target.display())));
                }
            }
            if let Some(paths) = selected_paths.get(&mount.target) {
                let (delta, file_conflicts) = selected_file_delta(paths, &base_layers, mount, target_mount)?;
                conflicts.extend(file_conflicts.into_iter().map(|conflict| prefix_conflict(&mount.target, conflict)));
                prepared.push((mount.clone(), target_mount.clone(), delta, Vec::new(), Vec::new()));
                continue;
            }
            let base_layer = mount.layer_upper(&base_record.path);
            let in_lower = mount.lower.iter().any(|layer| layer == &base_record.path);
            let (mut delta, redirects) = if in_lower {
                self.delta_since(&source_environment, mount, &base_record.path)?
            } else if self.mechanism == FilesystemMechanism::Btrfs && path_exists(&base_layer) {
                let (delta, redirects, _) =
                    self.btrfs_delta(&source_environment, mount, &base_record.path)?;
                (delta, redirects)
            } else {
                // Marks and empty fork bases can be absent from the lower chain.
                self.upper_delta_from_base(mount, &base_record.path)?
            };
            if single_scope.is_some() {
                if !in_lower {
                    let fork_upper = read_layer_if_exists(&base_layer)?;
                    let candidate_upper = read_layer(&mount.upper)?;
                    delta.retain(|path, node| {
                        !node.is_whiteout() || !fork_upper.get(path).is_some_and(Node::is_whiteout)
                            || !candidate_upper.get(path).is_some_and(Node::is_whiteout)
                    });
                    // Existing flattened-upper comparison uses metadata to find
                    // changes. Check unchanged regular paths for hidden writes.
                    for (path, node) in &candidate_upper {
                        if let Some(source) = &node.source {
                            check_replay_attributes(source, &["opaque"])?;
                        }
                        if node.kind == NodeKind::File && !delta.contains_key(path)
                            && !same_file(fork_upper.get(path), node)?
                        {
                            return Err(BackendError::new(format!("uncertain candidate file delta: {path}")));
                        }
                    }
                }
                for node in delta.values().filter(|node| !node.is_whiteout()) {
                    if let Some(source) = &node.source {
                        check_replay_attributes(source, &["opaque"])?;
                        let metadata = fs::symlink_metadata(source).map_err(error)?;
                        if metadata.uid() != unsafe { libc::geteuid() } || metadata.gid() != unsafe { libc::getegid() } {
                            return Err(BackendError::new("unsupported candidate filesystem ownership"));
                        }
                    }
                    if node.kind == NodeKind::File {
                        regular_file(node)?;
                    } else if !matches!(node.kind, NodeKind::Dir | NodeKind::Symlink(_)) {
                        return Err(BackendError::new("unsupported candidate filesystem entry"));
                    }
                }
            }
            let replaced: BTreeSet<_> = delta.iter()
                .filter(|(_, node)| node.kind != NodeKind::Dir)
                .map(|(path, _)| path.clone()).collect();
            delta.retain(|path, _| !ancestors(path).iter().any(|parent| replaced.contains(parent)));
            if overwrite {
                // A candidate change below a directory deleted or replaced by Authority
                // must be able to recreate its path without copying unrelated children.
                let mut parents = View::new();
                for path in delta.keys() {
                    for parent in ancestors(path) {
                        if !delta.contains_key(&parent) && !parents.contains_key(&parent)
                            && !resolve_path_in_environment(target_mount, &parent)?.is_some_and(|node| node.kind == NodeKind::Dir)
                            && let Some(mut node) = resolve_path_in_environment(mount, &parent)?
                            && node.kind == NodeKind::Dir
                        {
                            node.opaque = false;
                            parents.insert(parent, node);
                        }
                    }
                }
                delta.append(&mut parents);
            } else {
                conflicts.extend(
                    merge_delta_layers(&delta, &redirects, &base_layers, target_mount, &target_mount.upper)?
                        .into_iter()
                        .map(|conflict| prefix_conflict(&mount.target, conflict)),
                );
            }
            let needs_source_maps =
                !redirects.is_empty() || delta.values().any(|node| node.metacopy);
            let source_maps = if needs_source_maps {
                if mount.lower.is_empty() {
                    vec![read_layer(&mount.upper)?]
                } else {
                    let mut maps = self.read_chain(&mount.lower, mount)?;
                    maps.push(read_layer(&mount.upper)?);
                    maps
                }
            } else {
                Vec::new()
            };
            prepared.push((
                mount.clone(),
                target_mount.clone(),
                delta,
                redirects,
                source_maps,
            ));
        }
        if preflight || !conflicts.is_empty() {
            let mut result = FilesystemResult::default();
            result.conflicts = conflicts;
            return Ok(result);
        }

        let accepted_scope = if let Some(allowed) = single_scope {
            prepared.retain(|(_, _, delta, redirects, _)| !delta.is_empty() || !redirects.is_empty());
            let [(mount, _, _, _, _)] = prepared.as_slice() else {
                return Err(BackendError::new("candidate changes must occupy exactly one managed mount"));
            };
            Some(allowed.iter().copied().find(|scope| {
                source_environment.scope_target(*scope).as_ref() == Some(&mount.target)
                    && target_environment.scope_target(*scope).as_ref() == Some(&mount.target)
            }).ok_or_else(|| BackendError::new("candidate mount has no approved scope"))?)
        } else {
            None
        };
        let journal_root = self
            .config
            .state_directory
            .join("replay-journal")
            .join(self.token());
        #[cfg(test)]
        let fail_rollback = *self
            .replay_fail_rollback
            .lock()
            .map_err(|_| BackendError::new("rollback failure lock poisoned"))?;
        #[cfg(not(test))]
        let fail_rollback = false;
        let mut journal = ReplayJournal::new_with_rollback_failure(journal_root, fail_rollback)?;
        #[cfg(test)]
        let fail_after = *self
            .replay_fail_after
            .lock()
            .map_err(|_| BackendError::new("replay failure lock poisoned"))?;
        #[cfg(not(test))]
        let fail_after = None;
        for (mount, target_mount, delta, redirects, source_maps) in prepared {
            // Replay supports rollback, but concurrent readers can see intermediate writes.
            let applied = (|| {
                let mount_root = safe_root.as_ref().map(|root| {
                    root.mount(&mount.target.to_string_lossy())
                }).transpose()?;
                let replay_root = mount_root.as_ref().map_or(ReplayRoot::Upper(&target_mount.upper), ReplayRoot::Mount);
                replay_delta(&replay_root, &delta, &redirects, &source_maps, &mut journal, &target_mount.upper, fail_after)
            })();
            if let Err(mut error) = applied {
                let (failures, warnings) = journal.rollback();
                if failures.is_empty() {
                    error
                        .message
                        .push_str("; rollback restored all recorded paths");
                } else {
                    error.message.push_str(&format!(
                        "; rollback failed for {} path(s): {}",
                        failures.len(),
                        failures.join(", ")
                    ));
                    error.add_cleanup_failure("filesystem", "accept replay rollback");
                }
                if warnings > 0 {
                    error.message.push_str(&format!(
                        "; {warnings} rollback backup(s) required copying files over 64MiB without reflink"
                    ));
                }
                return Err(error);
            }
        }
        journal.cleanup();

        let mut result = FilesystemResult::default();
        result.confirmation.published = true;
        result.acceptance = accepted_scope.map(|scope| crate::protocol::contract::Acceptance::Part { scopes: vec![scope] });
        result.confirmation.target_paused = accepted_scope.is_some();
        result.confirmation.writers_quiesced = accepted_scope.is_some();
        result.confirmation.metadata_durable = false;
        result.confirmation.refs_updated = false;
        Ok(result)
    }
}
