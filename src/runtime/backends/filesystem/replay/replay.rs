
use std::collections::BTreeSet;
use std::ffi::CString;
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};

use super::super::copy::{clone_upper, copy_file, copy_overlay_xattrs, reflink_file, set_times};
use super::super::layer::*;
use super::super::merge::source_content_source;
use super::super::util::*;
use super::safe_root::SafeRoot;
use crate::runtime::backend::BackendError;

const COPY_WARNING_BYTES: u64 = 64 * 1024 * 1024;

struct JournalEntry {
    upper: PathBuf,
    relative: String,
    backup: Option<PathBuf>,
}

pub(crate) struct ReplayJournal {
    root: PathBuf,
    entries: Vec<JournalEntry>,
    seen: BTreeSet<(PathBuf, String)>,
    copy_warnings: usize,
}

impl ReplayJournal {
    pub(crate) fn new(root: PathBuf) -> Result<Self, BackendError> {
        reset_dir(&root)?;
        fs::create_dir_all(root.join("backups")).map_err(error)?;
        Ok(Self {
            root,
            entries: Vec::new(),
            seen: BTreeSet::new(),
            copy_warnings: 0,
        })
    }

    fn record(&mut self, upper: &Path, relative: &str) -> Result<(), BackendError> {
        let key = (upper.to_path_buf(), relative.to_string());
        if self.seen.contains(&key) || ancestors(relative).into_iter().any(|parent| self.seen.contains(&(upper.to_path_buf(), parent))) {
            return Ok(());
        }
        let target = replay_path(upper, relative)?;
        let backup = if path_exists(&target) {
            let backup = self
                .root
                .join("backups")
                .join(self.entries.len().to_string());
            backup_node(&target, &backup, &mut self.copy_warnings)?;
            Some(backup)
        } else {
            None
        };
        self.seen.insert(key);
        self.entries.push(JournalEntry {
            upper: upper.to_path_buf(),
            relative: relative.to_string(),
            backup,
        });
        Ok(())
    }

    pub(crate) fn rollback(mut self) -> (Vec<String>, usize) {
        let mut failures = Vec::new();
        for entry in self.entries.drain(..).rev() {
            let target = match replay_path(&entry.upper, &entry.relative) {
                Ok(target) => target,
                Err(error) => {
                    failures.push(format!("{}: {error}", entry.relative));
                    continue;
                }
            };
            if let Err(error) = remove_visible(&target) {
                failures.push(format!("{}: {error}", entry.relative));
                continue;
            }
            if let Some(backup) = entry.backup
                && let Err(error) = backup_node(&backup, &target, &mut 0)
            {
                failures.push(format!("{}: {error}", entry.relative));
            }
        }
        if failures.is_empty() {
            let _ = remove_directory_force(&self.root);
        }
        (failures, self.copy_warnings)
    }

    pub(crate) fn cleanup(self) {
        let _ = remove_directory_force(&self.root);
    }
}

fn replay_path(upper: &Path, path: &str) -> Result<PathBuf, BackendError> {
    let target = safe_join(upper, path)?;
    for parent in ancestors(path).into_iter().rev() {
        match fs::symlink_metadata(upper.join(&parent)) {
            Ok(metadata) if !metadata.is_dir() => return Err(BackendError::new(format!("invalid replay ancestor {parent}"))),
            Ok(_) => {},
            Err(error) if error.kind() == io::ErrorKind::NotFound => break,
            Err(value) => return Err(error(value)),
        }
    }
    Ok(target)
}

fn backup_node(
    source: &Path,
    target: &Path,
    copy_warnings: &mut usize,
) -> Result<(), BackendError> {
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent).map_err(error)?;
    }
    let metadata = fs::symlink_metadata(source).map_err(error)?;
    let file_type = metadata.file_type();
    if file_type.is_dir() {
        clone_upper(source, target, true)?;
        fs::set_permissions(target, fs::Permissions::from_mode(metadata.mode() & 0o7777)).map_err(error)?;
        copy_overlay_xattrs(source, target)?;
        set_times(target, &metadata)
    } else if file_type.is_symlink() {
        let link = fs::read_link(source).map_err(error)?;
        symlink(link, target).map_err(error)?;
        set_times(target, &metadata)
    } else if file_type.is_char_device() && metadata.rdev() == 0 {
        let c_path = CString::new(target.as_os_str().as_bytes())
            .map_err(|_| BackendError::new("invalid whiteout path"))?;
        if unsafe {
            libc::mknod(
                c_path.as_ptr(),
                libc::S_IFCHR | (metadata.mode() & 0o7777),
                libc::makedev(0, 0),
            )
        } != 0
        {
            return Err(error(io::Error::last_os_error()));
        }
        fs::set_permissions(target, fs::Permissions::from_mode(metadata.mode() & 0o7777))
            .map_err(error)
    } else if file_type.is_file() {
        let cloned = reflink_file(source, target).is_ok();
        if !cloned {
            if metadata.size() > COPY_WARNING_BYTES {
                *copy_warnings += 1;
                eprintln!(
                    "filesystem: accept rollback backup copied {} bytes without reflink: {}",
                    metadata.size(),
                    source.display()
                );
            }
            copy_file(source, target)?;
        }
        fs::set_permissions(target, fs::Permissions::from_mode(metadata.mode() & 0o7777))
            .map_err(error)?;
        copy_overlay_xattrs(source, target)?;
        set_times(target, &metadata)
    } else {
        let c_path = CString::new(target.as_os_str().as_bytes())
            .map_err(|_| BackendError::new("invalid special file path"))?;
        if unsafe { libc::mknod(c_path.as_ptr(), metadata.mode(), metadata.rdev()) } != 0 {
            return Err(error(io::Error::last_os_error()));
        }
        set_times(target, &metadata)
    }
}

