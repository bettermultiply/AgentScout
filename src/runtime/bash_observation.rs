use serde_json::{Value, json};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::process::CommandExt;
use std::process::Command;

mod trigger;

const LIMIT: usize = 64;
// Keep worst-case JSON escaping below the one-MiB execution header limit.
const MAX_BYTES: u64 = 128 * 1024;

pub struct BashObservation {
    records: File,
    trigger_host: Option<File>,
}

impl BashObservation {
    pub fn attach(command: &mut Command, source: &str, fork: Option<usize>) -> Option<Self> {
        if fork.is_none() && !source.contains([';', '|', '\n']) && !source.contains("&&") {
            return None;
        }
        // Bash expands a caller's BASH_ENV itself. Preserve that startup path.
        let startup = command.get_envs().find(|(key, _)| *key == "BASH_ENV");
        if startup.map_or_else(
            || std::env::var_os("BASH_ENV").is_some(),
            |(_, value)| value.is_some(),
        ) {
            return None;
        }
        // Imported functions can override even the builtins used by the trap.
        // Shell option overrides can also change parsing or tracing at startup.
        let unsuitable = |key: &std::ffi::OsStr| {
            key.as_encoded_bytes().starts_with(b"BASH_FUNC_")
                || matches!(
                    key.to_str(),
                    Some("BASHOPTS" | "SHELLOPTS" | "POSIXLY_CORRECT")
                )
        };
        if fork.is_some()
            && (command
                .get_envs()
                .any(|(key, value)| value.is_some() && unsuitable(key))
                || std::env::vars_os().any(|(key, _)| unsuitable(&key)))
        {
            return None;
        }
        let trap = fork.and_then(|offset| trigger::trap(source, offset));
        Self::install(command, trap).ok()
    }

    pub fn take_trigger_host(&mut self) -> Option<File> {
        self.trigger_host.take()
    }

