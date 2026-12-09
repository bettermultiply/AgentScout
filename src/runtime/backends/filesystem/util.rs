
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};

use super::layer::View;
use crate::protocol::contract::PathScope;
use crate::runtime::backend::BackendError;

pub(super) fn error(value: impl std::fmt::Display) -> BackendError {
    BackendError::new(value.to_string())
}

pub(super) fn normalize_scopes(scope: &[PathScope]) -> Result<Vec<PathScope>, BackendError> {
    let mut scopes = Vec::new();
    for value in scope {
        if !scopes.contains(value) {
            scopes.push(*value);
        }
    }
    Ok(scopes)
}

pub(super) fn validate_component(id: &str) -> Result<(), BackendError> {
    if id.is_empty()
        || id == "."
        || id == ".."
        || id.contains('/')
        || id.contains('\\')
        || id.contains('\0')
    {
        return Err(BackendError::new(format!(
            "invalid filesystem identifier {id:?}"
        )));
    }
    Ok(())
}

pub(super) fn path_exists(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok()
}

pub(super) fn reset_dir(path: &Path) -> Result<(), BackendError> {
    if path_exists(path) {
        remove_directory_force(path)?;
    }
    fs::create_dir_all(path).map_err(error)
}

/// OverlayFS's mode-000 `work` child needs traversal permission before recursive deletion.
pub(super) fn remove_directory_force(path: &Path) -> Result<(), BackendError> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(value) if value.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(value) => return Err(error(value)),
    };
    if metadata.is_dir() {
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o700));
        match fs::read_dir(path) {
            Ok(entries) => {
                for entry in entries {
                    let entry = match entry {
                        Ok(entry) => entry,
                        Err(value) if value.kind() == std::io::ErrorKind::NotFound => continue,
                        Err(value) => return Err(error(value)),
                    };
                    remove_directory_force(&entry.path())?;
                }
            }
            Err(value) if value.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(value) => return Err(error(value)),
        }
        match fs::remove_dir(path) {
            Ok(()) => Ok(()),
            Err(value) if value.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(value) => Err(error(value)),
        }?;
    } else {
        match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(value) if value.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(value) => Err(error(value)),
        }?;
    }
    Ok(())
}

pub(super) fn ensure_overlay_disjoint(target: &Path, upper: &Path) -> Result<(), BackendError> {
    let target = fs::canonicalize(target).unwrap_or_else(|_| target.to_path_buf());
    let upper = fs::canonicalize(upper).unwrap_or_else(|_| upper.to_path_buf());
    if target == upper {
        return Err(BackendError::new(format!(
            "overlay upper {} must not be the mount target itself",
            upper.display()
        )));
    }
    Ok(())
}

pub(super) fn remove_path(btrfs: &Path, path: &Path, use_btrfs: bool) -> Result<(), BackendError> {
    remove_path_with_mode(btrfs, path, use_btrfs, use_btrfs)
}

/// Copy-up renames need upper and work to share `st_dev`. Each btrfs subvolume has its own.
pub(super) fn ensure_overlay_work(upper: &Path, work: &Path) -> Result<(), BackendError> {
    let upper_device = fs::metadata(upper).map_err(error)?.dev();
    let work_device = fs::metadata(work).map_err(error)?.dev();
    if upper_device != work_device {
        return Err(BackendError::new(format!(
            "overlay upper {} and work {} are on different filesystems or btrfs subvolumes; \
             copy-up rename would fail with EXDEV. Preserve this state directory and recreate \
             the environment with upper/work inside one volume subvolume; automatic migration \
             of the old upper-as-subvolume layout is not supported",
            upper.display(),
            work.display()
        )));
    }
    Ok(())
}

pub(super) fn remove_path_with_mode(
    btrfs: &Path,
    path: &Path,
    use_btrfs: bool,
    fast_delete: bool,
) -> Result<(), BackendError> {
    if !path_exists(path) {
        return Ok(());
    }
    let mut btrfs_failed = None;
    if use_btrfs && fast_delete {
        let output = Command::new(btrfs)
            .args([
                std::ffi::OsStr::new("subvolume"),
                std::ffi::OsStr::new("delete"),
                path.as_os_str(),
            ])
            .output()
            .map_err(error)?;
        if output.status.success() {
            return Ok(());
        }
        btrfs_failed = Some(String::from_utf8_lossy(&output.stderr).trim().to_string());
    }
    if path_exists(path) && use_btrfs {
        let _ = Command::new(btrfs)
            .args([
                std::ffi::OsStr::new("property"),
                std::ffi::OsStr::new("set"),
                path.as_os_str(),
                std::ffi::OsStr::new("ro"),
                std::ffi::OsStr::new("false"),
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    if path_exists(path) {
        if use_btrfs {
            remove_btrfs_tree(btrfs, path)?;
        } else {
            remove_directory_force(path)?;
        }
    }
    if path_exists(path) {
        return Err(BackendError::new(format!(
            "could not remove filesystem path {}: {}",
            path.display(),
            btrfs_failed.unwrap_or_else(|| "path still exists".to_string())
        )));
    }
    Ok(())
}

/// Btrfs subvolume roots require subvolume deletion before falling back to rmdir.
pub(super) fn remove_btrfs_tree(btrfs: &Path, path: &Path) -> Result<(), BackendError> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(value) if value.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(value) => return Err(error(value)),
    };
    if metadata.is_dir() {
        let _ = Command::new(btrfs)
            .args([
                std::ffi::OsStr::new("property"),
                std::ffi::OsStr::new("set"),
                path.as_os_str(),
                std::ffi::OsStr::new("ro"),
                std::ffi::OsStr::new("false"),
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o700));
        match fs::read_dir(path) {
            Ok(entries) => {
                for entry in entries {
                    let entry = entry.map_err(error)?;
                    remove_btrfs_tree(btrfs, &entry.path())?;
                }
            }
            Err(value) if value.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(value) => return Err(error(value)),
        }
        let _ = Command::new(btrfs)
            .args([
                std::ffi::OsStr::new("subvolume"),
                std::ffi::OsStr::new("delete"),
                path.as_os_str(),
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        match fs::remove_dir(path) {
            Ok(()) => Ok(()),
            Err(value) if value.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(value) => Err(error(value)),
        }
    } else {
        match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(value) if value.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(value) => Err(error(value)),
        }
    }
}

pub(crate) fn normalize_relative_path(value: &str) -> Result<String, BackendError> {
    let path = Path::new(value);
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(value) => normalized.push(value),
            Component::CurDir => {}
            Component::RootDir => {}
            Component::ParentDir | Component::Prefix(_) => {
                return Err(BackendError::new(format!(
                    "overlay redirect path is not relative: {value}"
                )));
            }
        }
    }
    Ok(normalized.to_string_lossy().into_owned())
}

