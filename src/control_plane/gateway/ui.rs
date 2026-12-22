use crate::control_plane::history::{HistoryError, HistoryRunsResponse};
use crate::control_plane::observation::StateEventSet;
use crate::control_plane::ui_projection::UiProjection;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

mod http;
pub use http::{LoopbackAddress, Server, start};

pub trait Presentation: Send + Sync {
    fn input_status(&self) -> serde_json::Value;
    fn conversation(&self, branch: &str) -> Option<serde_json::Value>;
}

#[derive(Clone, Copy)]
pub struct Assets {
    pub index_html: &'static [u8],
    pub app_js: &'static [u8],
    pub app_css: &'static [u8],
    pub favicon_svg: &'static [u8],
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum Request {
    UiPromptAnswer {
        prompt_id: String,
        answer: serde_json::Value,
        #[serde(default)]
        cancelled: bool,
    },
    GetCommands {
        request_id: String,
    },
    Model {
        model: String,
        #[serde(default)]
        thinking: Option<String>,
    },
    Prompt {
        prompt: String,
    },
    ResolveMaterialization {
        resolution: crate::protocol::contract::MaterializationResolution,
    },
    Interrupt,
    Shutdown,
}

#[derive(Clone)]
pub struct Connection {
    reader: UiProjection,
    deliver: Arc<dyn Fn(Request) -> Result<(), String> + Send + Sync>,
}

impl Connection {
    pub fn new(
        reader: UiProjection,
        deliver: impl Fn(Request) -> Result<(), String> + Send + Sync + 'static,
    ) -> Self {
        Self {
            reader,
            deliver: Arc::new(deliver),
        }
    }

    pub fn request(&self, request: Request) -> Result<(), String> {
        if !self.reader.connected() {
            return Err("Control plane disconnected".into());
        }
        (self.deliver)(request)
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateRunRequest {
    pub workspace: Option<String>,
    pub policy: Option<String>,
    pub model: Option<String>,
    pub thinking: Option<String>,
}

#[derive(Debug)]
pub enum RequestError {
    BadRequest(String),
    NotFound(String),
    Conflict(String),
    Unavailable(String),
}

impl RequestError {
    pub fn status(&self) -> &'static str {
        match self {
            Self::BadRequest(_) => "400 Bad Request",
            Self::NotFound(_) => "404 Not Found",
            Self::Conflict(_) => "409 Conflict",
            Self::Unavailable(_) => "503 Service Unavailable",
        }
    }

    pub fn message(&self) -> &str {
        match self {
            Self::BadRequest(msg)
            | Self::NotFound(msg)
            | Self::Conflict(msg)
            | Self::Unavailable(msg) => msg,
        }
    }
}

#[derive(Serialize)]
pub struct PoliciesResponse {
    pub default_policy: String,
    pub policies: Vec<String>,
}

pub trait RunHost: Send + Sync {
    fn list_policies(&self) -> Result<PoliciesResponse, HistoryError>;
    fn list_runs(&self) -> Result<HistoryRunsResponse, HistoryError>;
    fn create_run(&self, request: CreateRunRequest) -> Result<String, RequestError>;
    fn live_projection(&self, run_id: &str) -> Option<UiProjection>;
    fn state_event_set(
        &self,
        run_id: &str,
        task_id: Option<&str>,
    ) -> Result<StateEventSet, HistoryError>;
    fn conversation(
        &self,
        run_id: &str,
        branch_id: &str,
    ) -> Result<serde_json::Value, HistoryError>;
    fn input_status(&self, run_id: &str) -> Result<serde_json::Value, HistoryError>;
    fn send_request(&self, run_id: &str, request: Request) -> Result<bool, RequestError>;
    fn shutdown_server(&self);
    fn wake_all_readers(&self);
}
