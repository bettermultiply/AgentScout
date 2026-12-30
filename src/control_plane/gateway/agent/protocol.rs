fn default_true() -> bool { true }

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::Value;


#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BranchRole {
    Authority,
    Candidate,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BlockedReason {
    ExtentReached,
    Rebalanced,
    EffectGate,
    EffectWriteHeld,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommandOperation {
    PrepareAcceptance,
    CancelAcceptance,
    Abort,
    Promote,
    ResolvePending,
    DeliverResults,
    Discard,
    Cleanup,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommandStatus {
    Accepted,
    Started,
    Applied,
    Rejected,
    Failed,
    Timeout,
    Cancelled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionKind {
    ModelInference,
    ToolExecution,
    StartSubagent,
    SendMessage,
    Wait,
    Finish,
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BeforeActionRequest {
    pub task_id: String,
    #[serde(default)]
    pub policy_digest: Option<String>,
    pub branch_id: String,
    pub action_id: String,
    pub action_kind: ActionKind,
    pub name: String,
    #[serde(default)]
    pub arguments: Value,
    #[serde(default)]
    pub checkpoint: Option<Value>,
    #[serde(default)]
    pub workspace: Option<PathBuf>,
    #[serde(default)]
    pub collect_yield: bool,
    #[serde(default = "default_true")]
    pub admit: bool,
    pub timestamp_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionStatus {
    Succeeded,
    Failed,
    Cancelled,
    TimedOut,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdapterCapabilities {
    #[serde(rename = "preExecutionInterception")]
    pub pre_execution_interception: bool,
    #[serde(rename = "modelInferencePreExecutionInterception")]
    pub model_inference_pre_execution_interception: bool,
    #[serde(rename = "subagentPreExecutionInterception")]
    pub subagent_pre_execution_interception: bool,
    #[serde(rename = "checkpointContinuation")]
    pub checkpoint_continuation: bool,
    #[serde(rename = "independentCandidateSession")]
    pub independent_candidate_session: bool,
    #[serde(rename = "cancelCompletion")]
    pub cancel_completion: bool,
    #[serde(rename = "toolResultInjection")]
    pub tool_result_injection: bool,
}

impl AgentCommand {
    pub fn branch_id(&self) -> &str {
        match self {
            Self::UiPromptAnswer { branch_id, .. }
            | Self::GetCommands { branch_id, .. }
            | Self::Model { branch_id, .. }
            | Self::ContinueCandidate { branch_id, .. }
            | Self::LocalPolicy { branch_id, .. }
            | Self::Prompt { branch_id, .. }
            | Self::Abort { branch_id, .. }
            | Self::Pause { branch_id }
            | Self::Resume { branch_id }
            | Self::StartCandidate { branch_id, .. }
            | Self::DeliverResults { branch_id, .. }
            | Self::ResolvePending { branch_id, .. }
            | Self::ReleaseWriteResults { branch_id, .. }
            | Self::ActionEffectResolution { branch_id, .. }
            | Self::StartBranch { branch_id, .. }
            | Self::PrepareAcceptance { branch_id, .. }
            | Self::CancelAcceptance { branch_id, .. }
            | Self::Promote { branch_id, .. }
            | Self::Discard { branch_id, .. }
            | Self::Cleanup { branch_id, .. } => branch_id,
        }
    }
}

fn deserialize_notification<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    let text = String::deserialize(deserializer)?;
    if text.trim().is_empty() {
        return Err(serde::de::Error::custom("notification must be nonblank"));
    }
    Ok(Some(text))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "snake_case", deny_unknown_fields)]
pub enum ActionEffectResolution {
    Discard,
    Deliver {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        override_output: Option<Value>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "command", rename_all = "snake_case")]
pub enum AgentCommand {
    UiPromptAnswer {
        branch_id: String,
        prompt_id: String,
        answer: Value,
        cancelled: bool,
        reason: Option<String>,
    },
    GetCommands {
        branch_id: String,
        request_id: String,
    },
    Model {
        branch_id: String,
        model: String,
    },
    ContinueCandidate {
        branch_id: String,
        generation: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        thinking: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        candidate_guidance: Option<String>,
    },
    LocalPolicy {
        branch_id: String,
        policy_digest: String,
        effect: Value,
        rules: Vec<Value>,
    },
    Prompt {
        branch_id: String,
        prompt: String,
    },
    Abort {
        branch_id: String,
        command_id: String,
        generation: u64,
    },
    Pause {
        branch_id: String,
    },
    Resume {
        branch_id: String,
    },
    StartCandidate {
        branch_id: String,
        environment_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        execution_access: Option<crate::protocol::contract::ExecutionAccess>,
        parent_branch_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rule_name: Option<String>,
        operation_id: String,
        tool_name: String,
        workspace: PathBuf,
        prediction: Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        base_chance_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        proposal_provenance: Option<Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        speculation_kind: Option<ActionKind>,
        #[serde(default, skip_serializing_if = "Value::is_null")]
        model_options: Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        checkpoint: Option<Value>,
        #[serde(default)]
        command_id: String,
        #[serde(default)]
        generation: u64,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        history: Vec<Value>,
    },
    ReleaseWriteResults {
        branch_id: String,
        promotion: u64,
    },
    ActionEffectResolution {
        branch_id: String,
        action_id: String,
        generation: u64,
        resolution: ActionEffectResolution,
    },
    DeliverResults {
        branch_id: String,
        source_branch_id: String,
        results: Vec<crate::control_plane::speculative_tree::NotifiedResult>,
        #[serde(default)]
        command_id: String,
        #[serde(default)]
        generation: u64,
    },
    ResolvePending {
        branch_id: String,
        operation_id: String,
        accepted: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        outcome: Option<Value>,
        #[serde(default)]
        command_id: String,
        #[serde(default)]
        generation: u64,
    },
    StartBranch {
        branch_id: String,
        environment_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        execution_access: Option<crate::protocol::contract::ExecutionAccess>,
        role: BranchRole,
        workspace: PathBuf,
        prompt: String,
    },
    PrepareAcceptance {
        branch_id: String,
        authority_branch_id: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        target_suspended: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        keep_candidate: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        part: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reuse_tool_result: Option<Value>,
        command_id: String,
        generation: u64,
    },
    CancelAcceptance {
        branch_id: String,
        command_id: String,
        generation: u64,
    },
    Promote {
        branch_id: String,
        parent_branch_id: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        replace: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        execution_access: Option<crate::protocol::contract::ExecutionAccess>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        part: bool,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        results: Vec<crate::control_plane::speculative_tree::NotifiedResult>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reuse_tool_result: Option<Value>,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "deserialize_notification"
        )]
        notification: Option<String>,
        #[serde(default)]
        command_id: String,
        #[serde(default)]
        generation: u64,
    },
    Discard {
        branch_id: String,
        #[serde(default)]
        command_id: String,
        #[serde(default)]
        generation: u64,
    },
    Cleanup {
        branch_id: String,
        workspace: PathBuf,
        #[serde(default)]
        command_id: String,
        #[serde(default)]
        generation: u64,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UiPrompt {
    pub kind: String,
    pub title: String,
    pub message_text: Option<String>,
    pub options: Vec<String>,
    pub placeholder: Option<String>,
    pub prefill: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "message", rename_all = "snake_case")]
pub enum AgentMessage {
    ActionEffectHeld {
        branch_id: String,
        action_id: String,
        generation: u64,
        effect: Value,
        #[serde(default)]
        action_net_accesses: Value,
        #[serde(default)]
        action_writes: Value,
    },
    EffectWriteHeld {
        branch_id: String,
        action_id: String,
        rule_epoch: u64,
        promotion: u64,
    },
    UiPromptRequested {
        branch_id: String,
        prompt_id: String,
        #[serde(flatten)]
        prompt: UiPrompt,
    },
    UiPromptCancelled {
        branch_id: String,
        prompt_id: String,
    },
    UiNotification {
        branch_id: String,
        text: String,
        level: String,
    },
    CommandsListed {
        branch_id: String,
        request_id: String,
        commands: Value,
    },
    TurnFailed {
        branch_id: String,
        reason: String,
    },
    ModelChanged {
        branch_id: String,
        model: String,
        error: Option<String>,
    },
    Output {
        branch_id: String,
        #[serde(default)]
        action_id: Option<String>,
        text: String,
    },
    TurnCompleted {
        branch_id: String,
    },
    ActionStarted {
        task_id: String,
        branch_id: String,
        action_id: String,
        action_kind: ActionKind,
        #[serde(default)]
        parent_action_id: Option<String>,
        name: String,
        arguments: Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        checkpoint: Option<Value>,
        timestamp_ms: u64,
    },
    BeforeActionRequest(BeforeActionRequest),
    Transcript {
        branch_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_entry_id: Option<String>,
        entry: Value,
    },
    BranchReleased {
        branch_id: String,
    },
    AgentSessionReleased {
        branch_id: String,
    },
    AgentConnected {
        agent_id: String,
        capabilities: AdapterCapabilities,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        models: Vec<String>,
    },
    AdapterCapabilityGap {
        branch_id: String,
        capability: String,
        status: String,
        reason: String,
    },
    BranchStarted {
        branch_id: String,
    },
    ActionFinished {
        task_id: String,
        branch_id: String,
        action_id: String,
        action_kind: ActionKind,
        status: ActionStatus,
        result: Value,
        // Model evidence may include `arbitration_waiting: true` when the adapter
        // has parked the next action at this model's result boundary.
        #[serde(default)]
        evidence: Option<Value>,
        timestamp_ms: u64,
    },
    ActionProgress {
        task_id: String,
        branch_id: String,
        action_id: String,
        action_kind: ActionKind,
        #[serde(default)]
        output_chars: usize,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output_tokens: Option<u64>,
        #[serde(default)]
        approx_tokens: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        phase: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        tool_names: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        thinking: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        text: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        toolcall: Option<String>,
        #[serde(default)]
        source_truncated: bool,
        timestamp_ms: u64,
    },
    ModelRequest {
        branch_id: String,
        action_id: String,
        request_id: String,
        authority: bool,
        synthetic: bool,
        assets: Vec<Value>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        suppressed_assets: Vec<Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        messages: Option<Vec<Value>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parameters: Option<Value>,
    },
    PhaseTiming {
        task_id: String,
        branch_id: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        action_id: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        decision: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rule_name: Option<String>,
        phase: String,
        started_at_ms: u64,
        ended_at_ms: u64,
    },
    Usage {
        branch_id: String,
        #[serde(default)]
        action_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        status: Option<ActionStatus>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        synthetic: Option<bool>,
        model: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        thinking_level: Option<String>,
        usage: Value,
        started_at_ms: u64,
        finished_at_ms: u64,
    },
    BranchFailed {
        branch_id: String,
        reason: String,
    },
    AgentReady {
        agent_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session: Option<serde_json::Value>,
    },
    AgentDisconnected {
        agent_id: String,
    },
    AgentFailed {
        agent_id: String,
        reason: String,
    },
    SessionHistory {
        branch_id: String,
        entries: Vec<Value>,
    },
    AgentReleased {
        agent_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session: Option<serde_json::Value>,
    },
    BranchCreated {
        branch_id: String,
    },
    BranchReady {
        branch_id: String,
    },
    EnvironmentRequested {
        branch_id: String,
    },
    BranchSuspended {
        branch_id: String,
        reason: BlockedReason,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
    },
    BranchResumed {
        branch_id: String,
    },
    CommandResult {
        command_id: String,
        branch_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        operation_id: Option<String>,
        operation: CommandOperation,
        status: CommandStatus,
        generation: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "payload", rename_all = "snake_case")]
pub enum AgentWireMessage {
    Command(AgentCommand),
    Delivery {
        id: u64,
        command: AgentCommand,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        trace_context: Option<crate::telemetry::Carrier>,
    },
    Received { id: u64 },
    ModelComplete {
        request_id: u64,
        provider: String,
        model: String,
        prompt: String,
        max_tokens: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        thinking: Option<String>,
        timeout_ms: u64,
        trace_context: Option<crate::telemetry::Carrier>,
    },
    ModelCancel { request_id: u64 },
    ReplayEffect { request_id: u64, branch_id: String, op_id: String, tool: String, arguments: Value },
    ReplayEffectResult { request_id: u64, error: Option<String> },
    ModelResult {
        request_id: u64,
        text: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        usage: Option<Value>,
    },
    Message(AgentMessage),
}