pub(crate) fn remove_subtree(view: &mut View, path: &str) {
    view.remove(path);
    remove_children(view, path);
}

pub(crate) fn remove_children(view: &mut View, path: &str) {
    use std::ops::Bound;
    let mut prefix = String::with_capacity(path.len() + 1);
    prefix.push_str(path);
    prefix.push('/');
    let mut end = String::with_capacity(path.len() + 1);
    end.push_str(path);
    end.push('0');
    let keys: Vec<String> = view
        .range::<str, _>((Bound::Included(prefix.as_str()), Bound::Excluded(end.as_str())))
        .map(|(key, _)| key.clone())
        .collect();
    for key in keys {
        view.remove(&key);
    }
}

pub(crate) fn safe_join(root: &Path, relative: &str) -> Result<PathBuf, BackendError> {
    let path = Path::new(relative);
    if path
        .components()
        .any(|component| !matches!(component, Component::Normal(_)))
    {
        return Err(BackendError::new(format!(
            "unsafe filesystem relative path {relative:?}"
        )));
    }
    Ok(root.join(path))
}

pub(crate) fn short_hash(value: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(value.as_bytes());
    format!("{:x}", digest)[..16].to_string()
}

pub(crate) fn now_nanos() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|value| value.as_nanos())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::backends::filesystem::{Node, NodeKind};

    fn dummy_node(kind: NodeKind) -> Node {
        Node {
            mode: 0o644,
            size: 0,
            mtime_sec: 0,
            mtime_nsec: 0,
            inode: 0,
            kind,
            source: None,
            opaque: false,
            redirect: None,
            metacopy: false,
        }
    }

    #[test]
    fn remove_subtree_and_children_preserve_sibling_prefix_paths() {
        let mut view = View::new();
        for key in ["a", "a/1", "a/2", "a0", "a-1", "a/1/x"] {
            view.insert(key.to_string(), dummy_node(NodeKind::File));
        }
        remove_children(&mut view, "a");
        let remaining: Vec<_> = view.keys().cloned().collect();
        assert_eq!(remaining, vec!["a", "a-1", "a0"]);

        view.insert("a/1".to_string(), dummy_node(NodeKind::File));
        remove_subtree(&mut view, "a");
        let remaining: Vec<_> = view.keys().cloned().collect();
        assert_eq!(remaining, vec!["a-1", "a0"]);
    }

    #[test]
    #[ignore]
    fn bench_remove_children_range_vs_retain() {
        let mut base = View::new();
        for i in 0..10_000 {
            base.insert(format!("dir_{:02}/file_{:04}.rs", i / 100, i), dummy_node(NodeKind::File));
        }
        let targets: Vec<String> = (0..2000).map(|i| format!("dir_{:02}/file_{:04}.rs", i / 100, i)).collect();

        let mut legacy_view = base.clone();
        let t0 = std::time::Instant::now();
        for path in &targets {
            let prefix = format!("{path}/");
            legacy_view.retain(|key, _| !key.starts_with(&prefix));
        }
        let legacy_us = t0.elapsed().as_micros();

        let mut fast_view = base;
        let t1 = std::time::Instant::now();
        for path in &targets {
            remove_children(&mut fast_view, path);
        }
        let fast_us = t1.elapsed().as_micros();
        assert_eq!(legacy_view.len(), fast_view.len());
        println!(
            "remove_children (10k view, 2k ops) legacy={} us, fast={} us, speedup={:.1}x",
            legacy_us,
            fast_us,
            legacy_us as f64 / fast_us.max(1) as f64
        );
    }
}

pub(crate) fn is_cache_noise_path(path: &Path) -> bool {
    let mut prev_git = false;
    for component in path.components() {
        let Component::Normal(segment) = component else {
            prev_git = false;
            continue;
        };
        let Some(name) = segment.to_str() else {
            prev_git = false;
            continue;
        };
        if matches!(
            name,
            "__pycache__"
                | ".pytest_cache"
                | ".mypy_cache"
                | ".ruff_cache"
                | ".tox"
                | ".nox"
                | "node_modules"
        ) {
            return true;
        }
        if prev_git && matches!(name, "objects" | "logs") {
            return true;
        }
        prev_git = name == ".git";
    }
    false
}
