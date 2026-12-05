
use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const PROTOCOL_VERSION: u32 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResultStatus {
    Accepted,
    InProgress,
    Completed,
    Failed,
    PartiallyCompleted,
    NotApplicable,
    Unsupported,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EnvironmentState {
    Available,
    Suspended,
    Terminated,
    Cleaned,
    /// 各 Backend 的状态不一致，不能继续普通操作。
    PartiallyAvailable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Content {
    Process,
    Workspace,
    Memory,
    Io,
    Network,
    Resource,
    ControlSurface,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FollowUp {
    Suspend,
    Resume,
    Cleanup,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceNote {
    pub content: Content,
    pub note: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandOutput {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentLaunch {
    pub command: String,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    pub log: PathBuf,
    /// Optional execution identity supplied by the caller. The host belongs to the run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance_id: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeTool {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EffectMode {
    Allow,
    Simulate,
    #[default]
    Block,
    Deny,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum DomainEffect {
    Mode(EffectMode),
    Conditional(Vec<ConditionalEffect>),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConditionalEffect {
    pub mode: EffectMode,
    pub path: Option<String>,
    pub domain: Option<String>,
    pub method: Option<String>,
}

impl DomainEffect {
    pub fn upper_bound(&self) -> EffectMode {
        self.resolve(|_| true)
    }

    fn resolve(&self, matches: impl Fn(&ConditionalEffect) -> bool) -> EffectMode {
        match self {
            Self::Mode(mode) => *mode,
            Self::Conditional(rules) => rules.iter().filter(|rule| matches(rule))
                .map(|rule| rule.mode).max().unwrap_or(EffectMode::Allow),
        }
    }

    pub fn contains(&self, mode: EffectMode) -> bool {
        match self {
            Self::Mode(rule) => *rule == mode,
            Self::Conditional(rules) => rules.iter().any(|rule| rule.mode == mode),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DomainEffectRules {
    pub fs_read: Option<DomainEffect>,
    pub fs_write: Option<DomainEffect>,
    pub net_access: Option<DomainEffect>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EffectMatchKind {
    Path,
    Global,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EffectBlocked {
    pub action_id: String,
    pub attempt_id: String,
    pub rule_epoch: u64,
    pub domain: String,
    pub path: Option<String>,
    pub match_kind: EffectMatchKind,
    pub retryable: bool,
}

impl EffectBlocked {
    pub fn resolve(&self, rules: &DomainEffectRules) -> EffectMode {
        match (self.match_kind, self.domain.as_str(), self.path.as_deref()) {
            (EffectMatchKind::Path, "fs_read", Some(path)) => rules.resolve([EffectAccess::FsRead(path)]),
            (EffectMatchKind::Path, "fs_write", Some(path)) => rules.resolve([EffectAccess::FsWrite(path)]),
            (EffectMatchKind::Global, "fs_read", _) => rules.fs_read.as_ref().map_or(EffectMode::Allow, DomainEffect::upper_bound),
            (EffectMatchKind::Global, "fs_write", _) => rules.fs_write.as_ref().map_or(EffectMode::Allow, DomainEffect::upper_bound),
            _ => EffectMode::Deny,
        }
    }
}

pub enum EffectAccess<'a> {
    FsRead(&'a str),
    FsWrite(&'a str),
    NetAccess { domain: &'a str, method: &'a str },
}

impl DomainEffectRules {
    /// Resolve the least upper bound of all actions for the reported accesses.
    /// Backends supply their normalized execution targets, not tool arguments.
    pub fn resolve<'a>(&self, accesses: impl IntoIterator<Item = EffectAccess<'a>>) -> EffectMode {
        accesses.into_iter().map(|access| {
            let rules = match access {
                EffectAccess::FsRead(_) => &self.fs_read,
                EffectAccess::FsWrite(_) => &self.fs_write,
                EffectAccess::NetAccess { .. } => &self.net_access,
            };
            rules.as_ref().map_or(EffectMode::Allow, |rules| rules.resolve(|rule| match access {
                EffectAccess::FsRead(path) | EffectAccess::FsWrite(path) => {
                    rule.path.as_ref().is_none_or(|prefix| std::path::Path::new(path).starts_with(prefix))
                }
                EffectAccess::NetAccess { domain, method } => {
                    rule.domain.as_ref().is_none_or(|expected| domain.eq_ignore_ascii_case(expected))
                        && rule.method.as_ref().is_none_or(|expected| method.eq_ignore_ascii_case(expected))
                }
            }))
        }).max().unwrap_or(EffectMode::Allow)
    }
    pub fn is_empty(&self) -> bool {
        self.fs_read.is_none() && self.fs_write.is_none() && self.net_access.is_none()
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct EffectProtection {
    pub fs_cow: bool,
    pub fs_intercept: bool,
    pub net_intercept: bool,
    pub eec: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeCapabilities {
    #[serde(default)]
    pub effect_protection: EffectProtection,
    #[serde(default)]
    pub backends: Vec<String>,
    #[serde(default)]
    pub tools: Vec<RuntimeTool>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub features: Vec<String>,
    /// 能从父环境派生出具有独立身份和生命周期的子环境；不承诺复制内部资源。
    #[serde(default)]
    pub branch_environment: bool,
    /// `Some(false)` 表示 discard 可用，后台删除为 O(文件数)。`None` 表示未声明。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filesystem_fast_delete: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filesystem_fork_cost: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filesystem_btrfs_incremental_diff: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub freeze_mechanism: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filesystem_passthrough: Option<Vec<String>>,
    /// 包含状态目录的 overlay 挂载点在 fork 时使用 flatten（O(upper)）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state_directory_overlaps_mount: Option<Vec<String>>,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EnvironmentBase {
    #[default]
    Parent,
    Initial,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case")]
pub enum Operation {
    MaterializeAuthority,
    EstablishEnvironment,
    BindEffectRules { branch_id: String, rules: DomainEffectRules },
    LaunchAgent {
        agent: AgentLaunch,
    },
    BranchEnvironment {
        #[serde(default)]
        environment_base: EnvironmentBase,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        base_mark_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        agent: Option<AgentLaunch>,
    },
    AcceptEnvironment {
        /// Full acceptance can continue in the source if no state transfer is needed.
        source_environment_id: String,
        full: bool,
        /// None means Policy did not authorize part. Empty means results only.
        part: Option<PartSelection>,
        /// The caller owns a preceding SuspendEnvironment and the matching resume.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        target_suspended: bool,
    },
    SuspendEnvironment,
    ResumeEnvironment,
    CleanupEnvironment,
    ToolContext {
        tool_name: String,
    },
    MarkEnvironment { mark_id: String },
    ReleaseMark { mark_id: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PathScope {
    Workspace,
    Tmp,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum PartSelection {
    Results { results: Vec<PartResult> },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PartResult {
    pub id: String,
    pub files: Vec<String>,
}

impl PartSelection {
    pub(crate) fn is_notification_only(&self) -> bool {
        self.results_only()
    }

    pub fn results_only(&self) -> bool {
        match self {
            Self::Results { results } => results.iter().all(|result| result.files.is_empty()),
        }
    }

    pub fn valid_results(results: &[PartResult]) -> bool {
        let mut ids = std::collections::BTreeSet::new();
        !results.is_empty() && results.iter().all(|result| {
            !result.id.trim().is_empty() && ids.insert(&result.id) && {
                let mut files = std::collections::BTreeSet::new();
                result.files.iter().all(|path| {
                    path.starts_with('/') && !path.contains('\0')
                        && path[1..].split('/').all(|part| !matches!(part, "" | "." | ".."))
                        && files.insert(path)
                })
            }
        })
    }

    pub fn results_only_receipt(&self) -> Acceptance {
        match self {
            Self::Results { results } => Acceptance::PartResults {
                results: results.iter().filter(|result| result.files.is_empty())
                    .map(|result| result.id.clone()).collect(),
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct FilesystemConfirmation {
    #[serde(default)]
    pub target_paused: bool,
    #[serde(default)]
    pub context_ready: bool,
    #[serde(default)]
    pub snapshot_created: bool,
    #[serde(default)]
    pub metadata_durable: bool,
    #[serde(default)]
    pub writers_quiesced: bool,
    #[serde(default)]
    pub published: bool,
    #[serde(default)]
    pub refs_updated: bool,
    #[serde(default)]
    pub refs_released: bool,
    #[serde(default)]
    pub gc_eligible: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct FilesystemConflict {
    pub path: String,
    pub kind: String,
    pub reason: String,
    /// 仅需冲突路径时，可省略三方版本的内容摘要。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ours: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub theirs: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Acceptance {
    Full,
    PartResults { results: Vec<String> },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct FilesystemResult {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acceptance: Option<Acceptance>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub published_snapshot_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff_ref: Option<String>,
    #[serde(default)]
    pub confirmation: FilesystemConfirmation,
    #[serde(default)]
    pub conflicts: Vec<FilesystemConflict>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OperationRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trace_context: Option<crate::telemetry::Carrier>,
    pub request_id: String,
    /// Fences delayed filesystem results; legacy callers default to zero.
    #[serde(default)]
    pub generation: u64,
    /// Absent for establish. Never a proposed identity.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub environment_id: String,
    pub operation: Operation,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackendOutput {
    pub backend_id: String,
    pub output: CommandOutput,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackendState {
    pub backend_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<EnvironmentState>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OperationResult {
    pub request_id: String,
    /// Created Environment on successful establish/branch, target otherwise.
    /// Establish failures without a created Environment omit this field.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub environment_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_access: Option<ExecutionAccess>,
    pub status: ResultStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environment_state: Option<EnvironmentState>,
    pub can_accept_operations: bool,
    pub follow_up: Vec<FollowUp>,
    pub resources: Vec<ResourceNote>,
    pub remaining: Vec<ResourceNote>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub backend_states: Vec<BackendState>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub outputs: Vec<BackendOutput>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<CommandOutput>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filesystem: Option<FilesystemResult>,
}

/// Instrumentation treats Runtime endpoint addresses as opaque.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionAccess {
    pub transport: String,
    pub address: String,
    pub environment_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Event {
    pub environment_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    pub payload: EventPayload,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionIdentity {
    pub branch_id: String,
    pub action_id: String,
    pub attempt_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum EventPayload {
    FirstWrite {
        #[serde(flatten)]
        identity: ExecutionIdentity,
        cmd_id: u64,
        rule_epoch: u64,
        path: Option<String>,
    },
    OperationStarted {
        operation: Operation,
    },
    OperationFinished {
        result: OperationResult,
    },
    EnvironmentStateChanged {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        previous: Option<EnvironmentState>,
        current: EnvironmentState,
        reason: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "message", rename_all = "snake_case")]
pub enum AdapterMessage {
    Hello {
        protocol_version: u32,
        adapter_instance: String,
        #[serde(default)]
        capabilities: RuntimeCapabilities,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        backend_ids: Vec<String>,
    },
    Received {
        request_id: String,
    },
    Rejected {
        request_id: String,
        reason: String,
    },
    Result(OperationResult),
    Event(Event),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "message", rename_all = "snake_case")]
pub enum ControlMessage {
    Request(OperationRequest),
}
