use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;

use super::*;

pub(crate) const COMPACT_SOFT_DEPTH: usize = 16;
pub(crate) const COMPACT_HARD_DEPTH: usize = 64;

#[derive(Clone, Debug)]
pub(crate) struct CompactionResult {
    pub(crate) inputs: BTreeMap<String, Vec<PathBuf>>,
    pub(crate) snapshot_id: String,
    pub(crate) layer_path: PathBuf,
}

pub(crate) enum CompactionSlot {
    Running { pinned: BTreeSet<PathBuf> },
    Ready(CompactionResult),
}

pub(crate) struct CompactionManager {
    slots: Mutex<HashMap<String, CompactionSlot>>,
    cv: Condvar,
}

impl CompactionManager {
    pub(crate) fn new() -> Self {
        Self {
            slots: Mutex::new(HashMap::new()),
            cv: Condvar::new(),
        }
    }

    pub(crate) fn pinned_tokens(
        &self,
        path_to_id: &HashMap<PathBuf, String>,
    ) -> Vec<(String, String)> {
        let slots = self
            .slots
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut tokens = Vec::new();
        for (env_id, slot) in slots.iter() {
            match slot {
                CompactionSlot::Running { pinned } => {
                    for layer in pinned {
                        for (path, id) in path_to_id {
                            if layer.starts_with(path) {
                                tokens.push((id.clone(), format!("compaction:{env_id}:input")));
                            }
                        }
                    }
                }
                CompactionSlot::Ready(result) => {
                    tokens.push((
                        result.snapshot_id.clone(),
                        format!("compaction:{env_id}:ready"),
                    ));
                }
            }
        }
        tokens
    }

    pub(crate) fn take_ready(&self, env_id: &str) -> Option<CompactionResult> {
        let mut slots = self
            .slots
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if matches!(slots.get(env_id), Some(CompactionSlot::Ready(_))) {
            match slots.remove(env_id) {
                Some(CompactionSlot::Ready(result)) => Some(result),
                _ => None,
            }
        } else {
            None
        }
    }

