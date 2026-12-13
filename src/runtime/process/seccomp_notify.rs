use std::io;
use std::mem::{size_of, size_of_val};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};

use crate::protocol::contract::ForkTrigger;

// Linux seccomp_unotify ABI constants (asm-generic/ioctl.h + linux/seccomp.h).
const SECCOMP_SET_MODE_FILTER: libc::c_ulong = 1;
const SECCOMP_FILTER_FLAG_NEW_LISTENER: libc::c_ulong = 1 << 3;
// Red line: NEVER set SECCOMP_FILTER_FLAG_WAIT_KILLABLE_RECV (1 << 5) because
// killable sleep ignores JOBCTL_TRAP_FREEZE and deadlocks cgroup.freeze = 1.
const SECCOMP_RET_ALLOW: u32 = 0x7fff_0000;
const SECCOMP_RET_USER_NOTIF: u32 = 0x7fc0_0000;
const SECCOMP_USER_NOTIF_FLAG_CONTINUE: u32 = 1 << 0;

// _IOWR('!', 0, sizeof(struct seccomp_notif))      => size = 80 (0x50)
// _IOWR('!', 1, sizeof(struct seccomp_notif_resp)) => size = 24 (0x18)
// _IOW ('!', 2, sizeof(__u64))                     => size = 8  (0x08)
const SECCOMP_IOCTL_NOTIF_RECV: libc::c_ulong = 0xc050_2100;
const SECCOMP_IOCTL_NOTIF_SEND: libc::c_ulong = 0xc018_2101;
const SECCOMP_IOCTL_NOTIF_ID_VALID: libc::c_ulong = 0x4008_2102;

const BPF_LD: u16 = 0x00;
const BPF_W: u16 = 0x00;
const BPF_ABS: u16 = 0x20;
const BPF_JMP: u16 = 0x05;
const BPF_JEQ: u16 = 0x10;
const BPF_K: u16 = 0x00;
const BPF_RET: u16 = 0x06;

#[cfg(target_arch = "x86_64")]
const EXPECTED_AUDIT_ARCH: u32 = 0xc000_003e; // AUDIT_ARCH_X86_64
#[cfg(target_arch = "aarch64")]
const EXPECTED_AUDIT_ARCH: u32 = 0xc000_00b7; // AUDIT_ARCH_AARCH64

const MAX_PATHNAME_BYTES: usize = 512;
const MAX_ARGV_COUNT: usize = 16;
const MAX_ARG_BYTES: usize = 256;

#[repr(C)]
#[derive(Clone, Copy)]
struct SockFilter {
    code: u16,
    jt: u8,
    jf: u8,
    k: u32,
}

