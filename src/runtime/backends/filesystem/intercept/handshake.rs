use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;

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