    fn install(command: &mut Command, trap: Option<(usize, String)>) -> io::Result<Self> {
        let mut script = memfd()?;
        let (trigger_host, trigger_bash, mark) = if let Some((line, target)) = trap {
            let mut pair = [0; 2];
            if unsafe {
                libc::socketpair(
                    libc::AF_UNIX,
                    libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC,
                    0,
                    pair.as_mut_ptr(),
                )
            } < 0
            {
                return Err(io::Error::last_os_error());
            }
            let [host, bash] = pair.map(|fd| unsafe { File::from_raw_fd(fd) });
            let bash = high_fd(&bash)?;
            let mark = trigger::mark(line, &target, bash.as_raw_fd()).replace('\'', "'\\''");
            (Some(host), Some(bash), mark)
        } else {
            (None, None, String::new())
        };
        let records_writer = high_fd(&memfd()?)?;
        let records = records_writer.try_clone()?;
        let script_reader = high_fd(&File::open(format!(
            "/proc/self/fd/{}",
            script.as_raw_fd()
        ))?)?;
        let script_fd = script_reader.as_raw_fd();
        let records_fd = records_writer.as_raw_fd();
        // Bash emits one extra DEBUG event immediately before the EXIT trap's
        // printf. Keep one lookahead so that event cannot truncate a 64-command run.
        let cutoff = LIMIT + 2;
        let stop_recording = if trigger_host.is_some() {
            ""
        } else {
            "trap - DEBUG"
        };
        let reset_trigger = if trigger_host.is_some() {
            "builtin unset -v __ascout_triggered"
        } else {
            ""
        };
        write!(
            script,
            r#"declare -a __ascout_start=("$_")
unset BASH_ENV
exec {script_fd}<&-
declare -a __ascout_previous __ascout_count=(0)
{reset_trigger}
trap '{{ builtin printf "%s\0" X "$?" "$BASH_COMMAND" "$EPOCHREALTIME" "${{#PIPESTATUS[@]}}" "${{PIPESTATUS[@]}}" >&{records_fd} || :; }} 2>/dev/null' EXIT
trap '{{ __ascout_line=$LINENO __ascout_previous=("$_" "$?" "$BASH_COMMAND" "$EPOCHREALTIME" "${{#PIPESTATUS[@]}}" "${{PIPESTATUS[@]}}")
    {mark}
    if (( BASH_SUBSHELL == 0 )); then
        if (( ++__ascout_count == {cutoff} )); then
            builtin printf "%s\0" T "${{__ascout_previous[@]:1}}" >&{records_fd} || :
            {stop_recording}
        elif (( __ascout_count < {cutoff} )); then
            builtin printf "%s\0" D "${{__ascout_previous[@]:1}}" >&{records_fd} || :
        fi
        if (( __ascout_count == 1 )); then
            __ascout_previous[0]=$__ascout_start
            unset __ascout_start
        fi
    fi
    : "${{__ascout_previous[0]}}"
}} 2>/dev/null' DEBUG
"#,
        )?;
        command.env("BASH_ENV", format!("/proc/self/fd/{script_fd}"));
        // Keep the descriptors owned until spawn, and make them inheritable
        // only in this child. Other threads can spawn without leaking them.
        unsafe {
            command.pre_exec(move || {
                for file in [&script_reader, &records_writer]
                    .into_iter()
                    .chain(&trigger_bash)
                {
                    if libc::fcntl(file.as_raw_fd(), libc::F_SETFD, 0) < 0 {
                        return Err(io::Error::last_os_error());
                    }
                }
                Ok(())
            });
        }
        Ok(Self {
            records,
            trigger_host,
        })
    }

    pub fn add_to(mut self, event: &mut Value) {
        let mut bytes = Vec::new();
        let result = self
            .records
            .seek(SeekFrom::Start(0))
            .and_then(|_| self.records.take(MAX_BYTES + 1).read_to_end(&mut bytes));
        let parsed = if result.is_ok() && bytes.len() as u64 <= MAX_BYTES {
            parse(&bytes, event["exit_code"].as_i64())
        } else {
            None
        };
        let (records, truncated) = parsed.unwrap_or_else(|| (Vec::new(), true));
        if !records.is_empty() {
            event["subcommands"] = json!(records);
        }
        if truncated {
            event["subcommands_truncated"] = json!(true);
        }
    }
}

fn memfd() -> io::Result<File> {
    let fd = unsafe { libc::memfd_create(c"ascout-bash".as_ptr(), libc::MFD_CLOEXEC) };
    file_from_fd(fd)
}

fn high_fd(file: &File) -> io::Result<File> {
    file_from_fd(unsafe { libc::fcntl(file.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 64) })
}

fn file_from_fd(fd: i32) -> io::Result<File> {
    if fd < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(unsafe { File::from_raw_fd(fd) })
    }
}

struct Snapshot<'a> {
    command: &'a str,
    exit_code: i32,
    timestamp_ms: Option<u64>,
    pipestatus: Vec<i32>,
}

impl Snapshot<'_> {
    fn same_event(&self, other: &Self) -> bool {
        self.command == other.command
            && self.exit_code == other.exit_code
            && self.pipestatus == other.pipestatus
    }
}

fn parse_epoch_ms(raw: &str) -> Option<u64> {
    let (secs, frac) = raw.split_once(['.', ','])?;
    let secs: u64 = secs.parse().ok()?;
    let mut ms: u64 = 0;
    let mut digits = 0u32;
    for byte in frac.bytes().take(3) {
        if !byte.is_ascii_digit() {
            return None;
        }
        ms = ms * 10 + u64::from(byte - b'0');
        digits += 1;
    }
    while digits < 3 {
        ms *= 10;
        digits += 1;
    }
    secs.checked_mul(1000)?.checked_add(ms)
}

