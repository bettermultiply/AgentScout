use ascout::runtime::backends::filesystem::intercept::rules::CompiledPolicy;
use ascout::runtime::{bash_observation::BashObservation, environment, execution_wire::Body};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::{
    fs::PermissionsExt,
    net::{UnixListener, UnixStream},
    process::{CommandExt, ExitStatusExt},
};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, atomic::{AtomicUsize, Ordering}};
use std::thread;
use std::time::{Duration, Instant};

const HEADER_LIMIT: usize = 1024 * 1024;
const FRAME_SIZE: usize = 64 * 1024;
const MAX_LINE_BYTES: u64 = 32 * 1024 * 1024;
const OUTPUT_QUOTA: usize = 256 * 1024 * 1024;
const OUTPUT_LIMIT: usize = 32 * 1024 * 1024;
const POLL: Duration = Duration::from_millis(10);
const FLUSH: Duration = Duration::from_millis(500);

#[derive(Default)]
struct Holder {
    spool_directory: PathBuf,
    writers: Mutex<Writers>,
    policy: Mutex<Option<(Arc<CompiledPolicy>, u64)>>,
    output_used: AtomicUsize,
}

#[derive(Default)]
struct Writers {
    pids: HashSet<i32>,
    spawning: usize,
}

struct OutputReservation<'a> {
    used: &'a AtomicUsize,
    bytes: usize,
}

impl OutputReservation<'_> {
    fn grow(&mut self, bytes: usize) -> io::Result<()> {
        #[allow(deprecated)] // Keep compatibility with Rust versions before try_update.
        self.used.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
            (used + bytes <= OUTPUT_QUOTA).then_some(used + bytes)
        }).map_err(|_| io::Error::other("holder output spool quota exceeded"))?;
        self.bytes += bytes;
        Ok(())
    }
}

impl Drop for OutputReservation<'_> {
    fn drop(&mut self) {
        self.used.fetch_sub(self.bytes, Ordering::Relaxed);
    }
}

fn set_subreaper() -> io::Result<()> {
    if unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub fn listen(socket: &Path) -> io::Result<UnixListener> {
    set_subreaper()?;
    match fs::remove_file(socket) {
        Ok(()) => (),
        Err(e) if e.kind() == io::ErrorKind::NotFound => (),
        Err(e) => return Err(e),
    }
    let listener = UnixListener::bind(socket)?;
    fs::set_permissions(socket, fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}

pub fn serve(listener: UnixListener) -> io::Result<()> {
    let address = listener.local_addr()?;
    let spool_directory = address
        .as_pathname()
        .and_then(Path::parent)
        .ok_or_else(|| io::Error::other("missing socket directory"))?
        .to_owned();
    serve_requests(spool_directory, || listener.accept().map(|(socket, _)| Some(socket)))
}

pub fn serve_control(control: UnixStream, spool_directory: PathBuf) -> io::Result<()> {
    set_subreaper()?;
    serve_requests(spool_directory, || ascout::runtime::holder_control::receive(&control))
}

fn serve_requests(spool_directory: PathBuf, mut receive: impl FnMut() -> io::Result<Option<UnixStream>>) -> io::Result<()> {
    let holder = Arc::new(Holder {
        spool_directory,
        ..Holder::default()
    });
    let reaper = holder.clone();
    thread::spawn(move || {
        loop {
            thread::sleep(Duration::from_millis(100));
            let writers = reaper.writers.lock().unwrap();
            if writers.spawning != 0 { continue; }
            if writers.pids.is_empty() {
                while unsafe { libc::waitpid(-1, std::ptr::null_mut(), libc::WNOHANG) } > 0 {}
            } else {
                let me = std::process::id() as i32;
                for (pid, (parent, state)) in processes() {
                    if parent == me && state == b'Z' && !writers.pids.contains(&pid) {
                        unsafe {
                            libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG);
                        }
                    }
                }
            }
        }
    });
    while let Some(mut socket) = receive()? {
        let holder = holder.clone();
        thread::spawn(move || {
            if let Err(error) = holder.request(&mut socket) {
                let category = if error.kind() == io::ErrorKind::Interrupted {
                    "cancelled"
                } else {
                    environment::error_category(&error)
                };
                let _ = header(
                    &mut socket,
                    json!({"error":error.to_string(),"error_category":category}),
                );
            }
        });
    }
    Ok(())
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}

fn string<'a>(v: &'a Value, field: &str) -> io::Result<&'a str> {
    v[field]
        .as_str()
        .ok_or_else(|| invalid(format!("invalid {field}")))
}

