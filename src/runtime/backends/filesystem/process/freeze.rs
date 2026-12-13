use std::fs;
use std::path::PathBuf;

use std::time::Duration;

use crate::runtime::process::cgroup::{self, sanitize};
use super::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FreezeMechanism {
    Cgroup,
    ProcessGroup,
    None,
}

impl FreezeMechanism {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Cgroup => "cgroup",
            Self::ProcessGroup => "process_group",
            Self::None => "none",
        }
    }
}

#[derive(Debug, Clone)]
pub struct ProcessHandle {
    pub inner_pid: u32,
    pub mount_namespace: u64,
}

impl Processes {
    pub fn freeze(&self, environment_id: &str) -> Result<(), BackendError> {
        self.freeze_with_timeout(environment_id, Duration::from_secs(1))
    }

    pub fn freeze_with_timeout(
        &self,
        environment_id: &str,
        timeout: Duration,
    ) -> Result<(), BackendError> {
        let process = self.process(environment_id)?;
        match self.freeze {
            FreezeMechanism::Cgroup => {
                let path = process
                    .cgroup_path
                    .ok_or_else(|| BackendError::new("process has no cgroup path"))?;
                let freeze = fs::write(path.join("cgroup.freeze"), "1").map_err(error)
                    .and_then(|()| cgroup::wait_frozen(&path, timeout).map_err(error));
                self.restore_on_failed_freeze(environment_id, freeze)
            }
            FreezeMechanism::ProcessGroup => {
                let deadline = std::time::Instant::now() + timeout;
                let freeze = (|| {
                    signal_group(process.process_group, libc::SIGSTOP)?;
                    loop {
                        if process.stop_namespace_writers()? {
                            return Ok(());
                        }
                        if std::time::Instant::now() >= deadline {
                            return Err(BackendError::new("timed out waiting for Environment writers to stop"));
                        }
                        std::thread::sleep(Duration::from_millis(1));
                    }
                })();
                self.restore_on_failed_freeze(environment_id, freeze)
            }
            FreezeMechanism::None => Err(BackendError::new("no freeze mechanism is available")),
        }
    }

    pub fn thaw(&self, environment_id: &str) -> Result<(), BackendError> {
        let process = self.process(environment_id)?;
        match self.freeze {
            FreezeMechanism::Cgroup => {
                let path = process
                    .cgroup_path
                    .ok_or_else(|| BackendError::new("process has no cgroup path"))?;
                fs::write(path.join("cgroup.freeze"), "0").map_err(error)?;
                Ok(())
            }
            FreezeMechanism::ProcessGroup => {
                let group = signal_group(process.process_group, libc::SIGCONT);
                let namespace = super::signal_namespace_processes(process.mount_namespace, libc::SIGCONT);
                group.and(namespace)
            }
            FreezeMechanism::None => Err(BackendError::new("no freeze mechanism is available")),
        }
    }

    fn restore_on_failed_freeze(&self, id: &str, result: Result<(), BackendError>) -> Result<(), BackendError> {
        result.map_err(|mut failure| {
            if let Err(thaw) = self.thaw(id) {
                failure.add_cleanup_failure("filesystem", format!("thaw after failed freeze: {thaw}"));
            }
            failure
        })
    }

    pub fn stop(&self, environment_id: &str) -> Result<(), BackendError> {
        let process = self
            .processes
            .lock()
            .map_err(|_| BackendError::new("Processes lock poisoned"))?
            .remove(environment_id);
        let Some(mut process) = process else {
            return Ok(());
        };
        let mut failures = Vec::new();
        let mut killed = false;
        if let Some(path) = &process.cgroup_path {
            let kill = path.join("cgroup.kill");
            if kill.exists() {
                match fs::write(&kill, "1") {
                    Ok(()) => killed = true,
                    Err(failure) if failure.kind() == std::io::ErrorKind::NotFound => {}
                    Err(failure) => {
                        failures.push(format!("failed to write {}: {failure}", kill.display()))
                    }
                }
            }
        }
        // Kill the namespace init first. The wrapper reaps it, so its overlay
        // mounts are gone before a subsequent holder tries to mount the same upper.
        if !killed && let Some(init) = &process.init {
            match rustix::process::pidfd_send_signal(init, rustix::process::Signal::KILL) {
                Ok(()) | Err(rustix::io::Errno::SRCH) => {
                    killed = true;
                    // Resume the wrapper if process-group SIGSTOP froze it so it can reap init and exit.
                    let _ = unsafe { libc::kill(process.child.id() as libc::pid_t, libc::SIGCONT) };
                }
                Err(failure) => failures.push(format!("failed to stop namespace init: {failure}")),
            }
        }
        if !killed && unsafe { libc::kill(-process.process_group, libc::SIGKILL) } != 0 {
            let failure = std::io::Error::last_os_error();
            if failure.raw_os_error() != Some(libc::ESRCH) {
                failures.push(format!("failed to kill process group: {failure}"));
            }
        }
        // Sweep the mount namespace to include descendants outside the group and cgroup.
        // Keep the namespace fd open throughout so its inode cannot be reused.
        let swept = process
            .namespace_fd
            .as_ref()
            .map(|_| super::signal_namespace_processes(process.mount_namespace, libc::SIGKILL));
        if let Err(failure) = process.child.wait() {
            failures.push(format!("failed to reap child process: {failure}"));
        }
        if let Some(Err(failure)) = swept {
            failures.push(format!("failed to sweep branch mount namespace: {failure}"));
        }
        if failures.is_empty() {
            Ok(())
        } else {
            // Retain failed resources so cleanup can retry.
            self.processes
                .lock()
                .map_err(|_| BackendError::new("Processes lock poisoned"))?
                .insert(environment_id.to_string(), process);
            Err(BackendError::new(failures.join("; ")))
        }
    }

