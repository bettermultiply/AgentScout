use ascout::{
    protocol::endpoint::{Listener, Stream},
    runtime::{RuntimeConfig, proxy::RuntimeProxy},
};
use std::{
    io::{self, Write},
    net::Shutdown,
    path::PathBuf,
    sync::Arc,
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::Duration,
};

#[path = "ascout-runtime-adapter/config.rs"]
mod config;

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn request_shutdown(_: libc::c_int) {
    STOP.store(true, Ordering::Relaxed);
}

fn install_shutdown_handlers() -> io::Result<()> {
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = request_shutdown as *const () as usize;
        libc::sigemptyset(&mut action.sa_mask);
        for signal in [libc::SIGINT, libc::SIGTERM] {
            if libc::sigaction(signal, &action, std::ptr::null_mut()) != 0 {
                return Err(io::Error::last_os_error());
            }
        }
    }
    Ok(())
}

fn parse_caller(value: &str) -> Result<(u32, u32), Box<dyn std::error::Error>> {
    let (uid, gid) = value
        .split_once(':')
        .ok_or("--caller must be formatted as <uid>:<gid>")?;
    let uid = uid.parse::<u32>().map_err(|_| "invalid uid in --caller")?;
    let gid = gid.parse::<u32>().map_err(|_| "invalid gid in --caller")?;
    Ok((uid, gid))
}

fn main() {
    let telemetry = ascout::telemetry::init("ascout-runtime");
    if let Err(error) = run() {
        eprintln!("ascout-runtime-adapter: {error}");
        drop(telemetry);
        std::process::exit(1);
    }
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    const USAGE: &str = "Usage: ascout-runtime-adapter [--listen <endpoint>] [--single-session] [--config <path>] [--state-dir <dir>] [--caller <uid>:<gid>]";
    let mut args = std::env::args_os().skip(1);
    let (mut config_path, mut listen, mut state_dir, mut caller) = (None, None, None, None);
    let mut single_session = false;
    while let Some(arg) = args.next() {
        let slot = match arg.to_str() {
            Some("--help" | "-h") => { println!("{USAGE}"); return Ok(()); }
            Some("--config") => &mut config_path,
            Some("--listen") => &mut listen,
            Some("--state-dir") => &mut state_dir,
            Some("--caller") => &mut caller,
            Some("--single-session") if !single_session => {
                single_session = true;
                continue;
            }
            _ => return Err(format!("unexpected option {arg:?}; {USAGE}").into()),
        };
        if slot.is_some() { return Err(format!("duplicate option {arg:?}").into()); }
        *slot = Some(args.next().ok_or_else(|| format!("{arg:?} requires a value"))?);
    }
    let listen = listen
        .map(|value| value.into_string().map_err(|_| "invalid UTF-8 in --listen"))
        .transpose()?;
    let caller = caller
        .map(|value| -> Result<(u32, u32), Box<dyn std::error::Error>> {
            let text = value.into_string().map_err(|_| "invalid UTF-8 in --caller")?;
            parse_caller(&text)
        })
        .transpose()?;
    let optional = config_path.is_none();
    let path = match config_path {
        Some(path) => PathBuf::from(path),
        None => std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(|home| PathBuf::from(home).join(".config/ascout/runtime.toml"))
            .unwrap_or_else(|| PathBuf::from("/etc/ascout/runtime.toml")),
    };
    install_shutdown_handlers()?;
    let config = RuntimeConfig::load(&path, optional)?;
    let privileged_defaults = optional && unsafe { libc::geteuid() } == 0;
    let endpoint = listen
        .or_else(|| config.listen.clone())
        .unwrap_or_else(|| if privileged_defaults {
            config::PRIVILEGED_LISTEN.into()
        } else {
            "127.0.0.1:0".into()
        });
    let proxy = Arc::new(config::assemble(
        &path,
        config,
        state_dir.map(PathBuf::from).or_else(|| {
            // The filesystem backend creates its state directory and parents.
            privileged_defaults.then(|| PathBuf::from(config::PRIVILEGED_STATE_DIR))
        }),
        caller,
    )?);
    let identity = proxy.caller_identity;
    if identity.is_some() && !endpoint.starts_with("unix://") {
        return Err("the privileged runtime requires an explicit unix:// endpoint".into());
    }
    let listener = if privileged_defaults {
        Listener::bind_with_parent(&endpoint)?
    } else {
        Listener::bind(&endpoint)?
    };
    if let (Some((uid, gid)), Listener::Unix { path, .. }) = (identity, &listener) {
        use std::os::unix::fs::{PermissionsExt, chown};
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
        chown(path, Some(uid), Some(gid))?;
    }
    let result = serve(listener, &proxy, single_session);
    let shutdown = proxy.runtime.shutdown().map_err(io::Error::other);
    shutdown.and(result)?;
    Ok(())
}

fn serve(listener: Listener, proxy: &Arc<RuntimeProxy>, single: bool) -> io::Result<()> {
    listener.set_nonblocking(true)?;
    {
        let mut stdout = io::stdout().lock();
        writeln!(stdout, "LISTENING {}", listener.endpoint()?)?;
        stdout.flush()?;
    }
    let mut active: Vec<(Stream, thread::JoinHandle<io::Result<()>>)> = Vec::new();
    let mut accepted = false;
    let join = |worker: thread::JoinHandle<io::Result<()>>| {
        worker
            .join()
            .map_err(|_| io::Error::other("Runtime session panicked"))
            .and_then(|result| result)
    };
    let result = loop {
        let mut i = 0;
        while i < active.len() {
            if active[i].1.is_finished() {
                let (_, worker) = active.swap_remove(i);
                let result = join(worker);
                if single {
                    return result;
                }
                if let Err(error) = result {
                    eprintln!("Runtime session: {error}");
                }
            } else {
                i += 1;
            }
        }
        if STOP.load(Ordering::Relaxed) {
            break Ok(());
        }
        if !single || !accepted {
            match listener
                .accept()
                .and_then(|stream| Ok((stream.try_clone()?, stream)))
            {
                Ok((control, stream)) => {
                    let proxy = proxy.clone();
                    active.push((control, thread::spawn(move || proxy.serve(stream))));
                    accepted = true;
                    continue;
                }
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                    ) => {}
                Err(error) => break Err(error),
            }
        }
        thread::sleep(Duration::from_millis(15));
    };
    drop(listener);
    for (stream, _) in &active {
        let _ = stream.shutdown(Shutdown::Both);
    }
    let mut final_error = result;
    for (_, worker) in active {
        if let Err(error) = join(worker) {
            if final_error.is_ok() {
                final_error = Err(error);
            }
        }
    }
    final_error
}
