use super::gateway::agent::protocol::BranchRole;
use super::observation::{ObservationContent, ObservationEvent, StateEventSet};
use super::speculative_tree::BranchStatus;
use serde::Serialize;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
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
    summary: HistoryRunSummary,
}

const CONVERSATION_CACHE_CAPACITY: usize = 8;

struct CachedRunConversation {
    events_stamp: FileStamp,
    parsed: Arc<ParsedRunConversations>,
}

#[derive(Default)]
struct ConversationCache {
    entries: HashMap<String, CachedRunConversation>,
    order: VecDeque<String>,
}

impl ConversationCache {
    fn touch(&mut self, run_id: &str) {
        if let Some(pos) = self.order.iter().position(|id| id == run_id) {
            self.order.remove(pos);
        }
        self.order.push_back(run_id.to_owned());
    }

    fn insert(&mut self, run_id: String, entry: CachedRunConversation) {
        self.touch(&run_id);
        self.entries.insert(run_id, entry);
        while self.entries.len() > CONVERSATION_CACHE_CAPACITY {
            if let Some(oldest) = self.order.pop_front() {
                self.entries.remove(&oldest);
            } else {
                break;
            }
        }
    }
}

#[derive(Clone)]
pub struct HistoryStore {
    runs_dir: PathBuf,
    current_run_id: String,
    cache: Arc<Mutex<HashMap<String, CachedRunSummary>>>,
    conversation_cache: Arc<Mutex<ConversationCache>>,
}