fn number(v: &Value, field: &str, default: Option<u64>) -> io::Result<u64> {
    v.get(field)
        .map_or(default, Value::as_u64)
        .ok_or_else(|| invalid(format!("invalid {field}")))
}

fn enabled(v: &Value, field: &str) -> bool {
    v[field] == true
}

fn header(socket: &mut UnixStream, value: Value) -> io::Result<()> {
    let mut bytes = serde_json::to_vec(&value)?;
    bytes.push(b'\n');
    if bytes.len() > HEADER_LIMIT {
        return Err(invalid("oversized message header"));
    }
    socket.write_all(&bytes)
}

fn frame(socket: &mut UnixStream, bytes: &[u8]) -> io::Result<()> {
    socket.write_all(&(bytes.len() as u32).to_be_bytes())?;
    socket.write_all(bytes)
}

fn send_body(
    socket: &mut UnixStream,
    mut value: Value,
    mut source: impl Read,
    mut length: u64,
) -> io::Result<()> {
    value["body_length"] = json!(length);
    header(socket, value)?;
    let mut buffer = [0; FRAME_SIZE];
    let sent = (|| {
        while length > 0 {
            let size = source.read(&mut buffer[..length.min(FRAME_SIZE as u64) as usize])?;
            if size == 0 {
                return Err(io::Error::from(io::ErrorKind::UnexpectedEof));
            }
            frame(socket, &buffer[..size])?;
            length -= size as u64;
        }
        frame(socket, &[])
    })();
    if sent.is_err() {
        let _ = socket.shutdown(std::net::Shutdown::Write);
    }
    sent
}

