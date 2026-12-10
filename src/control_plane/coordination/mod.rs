mod context;
#[cfg(test)]
pub(crate) use context::extract_authority_suffix;
mod controller;
pub mod execution;
pub(crate) mod interaction;
pub mod resume;
pub mod session;

#[cfg(test)]
mod tests;

pub use crate::control_plane::speculative_tree::{
    ControlActions, ControlOperation, ControlResult, ToolPending,
};
pub use controller::SpeculationCoordinator;

use std::io;

use serde_json::{Value, json};

use crate::control_plane::gateway::agent::protocol::{
    AgentCommand, AgentMessage,
};
use crate::control_plane::gateway::runtime::Runtime;
use crate::control_plane::policy::{CompiledPolicy, Decision, PolicyEngine};
use crate::control_plane::speculative_tree::{
    BranchStatus, ProposalRecord, RuntimeExecutionState, SpeculativeTree,
};
use crate::protocol::contract::{Operation, RuntimeCapabilities};
