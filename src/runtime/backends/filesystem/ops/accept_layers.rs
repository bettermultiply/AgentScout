use super::*;
use std::os::unix::fs::PermissionsExt;

const ACCEPT_BYTES: u64 = 16 * 1024 * 1024;
pub(in crate::runtime::backends::filesystem) const ACCEPT_FILES: usize = 256;
pub(in crate::runtime::backends::filesystem) const ACCEPT_LOWER_DEPTH: usize = 4;

pub(super) struct PreparedMount {
    pub source: MountUnit,
    pub target: MountUnit,
    pub delta: View,
    pub redirects: Vec<(String, String)>,
    pub source_maps: Vec<View>,
}

// These entries are independent of the source overlay's lower stack and can
// be represented in a new upper without replay through the mounted view.
fn plain_metadata(path: &Path, metadata: &fs::Metadata) -> bool {
    let mut names = [0_u8; 256];
    let attributes = rustix::fs::llistxattr(path, names.as_mut_slice());
    metadata.uid() == rustix::process::geteuid().as_raw()
        && metadata.gid() == rustix::process::getegid().as_raw()
        && metadata.mode() & 0o7000 == 0
        // The kernel assigns a fresh overlay UUID when the new upper mounts.
        && attributes.is_ok_and(|len| matches!(&names[..len], b"" | b"user.overlay.uuid\0" | b"trusted.overlay.uuid\0"))
}

fn plain(node: &Node) -> bool {
    !node.opaque
        && node.redirect.is_none()
        && !node.metacopy
        && matches!(node.kind, NodeKind::Dir | NodeKind::File)
        && node.source.as_ref().is_some_and(|path| {
            fs::symlink_metadata(path).is_ok_and(|metadata| {
                (node.kind == NodeKind::Dir || metadata.nlink() == 1)
                    && plain_metadata(path, &metadata)
            })
        })
}

fn stage(view: &View, upper: &Path) -> Result<(), BackendError> {
    for (path, node) in view.iter().rev() {
        let target = safe_join(upper, path)?;
        if node.kind == NodeKind::Dir {
            fs::create_dir_all(&target).map_err(error)?;
        } else {
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent).map_err(error)?;
            }
            let source = node
                .source
                .as_ref()
                .ok_or_else(|| BackendError::new("missing accept file source"))?;
            if node.size == 0 {
                fs::File::create(&target).map_err(error)?;
            } else {
                reflink_file(source, &target).map_err(error)?;
            }
        }
        fs::set_permissions(&target, fs::Permissions::from_mode(node.mode & 0o7777))
            .map_err(error)?;
        if let Some(source) = &node.source {
            set_times(&target, &fs::symlink_metadata(source).map_err(error)?)?;
        }
    }
    Ok(())
}