    pub fn cleanup(&self, environment_id: &str) -> Result<(), BackendError> {
        self.stop(environment_id)?;
        if let Some(network) = self.network.get() {
            network.release(environment_id).map_err(error)?;
        }
        if let Some(root) = &self.cgroup_root {
            let path = root.join(sanitize(environment_id));
            if path.join("cgroup.kill").exists() {
                cgroup::remove_tree(&path).map_err(error)?;
            } else {
                for leaf in ["holder", "cmds", "bg", ""] {
                    match fs::remove_dir(path.join(leaf)) {
                        Ok(()) => (),
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
                        Err(failure) => return Err(error(failure)),
                    }
                }
            }
        }
        if let Some(instance) = &self.intercept {
            instance.release(environment_id, false).map_err(error)?;
        }
        Ok(())
    }

    pub fn stop_all(&self) {
        let mut owned = Vec::new();
        if let Ok(mut processes) = self.processes.lock() {
            for (_, process) in processes.drain() {
                let _ = unsafe { libc::kill(-process.process_group, libc::SIGKILL) };
                owned.push(process);
            }
        }
        let mut swept = std::collections::BTreeSet::new();
        for process in &owned {
            if process.namespace_fd.is_some() && swept.insert(process.mount_namespace) {
                let _ = super::signal_namespace_processes(process.mount_namespace, libc::SIGKILL);
            }
        }
        for mut process in owned {
            let _ = process.child.wait();
        }
    }

    fn process(&self, environment_id: &str) -> Result<AgentProcessRef, BackendError> {
        let processes = self
            .processes
            .lock()
            .map_err(|_| BackendError::new("Processes lock poisoned"))?;
        let process = processes
            .get(environment_id)
            .ok_or_else(|| BackendError::new("unknown process environment"))?;
        Ok(AgentProcessRef {
            process_group: process.process_group,
            cgroup_path: process.cgroup_path.clone(),
            mount_namespace: process.mount_namespace,
        })
    }
}

struct AgentProcessRef {
    process_group: libc::pid_t,
    cgroup_path: Option<PathBuf>,
    mount_namespace: u64,
}

fn signal_group(group: libc::pid_t, signal: libc::c_int) -> Result<(), BackendError> {
    if unsafe { libc::kill(-group, signal) } == 0 {
        return Ok(());
    }
    let failure = std::io::Error::last_os_error();
    if failure.raw_os_error() == Some(libc::ESRCH) { Ok(()) } else { Err(error(failure)) }
}

impl AgentProcessRef {
    fn stop_namespace_writers(&self) -> Result<bool, BackendError> {
        let host = fs::metadata("/proc/self/ns/mnt").map_err(error)?.ino();
        let mut stopped = true;
        for entry in fs::read_dir("/proc").map_err(error)? {
            let entry = entry.map_err(error)?;
            let Some(pid) = entry.file_name().to_str().and_then(|name| name.parse::<libc::pid_t>().ok()) else { continue };
            let read = |path| match fs::read_to_string(path) {
                Ok(value) => Ok(Some(value)),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound || err.raw_os_error() == Some(libc::ESRCH) => Ok(None),
                Err(err) => Err(error(err)),
            };
            let Some(stat) = read(entry.path().join("stat"))? else { continue };
            let Some((_, fields)) = stat.rsplit_once(") ") else { return Err(BackendError::new("invalid process stat")); };
            let mut fields = fields.split_whitespace();
            let state = fields.next();
            let group = fields.nth(1).and_then(|value| value.parse::<libc::pid_t>().ok());
            if group != Some(self.process_group) && (host == self.mount_namespace
                || !fs::metadata(entry.path().join("ns/mnt")).is_ok_and(|ns| ns.ino() == self.mount_namespace)) {
                continue;
            }
            if state == Some("Z") { continue; }
            if unsafe { libc::kill(pid, libc::SIGSTOP) } != 0 {
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::ESRCH) { continue; }
                return Err(error(err));
            }
            let tasks = match fs::read_dir(entry.path().join("task")) {
                Ok(tasks) => tasks,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound || err.raw_os_error() == Some(libc::ESRCH) => continue,
                Err(err) => return Err(error(err)),
            };
            for task in tasks {
                let task = task.map_err(error)?;
                if let Some(stat) = read(task.path().join("stat"))? {
                    stopped &= stat.rsplit_once(") ").is_some_and(|(_, fields)| {
                        matches!(fields.as_bytes().first(), Some(b'T' | b't' | b'Z' | b'X'))
                    });
                }
            }
        }
        Ok(stopped)
    }
}
