use super::*;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

pub(super) struct Storage {
    directory: PathBuf,
    pub(super) image: Option<PathBuf>,
    state: Mutex<MountState>,
}

struct MountState {
    lock: Option<fs::File>,
    loop_device: Option<PathBuf>,
    mounted: bool,
}

impl Storage {
    pub(super) fn mount(directory: &Path) -> Result<Self, BackendError> {
        if unsafe { libc::geteuid() } != 0 {
            return Err(BackendError::new("the filesystem runtime requires root"));
        }
        let metadata = fs::symlink_metadata(directory).map_err(error)?;
        if !metadata.is_dir() || directory == Path::new("/") {
            return Err(BackendError::new(
                "filesystem state must be a dedicated directory, not a symlink",
            ));
        }
        let image = directory.with_extension("btrfs.img");
        if image == directory {
            return Err(BackendError::new(
                "state_directory must differ from the image path",
            ));
        }
        if rustix::fs::statfs(directory).map_err(error)?.f_type
            == libc::BTRFS_SUPER_MAGIC as rustix::fs::FsWord
        {
            let mountinfo = fs::read_to_string("/proc/self/mountinfo").map_err(error)?;
            if native_mount(&mountinfo, directory)
                && !rustix::fs::statvfs(directory)
                    .map_err(error)?
                    .f_flag
                    .contains(rustix::fs::StatVfsMountFlags::RDONLY)
            {
                if metadata.uid() != 0 {
                    return Err(BackendError::new(
                        "native Btrfs state directory must be owned by root",
                    ));
                }
                // A second startup can see the first Adapter's loop mount as Btrfs.
                // Check the existing image lock before touching that mount.
                let _image_lock = if image.exists() {
                    Some(lock_file(&image, false)?)
                } else {
                    None
                };
                fs::set_permissions(directory, fs::Permissions::from_mode(0o700)).map_err(error)?;
                let lock = lock_file(&directory.join(".storage.lock"), true)?;
                return Ok(Self {
                    directory: directory.to_owned(),
                    image: None,
                    state: Mutex::new(MountState {
                        lock: Some(lock),
                        loop_device: None,
                        mounted: false,
                    }),
                });
            }
            eprintln!(
                "filesystem: {} is not a separate writable Btrfs mount; using a loop image",
                directory.display()
            );
        }
        let file = lock_file(&image, true)?;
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
        if file.metadata().map_err(error)?.len() == 0 {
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
        let device = PathBuf::from(device.trim());
        let mut storage = Self {
            directory: directory.to_owned(),
            image: Some(image),
            state: Mutex::new(MountState {
                lock: Some(file),
                loop_device: Some(device.clone()),
                mounted: false,
            }),
        };
        sys_mount::mount(
            Some(&device),
            directory,
            Some("btrfs"),
            libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC,
            Some("discard=async"),
        )
        .map_err(error)?;
        storage.state.get_mut().map_err(error)?.mounted = true;
        fs::set_permissions(directory, fs::Permissions::from_mode(0o700)).map_err(error)?;
        Ok(storage)
    }
}

impl Storage {
    pub(super) fn close(&self) -> Result<(), BackendError> {
        let mut state = self.state.lock().map_err(error)?;
        if state.mounted {
            sys_mount::unmount(&self.directory, 0).map_err(|failure| {
                BackendError::new(format!("unmount {}: {failure}", self.directory.display()))
            })?;
            state.mounted = false;
        }
        if let Some(device) = &state.loop_device {
            run(Command::new("losetup").arg("--detach").arg(device))?;
            state.loop_device = None;
        }
        state.lock.take();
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

fn native_mount(mountinfo: &str, directory: &Path) -> bool {
    mountinfo.lines().any(|line| {
        let Some((left, right)) = line.split_once(" - ") else {
            return false;
        };
        let mut fields = left.split_whitespace().skip(4);
        let Some((target, options)) = fields.next().zip(fields.next()) else {
            return false;
        };
        right.split_whitespace().next() == Some("btrfs")
            && options.split(',').any(|option| option == "rw")
            && super::mounts::unescape_mount_path(target) == directory
    })
}

fn lock_file(path: &Path, create: bool) -> Result<fs::File, BackendError> {
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(create)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(error)?;
    let metadata = file.metadata().map_err(error)?;
    if !metadata.is_file()
        || metadata.uid() != 0
        || metadata.mode() & 0o077 != 0
        || metadata.nlink() != 1
    {
        return Err(BackendError::new(format!(
            "{} must be a root-owned private regular file",
            path.display()
        )));
    }
    sys_mount::check(unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) })
        .map_err(|failure| BackendError::new(format!("lock {}: {failure}", path.display())))?;
    Ok(file)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_storage_requires_an_exact_writable_btrfs_mount() {
        let mounts = "40 21 0:25 /@state /var/tmp/native\\040state rw - btrfs /dev/vdb rw\n41 21 0:25 /@ro /var/tmp/readonly ro - btrfs /dev/vdb rw\n42 21 254:1 / /var/tmp/ext4 rw - ext4 /dev/vda1 rw";
        assert!(native_mount(mounts, Path::new("/var/tmp/native state")));
        for path in [
            "/var/tmp/native state/ordinary",
            "/var/tmp/readonly",
            "/var/tmp/ext4",
        ] {
            assert!(!native_mount(mounts, Path::new(path)), "{path}");
        }
    }
}
