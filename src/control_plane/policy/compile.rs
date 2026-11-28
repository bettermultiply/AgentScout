
use std::collections::{BTreeMap, BTreeSet};
use std::io;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::decision::Decision;
use super::validation::{invalid, require, source_path, validate_binding, validate_model_grant};
use super::{MAX_BYTES, MAX_FILES, RUNNER};

pub(super) fn builtin_sources() -> BTreeMap<String, String> {
    include!(concat!(env!("OUT_DIR"), "/policy_sources.rs"))
}

pub(super) fn reserve_builtin_path(path: &str) -> io::Result<()> {
    let root = path.split('/').next().unwrap_or_default();
    require(!matches!(root, "ascout_policy" | "ascout_policy.py"), "source shadows the built-in ascout_policy package")
}

pub(super) const CANDIDATE_FIELDS: [&str; 3] = ["model", "thinking", "candidate_guidance"];

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Binding {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) launch_mode: Option<LaunchMode>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) disabled: bool,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(super) tools: BTreeMap<String, EffectMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) default: Option<EffectMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) exact: Option<ExactMatch>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(super) file: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(super) function: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) max_active_candidates: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) order: Option<SelectOrder>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) independent: bool,
    #[serde(default)]
    pub(super) policy_config: BTreeMap<String, Value>,
    #[serde(default)]
    pub(super) inputs: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) history: Option<HistoryInput>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) outcome: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) draft: Option<Value>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(super) defaults: BTreeMap<String, Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) max_steps: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) stop_at: Option<crate::control_plane::gateway::agent::protocol::ActionKind>,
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

#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub(super) enum LaunchDefinition {
    Mode(LaunchMode),
    Custom(Binding),
}

impl Default for LaunchDefinition {
    fn default() -> Self { Self::Mode(LaunchMode::Eager) }
}

