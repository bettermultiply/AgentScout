use std::path::Path;

use super::*;

#[derive(Debug, Clone)]
pub(super) struct HostMount {
    pub(super) target: PathBuf,
    pub(super) overlayable: bool,
}

impl HostMount {
    fn should_overlay(&self) -> bool {
        self.overlayable && self.target.is_dir()
    }
}

impl FilesystemBackend {
    pub(super) fn establish_mounts(&self) -> Result<Vec<PathBuf>, BackendError> {
        let mounts = host_mounts()?;
        if !mounts
            .iter()
            .any(|mount| mount.target == Path::new("/") && mount.should_overlay())
        {
            return Err(BackendError::new(
                "native isolation requires an overlayable host root",
            ));
        }
        Ok(mounts
            .into_iter()
            .filter(|mount| {
                mount.should_overlay() && !mount.target.starts_with(&self.config.state_directory)
            })
            .map(|mount| mount.target)
            .collect())
    }

    pub(super) fn launch_lowers(&self, mount: &MountUnit) -> Vec<PathBuf> {
        let mut lowers = vec![mount.target.clone()];
        for layer in &mount.lower {
            lowers.push(mount.layer_upper(layer));
        }
        lowers
    }

    pub fn launch_fragment(
        &self,
        context: &BackendContext,
        launch: &crate::protocol::contract::AgentLaunch,
    ) -> Result<LaunchFragment, BackendError> {
        let environment = self.launch_environment(context, launch)?;
        self.fragment_for_environment(&environment, launch)
    }

    pub(super) fn holder_fragment(
        &self,
        context: &BackendContext,
        launch: &crate::protocol::contract::AgentLaunch,
    ) -> Result<LaunchFragment, BackendError> {
        let environment = self.launch_environment(context, launch)?;
        let mut fragment = self.fragment_for_environment(&environment, launch)?;
        if let Some(network) = self.process.network.get() {
            let extension = network.holder_fragment();
            fragment.mounts.extend(extension.mounts);
            fragment.env.extend(extension.env);
        }
        sort_mount_entries(&mut fragment.mounts);
        Ok(fragment)
    }

    fn launch_environment(
        &self,
        context: &BackendContext,
        launch: &crate::protocol::contract::AgentLaunch,
    ) -> Result<Environment, BackendError> {
        let mut environment = {
            let state = self.environment()?;
            state
                .environments
                .get(&context.environment_id)
                .cloned()
                .ok_or_else(|| BackendError::new("unknown filesystem environment"))?
        };
        if environment.state != EnvironmentState::Available || environment.writeback_pending {
            return Err(BackendError::new(
                "filesystem environment is not launchable",
            ));
        }
        let workspace = launch.cwd.clone();
        if environment.workspace_root.as_deref() != Some(workspace.as_path()) {
            environment.workspace_root = Some(workspace.clone());
            let mut state = self.environment()?;
            state
                .environments
                .insert(environment.id.clone(), environment.clone());
        }
        if environment.mount_for_path(&workspace).is_none() {
            return Err(BackendError::new(format!(
                "workspace {} is not on an overlayable mounted filesystem; the host directory must be on an isolated mount",
                workspace.display()
            )));
        }
        Ok(environment)
    }

    pub(super) fn fragment_for_environment(
        &self,
        environment: &Environment,
        launch: &crate::protocol::contract::AgentLaunch,
    ) -> Result<LaunchFragment, BackendError> {
        let identity = Some(crate::runtime::launch_plan::unprivileged_identity(launch)?);
        let mut fragment = LaunchFragment {
            env: launch.env.clone(),
            chdir: Some(launch.cwd.clone()),
            identity,
            ..LaunchFragment::default()
        };
        let holder_dir = self
            .config
            .state_directory
            .join("holder-sockets")
            .join(&environment.id);
        fs::create_dir_all(&holder_dir).map_err(error)?;
        fragment.holder_directory = Some(holder_dir);
        fragment
            .mounts
            .extend(crate::runtime::launch_plan::base_mount_entries());
        for mount in environment.managed_mounts()? {
            Self::prepare_mount_dirs(std::slice::from_ref(&mount))?;
            fragment.mounts.push(MountEntry::Overlay {
                lowers: self.launch_lowers(&mount),
                upper: mount.upper,
                work: mount.work,
                target: mount.target,
            });
        }
        for mount in host_mounts()? {
            if !mount.should_overlay() && !mount.target.starts_with(&self.config.state_directory) {
                fragment.mounts.push(MountEntry::RoBind {
                    source: mount.target.clone(),
                    target: mount.target,
                });
            }
        }
        fragment.mounts.push(MountEntry::Tmpfs {
            target: self.config.state_directory.clone(),
        });
        if let Some(image) = &self.storage.image {
            fragment.mounts.push(MountEntry::MaskFile {
                target: image.clone(),
            });
        }
        sort_mount_entries(&mut fragment.mounts);
        Ok(fragment)
    }
}

