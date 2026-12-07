
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use crate::protocol::contract::{EnvironmentState, FilesystemResult, PathScope};
use crate::runtime::backend::BackendError;

#[derive(Clone, Debug)]
pub(crate) struct MountUnit {
    pub(crate) target: PathBuf,
    /// Host lower and publication target. None uses the mount target itself.
    pub(crate) base: Option<PathBuf>,
    pub(crate) publish: bool,
    pub(crate) upper: PathBuf,
    pub(crate) work: PathBuf,
    /// Immutable lowers in bottom-to-top order, each containing `layer_key/upper`.
    pub(crate) lower: Vec<PathBuf>,
    /// Snapshots use `mounts/<hash>/volume`.
    pub(crate) layer_key: String,
    /// Empty child mounts may be plain directories and need cloning on the next fork.
    pub(crate) volume_is_subvolume: bool,
}

impl MountUnit {
    pub(crate) fn volume(&self) -> Result<&Path, BackendError> {
        self.upper
            .parent()
            .ok_or_else(|| BackendError::new("mount upper has no volume parent"))
    }

    pub(crate) fn layer_upper(&self, layer: &Path) -> PathBuf {
        layer.join(&self.layer_key).join("upper")
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Environment {
    pub(crate) id: String,
    pub(crate) root: PathBuf,
    pub(crate) state: EnvironmentState,
    pub(crate) snapshot_id: String,
    pub(crate) parent_snapshot_id: Option<String>,
    pub(crate) base_snapshot_id: Option<String>,
    /// An empty filter or both legacy scopes select every mount.
    pub(crate) scopes: Vec<PathScope>,
    pub(crate) mounts: BTreeMap<String, MountUnit>,
    pub(crate) marks: BTreeMap<String, String>,
    pub(crate) workspace_root: Option<PathBuf>,
}

impl Environment {
    pub(crate) fn sandbox_path(&self, host: &Path) -> PathBuf {
        self.mounts.values().filter_map(|mount| {
            let source = mount.base.as_deref().unwrap_or(&mount.target);
            host.strip_prefix(source).ok().map(|tail| (source, tail, &mount.target))
        }).max_by_key(|(source, _, _)| source.components().count())
            .map_or_else(|| host.to_owned(), |(_, tail, target)| if tail.as_os_str().is_empty() { target.clone() } else { target.join(tail) })
    }

    pub(crate) fn mount_for_path(&self, path: &Path) -> Option<&MountUnit> {
        self.mounts
            .values()
            .filter(|mount| path.starts_with(&mount.target))
            .max_by_key(|mount| mount.target.as_os_str().len())
    }

    pub(crate) fn mount_by_target(&self, target: &Path) -> Option<&MountUnit> {
        self.mounts.get(&target.display().to_string())
    }

    pub(crate) fn scope_target(&self, scope: PathScope) -> Option<PathBuf> {
        match scope {
            PathScope::Workspace => self
                .workspace_root
                .as_deref()
                .and_then(|path| self.mount_for_path(path))
                .map(|mount| mount.target.clone()),
            PathScope::Tmp => self
                .mount_for_path(Path::new("/tmp"))
                .or_else(|| self.mount_by_target(Path::new("/tmp")))
                .map(|mount| mount.target.clone()),
        }
    }

    pub(crate) fn selected_mounts(
        &self,
        scopes: &[PathScope],
    ) -> Result<Vec<MountUnit>, BackendError> {
        if self.mounts.is_empty() {
            return Err(BackendError::new(
                "filesystem environment has no recorded mount units; launch it once or recreate it",
            ));
        }
        let all = scopes.is_empty()
            || (scopes.contains(&PathScope::Workspace) && scopes.contains(&PathScope::Tmp));
        if all {
            let mut mounts: Vec<_> = self.mounts.values().cloned().collect();
            mounts.sort_by(|left, right| left.target.cmp(&right.target));
            return Ok(mounts);
        }
        let mut mounts = Vec::new();
        for scope in scopes {
            let Some(target) = self.scope_target(*scope) else {
                continue;
            };
            for mount in self.mounts.values() {
                let under_scope = mount.target == target
                    || mount.target.starts_with(&target)
                    || (*scope == PathScope::Workspace
                        && self
                            .workspace_root
                            .as_deref()
                            .is_some_and(|ws| mount.target.starts_with(ws)));
                if under_scope
                    && !mounts
                        .iter()
                        .any(|unit: &MountUnit| unit.target == mount.target)
                {
                    mounts.push(mount.clone());
                }
            }
        }
        if mounts.is_empty() {
            // An unresolved filter selects all mounts to avoid losing requested writes.
            let mut mounts: Vec<_> = self.mounts.values().cloned().collect();
            mounts.sort_by(|left, right| left.target.cmp(&right.target));
            return Ok(mounts);
        }
        mounts.sort_by(|left, right| left.target.cmp(&right.target));
        Ok(mounts)
    }
}

#[derive(Clone, Debug)]
pub(crate) struct SnapshotRecord {
    pub(crate) snapshot_id: String,
    pub(crate) path: PathBuf,
    pub(crate) read_only: bool,
    pub(crate) lower: BTreeMap<String, Vec<PathBuf>>,
    pub(crate) refs: BTreeSet<String>,
}

/// Reuse the recorded result for the same Adapter operation ID and generation.
#[derive(Debug, Clone)]
pub(crate) struct OperationRecord {
    pub(crate) environment_id: String,
    pub(crate) sequence: u64,
    pub(crate) operation: String,
    pub(crate) generation: u64,
    pub(crate) status: String,
    pub(crate) result: FilesystemResult,
    pub(crate) reason: Option<String>,
}

pub(crate) struct BackendState {
    pub(crate) environments: HashMap<String, Environment>,
    pub(crate) snapshots: HashMap<String, SnapshotRecord>,
    pub(crate) operations: BTreeMap<String, OperationRecord>,
}

impl BackendState {
    pub(crate) fn remove_environment(&mut self, id: &str) {
        self.environments.remove(id);
        self.operations.retain(|_, record| record.environment_id != id);
    }
}
