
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

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Binding {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(super) file: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(super) function: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) rules: Option<Vec<BTreeMap<String, Value>>>,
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
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct HistoryInput {
    pub mode: String,
    pub max_entries: usize,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Definition {
    pub(super) version: u32,
    pub(super) language: String,
    pub(super) files: Vec<String>,
    pub(super) fidelity: String,
    #[serde(default)]
    pub(super) runtime: Option<String>,
    pub(super) decisions: BTreeMap<String, Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy_model_grant: Option<PolicyModelGrant>,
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
    parameters: BTreeMap<Decision, BTreeMap<String, Value>>,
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
        let decisions: BTreeMap<Decision, Parameters> =
            serde_json::from_value(record["decisions"].clone())?;
        Ok(Some(Self {
            name: policy_name(&source)?,
            source: Some(source),
            parameters: decisions.into_iter().map(|(decision, binding)| (decision, binding.policy_config)).collect(),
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
    pub(super) digest: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) policy_model_grant: Option<PolicyModelGrant>,
}

impl CompiledPolicy {
    pub(crate) fn record(&self, selected: &std::path::Path) -> io::Result<PolicyRecord> {
        Ok(PolicyRecord {
            name: policy_name(selected)?,
            source: Some(self.source.clone()),
            parameters: self.decisions.iter().map(|(&decision, binding)| (decision, binding.policy_config.clone())).collect(),
        })
    }

    pub(crate) fn apply_parameters(&mut self, record: &PolicyRecord) -> io::Result<()> {
        for (decision, parameters) in &record.parameters {
            self.decisions.get_mut(decision).ok_or_else(|| invalid("missing Policy Decision"))?
                .policy_config = parameters.clone();
        }
        self.digest = self.content_digest()?;
        self.validate()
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

    pub fn policy_model_grant(&self) -> Option<&PolicyModelGrant> {
        self.policy_model_grant.as_ref()
    }

    pub(crate) fn history_max_entries(&self) -> usize {
        self.decisions.get(&Decision::Predict).and_then(|binding| binding.history.as_ref())
            .map_or(16, |history| history.max_entries)
    }

    pub fn decision_inputs(&self, decision: Decision) -> Option<&[String]> {
        self.decisions
            .get(&decision)
            .map(|binding| binding.inputs.as_slice())
    }

    pub fn has_decision(&self, decision: Decision) -> bool {
        self.decisions.contains_key(&decision)
    }

    pub fn runtime(&self) -> Option<&str> {
        self.runtime.as_deref()
    }

    pub(super) fn manifest(&self, local: bool) -> Value {
        let mut sources = self.files.clone();
        sources.extend(self.builtin_files.clone());
        let decisions: BTreeMap<_, _> = self.decisions.iter().filter(|(decision, _)| **decision != Decision::OpportunityPass && (!local || matches!(decision, Decision::FeasibilityPass | Decision::Extent | Decision::Effect))).collect();
        json!({"python": self.python, "files": sources, "decisions": decisions})
    }

    pub fn shared_script(&self) -> io::Result<String> {
        self.validate()?;
        Ok(format!("import json\nMANIFEST = json.loads({})\n{RUNNER}",
            serde_json::to_string(&self.manifest(true).to_string())?))
    }

    pub fn opportunity(&self) -> &[BTreeMap<String, Value>] {
        self.decisions[&Decision::OpportunityPass].rules.as_deref().unwrap_or_default()
    }

    pub(crate) fn independent_launch(&self) -> bool {
        self.decisions[&Decision::Launch].independent
    }

    pub(super) fn content_digest(&self) -> io::Result<String> {
        let content = (
            self.version,
            &self.python,
            &self.files,
            &self.runtime,
            &self.decisions,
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
            self.decisions.keys().copied().collect::<BTreeSet<_>>() == Decision::ALL.into(),
            "incomplete Decision bindings",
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
        for (&decision, binding) in &self.decisions {
            validate_binding(decision, binding, &self.files)?;
        }
        if let Some(grant) = &self.policy_model_grant {
            validate_model_grant(grant)?;
        }
        require(
            self.digest == self.content_digest()?,
            "compiled Policy digest mismatch",
        )
    }
}
