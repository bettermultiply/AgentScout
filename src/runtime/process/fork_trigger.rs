use std::io;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::thread;

use super::handshake;
use crate::runtime::backend::CancelHandle;

// Closing one descriptor cannot wake the peer while a duplicate still exists.
struct TriggerEndpoint(OwnedFd);

impl Drop for TriggerEndpoint {
    fn drop(&mut self) {
        // SAFETY: self owns this socket descriptor until after drop returns.
        unsafe { libc::shutdown(self.0.as_raw_fd(), libc::SHUT_WR) };
    }
}

pub(crate) struct Listener<'scope> {
    stop: UnixStream,
    worker: thread::ScopedJoinHandle<'scope, io::Result<()>>,
}

impl<'scope> Listener<'scope> {
    pub(crate) fn spawn(
        scope: &'scope thread::Scope<'scope, '_>,
        host: OwnedFd,
        bash_pid: u32,
        cancel: &'scope CancelHandle,
        on_trigger: impl FnOnce() + Send + 'scope,
    ) -> io::Result<Self> {
        let host = TriggerEndpoint(host);
        let (stop, wake) = UnixStream::pair()?;
        let fd = host.0.as_raw_fd();
        handshake::enable(fd)?;
        let worker = thread::Builder::new()
            .name("ascout-fork-trigger".into())
            .spawn_scoped(scope, move || {
                // Keep the write half open until the snapshot callback has returned.
                let _host = host;
                let mut events = [fd, wake.as_raw_fd()].map(|fd| libc::pollfd {
                    fd,
                    events: libc::POLLIN,
                    revents: 0,
                });
                while !cancel.is_cancelled() {
                    match unsafe { libc::poll(events.as_mut_ptr(), 2, 20) } {
                        0 => continue,
                        -1 => {
                            let error = io::Error::last_os_error();
                            if error.kind() == io::ErrorKind::Interrupted {
                                continue;
                            }
                            return Err(error);
                        }
                        _ => (),
                    }
                    if events[1].revents != 0 || cancel.is_cancelled() {
                        break;
                    }
                    match handshake::receive(fd, libc::MSG_DONTWAIT) {
                        Ok(Some((b'1', Some(pid), None))) if pid == bash_pid => {
                            on_trigger();
                            break;
                        }
                        Ok(Some(_)) => (),
                        Ok(None) => break,
                        Err(error)
                            if matches!(
                                error.kind(),
                                io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                            ) =>
                        {
                            ()
                        }
                        Err(error) => return Err(error),
                    }
                }
                Ok(())
            })?;
        Ok(Self { stop, worker })
    }

    pub(crate) fn stop(self) -> io::Result<()> {
        drop(self.stop);
        self.worker
            .join()
            .map_err(|_| io::Error::other("fork trigger listener panicked"))?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::time::Duration;

    #[test]
    fn cancellation_closes_endpoint_even_if_peer_is_alive() {
        let (host, mut peer) = UnixStream::pair().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
        let duplicate = host.try_clone().unwrap();
        let cancel = CancelHandle::default();
        thread::scope(|scope| {
            let listener = Listener::spawn(scope, host.into(), std::process::id(), &cancel, || {
                panic!("unexpected trigger");
            })
            .unwrap();
            cancel.cancel();
            let result = peer.read(&mut [0]);
            listener.stop().unwrap();
            assert_eq!(result.unwrap(), 0);
            drop(duplicate);
        });
    }
}
