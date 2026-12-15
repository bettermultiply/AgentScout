
use std::{error::Error, sync::Arc};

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
                (
                    RuntimeCapabilities::default(),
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
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Config {
        state_directory: std::path::PathBuf,
    }
    let config: Config = serde_json::from_value(config.clone())?;
    Ok(FilesystemConfig::new(config.state_directory))
}
