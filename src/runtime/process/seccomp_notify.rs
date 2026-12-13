use std::io;
use std::mem::{size_of, size_of_val};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::thread;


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

const KCMP_FILE: libc::c_int = 0;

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

/// Async-signal-safe: sends an exec listener and its action's observation file.
/// A negative marker slot signals that the command does not need a listener.
pub(super) fn send_admission(sock_fd: RawFd, marker: Option<(RawFd, RawFd, RawFd)>) -> io::Result<()> {
    let mut slot = marker.map_or(-1, |(slot, _, _)| slot);
    let mut iov = libc::iovec {
        iov_base: (&raw mut slot).cast(),
        iov_len: size_of::<RawFd>(),
    };
    let mut control = [0_usize; 8];
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    if let Some((_, listener, records)) = marker {
        let fds = [listener, records];
        msg.msg_control = control.as_mut_ptr().cast();
        msg.msg_controllen = unsafe { libc::CMSG_SPACE(size_of_val(&fds) as u32) } as usize;
        unsafe {
            let header = libc::CMSG_FIRSTHDR(&msg);
            (*header).cmsg_level = libc::SOL_SOCKET;
            (*header).cmsg_type = libc::SCM_RIGHTS;
            (*header).cmsg_len = libc::CMSG_LEN(size_of_val(&fds) as u32) as usize;
            libc::CMSG_DATA(header).cast::<[RawFd; 2]>().write_unaligned(fds);
        }
    }
    loop {
        let rc = unsafe { libc::sendmsg(sock_fd, &msg, libc::MSG_NOSIGNAL) };
        if rc == size_of::<RawFd>() as isize {
            return Ok(());
        }
        if rc >= 0 {
            return Err(io::Error::from(io::ErrorKind::WriteZero));
        }
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
}

pub(crate) struct ExecAdmission {
    listener: OwnedFd,
    records: OwnedFd,
    slot: RawFd,
}

pub(super) fn recv_admission(sock_fd: RawFd) -> io::Result<Option<ExecAdmission>> {
    let mut slot: RawFd = -1;
    let mut iov = libc::iovec {
        iov_base: (&raw mut slot).cast(),
        iov_len: size_of::<RawFd>(),
    };
    // SO_PASSCRED adds credentials to the same message.
    let mut control = [0_usize; 16];
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = control.as_mut_ptr().cast();
    msg.msg_controllen = size_of_val(&control);
    let rc = unsafe { libc::recvmsg(sock_fd, &mut msg, libc::MSG_CMSG_CLOEXEC | libc::MSG_WAITALL) };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    if rc == 0 {
        return Err(io::Error::from(io::ErrorKind::UnexpectedEof));
    }
    let mut rights = Vec::new();
    unsafe {
        let mut header = libc::CMSG_FIRSTHDR(&msg);
        while !header.is_null() {
            if (*header).cmsg_level == libc::SOL_SOCKET && (*header).cmsg_type == libc::SCM_RIGHTS {
                let len = (*header).cmsg_len - libc::CMSG_LEN(0) as usize;
                let fds = libc::CMSG_DATA(header).cast::<RawFd>();
                for index in 0..len / size_of::<RawFd>() {
                    rights.push(OwnedFd::from_raw_fd(fds.add(index).read_unaligned()));
                }
            }
            header = libc::CMSG_NXTHDR(&msg, header);
        }
    }
    if rc == size_of::<RawFd>() as isize && msg.msg_flags & libc::MSG_CTRUNC == 0 {
        if slot == -1 && rights.is_empty() {
            return Ok(None);
        }
        if slot >= 0 && let Ok([listener, records]) = <[OwnedFd; 2]>::try_from(rights) {
            return Ok(Some(ExecAdmission { listener, records, slot }));
        }
    }
    Err(io::Error::new(io::ErrorKind::InvalidData, "invalid exec admission"))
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

fn marked_exec(
    listener_fd: RawFd,
    notif: &SeccompNotif,
    shell_pid: u32,
    slot: RawFd,
    records: RawFd,
) -> io::Result<bool> {
    // The authenticated admission PID names the outer Bash. A nested shell or
    // program may launch the same argv, but does not inherit this statement's
    // marker. Check parentage while the launching process is blocked in exec.
    if notif.pid != shell_pid {
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{}/stat", notif.pid)) else {
            return Ok(false);
        };
        let parent = stat.rsplit_once(") ").and_then(|(_, fields)| {
            fields.split_ascii_whitespace().nth(1)?.parse::<u32>().ok()
        });
        if parent != Some(shell_pid) {
            return Ok(false);
        }
    }
    if !notif_id_valid(listener_fd, notif.id) {
        return Ok(false);
    }
    let comparison = unsafe {
        libc::syscall(
            libc::SYS_kcmp,
            libc::getpid(),
            notif.pid as libc::pid_t,
            KCMP_FILE,
            records as libc::c_ulong,
            slot as libc::c_ulong,
        )
    };
    if comparison < 0 {
        let error = io::Error::last_os_error();
        return match error.raw_os_error() {
            Some(libc::EBADF | libc::ESRCH) => Ok(false),
            _ => Err(error),
        };
    }
    Ok(comparison == 0 && notif_id_valid(listener_fd, notif.id))
}

/// Closing the stop channel wakes poll. The scope joins the worker before its
/// borrowed command, watcher or environment can be released.
pub struct ExecNotifyListener<'scope> {
    stop: UnixStream,
    worker: thread::ScopedJoinHandle<'scope, io::Result<()>>,
}

