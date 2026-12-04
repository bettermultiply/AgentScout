use super::gateway::agent::protocol::BranchRole;
use super::observation::{ObservationContent, ObservationEvent, StateEventSet};
use super::speculative_tree::BranchStatus;
use serde::Serialize;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, BufRead};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::UNIX_EPOCH;

#[derive(Debug)]
pub enum HistoryError {
    InvalidId(String),
    NotFound(String),
    Io(io::Error),
}

impl std::fmt::Display for HistoryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidId(message) | Self::NotFound(message) => f.write_str(message),
            Self::Io(error) => write!(f, "{error}"),
        }
    }
}

impl From<io::Error> for HistoryError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct HistoryRunsResponse {
    pub default_run_id: String,
    pub current_run_id: String,
    pub runs: Vec<HistoryRunSummary>,
}

#[derive(Debug, Clone, Serialize)]
pub struct HistoryRunSummary {
    pub run_id: String,
    pub is_current: bool,
    pub active: bool,
    pub running: bool,
    pub ready: bool,
    pub resumable: bool,
    pub workspace_path: Option<String>,
    pub policy_name: Option<String>,
    pub started_at_ms: Option<u64>,
    pub updated_at_ms: Option<u64>,
    pub event_count: usize,
    pub tasks: Vec<HistoryTaskSummary>,
}

#[derive(Debug, Clone, Serialize)]
pub struct HistoryTaskSummary {
    pub task_id: String,
    pub title: Option<String>,
    pub status: Option<String>,
    pub started_at_ms: Option<u64>,
    pub updated_at_ms: Option<u64>,
    pub branch_count: usize,
    pub chance_count: usize,
    pub hit_count: usize,
    pub miss_count: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct HistoryConversation {
    pub inherited: Vec<Value>,
    pub messages: Vec<Value>,
    pub streaming: String,
    pub role: BranchRole,
    pub status: BranchStatus,
}

#[derive(Clone, PartialEq, Eq)]
struct FileStamp {
    len: u64,
    modified_ns: u128,
}

struct CachedRunSummary {
    events_stamp: FileStamp,
    session_stamp: Option<FileStamp>,
    summary: HistoryRunSummary,
}

#[derive(Clone)]
pub struct HistoryStore {
    runs_dir: PathBuf,
    current_run_id: String,
    cache: Arc<Mutex<HashMap<String, CachedRunSummary>>>,
}

impl HistoryStore {
    pub fn new(runs_dir: PathBuf, current_run_id: String) -> Self {
        Self {
            runs_dir,
            current_run_id,
            cache: Default::default(),
        }
    }

    pub fn current_run_id(&self) -> &str {
        &self.current_run_id
    }

    pub fn validate_run_id(run_id: &str) -> Result<(), HistoryError> {
        if run_id.is_empty()
            || run_id == "."
            || run_id == ".."
            || run_id.contains(['/', '\\', '\0'])
        {
            return Err(HistoryError::InvalidId("Invalid run id".into()));
        }
        Ok(())
    }

    fn run_dir(&self, run_id: &str) -> Result<PathBuf, HistoryError> {
        Self::validate_run_id(run_id)?;
        let path = self.runs_dir.join(run_id);
        if !path.is_dir() || !path.join("events.jsonl").is_file() {
            return Err(HistoryError::NotFound(format!("Unknown run: {run_id}")));
        }
        Ok(path)
    }

    pub fn list_runs(&self) -> Result<HistoryRunsResponse, HistoryError> {
        let entries = match fs::read_dir(&self.runs_dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(HistoryRunsResponse {
                    default_run_id: self.current_run_id.clone(),
                    current_run_id: self.current_run_id.clone(),
                    runs: Vec::new(),
                });
            }
            Err(error) => return Err(error.into()),
        };

