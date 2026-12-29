use std::{collections::{BTreeMap, BTreeSet}, fs::{self, File, OpenOptions}, io, path::Path, time::{SystemTime, UNIX_EPOCH}};
use serde_json::{Value, json};
use super::validation::{check_json, invalid};

fn now_ms() -> u128 { SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() }

pub(super) fn access(dir: Option<&Path>, operation: &str, request: &Value) -> io::Result<Value> {
    let dir = dir.ok_or_else(|| io::Error::new(io::ErrorKind::PermissionDenied, "Policy record capability denied: enable record in policy.yaml"))?;
    let key = |field, allow_empty| request[field].as_str().filter(|s| allow_empty || !s.is_empty()).ok_or_else(|| invalid(format!("invalid {operation} {field}")));
    let prefix = if operation == "record_list" && !request["prefix"].is_null() { key("prefix", true)? } else { "" };
    let entry = if operation == "record_list" { "" } else { key("key", false)? };
    let run_id = request["_run_id"].as_str().unwrap_or("default");
    let scope = request["scope"].as_str().unwrap_or(if operation == "record_list" { "all" } else { "latest" });
    if !matches!(scope, "run" | "latest" | "all") { return Err(invalid("invalid record scope")); }
    if operation == "record_write" { let value = request.get("value").ok_or_else(|| invalid("missing record_write value"))?; check_json(value, 0)?; }
    fs::create_dir_all(dir.join("runs"))?;
    let lock = OpenOptions::new().read(true).write(true).create(true).truncate(false).open(dir.join("records.lock"))?;
    lock.lock()?;
    let path = dir.join("runs").join(format!("{run_id}.json"));
    let mut records: BTreeMap<String, Value> = match File::open(&path) { Ok(file) => serde_json::from_reader(io::BufReader::new(file))?, Err(e) if e.kind()==io::ErrorKind::NotFound => BTreeMap::new(), Err(e)=>return Err(e) };
    if operation == "record_read" || operation == "record_list" {
        let mut sources = Vec::new();
        if scope == "run" { sources.push((run_id.to_owned(), records, 0u128)); }
        else { for item in fs::read_dir(dir.join("runs"))? { let item=item?; if item.path().extension().and_then(|x|x.to_str()) != Some("json") {continue} let id=item.file_name().to_string_lossy().trim_end_matches(".json").to_owned(); let stamp=item.metadata().and_then(|m|m.modified()).ok().and_then(|t|t.duration_since(UNIX_EPOCH).ok()).map_or(0, |d|d.as_millis()); let map=serde_json::from_reader(File::open(item.path())?).unwrap_or_default(); sources.push((id,map,stamp)); } sources.sort_by_key(|(_,_,stamp)| *stamp); }
        if operation == "record_list" { let keys=sources.into_iter().flat_map(|(_,m,_)|m.into_keys()).filter(|k|k.starts_with(prefix)).collect::<BTreeSet<_>>(); return Ok(json!(keys.into_iter().collect::<Vec<_>>())); }
        if scope == "all" { let mut out=Vec::new(); for (id,m,stamp) in sources { if let Some(v)=m.get(entry) { out.push(json!({"run_id":id,"value":v,"updated_at_ms":stamp})); } } return Ok(json!(out)); }
        if let Some(v)=sources.iter().rev().find_map(|(_,m,_)|m.get(entry).cloned()) { return Ok(v); }
        return Ok(Value::Null);
    }
    let result = match operation { "record_delete" => Value::Bool(records.remove(entry).is_some()), "record_write" => { records.insert(entry.to_owned(), request["value"].clone()); Value::Null }, _ => return Err(invalid("unknown record operation")) };
    let mut temporary=tempfile::NamedTempFile::new_in(dir.join("runs"))?; serde_json::to_writer(temporary.as_file_mut(), &records)?; temporary.as_file().sync_all()?; temporary.persist(path).map_err(|e|e.error)?; File::open(dir.join("runs"))?.sync_all()?; let _=now_ms(); Ok(result)
}