impl<'scope> ExecNotifyListener<'scope> {
    pub(crate) fn spawn(
        scope: &'scope thread::Scope<'scope, '_>,
        admission: ExecAdmission,
        shell_pid: u32,
        on_trigger: impl FnOnce() + Send + 'scope,
    ) -> io::Result<Self> {
        let (stop, wake) = UnixStream::pair()?;
        let worker = thread::Builder::new().name("ascout-exec-notify".into()).spawn_scoped(scope, move || {
            let ExecAdmission { listener, records, slot } = admission;
            let fd = listener.as_raw_fd();
            let mut events = [fd, wake.as_raw_fd()].map(|fd| libc::pollfd {
                fd, events: libc::POLLIN, revents: 0,
            });
            let mut armed = Some(on_trigger);
            // The first exec starts Bash itself, before it can create a marker.
            let mut starting_shell = true;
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
                if starting_shell && notif.pid == shell_pid {
                    starting_shell = false;
                } else if armed.is_some() {
                    match marked_exec(fd, &notif, shell_pid, slot, records.as_raw_fd()) {
                        Ok(true) => armed.take().unwrap()(),
                        Ok(false) => {}
                        Err(error) => {
                            tracing::warn!(%error, "skipping mid-action fork: cannot compare exec marker file descriptions");
                            armed = None;
                        }
                    }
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
    use crate::runtime::{backend::CancelHandle, bash_observation::BashObservation, holder_control, process::handshake};
    use std::io::Write;
    use std::os::unix::process::CommandExt;
    use std::process::Command;

    const RUNNER: &str = r#"#!/bin/bash
for fd in /proc/$$/fd/*; do
    case $(readlink "$fd") in
        '/memfd:ascout-bash (deleted)') exit 91 ;;
    esac
done
if [[ -v BASH_ENV ]] || compgen -e | grep -q '^__ascout_exec_'; then
    exit 92
fi
cat value
"#;

    fn run(source: &str, offset: usize) -> (std::process::Output, Vec<String>) {
        let temp = tempfile::tempdir().unwrap();
        let value = temp.path().join("value");
        std::fs::write(&value, "before\n").unwrap();
        // An actual exec under the same name and argv can happen before the
        // selected Bash statement. Read the file while exec is still blocked.
        use std::os::unix::fs::PermissionsExt;
        for program in ["pytest", "fdflags"] {
            let runner = temp.path().join(program);
            std::fs::write(&runner, RUNNER).unwrap();
            std::fs::set_permissions(&runner, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let (host, mut holder) = UnixStream::pair().unwrap();
        let mut hits = Vec::new();
        let output = thread::scope(|scope| {
            let child = scope.spawn(|| {
                holder.write_all(&[1]).unwrap();
                let socket = holder_control::receive(&holder).unwrap().unwrap();
                let fd = socket.as_raw_fd();
                let mut cmd = Command::new("/bin/bash");
                cmd.args(["--noprofile", "--norc", "-c", source])
                    .current_dir(temp.path())
                    .env("PATH", format!("{}:/usr/bin:/bin", temp.path().display()))
                    .env_remove("BASH_ENV");
                let observation = BashObservation::attach(&mut cmd, source, Some(offset));
                let marker = observation.as_ref().and_then(BashObservation::exec_marker);
                unsafe { cmd.pre_exec(move || handshake::await_admission(fd, true, marker)); }
                cmd.output().unwrap()
            });
            let (fd, gate) = handshake::admit(&host, None, &CancelHandle::default(), true, || Ok(())).unwrap();
            let listener = fd.map(|fd| ExecNotifyListener::spawn(scope, fd, gate.pid, || {
                hits.push(std::fs::read_to_string(&value).unwrap());
            }).unwrap());
            gate.release().unwrap();
            let output = child.join().unwrap();
            if let Some(listener) = listener {
                listener.stop().unwrap();
            }
            output
        });
        (output, hits)
    }

    #[test]
    fn observes_only_the_selected_outer_statement() {
        for prefix in ["", "bash -c 'pytest -q' && ", "pytest --version && "] {
            let source = format!("{prefix}sed -i 's/before/after/' value && pytest -q");
            let (output, hits) = run(&source, source.rfind("pytest -q").unwrap());
            assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
            assert_eq!(hits, ["after\n"], "{source}");
            assert!(output.stdout.ends_with(b"after\n"));
        }
    }

    #[test]
    fn skips_short_circuited_ambiguous_and_unsupported_statements() {
        for source in [
            "false && pytest -q; pytest --version",
            "false && pytest -q; pytest -q",
            "sed -i 's/before/after/' value | cat; pytest -q",
            "echo \"$USER\" && pytest -q",
        ] {
            let offset = source.find("pytest -q").unwrap();
            let (output, hits) = run(source, offset);
            assert!(output.status.success());
            assert!(hits.is_empty(), "{source}");
        }
    }

    #[test]
    fn preserves_path_lookup_for_fdflags_and_marks_quoted_arguments() {
        let source = "fdflags -q; sed -i 's/before/after/' value && fdflags 'two words'";
        let (output, hits) = run(source, source.rfind("fdflags").unwrap());
        assert!(output.status.success(), "{output:?}");
        assert_eq!(output.stdout, b"before\nafter\n");
        assert_eq!(hits, ["after\n"]);
    }

    #[test]
    fn distinguishes_equal_calls_on_different_lines() {
        let source = "pytest -q\nsed -i 's/before/after/' value\npytest -q";
        let (output, hits) = run(source, source.rfind("pytest").unwrap());
        assert_eq!(output.stdout, b"before\nafter\n");
        assert_eq!(hits, ["after\n"]);
    }
}
