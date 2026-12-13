use std::io;
use std::mem::{size_of, size_of_val};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::thread;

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
    let offset = usize::from(notif.data.nr as libc::c_long == libc::SYS_execveat);
    let read_string = |address, limit| {
        let mut bytes = vec![0u8; limit];
        let count = read_remote_bytes(pid, address, &mut bytes).ok()?;
        bytes.truncate(bytes[..count].iter().position(|&byte| byte == 0)?);
        String::from_utf8(bytes).ok()
    };
    let pathname = read_string(notif.data.args[offset], MAX_PATHNAME_BYTES)?;
    let mut pointers = [0; (MAX_ARGV_COUNT + 1) * size_of::<usize>()];
    let count = read_remote_bytes(pid, notif.data.args[offset + 1], &mut pointers).ok()?;
    let mut argv = Vec::new();
    for bytes in pointers[..count].chunks_exact(size_of::<usize>()) {
        let address = usize::from_ne_bytes(bytes.try_into().ok()?);
        if address == 0 {
            return notif_id_valid(listener_fd, notif.id).then_some((pathname, argv));
        }
        argv.push(read_string(address as u64, MAX_ARG_BYTES)?);
    }
    None // No terminating null pointer: never match a partial argument list.
}

/// Closing the stop channel wakes poll. The scope joins the worker before its
/// borrowed command, watcher or environment can be released.
pub struct ExecNotifyListener<'scope> {
    stop: UnixStream,
    worker: thread::ScopedJoinHandle<'scope, io::Result<()>>,
}

impl<'scope> ExecNotifyListener<'scope> {
    pub fn spawn(
        scope: &'scope thread::Scope<'scope, '_>,
        listener: OwnedFd,
        trigger: ForkTrigger,
        on_trigger: impl FnOnce(&str, &[String]) + Send + 'scope,
    ) -> io::Result<Self> {
        let (stop, wake) = UnixStream::pair()?;
        let worker = thread::Builder::new().name("ascout-exec-notify".into()).spawn_scoped(scope, move || {
            let fd = listener.as_raw_fd();
            let mut events = [fd, wake.as_raw_fd()].map(|fd| libc::pollfd {
                fd, events: libc::POLLIN, revents: 0,
            });
            let mut armed = Some(on_trigger);
            loop {
                if unsafe { libc::poll(events.as_mut_ptr(), 2, -1) } < 0 {
                    let err = io::Error::last_os_error();
                    if err.kind() == io::ErrorKind::Interrupted { continue; }
                    return Err(err);
                }
                if events[1].revents != 0 || events[0].revents & libc::POLLIN == 0 {
                    return Ok(());
                }
                // Only one receive per readiness notification: a second can block.
                let notif = match notif_recv(fd) {
                    Ok(notif) => notif,
                    Err(err) if matches!(err.raw_os_error(), Some(libc::ENOENT | libc::EINTR)) => continue,
                    Err(err) => return Err(err),
                };
                if armed.is_some() && let Some((path, argv)) = read_exec_args(fd, &notif)
                    && trigger.matches(&path, &argv) && let Some(callback) = armed.take()
                {
                    callback(&path, &argv);
                }
                // Freeze may have restarted execve; ENOENT on the old ID is benign.
                notif_continue(fd, notif.id)?;
            }
        })?;
        Ok(Self { stop, worker })
    }

    pub fn stop(self) -> io::Result<()> {
        drop(self.stop);
        self.worker.join().map_err(|_| io::Error::other("exec listener panicked"))?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::contract::ArgvPattern;
    use crate::runtime::{backend::CancelHandle, holder_control, process::handshake};
    use std::io::Write;
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};

    fn run_bash_with_trigger(script: &str, trigger: ForkTrigger) -> (std::process::Output, Vec<(String, Vec<String>)>) {
        let mut cmd = Command::new("/bin/bash");
        cmd.args(["--noprofile", "--norc", "-c", script]);
        run(cmd, trigger)
    }

    fn run(mut cmd: Command, trigger: ForkTrigger) -> (std::process::Output, Vec<(String, Vec<String>)>) {
        let (host, mut holder) = UnixStream::pair().unwrap();
        let mut hits = Vec::new();
        let output = thread::scope(|scope| {
            let child = scope.spawn(move || {
                holder.write_all(&[1]).unwrap();
                let socket = holder_control::receive(&holder).unwrap().unwrap();
                let fd = socket.as_raw_fd();
                unsafe { cmd.pre_exec(move || handshake::await_admission(fd, true)); }
                cmd.stdout(Stdio::piped()).stderr(Stdio::piped()).output().unwrap()
            });
            let (fd, gate) = handshake::admit(&host, None, &CancelHandle::default(), true, || Ok(())).unwrap();
            let listener = ExecNotifyListener::spawn(scope, fd.unwrap(), trigger, |path, argv| {
                hits.push((path.to_owned(), argv.to_vec()));
            }).unwrap();
            gate.release().unwrap();
            let output = child.join().unwrap();
            listener.stop().unwrap();
            output
        });
        (output, hits)
    }

    #[test]
    fn seccomp_unotify_triggers_once_on_matching_subcommand_and_avoids_false_trigger() {
        let trigger = ForkTrigger {
            patterns: vec![ArgvPattern {
                program_basename: "python3".into(),
                args: vec!["-c".into(), "print('target')".into()],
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
                args: vec!["hello_pipe".into()],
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
                args: vec![],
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
                args: vec![],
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
    fn seccomp_unotify_works_across_unprivileged_userns() {
        let mut cmd = Command::new("/bin/echo");
        cmd.arg("userns_ok");
        unsafe { cmd.pre_exec(|| {
            if libc::unshare(libc::CLONE_NEWUSER) < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }); }
        let (output, hits) = run(cmd, ForkTrigger { patterns: vec![ArgvPattern {
            program_basename: "echo".into(), args: vec!["userns_ok".into()],
        }] });
        assert!(output.status.success());
        assert_eq!(hits.len(), 1);
    }
}
