use ascout::control_plane::history::HistoryStore;
use serde::Deserialize;
use std::{
    cmp::Reverse,
    fs, io,
    path::{Component, Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct FileConfig {
    log_path: Option<String>,
    policy_dir: Option<String>,
    runs_dir: Option<String>,
    default_policy: Option<String>,
    policy_evidence: Option<bool>,
    pi_root: Option<String>,
    runtime_adapter: Option<String>,
    runtime_config: Option<String>,
    runtime_endpoint: Option<String>,
    default_backend: Option<String>,
    web_address: Option<String>,
    default_model: Option<String>,
    default_thinking: Option<String>,
    models: Option<String>,
}

pub struct Config {
    pub log_path: PathBuf,
    pub policy_dir: PathBuf,
    pub runs_dir: PathBuf,
    pub default_policy: String,
    pub default_policy_configured: bool,
    pub policy_evidence: bool,
    pub pi_root: Option<PathBuf>,
    pub runtime_adapter: Option<PathBuf>,
    pub runtime_config: Option<PathBuf>,
    pub runtime_endpoint: Option<String>,
    pub default_backend: String,
    pub web_address: String,
    pub default_model: Option<String>,
    pub default_thinking: Option<String>,
    pub models: Option<PathBuf>,
}

fn expand(value: &str, home: &Path) -> PathBuf {
    value
        .strip_prefix("~/")
        .map(|p| home.join(p))
        .unwrap_or_else(|| value.into())
}

pub fn name(value: &str) -> Result<(), Box<dyn std::error::Error>> {
    if value.is_empty() || value == "." || value == ".." || value.contains(['/', '\\']) {
        return Err("Policy name and run id must be single directory names".into());
    }
    Ok(())
}

impl Config {
    pub fn load() -> Result<Self, Box<dyn std::error::Error>> {
        let home = PathBuf::from(std::env::var_os("HOME").ok_or("HOME is not set")?);
        let path = home.join(".config/ascout/config.toml");
        let file: FileConfig = match fs::read_to_string(&path) {
            Ok(text) => toml::from_str(&text)
                .map_err(|error| format!("Cannot read {}: {error}", path.display()))?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => FileConfig::default(),
            Err(e) => return Err(format!("Cannot read {}: {e}", path.display()).into()),
        };
        if file.runtime_config.is_some() && file.runtime_endpoint.is_some() {
            return Err(format!("runtime_endpoint conflicts with runtime_config in {}", path.display()).into());
        }
        let default_policy_configured = file.default_policy.is_some();
        let result = Self {
            log_path: expand(
                file.log_path
                    .as_deref()
                    .unwrap_or("~/.local/share/ascout/ascout.log"),
                &home,
            ),
            policy_dir: std::env::var_os("ASCOUT_POLICY_DIR")
                .map(PathBuf::from)
                .unwrap_or_else(|| {
                    expand(
                        file.policy_dir
                            .as_deref()
                            .unwrap_or("~/.local/share/ascout/policies"),
                        &home,
                    )
                }),
            runs_dir: expand(
                file.runs_dir
                    .as_deref()
                    .unwrap_or("~/.local/share/ascout/runs"),
                &home,
            ),
            default_policy: file.default_policy.unwrap_or_else(|| "coding".into()),
            default_policy_configured,
            policy_evidence: file.policy_evidence.unwrap_or(true),
            pi_root: file.pi_root.map(|value| expand(&value, &home)),
            runtime_adapter: file.runtime_adapter.map(|value| expand(&value, &home)),
            runtime_config: file.runtime_config.map(|value| expand(&value, &home)),
            runtime_endpoint: file.runtime_endpoint,
            default_backend: file.default_backend.unwrap_or_else(|| "filesystem".into()),
            web_address: file.web_address.unwrap_or_else(|| "127.0.0.1:8080".into()),
            default_model: file.default_model,
            default_thinking: file.default_thinking,
            models: file.models.map(|value| expand(&value, &home)),
        };
        validate_policy_selector(&result.default_policy)?;
        Ok(result)
    }

    pub fn select_policy(
        &self,
        explicit: Option<String>,
    ) -> Result<PathBuf, Box<dyn std::error::Error>> {
        let selected = explicit.unwrap_or_else(|| self.default_policy.clone());
        let path = resolve_policy_path(&self.policy_dir, &selected)?;
        if !path.is_file() {
            return Err(format!("Policy not found: {}", path.display()).into());
        }
        Ok(path)
    }

    pub fn reopen_run(&self, id: &str) -> Result<PathBuf, Box<dyn std::error::Error>> {
        name(id)?;
        let path = self.runs_dir.join(id);
        if !path.is_dir() {
            return Err(format!("Unknown run id: {id}").into());
        }
        fs::canonicalize(&path)
            .map_err(|e| format!("Cannot canonicalize run {}: {e}", path.display()).into())
    }

    pub fn list(&self) -> Result<(), Box<dyn std::error::Error>> {
        let entries = match fs::read_dir(&self.runs_dir) {
            Ok(entries) => Some(entries),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(e.into()),
        };
        let mut history = HistoryStore::new(self.runs_dir.clone(), String::new())
            .list_runs()
            .map_err(|e| format!("Cannot read run history: {e}"))?
            .runs
            .into_iter()
            .map(|run| (run.run_id, run.workspace_path))
            .collect::<std::collections::HashMap<_, _>>();
        let mut rows = Vec::new();
        for entry in entries.into_iter().flatten() {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let dir = entry.path();
            let id = entry.file_name().to_string_lossy().into_owned();
            let events = match fs::metadata(dir.join("events.jsonl")) {
                Ok(metadata) if metadata.is_file() => Some(metadata),
                Ok(_) => None,
                Err(e) if e.kind() == io::ErrorKind::NotFound => None,
                Err(e) => return Err(e.into()),
            };
            let active = match fs::File::open(dir.join("run.lock")) {
                Ok(lock) => match lock.try_lock_shared() {
                    Ok(()) => false,
                    Err(fs::TryLockError::WouldBlock) => true,
                    Err(fs::TryLockError::Error(e)) => return Err(e.into()),
                },
                Err(e) if e.kind() == io::ErrorKind::NotFound => false,
                Err(e) => return Err(e.into()),
            };
            let status = if active {
                "active"
            } else if events.as_ref().is_some_and(|meta| meta.len() > 0) {
                "stopped"
            } else {
                "empty"
            };
            let updated = match events {
                Some(meta) => meta.modified()?,
                None => match entry.metadata() {
                    Ok(meta) => meta.modified()?,
                    Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                    Err(e) => return Err(e.into()),
                },
            };
            let workspace = history.remove(&id).flatten();
            rows.push((Reverse(updated), id, status, workspace));
        }
        if rows.is_empty() {
            println!("No runs found.");
            return Ok(());
        }
        rows.sort_unstable();
        let width = rows
            .iter()
            .map(|(_, id, _, _)| id.chars().count())
            .max()
            .unwrap()
            .max(6);
        println!(
            "{:<width$}  {:<7}  {:<20}  {}",
            "RUN ID", "STATUS", "UPDATED (UTC)", "WORKSPACE"
        );
        for (Reverse(updated), id, status, workspace) in rows {
            println!(
                "{id:<width$}  {status:<7}  {:<20}  {}",
                utc_time(updated),
                workspace.as_deref().unwrap_or("-")
            );
        }
        Ok(())
    }
}

fn utc_time(time: SystemTime) -> String {
    let seconds = match time.duration_since(UNIX_EPOCH) {
        Ok(elapsed) => elapsed.as_secs() as libc::time_t,
        Err(error) => {
            let elapsed = error.duration();
            -(elapsed.as_secs() as libc::time_t) - libc::time_t::from(elapsed.subsec_nanos() > 0)
        }
    };
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    if unsafe { libc::gmtime_r(&seconds, &mut tm) }.is_null() {
        return "-".into();
    }
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec
    )
}

/// Resolve symlinks in the existing prefix without creating missing directories.
pub fn canonicalize_missing(path: &Path) -> io::Result<PathBuf> {
    match fs::canonicalize(path) {
        Ok(path) => Ok(path),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let (Some(parent), Some(component)) = (path.parent(), path.components().next_back())
            else {
                return Err(e);
            };
            let mut resolved = if parent.as_os_str().is_empty() {
                std::env::current_dir()?
            } else {
                canonicalize_missing(parent)?
            };
            match component {
                Component::ParentDir => {
                    resolved.pop();
                }
                Component::Normal(name) => resolved.push(name),
                _ => return Err(e),
            }
            Ok(resolved)
        }
        Err(e) => Err(e),
    }
}

