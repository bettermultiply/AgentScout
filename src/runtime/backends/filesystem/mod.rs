use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

use sha2::{Digest, Sha256};

use crate::protocol::contract::{
    EnvironmentState, FilesystemResult, PathScope, RuntimeCapabilities,
};
use crate::runtime::backend::{
    Backend, BackendAction, BackendActionResult, BackendContext, BackendError, CancelHandle,
};
use crate::runtime::launch_plan::{LaunchFragment, MountEntry};

mod action_writes;
mod backend_impl;
mod btrfs;
mod compact;
mod config;
mod copy;
mod execution;
#[doc(hidden)]
pub mod intercept;
mod layer;
mod materialize;
mod merge;
mod mounts;
mod ops;
#[doc(hidden)]
pub mod overlay_mount;
#[doc(hidden)]
pub mod sys_mount;
mod probe;
mod process;
mod profile;
mod refs;
mod replay;
mod state;
mod util;

pub use config::{FilesystemConfig, FilesystemMechanism, ForkCost};
pub use intercept::{FirstWriteSignal, FirstWriteSink};
pub type ForkPointSink = Arc<dyn Fn(&BackendContext, &CancelHandle, &mut dyn FnMut(&str) -> Result<(), BackendError>) -> Result<(), BackendError> + Send + Sync>;
use copy::*;
use layer::*;
use merge::*;
use profile::Profile;
use refs::{DeleteWorker, spawn_delete_worker};
use replay::*;
use util::*;

pub(crate) const SNAPSHOT_CLONE_ENTRY_LIMIT: usize = 256;

pub(crate) const DEFAULT_FORK_FLATTEN_ENTRY_LIMIT: usize = 256;

/// Leave headroom below the mount(2) 4 KiB option-page limit for lowerdir FDs.
/// Reject excess depth before creating directories.
pub(crate) const MAX_LOWER_DEPTH: usize = 96;
use state::{BackendState, Environment, MountUnit, OperationRecord, SnapshotRecord};

pub struct FilesystemBackend {
    config: FilesystemConfig,
    _state_directory_lock: Arc<fs::File>,
    process: Arc<crate::runtime::backends::filesystem::process::Processes>,
    holder_starts: Mutex<HashMap<String, Arc<execution::HolderStart>>>,
    launches: Mutex<HashMap<String, (crate::protocol::contract::AgentLaunch, Option<Arc<Mutex<action_writes::Watch>>>)>>,
    mechanism: FilesystemMechanism,
    fast_delete: bool,
    btrfs_incremental_diff: bool,
    fork_cost: ForkCost,
    snapshot_copies: bool,
    reflink_available: bool,
    usable: bool,
    state: Arc<Mutex<BackendState>>,
    overlay_targets: Mutex<Option<Vec<PathBuf>>>,
    next_token: AtomicU64,
    delete_worker: Arc<DeleteWorker>,
    compactions: Arc<compact::CompactionManager>,
    intercept_policies: Arc<Mutex<HashMap<String, (u64, crate::protocol::contract::DomainEffectRules)>>>,
    fork_point_sink: Mutex<Option<ForkPointSink>>,
}

