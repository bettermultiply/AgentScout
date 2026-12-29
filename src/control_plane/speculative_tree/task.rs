use crate::protocol::contract::{MaterializationConflict, MaterializationResolution};
use super::*;
use crate::protocol::contract::OperationResult;
use serde_json::json;

#[derive(Debug, Clone, PartialEq, Default)]
pub(super) enum TaskLifecycle {
    #[default]
    Idle,
    Finishing(FinishingTask),
    Stopping {
        deadline: u64,
        finishing: Option<FinishingTask>,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub(super) struct FinishingTask {
    end: TaskEnd,
    materialization: Materialization,
}

impl TaskLifecycle {
    fn finishing(&self) -> Option<&FinishingTask> {
        match self {
            Self::Idle => None,
            Self::Finishing(task) => Some(task),
            Self::Stopping { finishing, .. } => finishing.as_ref(),
        }
    }

    fn finishing_mut(&mut self) -> Option<&mut FinishingTask> {
        match self {
            Self::Idle => None,
            Self::Finishing(task) => Some(task),
            Self::Stopping { finishing, .. } => finishing.as_mut(),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
enum TaskEnd {
    Completed,
    Terminating {
        exit: bool,
        failed: bool,
        aborted: BTreeSet<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Default)]
enum Materialization {
    #[default]
    Pending,
    Resolving(MaterializationResolution),
    Conflicted(Vec<MaterializationConflict>),
    InFlight,
    Received(Box<Result<OperationResult, String>>),
    Failed,
}

pub(crate) type MaterializationCompletion = (Vec<AgentCommand>, bool, Result<(), String>);

impl SpeculativeTree {
    pub fn task_finishing(&self) -> bool {
        self.task.finishing().is_some()
    }

    pub(crate) fn task_terminating(&self) -> bool {
        self.task
            .finishing()
            .is_some_and(|task| matches!(task.end, TaskEnd::Terminating { .. }))
    }

    pub(crate) fn shutdown_requested(&self) -> bool {
        self.is_stopping()
            || self.task.finishing().is_some_and(|task| {
                matches!(task.end, TaskEnd::Terminating { exit: true, .. })
            })
    }

    pub(crate) fn finish_task(&mut self) {
        let finishing = || FinishingTask {
            end: TaskEnd::Completed,
            materialization: Materialization::Pending,
        };
        match &mut self.task {
            TaskLifecycle::Idle => self.task = TaskLifecycle::Finishing(finishing()),
            TaskLifecycle::Stopping {
                finishing: task, ..
            } => {
                task.get_or_insert_with(finishing);
            }
            TaskLifecycle::Finishing(_) => {}
        }
    }

    pub(super) fn complete_task(&mut self) {
        match &mut self.task {
            TaskLifecycle::Stopping { finishing, .. } => *finishing = None,
            _ => self.task = TaskLifecycle::Idle,
        }
    }

    pub(crate) fn retry_materialization(&mut self) {
        if let Some(FinishingTask {
            materialization: phase @ Materialization::Failed,
            ..
        }) = self.task.finishing_mut()
        {
            *phase = Materialization::Pending;
        }
    }

    pub(crate) fn materialization_conflicts(&self) -> &[MaterializationConflict] {
        match self.task.finishing().map(|task| &task.materialization) {
            Some(Materialization::Conflicted(conflicts)) => conflicts,
            _ => &[],
        }
    }

    pub(crate) fn resolve_materialization(&mut self, resolution: MaterializationResolution) -> Result<(), &'static str> {
        let Some(FinishingTask { materialization: phase @ Materialization::Conflicted(_), .. }) = self.task.finishing_mut() else {
            return Err("No materialization conflict to resolve");
        };
        if resolution == MaterializationResolution::Overwrite
            && matches!(phase, Materialization::Conflicted(conflicts) if conflicts.iter().any(|conflict| !conflict.overwritable))
        {
            return Err("A redirect source is missing or no longer a directory. Choose skip or discard.");
        }
        *phase = Materialization::Resolving(resolution);
        Ok(())
    }

    pub(crate) fn progress_cancellation(&mut self) -> io::Result<Vec<AgentCommand>> {
        // A Promote receipt can select a new writer while cancellation is in transit.
        let commands_pending = self.pending_commands();
        let accepting = self.pending_acceptance.is_some();
        let running = self.authority_running();
        if let Some(FinishingTask {
            end: TaskEnd::Terminating { aborted, exit, failed },
            ..
        }) = self.task.finishing_mut()
            // A failed turn sends TurnCompleted after reporting the error. Let it finish
            // instead of aborting the retained session while it is settling.
            && (!*failed || *exit || !running)
            && !commands_pending
            && !accepting
            && self
                .authority_branch_id
                .as_ref()
                .is_some_and(|id| aborted.insert(id.clone()))
        {
            return self.interrupt_writers();
        }
        Ok(Vec::new())
    }

    pub(crate) fn cancel_task(&mut self, exit: bool) -> io::Result<Vec<AgentCommand>> {
        if self.is_stopping() {
            return Ok(Vec::new());
        }
        if let Some(FinishingTask {
            end: TaskEnd::Terminating {
                exit: requested, ..
            },
            ..
        }) = self.task.finishing_mut()
        {
            *requested |= exit;
            if exit {
                self.queued_prompts.clear();
            }
            self.retry_materialization();
            return self.retry_cleanup();
        }
        if !self.task_finishing()
            && !self.authority_running()
            && !self.pending_work()
            && self.task_writers_drained()
        {
            return if exit {
                self.begin_shutdown()
            } else {
                Ok(Vec::new())
            };
        }
        self.finish_task();
        self.queued_prompts.clear();
        let accepting = self.pending_acceptance.is_some();
        if let Some(FinishingTask { end, .. }) = self.task.finishing_mut() {
            *end = TaskEnd::Terminating {
                exit,
                failed: false,
                aborted: self.authority_branch_id.iter().filter(|_| !accepting).cloned().collect(),
            };
        }
        if accepting {
            // Keep both sessions until Runtime and Agent agree on the handoff.
            self.interrupt_acceptance();
            return Ok(Vec::new());
        }
        self.interrupt_writers()
    }

    pub(crate) fn fail_task(&mut self, exit: bool) {
        self.finish_task();
        if let Some(FinishingTask { end, .. }) = self.task.finishing_mut() {
            match end {
                TaskEnd::Completed => {
                    *end = TaskEnd::Terminating {
                        exit,
                        failed: true,
                        aborted: BTreeSet::new(),
                    }
                }
                TaskEnd::Terminating {
                    exit: requested,
                    failed,
                    ..
                } => {
                    *requested |= exit;
                    *failed = true;
                }
            }
        }
    }

    pub(crate) fn fail_task_and_exit(&mut self) -> io::Result<Vec<AgentCommand>> {
        self.fail_task(true);
        self.interrupt()
    }

    pub fn is_stopping(&self) -> bool {
        matches!(self.task, TaskLifecycle::Stopping { .. })
    }

    pub(super) fn shutdown_deadline(&self) -> Option<u64> {
        match self.task {
            TaskLifecycle::Stopping { deadline, .. } => Some(deadline),
            _ => None,
        }
    }

    pub fn begin_shutdown(&mut self) -> io::Result<Vec<AgentCommand>> {
        self.record_session_interruption(None, "Session shutdown");
        if !self.is_stopping() {
            // Forced shutdown can overlap a task that is still draining or materializing.
            let finishing = match std::mem::take(&mut self.task) {
                TaskLifecycle::Finishing(task) => Some(task),
                _ => None,
            };
            self.task = TaskLifecycle::Stopping {
                deadline: now_ms() + 10_000,
                finishing,
            };
            self.queued_prompts.clear();
        }
        self.shutdown_cleanup()
    }

    pub(crate) fn shutdown_ready(&mut self) -> io::Result<bool> {
        Ok(self.is_stopping() && !self.cleanup_pending()? && !self.pending_work())
    }

    pub(crate) fn start_materialization(&mut self) -> Option<(String, MaterializationResolution)> {
        let resolution = match self.task.finishing().map(|task| &task.materialization) {
            Some(Materialization::Pending) => MaterializationResolution::Check,
            Some(Materialization::Resolving(resolution)) => *resolution,
            _ => return None,
        };
        if self.authority_running() || !self.task_writers_drained() {
            return None;
        }
        let authority = self.authority_branch_id.as_ref();
        let environment = authority
            .and_then(|id| self.branches.get(id))
            .and_then(|branch| branch.environment_id.clone());
        let Some(FinishingTask {
            materialization: phase,
            ..
        }) = self.task.finishing_mut()
        else {
            unreachable!()
        };
        if environment.is_some() {
            *phase = Materialization::InFlight;
            self.pending_records
                .push(json!({"message":"materialization_started","branch_id":authority}));
        } else {
            *phase = Materialization::Received(Box::new(Err(
                "authority Branch or Environment missing".into(),
            )));
        }
        environment.map(|environment| (environment, resolution))
    }

    pub(crate) fn materialized(&mut self, result: Result<OperationResult, String>) {
        if let Some(FinishingTask {
            materialization: phase @ Materialization::InFlight,
            ..
        }) = self.task.finishing_mut()
        {
            *phase = Materialization::Received(Box::new(result));
        }
    }

    pub(crate) fn finish_materialization(
        &mut self,
        failed: bool,
    ) -> io::Result<Option<MaterializationCompletion>> {
        if !self
            .task
            .finishing()
            .is_some_and(|task| matches!(task.materialization, Materialization::Received(_)))
            || self.authority_running()
            || !self.task_writers_drained()
        {
            return Ok(None);
        }
        let fatal_authority = self.authority_failure().is_some();
        let Some(FinishingTask {
            end,
            materialization: phase,
        }) = self.task.finishing_mut()
        else {
            unreachable!()
        };
        let Materialization::Received(result) = std::mem::take(phase) else {
            unreachable!()
        };
        let authority = &self.authority_branch_id;
        match *result {
            Ok(result) if result.filesystem.as_ref().is_some_and(|fs| !fs.materialization_conflicts.is_empty()) => {
                let conflicts = result.filesystem.unwrap().materialization_conflicts;
                self.pending_records.push(json!({"message":"materialization_conflicted","branch_id":authority,"conflicts":conflicts}));
                *phase = Materialization::Conflicted(conflicts);
                Ok(None)
            }
            Ok(result) => {
                let (exit, status) = match end {
                    TaskEnd::Completed => (false, if failed { "failed" } else { "succeeded" }),
                    TaskEnd::Terminating {
                        exit,
                        failed: task_failed,
                        ..
                    } => (
                        *exit,
                        if failed || *task_failed {
                            "failed"
                        } else {
                            "cancelled"
                        },
                    ),
                };
                self.pending_records.push(json!({"message":"materialization_completed","branch_id":authority,"filesystem":result.filesystem}));
                self.pending_records.push(
                    json!({"message":"task_completed","branch_id":authority,"status":status}),
                );
                self.complete_task();
                let commands = if exit {
                    self.begin_shutdown()?
                } else {
                    Vec::new()
                };
                Ok(Some((commands, !exit, Ok(()))))
            }
            Err(error) => {
                *phase = Materialization::Failed;
                self.pending_records.push(json!({"message":"materialization_failed","branch_id":authority,"reason":error}));
                let commands = if fatal_authority {
                    self.pending_records.push(json!({"message":"task_completed","branch_id":authority,"status":"failed"}));
                    self.complete_task();
                    self.begin_shutdown()?
                } else {
                    Vec::new()
                };
                Ok(Some((commands, false, Err(error))))
            }
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct TaskEndTrace {
    pub actions: Vec<(u64, Value)>,
    pub chances: BTreeMap<String, Value>,
    pub settlements: BTreeMap<String, Vec<Value>>,
}

const TASK_END_SUMMARY_MAX_BYTES: usize = 16 * 1024;

pub(crate) fn task_end_summary(value: &Value) -> Value {
    fn encoded_len(value: &Value) -> usize {
        serde_json::to_vec(value).map_or(usize::MAX, |bytes| bytes.len())
    }

    fn cap(value: &Value) -> Value {
        if encoded_len(value) <= TASK_END_SUMMARY_MAX_BYTES {
            return value.clone();
        }
        match value {
            Value::String(text) => {
                let mut end = text.floor_char_boundary(TASK_END_SUMMARY_MAX_BYTES.saturating_sub(2));
                while serde_json::to_vec(&text[..end]).map_or(true, |bytes| bytes.len() > TASK_END_SUMMARY_MAX_BYTES) {
                    if end == 0 { break; }
                    end = text[..end].floor_char_boundary(end - 1);
                }
                Value::String(text[..end].to_owned())
            }
            Value::Array(items) => {
                let mut result = Vec::new();
                for item in items {
                    let candidate = cap(item);
                    result.push(candidate);
                    if encoded_len(&Value::Array(result.clone())) > TASK_END_SUMMARY_MAX_BYTES {
                        result.pop();
                        break;
                    }
                }
                Value::Array(result)
            }
            Value::Object(entries) => {
                let mut result = serde_json::Map::new();
                for (key, item) in entries {
                    result.insert(key.clone(), cap(item));
                    if encoded_len(&Value::Object(result.clone())) > TASK_END_SUMMARY_MAX_BYTES {
                        result.remove(key);
                        break;
                    }
                }
                Value::Object(result)
            }
            _ => value.clone(),
        }
    }

    cap(value)
}

impl ChanceRecord {
    pub(crate) fn task_end_summary(&self) -> Value {
        json!({
            "chance_id": self.chance_id, "rule_name": self.rule_name,
            "prediction": self.proposals.first().and_then(|p| p.payload.as_ref()).map(task_end_summary),
            "proposals": self.proposals.iter().map(|proposal| json!({
                "proposal_id": proposal.proposal_id,
                "rule_name": proposal.rule_name,
                "payload": proposal.payload.as_ref().map(task_end_summary),
                "base_chance_id": proposal.base_chance_id,
                "provenance": proposal.provenance.as_ref().map(task_end_summary),
                "model_options": (!proposal.model_options.is_null()).then(|| task_end_summary(&proposal.model_options)),
            })).collect::<Vec<_>>(),
            "real_result": self.authority_outcome.as_ref().map(task_end_summary),
            "stage": self.stage,
        })
    }
}

impl ActionFinishedFact {
    pub(crate) fn task_end_summary(&self, active: Option<&ActionRecord>) -> (u64, Value) {
        let result = self.result.as_ref().unwrap_or(&Value::Null);
        (self.started_at_ms.unwrap_or(self.timestamp_ms), json!({
            "action_id": self.action_id, "kind": self.action_kind,
            "name": active.map(|a| a.name.as_str()).or_else(|| result["tool_name"].as_str()),
            "arguments": active.and_then(|a| a.arguments.as_ref()).or_else(|| result.get("arguments")).map(task_end_summary),
            "result": self.result.as_ref().map(task_end_summary),
            "duration_ms": self.started_at_ms.and_then(|start| self.timestamp_ms.checked_sub(start)),
            "status": self.status,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::{ChanceRecord, task_end_summary};
    use serde_json::json;

    #[test]
    fn chance_summary_keeps_all_proposals_and_the_legacy_prediction() {
        let chance: ChanceRecord = serde_json::from_value(json!({
            "chance_id": "c", "parent_branch_id": "b", "operation_id": "op",
            "tool_name": "bash", "arguments": {}, "stage": "pending", "authority": "arrived",
            "branch_ids": [], "authority_outcome": {"exit_code": 0},
            "proposals": [
                {"proposal_id": "p1", "rule_name": "first", "payload": {"exit_code": 1}},
                {"proposal_id": "p2", "rule_name": "second", "payload": "é".repeat(16 * 1024),
                 "base_chance_id": "base", "provenance": {"source": "test"}, "model_options": {"model": "mock/test"}}
            ]
        })).unwrap();
        let summary = chance.task_end_summary();
        let proposals = summary["proposals"].as_array().unwrap();
        assert_eq!(proposals.len(), 2);
        assert_eq!(summary["prediction"], proposals[0]["payload"]);
        assert_eq!(summary["real_result"], json!({"exit_code": 0}));
        assert_eq!(proposals[1]["proposal_id"], "p2");
        assert_eq!(proposals[1]["rule_name"], "second");
        assert_eq!(proposals[1]["base_chance_id"], "base");
        assert_eq!(proposals[1]["provenance"]["source"], "test");
        assert_eq!(proposals[1]["model_options"]["model"], "mock/test");
        assert_eq!(serde_json::to_vec(&proposals[1]["payload"]).unwrap().len(), 16 * 1024);
    }

    #[test]
    fn task_end_summary_preserves_json_shape_and_caps_bytes() {
        let value = json!({"nested": {"items": ["x".repeat(20 * 1024)]}, "status": "ok"});
        let summary = task_end_summary(&value);
        assert!(serde_json::to_vec(&summary).unwrap().len() <= 16 * 1024);
        assert!(summary["nested"].is_object());
        assert!(summary["nested"]["items"].is_array());
        assert!(summary["status"].is_string());
    }
}
