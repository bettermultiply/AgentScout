use std::sync::atomic::{AtomicBool, Ordering};

use serde_json::Value;

use crate::protocol::contract::{
    BackendOutput, CommandOutput, EnvironmentState, FilesystemResult, RuntimeCapabilities,
};
use crate::runtime::launch_plan::LaunchFragment;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BackendContext {
    pub session_id: Option<u64>,
    pub operation_id: String,
    pub execution_identity: Option<crate::protocol::contract::ExecutionIdentity>,
    /// Original product tool call when one tool performs multiple operations.
    pub tool_call_id: Option<String>,
    pub generation: u64,
    pub task_id: Option<String>,
    pub environment_id: String,
    pub parent_environment_id: Option<String>,
    pub base_mark_id: Option<String>,
    pub target_mount_pid: Option<u32>,
    /// Match the recorded mount namespace before replay into `/proc/<pid>/root`.
    pub target_mount_namespace: Option<u64>,
    pub isolated_paths: Vec<crate::protocol::contract::IsolatedPathSpec>,
}

impl BackendContext {
    pub fn new(environment_id: impl Into<String>) -> Self {
        Self {
            environment_id: environment_id.into(),
            operation_id: String::new(),
            generation: 0,
            ..Self::default()
        }
    }
}

type OutputObserver = dyn Fn(super::execution_wire::Message) -> std::io::Result<()> + Send + Sync;

#[derive(Clone, Default)]
pub struct CancelHandle(std::sync::Arc<CancelState>);

#[derive(Default)]
struct CancelState {
    cancelled: AtomicBool,
    output: std::sync::Mutex<Option<Box<OutputObserver>>>,
}

impl CancelHandle {
    pub(crate) fn observe_output(
        &self,
        observer: impl Fn(super::execution_wire::Message) -> std::io::Result<()> + Send + Sync + 'static,
    ) {
        *self.0.output.lock().unwrap() = Some(Box::new(observer));
    }
    pub fn output(&self, value: Value) {
        let _ = self.output_message(value.into());
    }
    pub(crate) fn output_message(
        &self,
        message: super::execution_wire::Message,
    ) -> Result<(), BackendError> {
        if let Some(observer) = self.0.output.lock().unwrap().as_ref() {
            observer(message).map_err(|error| BackendError::new(error.to_string()))?;
        }
        Ok(())
    }
    pub fn reset(&self) {
        self.0.cancelled.store(false, Ordering::SeqCst);
    }

    pub fn cancel(&self) {
        self.0.cancelled.store(true, Ordering::SeqCst);
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.cancelled.load(Ordering::SeqCst)
    }
}

#[derive(Debug, Clone)]
pub struct BackendErrorInner {
    /// Identity allocated by Runtime when creation failed after resources existed.
    pub created_environment_id: Option<String>,
    pub message: String,
    pub cancelled: bool,
    pub error_category: String,
    pub completed: Vec<String>,
    pub remaining: Vec<String>,
    pub cleanup_failures: Vec<String>,
    pub outputs: Vec<BackendOutput>,
}

#[derive(Debug, Clone)]
pub struct BackendError(Box<BackendErrorInner>);