#[repr(C)]
struct SockFprog {
    len: u16,
    filter: *const SockFilter,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct SeccompData {
    nr: i32,
    arch: u32,
    instruction_pointer: u64,
    args: [u64; 6],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct SeccompNotif {
    id: u64,
    pid: u32,
    flags: u32,
    data: SeccompData,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct SeccompNotifResp {
    id: u64,
    val: i64,
    error: i32,
    flags: u32,
}

const _: () = assert!(size_of::<SeccompNotif>() == 80);
const _: () = assert!(size_of::<SeccompNotifResp>() == 24);

/// Async-signal-safe: installs a minimal seccomp_unotify filter intercepting only
/// SYS_execve and SYS_execveat on the native architecture and returns the listener fd.
/// Intended to be called inside `Command::pre_exec`.
pub fn install_exec_notify_filter() -> io::Result<RawFd> {
    if unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) } < 0 {
        return Err(io::Error::last_os_error());
    }
    let filter = [
        // [0] Load seccomp_data.arch (offset 4)
        SockFilter {
            code: BPF_LD | BPF_W | BPF_ABS,
            jt: 0,
            jf: 0,
            k: 4,
        },
        // [1] If arch == EXPECTED_AUDIT_ARCH -> [2], else -> [6] (ALLOW)
        SockFilter {
            code: BPF_JMP | BPF_JEQ | BPF_K,
            jt: 0,
            jf: 4,
            k: EXPECTED_AUDIT_ARCH,
        },
        // [2] Load seccomp_data.nr (offset 0)
        SockFilter {
            code: BPF_LD | BPF_W | BPF_ABS,
            jt: 0,
            jf: 0,
            k: 0,
        },
        // [3] If nr == SYS_execve -> [5] (USER_NOTIF)
        SockFilter {
            code: BPF_JMP | BPF_JEQ | BPF_K,
            jt: 1,
            jf: 0,
            k: libc::SYS_execve as u32,
        },
        // [4] If nr == SYS_execveat -> [5] (USER_NOTIF), else -> [6] (ALLOW)
        SockFilter {
            code: BPF_JMP | BPF_JEQ | BPF_K,
            jt: 0,
            jf: 1,
            k: libc::SYS_execveat as u32,
        },
        // [5] Return SECCOMP_RET_USER_NOTIF
        SockFilter {
            code: BPF_RET | BPF_K,
            jt: 0,
            jf: 0,
            k: SECCOMP_RET_USER_NOTIF,
        },
        // [6] Return SECCOMP_RET_ALLOW
        SockFilter {
            code: BPF_RET | BPF_K,
            jt: 0,
            jf: 0,
            k: SECCOMP_RET_ALLOW,
        },
    ];
    let prog = SockFprog {
        len: filter.len() as u16,
        filter: filter.as_ptr(),
    };
    let fd = unsafe {
        libc::syscall(
            libc::SYS_seccomp,
            SECCOMP_SET_MODE_FILTER,
            SECCOMP_FILTER_FLAG_NEW_LISTENER,
            &prog as *const SockFprog,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(fd as RawFd)
}

/// Async-signal-safe: sends a single file descriptor over a Unix domain socket via SCM_RIGHTS.
pub fn send_fd_raw(sock_fd: RawFd, fd: RawFd) -> io::Result<()> {
    let mut byte = 2_u8;
    let mut iov = libc::iovec {
        iov_base: (&raw mut byte).cast(),
        iov_len: 1,
    };
    let mut control = [0_usize; 8];
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = control.as_mut_ptr().cast();
    msg.msg_controllen = unsafe { libc::CMSG_SPACE(size_of::<RawFd>() as u32) } as usize;
    unsafe {
        let header = libc::CMSG_FIRSTHDR(&msg);
        (*header).cmsg_level = libc::SOL_SOCKET;
        (*header).cmsg_type = libc::SCM_RIGHTS;
        (*header).cmsg_len = libc::CMSG_LEN(size_of::<RawFd>() as u32) as usize;
        libc::CMSG_DATA(header).cast::<RawFd>().write(fd);
    }
    loop {
        let rc = unsafe { libc::sendmsg(sock_fd, &msg, libc::MSG_NOSIGNAL) };
        if rc >= 0 {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        if err.raw_os_error() != Some(libc::EINTR) {
            return Err(err);
        }
    }
}

/// Receives a single file descriptor over a Unix domain socket via SCM_RIGHTS.
pub fn recv_fd(sock_fd: RawFd) -> io::Result<OwnedFd> {
    let mut byte = 0_u8;
    let mut iov = libc::iovec {
        iov_base: (&raw mut byte).cast(),
        iov_len: 1,
    };
    // Buffer must hold both SCM_CREDENTIALS (when SO_PASSCRED is set) and SCM_RIGHTS.
    let mut control = [0_usize; 16];
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = control.as_mut_ptr().cast();
    msg.msg_controllen = size_of_val(&control);
    let rc = unsafe { libc::recvmsg(sock_fd, &mut msg, libc::MSG_CMSG_CLOEXEC) };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    if rc == 0 {
        return Err(io::Error::from(io::ErrorKind::UnexpectedEof));
    }
    if msg.msg_flags & libc::MSG_CTRUNC == 0 {
        unsafe {
            let mut header = libc::CMSG_FIRSTHDR(&msg);
            while !header.is_null() {
                if (*header).cmsg_level == libc::SOL_SOCKET
                    && (*header).cmsg_type == libc::SCM_RIGHTS
                    && (*header).cmsg_len == libc::CMSG_LEN(size_of::<RawFd>() as u32) as usize
                {
                    let fd = libc::CMSG_DATA(header).cast::<RawFd>().read_unaligned();
                    return Ok(OwnedFd::from_raw_fd(fd));
                }
                header = libc::CMSG_NXTHDR(&msg, header);
            }
        }
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidData,
        "missing seccomp listener fd in SCM_RIGHTS",
    ))
}

fn notif_recv(listener_fd: RawFd) -> io::Result<SeccompNotif> {
    let mut notif = SeccompNotif::default();
    let rc = unsafe { libc::ioctl(listener_fd, SECCOMP_IOCTL_NOTIF_RECV, &mut notif) };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(notif)
}

fn notif_continue(listener_fd: RawFd, id: u64) -> io::Result<()> {
    let resp = SeccompNotifResp {
        id,
        val: 0,
        error: 0,
        flags: SECCOMP_USER_NOTIF_FLAG_CONTINUE,
    };
    let rc = unsafe { libc::ioctl(listener_fd, SECCOMP_IOCTL_NOTIF_SEND, &resp) };
    if rc < 0 {
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::ENOENT) {
            return Ok(());
        }
        return Err(err);
    }
    Ok(())
}

fn notif_id_valid(listener_fd: RawFd, id: u64) -> bool {
    let mut id_val = id;
    unsafe { libc::ioctl(listener_fd, SECCOMP_IOCTL_NOTIF_ID_VALID, &mut id_val) == 0 }
}

fn cstr_from_buf(buf: &[u8]) -> String {
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    String::from_utf8_lossy(&buf[..end]).into_owned()
}

fn read_remote_bytes(pid: libc::pid_t, addr: u64, dst: &mut [u8]) -> io::Result<usize> {
    if addr == 0 || dst.is_empty() {
        return Ok(0);
    }
    let local = libc::iovec {
        iov_base: dst.as_mut_ptr().cast(),
        iov_len: dst.len(),
    };
    let remote = libc::iovec {
        iov_base: addr as *mut libc::c_void,
        iov_len: dst.len(),
    };
    let n = unsafe { libc::process_vm_readv(pid, &local, 1, &remote, 1, 0) };
    if n < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(n as usize)
}

fn read_exec_args(listener_fd: RawFd, notif: &SeccompNotif) -> Option<(String, Vec<String>)> {
    let pid = notif.pid as libc::pid_t;
    let nr = notif.data.nr as libc::c_long;
    let (pathname_ptr, argv_ptr) = if nr == libc::SYS_execve {
        (notif.data.args[0], notif.data.args[1])
    } else if nr == libc::SYS_execveat {
        (notif.data.args[1], notif.data.args[2])
    } else {
        return None;
    };

    let mut path_buf = [0_u8; MAX_PATHNAME_BYTES];
    let path_len = read_remote_bytes(pid, pathname_ptr, &mut path_buf).ok()?;
    let pathname = cstr_from_buf(&path_buf[..path_len]);

    let mut ptr_bytes = [0_u8; MAX_ARGV_COUNT * size_of::<usize>()];
    let ptrs_read = read_remote_bytes(pid, argv_ptr, &mut ptr_bytes).ok()?;
    let ptr_count = ptrs_read / size_of::<usize>();

    let mut arg_ptrs = Vec::with_capacity(ptr_count);
    for i in 0..ptr_count {
        let start = i * size_of::<usize>();
        let ptr = usize::from_ne_bytes(
            ptr_bytes[start..start + size_of::<usize>()]
                .try_into()
                .unwrap(),
        );
        if ptr == 0 {
            break;
        }
        arg_ptrs.push(ptr as u64);
    }

    let mut argv = Vec::with_capacity(arg_ptrs.len());
    if !arg_ptrs.is_empty() {
        let mut arg_bufs = vec![[0_u8; MAX_ARG_BYTES]; arg_ptrs.len()];
        let mut local_iovs = Vec::with_capacity(arg_ptrs.len());
        let mut remote_iovs = Vec::with_capacity(arg_ptrs.len());
        for (buf, &ptr) in arg_bufs.iter_mut().zip(&arg_ptrs) {
            local_iovs.push(libc::iovec {
                iov_base: buf.as_mut_ptr().cast(),
                iov_len: buf.len(),
            });
            remote_iovs.push(libc::iovec {
                iov_base: ptr as *mut libc::c_void,
                iov_len: buf.len(),
            });
        }
        let n = unsafe {
            libc::process_vm_readv(
                pid,
                local_iovs.as_ptr(),
                local_iovs.len() as libc::c_ulong,
                remote_iovs.as_ptr(),
                remote_iovs.len() as libc::c_ulong,
                0,
            )
        };
        if n < 0 {
            // Fall back to reading args individually in case a later arg is near a page boundary.
            for (buf, &ptr) in arg_bufs.iter_mut().zip(&arg_ptrs) {
                match read_remote_bytes(pid, ptr, buf) {
                    Ok(read) => argv.push(cstr_from_buf(&buf[..read])),
                    Err(_) => break,
                }
            }
        } else {
            for buf in &arg_bufs {
                argv.push(cstr_from_buf(buf));
            }
        }
    }

    // Validate notification ID AFTER reading remote memory to rule out PID reuse.
    if !notif_id_valid(listener_fd, notif.id) {
        return None;
    }
    Some((pathname, argv))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ListenerState {
    Armed,
    Disarmed,
}

/// Outcome of the host-side `on_trigger` barrier callback.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TriggerBarrierOutcome {
    /// Target cgroup reached frozen=1, write epoch rotated, snapshot forked, and thawed.
    /// Kernel aborted notif #1 via JOBCTL_TRAP_FREEZE and will restart execve as notif #2.
    Forked,
    /// Freeze timed out or failed before quiescing; listener should best-effort CONTINUE
    /// notif #1 (ignoring ENOENT) and disarm so the authoritative command is never blocked.
    AbortedFailOpen,
}

/// Host-side seccomp_unotify listener managing the Armed -> Forking -> Disarmed lifecycle.
pub struct ExecNotifyListener {
    cancel_fd: OwnedFd,
    stopped: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl ExecNotifyListener {
    pub fn spawn<F>(
        listener_fd: OwnedFd,
        trigger: ForkTrigger,
        mut on_trigger: F,
    ) -> io::Result<Self>
    where
        F: FnMut(&str, &[String]) -> TriggerBarrierOutcome + Send + 'static,
    {
        let epoll_raw = unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) };
        if epoll_raw < 0 {
            return Err(io::Error::last_os_error());
        }
        let epoll_fd = unsafe { OwnedFd::from_raw_fd(epoll_raw) };

        let cancel_raw = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
        if cancel_raw < 0 {
            return Err(io::Error::last_os_error());
        }
        let cancel_fd = unsafe { OwnedFd::from_raw_fd(cancel_raw) };
        let cancel_for_thread = cancel_fd.try_clone()?;

        let mut ev_listener = libc::epoll_event {
            events: libc::EPOLLIN as u32,
            u64: 1,
        };
        if unsafe {
            libc::epoll_ctl(
                epoll_fd.as_raw_fd(),
                libc::EPOLL_CTL_ADD,
                listener_fd.as_raw_fd(),
                &mut ev_listener,
            )
        } < 0
        {
            return Err(io::Error::last_os_error());
        }
        let mut ev_cancel = libc::epoll_event {
            events: libc::EPOLLIN as u32,
            u64: 2,
        };
        if unsafe {
            libc::epoll_ctl(
                epoll_fd.as_raw_fd(),
                libc::EPOLL_CTL_ADD,
                cancel_for_thread.as_raw_fd(),
                &mut ev_cancel,
            )
        } < 0
        {
            return Err(io::Error::last_os_error());
        }

        let stopped = Arc::new(AtomicBool::new(false));
        let stopped_flag = Arc::clone(&stopped);

        let handle = thread::Builder::new()
            .name("ascout-exec-notify".into())
            .spawn(move || {
                let mut state = ListenerState::Armed;
                let mut events = [libc::epoll_event { events: 0, u64: 0 }; 2];
                let lfd = listener_fd.as_raw_fd();
                let efd = epoll_fd.as_raw_fd();
                loop {
                    if stopped_flag.load(Ordering::Acquire) {
                        break;
                    }
                    let n = unsafe { libc::epoll_wait(efd, events.as_mut_ptr(), 2, -1) };
                    if n < 0 {
                        let err = io::Error::last_os_error();
                        if err.raw_os_error() == Some(libc::EINTR) {
                            continue;
                        }
                        break;
                    }
                    let mut should_exit = false;
                    let mut listener_events = 0_u32;
                    for ev in &events[..n as usize] {
                        if ev.u64 == 2 {
                            should_exit = true;
                        } else if ev.u64 == 1 {
                            listener_events = ev.events;
                        }
                    }
                    if should_exit {
                        break;
                    }
                    // Red line: strictly ONE NOTIF_RECV per EPOLLIN wakeup (never loop to EAGAIN).
                    if listener_events & (libc::EPOLLIN as u32) != 0 {
                        match notif_recv(lfd) {
                            Ok(notif) => match state {
                                ListenerState::Armed => {
                                    let matched = read_exec_args(lfd, &notif).filter(|(p, a)| {
                                        trigger.matches(p, a)
                                    });
                                    if let Some((pathname, argv)) = matched {
                                        let outcome = on_trigger(&pathname, &argv);
                                        state = ListenerState::Disarmed;
                                        if outcome == TriggerBarrierOutcome::AbortedFailOpen {
                                            let _ = notif_continue(lfd, notif.id);
                                        }
                                    } else {
                                        let _ = notif_continue(lfd, notif.id);
                                    }
                                }
                                ListenerState::Disarmed => {
                                    let _ = notif_continue(lfd, notif.id);
                                }
                            },
                            Err(err) if err.raw_os_error() == Some(libc::ENOENT) => {
                                if listener_events & (libc::EPOLLHUP as u32) != 0 {
                                    break;
                                }
                            }
                            Err(err) if err.raw_os_error() == Some(libc::EINTR) => {}
                            Err(_) => break,
                        }
                    } else if listener_events & (libc::EPOLLHUP as u32) != 0 {
                        break;
                    }
                }
                drop(cancel_for_thread);
                drop(epoll_fd);
                drop(listener_fd);
            })?;

        Ok(Self {
            cancel_fd,
            stopped,
            handle: Some(handle),
        })
    }

    /// Signals the listener thread to exit and joins it.
    /// Red line: callers MUST kill the command cgroup BEFORE calling stop() on abort/timeout
    /// so any racing NOTIF_RECV returns ENOENT immediately.
    pub fn stop(mut self) {
        self.signal_stop();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }

    fn signal_stop(&self) {
        self.stopped.store(true, Ordering::Release);
        let val: u64 = 1;
        let _ = unsafe {
            libc::write(
                self.cancel_fd.as_raw_fd(),
                (&raw const val).cast(),
                size_of_val(&val),
            )
        };
    }
}


/// Scoped host-side seccomp_unotify listener whose lifetime is statically bounded by a
/// `std::thread::Scope`, guaranteeing the listener thread is always joined before cleanup.
pub struct ScopedExecNotifyListener<'scope> {
    cancel_fd: OwnedFd,
    stopped: Arc<AtomicBool>,
    handle: Option<thread::ScopedJoinHandle<'scope, ()>>,
}

