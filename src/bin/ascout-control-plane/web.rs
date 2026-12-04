use super::{config, execution, foreground, make_runtime_config, ui, validate_explicit_runtime_workspace};
use ascout::control_plane::{
    coordination::{execution as coordinator, resume::EndedRun, session},
    gateway::ui::{Assets, CreateRunRequest, Request, RequestError, RunHost},
    history::{HistoryError, HistoryRunsResponse, HistoryStore},
    ledger::Ledger,
    observation::StateEventSet,
    policy::PolicyRecord,
    system_log::SystemLog,
    ui_projection::UiProjection,
};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
    time::Duration,
};

#[derive(Clone)]
pub struct WebLaunchTemplate {
    pub runs_dir: PathBuf,
    pub policy_dir: PathBuf,
    pub default_policy_path: PathBuf,
    pub agent: foreground::Agent,
    pub pi_root: Option<PathBuf>,
    pub pi_agent_dir: Option<PathBuf>,
    pub default_workspace: PathBuf,
    pub runtime_option: Option<PathBuf>,
    pub backend: String,
    pub default_model: Option<String>,
    pub default_thinking: Option<String>,
    pub explicit_models: Option<PathBuf>,
    pub system_log: SystemLog,
    pub adapter_override: Option<PathBuf>,
}

#[derive(Clone)]
struct LiveRunEntry {
    projection: UiProjection,
    interface: ui::Interface,
    connection: ascout::control_plane::gateway::ui::Connection,
}

#[derive(Clone)]
pub struct WebRunManager {
    history: HistoryStore,
    template: Arc<WebLaunchTemplate>,
    live: Arc<Mutex<HashMap<String, LiveRunEntry>>>,
    workers: Arc<Mutex<Vec<JoinHandle<()>>>>,
    server_shutdown: Arc<AtomicBool>,
}

