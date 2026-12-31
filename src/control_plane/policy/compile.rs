use std::collections::{BTreeMap, BTreeSet};
use std::{
    borrow::Cow,
    env, fs::File, io, path::{Path, PathBuf}, sync::Arc, time::Instant,
};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::decision::{ContextField, Decision};
use super::engine::PolicyEngine;
use super::validation::{
    invalid, open_source, parse_yaml_value, read_limited, require, source_path, validate_binding,
    validate_model_grant,
};
use super::worker::Worker;
use crate::control_plane::gateway::agent::protocol::ActionKind;
use crate::protocol::contract::{DomainEffectRules, EffectProtection};
pub(crate) use crate::protocol::contract::EffectMode;
use super::{MAX_BYTES, MAX_FILES, RUNNER};

pub(super) fn builtin_sources() -> BTreeMap<String, String> {
    include!(concat!(env!("OUT_DIR"), "/policy_sources.rs"))
}

pub(super) fn reserve_builtin_path(path: &str) -> io::Result<()> {
    let root = path.split('/').next().unwrap_or_default();
    require(!matches!(root, "ascout_policy" | "ascout_policy.py"), "source shadows the built-in ascout_policy package")
}

pub(super) const CANDIDATE_FIELDS: [&str; 3] = ["model", "thinking", "candidate_guidance"];