impl<'scope> ScopedExecNotifyListener<'scope> {
    pub fn spawn<'env, F>(
        scope: &'scope thread::Scope<'scope, 'env>,
        listener_fd: OwnedFd,
        trigger: ForkTrigger,
        mut on_trigger: F,
    ) -> io::Result<Self>
    where
        F: FnMut(&str, &[String]) -> TriggerBarrierOutcome + Send + 'env,
    {
        let epoll_raw = unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) };
        if epoll_raw < 0 {
            return Err(io::Error::last_os_error());
        }
        let epoll_fd = unsafe { OwnedFd::from_raw_fd(epoll_raw) };

        let cancel_raw = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
        if cancel_raw < 0 {
            return Err(io::Error::last_os_error());
        }
        let cancel_fd = unsafe { OwnedFd::from_raw_fd(cancel_raw) };
        let cancel_for_thread = cancel_fd.try_clone()?;

        let mut ev_listener = libc::epoll_event {
            events: libc::EPOLLIN as u32,
            u64: 1,
        };
        if unsafe {
            libc::epoll_ctl(
                epoll_fd.as_raw_fd(),
                libc::EPOLL_CTL_ADD,
                listener_fd.as_raw_fd(),
                &mut ev_listener,
            )
        } < 0
        {
            return Err(io::Error::last_os_error());
        }
        let mut ev_cancel = libc::epoll_event {
            events: libc::EPOLLIN as u32,
            u64: 2,
        };
        if unsafe {
            libc::epoll_ctl(
                epoll_fd.as_raw_fd(),
                libc::EPOLL_CTL_ADD,
                cancel_for_thread.as_raw_fd(),
                &mut ev_cancel,
            )
        } < 0
        {
            return Err(io::Error::last_os_error());
        }

        let stopped = Arc::new(AtomicBool::new(false));
        let stopped_flag = Arc::clone(&stopped);

        let handle = thread::Builder::new()
            .name("ascout-exec-notify".into())
            .spawn_scoped(scope, move || {
                run_listener_loop(listener_fd, epoll_fd, cancel_for_thread, stopped_flag, trigger, &mut on_trigger);
            })?;

        Ok(Self {
            cancel_fd,
            stopped,
            handle: Some(handle),
        })
    }

    pub fn stop(mut self) {
        self.signal_stop();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }

    fn signal_stop(&self) {
        self.stopped.store(true, Ordering::Release);
        let val: u64 = 1;
        let _ = unsafe {
            libc::write(
                self.cancel_fd.as_raw_fd(),
                (&raw const val).cast(),
                size_of_val(&val),
            )
        };
    }
}

