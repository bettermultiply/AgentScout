use std::{collections::BTreeMap, fs::{self, File, OpenOptions}, io, path::Path};

use serde_json::{Value, json};

use super::validation::{check_json, invalid};

pub(super) fn access(dir: Option<&Path>, operation: &str, request: &Value) -> io::Result<Value> {
    let dir = dir.ok_or_else(|| io::Error::new(io::ErrorKind::PermissionDenied, "Policy record capability denied: enable record in policy.yaml"))?;
    let key = |field, allow_empty| request[field].as_str().filter(|s| allow_empty || !s.is_empty())
        .ok_or_else(|| invalid(format!("invalid {operation} {field}")));
    let prefix = if operation == "record_list" && !request["prefix"].is_null() {
        key("prefix", true)?
    } else { "" };
    let entry = if operation == "record_list" { "" } else { key("key", false)? };
    let value = if operation == "record_write" {
        let value = request.get("value").ok_or_else(|| invalid("missing record_write value"))?;
        check_json(value, 0)?;
        Some(value)
    } else { None };

    fs::create_dir_all(dir)?;
    // Lock a stable inode, not records.json, whose inode changes at each rename.
    let lock = OpenOptions::new().read(true).write(true).create(true).truncate(false).open(dir.join("records.lock"))?;
    lock.lock()?;
    let path = dir.join("records.json");
    let mut records: BTreeMap<String, Value> = match File::open(&path) {
        Ok(file) => serde_json::from_reader(io::BufReader::new(file))?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => BTreeMap::new(),
        Err(error) => return Err(error),
    };
    let result = match operation {
        "record_list" => return Ok(json!(records.keys().filter(|key| key.starts_with(prefix)).collect::<Vec<_>>())),
        "record_read" => return Ok(records.remove(entry).unwrap_or(Value::Null)),
        "record_delete" if records.remove(entry).is_none() => return Ok(json!(false)),
        "record_delete" => json!(true),
        "record_write" => {
            records.insert(entry.to_owned(), value.unwrap().clone());
            Value::Null
        }
        _ => return Err(invalid("unknown record operation")),
    };
    let mut temporary = tempfile::NamedTempFile::new_in(dir)?;
    serde_json::to_writer(temporary.as_file_mut(), &records)?;
    temporary.as_file().sync_all()?;
    temporary.persist(path).map_err(|error| error.error)?;
    File::open(dir)?.sync_all()?;
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn concurrent_writers_preserve_all_entries() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        std::thread::scope(|scope| {
            for worker in 0..4 {
                scope.spawn(move || {
                    for entry in 0..8 {
                        let key = format!("{worker}/{entry}");
                        access(Some(path), "record_write", &json!({"key":key,"value":entry})).unwrap();
                    }
                });
            }
        });
        assert_eq!(access(Some(path), "record_list", &json!({})).unwrap().as_array().unwrap().len(), 32);
    }
}
