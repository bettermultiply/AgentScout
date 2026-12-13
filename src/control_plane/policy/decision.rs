use serde::{Deserialize, Serialize};

use super::compile::PolicyMetric;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextField {
    UserTask,
    Branch,
    Workspace,
    Runtime,
    PolicyState,
    History,
    AuthoritySuffix,
    AuthorityOutcome,
    CandidateResults,
    Scheduling,
    HookCount,
    ActiveTime,
    ResourceCounters,
    ResultFacts,
    SemanticFacts,
    ActionCounts,
    ActionWrites,
    ActionReads,
    ActionNetAccesses,
    ToolLatency,
    InferenceLoad,
    InFlightInference,
    InFlightContent,
    ModelUsage,
    UnchangedOverlaps,
    ActionFreshness,
}

impl ContextField {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::UserTask => "user_task",
            Self::Branch => "branch",
            Self::Workspace => "workspace",
            Self::Runtime => "runtime",
            Self::PolicyState => "policy_state",
            Self::History => "history",
            Self::AuthoritySuffix => "authority_suffix",
            Self::AuthorityOutcome => "authority_outcome",
            Self::CandidateResults => "candidate_results",
            Self::Scheduling => "scheduling",
            Self::HookCount => "hook_count",
            Self::ActiveTime => "active_time",
            Self::ResourceCounters => "resource_counters",
            Self::ResultFacts => "result_facts",
            Self::SemanticFacts => "semantic_facts",
            Self::ActionCounts => "action_counts",
            Self::ActionWrites => "action_writes",
            Self::ActionReads => "action_reads",
            Self::ActionNetAccesses => "action_net_accesses",
            Self::ToolLatency => "tool_latency",
            Self::InferenceLoad => "inference_load",
            Self::InFlightInference => "in_flight_inference",
            Self::InFlightContent => "in_flight_content",
            Self::ModelUsage => "model_usage",
            Self::UnchangedOverlaps => "unchanged_overlaps",
            Self::ActionFreshness => "action_freshness",
        }
    }

    pub const fn input_path(self) -> &'static str {
        match self {
            Self::UserTask => "context.user_task",
            Self::Branch => "context.branch",
            Self::Workspace => "context.workspace",
            Self::Runtime => "context.runtime",
            Self::PolicyState => "context.policy_state",
            Self::History => "context.history",
            Self::AuthoritySuffix => "context.authority_suffix",
            Self::AuthorityOutcome => "context.authority_outcome",
            Self::CandidateResults => "context.candidate_results",
            Self::Scheduling => "context.scheduling",
            Self::HookCount => "context.hook_count",
            Self::ActiveTime => "context.active_time",
            Self::ResourceCounters => "context.resource_counters",
            Self::ResultFacts => "context.result_facts",
            Self::SemanticFacts => "context.semantic_facts",
            Self::ActionCounts => "context.action_counts",
            Self::ActionWrites => "context.action_writes",
            Self::ActionReads => "context.action_reads",
            Self::ActionNetAccesses => "context.action_net_accesses",
            Self::ToolLatency => "context.tool_latency",
            Self::InferenceLoad => "context.inference_load",
            Self::InFlightInference => "context.in_flight_inference",
            Self::InFlightContent => "context.in_flight_content",
            Self::ModelUsage => "context.model_usage",
            Self::UnchangedOverlaps => "context.unchanged_overlaps",
            Self::ActionFreshness => "context.action_freshness",
        }
    }

    pub fn parse_input(path: &str) -> Option<Self> {
        let key = path.strip_prefix("context.")?;
        Self::from_key(key)
    }

    pub fn from_key(key: &str) -> Option<Self> {
        match key {
            "user_task" => Some(Self::UserTask),
            "branch" => Some(Self::Branch),
            "workspace" => Some(Self::Workspace),
            "runtime" => Some(Self::Runtime),
            "policy_state" => Some(Self::PolicyState),
            "history" => Some(Self::History),
            "authority_suffix" => Some(Self::AuthoritySuffix),
            "authority_outcome" => Some(Self::AuthorityOutcome),
            "candidate_results" => Some(Self::CandidateResults),
            "scheduling" => Some(Self::Scheduling),
            "hook_count" => Some(Self::HookCount),
            "active_time" => Some(Self::ActiveTime),
            "resource_counters" => Some(Self::ResourceCounters),
            "result_facts" => Some(Self::ResultFacts),
            "semantic_facts" => Some(Self::SemanticFacts),
            "action_counts" => Some(Self::ActionCounts),
            "action_writes" => Some(Self::ActionWrites),
            "action_reads" => Some(Self::ActionReads),
            "action_net_accesses" => Some(Self::ActionNetAccesses),
            "tool_latency" => Some(Self::ToolLatency),
            "inference_load" => Some(Self::InferenceLoad),
            "in_flight_inference" => Some(Self::InFlightInference),
            "in_flight_content" => Some(Self::InFlightContent),
            "model_usage" => Some(Self::ModelUsage),
            "unchanged_overlaps" => Some(Self::UnchangedOverlaps),
            "action_freshness" => Some(Self::ActionFreshness),
            _ => None,
        }
    }

    pub const fn from_metric(metric: PolicyMetric) -> Self {
        match metric {
            PolicyMetric::ActionCounts => Self::ActionCounts,
            PolicyMetric::ActionWrites => Self::ActionWrites,
            PolicyMetric::ActionReads => Self::ActionReads,
            PolicyMetric::ActionNetAccesses => Self::ActionNetAccesses,
            PolicyMetric::ToolLatency => Self::ToolLatency,
            PolicyMetric::InferenceLoad => Self::InferenceLoad,
        }
    }

    pub const fn is_metric(self) -> bool {
        matches!(
            self,
            Self::ActionCounts
                | Self::ActionWrites
                | Self::ActionReads
                | Self::ActionNetAccesses
                | Self::ToolLatency
                | Self::InferenceLoad
        )
    }

    pub const fn required_metrics(self) -> &'static [PolicyMetric] {
        match self {
            Self::ActionCounts => &[PolicyMetric::ActionCounts],
            Self::ActionWrites => &[PolicyMetric::ActionWrites],
            Self::ActionReads => &[PolicyMetric::ActionReads],
            Self::ActionFreshness => &[PolicyMetric::ActionReads, PolicyMetric::ActionWrites],
            Self::ActionNetAccesses => &[PolicyMetric::ActionNetAccesses],
            Self::ToolLatency => &[PolicyMetric::ToolLatency],
            Self::InferenceLoad => &[PolicyMetric::InferenceLoad],
            _ => &[],
        }
    }

    pub const fn is_per_branch_in_dispose(self) -> bool {
        matches!(
            self,
            Self::ActionWrites
                | Self::ActionReads
                | Self::UnchangedOverlaps
                | Self::ActionFreshness
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Decision {
    #[serde(rename = "admit.check")]
    AdmitCheck,
    #[serde(rename = "select")]
    Select,
    #[serde(rename = "rebalance")]
    Rebalance,
    #[serde(rename = "extent")]
    Extent,
    #[serde(rename = "predict")]
    Predict,
    #[serde(rename = "launch")]
    Launch,
    #[serde(rename = "effect")]
    Effect,
    #[serde(rename = "match")]
    Match,
    #[serde(rename = "dispose")]
    Dispose,
    #[serde(rename = "on_task_end")]
    OnTaskEnd,
}

impl Decision {
    pub const GLOBAL: [Self; 2] = [Self::Select, Self::Rebalance];
    pub const LOCAL: [Self; 6] = [
        Self::Launch,
        Self::Predict,
        Self::Extent,
        Self::Effect,
        Self::Match,
        Self::Dispose,
    ];
    pub const INSTRUMENTATION: [Self; 3] = [Self::AdmitCheck, Self::Extent, Self::Effect];

    pub(super) fn route(self, rule_name: Option<&str>) -> String {
        match rule_name {
            Some(name) => format!("{name}/{}", self.as_str()),
            None => self.as_str().into(),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::AdmitCheck => "admit.check",
            Self::Select => "select",
            Self::Rebalance => "rebalance",
            Self::Extent => "extent",
            Self::Predict => "predict",
            Self::Launch => "launch",
            Self::Effect => "effect",
            Self::Match => "match",
            Self::Dispose => "dispose",
            Self::OnTaskEnd => "on_task_end",
        }
    }

    pub(super) fn canonical_function(self) -> &'static str {
        match self {
            Self::AdmitCheck => "admit",
            other => other.as_str(),
        }
    }

    pub const fn required_subject_fields(self) -> &'static [&'static str] {
        match self {
            Self::AdmitCheck => &["op", "context"],
            Self::Select => &["pending_chances", "context"],
            Self::Rebalance => &["active", "paused", "context"],
            Self::Extent => &["progress", "context"],
            Self::Predict => &["chance", "assumption_set", "context"],
            Self::Launch => &["chance", "authority", "candidates", "context"],
            Self::Effect => &["effect", "context"],
            Self::Match => &["proposal", "evidence", "context"],
            Self::Dispose => &["parent_branch_id", "candidates", "context"],
            Self::OnTaskEnd => &["task", "authority_actions", "speculations", "meta"],
        }
    }

    pub const fn default_context_fields(self) -> &'static [ContextField] {
        use ContextField::*;
        match self {
            Self::AdmitCheck => &[UserTask, Branch, Runtime, PolicyState],
            Self::Select => &[Branch, Scheduling, PolicyState],
            Self::Rebalance => &[Branch, Scheduling, PolicyState],
            Self::Extent => &[Branch, PolicyState],
            Self::Predict => &[UserTask, Branch, Workspace, Runtime, PolicyState],
            Self::Launch => &[Branch, PolicyState],
            Self::Effect => &[UserTask, Branch, Runtime, PolicyState],
            Self::Match => &[UserTask, Branch, Workspace, PolicyState],
            Self::Dispose => &[UserTask, Workspace, PolicyState],
            Self::OnTaskEnd => &[],
        }
    }

    pub const fn allowed_optional_context_fields(self) -> &'static [ContextField] {
        use ContextField::*;
        match self {
            Self::AdmitCheck => &[
                History,
                ActionCounts,
                ActionWrites,
                ActionReads,
                ActionNetAccesses,
                ToolLatency,
                InferenceLoad,
                InFlightInference,
                InFlightContent,
                ModelUsage,
            ],
            Self::Select => &[
                UserTask,
                ActionCounts,
                ActionWrites,
                ActionReads,
                ActionNetAccesses,
                ToolLatency,
                InferenceLoad,
                ModelUsage,
            ],
            Self::Rebalance => &[
                UserTask,
                ActionCounts,
                ActionWrites,
                ActionReads,
                ActionNetAccesses,
                ToolLatency,
                InferenceLoad,
                ModelUsage,
            ],
            Self::Extent => &[
                UserTask,
                HookCount,
                ActiveTime,
                ResourceCounters,
                ResultFacts,
                SemanticFacts,
                ActionCounts,
                ActionWrites,
                ActionReads,
                ActionNetAccesses,
                ToolLatency,
                InferenceLoad,
                ModelUsage,
            ],
            Self::Predict => &[
                History,
                Scheduling,
                ActionCounts,
                ActionWrites,
                ActionReads,
                ActionNetAccesses,
                ToolLatency,
                InferenceLoad,
                InFlightInference,
                InFlightContent,
                ModelUsage,
            ],
            Self::Launch => &[Scheduling, UserTask, ToolLatency, InferenceLoad, ModelUsage],
            Self::Effect => &[
                History,
                ActionCounts,
                ActionWrites,
                ActionReads,
                ActionNetAccesses,
            ],
            Self::Match => &[
                AuthoritySuffix,
                AuthorityOutcome,
                CandidateResults,
                History,
                ActionWrites,
                ActionReads,
                UnchangedOverlaps,
                ActionFreshness,
            ],
            Self::Dispose => &[
                AuthoritySuffix,
                AuthorityOutcome,
                History,
                ActionWrites,
                ActionReads,
                UnchangedOverlaps,
                ActionFreshness,
            ],
            Self::OnTaskEnd => &[],
        }
    }

    pub const fn scoped_context_fields(self) -> &'static [&'static str] {
        match self {
            Self::AdmitCheck => &[],
            Self::Predict => &[
                "observation",
                "task_id",
                "active_branches",
                "authority_active_tools",
                "is_authority",
                "runtime_backends",
                "task_branches",
                "steps_completed",
            ],
            Self::Match => &[
                "operation_id",
                "authority",
                "candidate",
                "sibling_candidate_count",
                "authority_observations",
            ],
            Self::Dispose => &["authority_observations"],
            _ => &[],
        }
    }

    pub fn allows_optional_field(self, field: ContextField) -> bool {
        self.allowed_optional_context_fields().contains(&field)
    }

    pub const ALL: [Self; 10] = [
        Self::AdmitCheck,
        Self::Select,
        Self::Rebalance,
        Self::Extent,
        Self::Predict,
        Self::Launch,
        Self::Effect,
        Self::Match,
        Self::Dispose,
        Self::OnTaskEnd,
    ];

    pub fn has_default_field(self, field: ContextField) -> bool {
        self.default_context_fields().contains(&field)
    }

    pub fn allows_param(self, param: &str) -> bool {
        if matches!(param, "policy_config" | "capabilities") {
            return true;
        }
        if param != "context" && self.required_subject_fields().contains(&param) {
            return true;
        }
        if self.scoped_context_fields().contains(&param) {
            return true;
        }
        ContextField::from_key(param)
            .is_some_and(|field| self.has_default_field(field) || self.allows_optional_field(field))
    }

    pub fn allowed_param_names(self) -> std::collections::BTreeSet<&'static str> {
        let mut names = std::collections::BTreeSet::from(["policy_config", "capabilities"]);
        for &f in self.required_subject_fields() {
            if f != "context" {
                names.insert(f);
            }
        }
        for &f in self.default_context_fields() {
            names.insert(f.as_str());
        }
        for &f in self.allowed_optional_context_fields() {
            names.insert(f.as_str());
        }
        for &f in self.scoped_context_fields() {
            names.insert(f);
        }
        names
    }
}