impl Drop for ScopedExecNotifyListener<'_> {
    fn drop(&mut self) {
        self.signal_stop();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn run_listener_loop<F>(
    listener_fd: OwnedFd,
    epoll_fd: OwnedFd,
    cancel_for_thread: OwnedFd,
    stopped_flag: Arc<AtomicBool>,
    trigger: ForkTrigger,
    on_trigger: &mut F,
) where
    F: FnMut(&str, &[String]) -> TriggerBarrierOutcome,
{
    let mut state = ListenerState::Armed;
    let mut events = [libc::epoll_event { events: 0, u64: 0 }; 2];
    let lfd = listener_fd.as_raw_fd();
    let efd = epoll_fd.as_raw_fd();
    loop {
        if stopped_flag.load(Ordering::Acquire) {
            break;
        }
        let n = unsafe { libc::epoll_wait(efd, events.as_mut_ptr(), 2, -1) };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            break;
        }
        let mut should_exit = false;
        let mut listener_events = 0_u32;
        for ev in &events[..n as usize] {
            if ev.u64 == 2 {
                should_exit = true;
            } else if ev.u64 == 1 {
                listener_events = ev.events;
            }
        }
        if should_exit {
            break;
        }
        if listener_events & (libc::EPOLLIN as u32) != 0 {
            match notif_recv(lfd) {
                Ok(notif) => match state {
                    ListenerState::Armed => {
                        let matched =
                            read_exec_args(lfd, &notif).filter(|(p, a)| trigger.matches(p, a));
                        if let Some((pathname, argv)) = matched {
                            let _outcome = on_trigger(&pathname, &argv);
                            state = ListenerState::Disarmed;
                            // Always attempt CONTINUE on notif #1: if cgroup.freeze cancelled it
                            // with -ERESTARTSYS, the kernel returns ENOENT (benign no-op) and the
                            // restarted notif #2 is continued in Disarmed; otherwise this releases
                            // the waiting execve without deadlocking.
                            let _ = notif_continue(lfd, notif.id);
                        } else {
                            let _ = notif_continue(lfd, notif.id);
                        }
                    }
                    ListenerState::Disarmed => {
                        let _ = notif_continue(lfd, notif.id);
                    }
                },
                Err(err) if err.raw_os_error() == Some(libc::ENOENT) => {
                    if listener_events & (libc::EPOLLHUP as u32) != 0 {
                        break;
                    }
                }
                Err(err) if err.raw_os_error() == Some(libc::EINTR) => {}
                Err(_) => break,
            }
        } else if listener_events & (libc::EPOLLHUP as u32) != 0 {
            break;
        }
    }
    drop(cancel_for_thread);
    drop(epoll_fd);
    drop(listener_fd);
}

