
mod compile;
pub(crate) mod contract;
mod decision;
mod engine;
mod record;
mod validation;
mod worker;

pub(crate) use compile::{ActionIoScope, DisposeGather, EffectMode, ExactMatch, Launch, LaunchMode, ToolEffectRules, path_matches_any_glob};
pub use compile::{CompiledPolicy, PolicyMetric, PolicyModelGrant, PolicyRecord};
pub use decision::{ContextField, Decision};
pub use engine::{ModelCapability, PolicyEngine};

const MAX_BYTES: usize = 1024 * 1024;
pub(crate) const MAX_MESSAGE_BYTES: usize = 8 * 1024 * 1024;
const MAX_FILES: usize = 128;
const RUNNER: &str = include_str!("runner.py");
