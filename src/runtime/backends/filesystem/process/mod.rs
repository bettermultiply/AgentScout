use std::collections::HashMap;
use std::fs;
use std::os::fd::OwnedFd;
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::process::Child;
mod cgroup;
mod freeze;
mod launch;
pub(super) use launch::holder_executable;

pub use freeze::{FreezeMechanism, ProcessHandle};

use std::sync::Mutex;
use std::sync::atomic::AtomicU64;

use crate::runtime::backend::{BackendContext, BackendError};
use crate::runtime::launch_plan::LaunchFragment;
use crate::runtime::process::ProcessCgroupManager;
use crate::runtime::backends::network::{Interceptor, NetworkConfig};

struct HolderProcess {
    child: Child,
    process_group: libc::pid_t,
    inner_pid: u32,
    init: Option<OwnedFd>,
    mount_namespace: u64,
    /// Pins the inode until the last namespace sweep so it cannot match a reused namespace.
    namespace_fd: Option<OwnedFd>,
    cgroup_path: Option<PathBuf>,
    control: Option<std::os::unix::net::UnixStream>,
    mount_ids: Vec<u64>,
}

static NEXT_PROCESS_ID: AtomicU64 = AtomicU64::new(1);

pub struct Processes {
    // Drop the cgroup owner before detaching interception hooks.
    manager: Mutex<Option<ProcessCgroupManager>>,
    pub(super) network: std::sync::OnceLock<Interceptor>,
    pub(super) intercept: Option<super::intercept::Instance>,
    state_directory: Option<PathBuf>,
    freeze: FreezeMechanism,
    cgroup_root: Option<PathBuf>,
    processes: Mutex<HashMap<String, HolderProcess>>,
}

impl Processes {
    pub fn new() -> Self {
        let cgroup_root = cgroup::probe_cgroup_root();
        let freeze = if cgroup_root.is_some() {
            FreezeMechanism::Cgroup
        } else {
            FreezeMechanism::ProcessGroup
        };
        let _diagnostic = tracing::info_span!(target: "ascout_otel", "ascout.runtime.process_configuration",
            freeze_mechanism = freeze.as_str());
        Self::empty(freeze, cgroup_root)
    }

    pub(super) fn with_instance(state: &std::path::Path, usable: bool) -> Result<Self, BackendError> {
        let mut manager = ProcessCgroupManager::new(state).map_err(error)?;
        let root = manager.root.clone().filter(|path| path.join("cgroup.freeze").exists());
        let freeze = if root.is_some() {
            FreezeMechanism::Cgroup
        } else {
            FreezeMechanism::ProcessGroup
        };
        let mut processes = Self::empty(freeze, root);
        processes.intercept = Some(super::intercept::Instance::new(&mut manager, usable));
        processes.manager = Mutex::new(Some(manager));
        processes.state_directory = Some(state.into());
        Ok(processes)
    }

    fn empty(freeze: FreezeMechanism, cgroup_root: Option<PathBuf>) -> Self {
        Self {
            manager: Mutex::new(None),
            network: Default::default(),
            intercept: None,
            state_directory: None,
            freeze,
            cgroup_root,
            processes: Mutex::new(HashMap::new()),
        }
    }

    pub(super) fn configure_network(&self, config: &NetworkConfig) {
        let mut manager = self.manager.lock().unwrap();
        if self.network.get().is_none()
            && let Some(manager) = manager.as_mut().filter(|manager| manager.interception_ready())
        {
            match Interceptor::install(manager, config, self.state_directory.as_deref().unwrap()) {
                Ok(network) => { let _ = self.network.set(network); }
                Err(error) => tracing::debug!(%error, "network interception unavailable"),
            }
        }
    }

    pub(super) fn bind_network(
        &self, id: &str, epoch: u64, rules: &crate::protocol::contract::DomainEffectRules,
    ) -> Result<(), BackendError> {
        if let Some(network) = self.network.get()
            && let Some(group) = self.cgroup_path(id)?
        {
            network.bind(id, &group, epoch, rules.net_access.as_ref()).map_err(error)?;
        }
        Ok(())
    }