impl std::ops::Deref for BackendError {
    type Target = BackendErrorInner;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl std::ops::DerefMut for BackendError {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl BackendError {
    pub fn new(message: impl Into<String>) -> Self {
        Self(Box::new(BackendErrorInner {
            created_environment_id: None,
            message: message.into(),
            cancelled: false,
            error_category: "backend_error".into(),
            completed: Vec::new(),
            remaining: Vec::new(),
            cleanup_failures: Vec::new(),
            outputs: Vec::new(),
        }))
    }

    pub fn operation_error(message: impl Into<String>, category: impl Into<String>) -> Self {
        let category = category.into();
        let mut err = Self::new(message);
        err.cancelled = category == "cancelled";
        err.error_category = category;
        err
    }

    pub fn interrupted() -> Self {
        let mut err = Self::new("operation interrupted by suspend/terminate");
        err.cancelled = true;
        err
    }

    pub fn with_completed(mut self, completed: Vec<String>) -> Self {
        self.completed = completed;
        self
    }

    pub fn with_remaining(mut self, remaining: Vec<String>) -> Self {
        self.remaining = remaining;
        self
    }

    pub fn with_outputs(mut self, outputs: Vec<BackendOutput>) -> Self {
        self.outputs = outputs;
        self
    }

    pub fn add_cleanup_failure(&mut self, backend_id: impl Into<String>, message: impl AsRef<str>) {
        self.cleanup_failures
            .push(format!("{}: {}", backend_id.into(), message.as_ref()));
    }

    pub fn is_partial(&self) -> bool {
        !self.completed.is_empty() || self.cancelled || !self.cleanup_failures.is_empty()
    }

    pub fn into_inner(self) -> BackendErrorInner {
        *self.0
    }
}

impl std::fmt::Display for BackendError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)?;
        if !self.completed.is_empty() {
            write!(formatter, "; completed={:?}", self.completed)?;
        }
        if !self.remaining.is_empty() {
            write!(formatter, "; remaining={:?}", self.remaining)?;
        }
        if !self.cleanup_failures.is_empty() {
            write!(formatter, "; cleanup_failures={:?}", self.cleanup_failures)?;
        }
        Ok(())
    }
}

impl std::error::Error for BackendError {}

#[derive(Debug, Clone, Default)]
pub struct BackendExecution {
    pub outputs: Vec<BackendOutput>,
    pub primary_backend: Option<String>,
}

impl BackendExecution {
    pub fn single(backend_id: impl Into<String>, output: CommandOutput) -> Self {
        Self {
            outputs: vec![BackendOutput {
                backend_id: backend_id.into(),
                output,
            }],
            primary_backend: None,
        }
    }

    /// 只有恰好一个 Backend 输出，或 Policy 明确选择了主 Backend 时，
    /// 旧的单 output 字段才有定义。
    pub fn single_output(&self) -> Option<CommandOutput> {
        if let Some(backend_id) = &self.primary_backend {
            return self
                .outputs
                .iter()
                .find(|value| &value.backend_id == backend_id)
                .map(|value| value.output.clone());
        }
        (self.outputs.len() == 1).then(|| self.outputs[0].output.clone())
    }
}

#[derive(Clone, Copy)]
pub enum BackendAction<'a> {
    EnvironmentOperation {
        operation: &'a str,
        arguments: &'a super::execution_wire::Message,
    },
    InvokeTool {
        name: &'a str,
        arguments: &'a Value,
    },
    ToolContext {
        name: &'a str,
    },
}

impl BackendAction<'_> {
    pub fn unsupported(self) -> BackendError {
        let action = match self {
            Self::EnvironmentOperation { operation, .. } => operation,
            Self::InvokeTool { name, .. } | Self::ToolContext { name } => name,
        };
        BackendError::operation_error(
            format!("backend does not support action {action}"),
            "unsupported",
        )
    }
}

pub enum BackendActionResult {
    Environment(super::execution_wire::Message),
    Tool(BackendExecution),
}

impl BackendActionResult {
    pub fn into_environment(self) -> Result<super::execution_wire::Message, BackendError> {
        match self {
            Self::Environment(message) => Ok(message),
            Self::Tool(_) => Err(BackendError::new(
                "expected an environment operation result",
            )),
        }
    }

    pub fn into_tool(self) -> Result<BackendExecution, BackendError> {
        match self {
            Self::Tool(execution) => Ok(execution),
            Self::Environment(_) => Err(BackendError::new("expected a tool result")),
        }
    }
}

pub trait Backend: Send + Sync {
    #[doc(hidden)]
    fn network_config(&self) -> Option<&super::backends::network::NetworkConfig> { None }
    #[doc(hidden)]
    fn configure_network(&self, _config: &super::backends::network::NetworkConfig) {}
    fn set_net_signal_sink(&self, _sink: Option<super::backends::network::NetSignalSink>) {}
    fn set_first_write_sink(&self, _sink: Option<super::backends::filesystem::FirstWriteSink>) {}
    fn set_fork_point_sink(&self, _sink: Option<super::backends::filesystem::ForkPointSink>) {}
    fn bind_effect_rules(&self, _context: &BackendContext, _branch_id: &str, _rules: &crate::protocol::contract::DomainEffectRules) -> Result<(), BackendError> {
        Ok(())
    }
    fn cancel_tool_writers(&self, _context: &BackendContext) -> Result<(), BackendError> {
        Ok(())
    }