        let mut runs = Vec::new();
        let mut seen = HashSet::new();
        for entry in entries {
            let Ok(entry) = entry else { continue };
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if !file_type.is_dir() {
                continue;
            }
            let run_id = entry.file_name().to_string_lossy().into_owned();
            if Self::validate_run_id(&run_id).is_err() {
                continue;
            }
            let dir = entry.path();
            let events_path = dir.join("events.jsonl");
            let Ok(events_stamp) = file_stamp(&events_path) else {
                continue;
            };
            seen.insert(run_id.clone());
            let is_current = run_id == self.current_run_id;
            let session_stamp = file_stamp(&dir.join("session.jsonl")).ok();

            if !is_current {
                let cache = self.cache.lock().unwrap();
                if let Some(cached) = cache.get(&run_id)
                    && cached.events_stamp == events_stamp
                    && cached.session_stamp == session_stamp
                {
                    runs.push(cached.summary.clone());
                    continue;
                }
            }

            if let Ok(summary) = summarize_run(&dir, &run_id, is_current, &events_stamp) {
                if !is_current {
                    self.cache.lock().unwrap().insert(
                        run_id,
                        CachedRunSummary {
                            events_stamp,
                            session_stamp,
                            summary: summary.clone(),
                        },
                    );
                }
                runs.push(summary);
            }
        }

        self.cache.lock().unwrap().retain(|id, _| seen.contains(id));

        runs.sort_by(|a, b| {
            b.is_current
                .cmp(&a.is_current)
                .then_with(|| b.updated_at_ms.cmp(&a.updated_at_ms))
                .then_with(|| b.run_id.cmp(&a.run_id))
        });

        Ok(HistoryRunsResponse {
            default_run_id: self.current_run_id.clone(),
            current_run_id: self.current_run_id.clone(),
            runs,
        })
    }

    pub fn state_event_set(
        &self,
        run_id: &str,
        task_id: Option<&str>,
    ) -> Result<StateEventSet, HistoryError> {
        let dir = self.run_dir(run_id)?;
        let file = File::open(dir.join("events.jsonl"))?;
        let mut events = Vec::new();
        for line in io::BufReader::new(file).split(b'\n') {
            let line = line?;
            let Ok(value) = serde_json::from_slice::<Value>(&line) else {
                continue;
            };
            let Some(observation) = value.get("observation") else {
                continue;
            };
            let Ok(event) = serde_json::from_value::<ObservationEvent>(observation.clone()) else {
                continue;
            };
            if task_id.is_none_or(|wanted| event.task_id == wanted) {
                events.push(event);
            }
        }
        if let Some(wanted) = task_id
            && events.is_empty()
        {
            return Err(HistoryError::NotFound(format!(
                "Unknown task {wanted} in run {run_id}"
            )));
        }
        let sequence = events.last().map(|event| event.sequence).unwrap_or(0);
        Ok(StateEventSet::new(sequence, events))
    }

    pub fn conversation(
        &self,
        run_id: &str,
        branch_id: &str,
    ) -> Result<HistoryConversation, HistoryError> {
        let dir = self.run_dir(run_id)?;
        let parsed = parse_run_conversations(&dir)?;
        let Some(branch) = parsed.branches.get(branch_id) else {
            return Err(HistoryError::NotFound(format!(
                "Unknown Branch {branch_id} in run {run_id}"
            )));
        };

        let session_path = resolve_session_path(&dir, parsed.session_file.as_deref());
        let session = session_path
            .as_deref()
            .and_then(|path| load_session_index(path).ok())
            .unwrap_or_default();

        let (inherited, messages) = reconstruct_branch_messages(
            branch_id,
            &parsed,
            &session,
            &dir,
            &mut HashSet::new(),
        );

        Ok(HistoryConversation {
            inherited,
            messages,
            streaming: String::new(),
            role: branch.role,
            status: branch.status,
        })
    }
}

fn file_stamp(path: &Path) -> io::Result<FileStamp> {
    let metadata = fs::metadata(path)?;
    if !metadata.is_file() {
        return Err(io::Error::new(io::ErrorKind::NotFound, "not a file"));
    }
    let modified_ns = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    Ok(FileStamp {
        len: metadata.len(),
        modified_ns,
    })
}

fn stamp_ms(stamp: &FileStamp) -> Option<u64> {
    (stamp.modified_ns > 0).then(|| (stamp.modified_ns / 1_000_000) as u64)
}

#[derive(Default)]
struct TaskAccumulator {
    task_id: String,
    status: Option<String>,
    started_at_ms: Option<u64>,
    updated_at_ms: Option<u64>,
    branches: BTreeSet<String>,
    chances: BTreeSet<String>,
    hit_count: usize,
    miss_count: usize,
    first_user_entry_id: Option<String>,
}

