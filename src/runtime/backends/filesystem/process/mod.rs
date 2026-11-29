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

struct HolderProcess {
    child: Child,
    process_group: libc::pid_t,
    inner_pid: u32,
    init: Option<OwnedFd>,
    mount_namespace: u64,
    /// Pins the inode until the last namespace sweep so it cannot match a reused namespace.
    namespace_fd: Option<OwnedFd>,
    cgroup_path: Option<PathBuf>,
}

static NEXT_PROCESS_ID: AtomicU64 = AtomicU64::new(1);

pub struct Processes {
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

    fn empty(freeze: FreezeMechanism, cgroup_root: Option<PathBuf>) -> Self {
        Self {
            freeze,
            cgroup_root,
            processes: Mutex::new(HashMap::new()),
        }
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
        if let Some(root) = &self.cgroup_root {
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