fn parse(bytes: &[u8], terminal_code: Option<i64>) -> Option<(Vec<Value>, bool)> {
    let text = std::str::from_utf8(bytes.strip_suffix(b"\0")?).ok()?;
    let mut fields = text.split('\0');
    let mut snapshots = Vec::new();
    let mut final_snapshot = None;
    let mut truncated = false;
    while let Some(kind) = fields.next() {
        let exit_code = fields.next()?.parse().ok()?;
        let command = fields.next()?;
        let timestamp_ms = parse_epoch_ms(fields.next()?);
        let count: usize = fields.next()?.parse().ok()?;
        let pipestatus = fields
            .by_ref()
            .take(count)
            .map(str::parse)
            .collect::<Result<Vec<_>, _>>()
            .ok()?;
        if pipestatus.len() != count {
            return None;
        }
        let snapshot = Snapshot {
            command,
            exit_code,
            timestamp_ms,
            pipestatus,
        };
        match kind {
            "D" => snapshots.push(snapshot),
            "T" => {
                truncated = true;
                final_snapshot = Some(snapshot);
            }
            "X" if !truncated => {
                if snapshots
                    .last()
                    .is_none_or(|last| !last.same_event(&snapshot))
                    || terminal_code != Some(i64::from(snapshot.exit_code))
                {
                    return None;
                }
                snapshots.pop();
                final_snapshot = Some(snapshot);
            }
            "X" => (),
            _ => return None,
        }
    }
    let mut completed = final_snapshot?;
    if !truncated
        && snapshots.last().is_some_and(|last| {
            last.command.split_whitespace().next() == Some("exit")
                && completed.pipestatus == last.pipestatus
        })
    {
        completed.pipestatus = vec![completed.exit_code];
    }
    let mut records = Vec::new();
    // A multi-stage foreground pipeline emits one DEBUG callback per stage,
    // all with the state preceding the pipeline. The next snapshot has the
    // pipeline's completed statuses. Walk backwards to pair them.
    while let Some(last) = snapshots.pop() {
        let width = completed.pipestatus.len().max(1);
        let mut pipeline_commands = vec![last.command];
        let mut first = last;
        for _ in 1..width {
            let stage = snapshots.pop()?;
            if stage.exit_code != first.exit_code || stage.pipestatus != first.pipestatus {
                return None;
            }
            pipeline_commands.push(stage.command);
            first = stage;
        }
        let mut record = json!({
            "command": first.command,
            "exit_code": completed.exit_code,
            "pipestatus": completed.pipestatus,
        });
        if width > 1 {
            pipeline_commands.reverse();
            record["pipeline_commands"] = json!(pipeline_commands);
        }
        if let (Some(start), Some(end)) = (first.timestamp_ms, completed.timestamp_ms) {
            record["duration_ms"] = json!(end.saturating_sub(start));
        }
        records.push(record);
        completed = first;
    }
    records.reverse();
    records.truncate(LIMIT);
    Some((records, truncated))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::{
        backend::CancelHandle,
        holder_control,
        process::{fork_trigger::Listener, handshake},
    };
    use std::os::unix::{fs::PermissionsExt, net::UnixStream};
    use std::process::{Child, ExitStatus, Stdio};
    use std::time::{Duration, Instant};

    struct Bash(Child);

    impl Bash {
        fn wait(&mut self) -> ExitStatus {
            let deadline = Instant::now() + Duration::from_secs(3);
            loop {
                if let Some(status) = self.0.try_wait().unwrap() {
                    return status;
                }
                assert!(Instant::now() < deadline, "Bash did not resume");
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }

    impl Drop for Bash {
        fn drop(&mut self) {
            // Clean up the background jobs as well, including on test failure.
            unsafe { libc::kill(-(self.0.id() as i32), libc::SIGKILL) };
            let _ = self.0.wait();
        }
    }

    fn run(prefix: &str, target: &str, expected: bool) {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path();
        let pytest = work.join("pytest");
        std::fs::write(&pytest, "#!/bin/sh\ncat ready >after\n").unwrap();
        std::fs::set_permissions(pytest, std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = std::env::join_paths([
            work,
            std::path::Path::new("/usr/bin"),
            std::path::Path::new("/bin"),
        ])
        .unwrap();
        let source = format!("{prefix}{target}");
        let mut command = Command::new("/bin/bash");
        command
            .env_clear()
            .env_remove("BASH_ENV")
            .env("PATH", path)
            .args(["--noprofile", "--norc", "-c", &source])
            .current_dir(work)
            .process_group(0)
            .stdout(Stdio::null());
        let mut observation =
            BashObservation::attach(&mut command, &source, Some(prefix.len())).unwrap();
        let host = observation
            .take_trigger_host()
            .expect("trigger should be armed");
        let (adapter, holder) = UnixStream::pair().unwrap();
        let cancel = CancelHandle::default();
        let mut count = 0;
        let status = std::thread::scope(|scope| {
            let spawning = scope.spawn(move || {
                (&holder).write_all(&[1]).unwrap();
                let admission = holder_control::receive(&holder).unwrap().unwrap();
                unsafe {
                    command.pre_exec(move || {
                        handshake::await_admission(admission.as_raw_fd(), Some(host.as_raw_fd()))
                    });
                }
                Bash(command.spawn().unwrap())
            });
            let (endpoint, gate) = handshake::admit(&adapter, None, &cancel, || Ok(())).unwrap();
            let endpoint = endpoint.unwrap();
            let duplicate = endpoint.try_clone().unwrap();
            let listener = Listener::spawn(scope, endpoint, gate.pid, &cancel, || {
                count += 1;
                assert!(prefix.is_empty() || work.join("before").exists());
                assert!(!work.join("after").exists());
                std::fs::write(work.join("ready"), "snapshot").unwrap();
            })
            .unwrap();
            gate.release().unwrap();
            let mut bash = spawning.join().unwrap();
            let status = bash.wait();
            // Do not kill the background holder of the Bash endpoint until
            // after the listener has stopped.
            listener.stop().unwrap();
            drop(duplicate);
            status
        });
        assert_eq!(count, usize::from(expected));
        if expected {
            assert!(status.success(), "{status}");
            assert_eq!(
                std::fs::read_to_string(work.join("after")).unwrap(),
                "snapshot"
            );
        } else {
            assert_eq!(status.code(), Some(1));
            assert!(!work.join("after").exists());
        }
    }

    #[test]
    fn bash_fires_before_a_standalone_command() {
        run("", "cat ready >after", true);
    }

    #[test]
    fn bash_fires_synchronously_once_before_pipeline() {
        run(
            "set -u; false || ( echo x | cat > before );\n",
            "TMPDIR=/dev/shm FOO='a b' cat 'ready' >after 2>&1 | tail -30",
            true,
        );
    }

    #[test]
    fn bash_fires_after_escaped_quotes_and_subshell_prefixes() {
        for prefix in [
            r#"touch before; echo "x\n" && "#,
            r#"touch before; echo "a\"b" && "#,
            "touch before; (cd /tmp && true) && ",
        ] {
            run(prefix, "pytest", true);
        }
    }

    #[test]
    fn bash_fires_after_quoted_heredoc_with_expanded_assignment() {
        run(
            "cat >before <<'PY'\nTMPDIR=\"$PWD\" cat ready >after\nPY\n",
            r#"TMPDIR="$PWD" cat ready >after"#,
            true,
        );
    }

    #[test]
    fn bash_ignores_packet_from_prefix_process_and_closes_fd_for_target() {
        let prefix = r#"bash -c 'for path in /proc/self/fd/*; do if [[ -S "$path" ]]; then fd=${path##*/}; printf 1 >&"$fd"; read -r -t 0.1 -u "$fd"; test "$?" -gt 128 && touch before && exit 0; exit 1; fi; done; exit 1' && "#;
        run(
            prefix,
            r#"bash -c 'for path in /proc/self/fd/*; do if [[ -S "$path" ]]; then exit 1; fi; done; cat ready >after'"#,
            true,
        );
    }

    #[test]
    fn bash_short_circuit_stops_listener_with_live_background_job() {
        run("sleep 60 & false && ", "touch after", false);
    }
}