    pub fn is_running(&self, environment_id: &str) -> Result<bool, BackendError> {
        let mut processes = self
            .processes
            .lock()
            .map_err(|_| BackendError::new("Processes lock poisoned"))?;
        let Some(process) = processes.get_mut(environment_id) else {
            return Ok(false);
        };
        match process.child.try_wait().map_err(error)? {
            Some(_) => Ok(false),
            None => Ok(true),
        }
    }

    #[cfg(test)]
    pub fn new_process_group() -> Self {
        Self::empty(FreezeMechanism::ProcessGroup, None)
    }

    pub fn command_cgroup(
        &self,
        id: &str,
        command: u64,
    ) -> Result<Option<(PathBuf, PathBuf)>, BackendError> {
        let processes = self.processes.lock().map_err(error)?;
        let Some(environment) = processes.get(id).and_then(|p| p.cgroup_path.as_ref()) else {
            return Ok(None);
        };
        crate::runtime::process::ProcessCgroupManager::prepare_command(environment, command)
            .map_err(error)
    }

    pub fn request(&self, id: &str) -> Result<std::os::unix::net::UnixStream, BackendError> {
        let processes = self.processes.lock().map_err(error)?;
        let control = processes
            .get(id)
            .and_then(|process| process.control.as_ref())
            .ok_or_else(|| BackendError::new("holder control channel is unavailable"))?;
        let control = control.try_clone().map_err(error)?;
        drop(processes);
        crate::runtime::holder_control::request(&control).map_err(error)
    }

    pub fn bind_policy(
        &self,
        id: &str,
        epoch: u64,
        rules: &crate::protocol::contract::DomainEffectRules,
    ) -> Result<(), BackendError> {
        let policy = super::intercept::rules::CompiledPolicy::compile(rules, self.mount_ids(id)?)
            .map_err(error)?;
        self.send_policy(id, epoch, &policy)
    }

    pub(super) fn send_policy(
        &self,
        id: &str,
        epoch: u64,
        policy: &super::intercept::rules::CompiledPolicy,
    ) -> Result<(), BackendError> {
        if !self.is_running(id)? {
            return Ok(());
        }
        let mut socket = self.request(id)?;
        let timeout = Some(std::time::Duration::from_secs(2));
        socket.set_read_timeout(timeout).map_err(error)?;
        socket.set_write_timeout(timeout).map_err(error)?;
        let request: crate::runtime::execution_wire::Message = serde_json::json!({
            "op": "bind_fs_policy", "policy": policy, "epoch": epoch,
        })
        .into();
        request.write(&mut socket).map_err(error)?;
        let reply =
            crate::runtime::execution_wire::read(&mut std::io::BufReader::new(socket), false)
                .map_err(error)?;
        if reply.meta["exit_code"] != 0 {
            return Err(BackendError::new(format!(
                "holder policy update failed: {}",
                reply.meta
            )));
        }
        Ok(())
    }

    pub(super) fn publish_policy(
        &self,
        id: &str,
        epoch: u64,
        policy: &super::intercept::rules::CompiledPolicy,
    ) -> Result<(), BackendError> {
        if let Some(instance) = &self.intercept {
            instance
                .publish(id, self.cgroup_path(id)?.as_deref(), epoch, policy)
                .map_err(error)?;
        }
        Ok(())
    }

    pub(super) fn cgroup_path(&self, id: &str) -> Result<Option<PathBuf>, BackendError> {
        Ok(self
            .processes
            .lock()
            .map_err(error)?
            .get(id)
            .and_then(|process| process.cgroup_path.clone()))
    }

    pub fn mount_ids(&self, id: &str) -> Result<Vec<u64>, BackendError> {
        Ok(self
            .processes
            .lock()
            .map_err(error)?
            .get(id)
            .map(|process| process.mount_ids.clone())
            .unwrap_or_default())
    }