impl WebRunManager {
    pub fn new(default_run_id: String, template: WebLaunchTemplate) -> Self {
        let history = HistoryStore::new(template.runs_dir.clone(), default_run_id.clone());
        Self {
            history,
            template: Arc::new(template),
            live: Default::default(),
            workers: Default::default(),
            server_shutdown: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn should_exit(&self) -> bool {
        self.server_shutdown.load(Ordering::Acquire) || execution::shutdown_requested()
    }

    fn spawn_run(
        &self,
        run_id: String,
        run_lock: fs::File,
        prepared: session::Prepared,
    ) -> Result<LiveRunEntry, RequestError> {
        let run_dir = prepared.run_dir().to_path_buf();
        let ledger = Ledger::open(&run_dir.join("events.jsonl"))
            .map_err(|error| RequestError::Unavailable(format!("Cannot open ledger: {error}")))?;
        let projection =
            UiProjection::new(ledger.reader()).with_log(self.template.system_log.clone());
        let interface = ui::Interface::new(projection.clone());
        let (events, receiver) = mpsc::channel();
        let connection = coordinator::ui_connection(projection.clone(), events.clone());
        let entry = LiveRunEntry {
            projection: projection.clone(),
            interface: interface.clone(),
            connection,
        };

        {
            let mut live = self.live.lock().unwrap();
            if live.contains_key(&run_id) {
                return Err(RequestError::Conflict(format!(
                    "Run {run_id} is already active"
                )));
            }
            live.insert(run_id.clone(), entry.clone());
        }

        let live_map = self.live.clone();
        let template = self.template.clone();
        let worker_run_id = run_id.clone();
        let handle = thread::Builder::new()
            .name(format!("run-{run_id}"))
            .spawn(move || {
                let _lock = run_lock;
                let result = foreground::run_headless(
                    prepared,
                    ledger,
                    interface,
                    (events, receiver),
                    template.agent,
                    template.pi_root.as_deref(),
                    template.pi_agent_dir.as_deref(),
                    &template.system_log,
                    template.adapter_override.as_deref(),
                );
                if let Err(error) = result {
                    let _ = template.system_log.write(
                        "ERROR",
                        "web-run",
                        Some(&worker_run_id),
                        &error.to_string(),
                    );
                }
                live_map.lock().unwrap().remove(&worker_run_id);
            })
            .map_err(|error| {
                self.live.lock().unwrap().remove(&run_id);
                RequestError::Unavailable(format!("Cannot spawn run worker: {error}"))
            })?;

        let mut workers = self.workers.lock().unwrap();
        workers.retain(|worker| !worker.is_finished());
        workers.push(handle);

        Ok(entry)
    }

    fn resolve_runtime_config(
        &self,
        run_dir: &Path,
        workspace: &Path,
    ) -> Result<PathBuf, RequestError> {
        if let Some(path) = &self.template.runtime_option {
            let bytes = fs::read(path).map_err(|error| {
                RequestError::BadRequest(format!(
                    "Runtime config {} cannot be opened: {error}",
                    path.display()
                ))
            })?;
            let value: Value = serde_json::from_slice(&bytes).map_err(|error| {
                RequestError::BadRequest(format!(
                    "Runtime config {} is not valid JSON: {error}",
                    path.display()
                ))
            })?;
            validate_explicit_runtime_workspace(path, &value, workspace)
                .map_err(|error| RequestError::BadRequest(error.to_string()))?;
            Ok(path.clone())
        } else if self.template.backend == "filesystem" {
            make_runtime_config(run_dir, workspace)
                .map_err(|error| RequestError::Unavailable(error.to_string()))
        } else {
            Err(RequestError::BadRequest(
                "No Runtime selected. Configure runtime_config or filesystem backend".into(),
            ))
        }
    }

    fn resume_run(&self, run_id: &str) -> Result<LiveRunEntry, RequestError> {
        HistoryStore::validate_run_id(run_id)
            .map_err(|error| RequestError::BadRequest(error.to_string()))?;
        if matches!(self.template.agent, foreground::Agent::Dsh) {
            return Err(RequestError::BadRequest(
                "Resuming a run is only supported by the Pi driver".into(),
            ));
        }
        let run_dir = self.template.runs_dir.join(run_id);
        if !run_dir.is_dir() || !run_dir.join("events.jsonl").is_file() {
            return Err(RequestError::NotFound(format!("Unknown run: {run_id}")));
        }
        let run_dir = fs::canonicalize(&run_dir)
            .map_err(|error| RequestError::Unavailable(error.to_string()))?;
        let run_lock = foreground::lock_run(run_id, &run_dir)
            .map_err(|error| RequestError::Conflict(error.to_string()))?;
        let ended = EndedRun::open_resumable(&run_dir)
            .map_err(|error| RequestError::Conflict(format!("Cannot resume run: {error}")))?;
        if ended.session["driver"] == "dsh" {
            return Err(RequestError::BadRequest(
                "Resuming a dsh run is not supported".into(),
            ));
        }
        let workspace_raw = ended
            .workspace
            .clone()
            .unwrap_or_else(|| self.template.default_workspace.clone());
        let workspace = fs::canonicalize(&workspace_raw).map_err(|error| {
            RequestError::BadRequest(format!(
                "Workspace {} cannot be opened: {error}",
                workspace_raw.display()
            ))
        })?;
        if run_dir.starts_with(&workspace) {
            return Err(RequestError::BadRequest(format!(
                "Workspace {} contains the run directory {}",
                workspace.display(),
                run_dir.display()
            )));
        }
        let saved_policy = PolicyRecord::read(&run_dir)
            .map_err(|error| RequestError::Unavailable(error.to_string()))?;
        let policy_path = saved_policy
            .as_ref()
            .map(|record| self.template.policy_dir.join(&record.name).join("policy.yaml"))
            .filter(|path| path.is_file())
            .unwrap_or_else(|| self.template.default_policy_path.clone());
        let runtime = self.resolve_runtime_config(&run_dir, &workspace)?;
        let prepared = session::Prepared::new(
            run_id.to_owned(),
            run_dir,
            Some(ended),
            policy_path,
            saved_policy,
            runtime,
            session::AgentSettings {
                model: self.template.default_model.clone(),
                models: self.template.explicit_models.clone(),
                thinking: self.template.default_thinking.clone(),
            },
            workspace,
        )
        .map_err(|error| RequestError::Unavailable(error.to_string()))?;

        self.spawn_run(run_id.to_owned(), run_lock, prepared)
    }

    pub fn shutdown_all(&self) {
        let entries: Vec<LiveRunEntry> = self.live.lock().unwrap().values().cloned().collect();
        for entry in entries {
            let _ = entry.connection.request(Request::Shutdown);
        }
        self.wake_all_readers();
        let handles: Vec<JoinHandle<()>> = std::mem::take(&mut *self.workers.lock().unwrap());
        for handle in handles {
            let _ = handle.join();
        }
    }
}

impl RunHost for WebRunManager {

    fn list_runs(&self) -> Result<HistoryRunsResponse, HistoryError> {
        let mut response = self.history.list_runs()?;
        let live_entries: Vec<(String, LiveRunEntry)> = self
            .live
            .lock()
            .unwrap()
            .iter()
            .map(|(id, entry)| (id.clone(), entry.clone()))
            .collect();
        let live_map: HashMap<String, (bool, bool)> = live_entries
            .into_iter()
            .map(|(id, entry)| {
                let (ready, running) = entry.projection.latest_run_status().unwrap_or((false, false));
                (id, (ready, running))
            })
            .collect();

        for run in &mut response.runs {
            if let Some(&(ready, running)) = live_map.get(&run.run_id) {
                run.active = true;
                run.ready = ready;
                run.running = running;
                run.resumable = true;
            } else {
                run.active = false;
                run.ready = false;
                run.running = false;
            }
        }

        response.runs.sort_by(|a, b| {
            b.running
                .cmp(&a.running)
                .then_with(|| b.active.cmp(&a.active))
                .then_with(|| b.updated_at_ms.cmp(&a.updated_at_ms))
                .then_with(|| b.run_id.cmp(&a.run_id))
        });
        Ok(response)
    }

    fn create_run(&self, request: CreateRunRequest) -> Result<String, RequestError> {
        fs::create_dir_all(&self.template.runs_dir).map_err(|error| {
            RequestError::Unavailable(format!("Cannot create runs directory: {error}"))
        })?;
        let workspace_raw = request
            .workspace
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| self.template.default_workspace.clone());
        let workspace = fs::canonicalize(&workspace_raw).map_err(|error| {
            RequestError::BadRequest(format!(
                "Workspace {} cannot be opened: {error}",
                workspace_raw.display()
            ))
        })?;
        let policy_path = if let Some(name) = request
            .policy
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            config::name(name).map_err(|error| RequestError::BadRequest(error.to_string()))?;
            let candidate = self.template.policy_dir.join(name).join("policy.yaml");
            if !candidate.is_file() {
                return Err(RequestError::BadRequest(format!(
                    "Policy not found: {name}"
                )));
            }
            candidate
        } else {
            self.template.default_policy_path.clone()
        };

        let directory = tempfile::Builder::new()
            .prefix("run-")
            .tempdir_in(&self.template.runs_dir)
            .map_err(|error| RequestError::Unavailable(error.to_string()))?
            .keep();
        let run_id = directory
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| RequestError::Unavailable("Invalid generated run id".into()))?
            .to_owned();
        let run_dir = fs::canonicalize(&directory)
            .map_err(|error| RequestError::Unavailable(error.to_string()))?;
        if run_dir.starts_with(&workspace) {
            let _ = fs::remove_dir_all(&run_dir);
            return Err(RequestError::BadRequest(format!(
                "Workspace {} contains the run directory {}",
                workspace.display(),
                run_dir.display()
            )));
        }
        let run_lock = foreground::lock_run(&run_id, &run_dir)
            .map_err(|error| RequestError::Conflict(error.to_string()))?;
        let runtime = self.resolve_runtime_config(&run_dir, &workspace)?;
        let prepared = session::Prepared::new(
            run_id.clone(),
            run_dir,
            None,
            policy_path,
            None,
            runtime,
            session::AgentSettings {
                model: request.model.or_else(|| self.template.default_model.clone()),
                models: self.template.explicit_models.clone(),
                thinking: request
                    .thinking
                    .or_else(|| self.template.default_thinking.clone()),
            },
            workspace,
        )
        .map_err(|error| RequestError::Unavailable(error.to_string()))?;

