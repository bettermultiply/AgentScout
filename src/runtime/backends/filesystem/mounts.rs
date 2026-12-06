use std::path::Path;

use super::overlay_mount::ProbeTarget;
use super::*;

#[derive(Debug, Clone)]
pub(super) struct HostMount {
    pub(super) target: PathBuf,
    pub(super) writable: bool,
    pub(super) fstype: String,
}

impl FilesystemBackend {
    pub(super) fn overlayable_mounts(&self) -> Vec<PathBuf> {
        if let Ok(cache) = self.overlay_targets.lock()
            && let Some(targets) = cache.as_ref()
        {
            return targets.clone();
        }
        let mut candidates = match &self.config.isolated_paths {
            Some(paths) => {
                let mut list = paths.clone();
                // Include writable nested submounts strictly inside any configured isolated path.
                for mount in real_writable_mounts() {
                    if paths
                        .iter()
                        .any(|parent| mount != *parent && mount.starts_with(parent))
                        && !list.contains(&mount)
                    {
                        list.push(mount);
                    }
                }
                list
            }
            None => real_writable_mounts(),
        };
        candidates.retain(|target| target != Path::new("/") && target.is_dir());
        candidates.sort_by_key(|target| (target.components().count(), target.clone()));
        candidates.dedup();

        let targets = self.probe_mount_targets_batch(&candidates);
        if let Ok(mut cache) = self.overlay_targets.lock() {
            *cache = Some(targets.clone());
        }
        targets
    }

    pub(super) fn probe_mount_targets_batch(&self, candidates: &[PathBuf]) -> Vec<PathBuf> {
        if candidates.is_empty() {
            return Vec::new();
        }
        let token = self.token();
        let root = self
            .config
            .state_directory
            .join(".probe-mounts")
            .join(token);
        let mut prepared = Vec::with_capacity(candidates.len());
        let mut indices = Vec::with_capacity(candidates.len());
        for (idx, target) in candidates.iter().enumerate() {
            if target == Path::new("/") || !target.is_dir() {
                continue;
            }
            let slot = root.join(idx.to_string());
            let upper = slot.join("upper");
            let work = slot.join("work");
            let view = slot.join("view");
            if fs::create_dir_all(&upper)
                .and_then(|_| fs::create_dir_all(&work))
                .and_then(|_| fs::create_dir_all(&view))
                .is_ok()
            {
                prepared.push(ProbeTarget {
                    lower: target.clone(),
                    upper,
                    work,
                    target: view,
                });
                indices.push(idx);
            }
        }
        let results = overlay_mount::probe_batch(prepared);
        let _ = remove_directory_force(&root);
        indices
            .into_iter()
            .zip(results)
            .filter_map(|(idx, ok)| ok.then(|| candidates[idx].clone()))
            .collect()
    }

    /// OverlayFS rejects overlapping lowerdirs. The internal opt-in uses Flatten instead.
    pub(super) fn state_overlap_mounts(&self) -> Vec<PathBuf> {
        self.overlayable_mounts()
            .into_iter()
            .filter(|target| self.config.state_directory.starts_with(target))
            .collect()
    }