fn exact(reader: &mut impl Read, bytes: &mut [u8]) -> io::Result<()> {
    reader.read_exact(bytes).map_err(|e| {
        if e.kind() == io::ErrorKind::UnexpectedEof {
            invalid("incomplete body frame")
        } else {
            e
        }
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ExecSpec {
    Argv {
        program: String,
        args: Vec<String>,
    },
    Shell {
        script: String,
    },
}

impl ExecSpec {
    fn parse(request: &Value) -> io::Result<Self> {
        let has_argv = request.get("argv").is_some_and(|v| !v.is_null());
        let has_command = request.get("command").is_some_and(|v| !v.is_null());
        match (has_argv, has_command) {
            (true, true) => Err(invalid("exec request cannot specify both argv and command")),
            (false, false) => Err(invalid("exec request requires argv or command")),
            (true, false) => {
                let items = request["argv"]
                    .as_array()
                    .ok_or_else(|| invalid("invalid argv"))?;
                if items.is_empty() {
                    return Err(invalid("exec argv cannot be empty"));
                }
                let mut argv = Vec::with_capacity(items.len());
                for item in items {
                    let s = item.as_str().ok_or_else(|| invalid("invalid argv entry"))?;
                    if s.contains('\0') {
                        return Err(invalid("exec argv cannot contain NUL byte"));
                    }
                    argv.push(s.to_owned());
                }
                if argv[0].is_empty() {
                    return Err(invalid("exec argv program cannot be empty"));
                }
                let program = argv.remove(0);
                Ok(Self::Argv { program, args: argv })
            }
            (false, true) => {
                let script = string(request, "command")?;
                if script.contains('\0') {
                    return Err(invalid("exec command cannot contain NUL byte"));
                }
                Ok(Self::Shell {
                    script: script.to_owned(),
                })
            }
        }
    }
}

impl Holder {
    fn request(&self, socket: &mut UnixStream) -> io::Result<()> {
        socket.set_read_timeout(Some(Duration::from_secs(30)))?;
        socket.set_write_timeout(Some(Duration::from_secs(30)))?;
        let mut reader = BufReader::new(&mut *socket);
        let mut bytes = Vec::new();
        (&mut reader)
            .take((HEADER_LIMIT + 1) as u64)
            .read_until(b'\n', &mut bytes)?;
        if bytes.len() > HEADER_LIMIT || !bytes.ends_with(b"\n") {
            return Err(invalid("oversized or incomplete message header"));
        }
        let request: Value = serde_json::from_slice(&bytes).map_err(|e| invalid(e.to_string()))?;
        if !request.is_object()
            || ["framed", "bytes", "input"]
                .iter()
                .any(|key| request.get(key).is_some())
        {
            return Err(invalid("invalid request header"));
        }
        let op = string(&request, "op")?;
        let mut spool = None;
        let length = request
            .get("body_length")
            .map(|_| number(&request, "body_length", None))
            .transpose()?;
        if let Some(mut remaining) = length {
            if !matches!(op, "exec" | "write_file" | "replace_text" | "move_file") {
                return Err(invalid("unexpected operation body"));
            }
            let mut file = tempfile::tempfile_in(&self.spool_directory)?;
            let mut buffer = [0; FRAME_SIZE];
            loop {
                let mut size = [0; 4];
                exact(&mut reader, &mut size)?;
                let size = u32::from_be_bytes(size) as usize;
                if size == 0 {
                    if remaining != 0 {
                        return Err(invalid("incomplete declared body"));
                    }
                    break;
                }
                if size > FRAME_SIZE || size as u64 > remaining {
                    return Err(invalid("invalid body frame length"));
                }
                exact(&mut reader, &mut buffer[..size])?;
                file.write_all(&buffer[..size])?;
                remaining -= size as u64;
            }
            file.rewind()?;
            spool = Some(file);
        }
        let policy = self.policy.lock().unwrap().clone();
        let rules = policy.as_ref().map(|(policy, epoch)| (policy.as_ref(), *epoch));
        match op {
            "bind_fs_policy" => {
                let rules: CompiledPolicy = serde_json::from_value(request["policy"].clone())?;
                let epoch = number(&request, "epoch", None)?;
                *self.policy.lock().unwrap() = Some((Arc::new(rules), epoch));
                header(socket, json!({"exit_code":0}))
            }
            "exec" => self.exec(socket, &request, spool),
            "drain" => self.drain(socket, enabled(&request, "cancel")),
            "read_file" | "list_directory" => {
                let path = Path::new(request["bound_cwd"].as_str().unwrap_or("/"))
                    .join(string(&request, "path")?);
                let record_reads = request["_record_reads"] == true;
                if op == "read_file" {
                    self.read_file(socket, &request, &path, record_reads)
                } else {
                    self.list(socket, &path, record_reads)
                }
            }
            "resolve_path" | "stat_path" | "write_file" | "replace_text" | "delete_file"
            | "move_file" => {
                let body = spool
                    .zip(length)
                    .map(|(file, length)| Body::file(file, 0, length));
                environment::file_operation_with_policy(op, &request, body.as_ref(), rules)?.write(socket)
            }
            _ => Err(io::Error::other("unknown holder operation")),
        }
    }

    fn list(&self, socket: &mut UnixStream, path: &Path, record_reads: bool) -> io::Result<()> {
        let mut entries = Vec::new();
        for entry in fs::read_dir(path)? {
            let entry = entry?;
            let ty = entry.file_type()?;
            let kind = if ty.is_symlink() {
                "symlink"
            } else if ty.is_dir() {
                "directory"
            } else if ty.is_file() {
                "file"
            } else {
                "other"
            };
            entries.push((entry.file_name(), kind));
        }
        entries.sort_unstable();
        let entries: Vec<_> = entries
            .into_iter()
            .map(|(name, kind)| json!({"name":name.to_string_lossy(),"type":kind}))
            .collect();
        let mut output = tempfile::tempfile_in(&self.spool_directory)?;
        serde_json::to_writer(&mut output, &json!({"entries":entries}))?;
        let size = output.stream_position()?;
        output.rewind()?;
        send_body(
            socket,
            with_action_read(json!({"value":{},"body_kind":"json_value"}), record_reads, path, true),
            output,
            size,
        )
    }

    fn read_file(
        &self,
        socket: &mut UnixStream,
        request: &Value,
        path: &Path,
        record_reads: bool,
    ) -> io::Result<()> {
        if request.get("line_range").is_some() && request.get("byte_range").is_some() {
            return Err(invalid("byte_range and line_range are mutually exclusive"));
        }
        if enabled(request, "regular_only") && !fs::metadata(path)?.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::IsADirectory,
                "expected a regular file",
            ));
        }
        let mut source = BufReader::new(File::open(path)?);
        let prefix = source.fill_buf()?;
        if enabled(request, "binary_fallback")
            && (prefix.starts_with(b"\x89PNG")
                || prefix.starts_with(b"\xff\xd8\xff")
                || prefix.starts_with(b"GIF8")
                || prefix.starts_with(b"BM")
                || (prefix.starts_with(b"RIFF") && prefix.get(8..12) == Some(b"WEBP")))
        {
            let size = source.get_ref().metadata()?.len();
            return send_body(
                socket,
                with_action_read(
                    json!({"value":{"representation":"binary"},"body_kind":"file_bytes"}),
                    record_reads,
                    path,
                    false,
                ),
                source,
                size,
            );
        }
        if let Some(bounds) = request.get("line_range") {
            let offset = number(bounds, "offset", None)?;
            let limit = number(bounds, "limit", None)?;
            if offset == 0 {
                return Err(invalid("invalid line range"));
            }
            let max_bytes =
                number(request, "max_bytes", Some(MAX_LINE_BYTES))?.min(MAX_LINE_BYTES) as usize;
            let (mut line, mut selected, mut completed) = (1, 0, 0);
            let (mut eof, mut truncated) = (false, false);
            let (mut chunk, mut content) = (Vec::new(), Vec::new());
            while line < offset || selected < limit {
                chunk.clear();
                (&mut source)
                    .take(FRAME_SIZE as u64)
                    .read_until(b'\n', &mut chunk)?;
                if chunk.is_empty() {
                    if line < offset {
                        return Err(invalid("Offset is beyond end of file"));
                    }
                    eof = true;
                    selected += 1;
                    break;
                }
                if line >= offset {
                    if content.len() + chunk.len() > max_bytes {
                        content.truncate(completed);
                        truncated = true;
                        break;
                    }
                    content.extend_from_slice(&chunk);
                }
                if chunk.ends_with(b"\n") {
                    if line >= offset {
                        selected += 1;
                        completed = content.len();
                    }
                    line += 1;
                }
            }
            if !eof && content.ends_with(b"\n") {
                content.pop();
            }
            std::str::from_utf8(&content).map_err(|e| invalid(e.to_string()))?;
            return send_body(
                socket,
                with_action_read(range(offset, selected, !eof, truncated), record_reads, path, false),
                content.as_slice(),
                content.len() as u64,
            );
        }
        let bounds = &request["byte_range"];
        let offset = number(bounds, "offset", Some(0))?;
        let limit = bounds
            .get("limit")
            .filter(|v| !v.is_null())
            .map(|_| number(bounds, "limit", None))
            .transpose()?;
        if offset != 0 {
            source.seek(SeekFrom::Start(offset))?;
        }
        let size = source.get_ref().metadata()?.len();
        if size == 0 && limit.is_some_and(|n| n != 0) {
            let mut output = tempfile::tempfile_in(&self.spool_directory)?;
            let size = io::copy(&mut source.take(limit.unwrap()), &mut output)?;
            output.rewind()?;
            return send_body(
                socket,
                with_action_read(range(offset, size, false, false), record_reads, path, false),
                output,
                size,
            );
        }
        let available = size.saturating_sub(offset);
        let size = limit.unwrap_or(available).min(available);
        send_body(
            socket,
            with_action_read(range(offset, size, size < available, false), record_reads, path, false),
            source,
            size,
        )
    }

    fn drain(&self, socket: &mut UnixStream, cancel: bool) -> io::Result<()> {
        loop {
            let writers = self.writers.lock().unwrap();
            loop {
                let children = owned_writers();
                if children.is_empty() {
                    if writers.spawning == 0 {
                        return header(socket, json!({"exit_code":0}));
                    }
                    break;
                }
                if !cancel {
                    break;
                }
                for pid in children {
                    unsafe {
                        libc::kill(pid, libc::SIGKILL);
                    }
                }
                thread::sleep(POLL);
            }
            drop(writers);
            if client_closed(socket) {
                return Ok(());
            }
            thread::sleep(POLL);
        }
    }

    fn exec(
        &self,
        socket: &mut UnixStream,
        request: &Value,
        stdin: Option<File>,
    ) -> io::Result<()> {
        let spec = ExecSpec::parse(request)?;
        let stdin = stdin.map(|file| File::open(format!("/proc/self/fd/{}", file.as_raw_fd()))).transpose()?;
        let mut spools = [tempfile::tempfile_in(&self.spool_directory)?, tempfile::tempfile_in(&self.spool_directory)?];
        let mut command = match &spec {
            ExecSpec::Argv { program, args } => {
                let mut cmd = Command::new(program);
                cmd.args(args);
                cmd
            }
            ExecSpec::Shell { script } => {
                let mut cmd = Command::new("/bin/bash");
                cmd.args(["--noprofile", "--norc"])
                    .env_remove("BASH_ENV")
                    .arg("-c")
                    .arg(script);
                cmd
            }
        };
        command
            .current_dir(
                Path::new(request["bound_cwd"].as_str().unwrap_or("/"))
                    .join(request["cwd"].as_str().unwrap_or(".")),
            )
            .stdin(stdin.map_or_else(Stdio::null, Stdio::from))
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(env) = request.get("env").filter(|v| !v.is_null()) {
            for (key, value) in env
                .as_object()
                .ok_or_else(|| invalid("invalid command environment"))?
            {
                if value.is_null() {
                    command.env_remove(key);
                } else {
                    command.env(
                        key,
                        value
                            .as_str()
                            .ok_or_else(|| invalid("invalid environment value"))?,
                    );
                }
            }
        }
        let admission = if enabled(request, "_command_admission") {
            socket.write_all(&[1])?;
            Some(ascout::runtime::holder_control::receive(socket)?.ok_or_else(|| invalid("missing command admission channel"))?)
        } else { None };
        let admission_fd = admission.as_ref().map(AsRawFd::as_raw_fd);
        let restrict_io_uring = enabled(request, "_fs_intercept");
        let fork_trigger = request["_fork_trigger"].as_u64().and_then(|offset| usize::try_from(offset).ok());
        let expect_listener = fork_trigger.is_some();
        let observation = match &spec {
            ExecSpec::Shell { script } => BashObservation::attach(&mut command, script, fork_trigger),
            ExecSpec::Argv { .. } => None,
        };
        let marker = observation.as_ref().and_then(BashObservation::exec_marker);
        unsafe {
            command.pre_exec(move || {
                if libc::setsid() < 0 {
                    return Err(io::Error::last_os_error());
                }
                if restrict_io_uring {
                    deny_io_uring()?;
                }
                if let Some(fd) = admission_fd {
                    ascout::runtime::process::handshake::await_admission(
                        fd,
                        expect_listener,
                        marker,
                    )?;
                }
                Ok(())
            });
        }
        self.writers.lock().unwrap().spawning += 1;
        let spawned = command.spawn();
        drop(admission);
        let mut writers = self.writers.lock().unwrap();
        writers.spawning -= 1;
        let mut child = spawned?;
        let pid = child.id() as i32;
        writers.pids.insert(pid);
        drop(writers);
        let output = child.stdout.take().unwrap();
        let errors = child.stderr.take().unwrap();
        let pipes = [output.as_raw_fd(), errors.as_raw_fd()];
        let timeout = request["timeout"]
            .as_f64()
            .and_then(|seconds| Duration::try_from_secs_f64(seconds).ok())
            .filter(|time| !time.is_zero());
        let started = Instant::now();
        // Bound a blocked peer's send so the process and its pipes are always reaped.
        let mut reservation = OutputReservation { used: &self.output_used, bytes: 0 };
        let collected = collect_output(socket, pipes, &mut spools, &mut reservation, || child.try_wait(), started, timeout);
        if collected.is_err() {
            unsafe {
                libc::kill(-pid, libc::SIGKILL);
            }
        }
        let status = child.wait();
        self.writers.lock().unwrap().pids.remove(&pid);
        // Keep reading after foreground exit so detached writers do not get SIGPIPE.
        if let Ok((open, _)) = collected.as_ref() {
            if open[0] {
                thread::spawn(move || {
                    let _ = io::copy(&mut { output }, &mut io::sink());
                });
            }
            if open[1] {
                thread::spawn(move || {
                    let _ = io::copy(&mut { errors }, &mut io::sink());
                });
            }
        }
        let (_, truncated) = collected?;
        let status = status?;
        let mut buffer = [0; FRAME_SIZE];
        for (spool, stream) in spools.iter_mut().zip(["stdout", "stderr"]) {
            spool.rewind()?;
            loop {
                let size = spool.read(&mut buffer)?;
                if size == 0 { break; }
                stream_event(socket, stream, &buffer[..size], Instant::now() + Duration::from_secs(30))?;
            }
        }
        let mut event =
            json!({"exit_code":status.code().unwrap_or_else(|| -status.signal().unwrap_or(1))});
        if truncated {
            event["output_truncated"] = json!(true);
        }
        if let Some(observation) = observation {
            observation.add_to(&mut event);
        }
        header(socket, event)
    }
}