impl FilesystemBackend {
    pub fn new(config: FilesystemConfig) -> Result<Self, BackendError> {
        fs::create_dir_all(&config.state_directory).map_err(error)?;
        let state_directory = fs::canonicalize(&config.state_directory).map_err(error)?;
        let config = FilesystemConfig {
            state_directory,
            ..config
        };
        let directory_lock = Arc::new(fs::File::open(&config.state_directory).map_err(error)?);
        use std::os::fd::AsRawFd;
        if unsafe { libc::flock(directory_lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err(BackendError::new(format!(
                "cannot lock filesystem state directory {}: {}",
                config.state_directory.display(),
                std::io::Error::last_os_error()
            )));
        }
        let trash = config.state_directory.join("trash");
        fs::create_dir_all(&trash).map_err(error)?;
        if !fs::symlink_metadata(&trash).map_err(error)?.is_dir() {
            return Err(BackendError::new(
                "filesystem trash must be a directory, not a symlink",
            ));
        }
        for entry in fs::read_dir(&config.state_directory).map_err(error)? {
            let entry = entry.map_err(error)?;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if matches!(
                name.as_ref(),
                "environments"
                    | "layers"
                    | "snapshots"
                    | "metadata"
                    | "tool-plans"
                    | "holder-sockets"
                    | "diffs"
            ) || name.starts_with(".probe-")
                || name.starts_with(".tmp-")
            {
                fs::rename(entry.path(), trash.join(format!("startup-{}", now_nanos())))
                    .map_err(error)?;
            }
        }
        let probe = Self {
            _state_directory_lock: Arc::clone(&directory_lock),
            config: config.clone(),
            process: Arc::new(crate::runtime::backends::filesystem::process::Processes::new()),
            holder_starts: Mutex::default(),
            launches: Mutex::default(),
            mechanism: FilesystemMechanism::Overlay,
            fast_delete: false,
            btrfs_incremental_diff: false,
            fork_cost: ForkCost::Copy,
            snapshot_copies: false,
            reflink_available: false,
            usable: false,
            state: Arc::new(Mutex::new(BackendState {
                environments: HashMap::new(),
                snapshots: HashMap::new(),
                operations: BTreeMap::new(),
            })),
            overlay_targets: Mutex::new(None),
            next_token: AtomicU64::new(1),
            delete_worker: Arc::new(DeleteWorker::new(&config, false, false)),
            compactions: Arc::new(compact::CompactionManager::new()),
            intercept_policies: Arc::default(),
            fork_point_sink: Mutex::default(),
        };
        let overlay_ok = probe.probe_overlay();
        let (btrfs_ok, fast_delete) = if overlay_ok && !config.force_overlay {
            probe.probe_btrfs()
        } else {
            (false, false)
        };
        let kernel_incremental = btrfs_ok && probe.probe_btrfs_incremental();
        let btrfs_incremental_diff = kernel_incremental;
        let mechanism = if btrfs_ok && btrfs_incremental_diff {
            FilesystemMechanism::Btrfs
        } else {
            FilesystemMechanism::Overlay
        };
        if btrfs_ok && !btrfs_incremental_diff {
            eprintln!(
                "filesystem: btrfs create/snapshot works but incremental diff is unavailable; falling back to overlay"
            );
        }
        let snapshot_copies = mechanism == FilesystemMechanism::Overlay
            && !config.force_overlay
            && btrfs_ok
            && probe.probe_btrfs_snapshot_copies();
        let reflink_available = probe.probe_reflink();
        let fork_cost = if mechanism == FilesystemMechanism::Btrfs {
            ForkCost::BtrfsSnapshot
        } else if snapshot_copies {
            ForkCost::BtrfsSnapshot
        } else if reflink_available {
            ForkCost::Reflink
        } else {
            ForkCost::Copy
        };
        eprintln!(
            "filesystem: data plane={} fast_delete={} incremental_diff={} fork_cost={} snapshot_copies={}",
            mechanism.as_str(),
            mechanism == FilesystemMechanism::Btrfs && fast_delete,
            btrfs_incremental_diff,
            fork_cost.as_str(),
            snapshot_copies
        );
        let use_btrfs =
            mechanism == FilesystemMechanism::Btrfs || fork_cost == ForkCost::BtrfsSnapshot;
        let delete_worker = Arc::new(DeleteWorker::new(
            &config,
            use_btrfs
                || rustix::fs::fstatfs(&*directory_lock)
                    .is_ok_and(|stat| stat.f_type as u64 == libc::BTRFS_SUPER_MAGIC as u64),
            fast_delete,
        ));
        let backend = Self {
            _state_directory_lock: directory_lock,
            process: Arc::new(process::Processes::with_instance(&config.state_directory, overlay_ok)?),
            holder_starts: Mutex::default(),
            launches: Mutex::default(),
            config,
            mechanism,
            fast_delete,
            btrfs_incremental_diff,
            fork_cost,
            snapshot_copies,
            reflink_available,
            usable: overlay_ok,
            state: Arc::new(Mutex::new(BackendState {
                environments: HashMap::new(),
                snapshots: HashMap::new(),
                operations: BTreeMap::new(),
            })),
            overlay_targets: Mutex::new(None),
            next_token: AtomicU64::new(1),
            delete_worker,
            compactions: Arc::new(compact::CompactionManager::new()),
            intercept_policies: Arc::default(),
            fork_point_sink: Mutex::default(),
        };
        fs::create_dir_all(backend.environments_root()).map_err(error)?;
        fs::create_dir_all(backend.snapshots_root()).map_err(error)?;
        fs::create_dir_all(backend.layers_root()).map_err(error)?;
        fs::create_dir_all(backend.diffs_root()).map_err(error)?;
        spawn_delete_worker(Arc::clone(&backend.delete_worker));
        let trash_has_entries = fs::read_dir(backend.trash_root())
            .map(|mut entries| entries.next().is_some())
            .unwrap_or(false);
        if trash_has_entries {
            backend.delete_worker.signal();
        }
        let overlaps = backend.state_overlap_mounts();
        if !overlaps.is_empty() {
            eprintln!(
                "filesystem: state_directory_overlaps_mount={:?} startup=refused_by_default unless internal allow_overlapping_state_directory=true; flatten fallback retained for tests/diagnostics (fork_cost=O(upper) diff_cost=O(upper))",
                overlaps
            );
        }
        Ok(backend)
    }

    pub fn set_first_write_sink(&self, sink: Option<FirstWriteSink>) {
        if let Some(instance) = &self.process.intercept { instance.set_sink(sink); }
    }

    pub fn set_fork_point_sink(&self, sink: Option<ForkPointSink>) {
        if let Ok(mut guard) = self.fork_point_sink.lock() {
            *guard = sink;
        }
    }

    fn fs_intercept(&self) -> bool {
        self.process.intercept.as_ref().is_some_and(intercept::Instance::enabled)
    }

    pub fn mechanism(&self) -> FilesystemMechanism {
        self.mechanism
    }

    pub fn fast_delete(&self) -> bool {
        self.fast_delete
    }

    pub fn fork_cost(&self) -> ForkCost {
        self.fork_cost
    }


    pub(super) fn environments_root(&self) -> PathBuf {
        self.config.state_directory.join("environments")
    }

    pub(super) fn snapshots_root(&self) -> PathBuf {
        self.config.state_directory.join("snapshots")
    }

    pub(super) fn layers_root(&self) -> PathBuf {
        self.config.state_directory.join("layers")
    }

    pub(super) fn trash_root(&self) -> PathBuf {
        self.config.state_directory.join("trash")
    }

    pub(super) fn diffs_root(&self) -> PathBuf {
        self.config.state_directory.join("diffs")
    }

    pub(super) fn lock(&self) -> Result<std::sync::MutexGuard<'_, BackendState>, BackendError> {
        self.state
            .lock()
            .map_err(|_| BackendError::new("filesystem state lock failed"))
    }