impl HistoryStore {
    pub fn new(runs_dir: PathBuf, current_run_id: String) -> Self {
        Self {
            runs_dir,
            current_run_id,
            cache: Default::default(),
            conversation_cache: Default::default(),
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

            if !is_current {
                let cache = self.cache.lock().unwrap();
                if let Some(cached) = cache.get(&run_id)
                    && cached.events_stamp == events_stamp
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

    fn load_cached_conversation_state(
        &self,
        run_id: &str,
        dir: &Path,
    ) -> Result<Arc<ParsedRunConversations>, HistoryError> {
        let events_stamp = file_stamp(&dir.join("events.jsonl"))?;

        {
            let mut cache = self.conversation_cache.lock().unwrap();
            if let Some(entry) = cache.entries.get(run_id)
                && entry.events_stamp == events_stamp
            {
                let parsed = Arc::clone(&entry.parsed);
                cache.touch(run_id);
                return Ok(parsed);
            }
        }

        let parsed = Arc::new(parse_run_conversations(dir)?);
        let mut cache = self.conversation_cache.lock().unwrap();
        cache.insert(
            run_id.to_owned(),
            CachedRunConversation {
                events_stamp,
                parsed: Arc::clone(&parsed),
            },
        );
        Ok(parsed)
    }

    pub fn conversation(
        &self,
        run_id: &str,
        branch_id: &str,
    ) -> Result<HistoryConversation, HistoryError> {
        let dir = self.run_dir(run_id)?;
        let parsed = self.load_cached_conversation_state(run_id, &dir)?;
        let Some(branch) = parsed.branches.get(branch_id) else {
            return Err(HistoryError::NotFound(format!(
                "Unknown Branch {branch_id} in run {run_id}"
            )));
        };

        let (inherited, messages) =
            reconstruct_branch_messages(branch_id, &parsed, &mut HashSet::new());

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
    title: Option<String>,
}

fn summarize_run(
    dir: &Path,
    run_id: &str,
    is_current: bool,
    events_stamp: &FileStamp,
) -> io::Result<HistoryRunSummary> {
    let file = File::open(dir.join("events.jsonl"))?;
    let mut workspace_path: Option<String> = None;
    let mut has_session = false;
    let mut started_at_ms: Option<u64> = None;
    let mut updated_at_ms: Option<u64> = None;
    let mut event_count: usize = 0;

    let mut task_order: Vec<String> = Vec::new();
    let mut tasks: HashMap<String, TaskAccumulator> = HashMap::new();
    let mut branch_task: HashMap<String, String> = HashMap::new();
    let mut first_user_title_by_branch: HashMap<String, String> = HashMap::new();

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
            Some("run_metadata") => {
                if let Some(ws) = record["workspace_path"].as_str() {
                    workspace_path = Some(ws.to_owned());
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
            Some("agent_ready") | Some("agent_released") => {
                if !record["session"].is_null() {
                    has_session = true;
                }
            }
            Some("transcript") => {
                let is_user = record["role"].as_str() == Some("user")
                    || record["entry"]["role"].as_str() == Some("user");
                if is_user
                    && let Some(branch_id) = record["branch_id"].as_str()
                    && let Some(preview) = extract_message_preview(&record["entry"])
                {
                    first_user_title_by_branch
                        .entry(branch_id.to_owned())
                        .or_insert_with(|| preview.clone());
                    if let Some(task_id) = branch_task.get(branch_id).cloned()
                        && let Some(task) = tasks.get_mut(&task_id)
                        && task.title.is_none()
                    {
                        task.title = Some(preview);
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
                        if task.title.is_none()
                            && let Some(title) = first_user_title_by_branch.get(branch_id)
                        {
                            task.title = Some(title.clone());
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

    let policy_name = fs::read(dir.join("policy.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .and_then(|value| value["name"].as_str().map(str::to_owned));

    let fallback_ms = stamp_ms(events_stamp);
    let task_summaries = task_order
        .into_iter()
        .filter_map(|id| tasks.remove(&id))
        .map(|task| {
            let status = if !is_current && task.status.as_deref() == Some("running") {
                None
            } else {
                task.status
            };
            HistoryTaskSummary {
                task_id: task.task_id,
                title: task.title,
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

    Ok(HistoryRunSummary {
        run_id: run_id.to_owned(),
        is_current,
        active: is_current,
        running: false,
        ready: false,
        resumable: is_current || has_session,
        workspace_path,
        policy_name,
        started_at_ms: started_at_ms.or(fallback_ms),
        updated_at_ms: updated_at_ms.or(fallback_ms),
        event_count,
        tasks: task_summaries,
    })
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
    branches: BTreeMap<String, ParsedBranch>,
    transcripts: HashMap<String, Vec<Value>>,
}

fn parse_run_conversations(dir: &Path) -> io::Result<ParsedRunConversations> {
    let file = File::open(dir.join("events.jsonl"))?;
    let mut branches: BTreeMap<String, ParsedBranch> = BTreeMap::new();
    let mut transcripts: HashMap<String, Vec<Value>> = HashMap::new();
    let mut seen_per_branch: HashMap<String, HashSet<String>> = HashMap::new();

    for line in io::BufReader::new(file).split(b'\n') {
        let line = line?;
        let Ok(record) = serde_json::from_slice::<Value>(&line) else {
            continue;
        };
        match record["message"].as_str() {
            Some("transcript") => {
                if let Some(branch_id) = record["branch_id"].as_str()
                    && let Some(entry) = record.get("entry").filter(|value| !value.is_null())
                {
                    let should_push = match record["session_entry_id"].as_str() {
                        Some(entry_id) => seen_per_branch
                            .entry(branch_id.to_owned())
                            .or_default()
                            .insert(entry_id.to_owned()),
                        None => true,
                    };
                    if should_push {
                        transcripts
                            .entry(branch_id.to_owned())
                            .or_default()
                            .push(entry.clone());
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
        branches,
        transcripts,
    })
}

fn reconstruct_branch_messages(
    branch_id: &str,
    parsed: &ParsedRunConversations,
    visiting: &mut HashSet<String>,
) -> (Vec<Value>, Vec<Value>) {
    if !visiting.insert(branch_id.to_owned()) {
        return (Vec::new(), Vec::new());
    }

    let messages = parsed
        .transcripts
        .get(branch_id)
        .cloned()
        .unwrap_or_default();

    let inherited = if let Some(branch) = parsed.branches.get(branch_id)
        && let Some(parent_id) = branch.parent_branch_id.as_deref()
    {
        let (mut parent_inherited, parent_messages) =
            reconstruct_branch_messages(parent_id, parsed, visiting);
        let prefix = branch
            .parent_transcript_count_at_fork
            .min(parent_messages.len());
        parent_inherited.extend(parent_messages.into_iter().take(prefix));
        parent_inherited
    } else {
        Vec::new()
    };

    (inherited, messages)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::Write;
    use tempfile::TempDir;

    fn write_sample_run(dir: &Path, num_entries: usize) {
        fs::create_dir_all(dir).unwrap();
        let mut events = File::create(dir.join("events.jsonl")).unwrap();
        let start = json!({
            "message": "observation",
            "observation": ObservationEvent {
                sequence: 1,
                timestamp_ms: 1000,
                task_id: "t1".into(),
                content: ObservationContent::BranchCreated {
                    branch_id: "b1".into(),
                    parent_branch_id: None,
                    role: BranchRole::Authority,
                    chance_id: None,
                    speculation_kind: None,
                    speculation_started_at_ms: None,
                },
            }
        });
        writeln!(events, "{start}").unwrap();
        for i in 1..=num_entries {
            let entry_id = format!("e{i}");
            let tr = json!({
                "message": "transcript",
                "branch_id": "b1",
                "session_entry_id": entry_id,
                "role": "assistant",
                "entry": {
                    "role": "assistant",
                    "content": [{"type": "text", "text": "hello world payload"}]
                }
            });
            writeln!(events, "{tr}").unwrap();
        }
    }

    #[test]
    fn conversation_cache_hits_and_invalidates_on_change() {
        let temp = TempDir::new().unwrap();
        let run_dir = temp.path().join("run-1");
        write_sample_run(&run_dir, 49);

        let store = HistoryStore::new(temp.path().to_path_buf(), "run-other".into());
        let first = store.conversation("run-1", "b1").unwrap();
        assert_eq!(first.messages.len(), 49);

        let second = store.conversation("run-1", "b1").unwrap();
        assert_eq!(second.messages.len(), 49);

        // Append one more transcript entry and ensure cache invalidates.
        let mut events = fs::OpenOptions::new()
            .append(true)
            .open(run_dir.join("events.jsonl"))
            .unwrap();
        writeln!(
            events,
            "{}",
            json!({
                "message": "transcript",
                "branch_id": "b1",
                "session_entry_id": "e50",
                "role": "assistant",
                "entry": {"role": "assistant", "content": [{"type": "text", "text": "updated"}]}
            })
        )
        .unwrap();
        drop(events);

        let third = store.conversation("run-1", "b1").unwrap();
        assert_eq!(third.messages.len(), 50);
    }

    #[test]
    fn conversation_cache_respects_lru_capacity() {
        let temp = TempDir::new().unwrap();
        for i in 0..10 {
            write_sample_run(&temp.path().join(format!("run-{i}")), 5);
        }
        let store = HistoryStore::new(temp.path().to_path_buf(), "run-live".into());
        for i in 0..10 {
            store.conversation(&format!("run-{i}"), "b1").unwrap();
        }
        let cache = store.conversation_cache.lock().unwrap();
        assert_eq!(cache.entries.len(), CONVERSATION_CACHE_CAPACITY);
        assert!(!cache.entries.contains_key("run-0"));
        assert!(!cache.entries.contains_key("run-1"));
        assert!(cache.entries.contains_key("run-9"));
    }

    #[test]
    fn summarize_run_extracts_title_and_resumable_from_events_alone() {
        let temp = TempDir::new().unwrap();
        let run_dir = temp.path().join("run-dsh");
        fs::create_dir_all(&run_dir).unwrap();
        let mut events = File::create(run_dir.join("events.jsonl")).unwrap();
        writeln!(
            events,
            "{}",
            json!({"message": "run_metadata", "driver": "dsh", "workspace_path": "/tmp/ws"})
        )
        .unwrap();
        writeln!(
            events,
            "{}",
            json!({
                "message": "observation",
                "observation": ObservationEvent {
                    sequence: 1,
                    timestamp_ms: 1000,
                    task_id: "t1".into(),
                    content: ObservationContent::BranchCreated {
                        branch_id: "b1".into(),
                        parent_branch_id: None,
                        role: BranchRole::Authority,
                        chance_id: None,
                        speculation_kind: None,
                        speculation_started_at_ms: None,
                    },
                }
            })
        )
        .unwrap();
        writeln!(
            events,
            "{}",
            json!({
                "message": "transcript",
                "branch_id": "b1",
                "session_entry_id": "1",
                "role": "user",
                "entry": {"role": "user", "content": [{"type": "text", "text": "fix the build"}]}
            })
        )
        .unwrap();
        writeln!(
            events,
            "{}",
            json!({
                "message": "agent_released",
                "task_id": "t1",
                "session": {"driver": "dsh", "id": "dsh-1"}
            })
        )
        .unwrap();
        drop(events);

        let store = HistoryStore::new(temp.path().to_path_buf(), "run-live".into());
        let response = store.list_runs().unwrap();
        assert_eq!(response.runs.len(), 1);
        let run = &response.runs[0];
        assert!(run.resumable);
        assert_eq!(run.workspace_path.as_deref(), Some("/tmp/ws"));
        assert_eq!(run.tasks[0].title.as_deref(), Some("fix the build"));
    }

    #[test]
    #[ignore]
    fn bench_conversation_cache_speedup() {
        let temp = TempDir::new().unwrap();
        let run_dir = temp.path().join("run-bench");
        fs::create_dir_all(&run_dir).unwrap();
        let mut events = File::create(run_dir.join("events.jsonl")).unwrap();
        for b in 0..50 {
            let branch_id = format!("b{b}");
            let start = json!({
                "message": "observation",
                "observation": ObservationEvent {
                    sequence: (b + 1) as u64,
                    timestamp_ms: 1000,
                    task_id: "t1".into(),
                    content: ObservationContent::BranchCreated {
                        branch_id: branch_id.clone(),
                        parent_branch_id: None,
                        role: BranchRole::Candidate,
                        chance_id: None,
                        speculation_kind: None,
                        speculation_started_at_ms: None,
                    },
                }
            });
            writeln!(events, "{start}").unwrap();
            for i in 1..=100 {
                let entry_id = format!("{branch_id}-e{i}");
                writeln!(
                    events,
                    "{}",
                    json!({
                        "message": "transcript",
                        "branch_id": branch_id,
                        "session_entry_id": entry_id,
                        "role": "assistant",
                        "entry": {"role": "assistant", "content": [{"type": "text", "text": "hello world payload"}]}
                    })
                )
                .unwrap();
            }
        }
        drop(events);

        let store = HistoryStore::new(temp.path().to_path_buf(), "run-other".into());
        let t0 = std::time::Instant::now();
        let first = store.conversation("run-bench", "b0").unwrap();
        let cold_us = t0.elapsed().as_micros();
        assert_eq!(first.messages.len(), 100);

        let iterations = 100u128;
        let t1 = std::time::Instant::now();
        for i in 0..iterations {
            let bid = format!("b{}", i % 50);
            let cached = store.conversation("run-bench", &bid).unwrap();
            assert_eq!(cached.messages.len(), 100);
        }
        let warm_us = t1.elapsed().as_micros() / iterations;
        println!(
            "history::conversation (50 branches, 5000 entries) cold={} us, warm={} us, speedup={:.1}x",
            cold_us,
            warm_us,
            cold_us as f64 / warm_us.max(1) as f64
        );
    }
}