fn summarize_run(
    dir: &Path,
    run_id: &str,
    is_current: bool,
    events_stamp: &FileStamp,
) -> io::Result<HistoryRunSummary> {
    let file = File::open(dir.join("events.jsonl"))?;
    let mut workspace_path: Option<String> = None;
    let mut session_file: Option<PathBuf> = None;
    let mut is_dsh = false;
    let mut started_at_ms: Option<u64> = None;
    let mut updated_at_ms: Option<u64> = None;
    let mut event_count: usize = 0;

    let mut task_order: Vec<String> = Vec::new();
    let mut tasks: HashMap<String, TaskAccumulator> = HashMap::new();
    let mut branch_task: HashMap<String, String> = HashMap::new();
    let mut first_user_by_branch: HashMap<String, String> = HashMap::new();

    fn ensure_task<'a>(
        task_id: &str,
        task_order: &mut Vec<String>,
        tasks: &'a mut HashMap<String, TaskAccumulator>,
    ) -> &'a mut TaskAccumulator {
        if !tasks.contains_key(task_id) {
            task_order.push(task_id.to_owned());
            tasks.insert(
                task_id.to_owned(),
                TaskAccumulator {
                    task_id: task_id.to_owned(),
                    ..Default::default()
                },
            );
        }
        tasks.get_mut(task_id).unwrap()
    }

    for line in io::BufReader::new(file).split(b'\n') {
        let line = line?;
        let Ok(record) = serde_json::from_slice::<Value>(&line) else {
            continue;
        };
        match record["message"].as_str() {
            Some("session_file") => {
                if let Some(ws) = record["workspace_path"]
                    .as_str()
                    .or_else(|| record["bindings"]["workspace_path"].as_str())
                {
                    workspace_path = Some(ws.to_owned());
                }
                if let Some(sf) = record["session_file"].as_str() {
                    session_file = Some(PathBuf::from(sf));
                }
            }
            Some("task_started") => {
                if let Some(task_id) = record["task_id"].as_str() {
                    let task = ensure_task(task_id, &mut task_order, &mut tasks);
                    task.status = Some("running".into());
                }
            }
            Some("task_completed") => {
                if let Some(task_id) = record["task_id"].as_str() {
                    let task = ensure_task(task_id, &mut task_order, &mut tasks);
                    if let Some(status) = record["status"].as_str() {
                        task.status = Some(status.to_owned());
                    }
                }
            }
            Some("agent_released") => {
                if record["session"]["driver"].as_str() == Some("dsh") {
                    is_dsh = true;
                }
            }
            Some("transcript") => {
                if record["role"].as_str() == Some("user")
                    && let Some(branch_id) = record["branch_id"].as_str()
                    && let Some(entry_id) = record["session_entry_id"].as_str()
                {
                    first_user_by_branch
                        .entry(branch_id.to_owned())
                        .or_insert_with(|| entry_id.to_owned());
                    if let Some(task_id) = branch_task.get(branch_id).cloned()
                        && let Some(task) = tasks.get_mut(&task_id)
                        && task.first_user_entry_id.is_none()
                    {
                        task.first_user_entry_id = Some(entry_id.to_owned());
                    }
                }
            }
            Some("observation") => {
                let Some(obs_val) = record.get("observation") else {
                    continue;
                };
                let Ok(event) = serde_json::from_value::<ObservationEvent>(obs_val.clone()) else {
                    continue;
                };
                event_count += 1;
                started_at_ms = Some(
                    started_at_ms
                        .map(|prev| prev.min(event.timestamp_ms))
                        .unwrap_or(event.timestamp_ms),
                );
                updated_at_ms = Some(
                    updated_at_ms
                        .map(|prev| prev.max(event.timestamp_ms))
                        .unwrap_or(event.timestamp_ms),
                );
                let task = ensure_task(&event.task_id, &mut task_order, &mut tasks);
                task.started_at_ms = Some(
                    task.started_at_ms
                        .map(|prev| prev.min(event.timestamp_ms))
                        .unwrap_or(event.timestamp_ms),
                );
                task.updated_at_ms = Some(
                    task.updated_at_ms
                        .map(|prev| prev.max(event.timestamp_ms))
                        .unwrap_or(event.timestamp_ms),
                );
                match &event.content {
                    ObservationContent::BranchCreated { branch_id, .. } => {
                        task.branches.insert(branch_id.clone());
                        branch_task.insert(branch_id.clone(), event.task_id.clone());
                        if task.first_user_entry_id.is_none()
                            && let Some(entry_id) = first_user_by_branch.get(branch_id)
                        {
                            task.first_user_entry_id = Some(entry_id.clone());
                        }
                    }
                    ObservationContent::ChanceCreated { chance_id, .. } => {
                        task.chances.insert(chance_id.clone());
                    }
                    ObservationContent::Settlement { hit, .. } => {
                        if *hit {
                            task.hit_count += 1;
                        } else {
                            task.miss_count += 1;
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    // Resolve first user prompt titles for tasks that reference session entries.
    let needed_entries: HashSet<String> = tasks
        .values()
        .filter_map(|task| task.first_user_entry_id.clone())
        .collect();
    let entry_titles = if !needed_entries.is_empty() {
        resolve_session_path(dir, session_file.as_deref())
            .and_then(|path| read_user_titles(&path, &needed_entries).ok())
            .unwrap_or_default()
    } else {
        HashMap::new()
    };

    let policy_name = fs::read(dir.join("policy.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .and_then(|value| value["name"].as_str().map(str::to_owned));

    if workspace_path.is_none()
        && let Ok(bytes) = fs::read(dir.join("final-tree.json"))
        && let Ok(legacy) = serde_json::from_slice::<Value>(&bytes)
    {
        workspace_path = legacy["workspace_path"].as_str().map(str::to_owned);
    }

    let fallback_ms = stamp_ms(events_stamp);
    let task_summaries = task_order
        .into_iter()
        .filter_map(|id| tasks.remove(&id))
        .map(|task| {
            let title = task
                .first_user_entry_id
                .as_deref()
                .and_then(|entry_id| entry_titles.get(entry_id))
                .cloned();
            let status = if !is_current && task.status.as_deref() == Some("running") {
                None
            } else {
                task.status
            };
            HistoryTaskSummary {
                task_id: task.task_id,
                title,
                status,
                started_at_ms: task.started_at_ms,
                updated_at_ms: task.updated_at_ms,
                branch_count: task.branches.len(),
                chance_count: task.chances.len(),
                hit_count: task.hit_count,
                miss_count: task.miss_count,
            }
        })
        .collect();

    let resolved_session = resolve_session_path(dir, session_file.as_deref());
    let resumable = is_current
        || (!is_dsh
            && resolved_session
                .as_deref()
                .and_then(|path| fs::metadata(path).ok())
                .is_some_and(|meta| meta.is_file() && meta.len() > 0));

    Ok(HistoryRunSummary {
        run_id: run_id.to_owned(),
        is_current,
        active: is_current,
        running: false,
        ready: false,
        resumable,
        workspace_path,
        policy_name,
        started_at_ms: started_at_ms.or(fallback_ms),
        updated_at_ms: updated_at_ms.or(fallback_ms),
        event_count,
        tasks: task_summaries,
    })
}

fn resolve_session_path(run_dir: &Path, recorded: Option<&Path>) -> Option<PathBuf> {
    let local = run_dir.join("session.jsonl");
    if local.is_file() {
        return Some(local);
    }
    recorded.filter(|path| path.is_file()).map(Path::to_path_buf)
}

fn read_user_titles(
    session_path: &Path,
    needed: &HashSet<String>,
) -> io::Result<HashMap<String, String>> {
    let file = File::open(session_path)?;
    let mut titles = HashMap::new();
    for line in io::BufReader::new(file).split(b'\n') {
        let line = line?;
        let Ok(entry) = serde_json::from_slice::<Value>(&line) else {
            continue;
        };
        let Some(id) = entry["id"].as_str() else {
            continue;
        };
        if !needed.contains(id) {
            continue;
        }
        if entry["type"].as_str() == Some("message")
            && let Some(text) = extract_message_preview(&entry["message"])
        {
            titles.insert(id.to_owned(), text);
            if titles.len() == needed.len() {
                break;
            }
        }
    }
    Ok(titles)
}

fn extract_message_preview(message: &Value) -> Option<String> {
    let content = message.get("content")?;
    let raw = match content {
        Value::String(text) => text.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|part| {
                part.as_str()
                    .or_else(|| part.get("text").and_then(Value::as_str))
            })
            .collect::<Vec<_>>()
            .join(" "),
        _ => return None,
    };
    let normalized = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if normalized.is_empty() {
        return None;
    }
    let truncated: String = normalized.chars().take(120).collect();
    if normalized.chars().count() > 120 {
        Some(format!("{truncated}…"))
    } else {
        Some(truncated)
    }
}

struct ParsedBranch {
    parent_branch_id: Option<String>,
    role: BranchRole,
    status: BranchStatus,
    parent_transcript_count_at_fork: usize,
}

struct ParsedRunConversations {
    session_file: Option<PathBuf>,
    branches: BTreeMap<String, ParsedBranch>,
    transcripts: HashMap<String, Vec<String>>,
}

fn parse_run_conversations(dir: &Path) -> io::Result<ParsedRunConversations> {
    let file = File::open(dir.join("events.jsonl"))?;
    let mut session_file: Option<PathBuf> = None;
    let mut branches: BTreeMap<String, ParsedBranch> = BTreeMap::new();
    let mut transcripts: HashMap<String, Vec<String>> = HashMap::new();
    let mut seen_per_branch: HashMap<String, HashSet<String>> = HashMap::new();

    for line in io::BufReader::new(file).split(b'\n') {
        let line = line?;
        let Ok(record) = serde_json::from_slice::<Value>(&line) else {
            continue;
        };
        match record["message"].as_str() {
            Some("session_file") => {
                if let Some(sf) = record["session_file"].as_str() {
                    session_file = Some(PathBuf::from(sf));
                }
            }
            Some("transcript") => {
                if let Some(branch_id) = record["branch_id"].as_str()
                    && let Some(entry_id) = record["session_entry_id"].as_str()
                {
                    let seen = seen_per_branch.entry(branch_id.to_owned()).or_default();
                    if seen.insert(entry_id.to_owned()) {
                        transcripts
                            .entry(branch_id.to_owned())
                            .or_default()
                            .push(entry_id.to_owned());
                    }
                }
            }
            Some("observation") => {
                let Some(obs_val) = record.get("observation") else {
                    continue;
                };
                let Ok(event) = serde_json::from_value::<ObservationEvent>(obs_val.clone()) else {
                    continue;
                };
                match event.content {
                    ObservationContent::BranchCreated {
                        branch_id,
                        parent_branch_id,
                        role,
                        ..
                    } => {
                        let parent_count = parent_branch_id
                            .as_deref()
                            .and_then(|parent| transcripts.get(parent))
                            .map_or(0, Vec::len);
                        branches.insert(
                            branch_id,
                            ParsedBranch {
                                parent_branch_id,
                                role,
                                status: BranchStatus::Running,
                                parent_transcript_count_at_fork: parent_count,
                            },
                        );
                    }
                    ObservationContent::AuthorityChanged {
                        branch_id,
                        previous_authority,
                    } => {
                        if let Some(previous) =
                            previous_authority.and_then(|id| branches.get_mut(&id))
                        {
                            previous.role = BranchRole::Candidate;
                        }
                        if let Some(branch) = branches.get_mut(&branch_id) {
                            branch.role = BranchRole::Authority;
                        }
                    }
                    ObservationContent::StatusChanged {
                        branch_id, status, ..
                    } => {
                        if let Some(branch) = branches.get_mut(&branch_id) {
                            branch.status = status;
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    Ok(ParsedRunConversations {
        session_file,
        branches,
        transcripts,
    })
}

#[derive(Default)]
struct SessionIndex {
    by_id: HashMap<String, Value>,
    authority_markers: HashMap<String, String>,
}

fn load_session_index(path: &Path) -> io::Result<SessionIndex> {
    let file = File::open(path)?;
    let mut index = SessionIndex::default();
    for line in io::BufReader::new(file).split(b'\n') {
        let line = line?;
        let Ok(entry) = serde_json::from_slice::<Value>(&line) else {
            continue;
        };
        if entry["type"].as_str() == Some("session") {
            continue;
        }
        if entry["type"].as_str() == Some("custom")
            && entry["customType"].as_str() == Some("authority")
            && let Some(branch_id) = entry["data"]["branch_id"].as_str()
            && let Some(parent_id) = entry["data"]["parentId"].as_str()
        {
            index
                .authority_markers
                .insert(branch_id.to_owned(), parent_id.to_owned());
        }
        if let Some(id) = entry["id"].as_str() {
            index.by_id.insert(id.to_owned(), entry);
        }
    }
    Ok(index)
}

fn walk_ancestor_messages(
    session: &SessionIndex,
    start_parent_id: Option<&str>,
    exclude: &HashSet<&str>,
) -> Vec<Value> {
    let mut chain = Vec::new();
    let mut seen = HashSet::new();
    let mut current = start_parent_id.map(str::to_owned);
    while let Some(id) = current {
        if !seen.insert(id.clone()) {
            break;
        }
        let Some(entry) = session.by_id.get(&id) else {
            break;
        };
        if entry["type"].as_str() == Some("message")
            && !exclude.contains(id.as_str())
            && let Some(message) = entry.get("message")
        {
            chain.push(message.clone());
        }
        current = entry["parentId"].as_str().map(str::to_owned);
    }
    chain.reverse();
    chain
}

fn reconstruct_branch_messages(
    branch_id: &str,
    parsed: &ParsedRunConversations,
    session: &SessionIndex,
    run_dir: &Path,
    visiting: &mut HashSet<String>,
) -> (Vec<Value>, Vec<Value>) {
    if !visiting.insert(branch_id.to_owned()) {
        return (Vec::new(), Vec::new());
    }

    let own_ids = parsed
        .transcripts
        .get(branch_id)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let own_set: HashSet<&str> = own_ids.iter().map(String::as_str).collect();

    let mut messages = Vec::new();
    let mut first_found_entry: Option<&Value> = None;
    for entry_id in own_ids {
        if let Some(entry) = session.by_id.get(entry_id) {
            if first_found_entry.is_none() {
                first_found_entry = Some(entry);
            }
            if entry["type"].as_str() == Some("message")
                && let Some(message) = entry.get("message")
            {
                messages.push(message.clone());
            }
        }
    }

    let inherited = if let Some(first) = first_found_entry {
        walk_ancestor_messages(session, first["parentId"].as_str(), &own_set)
    } else if let Some(branch) = parsed.branches.get(branch_id)
        && let Some(parent_id) = branch.parent_branch_id.as_deref()
    {
        let (mut parent_inherited, parent_messages) =
            reconstruct_branch_messages(parent_id, parsed, session, run_dir, visiting);
        let prefix = branch
            .parent_transcript_count_at_fork
            .min(parent_messages.len());
        parent_inherited.extend(parent_messages.into_iter().take(prefix));
        parent_inherited
    } else if let Some(marker_parent) = session.authority_markers.get(branch_id) {
        walk_ancestor_messages(session, Some(marker_parent.as_str()), &own_set)
    } else {
        Vec::new()
    };

    if messages.is_empty() && inherited.is_empty()
        && let Some(fallback) = load_final_tree_transcript(run_dir, branch_id)
    {
        return fallback;
    }

    (inherited, messages)
}

fn load_final_tree_transcript(run_dir: &Path, branch_id: &str) -> Option<(Vec<Value>, Vec<Value>)> {
    let bytes = fs::read(run_dir.join("final-tree.json")).ok()?;
    let value: Value = serde_json::from_slice(&bytes).ok()?;
    let transcripts = value.get("transcripts")?.as_object()?;
    let mut seen = HashSet::new();
    let entries = collect_final_tree_entries(transcripts, branch_id, usize::MAX, &mut seen)?;
    let branch_node = transcripts.get(branch_id)?;
    let fork_len = branch_node
        .get("fork_len")
        .and_then(Value::as_u64)
        .map(|n| n as usize)
        .unwrap_or(0)
        .min(entries.len());
    let (inherited, own) = entries.split_at(fork_len);
    Some((inherited.to_vec(), own.to_vec()))
}

fn collect_final_tree_entries(
    transcripts: &serde_json::Map<String, Value>,
    branch_id: &str,
    limit: usize,
    seen: &mut HashSet<String>,
) -> Option<Vec<Value>> {
    if !seen.insert(branch_id.to_owned()) {
        return None;
    }
    let node = transcripts.get(branch_id)?;
    if let Some(flat) = node.as_array() {
        return Some(flat.iter().take(limit).cloned().collect());
    }
    let own = node.get("entries")?.as_array()?;
    let inherited_branch = node.get("inherited").and_then(Value::as_str);
    let fork_len = node
        .get("fork_len")
        .and_then(Value::as_u64)
        .map(|n| n as usize)
        .unwrap_or(0);
    let mut result = if let Some(parent) = inherited_branch {
        collect_final_tree_entries(transcripts, parent, fork_len.min(limit), seen)
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    let remaining = limit.saturating_sub(result.len());
    result.extend(own.iter().take(remaining).cloned());
    Some(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tempfile::tempdir;

    fn write_jsonl(path: &Path, rows: &[Value]) {
        let mut content = String::new();
        for row in rows {
            content.push_str(&serde_json::to_string(row).unwrap());
            content.push('\n');
        }
        fs::write(path, content).unwrap();
    }

    #[test]
    fn lists_runs_filters_tasks_and_reconstructs_conversations() {
        let root = tempdir().unwrap();
        let run_a = root.path().join("run-alpha");
        let run_b = root.path().join("run-beta");
        fs::create_dir_all(&run_a).unwrap();
        fs::create_dir_all(&run_b).unwrap();

        fs::write(
            run_a.join("policy.json"),
            serde_json::to_vec(&json!({"name": "coding"})).unwrap(),
        )
        .unwrap();

        write_jsonl(
            &run_a.join("session.jsonl"),
            &[
                json!({"type": "session", "id": "sess-1"}),
                json!({"type": "message", "id": "e1", "parentId": null, "message": {"role": "user", "content": "Fix the bug in auth"}}),
                json!({"type": "message", "id": "e2", "parentId": "e1", "message": {"role": "assistant", "content": [{"type": "text", "text": "Checking auth.rs"}]}}),
                json!({"type": "message", "id": "e3", "parentId": "e2", "message": {"role": "toolResult", "toolCallId": "tc1", "content": "ok"}}),
                json!({"type": "message", "id": "e4", "parentId": "e3", "message": {"role": "assistant", "content": [{"type": "text", "text": "Speculative continuation"}]}}),
            ],
        );

        write_jsonl(
            &run_a.join("events.jsonl"),
            &[
                json!({
                    "source": "control_plane",
                    "message": "session_file",
                    "task_id": "task-1",
                    "session_file": run_a.join("session.jsonl"),
                    "run_id": "run-alpha",
                    "workspace_path": "/workspace/demo",
                }),
                json!({"message": "task_started", "task_id": "task-1", "branch_id": "authority"}),
                json!({
                    "message": "observation",
                    "observation": {
                        "sequence": 1,
                        "timestamp_ms": 1_700_000_001_000u64,
                        "task_id": "task-1",
                        "event": "branch_created",
                        "branch_id": "authority",
                        "parent_branch_id": null,
                        "role": "authority",
                        "chance_id": null,
                        "speculation_kind": null,
                        "speculation_started_at_ms": null,
                    }
                }),
                json!({"message": "transcript", "branch_id": "authority", "session_entry_id": "e1", "role": "user"}),
                json!({"message": "transcript", "branch_id": "authority", "session_entry_id": "e2", "role": "assistant"}),
                json!({
                    "message": "observation",
                    "observation": {
                        "sequence": 2,
                        "timestamp_ms": 1_700_000_002_000u64,
                        "task_id": "task-1",
                        "event": "chance_created",
                        "chance_id": "chance-1",
                        "parent_branch_id": "authority",
                        "parent_chance_id": null,
                        "operation_id": "tc1",
                        "tool_name": "read",
                        "stage": "running",
                        "authority_state": "fetching",
                        "speculation_started_at_ms": 1_700_000_002_000u64,
                    }
                }),
                json!({
                    "message": "observation",
                    "observation": {
                        "sequence": 3,
                        "timestamp_ms": 1_700_000_003_000u64,
                        "task_id": "task-1",
                        "event": "branch_created",
                        "branch_id": "cand-1",
                        "parent_branch_id": "authority",
                        "role": "candidate",
                        "chance_id": "chance-1",
                        "speculation_kind": "tool_execution",
                        "speculation_started_at_ms": 1_700_000_003_000u64,
                    }
                }),
                json!({
                    "message": "observation",
                    "observation": {
                        "sequence": 4,
                        "timestamp_ms": 1_700_000_003_500u64,
                        "task_id": "task-1",
                        "event": "branch_created",
                        "branch_id": "cand-empty",
                        "parent_branch_id": "authority",
                        "role": "candidate",
                        "chance_id": "chance-1",
                        "speculation_kind": "tool_execution",
                        "speculation_started_at_ms": 1_700_000_003_500u64,
                    }
                }),
                json!({"message": "transcript", "branch_id": "cand-1", "session_entry_id": "e3", "role": "toolResult"}),
                json!({"message": "transcript", "branch_id": "cand-1", "session_entry_id": "e4", "role": "assistant"}),
                json!({
                    "message": "observation",
                    "observation": {
                        "sequence": 5,
                        "timestamp_ms": 1_700_000_004_000u64,
                        "task_id": "task-1",
                        "event": "status_changed",
                        "branch_id": "cand-1",
                        "status": "promoted",
                        "reason": null,
                    }
                }),
                json!({
                    "message": "observation",
                    "observation": {
                        "sequence": 6,
                        "timestamp_ms": 1_700_000_004_100u64,
                        "task_id": "task-1",
                        "event": "authority_changed",
                        "branch_id": "cand-1",
                        "previous_authority": "authority",
                    }
                }),
                json!({
                    "message": "observation",
                    "observation": {
                        "sequence": 7,
                        "timestamp_ms": 1_700_000_004_200u64,
                        "task_id": "task-1",
                        "event": "settlement",
                        "branch_id": "cand-1",
                        "hit": true,
                        "time_ms": {"measured": 500.0, "estimated": null},
                        "money": {"measured": null, "estimated": null},
                        "currency": null,
                    }
                }),
                json!({"message": "task_completed", "task_id": "task-1", "status": "succeeded"}),
            ],
        );

        write_jsonl(
            &run_b.join("events.jsonl"),
            &[json!({
                "message": "observation",
                "observation": {
                    "sequence": 1,
                    "timestamp_ms": 1_700_000_010_000u64,
                    "task_id": "task-live",
                    "event": "branch_created",
                    "branch_id": "authority",
                    "parent_branch_id": null,
                    "role": "authority",
                    "chance_id": null,
                    "speculation_kind": null,
                    "speculation_started_at_ms": null,
                }
            })],
        );

        let store = HistoryStore::new(root.path().to_path_buf(), "run-beta".into());
        let list = store.list_runs().unwrap();
        assert_eq!(list.current_run_id, "run-beta");
        assert_eq!(list.runs.len(), 2);
        assert_eq!(list.runs[0].run_id, "run-beta");
        assert!(list.runs[0].is_current);
        assert_eq!(list.runs[1].run_id, "run-alpha");
        assert_eq!(list.runs[1].policy_name.as_deref(), Some("coding"));
        assert_eq!(list.runs[1].workspace_path.as_deref(), Some("/workspace/demo"));
        assert_eq!(list.runs[1].tasks.len(), 1);
        let task = &list.runs[1].tasks[0];
        assert_eq!(task.title.as_deref(), Some("Fix the bug in auth"));
        assert_eq!(task.status.as_deref(), Some("succeeded"));
        assert_eq!(task.branch_count, 3);
        assert_eq!(task.chance_count, 1);
        assert_eq!(task.hit_count, 1);
        assert_eq!(task.miss_count, 0);

        let set = store.state_event_set("run-alpha", Some("task-1")).unwrap();
        assert_eq!(set.sequence, 7);
        assert_eq!(set.events.len(), 7);
        assert_eq!(set.chances.len(), 1);
        assert!(matches!(
            store.state_event_set("run-alpha", Some("missing")),
            Err(HistoryError::NotFound(_))
        ));
        assert!(matches!(
            store.state_event_set("../escape", None),
            Err(HistoryError::InvalidId(_))
        ));

        let cand_conv = store.conversation("run-alpha", "cand-1").unwrap();
        assert_eq!(cand_conv.role, BranchRole::Authority);
        assert_eq!(cand_conv.status, BranchStatus::Promoted);
        assert_eq!(cand_conv.inherited.len(), 2);
        assert_eq!(cand_conv.messages.len(), 2);
        assert_eq!(cand_conv.inherited[0]["content"], "Fix the bug in auth");

        let empty_conv = store.conversation("run-alpha", "cand-empty").unwrap();
        assert_eq!(empty_conv.role, BranchRole::Candidate);
        assert_eq!(empty_conv.inherited.len(), 2);
        assert!(empty_conv.messages.is_empty());
    }
}
