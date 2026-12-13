use serde::Deserialize;
use std::{
    fs,
    io::{self, IsTerminal, Write},
    path::{Path, PathBuf},
};

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct FileConfig {
    log_path: Option<String>,
    policy_dir: Option<String>,
    runs_dir: Option<String>,
    default_policy: Option<String>,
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
        let mut selected = explicit
            .clone()
            .unwrap_or_else(|| self.default_policy.clone());
        validate_policy_selector(&selected)?;
        if explicit.is_none() && !self.default_policy_configured && io::stdin().is_terminal() {
            let policies = list_policies(&self.policy_dir)?;
            if !policies.is_empty() {
                eprintln!("Available Policies: {}", policies.join(", "));
                eprint!("Policy [{selected}]: ");
                io::stderr().flush()?;
                let mut input = String::new();
                io::stdin().read_line(&mut input)?;
                if !input.trim().is_empty() {
                    selected = input.trim().into();
                }
                validate_policy_selector(&selected)?;
            }
        }
        let path = resolve_policy_path(&self.policy_dir, &selected)?;
        if !path.is_file() {
            return Err(format!("Policy not found: {}", path.display()).into());
        }
        Ok(path)
    }

    pub fn run(
        &self,
        resume: Option<&str>,
    ) -> Result<(String, PathBuf), Box<dyn std::error::Error>> {
        if let Some(id) = resume {
            name(id)?;
            let path = self.runs_dir.join(id);
            if !path.is_dir() {
                return Err(format!("Unknown run id: {id}").into());
            }
            return Ok((
                id.into(),
                fs::canonicalize(&path)
                    .map_err(|e| format!("Cannot canonicalize run {}: {e}", path.display()))?,
            ));
        }
        fs::create_dir_all(&self.runs_dir).map_err(|e| {
            format!(
                "Cannot create runs directory {}: {e}",
                self.runs_dir.display()
            )
        })?;
        let directory = tempfile::Builder::new()
            .prefix("run-")
            .tempdir_in(&self.runs_dir)?
            .keep();
        let id = directory.file_name().unwrap().to_str().unwrap().to_string();
        Ok((id, fs::canonicalize(directory)?))
    }

    pub fn list(&self) -> Result<(), Box<dyn std::error::Error>> {
        let entries = match fs::read_dir(&self.runs_dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e.into()),
        };
        let mut ids = Vec::new();
        for entry in entries {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                ids.push(entry.file_name());
            }
        }
        ids.sort();
        for id in ids {
            println!("{}", id.to_string_lossy());
        }
        Ok(())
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

fn list_policies(policy_dir: &Path) -> io::Result<Vec<String>> {
    let mut policies = Vec::new();
    let Ok(entries) = fs::read_dir(policy_dir) else {
        return Ok(policies);
    };
    for entry in entries {
        let entry = entry?;
        let dir = entry.path();
        if !dir.is_dir() {
            continue;
        }
        let group = entry.file_name().to_string_lossy().into_owned();
        let Ok(children) = fs::read_dir(&dir) else {
            continue;
        };
        for child in children {
            let child = child?.path();
            if !child.is_file() || child.extension().and_then(|e| e.to_str()) != Some("yaml") {
                continue;
            }
            if child.file_name().and_then(|n| n.to_str()) == Some("policy.yaml") {
                policies.push(group.clone());
            } else if let Some(stem) = child.file_stem().and_then(|s| s.to_str()) {
                policies.push(format!("{group}/{stem}"));
            }
        }
    }
    policies.sort();
    Ok(policies)
}
