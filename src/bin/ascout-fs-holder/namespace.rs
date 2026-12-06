use ascout::runtime::backends::filesystem::sys_mount::{self, check};
use ascout::runtime::launch_plan::{MountEntry, sandbox_root_needs_assembly};
use serde::Deserialize;
use serde_json::json;
use std::fs::{self, File};
use std::io::{self, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

#[derive(Deserialize)]
struct Plan {
    entries: Vec<MountEntry>,
    stage: PathBuf,
    spool_directory: Option<PathBuf>,
    #[serde(default)]
    private_spool: bool,
    control_fd: Option<RawFd>,
    socket: Option<PathBuf>,
    chdir: PathBuf,
    parent: u32,
    cgroup: Option<PathBuf>,
}

enum Preopened {
    None,
    Bind(OwnedFd, bool),
    Overlay {
        lowers: Vec<OwnedFd>,
        upper: OwnedFd,
        work: OwnedFd,
    },
}

fn devices(target: &Path) -> io::Result<()> {
    sys_mount::tmpfs(target, "mode=0755")?;
    for name in ["null", "zero", "full", "random", "urandom", "tty"] {
        sys_mount::bind_mount(&Path::new("/dev").join(name), &target.join(name), false)?;
    }
    for (name, source) in [
        ("fd", "/proc/self/fd"),
        ("stdin", "/proc/self/fd/0"),
        ("stdout", "/proc/self/fd/1"),
        ("stderr", "/proc/self/fd/2"),
        ("ptmx", "pts/ptmx"),
    ] {
        std::os::unix::fs::symlink(source, target.join(name))?;
    }
    sys_mount::tmpfs(&target.join("shm"), "mode=1777")?;
    fs::create_dir(target.join("pts"))?;
    sys_mount::mount(
        None,
        &target.join("pts"),
        Some("devpts"),
        libc::MS_NOSUID | libc::MS_NOEXEC,
        Some("newinstance,ptmxmode=0666,mode=0620"),
    )
}

fn preopen_sources(entries: &[MountEntry], assemble: bool) -> io::Result<Vec<Preopened>> {
    entries
        .iter()
        .map(|entry| match entry {
            MountEntry::RoBind { source, target } if !(assemble && target == Path::new("/")) => {
                if target == Path::new("/") {
                    Ok(Preopened::None)
                } else {
                    let (fd, is_dir) = sys_mount::open_path_fd(source)?;
                    Ok(Preopened::Bind(fd, is_dir))
                }
            }
            MountEntry::Bind { source, .. } => {
                let (fd, is_dir) = sys_mount::open_path_fd(source)?;
                Ok(Preopened::Bind(fd, is_dir))
            }
            MountEntry::Overlay {
                lowers,
                upper,
                work,
                ..
            } => {
                // Open all layer FDs against the host mount table before any parent overlay
                // is mounted, so nested submount lowers are never shadowed by a parent overlay.
                let lower_fds: Vec<OwnedFd> = lowers
                    .iter()
                    .rev()
                    .map(|path| sys_mount::open_dir_fd(path))
                    .collect::<io::Result<_>>()?;
                let upper_fd = sys_mount::open_dir_fd(upper)?;
                let work_fd = sys_mount::open_dir_fd(work)?;
                Ok(Preopened::Overlay {
                    lowers: lower_fds,
                    upper: upper_fd,
                    work: work_fd,
                })
            }
            _ => Ok(Preopened::None),
        })
        .collect()
}

fn setup(plan: &Plan) -> io::Result<()> {
    sys_mount::mount(
        None,
        Path::new("/"),
        None,
        libc::MS_REC | libc::MS_PRIVATE,
        None,
    )?;
    // `/proc` and `/dev` are replaced, so their bind targets may not exist on the host.
    let root_entries: Vec<_> = plan
        .entries
        .iter()
        .filter(|entry| {
            !entry
                .target()
                .is_some_and(|p| p.starts_with("/dev") || p.starts_with("/proc"))
        })
        .cloned()
        .collect();
    let assemble = sandbox_root_needs_assembly(&root_entries);
    let preopened = preopen_sources(&plan.entries, assemble)?;
    if assemble {
        sys_mount::tmpfs(&plan.stage, "mode=0755")?;
        sys_mount::mount(None, &plan.stage, None, libc::MS_UNBINDABLE, None)?;
        for entry in fs::read_dir("/")? {
            let entry = entry?;
            let name = entry.file_name();
            if name == "proc" || name == "dev" {
                continue;
            }
            let path = entry.path();
            if root_entries
                .iter()
                .any(|e| matches!(e, MountEntry::Overlay { target, .. } if target == &path))
            {
                continue;
            }
            let destination = plan.stage.join(name);
            if entry.file_type()?.is_symlink() {
                std::os::unix::fs::symlink(fs::read_link(path)?, destination)?;
            } else {
                sys_mount::bind_mount(&path, &destination, true)?;
            }
        }
    }
    for (entry, opened) in plan.entries.iter().zip(preopened.iter()) {
        let path = |absolute: &Path| -> io::Result<PathBuf> {
            if !absolute.is_absolute()
                || absolute
                    .components()
                    .any(|c| matches!(c, std::path::Component::ParentDir))
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "invalid mount target",
                ));
            }
            Ok(plan.stage.join(absolute.strip_prefix("/").unwrap()))
        };
        match (entry, opened) {
            (MountEntry::RoBind { source, target }, Preopened::None)
                if !(assemble && target == Path::new("/")) =>
            {
                sys_mount::bind_mount(source, &path(target)?, true)?
            }
            (MountEntry::RoBind { target, .. }, Preopened::Bind(fd, is_dir)) => {
                sys_mount::bind_mount_fd(fd, *is_dir, &path(target)?, true)?
            }
            (MountEntry::RoBind { .. }, _) => (),
            (MountEntry::Bind { target, .. }, Preopened::Bind(fd, is_dir)) => {
                sys_mount::bind_mount_fd(fd, *is_dir, &path(target)?, false)?
            }
            (MountEntry::Bind { source, target }, _) => {
                sys_mount::bind_mount(source, &path(target)?, false)?
            }
            (
                MountEntry::Overlay { target, .. },
                Preopened::Overlay {
                    lowers,
                    upper,
                    work,
                },
            ) => {
                let target = path(target)?;
                fs::create_dir_all(&target)?;
                sys_mount::mount_overlay_fds(lowers, Some((upper, work)), &target)?;
            }
            (MountEntry::Overlay { .. }, _) => unreachable!("overlay sources are always preopened"),
            (MountEntry::Proc { target }, _) => {
                let target = path(target)?;
                fs::create_dir_all(&target)?;
                sys_mount::mount(
                    None,
                    &target,
                    Some("proc"),
                    libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC | libc::MS_RDONLY,
                    None,
                )?;
            }
            (MountEntry::Dev { target }, _) => devices(&path(target)?)?,
            (MountEntry::Tmpfs { target }, _) => sys_mount::tmpfs(&path(target)?, "mode=0755")?,
            (MountEntry::RemountRo { target }, _) => sys_mount::readonly(&path(target)?)?,
            (MountEntry::Dir { target }, _) => fs::create_dir_all(path(target)?)?,
        }
    }
    drop(preopened);
    if assemble {
        // Mark only the root read-only. Child mounts may be writable.
        sys_mount::mount(
            None,
            &plan.stage,
            None,
            libc::MS_BIND | libc::MS_REMOUNT | libc::MS_RDONLY | libc::MS_NOSUID | libc::MS_NODEV,
            None,
        )?;
    }
    std::env::set_current_dir(&plan.stage)?;
    check(
        unsafe { libc::syscall(libc::SYS_pivot_root, c".".as_ptr(), c".".as_ptr()) } as libc::c_int,
    )?;
    check(unsafe { libc::umount2(c".".as_ptr(), libc::MNT_DETACH) })?;
    std::env::set_current_dir(&plan.chdir)?;
    // Even UID 0 in a user namespace must not regain mount capabilities on exec.
    check(unsafe { libc::prctl(libc::PR_SET_SECUREBITS, 3, 0, 0, 0) })?; // NOROOT | NOROOT_LOCKED
    check(unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) })?;
    Ok(())
}