pub fn validate_policy_selector(value: &str) -> Result<(), Box<dyn std::error::Error>> {
    match value.split_once('/') {
        Some((group, variant)) => {
            name(group)?;
            name(variant)?;
            Ok(())
        }
        None => name(value),
    }
}

pub fn list_policies(policy_dir: &Path) -> io::Result<Vec<String>> {
    let mut policies = Vec::new();
    for group in fs::read_dir(policy_dir)? {
        let group = group?;
        let Some(group_name) = group.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if name(&group_name).is_err() || !group.path().is_dir() {
            continue;
        }
        for entry in fs::read_dir(group.path())? {
            let entry = entry?;
            let path = entry.path();
            if !path.is_file() || path.extension().and_then(|s| s.to_str()) != Some("yaml") {
                continue;
            }
            let Some(variant) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            if name(variant).is_err() {
                continue;
            }
            policies.push(if variant == "policy" {
                group_name.clone()
            } else {
                format!("{group_name}/{variant}")
            });
        }
    }
    policies.sort();
    policies.dedup();
    Ok(policies)
}

pub fn resolve_policy_path(
    policy_dir: &Path,
    selected: &str,
) -> Result<PathBuf, Box<dyn std::error::Error>> {
    validate_policy_selector(selected)?;
    Ok(match selected.split_once('/') {
        Some((group, variant)) => policy_dir.join(group).join(format!("{variant}.yaml")),
        None => policy_dir.join(selected).join("policy.yaml"),
    })
}
