use std::process::Command;

#[cfg(target_os = "linux")]
use std::{io, os::unix::process::CommandExt};

/// Make a child exit when the Linux thread that spawns it exits.
///
/// Use this only from a thread that stays alive for the parent's lifetime.
/// The parent PID check catches reparenting between fork and prctl.
#[cfg(target_os = "linux")]
pub fn configure_parent_death_signal(command: &mut Command) {
    let parent_pid = std::process::id() as libc::pid_t;
    unsafe {
        command.pre_exec(move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) != 0 {
                return Err(io::Error::last_os_error());
            }
            if libc::getppid() != parent_pid {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "parent exited while starting child",
                ));
            }
            Ok(())
        });
    }
}

#[cfg(not(target_os = "linux"))]
pub fn configure_parent_death_signal(_command: &mut Command) {}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::{
        io::{BufRead, BufReader, Read},
        os::fd::{AsRawFd, OwnedFd},
        os::unix::net::UnixStream,
        process::Stdio,
        time::Duration,
    };

    #[test]
    fn configured_child_starts_normally() {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "exit 0"]);
        configure_parent_death_signal(&mut command);
        assert!(command.status().unwrap().success());
    }

    #[test]
    fn configured_child_exits_when_parent_is_killed() {
        let (reader, writer) = UnixStream::pair().unwrap();
        reader
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let mut parent = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "process::tests::parent_process", "--nocapture"])
            .env("ASCOUT_TEST_PARENT_DEATH", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::from(OwnedFd::from(writer)))
            .spawn()
            .unwrap();
        let child = (|| -> io::Result<_> {
            let mut line = String::new();
            BufReader::new(reader).read_line(&mut line)?;
            let pid = line.trim().parse().map_err(io::Error::other)?;
            let pid = rustix::process::Pid::from_raw(pid)
                .ok_or_else(|| io::Error::other("invalid child PID"))?;
            Ok(rustix::process::pidfd_open(
                pid,
                rustix::process::PidfdFlags::empty(),
            )?)
        })();
        parent.kill().unwrap();
        parent.wait().unwrap();
        let child = child.unwrap();
        let mut poll = libc::pollfd {
            fd: child.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        assert_eq!(unsafe { libc::poll(&mut poll, 1, 3_000) }, 1);
        assert_ne!(poll.revents & libc::POLLIN, 0);
    }

    #[test]
    fn parent_process() {
        if std::env::var_os("ASCOUT_TEST_PARENT_DEATH").is_none() {
            return;
        }
        let mut command = Command::new("/bin/sleep");
        command.arg("10").stdin(Stdio::null()).stderr(Stdio::null());
        configure_parent_death_signal(&mut command);
        let mut child = command.spawn().unwrap();
        eprintln!("{}", child.id());
        let _ = io::stdin().read_exact(&mut [0]);
        let _ = child.kill();
        child.wait().unwrap();
    }
}
