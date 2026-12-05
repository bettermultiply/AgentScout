use std::io;
use std::mem::{size_of, size_of_val};
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::net::UnixStream;

const FD_SIZE: u32 = size_of::<RawFd>() as u32;

fn transfer(socket: &UnixStream, sent: Option<RawFd>) -> io::Result<Option<UnixStream>> {
    let mut byte = 0_u8;
    let mut iov = libc::iovec {
        iov_base: (&mut byte as *mut u8).cast(),
        iov_len: 1,
    };
    // cmsghdr requires native alignment.
    let mut control = [0_usize; 8];
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = control.as_mut_ptr().cast();
    msg.msg_controllen = unsafe { libc::CMSG_SPACE(FD_SIZE) } as usize;
    debug_assert!(msg.msg_controllen <= size_of_val(&control));
    loop {
        let count = unsafe {
            if let Some(fd) = sent {
                let header = libc::CMSG_FIRSTHDR(&msg);
                (*header).cmsg_level = libc::SOL_SOCKET;
                (*header).cmsg_type = libc::SCM_RIGHTS;
                (*header).cmsg_len = libc::CMSG_LEN(FD_SIZE) as usize;
                libc::CMSG_DATA(header).cast::<RawFd>().write(fd);
                libc::sendmsg(socket.as_raw_fd(), &msg, libc::MSG_NOSIGNAL)
            } else {
                libc::recvmsg(socket.as_raw_fd(), &mut msg, libc::MSG_CMSG_CLOEXEC)
            }
        };
        match count {
            0 => return Ok(None),
            -1 => {
                let error = io::Error::last_os_error();
                if error.kind() != io::ErrorKind::Interrupted {
                    return Err(error);
                }
            }
            _ => break,
        }
    }
    if sent.is_some() {
        return Ok(None);
    }
    unsafe {
        let header = libc::CMSG_FIRSTHDR(&msg);
        if !header.is_null()
            && (*header).cmsg_level == libc::SOL_SOCKET
            && (*header).cmsg_type == libc::SCM_RIGHTS
            && (*header).cmsg_len == libc::CMSG_LEN(FD_SIZE) as usize
        {
            let stream = UnixStream::from_raw_fd(libc::CMSG_DATA(header).cast::<RawFd>().read());
            if msg.msg_flags & libc::MSG_CTRUNC == 0 {
                return Ok(Some(stream));
            }
        }
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidData,
        "invalid holder request descriptor",
    ))
}

pub fn send(control: &UnixStream, socket: &UnixStream) -> io::Result<()> {
    transfer(control, Some(socket.as_raw_fd())).map(|_| ())
}

pub fn request(control: &UnixStream) -> io::Result<UnixStream> {
    let (host, holder) = UnixStream::pair()?;
    send(control, &holder)?;
    Ok(host)
}

pub fn receive(control: &UnixStream) -> io::Result<Option<UnixStream>> {
    transfer(control, None)
}
