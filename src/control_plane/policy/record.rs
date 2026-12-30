use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File, OpenOptions},
    io,
    path::Path,
    time::UNIX_EPOCH,
};

use serde_json::{Value, json};

use super::validation::{check_json, invalid};

type Records = BTreeMap<String, Value>;

pub(super) fn safe_run_id(run_id: &str) -> String {
    use std::fmt::Write;
    let mut name = String::new();
    for byte in run_id.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_') {
            name.push(char::from(byte));
        } else {
            write!(name, "%{byte:02X}").unwrap();
        }
    }
    name
}

fn read_records(file: File) -> io::Result<Records> {
    Ok(serde_json::from_reader(io::BufReader::new(file))?)
}

pub(super) fn access(dir: Option<&Path>, run_id: Option<&str>, operation: &str, request: &Value) -> io::Result<Value> {
    let dir = dir.ok_or_else(|| io::Error::new(io::ErrorKind::PermissionDenied,
        "Policy record capability denied: enable record in policy.yaml"))?;
    let run_id = run_id.unwrap_or("default");
    let listing = operation == "record_list";
    let scope = request["scope"].as_str().unwrap_or(if listing { "all" } else { "latest" });
    if listing && !matches!(scope, "run" | "all") {
        return Err(invalid("invalid record scope"));
    }
    if !listing && !matches!(scope, "run" | "latest" | "all") {
        return Err(invalid("invalid record scope"));
    }
    let prefix = if listing && !request["prefix"].is_null() {
        request["prefix"].as_str().ok_or_else(|| invalid("invalid record_list prefix"))?
    } else {
        ""
    };
    let key = if listing {
        ""
    } else {
        request["key"].as_str().filter(|key| !key.is_empty())
            .ok_or_else(|| invalid(format!("invalid {operation} key")))?
    };
    if operation == "record_write" {
        check_json(request.get("value").ok_or_else(|| invalid("missing record_write value"))?, 0)?;
    }

    let runs = dir.join("runs");
    fs::create_dir_all(&runs)?;
    let lock = OpenOptions::new().read(true).write(true).create(true).truncate(false)
        .open(dir.join("records.lock"))?;
    lock.lock()?;
    let path = runs.join(format!("{run_id}.json"));
    let mut current = match File::open(&path) {
        Ok(file) => read_records(file)?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => Records::new(),
        Err(error) => return Err(error),
    };
    if operation == "record_read" {
        if scope == "run" || (scope == "latest" && current.contains_key(key)) {
            return Ok(current.remove(key).unwrap_or(Value::Null));
        }
    }
    if listing && scope == "run" {
        return Ok(json!(current.into_keys().filter(|key| key.starts_with(prefix)).collect::<Vec<_>>()));
    }
    if listing || operation == "record_read" {
        let mut sources = Vec::new();
        for item in fs::read_dir(&runs)? {
            let item = item?;
            let path = item.path();
            if path.extension().and_then(|extension| extension.to_str()) != Some("json") {
                continue;
            }
            let Some(id) = path.file_stem().and_then(|stem| stem.to_str()) else { continue };
            if !listing && scope == "latest" && id == run_id {
                continue;
            }
            let file = File::open(&path)?;
            let stamp = file.metadata()?.modified()?.duration_since(UNIX_EPOCH).unwrap_or_default();
            sources.push((stamp, id.to_owned(), read_records(file)?));
        }
        if listing {
            let keys: BTreeSet<_> = sources.into_iter().flat_map(|(_, _, records)| records.into_keys())
                .filter(|key| key.starts_with(prefix)).collect();
            return Ok(json!(keys));
        }
        sources.sort_by(|(a, aid, _), (b, bid, _)| (a, aid).cmp(&(b, bid)));
        if scope == "all" {
            return Ok(json!(sources.into_iter().filter_map(|(stamp, id, mut records)| {
                records.remove(key).map(|value| json!({"run_id": id, "value": value, "updated_at_ms": stamp.as_millis()}))
            }).collect::<Vec<_>>()));
        }
        return Ok(sources.into_iter().rev().find_map(|(_, _, mut records)| records.remove(key))
            .unwrap_or(Value::Null));
    }

    let result = match operation {
        "record_delete" => {
            let existed = current.remove(key).is_some();
            if !existed && !path.exists() {
                return Ok(Value::Bool(false));
            }
            Value::Bool(existed)
        },
        "record_write" => {
            current.insert(key.to_owned(), request["value"].clone());
            Value::Null
        }
        _ => return Err(invalid("unknown record operation")),
    };
    let mut temporary = tempfile::NamedTempFile::new_in(&runs)?;
    serde_json::to_writer(temporary.as_file_mut(), &current)?;
    temporary.as_file().sync_all()?;
    temporary.persist(path).map_err(|error| error.error)?;
    File::open(&runs)?.sync_all()?;
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deleting_missing_record_does_not_create_a_run_file() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(access(Some(dir.path()), Some("run"), "record_delete", &json!({"key":"missing"})).unwrap(), false);
        assert!(!dir.path().join("runs/run.json").exists());
    }

    #[test]
    fn listing_rejects_latest_scope() {
        let dir = tempfile::tempdir().unwrap();
        let error = access(Some(dir.path()), Some("run"), "record_list", &json!({"scope":"latest"})).unwrap_err();
        assert!(error.to_string().contains("invalid record scope"));
    }

    #[test]
    fn records_isolate_runs_and_prioritize_the_current_run() {
        let dir = tempfile::tempdir().unwrap();
        let first = safe_run_id("../first");
        let call = |run, operation, request| access(Some(dir.path()), Some(run), operation, &request).unwrap();
        call(&first, "record_write", json!({"key":"shared", "value":1}));
        call(&first, "record_write", json!({"key":"fallback", "value":true}));
        call("second", "record_write", json!({"key":"shared", "value":2}));
        assert_eq!(fs::read_dir(dir.path().join("runs")).unwrap().count(), 2);
        let read = |run, key, scope| call(run, "record_read", json!({"key":key, "scope":scope}));
        assert_eq!(read(&first, "shared", "latest"), 1);
        assert_eq!(read("second", "shared", "run"), 2);
        assert_eq!(read("second", "fallback", "run"), Value::Null);
        assert_eq!(read("second", "fallback", "latest"), true);
        let all = read("second", "shared", "all");
        let values: BTreeMap<_, _> = all.as_array().unwrap().iter()
            .map(|row| (row["run_id"].as_str().unwrap(), row["value"].as_u64().unwrap())).collect();
        assert_eq!(values, BTreeMap::from([(first.as_str(), 1), ("second", 2)]));
    }
}