    pub(crate) fn wait_and_take_ready(&self, env_id: &str) -> Option<CompactionResult> {
        let mut slots = self
            .slots
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        while matches!(slots.get(env_id), Some(CompactionSlot::Running { .. })) {
            slots = self
                .cv
                .wait(slots)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
        if matches!(slots.get(env_id), Some(CompactionSlot::Ready(_))) {
            match slots.remove(env_id) {
                Some(CompactionSlot::Ready(result)) => Some(result),
                _ => None,
            }
        } else {
            None
        }
    }

    pub(crate) fn try_begin(&self, env_id: &str, pinned: BTreeSet<PathBuf>) -> bool {
        let mut slots = self
            .slots
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if slots.contains_key(env_id) {
            return false;
        }
        slots.insert(env_id.to_string(), CompactionSlot::Running { pinned });
        true
    }

    pub(crate) fn finish_ready(&self, env_id: &str, result: CompactionResult) {
        let mut slots = self
            .slots
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        slots.insert(env_id.to_string(), CompactionSlot::Ready(result));
        self.cv.notify_all();
    }

    pub(crate) fn finish_aborted(&self, env_id: &str) {
        let mut slots = self
            .slots
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if matches!(slots.get(env_id), Some(CompactionSlot::Running { .. })) {
            slots.remove(env_id);
        }
        self.cv.notify_all();
    }

    pub(crate) fn wait_all(&self) {
        let mut slots = self
            .slots
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        while slots
            .values()
            .any(|slot| matches!(slot, CompactionSlot::Running { .. }))
        {
            slots = self
                .cv
                .wait(slots)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
    }
}

#[derive(Debug, Eq, PartialEq)]
pub(crate) enum CompactionSkip {
    Redirect,
    Metacopy,
}

fn is_whiteout(path: &Path, metadata: &fs::Metadata) -> bool {
    (metadata.file_type().is_char_device() && metadata.rdev() == 0)
        || has_overlay_xattr(path, "whiteout")
}

fn is_opaque_dir(path: &Path) -> bool {
    overlay_xattr(path, "opaque")
        .map(|value| value == b"y" || value == b"Y")
        .unwrap_or(false)
}

fn remove_entry_force(path: &Path) -> Result<(), BackendError> {
    let Ok(metadata) = fs::symlink_metadata(path) else {
        return Ok(());
    };
    if metadata.file_type().is_dir() {
        remove_directory_force(path)
    } else {
        fs::remove_file(path).map_err(error)
    }
}

fn mark_opaque_dir(path: &Path) -> Result<(), BackendError> {
    if set_xattr(path, "user.overlay.opaque", b"y").is_ok() {
        return Ok(());
    }
    let _ = set_xattr(path, "trusted.overlay.opaque", b"y");
    Ok(())
}

fn replay_dir(source: &Path, target: &Path) -> Result<Result<(), CompactionSkip>, BackendError> {
    fs::create_dir_all(target).map_err(error)?;
    let mut entries: Vec<_> = fs::read_dir(source)
        .map_err(error)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(error)?;
    entries.sort_by_key(|entry| entry.file_name());

    for entry in entries {
        let from = entry.path();
        let to = target.join(entry.file_name());
        let metadata = fs::symlink_metadata(&from).map_err(error)?;
        let file_type = metadata.file_type();

        if is_whiteout(&from, &metadata) {
            remove_entry_force(&to)?;
            let rel = entry.file_name();
            let rel = rel
                .to_str()
                .ok_or_else(|| BackendError::new("non-UTF-8 whiteout entry"))?;
            create_whiteout(target, rel)?;
            continue;
        }

        if file_type.is_dir() {
            if overlay_xattr(&from, "redirect").is_some() {
                return Ok(Err(CompactionSkip::Redirect));
            }
            let source_opaque = is_opaque_dir(&from);
            let existing = fs::symlink_metadata(&to).ok();
            let replaced_non_dir = existing
                .as_ref()
                .is_some_and(|meta| !meta.file_type().is_dir() || is_whiteout(&to, meta));

            if source_opaque || replaced_non_dir {
                remove_entry_force(&to)?;
                fs::create_dir_all(&to).map_err(error)?;
            } else if let Some(meta) = &existing
                && (meta.mode() & 0o700) != 0o700
            {
                fs::set_permissions(&to, fs::Permissions::from_mode((meta.mode() & 0o7777) | 0o700))
                    .map_err(error)?;
            }

            if let Err(skip) = replay_dir(&from, &to)? {
                return Ok(Err(skip));
            }

            fs::set_permissions(&to, fs::Permissions::from_mode(metadata.mode() & 0o7777))
                .map_err(error)?;
            copy_overlay_xattrs(&from, &to)?;
            if source_opaque || replaced_non_dir {
                mark_opaque_dir(&to)?;
            }
            set_times(&to, &metadata)?;
        } else if file_type.is_file() {
            if has_overlay_xattr(&from, "metacopy") {
                return Ok(Err(CompactionSkip::Metacopy));
            }
            remove_entry_force(&to)?;
            // Frozen lower layers and the compacted output are both immutable, so hard links
            // share inodes without risking cross-layer write contamination.
            if fs::hard_link(&from, &to).is_err() {
                fs::copy(&from, &to).map_err(error)?;
                fs::set_permissions(&to, fs::Permissions::from_mode(metadata.mode() & 0o7777))
                    .map_err(error)?;
                copy_overlay_xattrs(&from, &to)?;
                set_times(&to, &metadata)?;
            }
        } else if file_type.is_symlink() {
            remove_entry_force(&to)?;
            let link = fs::read_link(&from).map_err(error)?;
            symlink(link, &to).map_err(error)?;
            set_times(&to, &metadata)?;
        } else {
            remove_entry_force(&to)?;
            let c_path = std::ffi::CString::new(to.as_os_str().as_bytes())
                .map_err(|_| BackendError::new("invalid special file path"))?;
            if unsafe { libc::mknod(c_path.as_ptr(), metadata.mode(), metadata.rdev()) } != 0 {
                return Err(error(std::io::Error::last_os_error()));
            }
            fs::set_permissions(&to, fs::Permissions::from_mode(metadata.mode() & 0o7777))
                .map_err(error)?;
            set_times(&to, &metadata)?;
        }
    }

    Ok(Ok(()))
}

/// Merge immutable overlay upper layers in bottom-to-top order into `target_upper`.
pub(crate) fn compact_layers(
    layer_uppers: &[PathBuf],
    target_upper: &Path,
) -> Result<Result<(), CompactionSkip>, BackendError> {
    fs::create_dir_all(target_upper).map_err(error)?;
    for upper in layer_uppers {
        if !path_exists(upper) {
            continue;
        }
        if let Err(skip) = replay_dir(upper, target_upper)? {
            return Ok(Err(skip));
        }
    }
    Ok(Ok(()))
}

pub(crate) fn splice_compacted_layers(
    mounts: &mut BTreeMap<String, MountUnit>,
    result: &CompactionResult,
) -> bool {
    let mut positions = Vec::with_capacity(result.inputs.len());
    for (key, slice) in &result.inputs {
        let Some(mount) = mounts.get(key) else {
            return false;
        };
        if slice.is_empty() || mount.lower.len() < slice.len() {
            return false;
        }
        let Some(pos) = mount
            .lower
            .windows(slice.len())
            .position(|window| window == slice.as_slice())
        else {
            return false;
        };
        positions.push((key.clone(), pos, slice.len()));
    }
    for (key, pos, len) in positions {
        if let Some(mount) = mounts.get_mut(&key) {
            mount
                .lower
                .splice(pos..pos + len, std::iter::once(result.layer_path.clone()));
        }
    }
    true
}

pub(crate) fn select_compaction_plan(
    environment: &Environment,
    active_mark_paths: &BTreeSet<PathBuf>,
) -> Option<Vec<(String, String, Vec<PathBuf>)>> {
    let needs_compaction = environment
        .mounts
        .values()
        .any(|mount| mount.lower.len() >= COMPACT_SOFT_DEPTH);
    if !needs_compaction {
        return None;
    }
    let mut plan = Vec::new();
    for (key, mount) in &environment.mounts {
        let depth = mount.lower.len();
        if depth < 2 {
            continue;
        }
        let hard = depth >= COMPACT_HARD_DEPTH;
        let target_len = (depth / 2).max(2);
        let mut slice = Vec::with_capacity(target_len);
        for layer in mount.lower.iter().take(target_len) {
            if !hard && active_mark_paths.contains(layer) {
                break;
            }
            slice.push(layer.clone());
        }
        if slice.len() >= 2 {
            plan.push((key.clone(), mount.layer_key.clone(), slice));
        }
    }
    (!plan.is_empty()).then_some(plan)
}

impl FilesystemBackend {
    pub(super) fn apply_ready_compaction(
        &self,
        environment: &mut Environment,
        wait_if_hard: bool,
    ) -> bool {
        let needs_wait = wait_if_hard
            && environment
                .mounts
                .values()
                .any(|mount| mount.lower.len() >= COMPACT_HARD_DEPTH);
        let result = if needs_wait {
            self.compactions.wait_and_take_ready(&environment.id)
        } else {
            self.compactions.take_ready(&environment.id)
        };
        let Some(result) = result else {
            return false;
        };
        splice_compacted_layers(&mut environment.mounts, &result)
    }

    pub(super) fn maybe_spawn_compaction(
        &self,
        environment: &Environment,
        active_mark_paths: &BTreeSet<PathBuf>,
    ) {
        let Some(plan) = select_compaction_plan(environment, active_mark_paths) else {
            return;
        };
        let mut pinned = BTreeSet::new();
        for (_, _, slice) in &plan {
            pinned.extend(slice.iter().cloned());
        }
        if !self.compactions.try_begin(&environment.id, pinned) {
            return;
        }

        let env_id = environment.id.clone();
        let snapshot_id = format!("compact-{env_id}-{}", self.token());
        let layer_path = self.layer_path_for(&snapshot_id);
        let compactions = Arc::clone(&self.compactions);
        let state = Arc::clone(&self.state);

        let spawned = thread::Builder::new()
            .name("ascout-compact".into())
            .spawn(move || {
                let staging = staging_path(&layer_path);
                let mut inputs = BTreeMap::new();
                let outcome = (|| -> Result<bool, BackendError> {
                    fs::create_dir_all(&staging).map_err(error)?;
                    for (mount_key, layer_key, slice) in &plan {
                        let uppers: Vec<PathBuf> = slice
                            .iter()
                            .map(|layer| layer.join(layer_key).join("upper"))
                            .collect();
                        let target_upper = staging.join(layer_key).join("upper");
                        match compact_layers(&uppers, &target_upper)? {
                            Ok(()) => {
                                inputs.insert(mount_key.clone(), slice.clone());
                            }
                            Err(_) => return Ok(false),
                        }
                    }
                    finalize_staging(&staging, &layer_path)?;
                    Ok(true)
                })();

                match outcome {
                    Ok(true) => {
                        let record = SnapshotRecord {
                            snapshot_id: snapshot_id.clone(),
                            path: layer_path.clone(),
                            read_only: true,
                            lower: BTreeMap::new(),
                            refs: BTreeSet::new(),
                        };
                        if let Ok(mut guard) = state.lock() {
                            guard.snapshots.insert(snapshot_id.clone(), record);
                            compactions.finish_ready(
                                &env_id,
                                CompactionResult {
                                    inputs,
                                    snapshot_id,
                                    layer_path,
                                },
                            );
                        } else {
                            let _ = remove_directory_force(&layer_path);
                            compactions.finish_aborted(&env_id);
                        }
                    }
                    Ok(false) | Err(_) => {
                        let _ = remove_directory_force(&staging);
                        compactions.finish_aborted(&env_id);
                    }
                }
            });

        if spawned.is_err() {
            self.compactions.finish_aborted(&environment.id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::MetadataExt;
    use tempfile::TempDir;

    #[test]
    fn compact_layers_merges_bottom_to_top_with_hardlinks_and_whiteouts() {
        let dir = TempDir::new().unwrap();
        let l1 = dir.path().join("l1");
        let l2 = dir.path().join("l2");
        let l3 = dir.path().join("l3");
        let out = dir.path().join("out");

        fs::create_dir_all(l1.join("dir_old")).unwrap();
        fs::write(l1.join("keep.txt"), "v1").unwrap();
        fs::write(l1.join("edit.txt"), "v1").unwrap();
        fs::write(l1.join("del.txt"), "gone").unwrap();
        fs::write(l1.join("dir_old/a.txt"), "old-a").unwrap();

        fs::create_dir_all(l2.join("dir_old")).unwrap();
        fs::write(l2.join("edit.txt"), "v2").unwrap();
        create_whiteout(&l2, "del.txt").unwrap();
        fs::write(l2.join("dir_old/b.txt"), "new-b").unwrap();
        mark_opaque_dir(&l2.join("dir_old")).unwrap();

        fs::create_dir_all(&l3).unwrap();
        create_whiteout(&l3, "host_del.txt").unwrap();
        fs::write(l3.join("fresh.txt"), "v3").unwrap();

        let res = compact_layers(&[l1.clone(), l2.clone(), l3.clone()], &out).unwrap();
        assert_eq!(res, Ok(()));

        assert_eq!(fs::read_to_string(out.join("keep.txt")).unwrap(), "v1");
        assert_eq!(
            fs::symlink_metadata(out.join("keep.txt")).unwrap().ino(),
            fs::symlink_metadata(l1.join("keep.txt")).unwrap().ino()
        );
        assert_eq!(fs::read_to_string(out.join("edit.txt")).unwrap(), "v2");
        assert_eq!(
            fs::symlink_metadata(out.join("edit.txt")).unwrap().ino(),
            fs::symlink_metadata(l2.join("edit.txt")).unwrap().ino()
        );
        assert_eq!(fs::read_to_string(out.join("fresh.txt")).unwrap(), "v3");

        let del_meta = fs::symlink_metadata(out.join("del.txt")).unwrap();
        assert!(is_whiteout(&out.join("del.txt"), &del_meta));
        let host_del_meta = fs::symlink_metadata(out.join("host_del.txt")).unwrap();
        assert!(is_whiteout(&out.join("host_del.txt"), &host_del_meta));

        assert!(!out.join("dir_old/a.txt").exists());
        assert_eq!(
            fs::read_to_string(out.join("dir_old/b.txt")).unwrap(),
            "new-b"
        );
        assert!(is_opaque_dir(&out.join("dir_old")));

        fs::remove_dir_all(&l1).unwrap();
        fs::remove_dir_all(&l2).unwrap();
        fs::remove_dir_all(&l3).unwrap();
        assert_eq!(fs::read_to_string(out.join("keep.txt")).unwrap(), "v1");
        assert_eq!(fs::read_to_string(out.join("edit.txt")).unwrap(), "v2");
    }

    #[test]
    fn compact_layers_marks_dir_replacing_whiteout_as_opaque() {
        let dir = TempDir::new().unwrap();
        let l1 = dir.path().join("l1");
        let l2 = dir.path().join("l2");
        let out = dir.path().join("out");

        fs::create_dir_all(&l1).unwrap();
        create_whiteout(&l1, "reborn").unwrap();

        fs::create_dir_all(l2.join("reborn")).unwrap();
        fs::write(l2.join("reborn/child.txt"), "hi").unwrap();

        let res = compact_layers(&[l1, l2], &out).unwrap();
        assert_eq!(res, Ok(()));
        assert!(out.join("reborn").is_dir());
        assert!(is_opaque_dir(&out.join("reborn")));
        assert_eq!(
            fs::read_to_string(out.join("reborn/child.txt")).unwrap(),
            "hi"
        );
    }

    #[test]
    fn splice_compacted_layers_replaces_contiguous_subslice_atomically() {
        let l1 = PathBuf::from("/layers/1");
        let l2 = PathBuf::from("/layers/2");
        let l3 = PathBuf::from("/layers/3");
        let l4 = PathBuf::from("/layers/4");
        let merged = PathBuf::from("/layers/compact-1");

        let mut mounts = BTreeMap::new();
        mounts.insert(
            "/ws".to_string(),
            MountUnit {
                target: PathBuf::from("/ws"),
                base: None,
                publish: true,
                upper: PathBuf::from("/env/upper"),
                work: PathBuf::from("/env/work"),
                lower: vec![l1.clone(), l2.clone(), l3.clone(), l4.clone()],
                layer_key: "mounts/ws".to_string(),
                volume_is_subvolume: false,
            },
        );
        let result = CompactionResult {
            inputs: BTreeMap::from([("/ws".to_string(), vec![l1.clone(), l2.clone()])]),
            snapshot_id: "compact-1".to_string(),
            layer_path: merged.clone(),
        };
        assert!(splice_compacted_layers(&mut mounts, &result));
        assert_eq!(mounts["/ws"].lower, vec![merged, l3, l4]);

        let stale = CompactionResult {
            inputs: BTreeMap::from([("/ws".to_string(), vec![l1, l2])]),
            snapshot_id: "compact-stale".to_string(),
            layer_path: PathBuf::from("/layers/compact-stale"),
        };
        assert!(!splice_compacted_layers(&mut mounts, &stale));
    }

    #[test]
    fn compact_layers_handles_readonly_directory_updates() {
        let dir = TempDir::new().unwrap();
        let l1 = dir.path().join("l1");
        let l2 = dir.path().join("l2");
        let out = dir.path().join("out");

        fs::create_dir_all(l1.join("ro")).unwrap();
        fs::write(l1.join("ro/a.txt"), "a").unwrap();
        fs::set_permissions(l1.join("ro"), fs::Permissions::from_mode(0o555)).unwrap();

        fs::create_dir_all(l2.join("ro")).unwrap();
        fs::write(l2.join("ro/b.txt"), "b").unwrap();
        fs::set_permissions(l2.join("ro"), fs::Permissions::from_mode(0o555)).unwrap();

        let res = compact_layers(&[l1.clone(), l2.clone()], &out).unwrap();
        assert_eq!(res, Ok(()));
        assert_eq!(fs::read_to_string(out.join("ro/a.txt")).unwrap(), "a");
        assert_eq!(fs::read_to_string(out.join("ro/b.txt")).unwrap(), "b");
        assert_eq!(
            fs::symlink_metadata(out.join("ro")).unwrap().mode() & 0o777,
            0o555
        );

        let _ = fs::set_permissions(l1.join("ro"), fs::Permissions::from_mode(0o755));
        let _ = fs::set_permissions(l2.join("ro"), fs::Permissions::from_mode(0o755));
        let _ = fs::set_permissions(out.join("ro"), fs::Permissions::from_mode(0o755));
    }
}
