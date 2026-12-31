
mod acceptance;
pub(crate) mod evidence;
mod actions;
mod candidates;
mod chances;
#[cfg(test)]
mod cleanup_tests;
mod commands;
pub(crate) mod conflict;
mod messages;
#[cfg(test)]
pub(crate) use messages::delivery_tests::lazy_tool_reuse_tree;
mod metrics;
mod task;
pub(crate) use task::summarize_task_end_field;
mod settlement;
mod transcripts;
mod tree;

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::observation::ObservationContent;

use crate::control_plane::gateway::agent::protocol::{
    ActionKind, ActionStatus, AgentCommand, AgentMessage, BeforeActionRequest, BlockedReason,
    BranchRole, CommandOperation, CommandStatus,
};

use crate::control_plane::policy::{Launch, LaunchMode};

use acceptance::{AcceptanceStage, PendingAcceptance};
pub use acceptance::{
    AcceptanceKind, AcceptanceRequest, BranchDispositionOutcome, DispositionIntent, MatchOutcome,
    NotifiedResult, OutputPosition, PartialDisposition, PostPromoteFollowup, ToolReuse, ToolReuseSource, ValidationOutcome, YieldOptions,
    ValidationVerdict,
};

pub use actions::{BeforeActionOutcome, ControlActions, ControlOperation, ControlResult, MidInferenceAdmitOutcome, ToolPending};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BranchStatus {
    Running,
    Blocked(BlockedReason),
    Finished,
    Promoting,
    Promoted,
    Discarded,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum CleanupState {
    #[default]
    NotNeeded,
    Pending,
    Done,
    Failed,
}

impl BranchStatus {
    pub fn status_fields(self) -> (&'static str, Option<BlockedReason>) {
        match self {
            Self::Running => ("running", None),
            Self::Blocked(reason) => ("blocked", Some(reason)),
            Self::Finished => ("finished", None),
            Self::Promoting => ("promoting", None),
            Self::Promoted => ("promoted", None),
            Self::Discarded => ("discarded", None),
        }
    }

    pub fn is_live_candidate(self) -> bool {
        matches!(
            self,
            Self::Running | Self::Blocked(_) | Self::Finished
        )
    }

    pub fn is_decidable(self) -> bool {
        matches!(
            self,
            Self::Running | Self::Finished | Self::Blocked(BlockedReason::EffectGate | BlockedReason::EffectWriteHeld | BlockedReason::ExtentReached)
        )
    }

    pub fn is_live_authority(self) -> bool {
        matches!(self, Self::Running | Self::Promoted | Self::Blocked(_))
    }

    pub fn is_discarded(self) -> bool {
        self == Self::Discarded
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChanceStage {
    Pending,
    Running,
    Resolving,
    Accepted(String),
    Discarded(DiscardedReason),
}

impl ChanceStage {
    pub fn is_terminal(&self) -> bool {
        matches!(self, Self::Accepted(_) | Self::Discarded(_))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiscardedReason {
    MatchRejected,
    NotSelected,
    AncestorInvalidated,
    BudgetExhausted,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum AuthorityState {
    #[default]
    NotRequested,
    Fetching,
    Arrived,
    Unavailable,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InFlightProgress {
    pub output_chars: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<u64>,
    pub approx_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_names: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub toolcall: Option<String>,
    #[serde(default)]
    pub source_truncated: bool,
    pub updated_at_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionRecord {
    pub action_kind: ActionKind,
    pub name: String,
    #[serde(default)]
    pub arguments: Option<Value>,
    pub parent_action_id: Option<String>,
    #[serde(default)]
    pub started_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress: Option<InFlightProgress>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct DeferredAdmit {
    pub request: crate::control_plane::gateway::agent::protocol::BeforeActionRequest,
    pub recheck_at_ms: u64,
    pub remaining: u8,
    pub admitted: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ObservedEffect {
    pub branch_id: String,
    pub action_id: String,
    pub tool: String,
    pub arguments: Value,
    pub result: Value,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct PendingDeferredFork {
    pub rule_name: String,
    pub action_kind: ActionKind,
    pub name: String,
    pub arguments: Value,
    pub checkpoint: Option<Value>,
    pub timestamp_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct SessionReusableTool {
    pub branch_id: String,
    pub action_id: String,
    #[serde(default)]
    pub started_at_ms: Option<u64>,
    pub tool_name: String,
    pub arguments: Value,
    pub exit_code: Option<i64>,
    pub is_error: bool,
    pub output_text: String,
    pub source_truncated: bool,
    pub preview_truncated: bool,
    pub truncated: bool,
    pub action_reads: Value,
    #[serde(skip)]
    pub read_paths: BTreeSet<String>,
    #[serde(skip)]
    pub read_dirs: BTreeSet<String>,
    #[serde(skip)]
    pub reads_incomplete: bool,
}

impl SessionReusableTool {
    fn conflicts_with(&self, writes: &BTreeSet<String>, truncated: bool) -> bool {
        truncated || (!writes.is_empty() && self.reads_incomplete)
            || conflict::paths_overlap(&self.read_paths, writes)
            || conflict::dir_listings_overlap(&self.read_dirs, writes)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct PendingToolReuse {
    pub parent_branch_id: String,
    pub model_action_id: String,
    pub tool_calls: Vec<Value>,
    #[serde(default)]
    pub claimed_targets: BTreeSet<String>,
    #[serde(default)]
    pub evaluated_candidates: BTreeSet<String>,
    #[serde(default)]
    pub session_matched: bool,
    #[serde(default)]
    pub release_needed: bool,
}

impl PendingToolReuse {
    fn owns(&self, chance: &ChanceRecord) -> bool {
        self.parent_branch_id == chance.parent_branch_id && self.model_action_id == chance.operation_id
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct ActionFinishedFact {
    pub action_id: String,
    pub action_kind: ActionKind,
    pub status: ActionStatus,
    pub timestamp_ms: u64,
    #[serde(default)]
    pub started_at_ms: Option<u64>,
    pub result: Option<Value>,
    pub evidence: Option<Value>,
    pub tool_calls: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<UsageTotals>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum AgentExecutionState {
    #[default]
    Unknown,
    StartRequested,
    Running,
    Stopped,
    Released,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeExecutionState {
    #[default]
    Unknown,
    EnvironmentRequested,
    Ready,
    PromotionRequested,
    Promoted,
    CleanupRequested,
    Cleaned,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct BlockedAction {
    pub action_id: String,
    pub action_kind: ActionKind,
    pub name: String,
    pub arguments: Value,
    pub reason: BlockedReason,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct BranchProgress {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    action_writes: Option<Box<metrics::ActionWrites>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    action_reads: Option<Box<metrics::ActionReads>>,
    action_net_accesses: Option<Box<metrics::ActionNetAccesses>>,
    pub steps_completed: usize,
    pub round_open: bool,
    pub hook_count: usize,
    pub model_inferences: usize,
    pub tool_executions: usize,
    pub failed_tools: usize,
    pub started_at_ms: u64,
    pub parent_steps_completed: usize,
    pub tool_counts: BTreeMap<String, (usize, usize)>,
    pub recent_actions: Vec<Value>,
    pub last_action: Option<Value>,
    pub completed_tools: Vec<Value>,
    #[serde(skip)]
    pub pending_hooks: BTreeSet<String>,
    #[serde(skip)]
    pub blocked_action: Option<BlockedAction>,
}

impl BranchProgress {
    fn close_round(&mut self) {
        self.steps_completed += usize::from(std::mem::take(&mut self.round_open));
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MountSpec {
    pub target: String,
    pub publish: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct UnclosedAncestorWrites {
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub published: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub ephemeral: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ephemeral_read_tainted: bool,
}

impl UnclosedAncestorWrites {
    pub(crate) fn has_paths_or_truncated(&self) -> bool {
        !self.published.is_empty() || !self.ephemeral.is_empty() || self.truncated
    }

    pub(crate) fn extend(&mut self, other: &Self) {
        self.published.extend(other.published.iter().cloned());
        self.ephemeral.extend(other.ephemeral.iter().cloned());
        self.truncated |= other.truncated;
        self.ephemeral_read_tainted |= other.ephemeral_read_tainted;
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BranchRecord {
    #[serde(default)]
    pub(crate) progress: BranchProgress,
    #[serde(default)]
    pub(crate) version: u64,
    #[serde(default)]
    pub(crate) prediction_version: u64,
    pub(crate) branch_id: String,
    #[serde(default)]
    pub(crate) environment_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) parent_branch_id: Option<String>,
    pub(crate) role: BranchRole,
    pub(crate) status: BranchStatus,
    #[serde(default)]
    pub(crate) generation: u64,
    #[serde(default)]
    pub(crate) execution_position: ExecutionPosition,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) chance_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) predict_chance_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rule_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) proposal_id: Option<String>,
    /// 这个 Branch 当前携带的未确认前提（含祖先路径上尚未确认的前提）；前提被验证确认后立即移除。
    #[serde(default)]
    pub(crate) assumption_set: Vec<Assumption>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) env_fork_started_at_ms: Option<u64>,
    #[serde(default)]
    pub(crate) unclosed_ancestor_writes: UnclosedAncestorWrites,
    #[serde(default)]
    pub(crate) yielded_action_ids: BTreeSet<String>,
    #[serde(default)]
    pub(crate) yielded_files: BTreeSet<String>,
    #[serde(default)]
    pub(crate) reused_source_actions: BTreeSet<String>,
    #[serde(default)]
    pub(crate) yielded: bool,
    #[serde(default)]
    pub(crate) reattached: bool,
    #[serde(default)]
    pub(crate) survive_promotion: bool,
    #[serde(default)]
    pub(crate) preempted: bool,
    #[serde(default)]
    pub(crate) startup_deadline: Option<u64>,
    #[serde(default)]
    pub(crate) cleanup_state: CleanupState,
    #[serde(default)]
    pub(crate) execution_state: BranchExecutionState,
    #[serde(skip)]
    pub(crate) cleanup_attempts: u8,
    #[serde(skip)]
    pub(crate) active_actions: BTreeMap<String, ActionRecord>,
    #[serde(skip)]
    pub(crate) action_facts: BTreeMap<String, ActionFinishedFact>,
    #[serde(skip)]
    pub(crate) speculation: Option<SpeculationRecord>,
    #[serde(skip)]
    pub(crate) model_usage: Vec<ModelUsageFact>,
    #[serde(default)]
    pub(crate) usage_totals: UsageTotals,
    #[serde(skip)]
    pub(crate) tool_finished_at_ms: BTreeMap<String, u64>,
    #[serde(skip)]
    pub(crate) policy_state: serde_json::Map<String, Value>,
    #[serde(skip)]
    pub(super) candidate_policy_keys: BTreeSet<String>,
    #[serde(skip)]
    pub(super) synced_authority_actions: BTreeSet<(String, String)>,
    pub(crate) yielded_results: Vec<Value>,
    #[serde(skip)]
    pub(crate) yield_boundary_results: Option<BTreeSet<String>>,
    #[serde(skip)]
    deferred_validation: Option<actions::DeferredValidation>,
    #[serde(skip)]
    cached_match: Option<actions::CachedMatch>,
}

impl BranchRecord {
    pub(super) fn is_pending_candidate(&self) -> bool {
        self.role == BranchRole::Candidate && self.status.is_live_candidate() && self.chance_id.is_some()
    }

    pub(crate) fn is_decidable(&self) -> bool {
        self.execution_state.agent != AgentExecutionState::StartRequested
            && (self.status.is_decidable() || (self.preempted && self.status.is_live_candidate()))
    }

    pub(crate) fn is_rebalanceable_active(&self) -> bool {
        self.is_pending_candidate()
            && !self.preempted
            && self.execution_state.agent != AgentExecutionState::StartRequested
            && self.status != BranchStatus::Blocked(BlockedReason::Rebalanced)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ExecutionPosition {
    pub sequence: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation_id: Option<String>,
    #[serde(default)]
    pub transcript_index: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Assumption {
    pub chance_id: String,
    pub proposal_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProposalRecord {
    pub proposal_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rule_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payload: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_chance_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provenance: Option<Value>,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub model_options: Value,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChanceRecord {
    #[serde(default)]
    pub(crate) version: u64,
    pub chance_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rule_name: Option<String>,
    pub parent_branch_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_chance_id: Option<String>,
    pub operation_id: String,
    pub tool_name: String,
    pub arguments: Value,
    #[serde(default)]
    pub(crate) tool_calls: Vec<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoint: Option<Value>,
    pub stage: ChanceStage,
    pub authority: AuthorityState,
    pub proposals: Vec<ProposalRecord>,
    pub branch_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authority_outcome: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authority_evidence: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speculation_started_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) validation_id: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speculation_kind: Option<ActionKind>,
    #[serde(default)]
    pub(crate) tool_continuation_pending: bool,
    #[serde(default)]
    pub(crate) continuation_released_by_yield: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch_epoch: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) base_mark_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) deferred_fork_env_id: Option<String>,
    #[serde(default)]
    pub(crate) deferred_forked: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) wait: Option<ChanceWait>,
    #[serde(default)]
    pub(crate) lazy_evaluated_candidates: BTreeSet<String>,
    #[serde(skip)]
    pub(crate) timing: ChanceTiming,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ChanceWait {
    requested_at: u64,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct ChanceTiming {
    pub admitted_at: Option<std::time::Instant>,
    pub admit_stall_ms: Option<u64>,
    pub resolve_wait_started: Option<std::time::Instant>,
    pub resolve_stall_ms: Option<u64>,
    pub released_by_branch_id: Option<String>,
    pub not_selected_settled: bool,
}

impl PartialEq for ChanceTiming {
    fn eq(&self, _other: &Self) -> bool {
        true
    }
}

impl Eq for ChanceTiming {}

impl ChanceTiming {
    pub(crate) fn admitted(now: std::time::Instant) -> Self {
        Self {
            admitted_at: Some(now),
            ..Default::default()
        }
    }

    pub(crate) fn finish_admit_wait(&mut self, now: std::time::Instant) {
        if self.admit_stall_ms.is_none()
            && let Some(admitted_at) = self.admitted_at
        {
            self.admit_stall_ms = u64::try_from(now.saturating_duration_since(admitted_at).as_millis()).ok();
        }
    }

    pub(crate) fn begin_resolve_wait(&mut self, now: std::time::Instant) {
        if self.resolve_wait_started.is_none() && self.resolve_stall_ms.is_none() {
            self.resolve_wait_started = Some(now);
        }
    }

    pub(crate) fn finish_resolve_wait(&mut self, now: std::time::Instant, released_by: Option<&str>) {
        if let Some(started) = self.resolve_wait_started.take()
            && let Ok(elapsed) = u64::try_from(now.saturating_duration_since(started).as_millis())
        {
            self.resolve_stall_ms = Some(self.resolve_stall_ms.unwrap_or(0).saturating_add(elapsed));
        }
        if self.released_by_branch_id.is_none() {
            self.released_by_branch_id = released_by.map(str::to_owned);
        }
    }

    pub(crate) fn total_authority_overhead_ms(&self) -> Option<u64> {
        match (self.admit_stall_ms, self.resolve_stall_ms) {
            (Some(admit), Some(resolve)) => Some(admit.saturating_add(resolve)),
            (Some(admit), None) => Some(admit),
            (None, Some(resolve)) => Some(resolve),
            (None, None) => None,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub(crate) struct CandidateTiming {
    pub first_action_startup_ms: Option<u64>,
    pub stall_started: Option<std::time::Instant>,
    pub stall_ms: u64,
}

impl PartialEq for CandidateTiming {
    fn eq(&self, _other: &Self) -> bool {
        true
    }
}

impl Eq for CandidateTiming {}

impl CandidateTiming {
    pub(crate) fn begin_stall(&mut self, now: std::time::Instant) {
        if self.stall_started.is_none() {
            self.stall_started = Some(now);
        }
    }

    pub(crate) fn end_stall(&mut self, now: std::time::Instant) {
        if let Some(started) = self.stall_started.take()
            && let Ok(elapsed) = u64::try_from(now.saturating_duration_since(started).as_millis())
        {
            self.stall_ms = self.stall_ms.saturating_add(elapsed);
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SpeculationRecord {
    pub started_at_ms: u64,
    pub kind: Option<ActionKind>,
    pub settled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub validation_duration_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reused_tool_duration_ms: Option<u64>,
    #[serde(skip)]
    pub timing: CandidateTiming,
}

impl SpeculationRecord {
    pub(crate) fn record_validation_duration(&mut self, duration_ms: Option<u64>) {
        if let Some(ms) = duration_ms {
            self.validation_duration_ms = Some(self.validation_duration_ms.unwrap_or(0).saturating_add(ms));
        }
    }

    pub(crate) fn record_reused_tool_duration(&mut self, duration_ms: u64) {
        self.reused_tool_duration_ms = Some(self.reused_tool_duration_ms.unwrap_or(0).saturating_add(duration_ms));
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct UsageTotals {
    pub calls: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub total_tokens: u64,
    pub cost_usd: f64,
    pub cost_missing_calls: u64,
}

impl UsageTotals {
    pub fn from_raw(usage: &Value) -> Self {
        let (input, output) = (usage["input"].as_u64().unwrap_or(0), usage["output"].as_u64().unwrap_or(0));
        let (cache_read, cache_write) = (usage["cacheRead"].as_u64().unwrap_or(0), usage["cacheWrite"].as_u64().unwrap_or(0));
        let total = usage["totalTokens"].as_u64().filter(|&v| v > 0)
            .unwrap_or_else(|| input.saturating_add(output).saturating_add(cache_read).saturating_add(cache_write));
        let cost = usage["cost"]["total"].as_f64().filter(|c| c.is_finite());
        Self {
            calls: 1, input_tokens: input, output_tokens: output,
            cache_read_tokens: cache_read, cache_write_tokens: cache_write, total_tokens: total,
            cost_usd: cost.unwrap_or(0.0), cost_missing_calls: u64::from(cost.is_none()),
        }
    }

    pub fn add_assign(&mut self, other: &Self) {
        self.calls = self.calls.saturating_add(other.calls);
        self.input_tokens = self.input_tokens.saturating_add(other.input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(other.output_tokens);
        self.cache_read_tokens = self.cache_read_tokens.saturating_add(other.cache_read_tokens);
        self.cache_write_tokens = self.cache_write_tokens.saturating_add(other.cache_write_tokens);
        self.total_tokens = self.total_tokens.saturating_add(other.total_tokens);
        self.cost_usd += other.cost_usd;
        self.cost_missing_calls = self.cost_missing_calls.saturating_add(other.cost_missing_calls);
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TreeUsageTotals {
    pub total: UsageTotals,
    pub authority: UsageTotals,
    pub speculative: UsageTotals,
    pub policy: UsageTotals,
    pub speculative_discarded: UsageTotals,
}

impl TreeUsageTotals {
    pub fn is_empty(&self) -> bool { self.total.calls == 0 }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct ModelUsageFact {
    #[serde(default)]
    pub action_id: Option<String>,
    pub model: String,
    pub started_at_ms: u64,
    pub finished_at_ms: u64,
    pub duration_ms: Option<u64>,
    #[serde(default)]
    pub tokens_used: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<UsageTotals>,
    pub cost: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct BranchExecutionState {
    pub agent: AgentExecutionState,
    pub runtime: RuntimeExecutionState,
    #[serde(default)]
    pub turn_active: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SpeculativeTree {
    #[serde(skip)]
    pub(crate) task_end_trace: Option<task::TaskEndTrace>,
    agent_id: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) metrics: Vec<crate::control_plane::policy::PolicyMetric>,
    #[serde(skip)]
    pub(crate) ignore_globs: Vec<String>,
    #[serde(default)]
    pub(crate) session_tool_reuse_enabled: bool,
    #[serde(default)]
    execution_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    run_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) history_root_branch_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) authority_branch_id: Option<String>,
    pub(crate) branches: BTreeMap<String, BranchRecord>,
    #[serde(default)]
    pub(crate) chances: BTreeMap<String, ChanceRecord>,
    #[serde(default)]
    pub(crate) task_branches: Vec<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    capability_view: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    local_policy_digest: Option<String>,
    #[serde(default)]
    local_policy_rules: BTreeMap<String, Launch>,
    #[serde(default)]
    pending_commands: BTreeMap<String, PendingCommand>,
    #[serde(default)]
    queued_prompts: VecDeque<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) isolated_mounts: Vec<MountSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) workspace_path: Option<PathBuf>,
    #[serde(default)]
    pub(crate) workspace_root: PathBuf,
    #[serde(default)]
    completed_work: BTreeMap<u64, [u8; 32]>,
    #[serde(default)]
    pending_work: BTreeMap<u64, actions::PendingWork>,
    #[serde(default)]
    pending_acceptance: Option<PendingAcceptance>,
    #[serde(default)]
    retained_source_environments: BTreeSet<String>,
    // The Authority model request remains parked until completed candidate results are settled.
    #[serde(default)]
    pending_model_admission: Option<(String, String, BeforeActionRequest)>,
    #[serde(default)]
    pub(crate) pending_tool_reuse: BTreeMap<String, PendingToolReuse>,
    #[serde(skip)]
    pub(crate) session_reusable_tools: VecDeque<SessionReusableTool>,
    #[serde(default)]
    capability_revision: u64,
    #[serde(default)]
    authority_version: u64,
    #[serde(default)]
    candidate_version: u64,
    #[serde(default)]
    next_work: u64,
    #[serde(default = "first_id")]
    next_chance: u64,
    #[serde(default)]
    epoch: u64,
    #[serde(default)]
    select_epoch: Option<u64>,
    #[serde(skip)]
    pub(crate) rebalance_disabled: bool,
    #[serde(skip)]
    pub(crate) dispose_gather: BTreeMap<String, crate::control_plane::policy::DisposeGather>,
    #[serde(skip)]
    pub(crate) has_global_dispose: bool,
    #[serde(skip)]
    pub(crate) rule_order: BTreeMap<String, usize>,
    #[serde(skip)]
    pub(super) pending_post_promote: BTreeMap<String, Vec<PostPromoteFollowup>>,
    #[serde(skip)]
    pub(crate) retired_yield_parents: Vec<String>,
    rebalance_epoch: Option<u64>,
    #[serde(skip)]
    task: task::TaskLifecycle,
    #[serde(default = "first_id")]
    next_generation: u64,
    #[serde(default = "first_id")]
    next_command_id: u64,
    #[serde(skip)]
    pending_events: Vec<TreeEvent>,
    #[serde(skip)]
    pending_records: Vec<Value>,
    #[serde(default)]
    transcripts: transcripts::Transcripts,
    #[serde(default)]
    pub(crate) agent_launch: Option<crate::protocol::contract::AgentLaunch>,
    #[serde(default, skip_serializing_if = "metrics::RuntimeMetrics::is_empty")]
    runtime_metrics: metrics::RuntimeMetrics,
    #[serde(default, skip_serializing_if = "TreeUsageTotals::is_empty")]
    pub(crate) tree_usage: TreeUsageTotals,
    #[serde(skip)]
    pub(super) deferred_admits: BTreeMap<(String, String), DeferredAdmit>,
    #[serde(skip)]
    pub(super) pending_deferred_forks: BTreeMap<(String, String), PendingDeferredFork>,
    #[serde(skip)]
    pub(super) pending_effect_observations: Vec<ObservedEffect>,
    #[serde(skip)]
    pub(super) pending_establishments: Vec<AgentCommand>,
}

impl SpeculativeTree {
    pub fn new(agent_id: String) -> Self {
        Self {
            agent_id,
            task_end_trace: None,
            metrics: Vec::new(),
            ignore_globs: Vec::new(),
            session_tool_reuse_enabled: false,
            execution_id: String::new(),
            run_id: None,
            history_root_branch_id: None,
            authority_branch_id: None,
            branches: BTreeMap::new(),
            chances: BTreeMap::new(),
            task_branches: Vec::new(),
            capability_view: None,
            local_policy_digest: None,
            local_policy_rules: BTreeMap::new(),
            pending_commands: BTreeMap::new(),
            queued_prompts: VecDeque::new(),
            isolated_mounts: Vec::new(),
            workspace_root: PathBuf::new(),
            workspace_path: None,
            completed_work: BTreeMap::new(),
            pending_work: BTreeMap::new(),
            pending_acceptance: None,
            retained_source_environments: BTreeSet::new(),
            pending_model_admission: None,
            pending_tool_reuse: BTreeMap::new(),
            session_reusable_tools: VecDeque::new(),
            capability_revision: 0,
            authority_version: 0,
            candidate_version: 0,
            next_work: 1,
            next_chance: 1,
            epoch: 0,
            select_epoch: None,
            rebalance_disabled: false,
            dispose_gather: BTreeMap::new(),
            has_global_dispose: false,
            rule_order: BTreeMap::new(),
            pending_post_promote: BTreeMap::new(),
            retired_yield_parents: Vec::new(),
            rebalance_epoch: None,
            task: Default::default(),
            next_generation: 1,
            next_command_id: 1,
            pending_events: Vec::new(),
            pending_records: Vec::new(),
            transcripts: Default::default(),
            agent_launch: None,
            runtime_metrics: metrics::RuntimeMetrics::default(),
            tree_usage: TreeUsageTotals::default(),
            deferred_admits: BTreeMap::new(),
            pending_deferred_forks: BTreeMap::new(),
            pending_effect_observations: Vec::new(),
            pending_establishments: Vec::new(),
        }
    }

    pub fn record_policy_model_usage(&mut self, usage: &Value) {
        let delta = UsageTotals::from_raw(usage);
        self.tree_usage.policy.add_assign(&delta);
        self.tree_usage.total.add_assign(&delta);
    }

    pub(crate) fn tool_latency_json(&self) -> Value {
        self.runtime_metrics.tool_latency.to_json()
    }

    pub(crate) fn inference_load_json(&self, now_ms: u64) -> Value {
        let active = self.branches.values().flat_map(|branch| {
            branch.active_actions.values().filter_map(|action| {
                if action.action_kind != ActionKind::ModelInference || action.started_at_ms.is_none() {
                    return None;
                }
                let model = action
                    .arguments
                    .as_ref()
                    .and_then(|args| args.get("model"))
                    .and_then(Value::as_str)
                    .unwrap_or("unknown");
                Some((model, action.started_at_ms))
            })
        });
        self.runtime_metrics.inference_load.to_json(active, now_ms)
    }

    pub fn bind_capabilities(&mut self, capabilities: Value) {
        self.capability_revision = self
            .capability_revision
            .checked_add(1)
            .expect("Capability revision exhausted");
        self.capability_view = Some(capabilities);
    }

    pub(crate) fn bind_local_policy(&mut self, digest: impl Into<String>, rules: BTreeMap<String, Launch>) {
        self.local_policy_digest = Some(digest.into());
        self.local_policy_rules = rules;
    }

    pub fn active_branch_ids(&self) -> BTreeSet<String> {
        let Some(root) = self.authority_branch_id.as_deref() else {
            return BTreeSet::new();
        };
        let mut ids = BTreeSet::from([root.to_string()]);
        let mut changed = true;
        while changed {
            changed = false;
            for branch in self.branches.values() {
                if branch
                    .parent_branch_id
                    .as_deref()
                    .is_some_and(|parent| ids.contains(parent))
                    && ids.insert(branch.branch_id.clone())
                {
                    changed = true;
                }
            }
        }
        ids
    }

    pub fn active_branches(&self) -> Vec<&BranchRecord> {
        let ids = self.active_branch_ids();
        self.branches
            .values()
            .filter(|branch| ids.contains(&branch.branch_id))
            .collect()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct PendingCommand {
    branch_id: String,
    operation: CommandOperation,
    operation_id: Option<String>,
    generation: u64,
    deadline_at: u64,
}

fn advance_version(version: &mut u64) {
    *version = version.checked_add(1).expect("State version exhausted");
}

const COMMAND_TIMEOUT_MS: u64 = 120_000;

fn operation_name(operation: CommandOperation) -> &'static str {
    match operation {
        CommandOperation::PrepareAcceptance => "prepare_acceptance",
        CommandOperation::CancelAcceptance => "cancel_acceptance",
        CommandOperation::Abort => "abort",
        CommandOperation::Promote => "promote",
        CommandOperation::ResolvePending => "resolve",
        CommandOperation::DeliverResults => "deliver-results",
        CommandOperation::Discard => "discard",
        CommandOperation::Cleanup => "cleanup",
    }
}

fn invalid_input(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn first_id() -> u64 {
    1
}

// Keep lifecycle changes and tool outcomes ordered with the observations they accompany.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum TreeEvent {
    Observation(ObservationContent),
    FullPromotion { branch_id: String },
    SessionInterrupted {
        branch_id: Option<String>,
        reason: &'static str,
    },
    AuthorityToolOutcome {
        branch_id: String,
        action_id: String,
        evidence: Value,
    },
}
