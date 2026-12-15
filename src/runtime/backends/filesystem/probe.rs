
use super::*;

impl FilesystemBackend {
    pub(super) fn probe_overlay(&self) -> bool {
        let root = self.config.state_directory.join(".probe-overlay");
        let _ = remove_directory_force(&root);
        let base = root.join("base");
        let upper = root.join("upper");
        let work = root.join("work");
        if fs::create_dir_all(&base)
            .and_then(|_| fs::create_dir_all(&upper))
            .and_then(|_| fs::create_dir_all(&work))
            .is_err()
        {
            let _ = remove_directory_force(&root);
            return false;
        }
        let target = root.join("view");
        let mounted = fs::create_dir(&target).is_ok() && overlay_mount::probe(&base, &upper, &work, &target);
        let _ = remove_directory_force(&root);
        mounted
    }

    pub(super) fn probe_btrfs(&self) -> (bool, bool) {
        let root = self.config.state_directory.join(".probe-btrfs");
        if path_exists(&root) {
            self.cleanup_btrfs_probe(&root);
            if path_exists(&root) {
                return (false, false);
            }
        }
        if fs::create_dir_all(&root).is_err() {
            return (false, false);
        }
        let subvolume = root.join("sub");
        let snapshot = root.join("snap");
        let created = self.btrfs_create(&subvolume).is_ok();
        let snapshotted = created && self.btrfs_snapshot(&subvolume, &snapshot, true).is_ok();
        let fast_delete = snapshotted && self.btrfs_delete_strict(&snapshot).is_ok();
        self.cleanup_btrfs_probe(&root);
        (created && snapshotted, fast_delete)
    }

    pub(super) fn probe_btrfs_incremental(&self) -> bool {
        let root = self.config.state_directory.join(".probe-btrfs-diff");
        let _ = remove_path(&self.config.btrfs_path, &root);
        if fs::create_dir_all(&root).is_err() {
            return false;
        }
        let subvolume = root.join("sub");
        let first = root.join("first");
        let second = root.join("second");
        let ok = (|| -> Result<bool, BackendError> {
            self.btrfs_create(&subvolume)?;
            fs::write(subvolume.join("base"), b"base").map_err(error)?;
            self.btrfs_snapshot(&subvolume, &first, true)?;
            fs::write(subvolume.join("changed"), b"changed").map_err(error)?;
            self.btrfs_snapshot(&subvolume, &second, true)?;
            let dump = self.btrfs_send_dump(&first, &second)?;
            Ok(dump.contains("changed"))
        })()
        .unwrap_or(false);
        let _ = remove_path(&self.config.btrfs_path, &second);
        let _ = remove_path(&self.config.btrfs_path, &first);
        let _ = remove_path(&self.config.btrfs_path, &subvolume);
        let _ = remove_directory_force(&root);
        ok
    }

    pub(super) fn cleanup_btrfs_probe(&self, root: &Path) {
        let _ = remove_path(&self.config.btrfs_path, &root.join("snap"));
        let _ = remove_path(&self.config.btrfs_path, &root.join("sub"));
        let _ = remove_directory_force(root);
    }
}
