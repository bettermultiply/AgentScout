use serde_json::Value;
use std::{
    fs,
    io::{self, BufRead},
    path::{Path, PathBuf},
};

pub struct EndedRun {
    pub driver: Option<String>,
    pub session: Value,
    pub workspace: Option<PathBuf>,
    pub sequence: usize,
}

impl EndedRun {
    pub fn open(run_dir: &Path) -> io::Result<Self> {
        Self::open_with_policy(run_dir, true)
    }

    /// Reopen any run that recorded an opaque session reference, even if the latest task was cancelled or failed.
    pub fn open_resumable(run_dir: &Path) -> io::Result<Self> {
        Self::open_with_policy(run_dir, false)
    }

    fn open_with_policy(run_dir: &Path, require_succeeded: bool) -> io::Result<Self> {
        let file = fs::File::open(run_dir.join("events.jsonl"))?;
        let mut sequence = 0;
        let mut completed = None;
        let mut completed_session: Option<Value> = None;
        let mut last_session: Option<Value> = None;
        let mut driver: Option<String> = None;
        let mut workspace: Option<PathBuf> = None;

        for line in io::BufReader::new(file).lines() {
            sequence += 1;
            let Ok(record) = serde_json::from_str::<Value>(&line?) else {
                continue;
            };
            match record["message"].as_str() {
                Some("run_metadata") => {
                    workspace = record["workspace_path"].as_str().map(PathBuf::from).or(workspace);
                    driver = record["driver"].as_str().map(str::to_owned).or(driver);
                }
                Some("task_started") => {
                    completed = None;
                    completed_session = None;
                }
                Some("task_completed") => {
                    completed = (record["status"] == "succeeded").then(|| record["task_id"].clone());
                    completed_session = None;
                }
                Some(kind @ ("agent_ready" | "agent_released")) if !record["session"].is_null() => {
                    if driver.is_none()
                        && let Some(id) = record["session"]["driver"].as_str()
                    {
                        driver = Some(id.to_owned());
                    }
                    last_session = Some(record["session"].clone());
                    if kind == "agent_released" && completed.as_ref() == Some(&record["task_id"]) {
                        completed_session = Some(record["session"].clone());
                    }
                }
                _ => {}
            }
        }

        if require_succeeded && completed.is_none() {
            return Err(io::Error::other("Latest task did not finish successfully"));
        }

        let session = if require_succeeded {
            completed_session.or(last_session)
        } else {
            last_session
        }
        .ok_or_else(|| io::Error::other("Ended run is missing its session reference"))?;

        Ok(Self {
            driver,
            session,
            workspace,
            sequence,
        })
    }
}
