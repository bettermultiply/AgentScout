
use std::ffi::CString;
use std::fs::File;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::{ffi::OsStrExt, fs::MetadataExt};
use std::path::Path;

use super::super::util::*;
use crate::runtime::backend::BackendError;

const RESOLVE_NO_XDEV: u64 = 0x01;
const RESOLVE_NO_SYMLINKS: u64 = 0x04;
const RESOLVE_IN_ROOT: u64 = 0x10;
const REPLAY_RESOLVE: u64 = RESOLVE_IN_ROOT | RESOLVE_NO_SYMLINKS | RESOLVE_NO_XDEV;

#[repr(C)]
pub(crate) struct OpenHow {
    flags: u64,
    mode: u64,
    resolve: u64,
}

/// Replay opens each managed mount from the namespace root, then keeps all
/// mutations inside that mount without following symlinks.
pub(crate) struct SafeRoot {
    fd: OwnedFd,
}

impl SafeRoot {
    pub(crate) fn open(pid: u32) -> Result<Self, BackendError> {
        Self::open_path(Path::new(&format!("/proc/{pid}/root")))
    }

    pub(crate) fn open_path(path: &Path) -> Result<Self, BackendError> {
        let path = CString::new(path.as_os_str().as_bytes())
            .map_err(|_| BackendError::new("invalid target root path"))?;
        let fd = unsafe {
            libc::open(
                path.as_ptr(),
                libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return Err(error(std::io::Error::last_os_error()));
        }
        Ok(Self {
            fd: unsafe { OwnedFd::from_raw_fd(fd) },
        })
    }

    pub(crate) fn mount(&self, path: &str) -> Result<Self, BackendError> {
        let path = normalize_relative_path(path)?;
        let fd = openat2(&self.fd, if path.is_empty() { "." } else { &path },
            libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC, 0,
            RESOLVE_IN_ROOT | RESOLVE_NO_SYMLINKS)?;
        Ok(Self { fd })
    }

    pub(crate) fn open_dir(&self, path: &str, create: bool) -> Result<OwnedFd, BackendError> {
        if path.is_empty() || path == "." {
            let fd = unsafe { libc::dup(self.fd.as_raw_fd()) };
            if fd < 0 {
                return Err(error(std::io::Error::last_os_error()));
            }
            return Ok(unsafe { OwnedFd::from_raw_fd(fd) });
        }
        let mut current: Option<OwnedFd> = None;
        let mut prefix = String::new();
        for component in path.split('/') {
            if component.is_empty() || component == "." {
                continue;
            }
            if !prefix.is_empty() {
                prefix.push('/');
            }
            prefix.push_str(component);
            match openat2(
                &self.fd, &prefix,
                libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC,
                0,
                REPLAY_RESOLVE,
            ) {
                Ok(fd) => current = Some(fd),
                Err(value) if create && value.message.contains("No such file") => {
                    let parent = match &current {
                        Some(parent) => unsafe {
                            OwnedFd::from_raw_fd(libc::dup(parent.as_raw_fd()))
                        },
                        None => unsafe { OwnedFd::from_raw_fd(libc::dup(self.fd.as_raw_fd())) },
                    };
                    let name = CString::new(component)
                        .map_err(|_| BackendError::new("invalid target directory name"))?;
                    if unsafe { libc::mkdirat(parent.as_raw_fd(), name.as_ptr(), 0o700) } != 0 {
                        return Err(error(std::io::Error::last_os_error()));
                    }
                    current = Some(openat2(
                        &self.fd, &prefix,
                        libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC,
                        0,
                        REPLAY_RESOLVE,
                    )?);
                }
                Err(value) => return Err(value),
            }
        }
        current.ok_or_else(|| BackendError::new("target path has no components"))
    }

    pub(crate) fn parent(
        &self,
        path: &str,
        create: bool,
    ) -> Result<(OwnedFd, String), BackendError> {
        let path = normalize_relative_path(path)?;
        let (parent, name) = path
            .rsplit_once('/')
            .map(|(parent, name)| (parent.to_string(), name.to_string()))
            .unwrap_or_else(|| (String::new(), path));
        if name.is_empty() {
            return Err(BackendError::new("target path has no file name"));
        }
        Ok((self.open_dir(&parent, create)?, name))
    }

    pub(crate) fn remove(&self, path: &str) -> Result<(), BackendError> {
        let path = normalize_relative_path(path)?;
        if path.is_empty() {
            return Err(BackendError::new("refusing to remove target root"));
        }
        let (parent, name) = match self.parent(&path, false) {
            Ok(value) => value,
            Err(value) if value.message.contains("No such file") => return Ok(()),
            Err(value) => return Err(value),
        };
        let c_name = CString::new(name.clone())
            .map_err(|_| BackendError::new("invalid target file name"))?;
        let mut stat: libc::stat = unsafe { std::mem::zeroed() };
        let result = unsafe {
            libc::fstatat(
                parent.as_raw_fd(),
                c_name.as_ptr(),
                &mut stat,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        };
        if result != 0 {
            let value = std::io::Error::last_os_error();
            if value.kind() == std::io::ErrorKind::NotFound {
                return Ok(());
            }
            return Err(error(value));
        }
        if (stat.st_mode & libc::S_IFMT) == libc::S_IFDIR {
            let child = openat2(
                &parent, &name,
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                0,
                REPLAY_RESOLVE,
            )?;
            remove_dir_fd(&child)?;
            if unsafe { libc::unlinkat(parent.as_raw_fd(), c_name.as_ptr(), libc::AT_REMOVEDIR) }
                != 0
            {
                return Err(error(std::io::Error::last_os_error()));
            }
        } else if unsafe { libc::unlinkat(parent.as_raw_fd(), c_name.as_ptr(), 0) } != 0 {
            return Err(error(std::io::Error::last_os_error()));
        }
        Ok(())
    }

    pub(crate) fn mkdir(&self, path: &str, mode: u32, uid: u32, gid: u32) -> Result<(), BackendError> {
        let path = normalize_relative_path(path)?;
        let (parent, name) = self.parent(&path, true)?;
        let c_name = CString::new(name.clone())
            .map_err(|_| BackendError::new("invalid target directory name"))?;
        let mut stat: libc::stat = unsafe { std::mem::zeroed() };
        let exists = unsafe {
            libc::fstatat(
                parent.as_raw_fd(),
                c_name.as_ptr(),
                &mut stat,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        } == 0;
        if exists {
            if (stat.st_mode & libc::S_IFMT) == libc::S_IFDIR {
                return Ok(());
            }
            self.remove(&path)?;
        }
        if unsafe { libc::mkdirat(parent.as_raw_fd(), c_name.as_ptr(), 0o700) } != 0 {
            return Err(error(std::io::Error::last_os_error()));
        }
        // Replay is privileged, but a new directory belongs to the source branch's owner.
        let directory = File::from(openat2(
            &parent, &name,
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
            0, REPLAY_RESOLVE,
        )?);
        set_owner(&directory, uid, gid)?;
        if unsafe { libc::fchmod(directory.as_raw_fd(), mode & 0o7777) } != 0 {
            return Err(error(std::io::Error::last_os_error()));
        }
        Ok(())
    }

    pub(crate) fn write_file(
        &self,
        path: &str,
        source: &Path,
        mode: u32,
        uid: u32,
        gid: u32,
    ) -> Result<(), BackendError> {
        let path = normalize_relative_path(path)?;
        let (parent, name) = self.parent(&path, true)?;
        let c_name = CString::new(name.clone())
            .map_err(|_| BackendError::new("invalid target file name"))?;
        let mut stat: libc::stat = unsafe { std::mem::zeroed() };
        let exists = unsafe {
            libc::fstatat(
                parent.as_raw_fd(),
                c_name.as_ptr(),
                &mut stat,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        } == 0;
        let regular = exists && (stat.st_mode & libc::S_IFMT) == libc::S_IFREG;
        let replace = exists && (!regular || stat.st_nlink > 1);
        if replace {
            self.remove(&path)?;
        }
        let created = !exists || replace;
        let flags = libc::O_WRONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC
            | if created { libc::O_CREAT | libc::O_EXCL } else { libc::O_TRUNC };
        let mut input = File::open(source).map_err(error)?;
        let mut output = File::from(openat2(
            &parent, &name, flags, if created { 0o600 } else { 0 }, REPLAY_RESOLVE,
        )?);
        std::io::copy(&mut input, &mut output).map_err(error)?;
        if created {
            let (uid, gid) = if regular { (stat.st_uid, stat.st_gid) } else { (uid, gid) };
            set_owner(&output, uid, gid)?;
        }
        if unsafe { libc::fchmod(output.as_raw_fd(), mode & 0o7777) } != 0 {
            return Err(error(std::io::Error::last_os_error()));
        }
        Ok(())
    }

    pub(crate) fn symlink(&self, path: &str, target: &Path, uid: u32, gid: u32) -> Result<(), BackendError> {
        let path = normalize_relative_path(path)?;
        let (parent, name) = self.parent(&path, true)?;
        let c_name = CString::new(name.as_bytes()).map_err(|_| BackendError::new("invalid symlink name"))?;
        let c_target = CString::new(target.as_os_str().as_bytes())
            .map_err(|_| BackendError::new("invalid symlink target"))?;
        if unsafe { libc::symlinkat(c_target.as_ptr(), parent.as_raw_fd(), c_name.as_ptr()) } != 0 {
            return Err(error(std::io::Error::last_os_error()));
        }
        let link = File::from(openat2_name(
            &parent, &c_name, libc::O_PATH | libc::O_NOFOLLOW | libc::O_CLOEXEC, 0, REPLAY_RESOLVE,
        )?);
        set_owner(&link, uid, gid)
    }
}

fn set_owner(file: &File, uid: u32, gid: u32) -> Result<(), BackendError> {
    let metadata = file.metadata().map_err(error)?;
    if (metadata.uid(), metadata.gid()) != (uid, gid)
        && unsafe {
            libc::fchownat(file.as_raw_fd(), c"".as_ptr(), uid, gid, libc::AT_EMPTY_PATH | libc::AT_SYMLINK_NOFOLLOW)
        } != 0
    {
        return Err(error(std::io::Error::last_os_error()));
    }
    Ok(())
}

fn openat2(fd: &OwnedFd, path: &str, flags: libc::c_int, mode: u32, resolve: u64) -> Result<OwnedFd, BackendError> {
    let path = CString::new(path).map_err(|_| BackendError::new("invalid target-relative path"))?;
    openat2_name(fd, &path, flags, mode, resolve)
}

fn openat2_name(fd: &OwnedFd, path: &std::ffi::CStr, flags: libc::c_int, mode: u32, resolve: u64) -> Result<OwnedFd, BackendError> {
    let how = OpenHow { flags: flags as u64, mode: mode as u64, resolve };
    let result = unsafe {
        libc::syscall(libc::SYS_openat2, fd.as_raw_fd(), path.as_ptr(), &how, std::mem::size_of::<OpenHow>())
    };
    if result < 0 {
        return Err(error(std::io::Error::last_os_error()));
    }
    Ok(unsafe { OwnedFd::from_raw_fd(result as libc::c_int) })
}

pub(crate) fn remove_dir_fd(fd: &OwnedFd) -> Result<(), BackendError> {
    let dup = unsafe { libc::dup(fd.as_raw_fd()) };
    if dup < 0 {
        return Err(error(std::io::Error::last_os_error()));
    }
    let directory = unsafe { libc::fdopendir(dup) };
    if directory.is_null() {
        let value = std::io::Error::last_os_error();
        unsafe { libc::close(dup) };
        return Err(error(value));
    }
    loop {
        let entry = unsafe { libc::readdir(directory) };
        if entry.is_null() {
            break;
        }
        let name = unsafe { std::ffi::CStr::from_ptr((*entry).d_name.as_ptr()) };
        let bytes = name.to_bytes();
        if bytes == b"." || bytes == b".." {
            continue;
        }
        let mut stat: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe {
            libc::fstatat(
                fd.as_raw_fd(),
                name.as_ptr(),
                &mut stat,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        } != 0
        {
            unsafe { libc::closedir(directory) };
            return Err(error(std::io::Error::last_os_error()));
        }
        if (stat.st_mode & libc::S_IFMT) == libc::S_IFDIR {
            let child = match openat2_name(fd, name,
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC, 0, REPLAY_RESOLVE) {
                Ok(child) => child,
                Err(error) => {
                    unsafe { libc::closedir(directory) };
                    return Err(error);
                }
            };
            if let Err(value) = remove_dir_fd(&child) {
                unsafe { libc::closedir(directory) };
                return Err(value);
            }
            if unsafe { libc::unlinkat(fd.as_raw_fd(), name.as_ptr(), libc::AT_REMOVEDIR) } != 0 {
                unsafe { libc::closedir(directory) };
                return Err(error(std::io::Error::last_os_error()));
            }
        } else if unsafe { libc::unlinkat(fd.as_raw_fd(), name.as_ptr(), 0) } != 0 {
            unsafe { libc::closedir(directory) };
            return Err(error(std::io::Error::last_os_error()));
        }
    }
    unsafe { libc::closedir(directory) };
    Ok(())
}
