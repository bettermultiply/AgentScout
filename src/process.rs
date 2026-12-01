use std::io;
use std::process::Command;

#[cfg(unix)]
use std::os::unix::process::CommandExt;

/// Make a child exit when its creating process disappears.
///
/// The parent PID check closes the interval between fork and prctl: a child
/// reparented before the hook runs must not continue as an orphan.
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::{process::Stdio, thread, time::Duration};

    #[test]
    fn configured_child_starts_normally() {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "exit 0"]);
        command.stdout(Stdio::null()).stderr(Stdio::null());
        configure_parent_death_signal(&mut command);
        assert!(command.spawn().unwrap().wait_with_output().unwrap().status.success());
        let _ = thread::sleep(Duration::from_millis(1));
    }
}