    pub(super) fn token(&self) -> String {
        let value = self.next_token.fetch_add(1, Ordering::SeqCst);
        format!("{}-{value}", std::process::id())
    }

    pub(super) fn resolve_environment(
        state: &BackendState,
        id: &str,
    ) -> Result<Environment, BackendError> {
        if let Some(environment) = state.environments.get(id) {
            return Ok(environment.clone());
        }
        state
            .environments
            .values()
            .find(|environment| environment.snapshot_id == id)
            .cloned()
            .ok_or_else(|| BackendError::new(format!("unknown filesystem environment {id}")))
    }

    pub(super) fn resolve_snapshot(
        state: &BackendState,
        id: &str,
    ) -> Result<SnapshotRecord, BackendError> {
        state
            .snapshots
            .get(id)
            .cloned()
            .ok_or_else(|| BackendError::new(format!("unknown filesystem snapshot {id}")))
    }

    pub(super) fn prepare_mount_dirs(mounts: &[MountUnit]) -> Result<(), BackendError> {
        for mount in mounts {
            let existed = mount.upper.exists();
            fs::create_dir_all(&mount.upper).map_err(error)?;
            if !existed {
                let base = mount.base.as_deref().unwrap_or(&mount.target);
                fs::set_permissions(
                    &mount.upper,
                    fs::metadata(base).map_err(error)?.permissions(),
                )
                .map_err(error)?;
            }
            reset_dir(&mount.work)?;
            ensure_overlay_work(&mount.upper, &mount.work)?;
        }
        Ok(())
    }

    pub(super) fn snapshot_mount_layers(
        snapshot: &SnapshotRecord,
        mount: &MountUnit,
    ) -> Vec<PathBuf> {
        snapshot
            .lower
            .get(&mount.target.display().to_string())
            .cloned()
            .unwrap_or_default()
    }

