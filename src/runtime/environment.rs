use super::execution_wire::{Body, Message, invalid};
use serde::Deserialize;
use serde_json::{Value, json};
use std::io::BufRead;
use std::{
    collections::HashMap,
    io::{self, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock, Weak},
};

pub fn error_category(error: &io::Error) -> &'static str {
    match error.kind() {
        io::ErrorKind::InvalidInput | io::ErrorKind::InvalidData => "invalid_input",
        io::ErrorKind::NotFound => "not_found",
        io::ErrorKind::PermissionDenied => "permission_denied",
        io::ErrorKind::NotADirectory => "not_directory",
        io::ErrorKind::AlreadyExists => "already_exists",
        io::ErrorKind::IsADirectory => "not_regular_file",
        io::ErrorKind::TimedOut => "timed_out",
        _ => "io_error",
    }
}

const MAX_LINE_BYTES: u64 = 32 * 1024 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Replacement {
    old_length: u64,
    new_length: u64,
    #[serde(default, rename = "match")]
    mode: Match,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Match {
    #[default]
    ExactlyOne,
    All,
}

fn replacements(args: &Value, length: u64) -> io::Result<Vec<Replacement>> {
    let edits: Vec<Replacement> = serde_json::from_value(args["replacements"].clone())?;
    let total = edits.iter().try_fold(0_u64, |total, edit| {
        total
            .checked_add(edit.old_length)?
            .checked_add(edit.new_length)
    });
    if edits.is_empty() || edits.iter().any(|edit| edit.old_length == 0) || total != Some(length) {
        return Err(invalid("invalid replacement body lengths"));
    }
    Ok(edits)
}

pub fn validate_body(operation: &str, args: &Value, body_length: Option<u64>) -> io::Result<()> {
    if !args.is_object() || args.get("bytes").is_some() || args.get("input").is_some() {
        return Err(invalid(
            "expected operation metadata and a separate binary body",
        ));
    }
    match (operation, body_length) {
        ("write_file" | "replace_text" | "move_file", None) => {
            Err(invalid("operation requires a body"))
        }
        ("replace_text", Some(length)) => replacements(args, length).map(|_| ()),
        ("write_file" | "move_file" | "exec", _) | (_, None) => Ok(()),
        _ => Err(invalid("unexpected operation body")),
    }
}

fn canonical_target(path: &Path) -> io::Result<PathBuf> {
    match std::fs::canonicalize(path) {
        Ok(path) => return Ok(path),
        Err(error) if error.kind() == io::ErrorKind::NotFound => (),
        Err(error) => return Err(error),
    }
    // Resolve links in the existing prefix, including links to a missing file.
    let mut result = PathBuf::from("/");
    let mut remaining: std::collections::VecDeque<_> = path
        .components()
        .map(|component| component.as_os_str().to_owned())
        .collect();
    let mut links = 0;
    while let Some(component) = remaining.pop_front() {
        match component.to_str() {
            Some("/") => result = PathBuf::from("/"),
            Some("..") => {
                result.pop();
            }
            Some(".") => (),
            _ => {
                result.push(component);
                match std::fs::read_link(&result) {
                    Ok(target) => {
                        links += 1;
                        if links > 40 {
                            return Err(io::Error::from_raw_os_error(libc::ELOOP));
                        }
                        result.pop();
                        for part in target.components().rev() {
                            remaining.push_front(part.as_os_str().to_owned());
                        }
                    }
                    Err(error)
                        if matches!(
                            error.kind(),
                            io::ErrorKind::InvalidInput | io::ErrorKind::NotFound
                        ) =>
                    {
                        ()
                    }
                    Err(error) => return Err(error),
                }
            }
        }
    }
    Ok(result)
}

fn version(metadata: &std::fs::Metadata) -> String {
    use std::os::unix::fs::MetadataExt;
    format!(
        "{}:{}:{}:{}:{}:{}:{}",
        metadata.dev(),
        metadata.ino(),
        metadata.len(),
        metadata.mtime(),
        metadata.mtime_nsec(),
        metadata.ctime(),
        metadata.ctime_nsec()
    )
}

fn metadata(path: &Path, follow: bool) -> io::Result<Option<std::fs::Metadata>> {
    let result = if follow {
        std::fs::metadata(path)
    } else {
        std::fs::symlink_metadata(path)
    };
    match result {
        Ok(info) => Ok(Some(info)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn atomic_write(
    path: &Path,
    mut source: impl Read,
    length: u64,
    create_only: bool,
    mode: Option<&std::fs::Metadata>,
) -> io::Result<()> {
    let mut temporary = tempfile::NamedTempFile::new_in(
        path.parent().ok_or_else(|| invalid("path has no parent"))?,
    )?;
    if io::copy(&mut source, &mut temporary)? != length {
        return Err(invalid("incomplete write body"));
    }
    if let Some(metadata) = mode {
        temporary
            .as_file()
            .set_permissions(metadata.permissions())?;
    }
    temporary.as_file().sync_all()?;
    if create_only {
        temporary.persist_noclobber(path).map_err(|e| e.error)?;
    } else {
        temporary.persist(path).map_err(|e| e.error)?;
    }
    Ok(())
}

pub fn file_operation(operation: &str, args: &Value, body: Option<&Body>) -> io::Result<Message> {
    file_operation_with_policy(operation, args, body, None)
}

#[doc(hidden)]
pub fn file_operation_with_policy(
    operation: &str,
    args: &Value,
    body: Option<&Body>,
    rules: Option<(
        &crate::runtime::backends::filesystem::intercept::rules::CompiledPolicy,
        u64,
    )>,
) -> io::Result<Message> {
    validate_body(operation, args, body.map(Body::len))?;
    let record_reads = args["_record_reads"] == true;
    let path = args["path"]
        .as_str()
        .ok_or_else(|| invalid("path is required"))?;
    let path = Path::new(args["bound_cwd"].as_str().unwrap_or("/")).join(path);
    if operation == "resolve_path" {
        let resolved = canonical_target(&path)?;
        let mut message: Message = json!({"value":{"path":&resolved}}).into();
        if record_reads {
            attach_action_read(&mut message, Ok(resolved), false);
        }
        return Ok(message);
    }
    if operation == "stat_path" {
        let raw = metadata(&path, args["follow"] != false)?;
        let is_dir = raw.as_ref().is_some_and(|info| info.is_dir());
        let info = raw.map(|info| {
            let kind = info.file_type();
            json!({"type":if kind.is_symlink(){"symlink"}else if kind.is_dir(){"directory"}else if kind.is_file(){"file"}else{"other"},"size":info.len(),"version":version(&info)})
        });
        let mut message: Message = json!({"value":info}).into();
        if record_reads {
            attach_action_read(&mut message, canonical_target(&path), is_dir);
        }
        return Ok(message);
    }
    if operation == "list_directory" {
        let mut entries = Vec::new();
        for entry in std::fs::read_dir(&path)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            entries.push(json!({"name":entry.file_name().to_string_lossy(),"type":if kind.is_symlink(){"symlink"}else if kind.is_dir(){"directory"}else if kind.is_file(){"file"}else{"other"}}));
        }
        entries.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
        // Directory entries are business data and may exceed the control header.
        let mut spool = tempfile::tempfile()?;
        serde_json::to_writer(&mut spool, &json!({"entries": entries}))?;
        let length = spool.metadata()?.len();
        let mut message = Message {
            meta: json!({"value": {}, "body_kind": "json_value"}),
            body: Some(Body::file(spool, 0, length)),
        };
        if record_reads {
            attach_action_read(&mut message, canonical_target(&path), true);
        }
        return Ok(message);
    }
    if operation == "read_file" {
        let mut message = read_file(&path, args)?;
        if record_reads {
            attach_action_read(&mut message, canonical_target(&path), false);
        }
        return Ok(message);
    }
    if !matches!(
        operation,
        "write_file" | "replace_text" | "delete_file" | "move_file"
    ) {
        return Err(invalid("unsupported environment operation"));
    }
    let path = canonical_target(&path)?;
    let source = if operation == "move_file" {
        let source = args["source"]
            .as_str()
            .ok_or_else(|| invalid("source is required"))?;
        Some(canonical_target(
            &Path::new(args["bound_cwd"].as_str().unwrap_or("/")).join(source),
        )?)
    } else {
        None
    };
    if source.as_ref() == Some(&path) {
        return Ok(json!({"value":{"conflict":"same_target"}}).into());
    }
    let mut paths = vec![&path];
    paths.extend(source.as_ref());
    paths.sort_unstable();
    static LOCKS: OnceLock<Mutex<HashMap<PathBuf, Weak<Mutex<()>>>>> = OnceLock::new();
    let locks: Vec<_> = {
        let mut locks = LOCKS.get_or_init(Mutex::default).lock().unwrap();
        locks.retain(|_, lock| lock.strong_count() > 0);
        paths
            .into_iter()
            .map(|path| {
                let lock = locks.get(path).and_then(Weak::upgrade).unwrap_or_default();
                locks.insert(path.clone(), Arc::downgrade(&lock));
                lock
            })
            .collect()
    };
    let _guards: Vec<_> = locks.iter().map(|lock| lock.lock().unwrap()).collect();
    let source_info = if let Some(source) = &source {
        let info = metadata(source, true)?;
        if info.as_ref().map(version).as_deref() != args["source_version"].as_str()
            || info.is_none()
        {
            return Ok(json!({"value":{"conflict":"stale"}}).into());
        }
        info
    } else {
        None
    };
    let current = metadata(&path, true)?;
    if let Some(expected) = args["expected_version"].as_str() {
        if current.as_ref().map(version).as_deref() != Some(expected) {
            return Ok(json!({"value":{"conflict":"stale"}}).into());
        }
    }
    let create_only = args["create_only"] == true;
    if create_only && current.is_some() {
        return Ok(json!({"value":{"conflict":"exists"}}).into());
    }
    if (args["regular_only"] == true || operation == "delete_file")
        && current.as_ref().is_some_and(|info| !info.is_file())
    {
        return Err(io::Error::new(
            io::ErrorKind::IsADirectory,
            "expected a regular file",
        ));
    }
    use crate::protocol::contract::EffectMode;
    use crate::runtime::backends::filesystem::intercept::rules::mount_id;
    let check_write = |target: &Path| -> io::Result<Option<Message>> {
        let Some((policy, epoch)) = rules else {
            return Ok(None);
        };
        for ancestor in target.ancestors() {
            match mount_id(ancestor) {
                Ok(id) if policy.isolated_mnt_ids.contains(&id) => break,
                Ok(_) => {
                    return Ok(Some(
                        json!({
                            "error": "Filesystem write outside the isolated mounts",
                            "error_category": "permission_denied",
                            "filesystem_boundary": {"path": target},
                        })
                        .into(),
                    ));
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            }
        }
        Ok((policy.fs_write == EffectMode::Deny).then(|| {
            json!({
                "policy_deny": {"domain":"fs_write", "rule_epoch":epoch, "path":target,
                    "message":"Filesystem policy forbids writes"}
            })
            .into()
        }))
    };
    let mut writes = std::collections::BTreeSet::new();
    let result: io::Result<Message> = (|| {
        if operation == "delete_file" {
            if let Some(denial) = check_write(&path)? {
                return Ok(denial);
            }
            std::fs::remove_file(&path)?;
            writes.insert(path.clone());
            return Ok(json!({"value":{}}).into());
        }
        if matches!(operation, "write_file" | "move_file") {
            if let Some(denial) = check_write(&path)? {
                return Ok(denial);
            }
            if let Some(source) = &source {
                if let Some(denial) = check_write(source)? {
                    return Ok(denial);
                }
            }
            let body = body.unwrap();
            if args["create_parents"] == true {
                let mut missing = Vec::new();
                for parent in path.ancestors().skip(1) {
                    if parent.try_exists()? {
                        break;
                    }
                    missing.push(parent);
                }
                for parent in missing.into_iter().rev() {
                    match std::fs::create_dir(parent) {
                        Ok(()) => {
                            writes.insert(parent.to_owned());
                        }
                        Err(error)
                            if error.kind() == io::ErrorKind::AlreadyExists && parent.is_dir() =>
                        {
                            ()
                        }
                        Err(error) => return Err(error),
                    }
                }
            }
            let mode = source_info.as_ref().or(current.as_ref());
            atomic_write(&path, body.reader(), body.len(), create_only, mode)?;
            writes.insert(path.clone());
            let mut value = json!({"bytes_written":body.len(),"created":current.is_none(),"version":version(&std::fs::metadata(&path)?)});
            if let Some(source) = &source {
                match std::fs::remove_file(source) {
                    Ok(()) => {
                        writes.insert(source.clone());
                    }
                    Err(error) => {
                        value["source_failure"] =
                            json!({"category":error_category(&error),"message":error.to_string()})
                    }
                }
            }
            return Ok(json!({"value":value}).into());
        }
        let original = std::fs::read_to_string(&path)?;
        let mut text = original.clone();
        let body = body.unwrap();
        let mut contents = body.reader();
        let mut counts = Vec::new();
        for replacement in replacements(args, body.len())? {
            let old = read_text(&mut contents, replacement.old_length)?;
            let new = read_text(&mut contents, replacement.new_length)?;
            let count = text.match_indices(&old).count();
            if count == 0 {
                return Err(invalid("Could not find exact old_text"));
            }
            if matches!(replacement.mode, Match::ExactlyOne) && count != 1 {
                return Err(invalid(
                    "old_text is ambiguous; expected exactly one occurrence",
                ));
            }
            text = text.replace(&old, &new);
            counts.push(count);
        }
        let changed = text != original;
        if changed {
            if let Some(denial) = check_write(&path)? {
                return Ok(denial);
            }
            atomic_write(
                &path,
                text.as_bytes(),
                text.len() as u64,
                false,
                current.as_ref(),
            )?;
            writes.insert(path.clone());
        }
        Ok(json!({"value":{"counts":counts,"changed":changed,"bytes_written":if changed{text.len()}else{0},"version":version(&std::fs::metadata(&path)?)}}).into())
    })();
    let mut result = match result {
        Err(error) if !writes.is_empty() => {
            json!({"error":error.to_string(), "error_category":error_category(&error)}).into()
        }
        result => result?,
    };
    if let Some((policy, epoch)) = rules
        && !writes.is_empty()
    {
        result.meta["_first_write_epoch"] = json!(epoch);
        if policy.fs_write == EffectMode::Block {
            result.meta["effect_write_held"] = json!({"domain":"fs_write", "rule_epoch":epoch});
        }
    }
    if args["_record_writes"] == true {
        let truncated = writes.iter().any(|path| path.to_str().is_none());
        result.meta["action_writes"] = json!({"paths":writes.iter().filter_map(|path| path.to_str()).collect::<Vec<_>>(),"truncated":truncated});
    }
    Ok(result)
}

fn attach_action_read(message: &mut Message, target: io::Result<PathBuf>, is_dir: bool) {
    let mut path = target
        .ok()
        .and_then(|p| p.into_os_string().into_string().ok());
    if let Some(dir) = &mut path
        && is_dir
        && dir != "/"
    {
        dir.push('/');
    }
    let truncated = path.is_none();
    message.meta["action_reads"] = json!({"paths": path.into_iter().collect::<Vec<_>>(), "truncated": truncated});
}

fn read_text(source: &mut impl Read, length: u64) -> io::Result<String> {
    let mut text = String::new();
    if source.by_ref().take(length).read_to_string(&mut text)? as u64 != length {
        return Err(invalid("incomplete replacement text"));
    }
    Ok(text)
}

fn read_result(value: Value, body: Body) -> Message {
    Message {
        meta: json!({"value": value, "body_kind": "file_bytes"}),
        body: Some(body),
    }
}

fn read_file(path: &Path, args: &Value) -> io::Result<Message> {
    if !args["byte_range"].is_null() && !args["line_range"].is_null() {
        return Err(invalid("byte_range and line_range are mutually exclusive"));
    }
    if args["regular_only"] == true && !std::fs::metadata(path)?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::IsADirectory,
            "expected a regular file",
        ));
    }
    let mut file = std::fs::File::open(path)?;
    let size = file.metadata()?.len();
    if args["binary_fallback"] == true {
        let mut prefix = [0_u8; 12];
        let n = file.read(&mut prefix)?;
        file.seek(SeekFrom::Start(0))?;
        let p = &prefix[..n];
        if p.starts_with(b"\x89PNG")
            || p.starts_with(b"\xff\xd8\xff")
            || p.starts_with(b"GIF8")
            || p.starts_with(b"BM")
            || (p.starts_with(b"RIFF") && p.get(8..12) == Some(b"WEBP"))
        {
            return Ok(read_result(
                json!({"representation":"binary"}),
                Body::file(file, 0, size),
            ));
        }
    }
    if !args["line_range"].is_null() {
        let max_bytes = args["max_bytes"]
            .as_u64()
            .unwrap_or(MAX_LINE_BYTES)
            .min(MAX_LINE_BYTES) as usize;
        let range = &args["line_range"];
        let start = range["offset"]
            .as_u64()
            .filter(|n| *n > 0)
            .ok_or_else(|| invalid("line offset must be a positive integer"))?;
        let count = range["limit"]
            .as_u64()
            .ok_or_else(|| invalid("line limit must be a nonnegative integer"))?;
        let mut reader = io::BufReader::new(file);
        let mut line = 1_u64;
        let mut bytes = Vec::new();
        let mut selected = 0_u64;
        let mut reached_eof = false;
        let mut completed_bytes = 0;
        let mut truncated = false;
        loop {
            if line >= start && selected >= count {
                break;
            }
            let chunk = reader.fill_buf()?;
            if chunk.is_empty() {
                reached_eof = true;
                if line < start {
                    return Err(invalid("Offset is beyond end of file"));
                }
                if line >= start && selected < count {
                    selected += 1; // Empty files and trailing newlines have a final empty line.
                }
                break;
            }
            let length = chunk
                .iter()
                .position(|b| *b == b'\n')
                .map_or(chunk.len(), |i| i + 1);
            let ended_with_newline = chunk[length - 1] == b'\n';
            if line >= start {
                if bytes.len().saturating_add(length) > max_bytes {
                    bytes.truncate(completed_bytes);
                    truncated = true;
                    break;
                }
                bytes.extend_from_slice(&chunk[..length]);
            }
            reader.consume(length);
            if ended_with_newline {
                if line >= start {
                    selected += 1;
                    completed_bytes = bytes.len();
                }
                line += 1;
            }
        }
        let has_more = !reached_eof;
        if bytes.last() == Some(&b'\n') && (!reached_eof || truncated) {
            bytes.pop();
        }
        std::str::from_utf8(&bytes).map_err(|_| invalid("file is not valid UTF-8"))?;
        return Ok(read_result(
            json!({"actual_range":{"offset":start,"limit":selected},"has_more":has_more,"truncated":truncated}),
            Body::bytes(bytes),
        ));
    }
    let range = &args["byte_range"];
    if !range.is_null() {
        for key in ["offset", "limit"] {
            if !range[key].is_null() && range[key].as_u64().is_none() {
                return Err(invalid("byte range values must be nonnegative integers"));
            }
        }
    }
    let offset = range["offset"].as_u64().unwrap_or(0);
    let available = size.saturating_sub(offset);
    let requested = range["limit"].as_u64();
    // An explicit range can read pseudo-files that report a zero length.
    if size == 0
        && let Some(limit) = requested.filter(|limit| *limit > 0)
    {
        file.seek(SeekFrom::Start(offset))?;
        let mut spool = tempfile::tempfile()?;
        let length = io::copy(&mut file.take(limit), &mut spool)?;
        return Ok(read_result(
            json!({"actual_range":{"offset":offset,"limit":length},"has_more":false,"truncated":false}),
            Body::file(spool, 0, length),
        ));
    }
    let length = requested.unwrap_or(available).min(available);
    Ok(read_result(
        json!({"actual_range":{"offset":offset,"limit":length},"has_more":length<available,"truncated":false}),
        Body::file(file, offset, length),
    ))
}
