use std::sync::Arc;

use serde::Deserialize;

use super::backend::{Backend, BackendError};
use crate::protocol::contract::RuntimeCapabilities;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackendInterface {
    Environment,
    Filesystem,
    Network,
}

/// An implementation declaration and an instance constructor. Resolving a
/// declaration must not start or capture a running backend instance.
pub struct BackendImplementation {
    pub interfaces: Vec<BackendInterface>,
    pub capabilities: RuntimeCapabilities,
    pub create: Arc<dyn Fn() -> Result<Arc<dyn Backend>, BackendError> + Send + Sync>,
}

#[derive(Clone, Debug, Default)]
pub struct BackendVerification {
    pub interface_checks: Vec<BackendInterface>,
    pub capabilities: Option<RuntimeCapabilities>,
    pub error: Option<String>,
}

struct BackendRegistration {
    id: String,
    implementation: BackendImplementation,
    verification: BackendVerification,
}

#[derive(Default)]
pub struct BackendRegistry {
    entries: Vec<BackendRegistration>,
}

impl BackendRegistry {
    fn entry(&self, id: &str) -> Option<&BackendRegistration> {
        self.entries.iter().find(|entry| entry.id == id)
    }

    pub fn ids(&self) -> impl Iterator<Item = &str> {
        self.entries.iter().map(|entry| entry.id.as_str())
    }

    pub fn declared_capabilities(&self, id: &str) -> Option<&RuntimeCapabilities> {
        Some(&self.entry(id)?.implementation.capabilities)
    }

    pub fn verification(&self, id: &str) -> Option<&BackendVerification> {
        Some(&self.entry(id)?.verification)
    }

    pub fn instantiate(&self, id: &str) -> Result<Arc<dyn Backend>, BackendError> {
        (self.registered(id)?.implementation.create)()
    }

    pub fn require_interface(
        &self,
        id: &str,
        interface: BackendInterface,
    ) -> Result<(), BackendError> {
        Self::check_interface(id, &self.registered(id)?.implementation, interface)
    }

    fn registered(&self, id: &str) -> Result<&BackendRegistration, BackendError> {
        self.entry(id)
            .ok_or_else(|| BackendError::new(format!("unknown Runtime Backend {id}")))
    }
    pub fn register(
        &mut self,
        id: &str,
        implementation: BackendImplementation,
        required: &[BackendInterface],
    ) -> Result<(), BackendError> {
        if id.trim().is_empty() || self.entry(id).is_some() {
            return Err(BackendError::new(format!(
                "empty or duplicate Runtime Backend id {id:?}"
            )));
        }
        for interface in required {
            Self::check_interface(id, &implementation, *interface)?;
        }
        self.entries.push(BackendRegistration {
            id: id.to_owned(),
            verification: BackendVerification {
                interface_checks: required.to_vec(),
                capabilities: None,
                error: None,
            },
            implementation,
        });
        Ok(())
    }

    fn check_interface(
        id: &str,
        implementation: &BackendImplementation,
        interface: BackendInterface,
    ) -> Result<(), BackendError> {
        if implementation.interfaces.contains(&interface) {
            Ok(())
        } else {
            Err(BackendError::new(format!(
                "Runtime Backend {id} is missing the {interface:?} interface"
            )))
        }
    }
}