    /// 等所有写者与候选工作结束后调用。非文件系统 Backend 无需复制到宿主。
    fn materialize(&self, _context: &BackendContext) -> Result<FilesystemResult, BackendError> {
        Ok(FilesystemResult::default())
    }
    fn backend_id(&self) -> &str {
        "backend"
    }

    fn capabilities(&self) -> RuntimeCapabilities {
        RuntimeCapabilities::default()
    }

    fn establish(&self, context: &BackendContext) -> Result<(), BackendError>;

    fn execute(
        &self,
        _context: &BackendContext,
        action: BackendAction<'_>,
        _cancel: &CancelHandle,
    ) -> Result<BackendActionResult, BackendError> {
        Err(action.unsupported())
    }

    fn mark_environment(
        &self,
        _context: &BackendContext,
        _mark_id: &str,
    ) -> Result<bool, BackendError> {
        Ok(false)
    }

    fn release_mark(&self, _context: &BackendContext, _mark_id: &str) -> Result<(), BackendError> {
        Ok(())
    }

    fn branch(
        &self,
        context: &BackendContext,
        parent: &str,
        child: &str,
    ) -> Result<(), BackendError>;

    fn acceptance_state_is_shared(&self) -> bool {
        false
    }

    fn supports_state_transfer(&self) -> bool {
        false
    }

    fn drain_acceptance(&self, _source: &BackendContext) -> Result<(), BackendError> {
        Err(BackendError::new(
            "backend cannot confirm acceptance writer drain",
        ))
    }

    fn accept_state(
        &self,
        _target: &BackendContext,
        _source: &str,
        _full: bool,
        _part: Option<&crate::protocol::contract::PartSelection>,
    ) -> Result<FilesystemResult, BackendError> {
        Err(BackendError::new("backend does not support state transfer"))
    }

    fn promote(&self, _context: &BackendContext) -> Result<(), BackendError> {
        Ok(())
    }

    fn suspend(&self, context: &BackendContext) -> Result<(), BackendError>;
    fn resume(&self, context: &BackendContext) -> Result<(), BackendError>;
    fn terminate(&self, context: &BackendContext) -> Result<(), BackendError>;
    fn cleanup(&self, context: &BackendContext) -> Result<(), BackendError>;
    fn state(&self, environment_id: &str) -> Option<EnvironmentState>;

    fn environments(&self) -> Vec<String>;

    fn shutdown(&self) -> Result<(), BackendError> {
        let mut failures = Vec::new();
        for environment_id in self.environments() {
            let context = BackendContext::new(&environment_id);
            if let Err(error) = self.terminate(&context) {
                failures.push(format!("{environment_id}: terminate failed: {error}"));
            }
            if let Err(error) = self.cleanup(&context) {
                failures.push(format!("{environment_id}: cleanup failed: {error}"));
            }
        }
        if failures.is_empty() {
            Ok(())
        } else {
            Err(BackendError::new(format!(
                "Runtime shutdown partially failed: {}",
                failures.join("; ")
            )))
        }
    }

    fn launch_fragment(
        &self,
        _context: &BackendContext,
        _launch: &crate::protocol::contract::AgentLaunch,
    ) -> Result<LaunchFragment, BackendError> {
        Ok(LaunchFragment::default())
    }

    /// Start the Environment's execution separately from the run host.
    /// A retry must reuse any resource already started for this Environment.
    fn start_environment_execution(
        &self,
        _context: &BackendContext,
        _launch: &crate::protocol::contract::AgentLaunch,
    ) -> Result<(), BackendError> {
        Ok(())
    }

    fn compare_paths(
        &self,
        _context: &BackendContext,
        _source_environment_id: &str,
        _files: &[String],
        _dirs: &[String],
    ) -> Result<crate::protocol::contract::PathComparison, BackendError> {
        Ok(crate::protocol::contract::PathComparison::default())
    }
}
