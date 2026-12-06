use super::{ActionKind, BranchProgress, Value};
use crate::control_plane::policy::PolicyMetric;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::BTreeSet;

#[derive(Clone, Copy)]
enum ActionSemantic {
    Read,
    Write,
    Exec,
    Other,
    ModelInference,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub(super) struct ActionCounts {
    total: usize,
    read: usize,
    write: usize,
    exec: usize,
    other: usize,
    model_inference: usize,
}

impl ActionCounts {
    pub(super) fn record(&mut self, kind: ActionKind, name: &str, args: &Value) {
        use ActionSemantic::*;
        self.total += 1;
        let mut add = |category| {
            *match category {
                Read => &mut self.read,
                Write => &mut self.write,
                Exec => &mut self.exec,
                Other => &mut self.other,
                ModelInference => &mut self.model_inference,
            } += 1;
        };
        match (kind, name) {
            (ActionKind::ModelInference, _) => add(ModelInference),
            (ActionKind::ToolExecution, "read" | "read_file" | "list_directory") => add(Read),
            (ActionKind::ToolExecution, "write" | "write_file") => add(Write),
            (ActionKind::ToolExecution, "edit" | "replace_text") => {
                add(Read);
                add(Write);
            }
            (ActionKind::ToolExecution, "bash" | "exec") => {
                add(Exec);
                let source = args["command"].as_str().unwrap_or_default();
                // This is a heuristic, not a shell parser or an authorization decision.
                if source.contains('<')
                    || source
                        .split(|c: char| c.is_whitespace() || ";|&()".contains(c))
                        .any(|word| {
                            matches!(
                                word,
                                "cat" | "head" | "tail" | "grep" | "rg" | "ls" | "find"
                            )
                        })
                {
                    add(Read);
                }
                if source.contains('>')
                    || source
                        .split(|c: char| c.is_whitespace() || ";|&()".contains(c))
                        .any(|word| matches!(word, "touch" | "cp" | "mv" | "rm" | "mkdir" | "tee"))
                {
                    add(Write);
                }
            }
            _ => add(Other),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub(super) struct ActionWrites {
    by_action: Vec<WriteRecord>,
    paths: BTreeSet<String>,
    truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct WriteRecord {
    action_id: String,
    paths: BTreeSet<String>,
    truncated: bool,
}

impl ActionWrites {
    pub(super) fn record(&mut self, action_id: &str, name: &str, evidence: Option<&Value>) {
        let writes = evidence.and_then(|e| e.get("action_writes"));
        if writes.is_none()
            && !matches!(
                name,
                "bash" | "exec" | "write" | "write_file" | "edit" | "replace_text"
            )
        {
            return;
        }
        let mut truncated = writes
            .and_then(|v| v["truncated"].as_bool())
            .unwrap_or(true);
        let mut paths = BTreeSet::new();
        if let Some(entries) = writes.and_then(|v| v["paths"].as_array()) {
            for entry in entries {
                if let Some(path) = entry.as_str().filter(|path| {
                    !path.contains('\0')
                        && path.strip_prefix('/').is_some_and(|relative| relative.is_empty() || relative
                            .split('/')
                            .all(|segment| !matches!(segment, "" | "." | "..")))
                }) {
                    paths.insert(path.to_owned());
                } else {
                    truncated = true;
                }
            }
        } else {
            truncated = true;
        }
        self.paths.extend(paths.iter().cloned());
        self.truncated |= truncated;
        self.by_action.push(WriteRecord {
            action_id: action_id.to_owned(),
            paths,
            truncated,
        });
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct NetAccess {
    host: String,
    port: u16,
    method: Option<String>,
    simulated: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub(super) struct ActionNetAccesses {
    by_action: Vec<NetAccessRecord>,
    accesses: BTreeSet<NetAccess>,
    truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct NetAccessRecord {
    action_id: String,
    accesses: BTreeSet<NetAccess>,
    truncated: bool,
}

impl ActionNetAccesses {
    pub(super) fn record(&mut self, action_id: &str, evidence: Option<&Value>) {
        let mut truncated = evidence.and_then(|value| value["truncated"].as_bool()).unwrap_or(true);
        let mut accesses = BTreeSet::new();
        if let Some(entries) = evidence.and_then(|value| value["accesses"].as_array()) {
            for entry in entries {
                match NetAccess::deserialize(entry) {
                    Ok(access) => { accesses.insert(access); }
                    Err(_) => truncated = true,
                }
            }
        } else {
            truncated = true;
        }
        self.accesses.extend(accesses.iter().cloned());
        self.truncated |= truncated;
        self.by_action.push(NetAccessRecord { action_id: action_id.into(), accesses, truncated });
    }
}

impl BranchProgress {
    pub(crate) fn project_metrics(&self, metrics: &[PolicyMetric], data: &mut Value) {
        if metrics.contains(&PolicyMetric::ActionCounts) {
            data["state"]["action_counts"] = json!(
                self.action_counts
                    .as_deref()
                    .unwrap_or(&ActionCounts::default())
            );
        }
        if metrics.contains(&PolicyMetric::ActionNetAccesses) {
            data["state"]["action_net_accesses"] = json!(self.action_net_accesses.as_deref().unwrap_or(&ActionNetAccesses::default()));
        }
        if metrics.contains(&PolicyMetric::ActionWrites) {
            data["state"]["action_writes"] = json!(
                self.action_writes
                    .as_deref()
                    .unwrap_or(&ActionWrites::default())
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metrics_are_independent_and_count_one_multi_label_action() {
        let mut progress = BranchProgress::default();
        let mut input = json!({"state":{"existing":1}});
        progress.project_metrics(&[], &mut input);
        assert_eq!(input, json!({"state":{"existing":1}}));
        progress
            .action_counts
            .get_or_insert_with(Default::default)
            .record(
                ActionKind::ToolExecution,
                "bash",
                &json!({"command":"cat a > b; cat c"}),
            );
        progress.project_metrics(&[PolicyMetric::ActionCounts], &mut input);
        assert_eq!(
            input["state"]["action_counts"],
            json!({"total":1,"read":1,"write":1,"exec":1,"other":0,"model_inference":0})
        );
        assert!(input["state"].get("action_writes").is_none());
        let mut input = json!({});
        progress.project_metrics(&[PolicyMetric::ActionWrites], &mut input);
        assert_eq!(
            input["state"],
            json!({"action_writes":{"by_action":[],"paths":[],"truncated":false}})
        );
    }
}