fn range(offset: u64, limit: u64, has_more: bool, truncated: bool) -> Value {
    json!({"value":{"actual_range":{"offset":offset,"limit":limit},"has_more":has_more,"truncated":truncated},"body_kind":"file_bytes"})
}

fn with_action_read(mut meta: Value, record_reads: bool, path: &Path, is_dir: bool) -> Value {
    if !record_reads {
        return meta;
    }
    let mut resolved = fs::canonicalize(path)
        .ok()
        .and_then(|p| p.into_os_string().into_string().ok());
    if let Some(dir) = &mut resolved
        && is_dir
        && dir != "/"
    {
        dir.push('/');
    }
    let truncated = resolved.is_none();
    meta["action_reads"] = json!({
        "paths": resolved.into_iter().collect::<Vec<_>>(),
        "truncated": truncated,
    });
    meta
}

fn read_proc_stat(pid: i32) -> Option<(i32, u8)> {
    let mut file = File::open(format!("/proc/{pid}/stat")).ok()?;
    let mut buf = [0u8; 512];
    let n = file.read(&mut buf).ok()?;
    let stat = &buf[..n];
    let close = stat.iter().rposition(|&b| b == b')')?;
    let mut fields = stat[close + 1..]
        .split(|b| b.is_ascii_whitespace())
        .filter(|v| !v.is_empty());
    let state = *fields.next()?.first()?;
    let ppid = std::str::from_utf8(fields.next()?).ok()?.parse().ok()?;
    Some((ppid, state))
}

