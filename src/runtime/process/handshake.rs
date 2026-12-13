use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::{Duration, Instant};

use crate::runtime::backend::{BackendError, CancelHandle};

pub struct GoGate {
    host: UnixStream,
}

impl GoGate {
    pub fn release(self) -> Result<(), BackendError> {
        (&self.host)
            .write_all(&[1])
            .map_err(|error| BackendError::new(error.to_string()))
    }
}

pub(super) fn admit_with_listener(
    socket: &UnixStream,
    path: Option<&Path>,
    cancel: &CancelHandle,
    expect_listener: bool,
    register: impl FnOnce() -> io::Result<()>,
) -> Result<(Option<std::os::fd::OwnedFd>, GoGate), BackendError> {
    let io_error = |error: io::Error| BackendError::new(error.to_string());
    socket.set_read_timeout(Some(Duration::from_secs(2))).map_err(io_error)?;
    let mut ready = [0];
    (&*socket).read_exact(&mut ready).map_err(io_error)?;
    if ready != [1] {
        return Err(BackendError::new("invalid command admission readiness"));
    }
    let (host, holder) = UnixStream::pair().map_err(io_error)?;
    enable(&host).map_err(io_error)?;
    host.set_read_timeout(Some(Duration::from_millis(20))).map_err(io_error)?;
    crate::runtime::holder_control::send(socket, &holder).map_err(io_error)?;
    drop(holder);
    let deadline = Instant::now() + Duration::from_secs(2);
    let child = loop {
        if cancel.is_cancelled() {
            return Err(BackendError::interrupted());
        }
        match pid(&host) {
            Ok(pid) => break pid,
            Err(error) if matches!(error.kind(), io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted)
                && Instant::now() < deadline => continue,
            Err(error) => return Err(io_error(error)),
        }
    };
    if let Some(path) = path {
        std::fs::write(path.join("cgroup.procs"), child.to_string()).map_err(io_error)?;
    }
    register().map_err(io_error)?;
    let listener_fd = if expect_listener {
        let fd = loop {
            if cancel.is_cancelled() {
                return Err(BackendError::interrupted());
            }
            match super::seccomp_notify::recv_fd(host.as_raw_fd()) {
                Ok(fd) => break fd,
                Err(error) if matches!(error.kind(), io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted)
                    && Instant::now() < deadline => continue,
                Err(error) => return Err(io_error(error)),
            }
        };
        Some(fd)
    } else {
        None
    };
    if cancel.is_cancelled() {
        return Err(BackendError::interrupted());
    }
    Ok((listener_fd, GoGate { host }))
}

#[allow(dead_code)]
pub(super) fn admit(
    socket: &UnixStream,
    path: &Path,
    cancel: &CancelHandle,
    register: impl FnOnce() -> io::Result<()>,
) -> Result<(), BackendError> {
    let io_error = |error: io::Error| BackendError::new(error.to_string());
    socket.set_read_timeout(Some(Duration::from_secs(2))).map_err(io_error)?;
    let mut ready = [0];
    (&*socket).read_exact(&mut ready).map_err(io_error)?;
    if ready != [1] {
        return Err(BackendError::new("invalid command admission readiness"));
    }
    let (host, holder) = UnixStream::pair().map_err(io_error)?;
    enable(&host).map_err(io_error)?;
    host.set_read_timeout(Some(Duration::from_millis(20))).map_err(io_error)?;
    crate::runtime::holder_control::send(socket, &holder).map_err(io_error)?;
    drop(holder);
    let deadline = Instant::now() + Duration::from_secs(2);
    let child = loop {
        if cancel.is_cancelled() {
            return Err(BackendError::interrupted());
        }
        match pid(&host) {
            Ok(pid) => break pid,
            Err(error) if matches!(error.kind(), io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted)
                && Instant::now() < deadline => continue,
            Err(error) => return Err(io_error(error)),
        }
    };
    std::fs::write(path.join("cgroup.procs"), child.to_string()).map_err(io_error)?;
    register().map_err(io_error)?;
    if cancel.is_cancelled() {
        return Err(BackendError::interrupted());
    }
    (&host).write_all(&[1]).map_err(io_error)
}

pub fn enable(socket: &UnixStream) -> io::Result<()> {
    let enabled: libc::c_int = 1;
    let result = unsafe {
        libc::setsockopt(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PASSCRED,
            (&raw const enabled).cast(),
            size_of::<libc::c_int>() as _,
        )
    };
    if result < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub fn pid(socket: &UnixStream) -> io::Result<u32> {
    let mut byte = 0_u8;
    let mut control = [0_usize; 8];
    let mut iov = libc::iovec {
        iov_base: (&raw mut byte).cast(),
        iov_len: 1,
    };
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = control.as_mut_ptr().cast();
    msg.msg_controllen = size_of_val(&control);
    let received = unsafe { libc::recvmsg(socket.as_raw_fd(), &mut msg, libc::MSG_CMSG_CLOEXEC) };
    if received < 0 {
        return Err(io::Error::last_os_error());
    }
    unsafe {
        let hdr = libc::CMSG_FIRSTHDR(&msg);
        if received == 1
            && byte == 1
            && msg.msg_flags & libc::MSG_CTRUNC == 0
            && !hdr.is_null()
            && (*hdr).cmsg_level == libc::SOL_SOCKET
            && (*hdr).cmsg_type == libc::SCM_CREDENTIALS
            && (*hdr).cmsg_len == libc::CMSG_LEN(size_of::<libc::ucred>() as u32) as usize
        {
            let credentials = libc::CMSG_DATA(hdr).cast::<libc::ucred>().read_unaligned();
            if credentials.pid > 0 {
                return Ok(credentials.pid as u32);
            }
        }
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidData,
        "missing command process credentials",
    ))
}

/// Called from pre_exec, after the holder has consumed the full request.
pub fn await_admission_with_exec_notify(fd: libc::c_int, install_notify: bool) -> io::Result<()> {
    let mut byte = 1_u8;
    loop {
        let status = unsafe { libc::send(fd, (&raw const byte).cast(), 1, libc::MSG_NOSIGNAL) };
        if status == 1 {
            break;
        }
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::EINTR) {
            return Err(error);
        }
    }
    if install_notify {
        let lfd = super::seccomp_notify::install_exec_notify_filter()?;
        let sent = super::seccomp_notify::send_fd_raw(fd, lfd);
        unsafe { libc::close(lfd) };
        sent?;
    }
    loop {
        let status = unsafe { libc::read(fd, (&raw mut byte).cast(), 1) };
        if status == 1 && byte == 1 {
            return Ok(());
        }
        if status >= 0 {
            return Err(io::Error::from_raw_os_error(libc::ECANCELED));
        }
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::EINTR) {
            return Err(error);
        }
    }
}

/// Called from pre_exec, after the holder has consumed the full request.
pub fn await_admission(fd: libc::c_int) -> io::Result<()> {
    let mut byte = 1_u8;
    loop {
        let status = unsafe { libc::send(fd, (&raw const byte).cast(), 1, libc::MSG_NOSIGNAL) };
        if status == 1 {
            break;
        }
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::EINTR) {
            return Err(error);
        }
    }
    loop {
        let status = unsafe { libc::read(fd, (&raw mut byte).cast(), 1) };
        if status == 1 && byte == 1 {
            return Ok(());
        }
        if status >= 0 {
            return Err(io::Error::from_raw_os_error(libc::ECANCELED));
        }
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::EINTR) {
            return Err(error);
        }
    }
}