impl Drop for ExecNotifyListener {
    fn drop(&mut self) {
        self.signal_stop();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::contract::ArgvPattern;
    use std::os::unix::net::UnixStream;
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};
    use std::sync::Mutex;

    fn run_bash_with_trigger(
        script: &str,
        trigger: ForkTrigger,
    ) -> (std::process::Output, Vec<(String, Vec<String>)>) {
        let (host, child_sock) = UnixStream::pair().unwrap();
        let child_fd = child_sock.as_raw_fd();
        let mut cmd = Command::new("/bin/bash");
        cmd.args(["--noprofile", "--norc", "-c", script])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        unsafe {
            cmd.pre_exec(move || {
                let lfd = install_exec_notify_filter()?;
                send_fd_raw(child_fd, lfd)?;
                libc::close(lfd);
                let mut go = [0_u8; 1];
                while libc::read(child_fd, go.as_mut_ptr().cast(), 1) < 0 {
                    if io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
                        return Err(io::Error::last_os_error());
                    }
                }
                Ok(())
            });
        }
        let hits = Arc::new(Mutex::new(Vec::new()));
        let hits_clone = Arc::clone(&hits);
        let handshaker = thread::spawn(move || {
            let listener_fd = recv_fd(host.as_raw_fd()).unwrap();
            let listener = ExecNotifyListener::spawn(listener_fd, trigger, move |path, argv| {
                hits_clone
                    .lock()
                    .unwrap()
                    .push((path.to_owned(), argv.to_vec()));
                TriggerBarrierOutcome::AbortedFailOpen
            })
            .unwrap();
            let _ = (&host).write_all(&[1_u8]);
            drop(host);
            listener
        });
        let child = cmd.spawn().unwrap();
        drop(child_sock);
        let listener = handshaker.join().unwrap();
        let output = child.wait_with_output().unwrap();
        listener.stop();
        let recorded = hits.lock().unwrap().clone();
        (output, recorded)
    }

    use std::io::Write;

    #[test]
    fn seccomp_unotify_triggers_once_on_matching_subcommand_and_avoids_false_trigger() {
        let trigger = ForkTrigger {
            patterns: vec![ArgvPattern {
                program_basename: "python3".into(),
                args_prefix: vec!["-c".into(), "print('target')".into()],
            }],
        };
        let (output, hits) = run_bash_with_trigger(
            "python3 -c \"print('prep')\" && python3 -c \"print('target')\" && python3 -c \"print('tail')\"",
            trigger,
        );
        assert!(output.status.success());
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            "prep\ntarget\ntail\n"
        );
        assert_eq!(hits.len(), 1);
        assert!(hits[0].0.ends_with("python3"));
        assert_eq!(hits[0].1.get(1).map(String::as_str), Some("-c"));
    }

    #[test]
    fn seccomp_unotify_handles_pipeline_concurrency_without_deadlock() {
        let trigger = ForkTrigger {
            patterns: vec![ArgvPattern {
                program_basename: "echo".into(),
                args_prefix: vec![],
            }],
        };
        // Use /bin/echo to guarantee an execve inside the pipeline alongside cat.
        let (output, hits) = run_bash_with_trigger("/bin/echo hello_pipe | cat | cat", trigger);
        assert!(output.status.success());
        assert_eq!(String::from_utf8_lossy(&output.stdout), "hello_pipe\n");
        assert_eq!(hits.len(), 1);
    }

    #[test]
    fn seccomp_unotify_short_circuit_produces_zero_triggers() {
        let trigger = ForkTrigger {
            patterns: vec![ArgvPattern {
                program_basename: "true".into(),
                args_prefix: vec![],
            }],
        };
        let (output, hits) = run_bash_with_trigger("false && /bin/true", trigger);
        assert!(!output.status.success());
        assert!(hits.is_empty());
    }


    #[test]
    fn t1_native_shell_semantics_readonly_trap_cd_stderr_zero_stdout_injection() {
        let trigger = ForkTrigger {
            patterns: vec![ArgvPattern {
                program_basename: "true".into(),
                args_prefix: vec![],
            }],
        };
        let script = r#"
set -e
readonly TOKEN="native_ok"
trap 'echo TRAP_RAN_EXACTLY_ONCE' EXIT
cd /tmp
echo "STDERR_LINE" >&2
/bin/true
printf 'PWD=%s TOKEN=%s
' "$(pwd -P)" "$TOKEN"
"#;
        let (output, hits) = run_bash_with_trigger(script, trigger);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "bash failed: stderr={stderr}");
        assert_eq!(hits.len(), 1, "expected 1 trigger hit on /bin/true, got {hits:?}");
        assert!(stderr.contains("STDERR_LINE"), "stderr lost: {stderr}");
        let lines: Vec<&str> = stdout.lines().collect();
        assert_eq!(
            lines,
            vec!["PWD=/tmp TOKEN=native_ok", "TRAP_RAN_EXACTLY_ONCE"],
            "stdout must have zero injected markers and exact native EXIT trap order: {stdout:?}"
        );
    }

    #[test]
    fn seccomp_unotify_works_across_unprivileged_userns_under_ptrace_scope_1() {
        let (host, child_sock) = UnixStream::pair().unwrap();
        let child_fd = child_sock.as_raw_fd();
        let mut cmd = Command::new("/bin/echo");
        cmd.arg("userns_ok").stdout(Stdio::piped());
        unsafe {
            cmd.pre_exec(move || {
                if libc::unshare(libc::CLONE_NEWUSER) < 0 {
                    return Err(io::Error::last_os_error());
                }
                let lfd = install_exec_notify_filter()?;
                send_fd_raw(child_fd, lfd)?;
                libc::close(lfd);
                let mut go = [0_u8; 1];
                let _ = libc::read(child_fd, go.as_mut_ptr().cast(), 1);
                Ok(())
            });
        }
        let trigger = ForkTrigger {
            patterns: vec![ArgvPattern {
                program_basename: "echo".into(),
                args_prefix: vec!["userns_ok".into()],
            }],
        };
        let hits = Arc::new(Mutex::new(0usize));
        let hits_clone = Arc::clone(&hits);
        let handshaker = thread::spawn(move || {
            let listener_fd = recv_fd(host.as_raw_fd()).unwrap();
            let listener = ExecNotifyListener::spawn(listener_fd, trigger, move |_, _| {
                *hits_clone.lock().unwrap() += 1;
                TriggerBarrierOutcome::AbortedFailOpen
            })
            .unwrap();
            let _ = (&host).write_all(&[1_u8]);
            drop(host);
            listener
        });
        let child = cmd.spawn().unwrap();
        drop(child_sock);
        let listener = handshaker.join().unwrap();
        let output = child.wait_with_output().unwrap();
        listener.stop();
        assert!(output.status.success());
        assert_eq!(String::from_utf8_lossy(&output.stdout), "userns_ok\n");
        assert_eq!(*hits.lock().unwrap(), 1);
    }
}
