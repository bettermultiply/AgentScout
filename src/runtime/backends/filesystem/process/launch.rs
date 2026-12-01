use std::io::{BufRead, BufReader, Write};
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};

use super::*;
use crate::runtime::launch_plan::MountEntry;

impl Processes {
    pub fn launch_holder(
        &self,
        context: &BackendContext,
        fragment: &LaunchFragment,
    ) -> Result<(), BackendError> {
        let id = &context.environment_id;
        let mut processes = self.processes.lock().map_err(error)?;
        if processes.contains_key(id) {
            return Ok(());
        }
        let cgroup_path = self
            .cgroup_root
            .as_ref()
            .map(|root| root.join(sanitize(id)));
        let prepared = (|| {
            if let Some(path) = &cgroup_path {
                fs::create_dir_all(path).map_err(error)?;
            }
            let (source, target) = fragment
                .holder_bind
                .as_ref()
                .ok_or_else(|| BackendError::new("namespace holder requires a socket bind"))?;
            let stage = tempfile::Builder::new()
                .prefix(".mount-root-")
                .tempdir_in(
                    source
                        .parent()
                        .ok_or_else(|| BackendError::new("missing holder directory parent"))?,
                )
                .map_err(error)?;
            let mut entries = fragment.mounts.clone();
            entries.retain(|entry| !matches!(entry, MountEntry::RoBind { source, target } if source == target && target != std::path::Path::new("/")));
            entries.push(MountEntry::Bind {
                source: source.clone(),
                target: target.clone(),
            });
            let plan = serde_json::to_vec(&serde_json::json!({
                "entries": entries,
                "stage": stage.path(),
                "socket": target.join("cmd.sock"),
                "chdir": fragment.chdir.as_deref().unwrap_or(std::path::Path::new("/")),
                "parent": std::process::id(),
                "cgroup": cgroup_path,
            }))
            .map_err(error)?;
            Ok((holder_executable()?, plan, stage))
        })();
        let (executable, plan, _stage) = prepared.inspect_err(|_| remove_cgroup(&cgroup_path))?;
        let mut command = Command::new(executable);
        crate::process::configure_parent_death_signal(&mut command);
        command
            .process_group(0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .envs(&fragment.env);
        if fragment.mounts.iter().any(|entry| {
            matches!(entry,
                MountEntry::Overlay { target, .. } if target == std::path::Path::new("/tmp")
            )
        }) && !fragment.env.contains_key("TMPDIR")
        {
            command.env("TMPDIR", "/tmp");
        }
        let mut child = command
            .spawn()
            .map_err(error)
            .inspect_err(|_| remove_cgroup(&cgroup_path))?;
        let process_group = child.id() as libc::pid_t;
        let prepared = (|| -> Result<_, BackendError> {
            child
                .stdin
                .take()
                .unwrap()
                .write_all(&plan)
                .map_err(error)?;
            let stdout = child.stdout.take().unwrap();
            let mut poll = libc::pollfd {
                fd: stdout.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            loop {
                match unsafe { libc::poll(&mut poll, 1, 2_000) } {
                    0 => return Err(BackendError::new("namespace holder readiness timed out")),
                    n if n > 0 => break,
                    _ => {
                        let failure = std::io::Error::last_os_error();
                        if failure.kind() != std::io::ErrorKind::Interrupted {
                            return Err(error(failure));
                        }
                    }
                }
            }
            let mut line = String::new();
            BufReader::new(stdout).read_line(&mut line).map_err(error)?;
            let (pid, namespace) = parse_status(&line)?;
            let init = rustix::process::pidfd_open(
                rustix::process::Pid::from_raw(pid as i32)
                    .ok_or_else(|| BackendError::new("invalid holder PID"))?,
                rustix::process::PidfdFlags::empty(),
            )
            .map_err(error)?;
            let namespace_fd = fs::File::open(format!("/proc/{pid}/ns/mnt")).map_err(error)?;
            if namespace_fd.metadata().map_err(error)?.ino() != namespace {
                return Err(BackendError::new(
                    "namespace holder reported a mismatched mount namespace",
                ));
            }
            Ok((pid, namespace, namespace_fd, init))
        })();
        let (inner_pid, mount_namespace, namespace_fd, init) = prepared.inspect_err(|_| {
            abort_launch(&mut child, process_group, &cgroup_path);
        })?;
        processes.insert(
            id.clone(),
            HolderProcess {
                child,
                process_group,
                inner_pid,
                mount_namespace,
                namespace_fd: Some(namespace_fd.into()),
                init: Some(init),
                cgroup_path,
            },
        );
        Ok(())
    }
}

pub(in super::super) fn holder_executable() -> Result<PathBuf, BackendError> {
    let executable = std::env::current_exe().map_err(error)?;
    // Cargo may put integration-test executables under build/<package>/out.
    let cargo_build_output = executable.parent().is_some_and(|parent| {
        parent.ends_with("out")
            && parent
                .ancestors()
                .nth(3)
                .is_some_and(|path| path.ends_with("build"))
    });
    let directory = executable
        .ancestors()
        .skip(1)
        .take(if cfg!(test) || cargo_build_output {
            5
        } else {
            2
        })
        .map(|path| path.join("ascout-fs-holder"))
        .find(|path| path.is_file())
        .ok_or_else(|| {
            BackendError::new(format!(
                "ascout-fs-holder is missing alongside {} (build with cargo build --bins)",
                executable.display()
            ))
        })?;
    Ok(directory)
}

fn parse_status(line: &str) -> Result<(u32, u64), BackendError> {
    let value: serde_json::Value = serde_json::from_str(line.trim()).map_err(|failure| {
        BackendError::new(format!("invalid sandbox readiness status: {failure}"))
    })?;
    let child_pid = value["child-pid"]
        .as_u64()
        .and_then(|value| u32::try_from(value).ok())
        .filter(|&pid| pid != 0)
        .ok_or_else(|| BackendError::new("sandbox status did not report child-pid"))?;
    let namespace = value["mnt-namespace"]
        .as_u64()
        .ok_or_else(|| BackendError::new("sandbox status did not report mnt-namespace"))?;
    let host_namespace = fs::metadata("/proc/self/ns/mnt").map_err(error)?.ino();
    if namespace == host_namespace {
        return Err(BackendError::new(
            "sandbox child is still in the host mount namespace",
        ));
    }
    Ok((child_pid, namespace))
}

fn abort_launch(
    child: &mut std::process::Child,
    process_group: libc::pid_t,
    cgroup_path: &Option<PathBuf>,
) {
    if let Some(path) = cgroup_path {
        let kill = path.join("cgroup.kill");
        if kill.exists() {
            let _ = fs::write(&kill, "1");
        }
    }
    unsafe {
        libc::kill(-process_group, libc::SIGKILL);
    }
    let _ = child.kill();
    let _ = child.wait();
    remove_cgroup(cgroup_path);
}

fn remove_cgroup(path: &Option<PathBuf>) {
    let Some(path) = path else {
        return;
    };
    for _ in 0..200 {
        match fs::remove_dir(path) {
            Ok(()) => return,
            Err(failure) if failure.kind() == std::io::ErrorKind::NotFound => return,
            Err(_) => std::thread::sleep(std::time::Duration::from_millis(5)),
        }
    }
    let _ = fs::remove_dir_all(path);
}
