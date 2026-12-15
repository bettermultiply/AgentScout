use rustix::fs::{Mode, OFlags, open};
use std::ffi::{CString, OsStr};
use std::fs::{self, File};
use std::io;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

pub fn check(result: libc::c_int) -> io::Result<()> {
    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn cstr(value: &OsStr) -> io::Result<CString> {
    CString::new(value.as_bytes()).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))
}

pub fn enter_mount_ns() -> io::Result<()> {
    check(unsafe { libc::unshare(libc::CLONE_NEWNS) })?;
    mount(
        None,
        Path::new("/"),
        None,
        libc::MS_REC | libc::MS_PRIVATE,
        None,
    )
}

pub fn mount(
    source: Option<&Path>,
    target: &Path,
    kind: Option<&str>,
    flags: libc::c_ulong,
    data: Option<&str>,
) -> io::Result<()> {
    let source = source.map(|p| cstr(p.as_os_str())).transpose()?;
    let target_name = cstr(target.as_os_str())?;
    let kind = kind.map(CString::new).transpose()?;
    let data = data.map(CString::new).transpose()?;
    let ptr = |s: Option<&CString>| s.map_or(std::ptr::null(), |s| s.as_ptr());
    check(unsafe {
        libc::mount(
            ptr(source.as_ref()),
            target_name.as_ptr(),
            ptr(kind.as_ref()),
            flags,
            ptr(data.as_ref()).cast(),
        )
    })
    .map_err(|err| io::Error::new(err.kind(), format!("mount {target:?} {kind:?}: {err}")))
}

pub fn umount_detach(target: &Path) -> io::Result<()> {
    unmount(target, libc::MNT_DETACH)
}

pub(super) fn unmount(target: &Path, flags: libc::c_int) -> io::Result<()> {
    let target_name = cstr(target.as_os_str())?;
    check(unsafe { libc::umount2(target_name.as_ptr(), flags) })
}

pub fn readonly(target: &Path) -> io::Result<()> {
    let name = cstr(target.as_os_str())?;
    let attributes = [1_u64, 0, 0, 0]; // MOUNT_ATTR_RDONLY, remaining fields zero
    let result = unsafe {
        libc::syscall(
            libc::SYS_mount_setattr,
            libc::AT_FDCWD,
            name.as_ptr(),
            libc::AT_RECURSIVE,
            attributes.as_ptr(),
            std::mem::size_of_val(&attributes),
        )
    };
    if result < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub fn tmpfs(path: &Path, mode: &str) -> io::Result<()> {
    fs::create_dir_all(path)?;
    mount(
        None,
        path,
        Some("tmpfs"),
        libc::MS_NOSUID | libc::MS_NODEV,
        Some(mode),
    )
}

pub fn open_dir_fd(path: &Path) -> io::Result<OwnedFd> {
    open(
        path,
        OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(io::Error::from)
}

pub fn open_path_fd(path: &Path) -> io::Result<(OwnedFd, bool)> {
    let is_dir = path.metadata()?.is_dir();
    let fd = open(path, OFlags::PATH | OFlags::CLOEXEC, Mode::empty()).map_err(io::Error::from)?;
    Ok((fd, is_dir))
}

pub fn bind_mount(source: &Path, target: &Path, ro: bool) -> io::Result<()> {
    let is_dir = source.metadata()?.is_dir();
    prepare_bind_target(target, is_dir)?;
    mount(
        Some(source),
        target,
        None,
        libc::MS_BIND | if is_dir { libc::MS_REC } else { 0 },
        None,
    )?;
    if ro {
        readonly(target)?;
    }
    Ok(())
}

pub fn bind_mount_fd(source_fd: &OwnedFd, is_dir: bool, target: &Path, ro: bool) -> io::Result<()> {
    prepare_bind_target(target, is_dir)?;
    let source = Path::new("/proc/self/fd").join(source_fd.as_raw_fd().to_string());
    mount(
        Some(&source),
        target,
        None,
        libc::MS_BIND | if is_dir { libc::MS_REC } else { 0 },
        None,
    )?;
    if ro {
        readonly(target)?;
    }
    Ok(())
}

fn prepare_bind_target(target: &Path, is_dir: bool) -> io::Result<()> {
    if !target.exists() {
        if is_dir {
            fs::create_dir_all(target)?;
        } else {
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent)?;
            }
            File::create(target)?;
        }
    }
    Ok(())
}

pub fn mount_overlay_fds(
    lowers: &[OwnedFd],
    writable: Option<(&OwnedFd, &OwnedFd)>,
    target: &Path,
) -> io::Result<()> {
    let fd_path = |fd: &OwnedFd| format!("/proc/self/fd/{}", fd.as_raw_fd());
    let mut options = format!(
        "metacopy=off,lowerdir={}",
        lowers.iter().map(fd_path).collect::<Vec<_>>().join(":")
    );
    let mut flags = libc::MS_NOSUID | libc::MS_NODEV;
    // The layer enforces the original mount's noexec policy even though its
    // data now lives on the shared btrfs image.
    if let Some(lower) = lowers.last() {
        let info = rustix::fs::fstatvfs(lower).map_err(io::Error::from)?;
        if info.f_flag.contains(rustix::fs::StatVfsMountFlags::NOEXEC) {
            flags |= libc::MS_NOEXEC;
        }
    }
    if let Some((upper, work)) = writable {
        options.push_str(&format!(
            ",redirect_dir=on,index=on,upperdir={},workdir={}",
            fd_path(upper),
            fd_path(work)
        ));
    } else {
        options.push_str(",redirect_dir=follow");
        flags |= libc::MS_RDONLY;
    }
    mount(
        Some(Path::new("overlay")),
        target,
        Some("overlay"),
        flags,
        Some(&options),
    )
}
