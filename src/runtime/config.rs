use std::{
    collections::HashMap,
    error::Error,
    fs, io,
    path::{Path, PathBuf},
};

use serde::Deserialize;

use super::{BackendPolicy, eec::ServiceAdapterConfig};

#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RuntimeConfig {
    #[serde(skip)]
    pub main_missing: bool,
    pub listen: Option<String>,
    pub adapter_instance: String,
    pub base_runtime: String,
    pub allowed_roots: Vec<PathBuf>,
    pub policy: Option<BackendPolicy>,
    pub backends: Vec<BackendEntry>,
    pub service_adapters: Vec<ServiceAdapterConfig>,
}

impl Default for RuntimeConfig {
    fn default() -> Self {
        Self {
            main_missing: false,
            listen: None,
            adapter_instance: "ascout-runtime".into(),
            base_runtime: "runtime".into(),
            allowed_roots: Vec::new(),
            policy: None,
            backends: Vec::new(),
            service_adapters: Vec::new(),
        }
    }
}

#[derive(Deserialize)]
pub struct BackendEntry {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default = "empty_config")]
    pub config: serde_json::Value,
    #[serde(flatten)]
    pub options: serde_json::Map<String, serde_json::Value>,
    #[serde(skip)]
    pub source: PathBuf,
}

fn empty_config() -> serde_json::Value {
    serde_json::json!({})
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Backends {
    backends: Vec<BackendEntry>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ServiceAdapters {
    service_adapters: Vec<ServiceAdapterConfig>,
}

impl RuntimeConfig {
    pub fn load(path: &Path, optional: bool) -> Result<Self, Box<dyn Error>> {
        let mut config: Self = match fs::read_to_string(path) {
            Ok(text) => parse(path, &text)?,
            Err(error)
                if optional
                    && error.kind() == io::ErrorKind::NotFound
                    && fs::symlink_metadata(path)
                        .is_err_and(|e| e.kind() == io::ErrorKind::NotFound) =>
            {
                Self {
                    main_missing: true,
                    ..Self::default()
                }
            }
            Err(error) => return Err(format!("Runtime config {}: {error}", path.display()).into()),
        };
        let directory = path.parent().unwrap_or(Path::new("."));
        let mut backend_sources = HashMap::new();
        for entry in &mut config.backends {
            record_id(&mut backend_sources, &entry.id, "Backend", path)?;
            entry.source = path.to_owned();
        }
        for source in drop_ins(&directory.join("backends.d"))? {
            let file: Backends = parse(&source, &fs::read_to_string(&source)?)?;
            for mut entry in file.backends {
                record_id(&mut backend_sources, &entry.id, "Backend", &source)?;
                entry.source = source.clone();
                config.backends.push(entry);
            }
        }
        let mut adapter_sources = HashMap::new();
        for entry in &config.service_adapters {
            record_id(&mut adapter_sources, &entry.id, "Service Adapter", path)?;
        }
        for source in drop_ins(&directory.join("service-adapters.d"))? {
            let file: ServiceAdapters = parse(&source, &fs::read_to_string(&source)?)?;
            for entry in file.service_adapters {
                record_id(&mut adapter_sources, &entry.id, "Service Adapter", &source)?;
                config.service_adapters.push(entry);
            }
        }
        Ok(config)
    }
}

fn parse<T: serde::de::DeserializeOwned>(path: &Path, text: &str) -> Result<T, Box<dyn Error>> {
    toml::from_str(text).map_err(|error| format!("Runtime config {}: {error}", path.display()).into())
}

fn drop_ins(directory: &Path) -> io::Result<Vec<PathBuf>> {
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut paths = Vec::new();
    for entry in entries {
        let path = entry?.path();
        if path.extension().is_some_and(|ext| ext == "toml") {
            paths.push(path);
        }
    }
    paths.sort_unstable();
    Ok(paths)
}

fn record_id(
    sources: &mut HashMap<String, PathBuf>,
    id: &str,
    kind: &str,
    path: &Path,
) -> Result<(), Box<dyn Error>> {
    if let Some(previous) = sources.insert(id.to_owned(), path.to_owned()) {
        return Err(format!("duplicate {kind} ID {id:?} in {} and {}", previous.display(), path.display()).into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drop_ins_are_sorted_and_duplicate_ids_are_rejected_across_files() {
        let root = tempfile::tempdir().unwrap();
        let main = root.path().join("runtime.toml");
        let backends = root.path().join("backends.d");
        let adapters = root.path().join("service-adapters.d");
        fs::create_dir(&backends).unwrap();
        fs::create_dir(&adapters).unwrap();
        for (file, id) in [("20.toml", "second"), ("10.toml", "first")] {
            fs::write(backends.join(file), format!("[[backends]]\nid = '{id}'\ntype = 'filesystem'\n")).unwrap();
            fs::write(adapters.join(file), format!("[[service_adapters]]\nid = '{id}'\ncommand = '/bin/false'\n")).unwrap();
        }
        let config = RuntimeConfig::load(&main, true).unwrap();
        assert_eq!(config.backends.iter().map(|entry| entry.id.as_str()).collect::<Vec<_>>(), ["first", "second"]);
        assert_eq!(config.service_adapters.iter().map(|entry| entry.id.as_str()).collect::<Vec<_>>(), ["first", "second"]);
        fs::copy(backends.join("10.toml"), &main).unwrap();
        assert!(RuntimeConfig::load(&main, false).err().unwrap().to_string().contains("duplicate Backend ID"));
        fs::copy(adapters.join("20.toml"), &main).unwrap();
        assert!(RuntimeConfig::load(&main, false).err().unwrap().to_string().contains("duplicate Service Adapter ID"));
    }
}