    pub(super) fn snapshot_id_for_child(child: &str) -> String {
        format!("snapshot-{child}")
    }

    pub fn base_snapshot_id_for_child(child: &str) -> String {
        format!("snapshot-{child}-base")
    }

    pub(super) fn mark_snapshot_id(environment: &Environment, mark_id: &str) -> String {
        let mut hasher = Sha256::new();
        hasher.update(environment.snapshot_id.as_bytes());
        hasher.update(b"\0");
        hasher.update(mark_id.as_bytes());
        format!("snapshot-{}-mark-{:x}", environment.id, hasher.finalize())
    }

    pub(super) fn snapshot_result(snapshot_id: String) -> FilesystemResult {
        let mut result = FilesystemResult::default();
        result.snapshot_id = Some(snapshot_id);
        result
    }

    pub(super) fn replay(
        &self,
        operation_id: &str,
        operation: &str,
        generation: u64,
    ) -> Result<Option<OperationRecord>, BackendError> {
        if operation_id.is_empty() {
            return Ok(None);
        }
        let state = self.lock()?;
        let Some(record) = state.operations.get(operation_id) else {
            return Ok(None);
        };
        if record.operation != operation {
            return Err(BackendError::new(format!(
                "operation id {operation_id} was already used for {}",
                record.operation
            )));
        }
        if generation < record.generation {
            return Err(BackendError::new(format!(
                "stale generation {generation} for operation {operation_id}; latest is {}",
                record.generation
            )));
        }
        if generation == record.generation {
            return Ok(Some(record.clone()));
        }
        Ok(None)
    }

    pub(super) fn remember(
        &self,
        context: &BackendContext,
        operation: &str,
        result: &FilesystemResult,
        reason: Option<String>,
    ) -> Result<(), BackendError> {
        if context.operation_id.is_empty() {
            return Ok(());
        }
        let status = if reason.is_some() {
            "failed"
        } else if result.conflicts.is_empty() {
            "completed"
        } else {
            "conflict"
        };
        const MAX_OPERATIONS: usize = 1024;
        let mut state = self.lock()?;
        if !state.environments.contains_key(&context.environment_id) {
            return Ok(());
        }
        if state
            .operations
            .get(&context.operation_id)
            .is_some_and(|record| record.generation > context.generation)
        {
            return Ok(());
        }
        state.operations.insert(
            context.operation_id.clone(),
            OperationRecord {
                environment_id: context.environment_id.clone(),
                sequence: self.next_token.fetch_add(1, Ordering::Relaxed),
                operation: operation.to_string(),
                generation: context.generation,
                status: status.to_string(),
                result: result.clone(),
                reason,
            },
        );
        if state.operations.len() > MAX_OPERATIONS {
            let oldest = state
                .operations
                .iter()
                .min_by_key(|(_, record)| record.sequence)
                .map(|(id, _)| id.clone());
            if let Some(id) = oldest {
                state.operations.remove(&id);
            }
        }
        Ok(())
    }

    pub(super) fn uses_btrfs_storage(&self) -> bool {
        self.mechanism == FilesystemMechanism::Btrfs || self.fork_cost == ForkCost::BtrfsSnapshot
    }

    pub(super) fn layer_path_for(&self, snapshot_id: &str) -> PathBuf {
        match self.mechanism {
            FilesystemMechanism::Btrfs => self.snapshots_root().join(snapshot_id),
            FilesystemMechanism::Overlay => self.layers_root().join(snapshot_id),
        }
    }

    pub(super) fn environment(
        &self,
    ) -> Result<std::sync::MutexGuard<'_, BackendState>, BackendError> {
        self.lock()
    }

    pub(super) fn paths(&self, id: &str) -> PathBuf {
        self.environments_root().join(id)
    }
}

impl Drop for FilesystemBackend {
    fn drop(&mut self) {
        let starts = self
            .holder_starts
            .get_mut()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for start in starts.values() {
            let _ = start.wait();
        }
        self.process.stop_all();
        starts.clear();
        self.compactions.wait_all();
        self.delete_worker.shutdown();
    }
}

#[cfg(test)]
mod scratch_dir;
#[cfg(test)]
mod tests;
