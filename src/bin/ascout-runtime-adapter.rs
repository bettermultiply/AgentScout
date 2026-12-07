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
    const USAGE: &str = "Usage: ascout-runtime-adapter --control-address <addr> [--config <path>] [--state-dir <dir>]";
    let mut args = std::env::args_os().skip(1);
    let (mut config_path, mut control_address, mut state_dir) = (None, None, None);
    while let Some(arg) = args.next() {
        let slot = match arg.to_str() {
            Some("--help" | "-h") => { println!("{USAGE}"); return Ok(()); }
            Some("--config") => &mut config_path,
            Some("--control-address") => &mut control_address,
            Some("--state-dir") => &mut state_dir,
            _ => return Err(format!("unexpected option {arg:?}; {USAGE}").into()),
        };
        if slot.is_some() { return Err(format!("duplicate option {arg:?}").into()); }
        *slot = Some(args.next().ok_or_else(|| format!("{arg:?} requires a value"))?);
    }
    let control_address = control_address.as_deref().and_then(|s| s.to_str()).ok_or(USAGE)?;
    let optional = config_path.is_none();
    let path = match config_path {
        Some(path) => PathBuf::from(path),
        None => PathBuf::from(std::env::var_os("HOME").ok_or("HOME is not set")?).join(".config/ascout/runtime.toml"),
    };
    let mut shutdown = install_shutdown_handler()?;
    let proxy = config::assemble(&path, optional, state_dir.map(PathBuf::from))?;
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
