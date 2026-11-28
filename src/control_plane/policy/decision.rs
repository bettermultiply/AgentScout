
use serde::{Deserialize, Serialize};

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
}

impl Decision {
    pub const GLOBAL: [Self; 2] = [Self::Select, Self::Rebalance];
    pub const LOCAL: [Self; 6] = [Self::Launch, Self::Predict, Self::Extent, Self::Effect, Self::Match, Self::Dispose];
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
        }
    }

    pub(super) fn fields(self) -> (&'static [&'static str], &'static [&'static str]) {
        match self {
            Self::AdmitCheck => (&["op", "state", "contract_context"], &[]),
            Self::Select => (&["frontier_view", "scheduling_context"], &[]),
            Self::Rebalance => (&["active_view", "paused_view", "scheduling_context"], &[]),
            Self::Extent => (&["process_state"], &[]),
            Self::Predict => (
                &[
                    "chance_context",
                    "process_context",
                    "assumption_set",
                    "capability_context",
                ],
                &["history"],
            ),
            Self::Launch => (
                &["chance_context", "authority_state", "candidate_view"],
                &["scheduling_context"],
            ),
            Self::Effect => (&["effect_descriptor", "context"], &[]),
            Self::Match => (&["proposal", "evidence", "match_context"], &["outcome"]),
            Self::Dispose => (&["branch", "resolution", "context"], &[]),
        }
    }
}
