use serde_json::{Value, json};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::process::CommandExt;
use std::process::Command;

mod trigger;

const LIMIT: usize = 64;
// Keep worst-case JSON escaping below the one-MiB execution header limit.
const MAX_BYTES: u64 = 128 * 1024;

pub struct BashObservation {
    records: File,
    marker_fd: Option<RawFd>,
}

impl BashObservation {
    pub fn attach(command: &mut Command, source: &str, fork: Option<usize>) -> Option<Self> {
        if !source.contains([';', '|', '\n']) && !source.contains("&&") {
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
                || matches!(key.to_str(), Some("BASHOPTS" | "SHELLOPTS" | "POSIXLY_CORRECT"))
        };
        if fork.is_some()
            && (command.get_envs().any(|(key, value)| value.is_some() && unsuitable(key))
                || std::env::vars_os().any(|(key, _)| unsuitable(&key)))
        {
            return None;
        }
        let trap = fork.and_then(|offset| trigger::trap(source, offset));
        Self::install(command, trap, fork.is_some()).ok()
    }

    pub fn exec_marker(&self) -> Option<(RawFd, RawFd)> {
        self.marker_fd.map(|fd| (fd, self.records.as_raw_fd()))
    }

    fn install(
        command: &mut Command,
        trap: Option<(String, String)>,
        protect_records: bool,
    ) -> io::Result<Self> {
        let mut script = memfd()?;
        let armed = trap.is_some();
        let (setup, mark) = trap.unwrap_or_default();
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
        let protection = protect_records
            .then(|| trigger::protect_records(records_fd))
            .unwrap_or_default();
        let mark = mark
            .replace("\0script_fd", &script_fd.to_string())
            .replace("\0records_fd", &records_fd.to_string())
            .replace('\'', "'\\''");
        write!(
            script,
            r#"declare -a __ascout_start=("$_")
unset BASH_ENV
exec {script_fd}<&-
declare -a __ascout_previous __ascout_count=(0)
{protection}
{setup}
trap '{{ builtin printf "%s\0" X "$?" "$BASH_COMMAND" "$EPOCHREALTIME" "${{#PIPESTATUS[@]}}" "${{PIPESTATUS[@]}}" >&{records_fd} || :; }} 2>/dev/null' EXIT
trap '{{ __ascout_line=$LINENO __ascout_previous=("$_" "$?" "$BASH_COMMAND" "$EPOCHREALTIME" "${{#PIPESTATUS[@]}}" "${{PIPESTATUS[@]}}")
    {mark}
    if (( BASH_SUBSHELL == 0 )); then
        if (( ++__ascout_count == {cutoff} )); then
            builtin printf "%s\0" T "${{__ascout_previous[@]:1}}" >&{records_fd} || :
            trap - DEBUG
        else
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
        // Keep both descriptors owned until spawn, and make them inheritable
        // only in this child. Other threads can spawn without leaking them.
        unsafe {
            command.pre_exec(move || {
                for file in [&script_reader, &records_writer] {
                    if libc::fcntl(file.as_raw_fd(), libc::F_SETFD, 0) < 0 {
                        return Err(io::Error::last_os_error());
                    }
                }
                Ok(())
            });
        }
        Ok(Self { records, marker_fd: armed.then_some(script_fd) })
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

    #[test]
    fn parse_epoch_ms_handles_dot_comma_and_empty() {
        assert_eq!(parse_epoch_ms("1700000000.123456"), Some(1_700_000_000_123));
        assert_eq!(parse_epoch_ms("1700000000,04"), Some(1_700_000_000_040));
        assert_eq!(parse_epoch_ms(""), None);
    }

    #[test]
    fn parse_deduplicates_exit_across_timestamp_delta_and_omits_missing_epoch() {
        let raw = b"D\00\0echo hi\0100.100000\01\00\0D\00\0true\0100.250000\01\00\0D\00\0printf\0100.260000\01\00\0X\00\0printf\0100.262000\01\00\0";
        let (records, truncated) = parse(raw, Some(0)).expect("parsed");
        assert!(!truncated);
        assert_eq!(records.len(), 2);
        assert_eq!(records[0]["command"], "echo hi");
        assert_eq!(records[0]["duration_ms"], 150);
        assert_eq!(records[1]["command"], "true");
        assert_eq!(records[1]["duration_ms"], 12);

        let no_epoch = b"D\00\0echo hi\0\01\00\0D\00\0printf\0\01\00\0X\00\0printf\0\01\00\0";
        let (records, truncated) = parse(no_epoch, Some(0)).expect("parsed without epoch");
        assert!(!truncated);
        assert_eq!(records.len(), 1);
        assert!(records[0].get("duration_ms").is_none());
    }

    #[test]
    fn attach_observes_and_chained_commands_with_duration_ms() {
        let source = "sleep 0.05 && true";
        let mut command = Command::new("bash");
        command.env_remove("BASH_ENV").arg("-c").arg(source);
        let observation = BashObservation::attach(&mut command, source, None).expect("attached");
        let output = command.output().expect("bash ran");
        let mut event = json!({"exit_code": output.status.code().unwrap_or(-1)});
        observation.add_to(&mut event);
        let subcommands = event["subcommands"].as_array().expect("subcommands");
        assert_eq!(subcommands.len(), 2);
        assert_eq!(subcommands[0]["command"], "sleep 0.05");
        assert!(subcommands[0]["duration_ms"].as_u64().is_some_and(|ms| ms >= 30));
        assert_eq!(subcommands[1]["command"], "true");
        assert!(subcommands[1]["duration_ms"].as_u64().is_some());
    }
}