impl LaunchDefinition {
    pub(super) fn into_binding(self) -> io::Result<Binding> {
        match self {
            Self::Mode(mode) => Ok(Binding { launch_mode: Some(mode), ..Binding::default() }),
            Self::Custom(binding) => {
                require(binding.launch_mode.is_none(), "use launch: eager, lazy or absent for a built-in mode")?;
                Ok(binding)
            }
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum EffectMode {
    #[default]
    Block,
    Allow,
    Deny,
    Stage,
    Simulate,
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
            Some(false)
        } else {
            match self {
                Self::ToolCalls => {
                    let expected = if payload.is_null() { candidate_calls } else {
                        payload.get("tool_calls").unwrap_or(payload)
                    };
                    let actual = [outcome.get("tool_calls"), evidence.get("tool_calls"), Some(authority_calls)]
                        .into_iter().flatten().find(|calls| !calls.is_null()).unwrap_or(&Value::Null);
                    if expected.is_null() || actual.is_null() { None } else {
                        Some(expected.as_array().zip(actual.as_array()).is_some_and(|(expected, actual)| {
                            expected.len() == actual.len() && expected.iter().zip(actual).all(|(left, right)| {
                                left["name"].as_str().is_some() && left["name"] == right["name"]
                                    && left.get("arguments").is_some_and(|args| right.get("arguments") == Some(args))
                            })
                        }))
                    }
                }
                Self::ToolOutput => {
                    let actual = [evidence.get("payload"), outcome.get("payload"), Some(outcome)]
                        .into_iter().flatten().find(|value| !value.is_null());
                    actual.filter(|_| !payload.is_null()).map(|actual| payload == actual)
                }
            }
        };
        json!({"verdict": match matches {
            Some(true) => "compatible",
            Some(false) => "incompatible",
            None => "indeterminate",
        }})
    }
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub(super) enum EffectDefinition {
    Mode(EffectMode),
    Config(Binding),
}

impl Default for EffectDefinition {
    fn default() -> Self { Self::Config(Binding::default()) }
}

impl From<EffectDefinition> for Binding {
    fn from(definition: EffectDefinition) -> Self {
        match definition {
            EffectDefinition::Mode(mode) => Self { default: Some(mode), ..Self::default() },
            EffectDefinition::Config(binding) => binding,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub(super) enum RebalanceDefinition {
    Enabled(bool),
    Custom(Binding),
}

impl RebalanceDefinition {
    pub(super) fn into_binding(self) -> io::Result<Binding> {
        match self {
            Self::Enabled(false) => Ok(Binding { disabled: true, ..Binding::default() }),
            Self::Enabled(true) => Err(invalid("rebalance requires false or a Python function binding")),
            Self::Custom(binding) => {
                require(!binding.disabled, "use rebalance: false to disable rebalance")?;
                Ok(binding)
            }
        }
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
    pub(super) fn has_function(&self) -> bool {
        !self.file.is_empty() || !self.function.is_empty()
    }

    pub(super) fn declarative_select(&self) -> bool {
        !self.has_function()
    }

    pub(super) fn select_slots(&self, active: usize) -> usize {
        self.max_active_candidates.map_or(usize::MAX, |max| max.saturating_sub(active))
    }

    fn parameters(&self, decision: Decision) -> BTreeMap<String, Value> {
        if let Some(draft) = &self.draft {
            return BTreeMap::from([("draft".into(), draft.clone())]);
        }
        if decision == Decision::Extent {
            return BTreeMap::from([
                ("max_steps".into(), json!(self.max_steps)),
                ("stop_at".into(), json!(self.stop_at)),
                ("policy_config".into(), json!(self.policy_config)),
            ]);
        }
        if decision != Decision::Select || self.max_active_candidates.is_none() {
            return self.policy_config.clone();
        }
        let mut parameters = BTreeMap::from([("max_active_candidates".into(), json!(self.max_active_candidates))]);
        if self.declarative_select() {
            parameters.insert("order".into(), json!(self.order.unwrap_or_default()));
        } else {
            parameters.insert("policy_config".into(), json!(self.policy_config));
        }
        parameters
    }

    fn apply_select_parameters(&mut self, parameters: &BTreeMap<String, Value>) -> io::Result<()> {
        if self.declarative_select() {
            if let Some(max) = parameters.get("max_active_candidates").or_else(|| parameters.get("max_chances")) {
                self.max_active_candidates = Some(serde_json::from_value(max.clone())?);
            }
            if let Some(order) = parameters.get("order") {
                self.order = Some(serde_json::from_value(order.clone())?);
            }
        } else if let (Some(max), Some(config)) = (parameters.get("max_active_candidates"), parameters.get("policy_config")) {
            self.max_active_candidates = Some(serde_json::from_value(max.clone())?);
            self.policy_config = serde_json::from_value(config.clone())?;
        } else {
            self.policy_config.clone_from(parameters);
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
#[serde(deny_unknown_fields)]
pub(super) struct Definition {
    pub(super) version: u32,
    pub(super) language: String,
    pub(super) files: Vec<String>,
    pub(super) fidelity: String,
    #[serde(default)]
    pub(super) runtime: Option<String>,
    pub(super) select: Binding,
    pub(super) rebalance: RebalanceDefinition,
    pub(super) rules: Vec<RuleDefinition>,
    #[serde(default)]
    pub(super) requires: Requirements,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy_model_grant: Option<PolicyModelGrant>,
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
#[serde(rename_all = "snake_case")]
pub(super) enum DisposeMode {
    PromoteOrDiscard,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub(super) enum DisposeDefinition {
    Mode(DisposeMode),
    Custom(Binding),
}

impl Default for DisposeDefinition {
    fn default() -> Self {
        Self::Mode(DisposeMode::PromoteOrDiscard)
    }
}

impl DisposeDefinition {
    pub(super) fn into_binding(self) -> io::Result<Binding> {
        match self {
            Self::Mode(DisposeMode::PromoteOrDiscard) => Ok(Binding::default()),
            Self::Custom(binding) => {
                require(binding.has_function(), "dispose requires a Python function binding")?;
                Ok(binding)
            }
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RuleDefinition {
    pub(super) name: String,
    pub(super) admit: AdmitDefinition,
    #[serde(default)]
    pub(super) launch: LaunchDefinition,
    pub(super) predict: Binding,
    pub(super) extent: Binding,
    #[serde(default)]
    pub(super) effect: EffectDefinition,
    pub(super) r#match: Binding,
    #[serde(default)]
    pub(super) dispose: DisposeDefinition,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct AdmitDefinition {
    pub(super) include: Vec<AdmitFilter>,
    #[serde(default)]
    pub(super) exclude: Vec<AdmitFilter>,
    pub(super) check: Option<Binding>,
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PolicyModelGrant {
    pub decisions: Vec<Decision>,
    pub models: Vec<String>,
    pub max_requests: usize,
    pub timeout_ms: u64,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct PolicyRecord {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<std::path::PathBuf>,
    parameters: BTreeMap<String, BTreeMap<String, Value>>,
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
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum SavedDisposeMode {
    PromoteOrDiscard,
    Custom,
}

#[derive(Debug, Serialize, Deserialize)]
struct EffectRecord {
    tools: BTreeMap<String, EffectMode>,
    default: Option<EffectMode>,
    custom: bool,
}

impl PolicyRecord {
    pub fn read(run_dir: &std::path::Path) -> io::Result<Option<Self>> {
        let bytes = match std::fs::read(run_dir.join("policy.json")) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        let record: Value = serde_json::from_slice(&bytes)?;
        if record.get("name").is_some() {
            return Ok(Some(serde_json::from_value(record)?));
        }
        // Older runs wrote the entire compiled Policy. Read its metadata only.
        let source = record["source"].as_str().map(std::path::PathBuf::from)
            .ok_or_else(|| invalid("missing saved Policy source"))?;
        #[derive(Deserialize)]
        struct Parameters {
            #[serde(default)]
            policy_config: BTreeMap<String, Value>,
        }
        let decisions: BTreeMap<String, Parameters> =
            serde_json::from_value(record["decisions"].clone())?;
        Ok(Some(Self {
            name: policy_name(&source)?,
            source: Some(source),
            parameters: decisions.into_iter().map(|(decision, binding)| (decision, binding.policy_config)).collect(),
            launch_modes: BTreeMap::new(),
            rebalance_disabled: false,
            effects: BTreeMap::new(),
            exact_matches: BTreeMap::new(),
            predict_defaults: BTreeMap::new(),
            dispose_modes: BTreeMap::new(),
        }))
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
    source.parent().and_then(std::path::Path::file_name).and_then(|name| name.to_str())
        .map(str::to_owned).ok_or_else(|| invalid("missing Policy name"))
}

/// The digest checks integrity. Only deserialize authenticated artifacts.
#[derive(Debug, Clone, Serialize, Deserialize)]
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
    pub(super) decisions: BTreeMap<Decision, Binding>,
    pub(super) rules: Vec<Rule>,
    pub(super) requires: Requirements,
    pub(super) digest: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) policy_model_grant: Option<PolicyModelGrant>,
}

impl CompiledPolicy {
    pub(crate) fn record(&self, selected: &std::path::Path) -> io::Result<PolicyRecord> {
        Ok(PolicyRecord {
            name: policy_name(selected)?,
            source: Some(self.source.clone()),
            parameters: self.bindings().map(|(name, decision, binding)|
                (decision.route(name), binding.parameters(decision))).collect(),
            launch_modes: self.rules.iter().filter_map(|rule|
                rule.decisions[&Decision::Launch].launch_mode.map(|mode| (rule.name.clone(), mode))).collect(),
            rebalance_disabled: self.decisions[&Decision::Rebalance].disabled,
            effects: self.rules.iter().map(|rule| {
                let effect = &rule.decisions[&Decision::Effect];
                (rule.name.clone(), EffectRecord {
                    tools: effect.tools.clone(), default: effect.default, custom: effect.has_function(),
                })
            }).collect(),
            exact_matches: self.rules.iter().filter_map(|rule|
                rule.decisions[&Decision::Match].exact.map(|exact| (rule.name.clone(), exact))).collect(),
            predict_defaults: self.rules.iter().filter_map(|rule| {
                let predict = &rule.decisions[&Decision::Predict];
                predict.has_function().then(|| (rule.name.clone(), predict.defaults.clone()))
            }).collect(),
            dispose_modes: self.rules.iter().map(|rule| {
                let mode = if rule.decisions[&Decision::Dispose].has_function() {
                    SavedDisposeMode::Custom
                } else {
                    SavedDisposeMode::PromoteOrDiscard
                };
                (rule.name.clone(), mode)
            }).collect(),
        })
    }

    pub(crate) fn apply_parameters(&mut self, record: &PolicyRecord) -> io::Result<()> {
        for (&decision, binding) in &mut self.decisions {
            if let Some(parameters) = record.parameters.get(decision.as_str()) {
                if decision == Decision::Select {
                    binding.apply_select_parameters(parameters)?;
                } else if !binding.disabled {
                    binding.policy_config.clone_from(parameters);
                }
            }
        }
        for (name, &mode) in &record.launch_modes {
            let rule = self.rules.iter_mut().find(|rule| &rule.name == name)
                .ok_or_else(|| invalid(format!("missing saved Policy rule {name}")))?;
            rule.decisions.insert(Decision::Launch, Binding { launch_mode: Some(mode), ..Binding::default() });
        }
        if record.rebalance_disabled {
            self.decisions.insert(Decision::Rebalance, Binding { disabled: true, ..Binding::default() });
        }
        for key in record.effects.keys().chain(record.exact_matches.keys())
            .chain(record.predict_defaults.keys()).chain(record.dispose_modes.keys()) {
            require(self.rules.iter().any(|rule| &rule.name == key), &format!("missing saved Policy rule {key}"))?;
        }
        for rule in &mut self.rules {
            if let Some(defaults) = record.predict_defaults.get(&rule.name) {
                let predict = rule.decisions.get_mut(&Decision::Predict).unwrap();
                require(predict.has_function(), &format!("missing saved predict function for rule {}", rule.name))?;
                predict.defaults.clone_from(defaults);
            }
            if let Some(mode) = record.dispose_modes.get(&rule.name) {
                let dispose = rule.decisions.get_mut(&Decision::Dispose).unwrap();
                match mode {
                    SavedDisposeMode::PromoteOrDiscard => *dispose = Binding::default(),
                    SavedDisposeMode::Custom => require(dispose.has_function(),
                        &format!("missing saved dispose function for rule {}", rule.name))?,
                }
            }
            if let Some(saved) = record.effects.get(&rule.name) {
                let effect = rule.decisions.get_mut(&Decision::Effect).unwrap();
                if saved.custom {
                    require(effect.has_function(), &format!("missing saved effect function for rule {}", rule.name))?;
                } else {
                    *effect = Binding::default();
                }
                effect.tools.clone_from(&saved.tools);
                effect.default = saved.default;
            }
            if let Some(&exact) = record.exact_matches.get(&rule.name) {
                rule.decisions.insert(Decision::Match, Binding { exact: Some(exact), ..Binding::default() });
            }
            for (&decision, binding) in &mut rule.decisions {
                if binding.launch_mode.is_some() || binding.exact.is_some()
                    || (matches!(decision, Decision::Effect | Decision::Dispose) && !binding.has_function()) {
                    continue;
                }
                if let Some(parameters) = record.parameters.get(&decision.route(Some(&rule.name)))
                    .or_else(|| record.parameters.get(decision.as_str())) {
                    match decision {
                        Decision::Predict if let Some(draft) = parameters.get("draft")
                            && parameters.len() == 1 && binding.draft.is_some() => {
                            binding.draft = Some(draft.clone());
                        }
                        Decision::Extent if let (Some(max_steps), Some(stop_at), Some(config)) = (
                            parameters.get("max_steps"), parameters.get("stop_at"), parameters.get("policy_config"),
                        ) => {
                            binding.max_steps = serde_json::from_value(max_steps.clone())?;
                            binding.stop_at = serde_json::from_value(stop_at.clone())?;
                            binding.policy_config = serde_json::from_value(config.clone())?;
                        }
                        // Older built-ins stored the round cap in the function parameters.
                        Decision::Extent if !binding.has_function() && parameters.is_empty() => {}
                        Decision::Extent if binding.max_steps.is_some() && parameters.len() == 1
                            && let Some(max_steps) = parameters.get("max_steps") => {
                            binding.max_steps = Some(serde_json::from_value(max_steps.clone())?);
                        }
                        _ => binding.policy_config.clone_from(parameters),
                    }
                }
            }
        }
        for key in record.parameters.keys().filter(|key| key.contains('/')) {
            require(self.bindings().any(|(name, decision, _)| decision.route(name) == *key),
                &format!("missing saved Policy Decision {key}"))?;
        }
        self.digest = self.content_digest()?;
        self.validate()
    }

    pub(crate) fn builtin_dispose(&self, rule_name: Option<&str>) -> bool {
        self.binding(Decision::Dispose, rule_name).is_some_and(|binding| !binding.has_function())
    }

    pub fn source(&self) -> &std::path::Path {
        &self.source
    }

    /// Deployment path resolved at compilation, not relative to the artifact.
    pub fn runtime_config_path(&self) -> Option<&std::path::Path> {
        self.runtime_config_path.as_deref()
    }

    pub fn load(path: &std::path::Path) -> io::Result<Self> {
        Self::from_bytes(&std::fs::read(path)?)
    }

    pub fn from_bytes(bytes: &[u8]) -> io::Result<Self> {
        let policy: Self = serde_json::from_slice(bytes).map_err(invalid)?;
        policy.validate()?;
        Ok(policy)
    }

    pub fn save(&self, path: &std::path::Path) -> io::Result<()> {
        use std::io::Write;
        self.validate()?;
        let parent = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or(std::path::Path::new("."));
        let mut file = tempfile::NamedTempFile::new_in(parent)?;
        file.write_all(&serde_json::to_vec_pretty(self).map_err(invalid)?)?;
        file.as_file().sync_all()?;
        file.persist_noclobber(path).map_err(|error| error.error)?;
        std::fs::File::open(parent)?.sync_all()
    }

    pub fn digest(&self) -> &str {
        &self.digest
    }

    pub(crate) fn required_models(&self) -> &[String] {
        &self.requires.models
    }

    pub fn policy_model_grant(&self) -> Option<&PolicyModelGrant> {
        self.policy_model_grant.as_ref()
    }

    pub(crate) fn history_max_entries(&self, rule_name: Option<&str>) -> usize {
        self.binding(Decision::Predict, rule_name).and_then(|binding| binding.history.as_ref())
            .map_or(16, |history| history.max_entries)
    }

    pub fn decision_inputs(&self, decision: Decision, rule_name: Option<&str>) -> Option<&[String]> {
        self.binding(decision, rule_name).map(|binding| binding.inputs.as_slice())
    }

    pub(crate) fn declarative_select(&self, active: usize) -> Option<(SelectOrder, usize)> {
        let binding = &self.decisions[&Decision::Select];
        binding.declarative_select().then(|| (binding.order.unwrap_or_default(), binding.select_slots(active)))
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
            let binding = &rule.decisions[&Decision::Launch];
            (rule.name.clone(), binding.launch_mode.map_or(Launch::Custom(binding.independent), Launch::Builtin))
        }).collect()
    }

    pub(crate) fn rebalance_enabled(&self) -> bool {
        !self.decisions[&Decision::Rebalance].disabled
    }

    pub(crate) fn exact_match(&self, rule_name: Option<&str>) -> Option<ExactMatch> {
        self.binding(Decision::Match, rule_name)?.exact
    }

    pub(crate) fn instrumentation_rules(&self) -> Vec<Value> {
        self.rules.iter().map(|rule| json!({
            "name": rule.name,
            "admit": {"include": rule.include, "exclude": rule.exclude,
                "check": rule.decisions.contains_key(&Decision::AdmitCheck)},
            "extent": {
                "max_steps": rule.decisions[&Decision::Extent].max_steps,
                "stop_at": rule.decisions[&Decision::Extent].stop_at,
                "custom": rule.decisions[&Decision::Extent].has_function(),
            },
            "effect": {
                "tools": rule.decisions[&Decision::Effect].tools,
                "default": rule.decisions[&Decision::Effect].default.unwrap_or_default(),
                "custom": rule.decisions[&Decision::Effect].has_function(),
            },
            "decision_inputs": Decision::INSTRUMENTATION.iter().filter_map(|&decision|
                self.decision_inputs(decision, Some(&rule.name)).map(|inputs| (decision.as_str(), inputs)))
                .collect::<BTreeMap<_, _>>(),
        })).collect()
    }

    pub fn runtime(&self) -> Option<&str> {
        self.runtime.as_deref()
    }

    pub(super) fn manifest(&self, local: bool) -> Value {
        let mut sources = self.files.clone();
        sources.extend(self.builtin_files.clone());
        let decisions: BTreeMap<_, _> = self.bindings()
            .filter(|(_, decision, _)| !local || Decision::INSTRUMENTATION.contains(decision))
            .filter(|(_, _, binding)| binding.has_function())
            .map(|(name, decision, binding)| (decision.route(name), binding)).collect();
        json!({"python": self.python, "files": sources, "decisions": decisions})
    }

    pub fn shared_script(&self) -> io::Result<String> {
        self.validate()?;
        if !self.bindings().any(|(_, decision, binding)|
            Decision::INSTRUMENTATION.contains(&decision) && binding.has_function()) {
            return Ok(String::new());
        }
        Ok(format!("import json\nMANIFEST = json.loads({})\n{RUNNER}",
            serde_json::to_string(&self.manifest(true).to_string())?))
    }

    pub(super) fn content_digest(&self) -> io::Result<String> {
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
        Ok(format!("{:x}", Sha256::digest(bytes)))
    }

    pub(super) fn validate(&self) -> io::Result<()> {
        require(self.version == 1, "unsupported compiled Policy version")?;
        require(
            self.decisions.keys().copied().collect::<BTreeSet<_>>() == Decision::GLOBAL.into(),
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
        for rule in &self.rules {
            require(!rule.name.trim().is_empty() && names.insert(&rule.name),
                "Policy rule names must be nonempty and unique")?;
            require(rule.include.iter().chain(&rule.exclude).all(AdmitFilter::valid),
                &format!("invalid admit filter in rule {}", rule.name))?;
            require(rule.decisions.keys().copied().filter(|decision| *decision != Decision::AdmitCheck)
                .collect::<BTreeSet<_>>() == Decision::LOCAL.into(),
                &format!("incomplete local Decision bindings in rule {}", rule.name))?;
        }
        for (_, decision, binding) in self.bindings() {
            validate_binding(decision, binding, &self.files)?;
        }
        require(self.requires.models.iter().all(|id| super::validation::model_id(id)),
            "requires.models must use provider/model format")?;
        require(self.requires.runtime_features.iter().all(|feature| !feature.trim().is_empty()),
            "requires.runtime_features must contain nonempty feature names")?;
        if let Some(grant) = &self.policy_model_grant {
            validate_model_grant(grant)?;
        }
        require(
            self.digest == self.content_digest()?,
            "compiled Policy digest mismatch",
        )
    }
}
