use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::{Duration, Instant};

use crate::runtime::backend::{BackendError, CancelHandle};

pub struct GoGate {
    pub pid: u32,
    host: UnixStream,
}

impl GoGate {
    pub fn release(self) -> Result<(), BackendError> {
        (&self.host)
            .write_all(&[1])
            .map_err(|error| BackendError::new(error.to_string()))
    }
}

pub(crate) fn admit(
    socket: &UnixStream,
    path: Option<&Path>,
    cancel: &CancelHandle,
    register: impl FnOnce() -> io::Result<()>,
) -> Result<(Option<OwnedFd>, GoGate), BackendError> {
    let io_error = |error: io::Error| BackendError::new(error.to_string());
    socket
        .set_read_timeout(Some(Duration::from_secs(2)))
        .map_err(io_error)?;
    let mut ready = [0];
    (&*socket).read_exact(&mut ready).map_err(io_error)?;
    if ready != [1] {
        return Err(BackendError::new("invalid command admission readiness"));
    }
    let (host, holder) = UnixStream::pair().map_err(io_error)?;
    enable(host.as_raw_fd()).map_err(io_error)?;
    host.set_read_timeout(Some(Duration::from_millis(20)))
        .map_err(io_error)?;
    crate::runtime::holder_control::send(socket, &holder).map_err(io_error)?;
    drop(holder);
    let deadline = Instant::now() + Duration::from_secs(2);
    let (child, trigger) = loop {
        if cancel.is_cancelled() {
            return Err(BackendError::interrupted());
        }
        match receive(host.as_raw_fd(), 0) {
            Ok(Some((1, Some(pid), trigger))) => break (pid, trigger),
            Ok(_) => return Err(BackendError::new("invalid command admission")),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::TimedOut
                        | io::ErrorKind::WouldBlock
                        | io::ErrorKind::Interrupted
                ) && Instant::now() < deadline =>
            {
                continue;
            }
            Err(error) => return Err(io_error(error)),
        }
    };
    if let Some(path) = path {
        std::fs::write(path.join("cgroup.procs"), child.to_string()).map_err(io_error)?;
    }
    register().map_err(io_error)?;
    if cancel.is_cancelled() {
        return Err(BackendError::interrupted());
    }
    Ok((trigger, GoGate { host, pid: child }))
}

pub(super) fn enable(fd: RawFd) -> io::Result<()> {
    let enabled: libc::c_int = 1;
    let result = unsafe {
        libc::setsockopt(
            fd,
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

// A zero-length seqpacket may carry credentials too; only a bare zero is EOF.
// Own all received rights even when discarding a malformed message.
pub(super) fn receive(
    fd: RawFd,
    flags: i32,
) -> io::Result<Option<(u8, Option<u32>, Option<OwnedFd>)>> {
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
    let received = unsafe { libc::recvmsg(fd, &mut msg, flags | libc::MSG_CMSG_CLOEXEC) };
    if received < 0 {
        return Err(io::Error::last_os_error());
    }
    let mut pid = None;
    let mut right = None;
    let mut valid = received == 1 && msg.msg_flags & (libc::MSG_TRUNC | libc::MSG_CTRUNC) == 0;
    unsafe {
        let mut hdr = libc::CMSG_FIRSTHDR(&msg);
        while !hdr.is_null() {
            let len = (*hdr).cmsg_len - libc::CMSG_LEN(0) as usize;
            let data = libc::CMSG_DATA(hdr);
            match ((*hdr).cmsg_level, (*hdr).cmsg_type) {
                (libc::SOL_SOCKET, libc::SCM_CREDENTIALS) if len == size_of::<libc::ucred>() => {
                    let credentials = data.cast::<libc::ucred>().read_unaligned();
                    pid = u32::try_from(credentials.pid).ok().filter(|&pid| pid != 0);
                }
                (libc::SOL_SOCKET, libc::SCM_RIGHTS) => {
                    for index in 0..len / size_of::<RawFd>() {
                        let fd =
                            OwnedFd::from_raw_fd(data.cast::<RawFd>().add(index).read_unaligned());
                        valid &= right.replace(fd).is_none();
                    }
                }
                _ => valid = false,
            }
            hdr = libc::CMSG_NXTHDR(&msg, hdr);
        }
    }
    if received == 0 && msg.msg_controllen == 0 && msg.msg_flags & libc::MSG_CTRUNC == 0 {
        return Ok(None);
    }
    Ok(Some(if valid {
        (byte, pid, right)
    } else {
        (0, None, None)
    }))
}

/// Called from pre_exec, after the holder has consumed the full request.
pub fn await_admission(fd: RawFd, trigger: Option<RawFd>) -> io::Result<()> {
    let mut byte = 1_u8;
    let mut iov = libc::iovec {
        iov_base: (&raw mut byte).cast(),
        iov_len: 1,
    };
    let mut control = [0_usize; 8];
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    if let Some(trigger) = trigger {
        msg.msg_control = control.as_mut_ptr().cast();
        unsafe {
            let size = size_of::<RawFd>() as u32;
            msg.msg_controllen = libc::CMSG_SPACE(size) as usize;
            let hdr = libc::CMSG_FIRSTHDR(&msg);
            (*hdr).cmsg_level = libc::SOL_SOCKET;
            (*hdr).cmsg_type = libc::SCM_RIGHTS;
            (*hdr).cmsg_len = libc::CMSG_LEN(size) as usize;
            libc::CMSG_DATA(hdr)
                .cast::<RawFd>()
                .write_unaligned(trigger);
        }
    }
    loop {
        match unsafe { libc::sendmsg(fd, &msg, libc::MSG_NOSIGNAL) } {
            1 => break,
            0 => return Err(io::ErrorKind::WriteZero.into()),
            _ => {
                let error = io::Error::last_os_error();
                if error.kind() != io::ErrorKind::Interrupted {
                    return Err(error);
                }
            }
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
