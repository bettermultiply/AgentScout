
use std::{error::Error, path::PathBuf, sync::Arc};

use serde_json::Value;

use super::{
    filesystem::{FilesystemBackend, FilesystemConfig},
    firecracker::{FirecrackerBackend, FirecrackerConfig},
    nle::{NleBackend, NleConfig},
};
use crate::{
    protocol::contract::RuntimeCapabilities,
    runtime::backend_registry::{BackendImplementation, BackendInterface},
};

pub fn resolve(kind: &str, config: &Value) -> Result<BackendImplementation, Box<dyn Error>> {
    use BackendInterface::{Environment, Filesystem};
    let mut interfaces = vec![Environment];
    let (capabilities, create): (_, Arc<dyn Fn() -> Result<Arc<dyn crate::runtime::backend::Backend>, crate::runtime::backend::BackendError> + Send + Sync>) =
        match kind {
            "nle" => {
                let config: NleConfig = serde_json::from_value(config.clone())?;
                (
                    NleBackend::capability_declaration(),
                    Arc::new(move || Ok(Arc::new(NleBackend::new(config.clone())?) as _)),
                )
            }
            "firecracker" => {
                let config: FirecrackerConfig = serde_json::from_value(config.clone())?;
                (
                    RuntimeCapabilities {
                        branch_environment: true,
                        ..Default::default()
                    },
                    Arc::new(move || Ok(Arc::new(FirecrackerBackend::new(config.clone())?) as _)),
                )
            }
            "network" => {
                interfaces = vec![BackendInterface::Network];
                let config: super::network::NetworkConfig = serde_json::from_value(config.clone())?;
                (RuntimeCapabilities::default(), Arc::new(move || Ok(Arc::new(super::network::NetworkBackend(config.clone())) as _)))
            }
            "filesystem" => {
                interfaces.push(Filesystem);
                let config = filesystem_config(config)?;
                let capabilities = RuntimeCapabilities {
                    filesystem_passthrough: Some(
                        config
                            .passthrough_rw
                            .iter()
                            .map(|p| p.display().to_string())
                            .collect(),
                    ),
                    ..Default::default()
                };
                (
                    capabilities,
                    Arc::new(move || Ok(Arc::new(FilesystemBackend::new(config.clone())?) as _)),
                )
            }
            other => return Err(format!(
                "unknown runtime backend type {other}; external backend loading is not configured"
            )
            .into()),
        };
    Ok(BackendImplementation {
        interfaces,
        capabilities,
        create,
    })
}

fn filesystem_config(config: &Value) -> Result<FilesystemConfig, Box<dyn Error>> {
    let state = config
        .get("state_directory")
        .and_then(|v| v.as_str())
        .ok_or("filesystem missing state_directory")?;
    let mut filesystem_config = FilesystemConfig::new(state);
    if let Some(paths) = config.get("passthrough_rw") {
        filesystem_config.passthrough_rw = serde_json::from_value(paths.clone())?;
    }
    if let Some(paths) = config.get("isolated_paths") {
        let entries = paths
            .as_array()
            .ok_or("filesystem isolated_paths must be an array")?;
        let mut isolated = Vec::new();
        let mut targets = Vec::new();
        let mut unpublished = Vec::new();
        for entry in entries {
            let (path, target, publish) = match entry {
                serde_json::Value::String(path) => (PathBuf::from(path), None, true),
                serde_json::Value::Object(object) => {
                    let path = object
                        .get("path")
                        .and_then(|value| value.as_str())
                        .ok_or("filesystem isolated_paths entry missing path")?;
                    let target = object
                        .get("target")
                        .and_then(|value| value.as_str())
                        .map(PathBuf::from);
                    let publish = object
                        .get("publish")
                        .map(|value| {
                            value.as_bool().ok_or("filesystem isolated_paths publish must be a boolean")
                        })
                        .transpose()?
                        .unwrap_or(true);
                    (PathBuf::from(path), target, publish)
                }
                _ => {
                    return Err(
                        "filesystem isolated_paths entries must be strings or objects".into(),
                    );
                }
            };
            if !path.is_absolute() || path == std::path::Path::new("/") || !path.is_dir() {
                return Err(
                    "filesystem isolated_paths must contain existing absolute non-root directories"
                        .into(),
                );
            }
            if !publish {
                unpublished.push(path.clone());
            }
            if let Some(target) = target {
                if !target.is_absolute() || target == std::path::Path::new("/") {
                    return Err(
                        "filesystem isolated_paths target must be an absolute non-root path".into(),
                    );
                }
                targets.push((path.clone(), target));
            }
            isolated.push(path);
        }
        if isolated.is_empty() {
            return Err(
                "filesystem isolated_paths must contain existing absolute non-root directories"
                    .into(),
            );
        }
        filesystem_config.isolated_paths = Some(isolated);
        filesystem_config.isolated_targets = targets;
        filesystem_config.unpublished_targets = unpublished
            .into_iter()
            .map(|path| filesystem_config.sandbox_target(&path).unwrap_or(path))
            .collect();
    }
    Ok(filesystem_config)
}