impl FilesystemBackend {
    pub(super) fn accept_layers(
        &self,
        target: &Environment,
        prepared: &[PreparedMount],
        holder: Option<(u32, u64)>,
    ) -> Result<bool, BackendError> {
        if self.fork_cost == ForkCost::Copy || !self.state_overlap_mounts().is_empty() {
            return Ok(false);
        }
        let (files, bytes) = prepared
            .iter()
            .flat_map(|mount| mount.delta.values())
            .filter(|node| node.kind == NodeKind::File)
            .fold((0, 0_u64), |(files, bytes), node| {
                (files + 1, bytes.saturating_add(node.size))
            });
        let large = files >= ACCEPT_FILES || bytes >= ACCEPT_BYTES;
        if !large
            && !prepared.iter().any(|entry| {
                !entry.delta.is_empty() && entry.target.lower.len() >= ACCEPT_LOWER_DEPTH
            })
        {
            return Ok(false);
        }
        let mut plans = Vec::new();
        let base = {
            let state = self.lock()?;
            target
                .base_snapshot_id
                .as_ref()
                .and_then(|id| state.snapshots.get(id))
                .cloned()
        };
        for entry in prepared.iter().filter(|entry| !entry.delta.is_empty()) {
            let mount = &entry.target;
            let flatten = !large || mount.lower.len() >= ACCEPT_LOWER_DEPTH;
            let root = fs::symlink_metadata(&mount.upper).map_err(error)?;
            if !entry.redirects.is_empty()
                || !entry.delta.values().all(plain)
                || !plain_metadata(&mount.upper, &root)
            {
                return Ok(false);
            }
            let mut lower = mount.lower.clone();
            // Keep the incoming stack available for this branch's own later
            // acceptance, including branches whose fork-base upper was empty.
            let preserved = if let Some(base) = &base {
                let layers = Self::snapshot_mount_layers(base, mount);
                if !lower.starts_with(&layers) {
                    return Ok(false);
                }
                layers.len()
            } else {
                0
            };
            let mut delta = entry.delta.clone();
            let directories: BTreeSet<_> = entry
                .delta
                .iter()
                .flat_map(|(path, node)| {
                    ancestors(path)
                        .into_iter()
                        .chain((node.kind == NodeKind::Dir).then(|| path.clone()))
                })
                .collect();
            for path in directories {
                let existing = resolve_path_in_environment(mount, &path)?;
                let existing = match existing {
                    Some(node) => Some(node),
                    None => layer_node_at(mount.base.as_deref().unwrap_or(&mount.target), &path)?,
                };
                if let Some(existing) = existing {
                    if existing.kind != NodeKind::Dir || !plain(&existing) {
                        return Ok(false);
                    }
                    // Replay leaves an existing directory's mode alone.
                    delta
                        .entry(path)
                        .and_modify(|node| node.mode = existing.mode)
                        .or_insert(existing);
                } else if !delta.contains_key(&path) {
                    return Ok(false);
                }
            }
            if flatten {
                let mut view = View::new();
                for layer in lower
                    .drain(preserved..)
                    .map(|layer| mount.layer_upper(&layer))
                    .chain([mount.upper.clone()])
                {
                    let current = read_layer_if_exists(&layer)?;
                    if !current.values().all(plain) || !merge_plain(&mut view, current) {
                        return Ok(false);
                    }
                }
                if !merge_plain(&mut view, delta) {
                    return Ok(false);
                }
                delta = view;
            } else {
                for (path, node) in &entry.delta {
                    // A replacement can mask lower entries or drop target metadata.
                    if let Some(existing) = resolve_path_in_environment(mount, path)?
                        && (existing.kind != node.kind || !plain(&existing))
                    {
                        return Ok(false);
                    }
                }
                if !upper_is_empty(&mount.upper) {
                    let old_root = mount
                        .upper
                        .ancestors()
                        .nth(Path::new(&mount.layer_key).components().count() + 1)
                        .ok_or_else(|| {
                            BackendError::new("accept target upper has no layer root")
                        })?;
                    lower.push(old_root.to_path_buf());
                }
            }
            plans.push((mount.target.clone(), lower, delta, root.permissions()));
        }
        if plans.is_empty() {
            return Ok(false);
        }
        let launch = if let Some((pid, _)) = holder {
            let Some(launch) = self
                .launches
                .lock()
                .map_err(error)?
                .get(&target.id)
                .map(|(launch, _)| launch.clone())
            else {
                return Ok(false);
            };
            // The Runtime has frozen the holder and drained command admissions.
            // Keep its namespace when any process still depends on it.
            let idle = fs::read_dir(format!("/proc/{pid}/task")).is_ok_and(|tasks| {
                tasks.into_iter().all(|task| {
                    task.is_ok_and(|task| {
                        fs::read_to_string(task.path().join("children"))
                            .is_ok_and(|children| children.trim().is_empty())
                    })
                })
            });
            if !idle {
                return Ok(false);
            }
            Some(launch)
        } else {
            None
        };
        let mut next = target.clone();
        next.root = self
            .environments_root()
            .join(format!("accept-{}", self.token()));
        let staged = (|| {
            for (path, lower, delta, permissions) in plans {
                let mount = next
                    .mounts
                    .get_mut(&path.display().to_string())
                    .ok_or_else(|| BackendError::new("accept target mount disappeared"))?;
                let volume = next.root.join(&mount.layer_key);
                if mount.volume_is_subvolume {
                    let parent = volume
                        .parent()
                        .ok_or_else(|| BackendError::new("missing accept volume parent"))?;
                    fs::create_dir_all(parent).map_err(error)?;
                    self.btrfs_create(&volume)?;
                }
                mount.upper = volume.join("upper");
                mount.work = volume.join("work");
                mount.lower = lower;
                Self::prepare_mount_dirs(std::slice::from_ref(mount))?;
                stage(&delta, &mount.upper)?;
                fs::set_permissions(&mount.upper, permissions).map_err(error)?;
            }
            Ok::<_, BackendError>(())
        })();
        if let Err(failure) = staged {
            eprintln!("filesystem: accept layer staging fell back to replay: {failure}");
            self.retire_path(&next.root)?;
            return Ok(false);
        }
        if let Some(launch) = launch
            && let Err(mut failure) = self.replace_suspended_holder(target, &next, &launch)
        {
            // Keep staging available for cleanup if the failed holder might still use it.
            if !failure.is_partial()
                && let Err(cleanup) = self.retire_path(&next.root)
            {
                failure.add_cleanup_failure("filesystem", cleanup.to_string());
            }
            // A restarted holder has a different namespace identity. Do not replay
            // using the old receipt even when the original generation was restored.
            return Err(failure);
        }
        let mut state = self.lock()?;
        self.retain_retired_root(&mut state, &target.root)?;
        state.environments.insert(next.id.clone(), next);
        let garbage = self.refresh_references(&mut state)?;
        drop(state);
        if let Err(failure) = self.schedule_gc(garbage) {
            eprintln!("filesystem: accept published; deferred layer cleanup: {failure}");
        }
        Ok(true)
    }
}

fn merge_plain(view: &mut View, newer: View) -> bool {
    for (path, node) in newer {
        // A file/dir replacement can mask host descendants across layers.
        // Leave that operation to replay rather than changing its visibility.
        if view.get(&path).is_some_and(|old| old.kind != node.kind) {
            return false;
        }
        view.insert(path, node);
    }
    true
}