pub(crate) fn remove_visible(path: &Path) -> Result<(), BackendError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() => remove_directory_force(path),
        Ok(_) => {
            fs::remove_file(path).map_err(error)?;
            Ok(())
        }
        Err(value) if value.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(value) => Err(error(value)),
    }
}

pub(crate) enum ReplayRoot<'a> {
    Mount(&'a SafeRoot),
    Upper(&'a Path),
}

pub(crate) fn replay_delta(
    root: &ReplayRoot<'_>,
    delta: &View,
    redirects: &[(String, String)],
    source_maps: &[View],
    journal: &mut ReplayJournal,
    target_upper: &Path,
) -> Result<(), BackendError> {
    let mut apply = |path: &str, node: &Node| -> Result<(), BackendError> {
        for parent in ancestors(path).into_iter().rev() {
            if !path_exists(&target_upper.join(&parent)) {
                journal.record(target_upper, &parent)?;
                break;
            }
        }
        let target = replay_path(target_upper, path)?;
        let unchanged_directory = node.kind == NodeKind::Dir && !node.opaque
            && fs::symlink_metadata(target).is_ok_and(|metadata| metadata.is_dir());
        if !unchanged_directory {
            journal.record(target_upper, path)?;
        }
        match replay_node(root, path, node, source_maps) {
            Ok(_) => Ok(()),
            Err(value) => Err(BackendError::new(format!(
                "replay failed at {path}: {value}"
            ))),
        }
    };
    let run = (|| -> Result<(), BackendError> {
        let mut paths: Vec<(&String, &Node)> = delta.iter().collect();
        paths.sort_by_key(|(path, _)| path.len());
        for (path, node) in paths {
            apply(path, node)?;
        }
        for (old, new) in redirects {
            apply(old, &whiteout_node())?;
            let mut renamed: BTreeSet<String> = BTreeSet::new();
            let old_prefix = format!("{old}/");
            let new_prefix = format!("{new}/");
            for map in source_maps {
                for key in map.keys() {
                    if key == old {
                        renamed.insert(new.clone());
                    } else if key.starts_with(&old_prefix) {
                        renamed.insert(format!("{new_prefix}{}", &key[old_prefix.len()..]));
                    } else if key == new || key.starts_with(&new_prefix) {
                        renamed.insert(key.clone());
                    }
                }
            }
            let mut renamed: Vec<String> = renamed.into_iter().collect();
            renamed.sort_by_key(|path| path.len());
            for path in renamed {
                if let Some(node) = resolve_node(source_maps, &path) {
                    apply(&path, &node)?;
                }
            }
        }
        Ok(())
    })();
    run
}

pub(crate) fn replay_node(
    root: &ReplayRoot<'_>,
    path: &str,
    node: &Node,
    source_maps: &[View],
) -> Result<(), BackendError> {
    match root {
        ReplayRoot::Upper(upper) => {
            let target = replay_path(upper, path)?;
            let mut ownership = (node.uid, node.gid);
            if node.opaque || node.kind != NodeKind::Dir {
                // Replace raw upper entries so old OverlayFS metadata does not survive replay.
                if node.kind == NodeKind::File
                    && let Ok(metadata) = fs::symlink_metadata(&target)
                    && metadata.is_file()
                    && !has_overlay_xattr(&target, "whiteout")
                {
                    ownership = (metadata.uid(), metadata.gid());
                }
                remove_visible(&target)?;
            }
            if node.kind == NodeKind::Whiteout {
                return create_whiteout(upper, path);
            }
            apply_node(&SafeRoot::open_path(upper)?, path, node, source_maps, ownership)?;
            if node.opaque {
                set_xattr(&target, "trusted.overlay.opaque", b"y")?;
            }
            Ok(())
        }
        ReplayRoot::Mount(root) => {
            if node.opaque {
                root.remove(path)?;
            }
            apply_node(root, path, node, source_maps, (node.uid, node.gid))
        }
    }
}

fn apply_node(
    root: &SafeRoot,
    path: &str,
    node: &Node,
    source_maps: &[View],
    (uid, gid): (u32, u32),
) -> Result<(), BackendError> {
    match &node.kind {
        NodeKind::Whiteout => root.remove(path),
        NodeKind::Dir => root.mkdir(path, node.mode, uid, gid),
        NodeKind::File => {
            let source = if node.metacopy {
                source_content_source(source_maps, path)
            } else {
                node.source.clone()
            }
            .ok_or_else(|| BackendError::new(format!("no content source for {path}")))?;
            root.write_file(path, &source, node.mode, uid, gid)
        }
        NodeKind::Symlink(link) => {
            root.remove(path)?;
            root.symlink(path, link, uid, gid)
        }
        NodeKind::Other(kind) => Err(BackendError::new(format!(
            "cannot replay special file {path} (mode 0o{kind:o})"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assign_alternate_owner(path: &Path) {
        let owner = if unsafe { libc::geteuid() } == 0 {
            std::os::unix::fs::lchown(path, Some(65534), Some(65534))
        } else if let Some(group) = rustix::process::getgroups()
            .unwrap()
            .into_iter()
            .find(|group| *group != rustix::process::getegid())
        {
            std::os::unix::fs::lchown(path, None, Some(group.as_raw()))
        } else {
            Ok(())
        };
        if let Err(error) = owner {
            // A rootless user namespace may not map the alternate owner.
            assert!(matches!(error.raw_os_error(), Some(libc::EINVAL | libc::EPERM)), "{error}");
        }
    }

    #[test]
    fn replay_preserves_new_file_and_symlink_ownership_without_changing_existing_file_owner() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        let target = temp.path().join("target");
        fs::create_dir(&source).unwrap();
        fs::write(source.join("new-file"), "candidate contents").unwrap();
        fs::write(source.join("existing-file"), "updated contents").unwrap();
        symlink("existing-file", source.join("link")).unwrap();
        let names = ["existing-file", "new-file", "link"];
        for name in names {
            assign_alternate_owner(&source.join(name));
        }
        let delta = read_layer(&source).unwrap();
        let owner = |path: &Path| {
            let metadata = fs::symlink_metadata(path).unwrap();
            (metadata.uid(), metadata.gid())
        };
        let mut results = Vec::new();
        let mut expected = Vec::new();
        for mounted in [true, false] {
            fs::create_dir(&target).unwrap();
            fs::write(target.join("existing-file"), "authority contents").unwrap();
            expected.extend([
                owner(&target.join("existing-file")),
                owner(&source.join("new-file")),
                owner(&source.join("link")),
            ]);
            let safe = SafeRoot::open_path(&target).unwrap();
            let root = if mounted {
                ReplayRoot::Mount(&safe)
            } else {
                ReplayRoot::Upper(&target)
            };
            let mut journal = ReplayJournal::new(temp.path().join("journal")).unwrap();
            replay_delta(&root, &delta, &[], &[], &mut journal, &target).unwrap();
            results.extend(names.map(|name| owner(&target.join(name))));
            assert_eq!(
                fs::read_to_string(target.join("new-file")).unwrap(),
                "candidate contents",
            );
            assert_eq!(
                fs::read_to_string(target.join("existing-file")).unwrap(),
                "updated contents",
            );
            assert_eq!(
                fs::read_link(target.join("link")).unwrap(),
                Path::new("existing-file"),
            );
            journal.cleanup();
            fs::remove_dir_all(&target).unwrap();
        }
        assert_eq!(
            results, expected,
            "owners in existing-file/new-file/link order, first mounted then offline",
        );
    }

    #[test]
    fn replay_new_directory_preserves_source_ownership_and_mode() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        let target = temp.path().join("target");
        fs::create_dir(&source).unwrap();
        fs::create_dir(&target).unwrap();
        let name = "pytest-of-root";
        let directory = source.join(name);
        fs::create_dir(&directory).unwrap();
        assign_alternate_owner(&directory);
        // mkdir does not preserve the setgid bit from the source directory's mode.
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o2700)).unwrap();
        let source_metadata = fs::metadata(&directory).unwrap();
        let delta = read_layer(&source).unwrap();
        let mounted = SafeRoot::open(std::process::id())
            .unwrap()
            .mount(target.to_str().unwrap())
            .unwrap();
        for root in [ReplayRoot::Mount(&mounted), ReplayRoot::Upper(&target)] {
            let mut journal = ReplayJournal::new(temp.path().join("journal")).unwrap();
            replay_delta(&root, &delta, &[], &[], &mut journal, &target).unwrap();
            let result = fs::metadata(target.join(name)).unwrap();
            assert_eq!(
                (result.uid(), result.gid(), result.mode()),
                (source_metadata.uid(), source_metadata.gid(), source_metadata.mode()),
            );
            journal.cleanup();
            fs::remove_dir(target.join(name)).unwrap();
        }
    }
}
