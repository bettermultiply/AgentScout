use super::*;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

pub(super) struct Storage {
    directory: PathBuf,
    pub(super) image: PathBuf,
    device: PathBuf,
    state: Mutex<MountState>,
    _image_lock: fs::File,
}

enum MountState {
    Detached,
    LoopAttached,
    Mounted,
}

impl Storage {
    pub(super) fn mount(directory: &Path) -> Result<Self, BackendError> {
        if unsafe { libc::geteuid() } != 0 {
            return Err(BackendError::new("the filesystem runtime requires root"));
        }
        let image = directory.with_extension("btrfs.img");
        if image == directory {
            return Err(BackendError::new(
                "state_directory must differ from the image path",
            ));
        }
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&image)
            .map_err(error)?;
        let metadata = file.metadata().map_err(error)?;
        if !metadata.is_file()
            || metadata.uid() != 0
            || metadata.mode() & 0o077 != 0
            || metadata.nlink() != 1
        {
            return Err(BackendError::new(
                "filesystem image must be a root-owned private regular file",
            ));
        }
        sys_mount::check(unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) })
            .map_err(error)?;
        if fs::read_dir(directory).map_err(error)?.next().is_some() {
            return Err(BackendError::new(
                "filesystem state mount point must be empty",
            ));
        }
        let source = PathBuf::from(format!(
            "/proc/{}/fd/{}",
            std::process::id(),
            file.as_raw_fd()
        ));
        if metadata.len() == 0 {
            file.set_len(64 * 1024 * 1024 * 1024).map_err(error)?;
            if let Err(failure) = run(Command::new("mkfs.btrfs")
                .args(["-f", "--nodiscard"])
                .arg(&source))
            {
                let _ = file.set_len(0);
                return Err(failure);
            }
        }
        let device = match run(Command::new("losetup")
            .args(["--find", "--show", "--direct-io=on"])
            .arg(&source))
        {
            Ok(device) => device,
            Err(failure) => {
                eprintln!("filesystem: loop direct I/O failed; retrying buffered: {failure}");
                run(Command::new("losetup")
                    .args(["--find", "--show"])
                    .arg(&source))?
            }
        };
        let mut storage = Self {
            directory: directory.to_owned(),
            image,
            device: PathBuf::from(device.trim()),
            state: Mutex::new(MountState::LoopAttached),
            _image_lock: file,
        };
        sys_mount::mount(
            Some(&storage.device),
            directory,
            Some("btrfs"),
            libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC,
            Some("discard=async"),
        )
        .map_err(error)?;
        *storage.state.get_mut().map_err(error)? = MountState::Mounted;
        fs::set_permissions(directory, fs::Permissions::from_mode(0o700)).map_err(error)?;
        Ok(storage)
    }
}

impl Storage {
    pub(super) fn close(&self) -> Result<(), BackendError> {
        let mut state = self.state.lock().map_err(error)?;
        if matches!(*state, MountState::Mounted) {
            sys_mount::unmount(&self.directory, 0).map_err(|failure| {
                BackendError::new(format!("unmount {}: {failure}", self.directory.display()))
            })?;
            *state = MountState::LoopAttached;
        }
        if matches!(*state, MountState::LoopAttached) {
            run(Command::new("losetup").arg("--detach").arg(&self.device))?;
            *state = MountState::Detached;
        }
        Ok(())
    }
}

impl Drop for Storage {
    fn drop(&mut self) {
        if let Err(failure) = self.close() {
            eprintln!("filesystem: {failure}");
        }
    }
}

fn run(command: &mut Command) -> Result<String, BackendError> {
    let output = command.output().map_err(error)?;
    if !output.status.success() {
        return Err(BackendError::new(format!(
            "{command:?}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    String::from_utf8(output.stdout).map_err(error)
}