fn cgroup_procs_path() -> Option<PathBuf> {
    let membership = fs::read_to_string("/proc/self/cgroup").ok()?;
    let relative = membership.lines().find_map(|line| line.strip_prefix("0::"))?;
    let trimmed = relative.trim_matches('/');
    if trimmed.is_empty() {
        return None;
    }
    let path = Path::new("/sys/fs/cgroup").join(trimmed).join("cgroup.procs");
    path.is_file().then_some(path)
}

fn processes() -> HashMap<i32, (i32, u8)> {
    if let Some(procs_path) = cgroup_procs_path()
        && let Ok(contents) = fs::read_to_string(procs_path)
    {
        return contents
            .split_ascii_whitespace()
            .filter_map(|tok| tok.parse::<i32>().ok())
            .filter_map(|pid| read_proc_stat(pid).map(|info| (pid, info)))
            .collect();
    }
    let Ok(entries) = fs::read_dir("/proc") else {
        return HashMap::new();
    };
    entries
        .flatten()
        .filter_map(|entry| {
            let pid: i32 = entry.file_name().to_str()?.parse().ok()?;
            read_proc_stat(pid).map(|info| (pid, info))
        })
        .collect()
}

fn owned_writers_from_map(me: i32, processes: &HashMap<i32, (i32, u8)>) -> Vec<i32> {
    // In the holder's PID namespace every other live process belongs to it. Do not
    // infer ancestry from a /proc scan that can race a child's reparenting to PID 1.
    if me == 1 {
        return processes
            .iter()
            .filter_map(|(&pid, &(_, state))| (pid != me && state != b'Z').then_some(pid))
            .collect();
    }
    let mut children: HashMap<i32, Vec<i32>> = HashMap::new();
    for (&pid, &(ppid, _)) in processes {
        children.entry(ppid).or_default().push(pid);
    }
    let mut visited = HashSet::from([me]);
    let mut queue = VecDeque::from([me]);
    let mut result = Vec::new();
    while let Some(parent) = queue.pop_front() {
        if let Some(kids) = children.get(&parent) {
            for &kid in kids {
                if visited.insert(kid) {
                    queue.push_back(kid);
                    if processes.get(&kid).is_some_and(|&(_, state)| state != b'Z') {
                        result.push(kid);
                    }
                }
            }
        }
    }
    result
}

