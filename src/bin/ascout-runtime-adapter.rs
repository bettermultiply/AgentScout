use std::io::{self, Read};
use std::net::{Shutdown, TcpStream};
use std::os::fd::IntoRawFd;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicI32, Ordering};
use std::thread;

static SIGNAL_FD: AtomicI32 = AtomicI32::new(-1);

extern "C" fn request_shutdown(_: libc::c_int) {
    let fd = SIGNAL_FD.swap(-1, Ordering::Relaxed);
    if fd >= 0 {
        unsafe { libc::close(fd) };
    }
}

fn install_shutdown_handler() -> io::Result<UnixStream> {
    let (reader, writer) = UnixStream::pair()?;
    // The handler owns the descriptor. Closing it wakes the reader with EOF.
    let fd = writer.into_raw_fd();
    SIGNAL_FD.store(fd, Ordering::Relaxed);
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = request_shutdown as *const () as usize;
        action.sa_flags = libc::SA_RESTART;
        libc::sigemptyset(&mut action.sa_mask);
        if libc::sigaction(libc::SIGTERM, &action, std::ptr::null_mut()) != 0 {
            let error = io::Error::last_os_error();
            libc::close(fd);
            return Err(error);
        }
    }
    Ok(reader)
}

#[path = "ascout-runtime-adapter/config.rs"]
mod config;

fn main() {
    let telemetry = ascout::telemetry::init("ascout-runtime");
    if let Err(error) = run() {
        eprintln!("ascout-runtime-adapter: {error}");
        drop(telemetry);
        std::process::exit(1);
    }
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    let mut arguments = std::env::args_os().skip(1);
    if arguments.next().as_deref() != Some(std::ffi::OsStr::new("--config")) {
        return Err("usage: ascout-runtime-adapter --config <path>".into());
    }
    let path = PathBuf::from(arguments.next().ok_or("missing config path")?);
    if arguments.next().is_some() {
        return Err("unexpected command-line argument".into());
    }
    let mut shutdown = install_shutdown_handler()?;
    let (proxy, control_address) = config::assemble(&path)?;
    proxy.run_with_stream(|| {
        let stream = TcpStream::connect(&control_address)?;
        let control = stream.try_clone()?;
        thread::Builder::new().spawn(move || {
            if let Err(error) = shutdown.read_exact(&mut [0])
                && error.kind() == io::ErrorKind::UnexpectedEof
            {
                let _ = control.shutdown(Shutdown::Both);
            }
        })?;
        Ok(stream)
    })?;
    Ok(())
}