/// Orders mount entries so base mounts run first, then filesystem mounts strictly by path depth
/// (preserving parent Overlay -> child Overlay / RoBind / Bind nesting), and finally state masks.
pub(super) fn sort_mount_entries(entries: &mut [MountEntry]) {
    entries.sort_by_key(|entry| {
        let depth = entry.target().map_or(0, |path| path.components().count());
        match entry {
            MountEntry::Overlay { .. } => (0, depth, 0),
            MountEntry::Bind { .. } => (0, depth, 1),
            MountEntry::RoBind { .. } => (0, depth, 2),
            MountEntry::Proc { .. } | MountEntry::Dev { .. } => (0, depth, 3),
            MountEntry::Tmpfs { .. } | MountEntry::MaskFile { .. } => (2, depth, 0),
        }
    });
}

fn host_mounts() -> Result<Vec<HostMount>, BackendError> {
    Ok(parse_mountinfo(
        &fs::read_to_string("/proc/self/mountinfo").map_err(error)?,
    ))
}

pub(super) fn parse_mountinfo(text: &str) -> Vec<HostMount> {
    let mut mounts: Vec<HostMount> = Vec::new();
    for line in text.lines() {
        let Some((left, right)) = line.split_once(" - ") else {
            continue;
        };
        let fields: Vec<&str> = left.split_whitespace().collect();
        if fields.len() < 6 {
            continue;
        }
        let target = unescape_mount_path(fields[4]);
        let options = fields[5];
        let writable = options.split(',').any(|value| value == "rw");
        let fstype = right.split_whitespace().next().unwrap_or("");
        if fstype == "fuse"
            || fstype.starts_with("fuse.")
            || matches!(
                fstype,
                "proc"
                    | "sysfs"
                    | "devtmpfs"
                    | "devpts"
                    | "cgroup"
                    | "cgroup2"
                    | "securityfs"
                    | "pstore"
                    | "bpf"
                    | "configfs"
                    | "debugfs"
                    | "tracefs"
                    | "fusectl"
                    | "mqueue"
                    | "hugetlbfs"
                    | "autofs"
                    | "binfmt_misc"
                    | "efivarfs"
                    | "nsfs"
                    | "ramfs"
            )
        {
            continue;
        }
        if target.starts_with("/proc") || target.starts_with("/sys") || target.starts_with("/dev") {
            continue;
        }
        let overlayable = writable
            && matches!(
                fstype,
                "btrfs"
                    | "ext2"
                    | "ext3"
                    | "ext4"
                    | "xfs"
                    | "tmpfs"
                    | "f2fs"
                    | "zfs"
                    | "bcachefs"
                    | "jfs"
                    | "reiserfs"
                    | "nilfs2"
            );
        if let Some(existing) = mounts.iter_mut().find(|m| m.target == target) {
            existing.overlayable = overlayable;
        } else {
            mounts.push(HostMount {
                target,
                overlayable,
            });
        }
    }
    mounts
}

pub(super) fn unescape_mount_path(value: &str) -> PathBuf {
    use std::os::unix::ffi::OsStringExt;
    let mut result = Vec::new();
    let bytes = value.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'\\'
            && index + 3 < bytes.len()
            && bytes[index + 1..index + 4]
                .iter()
                .all(|value| (b'0'..=b'7').contains(value))
        {
            let octal = std::str::from_utf8(&bytes[index + 1..index + 4]).unwrap_or("0");
            if let Ok(value) = u8::from_str_radix(octal, 8) {
                result.push(value);
                index += 4;
                continue;
            }
        }
        result.push(bytes[index]);
        index += 1;
    }
    PathBuf::from(std::ffi::OsString::from_vec(result))
}