fn owned_writers() -> Vec<i32> {
    let me = std::process::id() as i32;
    let processes = processes();
    owned_writers_from_map(me, &processes)
}

fn client_closed(socket: &UnixStream) -> bool {
    let mut byte = 0_u8;
    let result = unsafe {
        libc::recv(
            socket.as_raw_fd(),
            (&mut byte as *mut u8).cast(),
            1,
            libc::MSG_PEEK | libc::MSG_DONTWAIT,
        )
    };
    result == 0
        || (result < 0
            && !matches!(
                io::Error::last_os_error().kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
            ))
}

fn stream_event(
    socket: &UnixStream,
    stream: &str,
    bytes: &[u8],
    deadline: Instant,
) -> io::Result<()> {
    let mut event = serde_json::to_vec(&json!({"stream":stream,"body_length":bytes.len()}))?;
    event.push(b'\n');
    event.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
    event.extend_from_slice(bytes);
    event.extend_from_slice(&[0; 4]);
    let mut sent = 0;
    let result = (|| {
        while sent < event.len() {
            let size = unsafe {
                libc::send(
                    socket.as_raw_fd(),
                    event[sent..].as_ptr().cast(),
                    event.len() - sent,
                    libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL,
                )
            };
            if size > 0 {
                sent += size as usize;
                continue;
            }
            let error = io::Error::last_os_error();
            match error.kind() {
                io::ErrorKind::Interrupted => continue,
                io::ErrorKind::WouldBlock => (),
                _ => return Err(error),
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "Tool timed out while streaming output",
                ));
            }
            let mut fd = libc::pollfd {
                fd: socket.as_raw_fd(),
                events: libc::POLLOUT,
                revents: 0,
            };
            if unsafe { libc::poll(&mut fd, 1, remaining.as_millis().max(1) as i32) } < 0 {
                let failure = io::Error::last_os_error();
                if failure.kind() != io::ErrorKind::Interrupted {
                    return Err(failure);
                }
            }
        }
        Ok(())
    })();
    if result.is_err() && sent != 0 {
        let _ = socket.shutdown(std::net::Shutdown::Write);
    }
    result
}