    pub fn freeze_mechanism(&self) -> FreezeMechanism {
        self.freeze
    }

    pub fn process_handle(&self, environment_id: &str) -> Option<ProcessHandle> {
        let processes = self.processes.lock().ok()?;
        let process = processes.get(environment_id)?;
        Some(ProcessHandle {
            inner_pid: process.inner_pid,
            mount_namespace: process.mount_namespace,
        })
    }
}

fn signal_namespace_processes(namespace: u64, signal: libc::c_int) -> Result<(), BackendError> {
    let host = fs::metadata("/proc/self/ns/mnt").map_err(error)?.ino();
    if namespace == host {
        return Ok(());
    }
    let directory = match fs::read_dir("/proc") {
        Ok(directory) => directory,
        Err(failure) if failure.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(failure) => return Err(error(failure)),
    };
    let own = std::process::id();
    for entry in directory.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
        else {
            continue;
        };
        if pid == own {
            continue;
        }
        let path = entry.path().join("ns/mnt");
        let Ok(metadata) = fs::metadata(&path) else {
            continue;
        };
        if metadata.ino() == namespace {
            unsafe {
                libc::kill(pid as libc::pid_t, signal);
            }
        }
    }
    Ok(())
}

impl Drop for Processes {
    fn drop(&mut self) {
        let ids: Vec<_> = self
            .processes
            .lock()
            .map(|table| table.keys().cloned().collect())
            .unwrap_or_default();
        for id in ids {
            if let Err(error) = self.cleanup(&id) {
                eprintln!("process: failed to clean up {id}: {error}");
            }
        }
        self.stop_all();
        if self.manager.get_mut().is_ok_and(|manager| manager.is_none())
            && let Some(root) = &self.cgroup_root
        {
            let _ = fs::remove_dir(root);
        }
    }
}

fn error(value: impl std::fmt::Display) -> BackendError {
    BackendError::new(value.to_string())
}

fn sanitize(value: &str) -> String {
    value
        .chars()
        .map(|value| {
            if value.is_ascii_alphanumeric() || value == '-' || value == '_' {
                value
            } else {
                '_'
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stop_reports_cgroup_kill_write_failure() {
        let backend = Processes::new_process_group();
        eprintln!(
            "ASCOUT_FREEZE_MECHANISM={} test=stop_reports_cgroup_kill_write_failure",
            backend.freeze_mechanism().as_str()
        );
        // Exercise stop's cgroup error path with a process owned by this test.
        use std::os::unix::process::CommandExt;
        let child = std::process::Command::new("/bin/sleep")
            .arg("30")
            .process_group(0)
            .spawn()
            .unwrap();
        let pid = child.id();
        let context = BackendContext::new("env");
        backend.processes.lock().unwrap().insert(
            context.environment_id.clone(),
            HolderProcess {
                child,
                process_group: pid as _,
                inner_pid: pid,
                mount_namespace: 0,
                namespace_fd: None,
                init: None,
                cgroup_path: None,
                control: None,
                mount_ids: Vec::new(),
            },
        );
        let fake_cgroup = tempfile::tempdir().unwrap();
        // Make the kill write fail reliably without a real cgroup.
        fs::create_dir(fake_cgroup.path().join("cgroup.kill")).unwrap();
        {
            let mut processes = backend.processes.lock().unwrap();
            processes
                .get_mut(&context.environment_id)
                .unwrap()
                .cgroup_path = Some(fake_cgroup.path().to_path_buf());
        }
        let error = backend.stop(&context.environment_id).unwrap_err();
        assert!(error.message.contains("cgroup.kill"), "{error}");
        assert!(
            backend.process_handle(&context.environment_id).is_some(),
            "failed stop must retain the process handle for cleanup retry"
        );
        fs::remove_dir(fake_cgroup.path().join("cgroup.kill")).unwrap();
        backend.cleanup(&context.environment_id).unwrap();
        assert!(backend.process_handle(&context.environment_id).is_none());
    }
}
