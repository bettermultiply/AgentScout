use serde_json::{Value, json};
use std::{
    fs,
    io::{self, BufRead},
    path::{Path, PathBuf},
};

pub struct EndedRun {
    pub session: Value,
    pub workspace: Option<PathBuf>,
    pub sequence: usize,
}

impl EndedRun {
    pub fn open(run_dir: &Path) -> io::Result<Self> {
        Self::open_with_policy(run_dir, true)
    }

    /// Reopen any run whose Pi session file is intact, even if the latest task was cancelled or failed.
    pub fn open_resumable(run_dir: &Path) -> io::Result<Self> {
        Self::open_with_policy(run_dir, false)
    }

    fn open_with_policy(run_dir: &Path, require_succeeded: bool) -> io::Result<Self> {
        let file = fs::File::open(run_dir.join("events.jsonl"))?;
        let mut sequence = 0;
        let mut completed = None;
        let mut session = None;
        let mut workspace = None;
        for line in io::BufReader::new(file).lines() {
            sequence += 1;
            let Ok(record) = serde_json::from_str::<Value>(&line?) else {
                continue;
            };
            match record["message"].as_str() {
                Some("session_file") => {
                    workspace = record["workspace_path"]
                        .as_str()
                        .or_else(|| record["bindings"]["workspace_path"].as_str())
                        .map(PathBuf::from)
                        .or(workspace);
                }
                Some("task_started") => {
                    completed = None;
                    session = None;
                }
                Some("task_completed") => {
                    completed =
                        (record["status"] == "succeeded").then(|| record["task_id"].clone());
                    session = None;
                }
                Some("agent_released") if completed.as_ref() == Some(&record["task_id"]) => {
                    session = Some(record["session"].clone());
                }
                _ => {}
            }
        }
        if require_succeeded && completed.is_none() {
            return Err(io::Error::other("Latest task did not finish successfully"));
        }
        let session = session.unwrap_or_else(|| json!({"file": run_dir.join("session.jsonl")}));
        let file = session["file"]
            .as_str()
            .ok_or_else(|| io::Error::other("Ended run is missing its Pi session reference"))?;
        if !Path::new(file).is_absolute() || !Path::new(file).is_file() {
            return Err(io::Error::other(format!(
                "Ended run Pi session reference is unavailable: {file}"
            )));
        }
        if workspace.is_none()
            && let Ok(bytes) = fs::read(run_dir.join("final-tree.json"))
            && let Ok(legacy) = serde_json::from_slice::<Value>(&bytes)
        {
            workspace = legacy["workspace_path"].as_str().map(PathBuf::from);
        }
        Ok(Self {
            session,
            workspace,
            sequence,
        })
    }
}