        self.spawn_run(run_id.clone(), run_lock, prepared)?;
        Ok(run_id)
    }

    fn live_projection(&self, run_id: &str) -> Option<UiProjection> {
        self.live
            .lock()
            .unwrap()
            .get(run_id)
            .map(|entry| entry.projection.clone())
    }

    fn state_event_set(
        &self,
        run_id: &str,
        task_id: Option<&str>,
    ) -> Result<StateEventSet, HistoryError> {
        HistoryStore::validate_run_id(run_id)?;
        if let Some(projection) = self.live_projection(run_id) {
            let set = projection.state_event_set();
            return match task_id {
                None => Ok(set),
                Some(wanted) => {
                    let events: Vec<_> = set
                        .events
                        .into_iter()
                        .filter(|event| event.task_id == wanted)
                        .collect();
                    if events.is_empty() {
                        return Err(HistoryError::NotFound(format!(
                            "Unknown task {wanted} in run {run_id}"
                        )));
                    }
                    let sequence = events.last().map(|event| event.sequence).unwrap_or(0);
                    Ok(StateEventSet::new(sequence, events))
                }
            };
        }
        self.history.state_event_set(run_id, task_id)
    }

    fn conversation(&self, run_id: &str, branch_id: &str) -> Result<Value, HistoryError> {
        HistoryStore::validate_run_id(run_id)?;
        let live_interface = self
            .live
            .lock()
            .unwrap()
            .get(run_id)
            .map(|entry| entry.interface.clone());
        if let Some(interface) = live_interface {
            return interface
                .conversation(branch_id)
                .map(|conv| serde_json::to_value(conv).unwrap())
                .ok_or_else(|| HistoryError::NotFound(format!("Unknown Branch {branch_id}")));
        }
        let conv = self.history.conversation(run_id, branch_id)?;
        Ok(serde_json::to_value(conv).unwrap())
    }

    fn input_status(&self, run_id: &str) -> Result<Value, HistoryError> {
        HistoryStore::validate_run_id(run_id)?;
        let live_interface = self
            .live
            .lock()
            .unwrap()
            .get(run_id)
            .map(|entry| entry.interface.clone());
        if let Some(interface) = live_interface {
            return Ok(interface.input_status());
        }
        // Verify run exists on disk; dormant runs report ready: false.
        let _ = self.history.state_event_set(run_id, None)?;
        Ok(json!({"sequence": 0, "ready": false, "error": null}))
    }

    fn send_request(&self, run_id: &str, request: Request) -> Result<bool, RequestError> {
        HistoryStore::validate_run_id(run_id)
            .map_err(|error| RequestError::BadRequest(error.to_string()))?;
        let is_interaction = matches!(
            request,
            Request::UiPromptAnswer { .. } | Request::GetCommands { .. }
        );
        let live_entry = self.live.lock().unwrap().get(run_id).cloned();
        if let Some(entry) = live_entry {
            entry.connection.request(request).map_err(|error| {
                if is_interaction {
                    RequestError::Conflict(error)
                } else {
                    RequestError::Unavailable(error)
                }
            })?;
            return Ok(false);
        }

        if matches!(request, Request::Prompt { .. }) {
            let entry = self.resume_run(run_id)?;
            entry
                .connection
                .request(request)
                .map_err(RequestError::Unavailable)?;
            return Ok(true);
        }

        Err(RequestError::Conflict(
            "Run is dormant; send a prompt to resume it".into(),
        ))
    }

    fn shutdown_server(&self) {
        self.server_shutdown.store(true, Ordering::Release);
    }

    fn wake_all_readers(&self) {
        let entries: Vec<LiveRunEntry> = self.live.lock().unwrap().values().cloned().collect();
        for entry in entries {
            entry.projection.wake_readers();
        }
    }
}

pub fn run(
    address: &str,
    template: WebLaunchTemplate,
    initial_run_id: String,
    initial_lock: fs::File,
    initial_prepared: session::Prepared,
) -> Result<(), Box<dyn std::error::Error>> {
    let manager = WebRunManager::new(initial_run_id.clone(), template);
    let mut server = ascout::control_plane::gateway::ui::start(
        address,
        manager.clone(),
        Assets {
            index_html: include_bytes!("../../../webui/dist/index.html"),
            app_js: include_bytes!("../../../webui/dist/assets/app.js"),
            app_css: include_bytes!("../../../webui/dist/assets/app.css"),
            favicon_svg: include_bytes!("../../../webui/dist/favicon.svg"),
        },
    )?;

    if let Err(error) = manager.spawn_run(initial_run_id, initial_lock, initial_prepared) {
        let _ = server.stop();
        return Err(error.message().to_owned().into());
    }

    while !manager.should_exit() {
        thread::sleep(Duration::from_millis(50));
    }

    manager.shutdown_all();
    server.stop()?;
    Ok(())
}
