use std::fs;
use std::io::{self, Read, Seek};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub(crate) fn delegated_root() -> Option<PathBuf> {
    let membership = fs::read_to_string("/proc/self/cgroup").ok()?;
    let relative = membership
        .lines()
        .find_map(|line| line.strip_prefix("0::"))?;
    let base = Path::new("/sys/fs/cgroup");
    verified_root(&base.join(relative.trim_start_matches('/')))
        .ok()
        .flatten()
}

pub(super) fn verified_root(path: &Path) -> io::Result<Option<PathBuf>> {
    let base = Path::new("/sys/fs/cgroup");
    if !path.is_absolute() || !path.starts_with(base) {
        return Err(io::Error::other("invalid filesystem cgroup root"));
    }
    let root = match path.canonicalize() {
        Ok(root) => root,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    if !root.starts_with(base) || !root.join("cgroup.controllers").exists() {
        return Err(io::Error::other("not a filesystem cgroup v2 root"));
    }
    Ok(Some(root))
}

pub fn id(path: &Path) -> io::Result<u64> {
    #[repr(C)]
    struct Handle {
        bytes: libc::c_uint,
        kind: libc::c_int,
        id: u64,
    }
    let path = std::ffi::CString::new(path.as_os_str().as_bytes())?;
    let mut handle = Handle {
        bytes: 8,
        kind: 0,
        id: 0,
    };
    let mut mount = 0;
    let result = unsafe {
        libc::syscall(
            libc::SYS_name_to_handle_at,
            libc::AT_FDCWD,
            path.as_ptr(),
            &mut handle,
            &mut mount,
            0,
        )
    };
    if result < 0 {
        return Err(io::Error::last_os_error());
    }
    if handle.bytes != 8 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unexpected cgroup handle size",
        ));
    }
    Ok(handle.id)
}

pub fn kill(path: &Path) -> io::Result<()> {
    fs::write(path.join("cgroup.kill"), "1")
}

pub fn wait_empty(path: &Path, deadline: Instant) -> io::Result<()> {
    loop {
        let events = fs::read_to_string(path.join("cgroup.events"))?;
        if events.lines().any(|line| line == "populated 0") {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("cgroup {} is still populated", path.display()),
            ));
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

pub fn remove_tree(path: &Path) -> io::Result<()> {
    match kill(path) {
        Ok(()) => (),
        Err(error) if error.kind() == io::ErrorKind::NotFound && !path.try_exists()? => {
            return Ok(());
        }
        Err(error) => return Err(error),
    }
    wait_empty(path, Instant::now() + Duration::from_secs(2))?;
    remove_empty_tree(path)
}

fn remove_empty_tree(path: &Path) -> io::Result<()> {
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            remove_empty_tree(&entry.path())?;
        }
    }
    fs::remove_dir(path)
}

pub fn move_residuals(command: &Path, background: &Path, deadline: Instant) -> io::Result<()> {
    loop {
        let pids = fs::read_to_string(command.join("cgroup.procs"))?;
        if pids.is_empty() {
            return wait_empty(command, deadline);
        }
        for pid in pids.lines() {
            match fs::write(background.join("cgroup.procs"), pid) {
                Ok(()) => (),
                Err(error) if error.raw_os_error() == Some(libc::ESRCH) => (),
                Err(error) => return Err(error),
            }
        }
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!(
                    "could not migrate residual processes from {}",
                    command.display()
                ),
            ));
        }
    }
}

pub(crate) fn probe_freezable_root(prefix: &str, id: u64) -> Option<PathBuf> {
    let root = delegated_root()?;
    let candidate = root.join(format!("{prefix}-{}-{id}", std::process::id()));
    fs::create_dir_all(&candidate).ok()?;
    if !candidate.join("cgroup.freeze").exists() {
        let _ = fs::remove_dir(&candidate);
        return None;
    }
    Some(candidate)
}

pub(crate) fn wait_frozen(path: &Path, timeout: Duration) -> io::Result<()> {
    let mut file = fs::File::open(path.join("cgroup.events"))?;
    let deadline = Instant::now() + timeout;
    let mut events = String::new();
    loop {
        events.clear();
        file.rewind()?;
        file.read_to_string(&mut events)?;
        if events.lines().any(|line| line.trim() == "frozen 1") {
            return Ok(());
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        let mut fd = libc::pollfd {
            fd: file.as_raw_fd(),
            events: libc::POLLPRI,
            revents: 0,
        };
        let result = unsafe { libc::poll(&mut fd, 1, remaining.as_millis().max(1) as i32) };
        if result < 0 {
            let failure = io::Error::last_os_error();
            if failure.kind() != io::ErrorKind::Interrupted {
                return Err(failure);
            }
        }
    }
    Err(io::Error::new(
        io::ErrorKind::TimedOut,
        "cgroup did not report frozen=1",
    ))
}

pub(crate) fn sanitize(value: &str) -> String {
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
