
mod compile;
mod decision;
mod engine;
mod provider;
mod validation;
mod worker;
pub use provider::ModelProviderProcess;

pub(crate) use compile::{EffectMode, ExactMatch, Launch, LaunchMode};
pub use compile::{CompiledPolicy, PolicyMetric, PolicyModelGrant, PolicyRecord};
pub use decision::Decision;
pub use engine::{ModelCapability, PolicyEngine};

const MAX_BYTES: usize = 1024 * 1024;
const MAX_MESSAGE_BYTES: usize = 8 * 1024 * 1024;
const MAX_FILES: usize = 128;
const RUNNER: &str = include_str!("runner.py");
