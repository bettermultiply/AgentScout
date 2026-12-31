
use super::*;
use super::accept_layers::PreparedMount;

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
    let Some(left) = left else { return Ok(false) };
    if left.kind != right.kind || left.mode != right.mode || left.size != right.size {
        return Ok(false);
    }
    let (Some(left_source), Some(right_source)) = (&left.source, &right.source) else {
        return Ok(false);
    };
    same_file_bytes(left_source, right_source).map_err(error)
}

fn selected_file_delta(
    paths: &[String],
    base_layers: &[PathBuf],
    source: &MountUnit,
    target: &MountUnit,
) -> Result<(View, Vec<crate::protocol::contract::FilesystemConflict>), BackendError> {
    let mut delta = View::new();
    let mut conflicts = Vec::new();
    let dir_without_redirect = |node: &Node| node.kind == NodeKind::Dir && node.redirect.is_none();
    for path in paths {
        for parent in ancestors(path).into_iter().rev() {
            let unsupported = || BackendError::new(format!("unsupported parent directory for {path}: {parent}"));
            let mut source_dir = resolve_path_in_environment(source, &parent)?
                .filter(dir_without_redirect)
                .ok_or_else(unsupported)?;
            let base = resolve_path_in_layers(base_layers, source, &parent)?;
            let target = resolve_path_in_environment(target, &parent)?;
            match (base.as_ref(), target.as_ref()) {
                (None, None) if source_dir.mode & 0o7000 == 0 => {
                    source_dir.opaque = false;
                    delta.entry(parent).or_insert(source_dir);
                }
                (None, Some(dir)) if dir_without_redirect(dir) => {}
                (Some(base), Some(target))
                    if dir_without_redirect(base)
                        && dir_without_redirect(target)
                        && (base.opaque || (!source_dir.opaque && !target.opaque)) => {}
                _ => return Err(unsupported()),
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn selection_fixture(root: &Path) -> (MountUnit, MountUnit) {
        let mount = |name| MountUnit {
            target: root.join("base"),
            root_permissions: (0o755, 0, 0),
            upper: root.join(name),
            work: root.join("unused"),
            lower: vec![],
            layer_key: "mount".into(),
        };
        let (source, target) = (mount("source"), mount("target"));
        for path in [&source.target, &source.upper, &target.upper] {
            fs::create_dir(path).unwrap();
        }
        fs::create_dir_all(source.upper.join("scout/sub")).unwrap();
        for (path, value) in [("a.txt", "a"), ("b.txt", "b"), ("sub/b.txt", "nested"), ("unselected.txt", "private")] {
            fs::write(source.upper.join("scout").join(path), value).unwrap();
        }
        (source, target)
    }

    #[test]
    fn selective_salvage_creates_nested_parents_and_rolls_them_back() {
        let root = tempfile::tempdir().unwrap();
        let (source, target) = selection_fixture(root.path());
        let (delta, conflicts) = selected_file_delta(
            &["scout/sub/b.txt".into(), "scout/a.txt".into()], &[], &source, &target,
        ).unwrap();
        assert!(conflicts.is_empty());
        assert_eq!(delta.keys().map(String::as_str).collect::<Vec<_>>(),
            ["scout", "scout/a.txt", "scout/sub", "scout/sub/b.txt"]);
        let mut journal = ReplayJournal::new(root.path().join("journal")).unwrap();
        replay_delta(&ReplayRoot::Upper(&target.upper), &delta, &[], &[], &mut journal, &target.upper).unwrap();
        assert_eq!(fs::read(target.upper.join("scout/a.txt")).unwrap(), b"a");
        assert_eq!(fs::read(target.upper.join("scout/sub/b.txt")).unwrap(), b"nested");
        assert!(!target.upper.join("scout/unselected.txt").exists());
        assert!(journal.rollback().0.is_empty());
        assert!(!target.upper.join("scout").exists());
    }

    #[test]
    fn selective_salvage_preserves_independently_created_parent() {
        let root = tempfile::tempdir().unwrap();
        let (source, target) = selection_fixture(root.path());
        let existing = target.upper.join("scout");
        fs::create_dir(&existing).unwrap();
        fs::set_permissions(&existing, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(existing.join("a.txt"), "target").unwrap();
        let (delta, conflicts) = selected_file_delta(&["scout/b.txt".into()], &[], &source, &target).unwrap();
        assert!(conflicts.is_empty());
        assert!(!delta.contains_key("scout"));
        let mut journal = ReplayJournal::new(root.path().join("journal")).unwrap();
        replay_delta(&ReplayRoot::Upper(&target.upper), &delta, &[], &[], &mut journal, &target.upper).unwrap();
        assert_eq!(fs::read(existing.join("a.txt")).unwrap(), b"target");
        assert_eq!(fs::read(existing.join("b.txt")).unwrap(), b"b");
        assert_eq!(fs::metadata(&existing).unwrap().mode() & 0o777, 0o700);
    }

    #[test]
    fn selective_salvage_allows_sticky_existing_ancestor_and_rejects_special_new_dir() {
        let root = tempfile::tempdir().unwrap();
        let (source, target) = selection_fixture(root.path());
        fs::create_dir_all(source.target.join("var/tmp")).unwrap();
        fs::set_permissions(source.target.join("var/tmp"), fs::Permissions::from_mode(0o1777)).unwrap();
        fs::create_dir_all(target.upper.join("var/tmp")).unwrap();
        fs::set_permissions(target.upper.join("var/tmp"), fs::Permissions::from_mode(0o1777)).unwrap();
        fs::create_dir_all(source.upper.join("var/tmp/scout")).unwrap();
        fs::write(source.upper.join("var/tmp/scout/a.txt"), "a").unwrap();

        let (delta, conflicts) = selected_file_delta(
            &["var/tmp/scout/a.txt".into()], &[], &source, &target,
        ).unwrap();
        assert!(conflicts.is_empty());
        assert!(!delta.contains_key("var"));
        assert!(!delta.contains_key("var/tmp"));
        assert!(delta.contains_key("var/tmp/scout"));
        assert!(delta.contains_key("var/tmp/scout/a.txt"));
        let mut journal = ReplayJournal::new(root.path().join("journal")).unwrap();
        replay_delta(&ReplayRoot::Upper(&target.upper), &delta, &[], &[], &mut journal, &target.upper).unwrap();
        assert_eq!(fs::read(target.upper.join("var/tmp/scout/a.txt")).unwrap(), b"a");
        assert_eq!(fs::metadata(target.upper.join("var/tmp")).unwrap().mode() & 0o7777, 0o1777);

        fs::create_dir_all(source.upper.join("new/scout")).unwrap();
        fs::set_permissions(source.upper.join("new"), fs::Permissions::from_mode(0o1755)).unwrap();
        fs::write(source.upper.join("new/scout/a.txt"), "a").unwrap();
        let error = selected_file_delta(
            &["new/scout/a.txt".into()], &[], &source, &target,
        ).unwrap_err();
        assert!(error.to_string().contains("unsupported parent directory"));
    }
    #[test]
    fn selective_salvage_rejects_replaced_or_deleted_parent() {
        let root = tempfile::tempdir().unwrap();
        let (source, target) = selection_fixture(root.path());
        let path = ["scout/a.txt".into()];
        fs::write(target.upper.join("scout"), "file").unwrap();
        let error = selected_file_delta(&path, &[], &source, &target).unwrap_err();
        assert!(error.to_string().contains("unsupported parent directory"));
        fs::remove_file(target.upper.join("scout")).unwrap();

        let base = root.path().join("fork-layer");
        fs::create_dir_all(source.layer_upper(&base).join("scout")).unwrap();
        let error = selected_file_delta(&path, &[base], &source, &target).unwrap_err();
        assert!(error.to_string().contains("unsupported parent directory"));
    }

    #[test]
    fn selective_salvage_handles_opaque_new_parents_and_rejects_opaque_base_dir() {
        let mark_opaque = |path: &Path| {
            set_xattr(path, "user.overlay.opaque", b"y")
                .or_else(|_| set_xattr(path, "trusted.overlay.opaque", b"y"))
                .unwrap();
        };
        let root = tempfile::tempdir().unwrap();
        let (source, target) = selection_fixture(root.path());
        mark_opaque(&source.upper.join("scout"));
        mark_opaque(&source.upper.join("scout/sub"));

        // Newly created opaque parents absent from base and target succeed and replay as non-opaque.
        let (delta, conflicts) = selected_file_delta(
            &["scout/sub/b.txt".into()], &[], &source, &target,
        ).unwrap();
        assert!(conflicts.is_empty());
        assert!(!delta["scout"].opaque);
        assert!(!delta["scout/sub"].opaque);
        let mut journal = ReplayJournal::new(root.path().join("journal-new")).unwrap();
        replay_delta(&ReplayRoot::Upper(&target.upper), &delta, &[], &[], &mut journal, &target.upper).unwrap();
        assert_eq!(fs::read(target.upper.join("scout/sub/b.txt")).unwrap(), b"nested");
        assert!(!has_overlay_xattr(&target.upper.join("scout"), "opaque"));
        assert!(!has_overlay_xattr(&target.upper.join("scout/sub"), "opaque"));

        // Independently created opaque parent in target (also absent from base) succeeds.
        mark_opaque(&target.upper.join("scout"));
        let (delta, conflicts) = selected_file_delta(
            &["scout/a.txt".into()], &[], &source, &target,
        ).unwrap();
        assert!(conflicts.is_empty());
        assert!(!delta.contains_key("scout"));
        let mut journal = ReplayJournal::new(root.path().join("journal-target")).unwrap();
        replay_delta(&ReplayRoot::Upper(&target.upper), &delta, &[], &[], &mut journal, &target.upper).unwrap();
        assert_eq!(fs::read(target.upper.join("scout/a.txt")).unwrap(), b"a");

        // Inherited opaque base directory (snapshotted from a prior salvage) succeeds
        // without modifying the parent in delta.
        let fork_layer = root.path().join("fork-layer");
        let inherited_base = source.layer_upper(&fork_layer).join("scout");
        fs::create_dir_all(&inherited_base).unwrap();
        mark_opaque(&inherited_base);
        fs::write(inherited_base.join("a.txt"), "a").unwrap();
        let mut inherited_source = source.clone();
        inherited_source.lower.push(fork_layer.clone());
        let mut inherited_target = target.clone();
        inherited_target.lower.push(fork_layer.clone());
        assert!(resolve_path_in_layers(&[fork_layer.clone()], &inherited_source, "scout").unwrap().unwrap().opaque);
        assert!(resolve_path_in_environment(&inherited_source, "scout").unwrap().unwrap().opaque);
        assert!(resolve_path_in_environment(&inherited_target, "scout").unwrap().unwrap().opaque);
        let (delta, conflicts) = selected_file_delta(
            &["scout/b.txt".into()], &[fork_layer], &inherited_source, &inherited_target,
        ).unwrap();
        assert!(conflicts.is_empty());
        assert!(!delta.contains_key("scout"));
        assert!(delta.contains_key("scout/b.txt"));
        let mut journal = ReplayJournal::new(root.path().join("journal-inherited")).unwrap();
        replay_delta(&ReplayRoot::Upper(&inherited_target.upper), &delta, &[], &[], &mut journal, &inherited_target.upper).unwrap();
        assert_eq!(fs::read(inherited_target.upper.join("scout/b.txt")).unwrap(), b"b");
        assert_eq!(fs::read(inherited_target.upper.join("scout/a.txt")).unwrap(), b"a");

        // Opaque directory over a non-opaque base directory is still rejected (source or target).
        fs::create_dir(source.target.join("existing")).unwrap();
        fs::create_dir(source.upper.join("existing")).unwrap();
        mark_opaque(&source.upper.join("existing"));
        fs::write(source.upper.join("existing/a.txt"), "a").unwrap();
        let error = selected_file_delta(
            &["existing/a.txt".into()], &[], &source, &target,
        ).unwrap_err();
        assert!(error.to_string().contains("unsupported parent directory"));

        fs::create_dir(source.target.join("existing-target")).unwrap();
        fs::create_dir(source.upper.join("existing-target")).unwrap();
        fs::write(source.upper.join("existing-target/a.txt"), "a").unwrap();
        fs::create_dir(target.upper.join("existing-target")).unwrap();
        mark_opaque(&target.upper.join("existing-target"));
        let error = selected_file_delta(
            &["existing-target/a.txt".into()], &[], &source, &target,
        ).unwrap_err();
        assert!(error.to_string().contains("unsupported parent directory"));
    }
}

impl FilesystemBackend {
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
        if full || !part.is_some_and(PartSelection::is_notification_only) {
            self.wait_for_holder(source)?;
        }
        let target_mount = || {
            let handle = self.process.process_handle(&target.environment_id);
            if self.process.is_running(&target.environment_id)? && handle.is_none() {
                return Err(BackendError::new("target mount namespace is unavailable"));
            }
            Ok(handle.map(|handle| (handle.inner_pid, handle.mount_namespace)))
        };
        let merge = || {
            let mount = target_mount()?;
            self.accept(
                base,
                source,
                &target.environment_id,
                mount.map(|(pid, _)| pid),
                mount.map(|(_, namespace)| namespace),
            )
        };
        let selective = |files: &[String], preflight| {
            self.accept_selection(
                base,
                source,
                &target.environment_id,
                target_mount()?,
                Some(files),
                preflight,
            )
        };
        if let Some(PartSelection { results }) = part {
            if !PartSelection::valid_results(results) {
                return Err(BackendError::new("invalid part result dependencies"));
            }
            for result in results.iter().filter(|result| !result.files.is_empty()) {
                selective(&result.files, true)?;
            }
        }
        let mut report = FilesystemResult::default();
        if full {
            match merge() {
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
        if let Some(PartSelection { results }) = part {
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
        }
        Ok(report)
    }

    pub fn accept(
        &self,
        base: &str,
        source: &str,
        target: &str,
        target_mount_pid: Option<u32>,
        target_mount_namespace: Option<u64>,
    ) -> Result<FilesystemResult, BackendError> {
        let mount = match (target_mount_pid, target_mount_namespace) {
            (Some(pid), Some(namespace)) => Some((pid, namespace)),
            (None, _) => None,
            _ => return Err(BackendError::new("target environment has no recorded sandbox mount namespace")),
        };
        self.accept_selection(base, source, target, mount, None, false)
    }

    fn accept_selection(
        &self,
        base: &str,
        source: &str,
        target: &str,
        target_mount: Option<(u32, u64)>,
        files: Option<&[String]>,
        preflight: bool,
    ) -> Result<FilesystemResult, BackendError> {
        let target_environment = {
            let state = self.lock()?;
            Self::resolve_environment(&state, target)?
        };
        if target_environment.state != EnvironmentState::Suspended {
            return Err(BackendError::new(
                "target filesystem environment must be suspended before accept",
            ));
        }
        match target_mount {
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
            }
            None => {}
        }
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
            source_environment.managed_mounts()?
        };
        let overwrite = files.is_none();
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
            let base_layers = Self::snapshot_mount_layers(&base_record, mount);
            if let Some(paths) = selected_paths.get(&mount.target) {
                let (delta, file_conflicts) = selected_file_delta(paths, &base_layers, mount, target_mount)?;
                conflicts.extend(file_conflicts.into_iter().map(|conflict| prefix_conflict(&mount.target, conflict)));
                prepared.push(PreparedMount {
                    source: mount.clone(), target: target_mount.clone(), delta,
                    redirects: Vec::new(), source_maps: Vec::new(),
                });
                continue;
            }
            let base_layer = mount.layer_upper(&base_record.path);
            let in_lower = mount.lower.iter().any(|layer| layer == &base_record.path);
            let (mut delta, redirects) = if in_lower {
                self.delta_since(&source_environment, mount, &base_record.path)?
            } else if path_exists(&base_layer) {
                let (delta, redirects, _) =
                    self.btrfs_delta(&source_environment, mount, &base_record.path)?;
                (delta, redirects)
            } else {
                // Marks and empty fork bases can be absent from the lower chain.
                self.upper_delta_from_base(mount, &base_record.path)?
            };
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
            prepared.push(PreparedMount {
                source: mount.clone(), target: target_mount.clone(), delta, redirects, source_maps,
            });
        }
        if preflight || !conflicts.is_empty() {
            let mut result = FilesystemResult::default();
            result.conflicts = conflicts;
            return Ok(result);
        }

        if overwrite && self.accept_layers(&target_environment, &prepared, target_mount)? {
            let mut result = FilesystemResult::default();
            result.confirmation.published = true;
            result.confirmation.refs_updated = true;
            return Ok(result);
        }
        let safe_root = target_mount.map(|(pid, _)| SafeRoot::open(pid)).transpose()?;
        let journal_root = self
            .config
            .state_directory
            .join("replay-journal")
            .join(self.token());
        let mut journal = ReplayJournal::new(journal_root)?;
        for PreparedMount { source: mount, target: target_mount, delta, redirects, source_maps } in prepared {
            // Replay supports rollback, but concurrent readers can see intermediate writes.
            let applied = (|| {
                let mount_root = safe_root.as_ref().map(|root| {
                    root.mount(&mount.target.to_string_lossy())
                }).transpose()?;
                let replay_root = mount_root.as_ref().map_or(ReplayRoot::Upper(&target_mount.upper), ReplayRoot::Mount);
                replay_delta(&replay_root, &delta, &redirects, &source_maps, &mut journal, &target_mount.upper)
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
        result.confirmation.metadata_durable = false;
        result.confirmation.refs_updated = false;
        Ok(result)
    }
}
