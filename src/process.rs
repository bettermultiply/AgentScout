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