pub fn run() -> io::Result<()> {
    let plan: Plan = serde_json::from_reader(io::stdin().lock())?;
    if unsafe { libc::getppid() } as u32 != plan.parent {
        return Err(io::Error::other("adapter exited"));
    }
    let spool = plan.spool_directory.as_deref().map(File::open).transpose()?;
    let (uid, gid) = unsafe { (libc::geteuid(), libc::getegid()) };
    let namespaces = libc::CLONE_NEWUSER | libc::CLONE_NEWNS | libc::CLONE_NEWPID;
    let cgroup = plan.cgroup.as_ref().map(File::open).transpose()?;
    // Clone while single-threaded. The child starts as PID 1 in its own namespace.
    let mut args: libc::clone_args = unsafe { std::mem::zeroed() };
    args.flags = namespaces as u64;
    args.exit_signal = libc::SIGCHLD as u64;
    if let Some(file) = &cgroup {
        args.flags |= 1 << 33; // CLONE_INTO_CGROUP
        args.cgroup = file.as_raw_fd() as u64;
    }
    let mut child = unsafe { libc::syscall(libc::SYS_clone3, &args, std::mem::size_of_val(&args)) }
        as libc::pid_t;
    drop(cgroup);
    if child < 0 {
        let failure = io::Error::last_os_error();
        if !matches!(
            failure.raw_os_error(),
            Some(libc::ENOSYS | libc::EINVAL | libc::EOPNOTSUPP | libc::EPERM | libc::EACCES)
        ) {
            return Err(failure);
        }
        if let Some(path) = &plan.cgroup {
            fs::write(path.join("cgroup.procs"), "0")?;
        }
        check(unsafe { libc::unshare(namespaces) })?;
        child = unsafe { libc::fork() };
        check(child)?;
    }
    if child != 0 {
        unsafe {
            libc::close(libc::STDOUT_FILENO);
        }
        let mut status = 0;
        loop {
            let result = unsafe { libc::waitpid(child, &mut status, 0) };
            if result == child {
                break;
            }
            if io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                check(result)?;
            }
        }
        std::process::exit(if libc::WIFEXITED(status) {
            libc::WEXITSTATUS(status)
        } else {
            1
        });
    }
    check(unsafe { libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0) })?;
    fs::write("/proc/self/setgroups", "deny")?;
    fs::write("/proc/self/uid_map", format!("{uid} {uid} 1"))?;
    fs::write("/proc/self/gid_map", format!("{gid} {gid} 1"))?;
    // The inherited proc mount still reports the PID as seen by the adapter.
    let proc_pid = fs::read_link("/proc/self")?;
    let pid: u32 = proc_pid
        .to_string_lossy()
        .parse()
        .map_err(io::Error::other)?;
    let namespace = fs::metadata("/proc/self/ns/mnt")?.ino();
    setup(&plan)?;
    let control = plan.control_fd.map(|fd| {
        check(unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) })?;
        Ok::<_, io::Error>(unsafe { UnixStream::from_raw_fd(fd) })
    }).transpose()?;
    if plan.private_spool {
        // Keep the host spool directory and anonymous control descriptor private
        // to the holder. The directory descriptor is close-on-exec.
        check(unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) })?;
    }
    let listener = if control.is_none() {
        Some(super::protocol::listen(plan.socket.as_deref()
            .ok_or_else(|| io::Error::other("missing holder control channel"))?)?)
    } else {
        None
    };
    let mount_ids = plan.entries.iter().filter_map(|entry| match entry {
        MountEntry::Overlay { target, .. } => Some(ascout::runtime::backends::filesystem::intercept::rules::mount_id(target)),
        _ => None,
    }).collect::<io::Result<Vec<_>>>()?;
    let mut ready = io::stdout().lock();
    writeln!(
        ready,
        "{}",
        json!({"child-pid": pid, "mnt-namespace": namespace, "isolated-mount-ids": mount_ids})
    )?;
    ready.flush()?;
    drop(ready);
    unsafe {
        libc::close(libc::STDOUT_FILENO);
    }
    let null = File::open("/dev/null")?;
    if null.as_raw_fd() == libc::STDOUT_FILENO {
        std::mem::forget(null);
    }
    match (control, listener) {
        (Some(control), _) => {
            let spool = spool.ok_or_else(|| io::Error::other("missing holder spool directory"))?;
            super::protocol::serve_control(control, PathBuf::from(format!("/proc/self/fd/{}", spool.as_raw_fd())))
        }
        (_, Some(listener)) => super::protocol::serve(listener),
        _ => unreachable!(),
    }
}