type Parameters = BTreeMap<String, Value>;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Binding {
    AdmitCheck(PythonBinding),
    OnTaskEnd(PythonBinding),
    Select(SelectBinding),
    Rebalance(RebalanceBinding),
    Launch(LaunchBinding),
    Predict(PredictBinding),
    Extent(ExtentBinding),
    Effect(EffectBinding),
    Match(MatchBinding),
    Dispose(DisposeBinding),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ActionIoScope {
    SinceChance,
    Full,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct PythonBinding {
    pub(super) file: String,
    pub(super) function: String,
    #[serde(default)]
    pub(super) policy_config: Parameters,
    #[serde(default)]
    pub(super) inputs: Vec<String>,
    #[serde(default)]
    pub(super) history: Option<HistoryInput>,
    #[serde(default)]
    pub(super) action_io_scope: Option<ActionIoScope>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct WithPython<T> {
    #[serde(flatten)]
    pub(super) python: PythonBinding,
    #[serde(flatten)]
    pub(super) options: T,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub(super) enum SelectBinding {
    Builtin { max_active_candidates: usize, #[serde(default)] order: Option<SelectOrder> },
    Python(WithPython<SelectLimit>),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SelectLimit {
    max_active_candidates: Option<usize>,
}

impl SelectBinding {
    pub(super) fn max_active_candidates(&self) -> Option<usize> {
        match self {
            Self::Builtin { max_active_candidates, .. } => Some(*max_active_candidates),
            Self::Python(binding) => binding.options.max_active_candidates,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub(super) enum RebalanceBinding {
    Disabled(Disabled),
    Python(PythonBinding),
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(try_from = "bool", into = "bool")]
pub(super) struct Disabled;

impl TryFrom<bool> for Disabled {
    type Error = &'static str;

    fn try_from(value: bool) -> Result<Self, Self::Error> {
        if value { Err("rebalance requires false or a Python function binding") } else { Ok(Self) }
    }
}

impl From<Disabled> for bool {
    fn from(_: Disabled) -> Self { false }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub(super) enum LaunchBinding {
    Mode(LaunchMode),
    Python(WithPython<LaunchOptions>),
}

impl Default for LaunchBinding {
    fn default() -> Self { Self::Mode(LaunchMode::Eager) }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct LaunchOptions {
    #[serde(default)]
    independent: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub(super) enum PredictBinding {
    Draft { draft: Value },
    Python(WithPython<PredictOptions>),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct PredictOptions {
    #[serde(default)]
    pub(super) defaults: Parameters,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub(super) enum ExtentBinding {
    Builtin(ExtentLimits),
    Python(WithPython<ExtentLimits>),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ExtentLimits {
    pub(super) max_steps: Option<u64>,
    pub(super) stop_at: Option<ActionKind>,
}

impl ExtentBinding {
    pub(super) fn limits(&self) -> &ExtentLimits {
        match self {
            Self::Builtin(limits) => limits,
            Self::Python(binding) => &binding.options,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub(super) enum EffectBinding {
    Mode(EffectMode),
    Builtin(EffectOptions),
    Python(WithPython<EffectOptions>),
}

impl Default for EffectBinding {
    fn default() -> Self { Self::Builtin(EffectOptions::default()) }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct EffectOptions {
    #[serde(default)]
    pub(super) tools: BTreeMap<String, EffectMode>,
    pub(super) default: Option<EffectMode>,
    pub(super) fs_write: Option<EffectMode>,
    pub(super) net_access: Option<crate::protocol::contract::DomainEffect>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct ToolEffectRules {
    pub tools: BTreeMap<String, EffectMode>,
    pub default: EffectMode,
    pub custom: bool,
    pub block_detail: Option<&'static str>,
    pub eec: bool,
}

impl EffectOptions {
    fn domains(&self) -> DomainEffectRules {
        DomainEffectRules { fs_write: self.fs_write, net_access: self.net_access.clone() }
    }

    fn tools(&self, custom: bool, fallback: EffectMode, isolated_writes: bool, protection: EffectProtection) -> ToolEffectRules {
        let write = self.fs_write.unwrap_or(EffectMode::Allow);
        let net = self.net_access.as_ref().map_or(EffectMode::Allow, |rule| rule.upper_bound());
        let simulate = self.net_access.as_ref().is_some_and(|rule| rule.contains(EffectMode::Simulate));
        let block_detail = if !protection.eec && simulate {
            Some("simulate: Runtime effect simulation unavailable")
        } else if !protection.fs_intercept && write > EffectMode::Allow {
            Some("Runtime filesystem interception unavailable")
        } else if !protection.net_intercept && net > EffectMode::Allow {
            Some("Runtime network interception unavailable")
        } else if isolated_writes && !protection.fs_cow {
            Some("Runtime filesystem COW isolation unavailable")
        } else {
            None
        };
        ToolEffectRules { tools: self.tools.clone(), default: self.default.unwrap_or(fallback), custom, block_detail, eec: protection.eec }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub(super) enum MatchBinding {
    Exact { exact: ExactMatch },
    Python(WithPython<MatchOptions>),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct MatchOptions {
    pub(super) outcome: Option<String>,
    #[serde(default)]
    pub(super) session_tool_reuse: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum DisposeGather {
    #[default]
    Immediate,
    All,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum DisposeMode {
    #[default]
    PromoteOrDiscard,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct DisposeModeBinding {
    #[serde(default)]
    pub(super) mode: DisposeMode,
    #[serde(default)]
    pub(super) gather: DisposeGather,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct DisposePythonBinding {
    #[serde(flatten)]
    pub(super) python: PythonBinding,
    #[serde(default)]
    pub(super) gather: DisposeGather,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub(super) enum DisposeBinding {
    Mode(DisposeMode),
    ModeWithOptions(DisposeModeBinding),
    Python(DisposePythonBinding),
}

impl DisposeBinding {
    pub(super) fn gather(&self) -> DisposeGather {
        match self {
            Self::Mode(_) => DisposeGather::Immediate,
            Self::ModeWithOptions(binding) => binding.gather,
            Self::Python(binding) => binding.gather,
        }
    }

    pub(super) fn is_builtin(&self) -> bool {
        matches!(self, Self::Mode(_) | Self::ModeWithOptions(_))
    }
}

impl Default for DisposeBinding {
    fn default() -> Self { Self::Mode(DisposeMode::PromoteOrDiscard) }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum LaunchMode {
    Eager,
    Lazy,
    Absent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub(crate) enum Launch {
    Builtin(LaunchMode),
    Custom(bool),
}

impl Default for Launch {
    fn default() -> Self { Self::Custom(false) }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ExactMatch {
    ToolCalls,
    ToolOutput,
}

impl ExactMatch {
    pub(crate) fn evaluate(
        self,
        payload: &Value,
        candidate_calls: &Value,
        outcome: &Value,
        evidence: &Value,
        authority_calls: &Value,
        action_failed: bool,
    ) -> Value {
        let failed = action_failed || [evidence, outcome].into_iter().any(|value| value["is_error"] == true);
        let matches = if failed {
            false
        } else {
            match self {
                Self::ToolCalls => {
                    let expected = if payload.is_null() { candidate_calls } else {
                        payload.get("tool_calls").unwrap_or(payload)
                    };
                    let actual = [outcome.get("tool_calls"), evidence.get("tool_calls"), Some(authority_calls)]
                        .into_iter().flatten().find(|calls| !calls.is_null()).unwrap_or(&Value::Null);
                    !expected.is_null() && !actual.is_null() && expected.as_array().zip(actual.as_array()).is_some_and(|(expected, actual)| {
                        expected.len() == actual.len() && expected.iter().zip(actual).all(|(left, right)| {
                            left["name"].as_str().is_some() && left["name"] == right["name"]
                                && left.get("arguments").is_some_and(|args| right.get("arguments") == Some(args))
                        })
                    })
                }
                Self::ToolOutput => {
                    let actual = [evidence.get("payload"), outcome.get("payload"), Some(outcome)]
                        .into_iter().flatten().find(|value| !value.is_null());
                    actual.filter(|_| !payload.is_null()).is_some_and(|actual| payload == actual)
                }
            }
        };
        json!({"verdict": if matches { "compatible" } else { "incompatible" }})
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SelectOrder {
    #[default]
    ShallowestFirst,
    Fifo,
}

impl SelectOrder {
    pub(crate) fn select<T>(self, mut frontier: Vec<(usize, T)>, slots: usize) -> impl Iterator<Item = T> {
        if matches!(self, Self::ShallowestFirst) {
            frontier.sort_by_key(|(depth, _)| *depth);
        }
        frontier.into_iter().take(slots).map(|(_, id)| id)
    }
}

impl Binding {
    pub(super) fn python(&self) -> Option<&PythonBinding> {
        match self {
            Self::OnTaskEnd(python) | Self::AdmitCheck(python) | Self::Rebalance(RebalanceBinding::Python(python)) => Some(python),
            Self::Dispose(DisposeBinding::Python(binding)) => Some(&binding.python),
            Self::Select(SelectBinding::Python(binding)) => Some(&binding.python),
            Self::Launch(LaunchBinding::Python(binding)) => Some(&binding.python),
            Self::Predict(PredictBinding::Python(binding)) => Some(&binding.python),
            Self::Extent(ExtentBinding::Python(binding)) => Some(&binding.python),
            Self::Effect(EffectBinding::Python(binding)) => Some(&binding.python),
            Self::Match(MatchBinding::Python(binding)) => Some(&binding.python),
            _ => None,
        }
    }

    fn python_mut(&mut self) -> Option<&mut PythonBinding> {
        match self {
            Self::OnTaskEnd(python) | Self::AdmitCheck(python) | Self::Rebalance(RebalanceBinding::Python(python)) => Some(python),
            Self::Dispose(DisposeBinding::Python(binding)) => Some(&mut binding.python),
            Self::Select(SelectBinding::Python(binding)) => Some(&mut binding.python),
            Self::Launch(LaunchBinding::Python(binding)) => Some(&mut binding.python),
            Self::Predict(PredictBinding::Python(binding)) => Some(&mut binding.python),
            Self::Extent(ExtentBinding::Python(binding)) => Some(&mut binding.python),
            Self::Effect(EffectBinding::Python(binding)) => Some(&mut binding.python),
            Self::Match(MatchBinding::Python(binding)) => Some(&mut binding.python),
            _ => None,
        }
    }

    pub(super) fn inputs(&self) -> &[String] {
        self.python().map_or(&[], |python| &python.inputs)
    }

    fn parameters(&self) -> Parameters {
        match self {
            Self::Predict(PredictBinding::Draft { draft }) => Parameters::from([("draft".into(), draft.clone())]),
            Self::Extent(extent) => {
                let limits = extent.limits();
                Parameters::from([
                    ("max_steps".into(), json!(limits.max_steps)),
                    ("stop_at".into(), json!(limits.stop_at)),
                    ("policy_config".into(), self.python().map_or_else(|| json!({}), |python| json!(python.policy_config))),
                ])
            }
            Self::Select(SelectBinding::Builtin { max_active_candidates, order }) => Parameters::from([
                ("max_active_candidates".into(), json!(max_active_candidates)),
                ("order".into(), json!(order.unwrap_or_default())),
            ]),
            Self::Select(SelectBinding::Python(binding)) if let Some(max) = binding.options.max_active_candidates => Parameters::from([
                ("max_active_candidates".into(), json!(max)),
                ("policy_config".into(), json!(binding.python.policy_config)),
            ]),
            _ => self.python().map_or_else(Parameters::new, |python| python.policy_config.clone()),
        }
    }

    fn apply_parameters(&mut self, parameters: &Parameters) -> io::Result<()> {
        match self {
            Self::Select(SelectBinding::Builtin { max_active_candidates, order }) => {
                if let Some(max) = parameters.get("max_active_candidates") {
                    *max_active_candidates = serde_json::from_value(max.clone())?;
                }
                if let Some(saved) = parameters.get("order") {
                    *order = Some(serde_json::from_value(saved.clone())?);
                }
            }
            Self::Select(SelectBinding::Python(binding)) if let (Some(max), Some(config)) =
                (parameters.get("max_active_candidates"), parameters.get("policy_config")) => {
                binding.options.max_active_candidates = Some(serde_json::from_value(max.clone())?);
                binding.python.policy_config = serde_json::from_value(config.clone())?;
            }
            Self::Predict(PredictBinding::Draft { draft }) => {
                if let Some(saved) = parameters.get("draft").filter(|_| parameters.len() == 1) {
                    draft.clone_from(saved);
                } else {
                    require(parameters.is_empty(), "invalid saved draft parameters")?;
                }
            }
            Self::Extent(extent) => {
                let (limits, python) = match extent {
                    ExtentBinding::Builtin(limits) => (limits, None),
                    ExtentBinding::Python(binding) => (&mut binding.options, Some(&mut binding.python)),
                };
                if let (Some(max), Some(stop), Some(config)) = (
                    parameters.get("max_steps"), parameters.get("stop_at"), parameters.get("policy_config"),
                ) {
                    limits.max_steps = serde_json::from_value(max.clone())?;
                    limits.stop_at = serde_json::from_value(stop.clone())?;
                    let config: Parameters = serde_json::from_value(config.clone())?;
                    if let Some(python) = python {
                        python.policy_config = config;
                    } else {
                        require(config.is_empty(), "declarative extent does not accept policy_config")?;
                    }
                } else if let Some(python) = python {
                    python.policy_config.clone_from(parameters);
                } else {
                    require(parameters.is_empty(), "invalid saved extent parameters")?;
                }
            }
            _ => {
                if let Some(python) = self.python_mut() {
                    python.policy_config.clone_from(parameters);
                }
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct HistoryInput {
    pub mode: String,
    pub max_entries: usize,
}

#[derive(Debug, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum RecordGrant {
    Enabled(bool),
    Directory { dir: PathBuf },
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Definition {
    pub(super) version: u32,
    pub(super) language: String,
    #[serde(default)]
    pub(super) runtime: Option<String>,
    #[serde(default)]
    pub(super) ignore_globs: Vec<String>,
    record: Option<RecordGrant>,
    on_task_end: Option<PythonBinding>,
    pub(super) select: SelectBinding,
    pub(super) effect: Option<EffectBinding>,
    pub(super) dispose: Option<DisposeBinding>,
    pub(super) rebalance: RebalanceBinding,
    pub(super) rules: Vec<RuleDefinition>,
    #[serde(default)]
    pub(super) requires: Requirements,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy_model_grant: Option<PolicyModelGrant>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PolicyMetric {
    ActionWrites,
    ActionReads,
    ActionNetAccesses,
    ToolLatency,
    InferenceLoad,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Requirements {
    #[serde(default)]
    pub(super) models: Vec<String>,
    #[serde(default)]
    pub(super) runtime_features: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RuleDefinition {
    pub(super) name: String,
    #[serde(default)]
    pub(super) admit: AdmitDefinition,
    #[serde(default)]
    pub(super) launch: LaunchBinding,
    pub(super) predict: PredictBinding,
    pub(super) extent: ExtentBinding,
    #[serde(default)]
    pub(super) effect: EffectBinding,
    pub(super) r#match: MatchBinding,
    #[serde(default)]
    pub(super) dispose: DisposeBinding,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub(super) enum AdmitDefinition {
    Builtin(AdmitFilters),
    Python(WithPython<AdmitFilters>),
}

impl Default for AdmitDefinition {
    fn default() -> Self { Self::Builtin(AdmitFilters::default()) }
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct AdmitFilters {
    #[serde(default)]
    pub(super) include: Vec<AdmitFilter>,
    #[serde(default)]
    pub(super) exclude: Vec<AdmitFilter>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
enum ToolNames { One(String), Many(Vec<String>) }

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct AdmitFilter {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    kind: Option<String>,
    #[serde(default, alias = "name", skip_serializing_if = "Option::is_none")]
    names: Option<ToolNames>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    max_depth: Option<u64>,
}

impl AdmitFilter {
    fn static_filter(&self) -> Value {
        let mut filter = json!(self);
        filter.as_object_mut().unwrap().remove("max_depth");
        filter
    }

    fn matches(&self, kind: ActionKind, name: &str, depth: usize) -> bool {
        let operation = if kind == ActionKind::ToolExecution { json!(name) } else { json!(kind) };
        self.kind.as_deref().is_none_or(|filter| operation == filter || kind == ActionKind::ToolExecution && filter == "tool")
            && self.names.as_ref().is_none_or(|names| match names {
                ToolNames::One(item) => item == name,
                ToolNames::Many(items) => items.iter().any(|item| item == name),
            })
            && self.max_depth.is_none_or(|limit| (depth as u64) < limit)
    }

    fn valid(&self) -> bool {
        let nonblank = |value: &String| !value.trim().is_empty();
        self.kind.as_ref().is_none_or(nonblank)
            && self.names.as_ref().is_none_or(|names| match names {
                ToolNames::One(name) => nonblank(name),
                ToolNames::Many(names) => names.iter().all(nonblank),
            })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Rule {
    pub(super) name: String,
    pub(super) include: Vec<AdmitFilter>,
    pub(super) exclude: Vec<AdmitFilter>,
    pub(super) decisions: BTreeMap<Decision, Binding>,
}

impl Rule {
    fn effect(&self) -> (Cow<'_, EffectOptions>, bool) {
        effect_options(self.decisions.get(&Decision::Effect))
    }
}

fn effect_options(binding: Option<&Binding>) -> (Cow<'_, EffectOptions>, bool) {
    match binding {
        Some(Binding::Effect(EffectBinding::Mode(mode))) => (Cow::Owned(EffectOptions { default: Some(*mode), ..EffectOptions::default() }), false),
        Some(Binding::Effect(EffectBinding::Builtin(options))) => (Cow::Borrowed(options), false),
        Some(Binding::Effect(EffectBinding::Python(binding))) => (Cow::Borrowed(&binding.options), true),
        _ => (Cow::Owned(EffectOptions::default()), false),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PolicyModelGrant {
    pub decisions: Vec<Decision>,
    pub models: Vec<String>,
    #[serde(default)]
    pub embed_models: Vec<String>,
    pub max_requests: usize,
    pub timeout_ms: u64,
    #[serde(default)]
    pub max_prompt_bytes: Option<usize>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct PolicyRecord {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<std::path::PathBuf>,
    parameters: BTreeMap<String, BTreeMap<String, Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    record_dir: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    launch_modes: BTreeMap<String, LaunchMode>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    rebalance_disabled: bool,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    effects: BTreeMap<String, EffectRecord>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    exact_matches: BTreeMap<String, ExactMatch>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    predict_defaults: BTreeMap<String, BTreeMap<String, Value>>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    dispose_modes: BTreeMap<String, SavedDisposeMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    global_dispose_mode: Option<SavedDisposeMode>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum SavedDisposeMode {
    PromoteOrDiscard,
    Custom,
}

#[derive(Debug, Serialize, Deserialize)]
struct EffectRecord {
    #[serde(flatten)]
    options: EffectOptions,
    custom: bool,
}

impl PolicyRecord {
    pub fn read(run_dir: &std::path::Path) -> io::Result<Option<Self>> {
        let bytes = match std::fs::read(run_dir.join("policy.json")) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        Ok(Some(serde_json::from_slice(&bytes)?))
    }

    pub(crate) fn save(&self, run_dir: &std::path::Path) -> io::Result<()> {
        use std::io::Write;
        let mut file = tempfile::NamedTempFile::new_in(run_dir)?;
        file.write_all(&serde_json::to_vec_pretty(self)?)?;
        file.persist(run_dir.join("policy.json")).map_err(|error| error.error)?;
        Ok(())
    }
}

fn policy_name(source: &std::path::Path) -> io::Result<String> {
    let dir = source.parent().and_then(std::path::Path::file_name).and_then(|name| name.to_str())
        .ok_or_else(|| invalid("missing Policy name"))?;
    let file = source.file_name().and_then(|name| name.to_str())
        .ok_or_else(|| invalid("missing Policy filename"))?;
    if file == "policy.yaml" {
        return Ok(dir.to_owned());
    }
    let stem = source.file_stem().and_then(|name| name.to_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| invalid("missing Policy variant name"))?;
    Ok(format!("{dir}/{stem}"))
}

#[derive(Debug, Clone, Serialize)]
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CompiledPolicy {
    // Provenance comes from the same compile-time reads and stays outside the Decision digest.
    pub(super) source: std::path::PathBuf,
    pub(super) definition: String,
    pub(super) runtime_config_path: Option<std::path::PathBuf>,
    pub(super) version: u32,
    pub(super) python: String,
    pub(super) files: BTreeMap<String, String>,
    // Built-ins travel with the compiled program to the Policy workers.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(super) builtin_files: BTreeMap<String, String>,
    #[serde(default)]
    pub(super) runtime: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub metrics: Vec<PolicyMetric>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ignore_globs: Vec<String>,
    pub(super) decisions: BTreeMap<Decision, Binding>,
    pub(super) rules: Vec<Rule>,
    pub(super) requires: Requirements,
    pub(super) digest: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) record_dir: Option<PathBuf>,
    #[serde(skip)]
    pub(super) run_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) policy_model_grant: Option<PolicyModelGrant>,
}

impl CompiledPolicy {
    pub(crate) fn record(&self, selected: &std::path::Path) -> io::Result<PolicyRecord> {
        Ok(PolicyRecord {
            name: policy_name(selected)?,
            source: Some(self.source.clone()),
            record_dir: self.record_dir.clone(),
            parameters: self.bindings().map(|(name, decision, binding)|
                (decision.route(name), binding.parameters())).collect(),
            launch_modes: self.rules.iter().filter_map(|rule| match &rule.decisions[&Decision::Launch] {
                Binding::Launch(LaunchBinding::Mode(mode)) => Some((rule.name.clone(), *mode)),
                _ => None,
            }).collect(),
            rebalance_disabled: !self.rebalance_enabled(),
            effects: self.rules.iter().map(|rule| {
                let (options, custom) = rule.effect();
                let options = options.into_owned();
                (rule.name.clone(), EffectRecord { options, custom })
            }).collect(),
            exact_matches: self.rules.iter().filter_map(|rule| match &rule.decisions[&Decision::Match] {
                Binding::Match(MatchBinding::Exact { exact }) => Some((rule.name.clone(), *exact)),
                _ => None,
            }).collect(),
            predict_defaults: self.rules.iter().filter_map(|rule| match &rule.decisions[&Decision::Predict] {
                Binding::Predict(PredictBinding::Python(binding)) => Some((rule.name.clone(), binding.options.defaults.clone())),
                _ => None,
            }).collect(),
            dispose_modes: self.rules.iter().map(|rule| {
                let mode = if rule.decisions[&Decision::Dispose].python().is_some() {
                    SavedDisposeMode::Custom
                } else {
                    SavedDisposeMode::PromoteOrDiscard
                };
                (rule.name.clone(), mode)
            }).collect(),
            global_dispose_mode: self.decisions.get(&Decision::Dispose).map(|binding| {
                if binding.python().is_some() {
                    SavedDisposeMode::Custom
                } else {
                    SavedDisposeMode::PromoteOrDiscard
                }
            }),
        })
    }

    pub(crate) fn apply_parameters(&mut self, record: &PolicyRecord) -> io::Result<()> {
        self.record_dir.clone_from(&record.record_dir);
        if let Some(mode) = record.global_dispose_mode {
            match mode {
                SavedDisposeMode::PromoteOrDiscard => {
                    self.decisions.insert(Decision::Dispose, Binding::Dispose(DisposeBinding::default()));
                }
                SavedDisposeMode::Custom => require(
                    self.decisions.get(&Decision::Dispose).is_some_and(|b| b.python().is_some()),
                    "missing saved global dispose function",
                )?,
            }
        }
        for (&decision, binding) in &mut self.decisions {
            if let Some(parameters) = record.parameters.get(decision.as_str()) {
                binding.apply_parameters(parameters)?;
            }
        }
        if record.rebalance_disabled {
            self.decisions.insert(Decision::Rebalance, Binding::Rebalance(RebalanceBinding::Disabled(Disabled)));
        }
        for key in record.launch_modes.keys().chain(record.effects.keys()).chain(record.exact_matches.keys())
            .chain(record.predict_defaults.keys()).chain(record.dispose_modes.keys()) {
            require(self.rules.iter().any(|rule| &rule.name == key), &format!("missing saved Policy rule {key}"))?;
        }
        for rule in &mut self.rules {
            if let Some(&mode) = record.launch_modes.get(&rule.name) {
                rule.decisions.insert(Decision::Launch, Binding::Launch(LaunchBinding::Mode(mode)));
            }
            if let Some(defaults) = record.predict_defaults.get(&rule.name) {
                let Some(Binding::Predict(PredictBinding::Python(binding))) = rule.decisions.get_mut(&Decision::Predict) else {
                    return Err(invalid(format!("missing saved predict function for rule {}", rule.name)));
                };
                binding.options.defaults.clone_from(defaults);
            }
            if let Some(mode) = record.dispose_modes.get(&rule.name) {
                match mode {
                    SavedDisposeMode::PromoteOrDiscard => {
                        rule.decisions.insert(Decision::Dispose, Binding::Dispose(DisposeBinding::default()));
                    }
                    SavedDisposeMode::Custom => require(rule.decisions[&Decision::Dispose].python().is_some(),
                        &format!("missing saved dispose function for rule {}", rule.name))?,
                }
            }
            if let Some(saved) = record.effects.get(&rule.name) {
                let options = saved.options.clone();
                if saved.custom {
                    let Some(Binding::Effect(EffectBinding::Python(binding))) = rule.decisions.get_mut(&Decision::Effect) else {
                        return Err(invalid(format!("missing saved effect function for rule {}", rule.name)));
                    };
                    binding.options = options;
                } else {
                    rule.decisions.insert(Decision::Effect, Binding::Effect(EffectBinding::Builtin(options)));
                }
            }
            if let Some(&exact) = record.exact_matches.get(&rule.name) {
                rule.decisions.insert(Decision::Match, Binding::Match(MatchBinding::Exact { exact }));
            }
            for (&decision, binding) in &mut rule.decisions {
                if let Some(parameters) = record.parameters.get(&decision.route(Some(&rule.name))) {
                    binding.apply_parameters(parameters)?;
                }
            }
        }
        for key in record.parameters.keys().filter(|key| key.contains('/')) {
            require(self.bindings().any(|(name, decision, _)| decision.route(name) == *key),
                &format!("missing saved Policy Decision {key}"))?;
        }
        self.validate()?;
        self.digest = self.content_digest()?;
        Ok(())
    }

    pub(crate) fn has_global_dispose(&self) -> bool {
        self.decisions.contains_key(&Decision::Dispose)
    }

    pub(crate) fn rule_order(&self, rule_name: Option<&str>) -> usize {
        rule_name
            .and_then(|name| self.rules.iter().position(|rule| rule.name == name))
            .unwrap_or(self.rules.len())
    }

    pub(crate) fn builtin_dispose(&self, rule_name: Option<&str>) -> bool {
        matches!(self.binding(Decision::Dispose, rule_name), Some(Binding::Dispose(binding)) if binding.is_builtin())
    }

    pub(crate) fn dispose_gather(&self, rule_name: Option<&str>) -> DisposeGather {
        match self.binding(Decision::Dispose, rule_name) {
            Some(Binding::Dispose(binding)) => binding.gather(),
            _ => DisposeGather::Immediate,
        }
    }

    pub(crate) fn dispose_gathers(&self) -> BTreeMap<String, DisposeGather> {
        self.rules
            .iter()
            .filter_map(|rule| {
                let gather = self.dispose_gather(Some(&rule.name));
                (gather != DisposeGather::Immediate).then(|| (rule.name.clone(), gather))
            })
            .collect()
    }

    pub fn source(&self) -> &std::path::Path {
        &self.source
    }

    /// Deployment path resolved at compilation, not relative to the artifact.
    pub fn runtime_config_path(&self) -> Option<&std::path::Path> {
        self.runtime_config_path.as_deref()
    }

    pub(crate) fn confirm_models(&self, models: &[String]) -> io::Result<()> {
        for model in self.required_models() {
            require(models.contains(model), &format!("Policy requires unavailable model: {model}"))?;
        }
        Ok(())
    }

    pub(crate) fn confirm_runtime(
        &self,
        capabilities: &crate::protocol::contract::RuntimeCapabilities,
    ) -> io::Result<()> {
        for feature in &self.requires.runtime_features {
            let available = match feature.as_str() {
                "net_isolation" => capabilities.effect_protection.net_intercept,
                "branch_environment" => capabilities.branch_environment,
                _ => capabilities.features.contains(feature),
            };
            require(available,
                &format!("Policy requires unavailable Runtime feature: {feature}"))?;
        }
        self.confirm_backends(capabilities)
    }

    pub fn confirm_backends(
        &self,
        capabilities: &crate::protocol::contract::RuntimeCapabilities,
    ) -> io::Result<()> {
        let Some(path) = self.runtime_config_path() else {
            return Ok(());
        };
        let config = crate::runtime::RuntimeConfig::load(path, false).map_err(|error| invalid(error.to_string()))?;
        for backend in config.backends.iter().map(|entry| &entry.id) {
            require(
                capabilities.backends.iter().any(|id| id == backend),
                &format!("Policy requires unavailable backend: {backend}"),
            )?;
        }
        Ok(())
    }

    pub fn digest(&self) -> &str {
        &self.digest
    }

    pub(crate) fn required_models(&self) -> &[String] {
        &self.requires.models
    }

    pub(crate) fn set_run_id(&mut self, id: &str) { self.run_id = Some(super::record::safe_run_id(id)); }

    pub fn set_record_dir(&mut self, dir: PathBuf) { self.record_dir = Some(dir); }

    pub fn record_dir(&self) -> Option<&Path> { self.record_dir.as_deref() }

    pub fn policy_model_grant(&self) -> Option<&PolicyModelGrant> {
        self.policy_model_grant.as_ref()
    }

    pub(crate) fn history_max_entries(&self, decision: Decision, rule_name: Option<&str>) -> usize {
        self.binding(decision, rule_name)
            .and_then(Binding::python)
            .and_then(|binding| binding.history.as_ref())
            .map_or(30, |history| history.max_entries)
    }

    pub fn decision_inputs(&self, decision: Decision, rule_name: Option<&str>) -> Option<&[String]> {
        self.binding(decision, rule_name).map(Binding::inputs)
    }

    pub(crate) fn action_io_scope(&self, decision: Decision, rule_name: Option<&str>) -> Option<ActionIoScope> {
        self.binding(decision, rule_name)
            .and_then(Binding::python)
            .and_then(|binding| binding.action_io_scope)
    }

    pub(crate) fn active_context_fields(&self, decision: Decision, rule_name: Option<&str>) -> BTreeSet<ContextField> {
        let mut fields: BTreeSet<ContextField> = decision.default_context_fields().iter().copied().collect();
        if let Some(inputs) = self.decision_inputs(decision, rule_name) {
            for input in inputs {
                if let Some(field) = ContextField::parse_input(input) {
                    fields.insert(field);
                }
            }
        }
        fields
    }

    pub(crate) fn declarative_select(&self, active: usize) -> Option<(SelectOrder, usize)> {
        match &self.decisions[&Decision::Select] {
            Binding::Select(SelectBinding::Builtin { max_active_candidates, order }) => {
                Some((order.unwrap_or_default(), max_active_candidates.saturating_sub(active)))
            }
            _ => None,
        }
    }

    pub(super) fn binding(&self, decision: Decision, rule_name: Option<&str>) -> Option<&Binding> {
        match rule_name {
            Some(name) => self.rules.iter().find(|rule| rule.name == name)?.decisions.get(&decision),
            None => self.decisions.get(&decision),
        }
    }

    fn bindings(&self) -> impl Iterator<Item = (Option<&str>, Decision, &Binding)> {
        self.decisions.iter().map(|(&decision, binding)| (None, decision, binding)).chain(
            self.rules.iter().flat_map(|rule| rule.decisions.iter().map(|(&decision, binding)|
                (Some(rule.name.as_str()), decision, binding))))
    }

    pub(crate) fn launch_modes(&self) -> BTreeMap<String, Launch> {
        self.rules.iter().map(|rule| {
            let launch = match &rule.decisions[&Decision::Launch] {
                Binding::Launch(LaunchBinding::Mode(mode)) => Launch::Builtin(*mode),
                Binding::Launch(LaunchBinding::Python(binding)) => Launch::Custom(binding.options.independent),
                _ => unreachable!("launch binding"),
            };
            (rule.name.clone(), launch)
        }).collect()
    }

    pub(crate) fn rebalance_enabled(&self) -> bool {
        matches!(self.decisions[&Decision::Rebalance], Binding::Rebalance(RebalanceBinding::Python(_)))
    }

    pub(crate) fn exact_match(&self, rule_name: Option<&str>) -> Option<ExactMatch> {
        match self.binding(Decision::Match, rule_name)? {
            Binding::Match(MatchBinding::Exact { exact }) => Some(*exact),
            _ => None,
        }
    }

    pub(crate) fn session_tool_reuse_rule(&self) -> Option<&str> {
        self.rules.iter().find_map(|rule| match &rule.decisions.get(&Decision::Match) {
            Some(Binding::Match(MatchBinding::Python(binding))) if binding.options.session_tool_reuse => Some(rule.name.as_str()),
            _ => None,
        })
    }

    pub(crate) fn rule_names(&self) -> impl Iterator<Item = &str> {
        self.rules.iter().map(|rule| rule.name.as_str())
    }

    pub(crate) fn admit_rules(&self, kind: ActionKind, name: &str, depth: usize) -> impl Iterator<Item = (&str, Option<bool>)> {
        self.rules.iter().map(move |rule| {
            let matches = rule.include.iter().any(|filter| filter.matches(kind, name, depth))
                && !rule.exclude.iter().any(|filter| filter.matches(kind, name, depth));
            (rule.name.as_str(), matches.then(|| rule.decisions.contains_key(&Decision::AdmitCheck)))
        })
    }

    pub(crate) fn before_action_extent(&self, rule_name: &str, steps: usize, kind: ActionKind) -> Option<([bool; 2], bool)> {
        let Binding::Extent(extent) = self.binding(Decision::Extent, Some(rule_name))? else { unreachable!() };
        let limits = extent.limits();
        Some(([limits.max_steps.is_some_and(|max| steps as u64 >= max as u64), limits.stop_at == Some(kind)],
            matches!(extent, ExtentBinding::Python(_))))
    }

    pub(crate) fn domain_effect_rules(&self, rule: Option<&str>) -> DomainEffectRules {
        effect_options(self.binding(Decision::Effect, rule)).0.domains()
    }

    pub(crate) fn has_speculation_rules(&self) -> bool {
        !self.rules.is_empty()
    }

    pub(crate) fn effect_rules(&self, rule: Option<&str>, protection: EffectProtection) -> (ToolEffectRules, DomainEffectRules) {
        let fallback = if rule.is_some() { EffectMode::Block } else { EffectMode::Allow };
        let (options, custom) = effect_options(self.binding(Decision::Effect, rule));
        (options.tools(custom, fallback, rule.is_some(), protection), options.domains())
    }

    pub(crate) fn instrumentation_rules(&self, protection: EffectProtection) -> Vec<Value> {
        self.rules.iter().map(|rule| {
            let Binding::Extent(extent) = &rule.decisions[&Decision::Extent] else { unreachable!("extent binding") };
            let (effect, _) = self.effect_rules(Some(&rule.name), protection);
            json!({
                "name": rule.name,
                "admit": {
                    "include": rule.include.iter().map(AdmitFilter::static_filter).collect::<Vec<_>>(),
                    // A depth-dependent exclude cannot safely reject an action at the edge.
                    "exclude": rule.exclude.iter().filter(|filter| filter.max_depth.is_none())
                        .map(AdmitFilter::static_filter).collect::<Vec<_>>(),
                },
                "extent": {
                    "stop_at": extent.limits().stop_at,
                    "check_before_action": extent.limits().max_steps.is_some() || extent.limits().stop_at.is_some()
                        || matches!(extent, ExtentBinding::Python(_)),
                },
                "effect": effect,
            })
        }).collect()
    }

    pub fn has_on_task_end(&self) -> bool {
        self.decisions.contains_key(&Decision::OnTaskEnd)
    }

    pub fn runtime(&self) -> Option<&str> {
        self.runtime.as_deref()
    }

    pub(super) fn manifest(&self) -> Value {
        let mut sources = self.files.clone();
        sources.extend(self.builtin_files.clone());
        let decisions: BTreeMap<_, _> = self.bindings()
            .filter_map(|(name, decision, binding)| Some((decision.route(name), binding.python()?))).collect();
        let allowed_params: BTreeMap<_, _> = Decision::ALL
            .iter()
            .map(|&decision| (decision.as_str(), decision.allowed_param_names()))
            .collect();
        json!({
            "python": self.python,
            "files": sources,
            "decisions": decisions,
            "allowed_params": allowed_params,
        })
    }

    fn content_digest(&self) -> io::Result<String> {
        let content = (
            self.version,
            &self.python,
            &self.files,
            &self.runtime,
            &self.decisions,
            &self.rules,
            &self.requires,
            RUNNER,
        );
        let bytes = match (&self.policy_model_grant, self.builtin_files.is_empty()) {
            (Some(grant), true) => serde_json::to_vec(&(content, grant))?,
            (None, true) => serde_json::to_vec(&content)?,
            (grant, false) => serde_json::to_vec(&(content, grant, &self.builtin_files))?,
        };
        let bytes = if self.metrics.is_empty() { bytes } else { serde_json::to_vec(&(bytes, &self.metrics))? };
        Ok(format!("{:x}", Sha256::digest(bytes)))
    }

    fn validate(&self) -> io::Result<()> {
        require(self.record_dir.as_ref().is_none_or(|dir| dir.is_absolute()), "record directory must be absolute")?;
        require(self.version == 1, "unsupported compiled Policy version")?;
        require(
            self.decisions.keys().copied().filter(|decision| !matches!(decision, Decision::Effect | Decision::Dispose | Decision::OnTaskEnd)).collect::<BTreeSet<_>>() == Decision::GLOBAL.into(),
            "incomplete global Decision bindings",
        )?;
        require(
            !self.files.is_empty() && self.files.len() <= MAX_FILES,
            "invalid file count",
        )?;
        require(
            self.files.values().map(String::len).sum::<usize>() <= MAX_BYTES,
            "Policy source exceeds size limit",
        )?;
        for path in self.files.keys() {
            source_path(path)?;
            if !self.builtin_files.is_empty() {
                reserve_builtin_path(path)?;
            }
        }
        for path in self.builtin_files.keys() {
            source_path(path)?;
            require(path.starts_with("ascout_policy/"), "invalid built-in source path")?;
        }
        if !self.builtin_files.is_empty() {
            require(self.builtin_files.contains_key("ascout_policy/__init__.py"), "missing built-in package initializer")?;
        }
        let mut names = BTreeSet::new();
        for (index, rule) in self.rules.iter().enumerate() {
            require(!rule.name.trim().is_empty() && names.insert(&rule.name),
                "Policy rule names must be nonempty and unique")?;
            require(rule.include.iter().chain(&rule.exclude).all(AdmitFilter::valid),
                &format!("invalid admit filter in rule {}", rule.name))?;
            require(rule.decisions.keys().copied().filter(|decision| *decision != Decision::AdmitCheck)
                .collect::<BTreeSet<_>>() == Decision::LOCAL.into(),
                &format!("incomplete local Decision bindings in rule {}", rule.name))?;
            if matches!(rule.decisions[&Decision::Launch], Binding::Launch(LaunchBinding::Mode(LaunchMode::Absent))) {
                match &rule.decisions[&Decision::Match] {
                    Binding::Match(MatchBinding::Exact { .. }) => return Err(invalid(format!(
                        "rule {} uses launch: absent with exact match, which requires an authority outcome",
                        rule.name
                    ))),
                    Binding::Match(MatchBinding::Python(binding))
                        if binding.options.outcome.is_some()
                            || binding.python.inputs.iter().any(|i| i == ContextField::AuthorityOutcome.input_path()) =>
                    {
                        return Err(invalid(format!(
                            "rule {} uses launch: absent with match.outcome, which requires an authority outcome",
                            rule.name
                        )));
                    }
                    _ => {}
                }
            }
            if !rule.include.is_empty()
                && let Binding::Match(MatchBinding::Exact { exact }) = &rule.decisions[&Decision::Match]
            {
                let only_model = rule.include.iter().all(|f| f.kind.as_deref() == Some("model_inference"));
                let only_non_model = rule.include.iter().all(|f| matches!(f.kind.as_deref(), Some(k) if k != "model_inference"));
                require(
                    !(only_model && *exact == ExactMatch::ToolOutput),
                    &format!("rule {} admits only model_inference but uses match.exact: tool_output", rule.name),
                )?;
                require(
                    !(only_non_model && *exact == ExactMatch::ToolCalls),
                    &format!("rule {} admits only non-model operations but uses match.exact: tool_calls", rule.name),
                )?;
            }
            let unconditional_catchall = rule.include.iter().any(|f| f.kind.is_none() && f.names.is_none() && f.max_depth.is_none())
                && rule.exclude.is_empty()
                && !rule.decisions.contains_key(&Decision::AdmitCheck);
            require(
                !(unconditional_catchall && index + 1 < self.rules.len()),
                &format!("rule {} unconditionally matches all operations and shadows subsequent rules", rule.name),
            )?;
        }
        for (_, decision, binding) in self.bindings() {
            validate_binding(decision, binding, &self.files)?;
        }
        require(self.requires.models.iter().all(|id| super::validation::model_id(id)),
            "requires.models must use provider/model format")?;
        require(self.requires.runtime_features.iter().all(|feature| !feature.trim().is_empty()),
            "requires.runtime_features must contain nonempty feature names")?;
        for (rule, decision, binding) in self.bindings() {
            if decision != Decision::Effect { continue; }
            let (options, _) = effect_options(Some(binding));
            let domains = options.domains();
            if let Some(crate::protocol::contract::DomainEffect::Conditional(rules)) = &domains.net_access {
                require(rules.iter().all(|rule| [&rule.domain, &rule.method].into_iter().flatten().all(|value| !value.trim().is_empty())),
                    "network effect conditions must use nonempty domain/method values")?;
            }
            if options.tools.values().any(|mode| *mode == EffectMode::Allow)
                && (domains.fs_write.is_some_and(|mode| mode > EffectMode::Allow)
                    || domains.net_access.is_some_and(|rule| rule.upper_bound() > EffectMode::Allow))
            {
                eprintln!("warning: effect for {} allows named tools but domain constraints still apply", rule.unwrap_or("authority"));
            }
        }
        for glob in &self.ignore_globs {
            require(!glob.trim().is_empty(), "ignore_globs entries must be nonempty strings")?;
        }
        if let Some(grant) = &self.policy_model_grant {
            validate_model_grant(grant)?;
        }
        Ok(())
    }
}

impl PolicyEngine {
    pub fn compile(&self, path: &Path) -> io::Result<CompiledPolicy> {
        let source_cwd = env::current_dir()?;
        let source_path_absolute = if path.is_absolute() {
            path.to_path_buf()
        } else {
            source_cwd.join(path)
        };
        let root = File::open(
            path.parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(Path::new(".")),
        )?;
        let filename = path
            .file_name()
            .and_then(|v| v.to_str())
            .ok_or_else(|| invalid("invalid YAML filename"))?;
        let text = open_source(&root, filename)
            .and_then(|file| read_limited(file, MAX_BYTES))
            .map_err(|e| {
                io::Error::new(e.kind(), format!("Policy YAML {}: {e}", path.display()))
            })?;
        let text = std::str::from_utf8(&text).map_err(invalid)?;
        let mut raw = parse_yaml_value(text)?;
        let declared_files: Vec<String> = raw
            .as_object_mut()
            .and_then(|root| root.remove("files"))
            .ok_or_else(|| invalid("missing files list"))
            .and_then(|value| serde_json::from_value(value).map_err(invalid))?;
        require(
            !declared_files.is_empty() && declared_files.len() <= MAX_FILES,
            "invalid files list",
        )?;
        let mut files = BTreeMap::new();
        let mut local_files = BTreeSet::new();
        let mut imported_groups = BTreeSet::new();
        let mut policy_root: Option<File> = None;
        let mut total = 0;
        for name in declared_files {
            if let Some((group, rel)) = parse_cross_policy_ref(&name)? {
                let key = format!("{group}/{rel}");
                source_path(&key)?;
                reserve_builtin_path(&key)?;
                let base_dir = match policy_root.as_ref() {
                    Some(dir) => dir,
                    None => {
                        let root_path = source_path_absolute
                            .parent()
                            .and_then(Path::parent)
                            .filter(|p| !p.as_os_str().is_empty())
                            .ok_or_else(|| invalid("cross-policy reference requires a parent policy root directory"))?;
                        let opened = File::open(root_path).map_err(|e| {
                            io::Error::new(
                                e.kind(),
                                format!("Policy root for {name} ({}): {e}", path.display()),
                            )
                        })?;
                        policy_root.insert(opened)
                    }
                };
                let source = open_source(base_dir, &key)
                    .and_then(|file| read_limited(file, MAX_BYTES - total))
                    .map_err(|e| {
                        io::Error::new(
                            e.kind(),
                            format!("Policy cross-reference {name} ({}): {e}", path.display()),
                        )
                    })?;
                total += source.len();
                let source = String::from_utf8(source).map_err(invalid)?;
                require(
                    files.insert(key.clone(), source).is_none(),
                    &format!("duplicate or colliding Policy file: {key}"),
                )?;
                imported_groups.insert(group.to_owned());
            } else {
                source_path(&name)?;
                reserve_builtin_path(&name)?;
                let source = open_source(&root, &name)
                    .and_then(|file| read_limited(file, MAX_BYTES - total))
                    .map_err(|e| {
                        io::Error::new(
                            e.kind(),
                            format!("Policy source {name} ({}): {e}", path.display()),
                        )
                    })?;
                total += source.len();
                let source = String::from_utf8(source).map_err(invalid)?;
                require(
                    files.insert(name.clone(), source).is_none(),
                    &format!("duplicate or colliding Policy file: {name}"),
                )?;
                local_files.insert(name);
            }
        }
        for group in &imported_groups {
            let module_file = format!("{group}.py");
            let pkg_prefix = format!("{group}/");
            require(
                !local_files.contains(&module_file)
                    && !local_files.iter().any(|local| local.starts_with(&pkg_prefix)),
                &format!("cross-policy import '@{group}/...' conflicts with local Policy file"),
            )?;
            files.entry(format!("{group}/__init__.py")).or_default();
        }
        require(files.len() <= MAX_FILES, "invalid file count")?;
        let index = FunctionIndex::scan(&self.python, &files)?;
        normalize_definition(&mut raw, &index)?;
        let definition: Definition = serde_json::from_value(raw).map_err(invalid)?;
        require(
            definition.version == 1 && definition.language == "python",
            "only version 1 / python is supported",
        )?;
        require(
            definition
                .runtime
                .as_deref()
                .is_none_or(|runtime| !runtime.trim().is_empty()),
            "runtime must not be empty",
        )?;
        let mut decisions = BTreeMap::from([
            (Decision::Select, Binding::Select(definition.select)),
            (Decision::Rebalance, Binding::Rebalance(definition.rebalance)),
        ]);
        if let Some(effect) = definition.effect {
            decisions.insert(Decision::Effect, Binding::Effect(effect));
        }
        if let Some(dispose) = definition.dispose {
            decisions.insert(Decision::Dispose, Binding::Dispose(dispose));
        }
        if let Some(callback) = definition.on_task_end {
            decisions.insert(Decision::OnTaskEnd, Binding::OnTaskEnd(callback));
        }
        let record_dir = match definition.record {
            Some(RecordGrant::Enabled(true)) => Some(".state".into()),
            Some(RecordGrant::Directory { dir }) => {
                require(!dir.as_os_str().is_empty(), "record.dir must not be empty")?;
                Some(dir)
            }
            _ => None,
        }.map(|dir: PathBuf| source_path_absolute.parent().unwrap().join(dir));
        let normalize_python = |python: &mut PythonBinding| {
            if python.history.is_some() && !python.inputs.iter().any(|i| i == ContextField::History.input_path()) {
                python.inputs.push(ContextField::History.input_path().into());
            }
        };
        let mut decisions = decisions;
        for binding in decisions.values_mut() {
            if let Some(python) = binding.python_mut() {
                normalize_python(python);
            }
        }
        let rules: Vec<Rule> = definition.rules.into_iter().map(|mut rule| {
            if let MatchBinding::Python(binding) = &mut rule.r#match
                && binding.options.outcome.is_some()
                && !binding.python.inputs.iter().any(|i| i == ContextField::AuthorityOutcome.input_path())
            {
                binding.python.inputs.push(ContextField::AuthorityOutcome.input_path().into());
            }
            let mut decisions = BTreeMap::from([
                (Decision::Launch, Binding::Launch(rule.launch)), (Decision::Predict, Binding::Predict(rule.predict)),
                (Decision::Extent, Binding::Extent(rule.extent)), (Decision::Effect, Binding::Effect(rule.effect)),
                (Decision::Match, Binding::Match(rule.r#match)), (Decision::Dispose, Binding::Dispose(rule.dispose)),
            ]);
            let (filters, check) = match rule.admit {
                AdmitDefinition::Builtin(filters) => (filters, None),
                AdmitDefinition::Python(binding) => (binding.options, Some(binding.python)),
            };
            if let Some(check) = check {
                decisions.insert(Decision::AdmitCheck, Binding::AdmitCheck(check));
            }
            for binding in decisions.values_mut() {
                if let Some(python) = binding.python_mut() {
                    normalize_python(python);
                }
            }
            Rule { name: rule.name, include: filters.include, exclude: filters.exclude, decisions }
        }).collect();
        let mut policy = CompiledPolicy {
            source: source_path_absolute,
            definition: text.to_owned(),
            runtime_config_path: definition.runtime.as_ref().map(|runtime| {
                let path = PathBuf::from(runtime);
                if path.is_absolute() {
                    path
                } else {
                    source_cwd.join(path)
                }
            }),
            version: 1,
            python: String::new(),
            files,
            builtin_files: builtin_sources(),
            runtime: definition.runtime,
            ignore_globs: definition.ignore_globs,
            metrics: Vec::new(),
            decisions,
            rules,
            requires: definition.requires,
            digest: String::new(),
            record_dir,
            run_id: None,
            policy_model_grant: definition.policy_model_grant,
        };
        let mut slot = self.worker.lock().unwrap();
        Self::clear_worker(&mut slot)?;
        let worker = if policy.bindings().any(|(_, _, binding)| binding.python().is_some()) {
            let worker = Worker::start(&policy.manifest(), &self.python, self.offline)?;
            let check = worker.evaluate(
                json!({"check": true}),
                Instant::now() + self.timeout,
                &mut |_, _| Err(invalid("Policy capability denied")),
                None,
            )?;
            let version = check["version"].as_str().ok_or_else(|| invalid("invalid Python identity"))?;
            policy.python = version.into();
            let signatures: BTreeMap<String, Vec<String>> = serde_json::from_value(check["signatures"].clone())
                .map_err(|_| invalid("invalid Policy signature metadata"))?;
            let apply_sig = |route: &str, decision: Decision, python: &mut PythonBinding| -> io::Result<()> {
                let params = signatures.get(route).ok_or_else(|| invalid(format!("missing signature for {route}")))?;
                for param in params {
                    if !decision.allows_param(param) {
                        return Err(invalid(format!(
                            "{route} declares unsupported parameter '{param}'"
                        )));
                    }
                    if param == "history" && python.history.is_none() {
                        return Err(invalid(format!(
                            "{route} declares 'history' parameter without explicit history: {{mode, max_entries}} in policy.yaml"
                        )));
                    }
                    if let Some(field) = ContextField::from_key(param)
                        && decision.allows_optional_field(field)
                    {
                        let path = field.input_path().to_owned();
                        if !python.inputs.contains(&path) {
                            python.inputs.push(path);
                        }
                    }
                }
                Ok(())
            };
            for (&decision, binding) in &mut policy.decisions {
                if let Some(python) = binding.python_mut() {
                    apply_sig(&decision.route(None), decision, python)?;
                }
            }
            for rule in &mut policy.rules {
                let name = rule.name.clone();
                for (&decision, binding) in &mut rule.decisions {
                    if let Some(python) = binding.python_mut() {
                        apply_sig(&decision.route(Some(&name)), decision, python)?;
                    }
                }
            }
            Some(worker)
        } else {
            None
        };
        for binding in policy.decisions.values().chain(policy.rules.iter().flat_map(|r| r.decisions.values())) {
            for input in binding.inputs() {
                let derived = ContextField::parse_input(input)
                    .map_or(&[][..], ContextField::required_metrics);
                for &m in derived {
                    if !policy.metrics.contains(&m) {
                        policy.metrics.push(m);
                    }
                }
            }
        }
        policy.validate()?;
        policy.digest = policy.content_digest()?;
        *slot = worker.map(|worker| (policy.digest.clone(), Arc::new(worker)));
        Ok(policy)
    }
}

fn parse_cross_policy_ref(spec: &str) -> io::Result<Option<(&str, &str)>> {
    let Some(rest) = spec.strip_prefix('@') else {
        return Ok(None);
    };
    let Some((group, rel)) = rest.split_once('/') else {
        return Err(invalid("cross-policy reference must use @<group>/<relative_path.py>"));
    };
    require(
        !group.is_empty()
            && group != "."
            && group != ".."
            && group.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-'),
        "cross-policy group must be a single ASCII identifier",
    )?;
    require(
        rel.ends_with(".py"),
        "cross-policy reference must target a .py file",
    )?;
    source_path(rel)?;
    Ok(Some((group, rel)))
}

const AST_SCAN_SCRIPT: &str = r#"
import ast, json, sys
sources = json.load(sys.stdin)
defs = {}
for filename, source in sources.items():
    if not filename.endswith('.py'):
        continue
    if filename.split('/', 1)[0].removesuffix('.py') in sys.stdlib_module_names:
        sys.stderr.write(f'Policy module shadows Python standard library: {filename}\n')
        sys.exit(1)
    tree = ast.parse(source, filename='/policy/' + filename)
    for node in tree.body:
        if isinstance(node, ast.FunctionDef) and not node.decorator_list:
            defs.setdefault(node.name, []).append(filename)
json.dump(defs, sys.stdout)
"#;

struct FunctionIndex {
    defs: BTreeMap<String, Vec<String>>,
}

impl FunctionIndex {
    fn scan(python: &Path, files: &BTreeMap<String, String>) -> io::Result<Self> {
        use std::io::Write;
        use std::process::{Command, Stdio};

        if !files.keys().any(|name| name.ends_with(".py")) {
            return Ok(Self { defs: BTreeMap::new() });
        }
        let mut child = Command::new(python)
            .args(["-I", "-S", "-B", "-c", AST_SCAN_SCRIPT])
            .env_clear()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        child.stdin.take().unwrap().write_all(&serde_json::to_vec(files)?)?;
        let output = child.wait_with_output()?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(invalid(format!("Policy Python AST scan failed: {}", stderr.trim())));
        }
        let defs = serde_json::from_slice(&output.stdout).map_err(invalid)?;
        Ok(Self { defs })
    }

    fn resolve(&self, name: &str) -> io::Result<Option<String>> {
        match self.defs.get(name).map(Vec::as_slice) {
            None | Some([]) => Ok(None),
            Some([file]) => Ok(Some(file.clone())),
            Some(files) => Err(invalid(format!(
                "ambiguous function '{name}' defined multiple times: {}",
                files.join(", ")
            ))),
        }
    }
}

fn normalize_definition(raw: &mut Value, index: &FunctionIndex) -> io::Result<()> {
    let Some(root) = raw.as_object_mut() else {
        return Ok(());
    };
    for (key, decision, opt_in) in [
        ("select", Decision::Select, false),
        ("rebalance", Decision::Rebalance, false),
        ("effect", Decision::Effect, true),
        ("dispose", Decision::Dispose, true),
        ("on_task_end", Decision::OnTaskEnd, true),
    ] {
        normalize_field(root, key, decision, opt_in, index)?;
    }
    if let Some(rules) = root.get_mut("rules").and_then(Value::as_array_mut) {
        for rule in rules {
            let Some(obj) = rule.as_object_mut() else { continue };
            for (key, decision) in [
                ("admit", Decision::AdmitCheck),
                ("launch", Decision::Launch),
                ("predict", Decision::Predict),
                ("extent", Decision::Extent),
                ("effect", Decision::Effect),
                ("match", Decision::Match),
                ("dispose", Decision::Dispose),
            ] {
                normalize_field(obj, key, decision, false, index)?;
            }
        }
    }
    Ok(())
}

fn normalize_field(
    parent: &mut serde_json::Map<String, Value>,
    key: &str,
    decision: Decision,
    opt_in: bool,
    index: &FunctionIndex,
) -> io::Result<()> {
    let slot = parent.remove(key);
    if let Some(normalized) = normalize_slot(decision, slot, opt_in, index)? {
        parent.insert(key.into(), normalized);
    }
    Ok(())
}

fn is_builtin_impl(decision: Decision, value: &Value) -> bool {
    match (decision, value) {
        (Decision::Rebalance, Value::Bool(false)) => true,
        (Decision::Launch, Value::String(s)) => matches!(s.as_str(), "eager" | "lazy" | "absent"),
        (Decision::Effect, Value::String(s)) => matches!(s.as_str(), "allow" | "simulate" | "block" | "deny"),
        (Decision::Effect, Value::Object(m)) => m.keys().all(|key| {
            matches!(key.as_str(), "tools" | "default" | "fs_write" | "net_access")
        }),
        (Decision::Select, Value::Object(m)) => m.contains_key("max_active_candidates")
            && m.keys().all(|key| matches!(key.as_str(), "max_active_candidates" | "order")),
        (Decision::Extent, Value::Object(m)) => (m.contains_key("max_steps") || m.contains_key("stop_at"))
            && m.keys().all(|key| matches!(key.as_str(), "max_steps" | "stop_at")),
        (Decision::AdmitCheck, Value::Object(m)) => m.keys().all(|key| matches!(key.as_str(), "include" | "exclude")),
        (Decision::Predict, Value::Object(m)) => m.contains_key("draft"),
        (Decision::Match, Value::Object(m)) => m.contains_key("exact"),
        (Decision::Dispose, Value::String(s)) => s == "promote_or_discard",
        (Decision::Dispose, Value::Object(m)) => m.contains_key("mode"),
        _ => false,
    }
}

fn normalize_slot(
    decision: Decision,
    slot: Option<Value>,
    opt_in: bool,
    index: &FunctionIndex,
) -> io::Result<Option<Value>> {
    if slot.is_none() && opt_in {
        return Ok(None);
    }
    if let Some(Value::Object(map)) = &slot {
        require(!map.contains_key("file"), "per-decision 'file' is not allowed; functions are resolved from top-level 'files'")?;
        if decision == Decision::AdmitCheck {
            require(!map.contains_key("check"), "admit.check is removed; place function/inputs/policy_config directly under admit")?;
        }
    }
    if let Some(value) = &slot && is_builtin_impl(decision, value) {
        return Ok(slot);
    }
    let omitted = slot.is_none();
    let mut map = match slot {
        None => serde_json::Map::new(),
        Some(Value::String(s)) => {
            let mut m = serde_json::Map::from_iter([("function".into(), Value::String(s))]);
            if decision == Decision::AdmitCheck {
                m.insert("include".into(), json!([{}]));
            }
            m
        }
        Some(Value::Object(m)) => m,
        Some(other) => return Ok(Some(other)),
    };
    if let Some(func) = map.get("function") {
        let Some(name) = func.as_str() else {
            return Ok(Some(Value::Object(map)));
        };
        let file = index.resolve(name)?.ok_or_else(|| {
            invalid(format!("{} binding: function '{name}' not found in declared files", decision.as_str()))
        })?;
        map.insert("file".into(), Value::String(file));
        return Ok(Some(Value::Object(map)));
    }
    let canon = decision.canonical_function();
    if let Some(file) = index.resolve(canon)? {
        map.insert("file".into(), Value::String(file));
        map.insert("function".into(), Value::String(canon.into()));
        if decision == Decision::AdmitCheck && omitted {
            map.insert("include".into(), json!([{}]));
        }
        return Ok(Some(Value::Object(map)));
    }
    let has_py = ["inputs", "history", "action_io_scope", "policy_config", "defaults", "independent", "outcome"]
        .iter()
        .any(|key| map.contains_key(*key));
    let requires_py = matches!(decision, Decision::Predict | Decision::Match | Decision::OnTaskEnd);
    if has_py || requires_py {
        return Err(invalid(format!(
            "{} binding: default function '{canon}' not found in declared files",
            decision.as_str()
        )));
    }
    if omitted {
        return Ok(match decision {
            Decision::Rebalance => Some(Value::Bool(false)),
            _ => None,
        });
    }
    Ok(Some(Value::Object(map)))
}

pub(crate) fn path_matches_any_glob(path: &str, globs: &[String]) -> bool {
    if globs.is_empty() {
        return false;
    }
    let clean_path = path.trim_matches('/');
    let path_segs: Vec<&str> = clean_path.split('/').filter(|s| !s.is_empty()).collect();
    globs.iter().any(|pattern| {
        let clean_pat = pattern.trim_matches('/');
        let pat_segs: Vec<&str> = clean_pat.split('/').filter(|s| !s.is_empty()).collect();
        glob_segments_match(&pat_segs, &path_segs)
    })
}

fn glob_segments_match(pat: &[&str], path: &[&str]) -> bool {
    let (m, n) = (pat.len(), path.len());
    let mut dp = vec![vec![false; n + 1]; m + 1];
    dp[0][0] = true;
    for i in 1..=m {
        if pat[i - 1] == "**" {
            dp[i][0] = dp[i - 1][0];
        }
    }
    for i in 1..=m {
        for j in 1..=n {
            if pat[i - 1] == "**" {
                dp[i][j] = dp[i - 1][j] || dp[i][j - 1];
            } else if glob_part_match(pat[i - 1], path[j - 1]) {
                dp[i][j] = dp[i - 1][j - 1];
            }
        }
    }
    dp[m][n]
}

fn glob_part_match(pat: &str, text: &str) -> bool {
    let (p, t) = (pat.as_bytes(), text.as_bytes());
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star_idx, mut match_idx) = (None, 0usize);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == b'?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == b'*' {
            star_idx = Some(pi);
            match_idx = ti;
            pi += 1;
        } else if let Some(si) = star_idx {
            pi = si + 1;
            match_idx += 1;
            ti = match_idx;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == b'*' {
        pi += 1;
    }
    pi == p.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn declarative_effects_do_not_bind_to_python() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("effects.py"),
            "def effect(effect):\n    pass\n\ndef custom_effect(effect):\n    pass\n",
        ).unwrap();
        let path = dir.path().join("policy.yaml");
        std::fs::write(&path, r#"version: 1
language: python
files: [effects.py]
select: {max_active_candidates: 1}
rules:
  - name: allow_all
    predict: {draft: {model: testing/fake}}
    extent: {max_steps: 1}
    match: {exact: tool_calls}
    effect: allow
  - name: deny_writes
    predict: {draft: {model: testing/fake}}
    extent: {max_steps: 1}
    match: {exact: tool_calls}
    effect: {tools: {edit: deny, write: deny}, default: allow}
  - name: explicit_python
    predict: {draft: {model: testing/fake}}
    extent: {max_steps: 1}
    match: {exact: tool_calls}
    effect: custom_effect
"#).unwrap();
        let policy = PolicyEngine::default().compile(&path).unwrap();
        for (name, tools) in [
            ("allow_all", BTreeMap::new()),
            ("deny_writes", BTreeMap::from([
                ("edit".into(), EffectMode::Deny),
                ("write".into(), EffectMode::Deny),
            ])),
        ] {
            let rule = policy.rules.iter().find(|rule| rule.name == name).unwrap();
            let (options, custom) = rule.effect();
            assert!(!custom, "{name} unexpectedly bound to Python");
            assert_eq!(options.default, Some(EffectMode::Allow), "{name}");
            assert_eq!(options.tools, tools, "{name}");
        }
        let rule = policy.rules.iter().find(|rule| rule.name == "explicit_python").unwrap();
        let python = rule.decisions[&Decision::Effect].python().unwrap();
        assert_eq!(python.file, "effects.py");
        assert_eq!(python.function, "custom_effect");
    }

    #[test]
    fn coding_policy_binds_explicit_effects_and_session_tool_reuse() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/policy/coding/policy.yaml");
        let policy = PolicyEngine::default().compile(&path).unwrap();
        for (name, file, function) in [
            ("baseline_verification", "decisions.py", "baseline_effect"),
            ("model_explore", "decisions.py", "model_explore_effect"),
            ("test_ahead", "decisions.py", "test_ahead_effect"),
            ("bash_verification", "decisions.py", "verification_effect"),
        ] {
            let rule = policy.rules.iter().find(|rule| rule.name == name).unwrap();
            let python = rule.decisions[&Decision::Effect].python().unwrap();
            assert_eq!(python.file, file, "{name}");
            assert_eq!(python.function, function, "{name}");
        }
        assert_eq!(policy.session_tool_reuse_rule(), Some("test_ahead"));
    }

    #[test]
    fn declarative_slots_ignore_same_named_python_functions() {
        let index = FunctionIndex { defs: BTreeMap::from([
            ("effect".into(), vec!["effects.py".into()]),
            ("select".into(), vec!["decisions.py".into()]),
            ("extent".into(), vec!["decisions.py".into()]),
            ("admit".into(), vec!["decisions.py".into()]),
        ]) };
        for (decision, value) in [
            (Decision::Effect, json!("allow")),
            (Decision::Effect, json!("simulate")),
            (Decision::Effect, json!("block")),
            (Decision::Effect, json!("deny")),
            (Decision::Effect, json!({"tools": {"edit": "deny"}, "default": "allow"})),
            (Decision::Select, json!({"max_active_candidates": 2})),
            (Decision::Extent, json!({"max_steps": 4})),
            (Decision::AdmitCheck, json!({"include": [{"kind": "tool"}]})),
        ] {
            let normalized = normalize_slot(decision, Some(value.clone()), false, &index).unwrap();
            assert_eq!(normalized, Some(value), "{decision:?}");
        }
        let value = json!({"default": "allow", "policy_config": {"enabled": true}});
        let normalized = normalize_slot(Decision::Effect, Some(value), false, &index).unwrap().unwrap();
        assert_eq!(normalized["file"], "effects.py");
        assert_eq!(normalized["function"], "effect");
    }

    #[test]
    fn cross_policy_file_references_import_cleanly_and_fail_closed() {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().unwrap();
        let (lib, app) = (root.path().join("lib_family"), root.path().join("app"));
        std::fs::create_dir_all(&lib).unwrap();
        std::fs::create_dir_all(&app).unwrap();
        std::fs::write(lib.join("helper.py"), "def shared_admit(op):\n    return True\n").unwrap();
        std::fs::write(app.join("decisions.py"), "from lib_family.helper import shared_admit\n").unwrap();
        let yaml = |files: &str| format!(
            "version: 1\nlanguage: python\nfiles: [{files}]\nselect: {{max_active_candidates: 1}}\nrebalance: false\nrules:\n  - name: r\n    admit: {{include: [{{kind: model_inference}}], function: shared_admit}}\n    predict: {{draft: {{model: testing/fake}}}}\n    extent: {{max_steps: 1}}\n    match: {{exact: tool_calls}}\n"
        );
        let engine = PolicyEngine::default();
        let path = app.join("policy.yaml");

        // Valid cross-policy import synthesizes package __init__.py and executes cleanly.
        std::fs::write(&path, yaml(r#"decisions.py, "@lib_family/helper.py""#)).unwrap();
        let compiled = engine.compile(&path).unwrap();
        assert!(compiled.files.contains_key("lib_family/__init__.py"));
        assert_eq!(engine.evaluate(&compiled, Decision::AdmitCheck, Some("r"), &json!({"op": {"kind": "model_inference"}, "context": {}}), None).unwrap(), json!(true));

        // Traversal, stdlib/builtin shadowing, and symlink escapes must fail closed.
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("x.py"), "def shared_admit(op):\n    return True\n").unwrap();
        symlink(outside.path(), root.path().join("sym_dir")).unwrap();
        symlink(outside.path().join("x.py"), lib.join("sym.py")).unwrap();
        std::fs::create_dir_all(root.path().join("math")).unwrap();
        std::fs::write(root.path().join("math/m.py"), "def shared_admit(op):\n    return True\n").unwrap();
        for bad in [r#""@../lib_family/helper.py""#, r#""@lib_family/../lib_family/helper.py""#, r#""@ascout_policy/x.py""#, r#""@math/m.py""#, r#""@sym_dir/x.py""#, r#""@lib_family/sym.py""#] {
            std::fs::write(&path, yaml(&format!("decisions.py, {bad}"))).unwrap();
            assert!(engine.compile(&path).is_err(), "expected failure for {bad}");
        }

        // Local name collision and ambiguous top-level function definitions must fail closed.
        std::fs::write(app.join("lib_family.py"), "X = 1\n").unwrap();
        std::fs::write(&path, yaml(r#"decisions.py, lib_family.py, "@lib_family/helper.py""#)).unwrap();
        assert!(engine.compile(&path).unwrap_err().to_string().contains("conflicts with local Policy file"));
        std::fs::remove_file(app.join("lib_family.py")).unwrap();
        std::fs::write(app.join("dup.py"), "def shared_admit(op):\n    return False\n").unwrap();
        std::fs::write(&path, yaml(r#"decisions.py, dup.py, "@lib_family/helper.py""#)).unwrap();
        assert!(engine.compile(&path).unwrap_err().to_string().contains("ambiguous function 'shared_admit'"));
    }
}