    pub(super) fn ensure_state_directory_outside_isolated_mounts(
        &self,
        targets: impl IntoIterator<Item = PathBuf>,
    ) -> Result<(), BackendError> {
        let mut overlaps: Vec<PathBuf> = targets
            .into_iter()
            .filter(|target| self.config.state_directory.starts_with(target))
            .collect();
        overlaps.sort();
        overlaps.dedup();
        if overlaps.is_empty() || self.config.allow_overlapping_state_directory {
            return Ok(());
        }
        Err(BackendError::new(format!(
            "filesystem state directory {} is inside isolated mount {}; snapshot layers stored there cannot be lowerdirs of that same mount (Overlay directories may not overlap). Move the state directory outside the isolated mounts, for example onto a separately mounted filesystem",
            self.config.state_directory.display(),
            overlaps
                .iter()
                .map(|path| path.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        )))
    }

    pub(super) fn launch_lowers(&self, mount: &MountUnit) -> Vec<PathBuf> {
        let mut lowers = vec![mount.base.as_ref().unwrap_or(&mount.target).clone()];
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
        self.fragment_for_environment(&environment, launch, false)
    }

    pub(super) fn holder_fragment(
        &self,
        context: &BackendContext,
        launch: &crate::protocol::contract::AgentLaunch,
    ) -> Result<LaunchFragment, BackendError> {
        let environment = self.launch_environment(context, launch)?;
        let mut fragment = self.fragment_for_environment(&environment, launch, true)?;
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
        if !self.usable {
            return Err(BackendError::new(
                "no usable filesystem data plane (native overlay probe failed)",
            ));
        }
        let mut environment = {
            let state = self.environment()?;
            state
                .environments
                .get(&context.environment_id)
                .cloned()
                .ok_or_else(|| BackendError::new("unknown filesystem environment"))?
        };
        if environment.state != EnvironmentState::Available {
            return Err(BackendError::new(
                "filesystem environment is not launchable",
            ));
        }
        let mut isolated = self.overlayable_mounts();
        isolated.extend(
            environment
                .mounts
                .values()
                .map(|mount| mount.target.clone()),
        );
        self.ensure_state_directory_outside_isolated_mounts(isolated)?;
        let workspace = self
            .config
            .sandbox_target(&launch.cwd)
            .unwrap_or_else(|| launch.cwd.clone());
        if environment.workspace_root.as_deref() != Some(workspace.as_path()) {
            environment.workspace_root = Some(workspace.clone());
            let mut state = self.environment()?;
            state
                .environments
                .insert(environment.id.clone(), environment.clone());
        }
        let before = environment.mounts.len();
        self.discover_mounts(&mut environment)?;
        if environment.mount_for_path(&workspace).is_none() {
            return Err(BackendError::new(format!(
                "workspace {} is not on an overlayable mounted filesystem; configure a separate writable mount or allow passthrough_rw",
                workspace.display()
            )));
        }
        if environment.mounts.len() > before {
            self.provision_discovered_mounts(&mut environment)?;
        }
        Ok(environment)
    }

    fn discover_mounts(&self, environment: &mut Environment) -> Result<(), BackendError> {
        for target in self.overlayable_mounts() {
            if !target.is_dir() {
                continue;
            }
            let sandbox = self
                .config
                .sandbox_target(&target)
                .unwrap_or_else(|| target.clone());
            let key = sandbox.display().to_string();
            if environment.mounts.contains_key(&key) {
                continue;
            }
            let layer_key = if self.uses_btrfs_storage() {
                format!("mounts/{}/volume", short_hash(&key))
            } else {
                format!("mounts/{}", short_hash(&key))
            };
            environment.mounts.insert(
                key,
                MountUnit {
                    target: sandbox.clone(),
                    base: (sandbox != target).then_some(target),
                    upper: environment.root.join(&layer_key).join("upper"),
                    work: environment.root.join(&layer_key).join("work"),
                    lower: Vec::new(),
                    layer_key,
                    volume_is_subvolume: self.uses_btrfs_storage(),
                },
            );
        }
        Ok(())
    }

    fn provision_discovered_mounts(
        &self,
        environment: &mut Environment,
    ) -> Result<(), BackendError> {
        if environment.mounts.is_empty() {
            return Ok(());
        }
        let units: Vec<MountUnit> = environment.mounts.values().cloned().collect();
        if self.uses_btrfs_storage() {
            for mount in &units {
                if !mount.volume_is_subvolume {
                    continue;
                }
                let volume = mount.volume()?;
                if !path_exists(volume) {
                    if let Some(parent) = volume.parent() {
                        fs::create_dir_all(parent).map_err(error)?;
                    }
                    self.btrfs_create(volume)?;
                }
            }
        }
        Self::prepare_mount_dirs(&units)?;
        let mut state = self.environment()?;
        state
            .environments
            .insert(environment.id.clone(), environment.clone());
        Ok(())
    }

    pub(super) fn fragment_for_environment(
        &self,
        environment: &Environment,
        launch: &crate::protocol::contract::AgentLaunch,
        native: bool,
    ) -> Result<LaunchFragment, BackendError> {
        let mut fragment = LaunchFragment {
            chdir: Some(
                self.config
                    .sandbox_target(&launch.cwd)
                    .unwrap_or_else(|| launch.cwd.clone()),
            ),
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
        let mut mounts = environment.selected_mounts(&environment.scopes)?;
        // A later parent overlay would hide a child mounted first.
        mounts.sort_by_key(|mount| mount.target.components().count());
        let mut covered: BTreeSet<PathBuf> = BTreeSet::new();
        let mut host_covered: Vec<PathBuf> = Vec::new();
        for mount in &mounts {
            if !mount.target.is_dir() && mount.base.is_none() {
                continue;
            }
            ensure_overlay_disjoint(&mount.target, &mount.upper)?;
            fs::create_dir_all(&mount.upper).map_err(error)?;
            reset_dir(&mount.work)?;
            ensure_overlay_work(&mount.upper, &mount.work)?;
            fragment.mounts.push(MountEntry::Overlay {
                lowers: self.launch_lowers(mount),
                upper: mount.upper.clone(),
                work: mount.work.clone(),
                target: mount.target.clone(),
            });
            covered.insert(mount.target.clone());
            host_covered.push(mount.base.as_ref().unwrap_or(&mount.target).clone());
        }
        // Re-expose read-only nested submounts that would otherwise be shadowed by a parent overlay.
        for submount in readonly_submounts_under(&host_covered) {
            let sandbox_target = self
                .config
                .sandbox_target(&submount)
                .unwrap_or_else(|| submount.clone());
            if covered.contains(&sandbox_target) {
                continue;
            }
            fragment.mounts.push(MountEntry::RoBind {
                source: submount,
                target: sandbox_target.clone(),
            });
            covered.insert(sandbox_target);
        }
        if !native {
            self.append_unmanaged_mounts(&mut fragment, &covered);
        }
        let intercept = self.process.intercept.as_ref().is_some_and(super::intercept::Instance::enabled);
        for path in &self.config.passthrough_rw {
            if path.exists() {
                fragment.mounts.push(MountEntry::Bind {
                    source: path.clone(),
                    target: path.clone(),
                });
                if intercept {
                    fragment.mounts.push(MountEntry::RemountRo { target: path.clone() });
                }
            }
        }
        if intercept {
            // Inode hooks lack a mount pointer, so enforce the same write
            // boundary at the VFS layer for non-overlay mounts.
            for target in ["/dev", "/proc"] {
                fragment.mounts.push(MountEntry::RemountRo { target: target.into() });
            }
        }
        self.append_state_masks(&mut fragment);
        sort_mount_entries(&mut fragment.mounts);
        Ok(fragment)
    }

    fn append_unmanaged_mounts(&self, fragment: &mut LaunchFragment, covered: &BTreeSet<PathBuf>) {
        for target in if self.config.isolate_unmanaged_mounts {
            real_writable_mounts()
        } else {
            Vec::new()
        } {
            if covered.contains(&target) {
                continue;
            }
            if self
                .config
                .passthrough_rw
                .iter()
                .any(|path| target.starts_with(path))
            {
                continue;
            }
            fragment.mounts.push(MountEntry::RoBind {
                source: target.clone(),
                target,
            });
        }
    }

    fn append_state_masks(&self, fragment: &mut LaunchFragment) {
        fragment.mounts.push(MountEntry::Tmpfs {
            target: self.config.state_directory.clone(),
        });
        fragment.mounts.push(MountEntry::RemountRo {
            target: self.config.state_directory.clone(),
        });
    }
}

/// Orders mount entries so base mounts run first, then filesystem mounts strictly by path depth
/// (preserving parent Overlay -> child Overlay / RoBind / Bind nesting), and finally state masks.
pub(super) fn sort_mount_entries(entries: &mut [MountEntry]) {
    entries.sort_by_key(|entry| {
        let depth = entry
            .target()
            .map_or(0, |path| path.components().count());
        match entry {
            MountEntry::RoBind { target, .. } if target == Path::new("/") => (0, 0, 0),
            MountEntry::Proc { .. } => (0, 1, 0),
            MountEntry::Dev { .. } => (0, 2, 0),
            MountEntry::Overlay { .. } => (1, depth, 0),
            MountEntry::Bind { .. } => (1, depth, 1),
            MountEntry::RoBind { .. } => (1, depth, 2),
            MountEntry::Tmpfs { .. } => (2, depth, 0),
            MountEntry::Dir { .. } => (2, depth, 1),
            MountEntry::RemountRo { .. } => (2, depth, 2),
        }
    });
}

pub(super) fn host_mounts() -> Vec<HostMount> {
    let Ok(text) = fs::read_to_string("/proc/self/mountinfo") else {
        return Vec::new();
    };
    parse_mountinfo(&text)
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
        if matches!(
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
                | "fuse.portal"
                | "nsfs"
                | "ramfs"
        ) {
            continue;
        }
        if target == Path::new("/")
            || target.starts_with("/proc")
            || target.starts_with("/sys")
            || target.starts_with("/dev")
        {
            continue;
        }
        if let Some(existing) = mounts.iter_mut().find(|m| m.target == target) {
            existing.writable = writable;
            existing.fstype = fstype.to_string();
        } else {
            mounts.push(HostMount {
                target,
                writable,
                fstype: fstype.to_string(),
            });
        }
    }
    mounts
}

pub(super) fn real_writable_mounts() -> Vec<PathBuf> {
    host_mounts()
        .into_iter()
        .filter(|mount| {
            mount.writable
                && !matches!(
                    mount.fstype.as_str(),
                    "squashfs" | "iso9660" | "overlay" | "fuse" | "vfat"
                )
        })
        .map(|mount| mount.target)
        .collect()
}

pub(super) fn readonly_submounts_under(parents: &[PathBuf]) -> Vec<PathBuf> {
    let mut submounts: Vec<PathBuf> = host_mounts()
        .into_iter()
        .filter(|mount| {
            !mount.writable
                && mount.target.is_dir()
                && parents
                    .iter()
                    .any(|parent| mount.target != *parent && mount.target.starts_with(parent))
        })
        .map(|mount| mount.target)
        .collect();
    submounts.sort_by_key(|target| (target.components().count(), target.clone()));
    submounts.dedup();
    submounts
}

pub(super) fn unescape_mount_path(value: &str) -> PathBuf {
    let mut result = String::new();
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
                result.push(value as char);
                index += 4;
                continue;
            }
        }
        result.push(bytes[index] as char);
        index += 1;
    }
    PathBuf::from(result)
}
