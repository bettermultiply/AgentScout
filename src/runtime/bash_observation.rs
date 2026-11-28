use serde_json::{Value, json};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::process::CommandExt;
use std::process::Command;

const LIMIT: usize = 64;
// Keep worst-case JSON escaping below the one-MiB execution header limit.
const MAX_BYTES: u64 = 128 * 1024;

pub struct BashObservation(File);

impl BashObservation {
    pub fn attach(command: &mut Command, source: &str) -> Option<Self> {
        if !source.contains([';', '|', '\n']) {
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
        Self::install(command).ok()
    }

    fn install(command: &mut Command) -> io::Result<Self> {
        let mut script = memfd()?;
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
        write!(
            script,
            r#"declare -a __ascout_start=("$_")
unset BASH_ENV
exec {script_fd}<&-
declare -a __ascout_previous __ascout_count=(0)
trap '{{ builtin printf "%s\0" X "$?" "$BASH_COMMAND" "${{#PIPESTATUS[@]}}" "${{PIPESTATUS[@]}}" >&{records_fd} || :; }} 2>/dev/null' EXIT
trap '{{
    __ascout_previous=("$_" "$?" "$BASH_COMMAND" "${{#PIPESTATUS[@]}}" "${{PIPESTATUS[@]}}")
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
        Ok(Self(records))
    }

    pub fn add_to(mut self, event: &mut Value) {
        let mut bytes = Vec::new();
        let result = self
            .0
            .seek(SeekFrom::Start(0))
            .and_then(|_| self.0.take(MAX_BYTES + 1).read_to_end(&mut bytes));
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

#[derive(PartialEq)]
struct Snapshot<'a> {
    command: &'a str,
    exit_code: i32,
    pipestatus: Vec<i32>,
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
            pipestatus,
        };
        match kind {
            "D" => snapshots.push(snapshot),
            "T" => {
                truncated = true;
                final_snapshot = Some(snapshot);
            }
            "X" if !truncated => {
                if snapshots.last() != Some(&snapshot)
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
        let mut first = last;
        for _ in 1..width {
            let stage = snapshots.pop()?;
            if stage.exit_code != first.exit_code || stage.pipestatus != first.pipestatus {
                return None;
            }
            first = stage;
        }
        records.push(json!({"command": first.command, "exit_code": completed.exit_code, "pipestatus": completed.pipestatus}));
        completed = first;
    }
    records.reverse();
    records.truncate(LIMIT);
    Some((records, truncated))
}
