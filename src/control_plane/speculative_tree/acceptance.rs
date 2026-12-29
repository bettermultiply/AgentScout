use super::*;
use crate::protocol::contract::{Acceptance, PartResult, PartSelection};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolReuse {
    pub sources: Vec<ToolReuseSource>,
    pub target_action_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_action_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arguments: Option<serde_json::Map<String, Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_position: Option<OutputPosition>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub derived_output: Option<DerivedOutput>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub enum DerivedOutput {
    Text(String),
    Structured { text: String, #[serde(default)] is_error: bool, #[serde(default)] exit_code: Option<i32> },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolReuseSource {
    pub action_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch_id: Option<String>,
}

impl ToolReuse {
    pub(crate) fn source_ids<'a>(&'a self, candidate: &'a str) -> impl Iterator<Item = (&'a str, &'a str)> {
        self.sources.iter().map(move |source| {
            (source.branch_id.as_deref().unwrap_or(candidate), source.action_id.as_str())
        })
    }

    pub(crate) fn valid_sources(&self, candidate: &str) -> bool {
        if self.sources.is_empty()
            || self.sources.iter().any(|source| source.branch_id.as_deref().is_some_and(|id| id.trim().is_empty()))
        {
            return false;
        }
        let mut seen = BTreeSet::new();
        self.source_ids(candidate).all(|(branch, action)| {
            !action.trim().is_empty() && seen.insert((branch, action))
        }) && !seen.is_empty()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutputPosition {
    Before,
    After,
    Pipe,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PartialDisposition {
    pub results: Vec<NotifiedResult>,
    pub reuse: Option<Vec<ToolReuse>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_output: Option<Value>,
}

impl PartialDisposition {
    pub fn ledger(&self, intent: &str) -> Value {
        let mut part = serde_json::json!({"intent": intent, "results": self.results});
        if let Some(reuse) = &self.reuse {
            part["reuse_tool_result"] = serde_json::json!(reuse);
        }
        if let Some(model_output) = &self.model_output {
            part["model_output"] = model_output.clone();
        }
        part
    }

    pub fn runtime_selection(&self) -> PartSelection {
        PartSelection {
            results: self.results.iter().map(|result| PartResult {
                id: result.id.clone(),
                files: result.files.clone(),
            }).collect(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotifiedResult {
    pub id: String,
    pub files: Vec<String>,
    pub notification: String,
    #[serde(default)]
    pub include_assistant_text: bool,
    #[serde(default)]
    pub include_thinking: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MatchOutcome {
    pub verdict: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reusable_tools: Vec<Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub salvageable_results: Vec<Value>,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub details: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audit: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub validated_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub validation_duration_ms: Option<u64>,
}

impl MatchOutcome {
    pub(crate) fn failed(error: String) -> Self {
        Self {
            verdict: "incompatible".into(),
            reusable_tools: Vec::new(), salvageable_results: Vec::new(), details: Value::Null,
            audit: None, policy_error: Some(error), validated_at_ms: None, validation_duration_ms: None,
        }
    }
}

#[derive(Serialize)]
pub struct BranchDispositionOutcome {
    pub branch_id: String,
    pub outcome: ValidationOutcome,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PostPromoteFollowup {
    pub branch_id: String,
    pub validation_id: u64,
    pub part: PartialDisposition,
}

#[derive(Serialize)]
pub struct ValidationOutcome {
    pub compatible: bool,
    pub verdict: ValidationVerdict,
    pub validated_at_ms: Option<u64>,
    pub validation_duration_ms: Option<u64>,
    pub intent: DispositionIntent,
    pub audit: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy_error: Option<String>,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub enum ValidationVerdict {
    Wait,
    Discard,
    Other(String),
}

impl From<&str> for ValidationVerdict {
    fn from(verdict: &str) -> Self {
        match verdict {
            "wait" => Self::Wait,
            "discard" => Self::Discard,
            _ => Self::Other(verdict.to_owned()),
        }
    }
}

impl ValidationVerdict {
    pub fn as_str(&self) -> &str {
        match self {
            Self::Wait => "wait",
            Self::Discard => "discard",
            Self::Other(verdict) => verdict,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum DispositionIntent {
    Promote { notification: Option<String> },
    Salvage(PartialDisposition),
    Yield(PartialDisposition, YieldOptions),
    Wait,
    Discard { notification: Option<String> },
}

impl Serialize for DispositionIntent {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where S: serde::Serializer {
        let value = match self {
            Self::Promote { notification } => serde_json::json!({"Promote": {"notification": notification}}),
            Self::Salvage(part) => serde_json::json!({"Salvage": part}),
            Self::Yield(part, options) => serde_json::json!({"Yield": {"part": part, "options": options}}),
            Self::Wait => serde_json::json!("Wait"),
            Self::Discard { notification: None } => serde_json::json!("Discard"),
            Self::Discard { notification: Some(notification) } => serde_json::json!({"Discard": {"notification": notification}}),
        };
        value.serialize(serializer)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct YieldOptions {
    pub model: Option<String>,
    pub thinking: Option<String>,
    pub candidate_guidance: Option<String>,
    pub survive_promotion: bool,
    pub authority_results: Vec<NotifiedResult>,
    #[serde(default)]
    pub candidate_policy_state: serde_json::Map<String, serde_json::Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum AcceptanceKind {
    Full,
    Part(PartialDisposition),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValidationRecord {
    pub(super) validation_id: u64,
    pub(super) branch_id: String,
    pub(super) hypothesis: Option<Value>,
    pub(super) verdict: String,
    pub(super) policy_error: Option<String>,
    pub(super) accepted: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) notification: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcceptanceRequest {
    pub kind: AcceptanceKind,
    pub(super) previous_status: BranchStatus,
    pub(super) keep_candidate: bool,
    pub(super) record: ValidationRecord,
    #[serde(default)]
    pub(super) yield_options: YieldOptions,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct PendingAcceptance {
    pub(super) branch_id: String,
    pub(super) interrupted: bool,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub(super) reuse_source_branches: BTreeSet<String>,
    pub(super) stage: AcceptanceStage,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) enum AcceptanceStage {
    Parking {
        request: Box<AcceptanceRequest>,
        acknowledged: bool,
    },
    Suspending(Box<AcceptanceRequest>),
    Preparing {
        request: Box<AcceptanceRequest>,
        acknowledged: bool,
    },
    Applying,
    Committing {
        outcome: Acceptance,
        kept_source_environment: bool,
        previous_status: BranchStatus,
        accepted: bool,
        yielded: Option<PartialDisposition>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        reuse: Vec<ToolReuse>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model_output: Option<Value>,
        validation_id: u64,
        #[serde(default)]
        yield_options: YieldOptions,
    },
    ResumingTarget {
        parent_branch_id: String,
    },
}

impl PendingAcceptance {
    pub(super) fn request(&self) -> Option<&AcceptanceRequest> {
        match &self.stage {
            AcceptanceStage::Parking { request, .. }
            | AcceptanceStage::Suspending(request)
            | AcceptanceStage::Preparing { request, .. } => Some(request),
            _ => None,
        }
    }
}
