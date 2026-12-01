use super::ui;
use ascout::control_plane::coordination::execution::Event;
use std::io::Read;
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::sync::{
    atomic::{AtomicBool, AtomicI32, Ordering},
    mpsc,
};
use std::{io, thread, time::Duration};

static SIGNAL_FD: AtomicI32 = AtomicI32::new(-1);

static SHUTDOWN_REQUESTED: AtomicBool = AtomicBool::new(false);
static INTERRUPT_REQUESTED: AtomicBool = AtomicBool::new(false);

extern "C" fn request_shutdown(signal: libc::c_int) {
    // Signal handlers must not allocate, lock, or perform transport I/O.
    if signal == libc::SIGINT {
        INTERRUPT_REQUESTED.store(true, Ordering::Release);
    } else {
        SHUTDOWN_REQUESTED.store(true, Ordering::Release);
    }
    let fd = SIGNAL_FD.load(Ordering::Relaxed);
    if fd >= 0 {
        unsafe {
            libc::write(fd, [1u8].as_ptr().cast(), 1);
        }
    }
}

pub fn shutdown_requested() -> bool {
    SHUTDOWN_REQUESTED.load(Ordering::Acquire) || INTERRUPT_REQUESTED.load(Ordering::Acquire)
}

pub fn install_shutdown_handlers() -> io::Result<()> {
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = request_shutdown as *const () as usize;
        action.sa_flags = libc::SA_RESTART;
        libc::sigemptyset(&mut action.sa_mask);
        for signal in [libc::SIGINT, libc::SIGTERM] {
            if libc::sigaction(signal, &action, std::ptr::null_mut()) != 0 {
                return Err(io::Error::last_os_error());
            }
        }
    }
    Ok(())
}

fn forward_signals(
    mut reader: UnixStream,
    shutdown: &AtomicBool,
    interrupt: &AtomicBool,
    sender: mpsc::Sender<Event>,
) {
    // A full wake pipe can drop a write, so poll the pending intent too.
    let mut byte = [0];
    loop {
        if shutdown.swap(false, Ordering::AcqRel) {
            let _ = sender.send(Event::Request(ui::Request::Shutdown));
        }
        if interrupt.swap(false, Ordering::AcqRel) {
            let _ = sender.send(Event::Request(ui::Request::Interrupt));
        }
        match reader.read(&mut byte) {
            Ok(0) => break,
            Ok(_) => {}
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                        | io::ErrorKind::Interrupted
                ) => {}
            Err(_) => break,
        }
    }
}

pub struct SignalForwarding {
    writer: UnixStream,
    worker: Option<thread::JoinHandle<()>>,
}

impl Drop for SignalForwarding {
    fn drop(&mut self) {
        SIGNAL_FD.store(-1, Ordering::Relaxed);
        let _ = self.writer.shutdown(std::net::Shutdown::Write);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

pub fn forward(events: mpsc::Sender<Event>) -> io::Result<SignalForwarding> {
    let (reader, writer) = UnixStream::pair()?;
    reader.set_read_timeout(Some(Duration::from_millis(20)))?;
    writer.set_nonblocking(true)?;
    let worker = thread::Builder::new().spawn(move || {
        forward_signals(reader, &SHUTDOWN_REQUESTED, &INTERRUPT_REQUESTED, events)
    })?;
    SIGNAL_FD.store(writer.as_raw_fd(), Ordering::Relaxed);
    Ok(SignalForwarding {
        writer,
        worker: Some(worker),
    })
}
