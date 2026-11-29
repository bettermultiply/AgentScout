use super::*;
use serde::{Deserialize, Serialize};
use std::ffi::{CString, OsStr};
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;

#[derive(Serialize, Deserialize)]
struct Overlay {
    lowers: Vec<PathBuf>,
    writable: Option<(PathBuf, PathBuf)>,
    target: PathBuf,
    publication: Option<Publication>,
}

#[derive(Serialize, Deserialize)]
struct Publication {
    package: PathBuf,
    selection: BTreeMap<String, bool>,
}

pub(super) fn probe(lower: &Path, upper: &Path, work: &Path, target: &Path) -> bool {
    execute(Overlay {
        lowers: vec![lower.into()],
        writable: Some((upper.into(), work.into())),
        target: target.into(),
        publication: None,
    })
    .is_ok()
}

pub(super) fn export(
    lowers: Vec<PathBuf>,
    target: PathBuf,
    package: PathBuf,
    selection: BTreeMap<String, bool>,
) -> Result<(), BackendError> {
    execute(Overlay {
        lowers,
        writable: None,
        target,
        publication: Some(Publication { package, selection }),
    })
}

fn execute(plan: Overlay) -> Result<(), BackendError> {
    let request = serde_json::to_vec(&plan).map_err(error)?;
    let mut child = Command::new(process::holder_executable()?)
        .arg("--overlay")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(error)?;
    let sent = child.stdin.take().unwrap().write_all(&request);
    let output = child.wait_with_output().map_err(error)?;
    if !output.status.success() {
        return Err(BackendError::new(format!(
            "native overlay mount: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    sent.map_err(error)
}

/// Runs in the single-threaded mount helper. The adapter's mounts and credentials stay intact.
pub fn run() -> io::Result<()> {
    let plan: Overlay = serde_json::from_reader(io::stdin().lock())?;
    let (uid, gid) = unsafe { (libc::geteuid(), libc::getegid()) };
    syscall(unsafe { libc::unshare(libc::CLONE_NEWUSER | libc::CLONE_NEWNS) })?;
    fs::write("/proc/self/setgroups", "deny")?;
    fs::write("/proc/self/uid_map", format!("{uid} {uid} 1"))?;
    fs::write("/proc/self/gid_map", format!("{gid} {gid} 1"))?;
    syscall(unsafe {
        libc::mount(
            std::ptr::null(),
            c"/".as_ptr(),
            std::ptr::null(),
            libc::MS_REC | libc::MS_PRIVATE,
            std::ptr::null(),
        )
    })?;

    // Layer descriptors avoid escaping paths in the kernel's overlay options.
    use rustix::fs::{Mode, OFlags, open};
    let layer = |path: &PathBuf| {
        open(
            path,
            OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )
    };
    let fd_path = |fd: &std::os::fd::OwnedFd| format!("/proc/self/fd/{}", fd.as_raw_fd());
    let lowers = plan
        .lowers
        .iter()
        .rev()
        .map(fs::File::open)
        .collect::<Result<Vec<_>, _>>()?;
    let mut options = format!(
        "userxattr,lowerdir={}",
        lowers
            .iter()
            .map(|fd| format!("/proc/self/fd/{}", fd.as_raw_fd()))
            .collect::<Vec<_>>()
            .join(":")
    );
    let writable = plan
        .writable
        .as_ref()
        .map(|(upper, work)| Ok::<_, rustix::io::Errno>((layer(upper)?, layer(work)?)))
        .transpose()?;
    let mut flags = libc::MS_NOSUID | libc::MS_NODEV;
    if let Some((upper, work)) = &writable {
        options.push_str(&format!(
            ",upperdir={},workdir={}",
            fd_path(upper),
            fd_path(work)
        ));
    } else {
        flags |= libc::MS_RDONLY;
    }
    let target = c_string(plan.target.as_os_str())?;
    let options = CString::new(options)?;
    syscall(unsafe {
        libc::mount(
            c"overlay".as_ptr(),
            target.as_ptr(),
            c"overlay".as_ptr(),
            flags,
            options.as_ptr().cast(),
        )
    })?;
    if let Some(publication) = plan.publication {
        materialize::export(&plan.target, &publication.package, publication.selection)
            .map_err(|failure| io::Error::other(failure.to_string()))?;
    }
    Ok(())
}

fn c_string(value: &OsStr) -> io::Result<CString> {
    Ok(CString::new(value.as_bytes())?)
}

fn syscall(result: libc::c_int) -> io::Result<()> {
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}
