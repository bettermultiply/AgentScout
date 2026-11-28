use super::*;
use crate::protocol::contract::{Acceptance, PartResult, PartSelection, PathScope};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolReuse {
    pub source_action_id: String,
    pub target_action_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_action_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arguments: Option<serde_json::Map<String, Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_position: Option<OutputPosition>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutputPosition {
    Before,
    After,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PartialDisposition {
    pub selection: PartialSelection,
    pub notification: Option<String>,
    pub reuse: Option<Vec<ToolReuse>>,
}

impl PartialDisposition {
    pub fn results(&self) -> Option<&[NotifiedResult]> {
        match &self.selection {
            PartialSelection::Results { results } => Some(results),
            PartialSelection::Scopes { .. } => None,
        }
    }

    pub fn ledger(&self, intent: &str) -> Value {
        let mut part = serde_json::json!(self.selection);
        part["intent"] = serde_json::json!(intent);
        if let PartialSelection::Scopes { .. } = self.selection
            && let Some(notification) = &self.notification
        {
            part["notification"] = serde_json::json!(notification);
        }
        if let Some(reuse) = &self.reuse {
            part["reuse_tool_result"] = serde_json::json!(reuse);
        }
        part
    }

    pub fn runtime_selection(&self) -> PartSelection {
        match &self.selection {
            PartialSelection::Results { results } => PartSelection::Results {
                results: results
                    .iter()
                    .map(|result| PartResult {
                        id: result.id.clone(),
                        files: result.files.clone(),
                    })
                    .collect(),
            },
            PartialSelection::Scopes { scopes } => PartSelection::Scopes(scopes.clone()),
        }
    }
}

// This is the resolved policy payload, after dependency inference and path normalization.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum PartialSelection {
    Results { results: Vec<NotifiedResult> },
    Scopes { scopes: Vec<PathScope> },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotifiedResult {
    pub id: String,
    pub files: Vec<String>,
    pub notification: String,
}

#[derive(Serialize)]
pub struct ValidationOutcome {
    pub compatible: bool,
    pub verdict: ValidationVerdict,
    pub validated_at_ms: Option<u64>,
    pub intent: DispositionIntent,
    pub audit: Option<Value>,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub enum ValidationVerdict {
    Wait,
    Discard,
    Indeterminate,
    Other(String),
}

impl From<&str> for ValidationVerdict {
    fn from(verdict: &str) -> Self {
        match verdict {
            "wait" => Self::Wait,
            "discard" => Self::Discard,
            "indeterminate" => Self::Indeterminate,
            _ => Self::Other(verdict.to_owned()),
        }
    }
}

impl ValidationVerdict {
    pub fn as_str(&self) -> &str {
        match self {
            Self::Wait => "wait",
            Self::Discard => "discard",
            Self::Indeterminate => "indeterminate",
            Self::Other(verdict) => verdict,
        }
    }
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub enum DispositionIntent {
    Promote { notification: Option<String> },
    Salvage(PartialDisposition),
    Yield(PartialDisposition),
    Wait,
    Discard,
    LegacyPromote { notification: Option<String> },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum AcceptanceKind {
    Full,
    Part(PartialDisposition),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValidationRecord {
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
    pub(super) record: ValidationRecord,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Promotion {
    Legacy(Box<ValidationRecord>),
    Suspended(Box<AcceptanceRequest>),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct PendingAcceptance {
    pub(super) branch_id: String,
    pub(super) interrupted: bool,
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