// Install before admission: commands must not move file operations to io-wq.
fn deny_io_uring() -> io::Result<()> {
    let ret = (libc::BPF_RET | libc::BPF_K) as u16;
    let deny = libc::sock_filter { code: ret, jt: 0, jf: 0, k: libc::SECCOMP_RET_ERRNO | libc::ENOSYS as u32 };
    let mut filter = [
        libc::sock_filter { code: (libc::BPF_LD | libc::BPF_W | libc::BPF_ABS) as u16, jt: 0, jf: 0, k: 0 },
        libc::sock_filter { code: (libc::BPF_ALU | libc::BPF_AND | libc::BPF_K) as u16, jt: 0, jf: 0, k: !0x4000_0000 },
        libc::sock_filter { code: (libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K) as u16, jt: 0, jf: 1, k: libc::SYS_io_uring_setup as u32 },
        deny,
        libc::sock_filter { code: ret, jt: 0, jf: 0, k: libc::SECCOMP_RET_ALLOW },
    ];
    let program = libc::sock_fprog { len: filter.len() as u16, filter: filter.as_mut_ptr() };
    if unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) } != 0
        || unsafe { libc::prctl(libc::PR_SET_SECCOMP, libc::SECCOMP_MODE_FILTER, &program) } != 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn collect_output(
    socket: &UnixStream,
    pipes: [RawFd; 2],
    spools: &mut [File; 2],
    reservation: &mut OutputReservation<'_>,
    mut status: impl FnMut() -> io::Result<Option<std::process::ExitStatus>>,
    started: Instant,
    timeout: Option<Duration>,
) -> io::Result<([bool; 2], bool)> {
    let mut fds = pipes.map(|fd| libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    });
    let mut foreground_at = None;
    let mut remaining = OUTPUT_LIMIT;
    let mut truncated = false;
    let mut buffer = [0_u8; FRAME_SIZE];
    loop {
        if foreground_at.is_none() && status()?.is_some() {
            foreground_at = Some(Instant::now());
        }
        if client_closed(socket) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "Tool cancelled"));
        }
        if foreground_at.is_none() && timeout.is_some_and(|t| started.elapsed() >= t) {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "Tool timed out"));
        }
        if foreground_at.is_some() && fds.iter().all(|fd| fd.fd < 0) {
            break;
        }
        let ready = unsafe { libc::poll(fds.as_mut_ptr(), 2, POLL.as_millis() as i32) };
        if ready < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
        if foreground_at.is_some() && ready == 0 {
            break;
        }
        for (fd, spool) in fds.iter_mut().zip(spools.iter_mut()) {
            if fd.revents == 0 {
                continue;
            }
            let size = unsafe { libc::read(fd.fd, buffer.as_mut_ptr().cast(), buffer.len()) };
            if size == 0 {
                fd.fd = -1;
                continue;
            }
            if size < 0 {
                let error = io::Error::last_os_error();
                if error.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(error);
            }
            let keep = remaining.min(size as usize);
            reservation.grow(keep)?;
            spool.write_all(&buffer[..keep])?;
            remaining -= keep;
            truncated |= keep != size as usize;
        }
        if foreground_at.is_some_and(|at| at.elapsed() >= FLUSH) {
            break;
        }
    }
    Ok((fds.map(|fd| fd.fd >= 0), truncated))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exec_spec_parses_argv_and_shell_and_rejects_invalid() {
        assert_eq!(
            ExecSpec::parse(&json!({"argv": ["/usr/bin/env", "FOO=1", "pytest"]})).unwrap(),
            ExecSpec::Argv {
                program: "/usr/bin/env".into(),
                args: vec!["FOO=1".into(), "pytest".into()],
            }
        );
        assert_eq!(
            ExecSpec::parse(&json!({"command": "echo hi"})).unwrap(),
            ExecSpec::Shell { script: "echo hi".into() }
        );
        assert!(ExecSpec::parse(&json!({"argv": ["echo"], "command": "echo"})).is_err());
        assert!(ExecSpec::parse(&json!({})).is_err());
        assert!(ExecSpec::parse(&json!({"argv": []})).is_err());
        assert!(ExecSpec::parse(&json!({"argv": [""]})).is_err());
        assert!(ExecSpec::parse(&json!({"argv": ["echo", "a\0b"]})).is_err());
        assert!(ExecSpec::parse(&json!({"command": "echo a\0b"})).is_err());
    }

    #[test]
    fn owned_writers_from_map_collects_descendants_and_excludes_zombies() {
        let mut procs = HashMap::new();
        procs.insert(10, (1, b'S'));
        procs.insert(20, (10, b'S'));
        procs.insert(21, (10, b'Z'));
        procs.insert(30, (20, b'R'));
        procs.insert(99, (1, b'S'));

        let mut writers = owned_writers_from_map(10, &procs);
        writers.sort_unstable();
        assert_eq!(writers, vec![20, 30]);
    }

    #[test]
    #[ignore]
    fn bench_owned_writers_tree_traversal() {
        let mut procs = HashMap::new();
        // 5000 unrelated host processes + a 40-deep descendant chain under me=100.
        for pid in 1000..6000 {
            procs.insert(pid, (1, b'S'));
        }
        procs.insert(100, (1, b'S'));
        let mut parent = 100;
        for pid in 101..141 {
            procs.insert(pid, (parent, b'S'));
            parent = pid;
        }

        // Legacy O(depth * N) scan
        let t0 = std::time::Instant::now();
        let mut legacy_sum = 0usize;
        for _ in 0..100 {
            let mut owned = HashSet::from([100]);
            loop {
                let found: Vec<_> = procs
                    .iter()
                    .filter(|(pid, (ppid, _))| owned.contains(ppid) && !owned.contains(pid))
                    .map(|(&pid, _)| pid)
                    .collect();
                if found.is_empty() {
                    break;
                }
                owned.extend(found);
            }
            legacy_sum += owned.len();
        }
        let legacy_us = t0.elapsed().as_micros();

        // New O(N) adjacency-list BFS
        let t1 = std::time::Instant::now();
        let mut fast_sum = 0usize;
        for _ in 0..100 {
            fast_sum += owned_writers_from_map(100, &procs).len() + 1;
        }
        let fast_us = t1.elapsed().as_micros();
        assert_eq!(legacy_sum, fast_sum);
        println!(
            "owned_writers_from_map legacy={} us, fast={} us, speedup={:.1}x",
            legacy_us,
            fast_us,
            legacy_us as f64 / fast_us.max(1) as f64
        );
    }
}
