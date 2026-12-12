pub(crate) mod cgroup;
pub mod handshake;
pub mod seccomp_notify;

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

const PINS: &str = "/sys/fs/bpf/ascout";

pub(crate) struct ProcessCgroupManager {
    _lock: File,
    lock_path: PathBuf,
    pub(crate) root: Option<PathBuf>,
    pins: PathBuf,
    pin_intent: bool,
}

fn locked(file: &File) -> io::Result<()> {
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn absent(result: io::Result<()>) -> io::Result<()> {
    result.or_else(|err| {
        if err.kind() == io::ErrorKind::NotFound {
            Ok(())
        } else {
            Err(err)
        }
    })
}

fn unpin(path: &Path) -> io::Result<()> {
    absent(fs::remove_dir_all(path))
}

impl ProcessCgroupManager {
    pub(crate) fn new(state: &Path) -> io::Result<Self> {
        let directory = state.join("instances");
        fs::create_dir_all(&directory)?;
        if !fs::symlink_metadata(&directory)?.is_dir() {
            return Err(io::Error::other("invalid process instance lock directory"));
        }
        let delegated = cgroup::delegated_root();
        for entry in fs::read_dir(&directory)? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(id) = name.to_str().and_then(|s| s.strip_suffix(".lock")) else {
                continue;
            };
            if id.len() != 32
                || !id.bytes().all(|b| b.is_ascii_hexdigit())
                || !entry.file_type()?.is_file()
            {
                continue;
            }
            let recover = || -> io::Result<()> {
                let mut lock = OpenOptions::new()
                    .read(true)
                    .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                    .open(entry.path())?;
                match locked(&lock) {
                    Err(err) if err.kind() == io::ErrorKind::WouldBlock => return Ok(()),
                    result => result?,
                }
                let mut recorded = String::new();
                (&mut lock).take(4096).read_to_string(&mut recorded)?;
                let (parent, pins) = recorded.split_once('\n').ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidData, "invalid instance lock record")
                })?;
                if !matches!(pins, "" | "pins") {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "invalid pin intent",
                    ));
                }
                if !parent.is_empty()
                    && let Some(parent) = cgroup::verified_root(Path::new(parent))?
                {
                    quiesce(&parent.join(format!("ascout-inst-{id}")))?;
                }
                if pins == "pins" {
                    unpin(&Path::new(PINS).join(format!("inst-{id}")))?;
                }
                absent(fs::remove_file(entry.path()))
            };
            if let Err(err) = recover() {
                tracing::warn!(%id, %err, "process instance recovery deferred");
            }
        }
        let mut random = [0_u8; 16];
        File::open("/dev/urandom")?.read_exact(&mut random)?;
        let id: String = random.iter().map(|b| format!("{b:02x}")).collect();
        let lock_path = directory.join(format!("{id}.lock"));
        let mut lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&lock_path)?;
        locked(&lock)?;
        let mut owner = Self {
            _lock: lock.try_clone()?,
            lock_path,
            root: None,
            pins: Path::new(PINS).join(format!("inst-{id}")),
            pin_intent: false,
        };
        if let Some(parent) = delegated {
            let candidate = parent.join(format!("ascout-inst-{id}"));
            lock.write_all(parent.as_os_str().as_encoded_bytes())?;
            lock.write_all(b"\n")?;
            lock.sync_data()?;
            if fs::create_dir(&candidate).is_ok() {
                owner.root = Some(candidate);
            } else {
                lock.set_len(0)?;
                use std::io::Seek;
                lock.rewind()?;
                lock.write_all(b"\n")?;
                lock.sync_data()?;
            }
        } else {
            lock.write_all(b"\n")?;
            lock.sync_data()?;
        }
        Ok(owner)
    }

    pub(crate) fn interception_ready(&self) -> bool {
        self.root.as_ref().is_some_and(|path| {
            path.join("cgroup.kill").exists()
                && path.join("cgroup.freeze").exists()
                && cgroup::id(path).is_ok()
        })
    }

    pub(crate) fn prepare_pins(&mut self, backend: &str) -> io::Result<PathBuf> {
        fs::create_dir_all(self.pins.parent().unwrap())?;
        if !self.pin_intent {
            (&self._lock).write_all(b"pins")?;
            self._lock.sync_data()?;
            self.pin_intent = true;
        }
        fs::create_dir_all(&self.pins)?;
        let path = self.pins.join(backend);
        fs::create_dir(&path)?;
        Ok(path)
    }

    pub(crate) fn prepare_environment(path: &Path) -> io::Result<()> {
        for group in ["holder", "cmds", "bg"] {
            fs::create_dir_all(path.join(group))?;
        }
        Ok(())
    }

    pub(crate) fn prepare_command(
        environment: &Path,
        command: u64,
    ) -> io::Result<Option<(PathBuf, PathBuf)>> {
        if !environment.join("cgroup.kill").exists() {
            return Ok(None);
        }
        let path = environment.join("cmds").join(format!("cmd-{command}"));
        fs::create_dir(&path)?;
        Ok(Some((path, environment.join("bg"))))
    }

    pub(crate) fn admit(
        socket: &std::os::unix::net::UnixStream,
        path: &Path,
        cancel: &crate::runtime::backend::CancelHandle,
        register: impl FnOnce() -> io::Result<()>,
    ) -> Result<(), crate::runtime::backend::BackendError> {
        handshake::admit(socket, path, cancel, register)
    }

    pub(crate) fn admit_with_listener(
        socket: &std::os::unix::net::UnixStream,
        path: &Path,
        cancel: &crate::runtime::backend::CancelHandle,
        expect_listener: bool,
        register: impl FnOnce() -> io::Result<()>,
    ) -> Result<(Option<std::os::fd::OwnedFd>, handshake::GoGate), crate::runtime::backend::BackendError> {
        handshake::admit_with_listener(socket, path, cancel, expect_listener, register)
    }
}

fn quiesce(root: &Path) -> io::Result<()> {
    if root.join("cgroup.kill").exists() {
        cgroup::remove_tree(root)
    } else {
        absent(fs::remove_dir(root))
    }
}

impl Drop for ProcessCgroupManager {
    fn drop(&mut self) {
        if let Err(err) = self
            .root
            .as_deref()
            .map_or(Ok(()), quiesce)
            .and_then(|()| {
                if self.pin_intent {
                    unpin(&self.pins)
                } else {
                    Ok(())
                }
            })
            .and_then(|()| absent(fs::remove_file(&self.lock_path)))
        {
            tracing::warn!(%err, "process instance cleanup deferred");
        }
    }
}
