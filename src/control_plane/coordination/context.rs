use std::collections::{BTreeMap, HashSet};

use serde_json::{Map, Value, json};

use crate::control_plane::gateway::agent::protocol::{
    ActionKind, ActionStatus, BeforeActionRequest, BranchRole,
};
use crate::control_plane::policy::{ActionIoScope, CompiledPolicy, ContextField, Decision};
use crate::control_plane::speculative_tree::{BranchStatus, SpeculativeTree, summarize_task_end_field};
use crate::protocol::contract::RuntimeCapabilities;

use super::controller::{
    active_tools, branch_history, candidate_results, candidate_summary, content_with_truncated,
    dispose_authority_history, recent_completed_actions, session_tool_facts, summary,
};

pub(super) struct ContextScope<'a> {
    pub tree: &'a SpeculativeTree,
    pub policy: &'a CompiledPolicy,
    pub decision: Decision,
    pub rule_name: Option<&'a str>,
    pub branch_id: Option<&'a str>,
    pub parent_branch_id: Option<&'a str>,
    pub chance_id: Option<&'a str>,
    pub operation_id: Option<&'a str>,
    pub request: Option<&'a BeforeActionRequest>,
    pub runtime_capabilities: Option<&'a RuntimeCapabilities>,
    pub authority_outcome: Option<&'a Value>,
    pub candidate_id: Option<&'a str>,
}

pub(super) struct ContextBuilder;

impl ContextBuilder {
    pub(super) fn build(scope: &ContextScope<'_>) -> Map<String, Value> {
        Self::build_at(scope, super::execution::now_ms())
    }

    pub(super) fn build_at(scope: &ContextScope<'_>, now_ms: u64) -> Map<String, Value> {
        let fields = scope
            .policy
            .active_context_fields(scope.decision, scope.rule_name);
        let mut ctx = Map::new();
        let in_flight = || {
            let branch = scope.tree.branches.get(scope.branch_id?)?;
            if scope.decision == Decision::Rebalance {
                return branch.active_actions.iter()
                    .filter(|(_, action)| action.action_kind == ActionKind::ModelInference)
                    .max_by_key(|(id, action)| (action.started_at_ms, *id))
                    .map(|(id, action)| (id.as_str(), action));
            }
            let id = scope.operation_id?;
            branch.active_actions.get(id).map(|action| (id, action))
        };
        for field in fields {
            match field {
                ContextField::UserTask => {
                    let target = scope
                        .parent_branch_id
                        .or(scope.branch_id)
                        .or(scope.tree.authority_branch_id.as_deref());
                    ctx.insert(field.as_str().into(), extract_user_task(scope.tree, target));
                }
                ContextField::Branch => {
                    ctx.insert(
                        field.as_str().into(),
                        extract_branch(scope.tree, scope.branch_id),
                    );
                }
                ContextField::Workspace => {
                    ctx.insert(field.as_str().into(), json!(scope.tree.workspace()));
                }
                ContextField::Runtime => {
                    ctx.insert(
                        field.as_str().into(),
                        extract_runtime(scope.tree, scope.runtime_capabilities),
                    );
                }
                ContextField::PolicyState => {
                    let state = scope
                        .branch_id
                        .and_then(|id| scope.tree.branches.get(id))
                        .map(|record| record.policy_state.clone())
                        .unwrap_or_default();
                    ctx.insert(field.as_str().into(), Value::Object(state));
                }
                ContextField::History => {
                    let max_entries = scope
                        .policy
                        .history_max_entries(scope.decision, scope.rule_name);
                    if matches!(scope.decision, Decision::Match | Decision::Dispose) {
                        if let Some(parent) = scope.parent_branch_id {
                            let (history, observations) =
                                dispose_authority_history(scope.tree, parent, max_entries);
                            ctx.insert(field.as_str().into(), Value::Array(history));
                            ctx.insert(
                                "authority_observations".into(),
                                Value::Array(observations),
                            );
                        } else {
                            ctx.insert(field.as_str().into(), Value::Array(Vec::new()));
                        }
                    } else if let Some(branch) = scope.branch_id.or(scope.parent_branch_id) {
                        let op = scope.operation_id.unwrap_or("");
                        ctx.insert(
                            field.as_str().into(),
                            Value::Array(branch_history(scope.tree, branch, op, max_entries)),
                        );
                    } else {
                        ctx.insert(field.as_str().into(), Value::Array(Vec::new()));
                    }
                }
                ContextField::AuthoritySuffix => {
                    ctx.insert(
                        field.as_str().into(),
                        extract_authority_suffix(
                            scope.tree,
                            scope.chance_id,
                            scope.parent_branch_id,
                            scope.candidate_id,
                        ),
                    );
                }
                ContextField::AuthorityOutcome => {
                    ctx.insert(
                        field.as_str().into(),
                        scope.authority_outcome.cloned().unwrap_or(Value::Null),
                    );
                }
                ContextField::CandidateResults => {
                    if scope.decision != Decision::Dispose {
                        let results = scope
                            .candidate_id
                            .map(|cid| {
                                extract_candidate_results(scope.tree, cid)
                            })
                            .unwrap_or_default();
                        ctx.insert(field.as_str().into(), Value::Array(results));
                    }
                }
                ContextField::Scheduling => {
                    ctx.insert(field.as_str().into(), extract_scheduling(scope.tree));
                }
                ContextField::HookCount => {
                    if let Some(branch) = scope.branch_id.and_then(|id| scope.tree.branches.get(id))
                    {
                        ctx.insert(field.as_str().into(), json!(branch.progress.hook_count));
                    }
                }
                ContextField::ActiveTime => {
                    if let Some(branch) = scope.branch_id.and_then(|id| scope.tree.branches.get(id))
                    {
                        let now_ms = scope
                            .request
                            .map(|r| r.timestamp_ms)
                            .unwrap_or(branch.progress.started_at_ms);
                        let secs =
                            now_ms.saturating_sub(branch.progress.started_at_ms) as f64 / 1000.0;
                        ctx.insert(field.as_str().into(), json!(secs));
                    }
                }
                ContextField::ResourceCounters => {
                    if let Some(branch) = scope.branch_id.and_then(|id| scope.tree.branches.get(id))
                    {
                        let p = &branch.progress;
                        ctx.insert(
                            field.as_str().into(),
                            json!({
                                "model_inferences": p.model_inferences,
                                "tool_executions": p.tool_executions,
                                "failed_tools": p.failed_tools,
                            }),
                        );
                    }
                }
                ContextField::ResultFacts => {
                    if let Some(branch) = scope.branch_id.and_then(|id| scope.tree.branches.get(id))
                    {
                        let p = &branch.progress;
                        ctx.insert(
                            field.as_str().into(),
                            json!({
                                "last_action": p.last_action.clone().unwrap_or_else(|| json!({})),
                                "completed_tools": p.completed_tools,
                            }),
                        );
                    }
                }
                ContextField::SemanticFacts => {
                    if let Some(id) = scope.branch_id
                        && let Some(branch) = scope.tree.branches.get(id)
                    {
                        let chance = branch
                            .chance_id
                            .as_ref()
                            .and_then(|cid| scope.tree.chances.get(cid));
                        let proposal = scope.tree.branch_proposal(id);
                        let req = scope.request;
                        ctx.insert(
                            field.as_str().into(),
                            json!({
                                "workspace": req.and_then(|r| r.workspace.clone()).unwrap_or_else(|| scope.tree.workspace()),
                                "speculation_kind": chance.and_then(|c| c.speculation_kind),
                                "yielded": branch.yielded,
                                "prediction_kind": proposal.and_then(|p| p.payload.as_ref()).map(|value| {
                                    if value["kind"] == "predicted_tool_calls" { "predicted_tool_calls" } else { "tool_result" }
                                }),
                                "proposal_provenance": proposal.and_then(|p| p.provenance.as_ref()),
                                "base_chance_id": proposal.and_then(|p| p.base_chance_id.as_deref()),
                                "parent_steps_completed": branch.progress.parent_steps_completed,
                                "next_action": req.map(|r| json!({"kind": r.action_kind, "name": r.name, "arguments": r.arguments})),
                                "next_action_kind": req.map(|r| r.action_kind),
                                "next_action_name": req.map(|r| &r.name),
                                "arguments": req.map(|r| &r.arguments),
                            }),
                        );
                    }
                }
                ContextField::ActionWrites => {
                    if scope.decision != Decision::Dispose
                        && let Some(branch) = scope
                            .candidate_id
                            .or(scope.branch_id)
                            .and_then(|id| scope.tree.branches.get(id))
                    {
                        ctx.insert(field.as_str().into(), action_io_json(scope, branch, true));
                    }
                }
                ContextField::ActionReads => {
                    if scope.decision != Decision::Dispose
                        && let Some(branch) = scope
                            .candidate_id
                            .or(scope.branch_id)
                            .and_then(|id| scope.tree.branches.get(id))
                    {
                        ctx.insert(field.as_str().into(), action_io_json(scope, branch, false));
                    }
                }
                ContextField::ActionNetAccesses => {
                    if let Some(branch) = scope.branch_id.and_then(|id| scope.tree.branches.get(id))
                    {
                        ctx.insert(
                            field.as_str().into(),
                            branch.progress.action_net_accesses_json(),
                        );
                    }
                }
                ContextField::ToolLatency => {
                    ctx.insert(field.as_str().into(), scope.tree.tool_latency_json());
                }
                ContextField::InferenceLoad => {
                    let now_ms = scope.request.map_or(now_ms, |r| r.timestamp_ms);
                    ctx.insert(
                        field.as_str().into(),
                        scope.tree.inference_load_json(now_ms),
                    );
                }
                ContextField::SessionReusableTools => {
                    ctx.insert(field.as_str().into(), session_tool_facts(scope.tree));
                }
                ContextField::InFlightInference => {
                    let value = in_flight().map(|(action_id, action)| {
                            let elapsed_ms = action
                                .started_at_ms
                                .map_or(0, |start| now_ms.saturating_sub(start));
                            let progress = action.progress.as_ref();
                            json!({
                                "action_id": action_id,
                                "elapsed_ms": elapsed_ms,
                                "output_chars": progress.map_or(0, |p| p.output_chars),
                                "output_tokens": progress.and_then(|p| p.output_tokens),
                                "approx_tokens": progress.map_or(0, |p| p.approx_tokens),
                                "phase": progress.and_then(|p| p.phase.as_deref()),
                                "tool_names": progress.map_or(&[][..], |p| p.tool_names.as_slice()),
                            })
                        })
                        .unwrap_or(Value::Null);
                    ctx.insert(field.as_str().into(), value);
                }
                ContextField::UnchangedOverlaps => {
                    if scope.decision != Decision::Dispose {
                        ctx.insert(field.as_str().into(), json!({"files": [], "dirs": []}));
                    }
                }
                ContextField::ActionFreshness => {
                    if scope.decision != Decision::Dispose {
                        ctx.insert(field.as_str().into(), json!({"available": false, "statuses": {}}));
                    }
                }
                ContextField::InFlightContent => {
                    let value = in_flight()
                        .map(|(_, action)| in_flight_content(action.progress.as_ref()))
                        .unwrap_or(Value::Null);
                    ctx.insert(field.as_str().into(), value);
                }
                ContextField::ModelUsage => {
                    let branch = scope.branch_id.and_then(|id| scope.tree.branches.get(id))
                        .map(|r| &r.usage_totals).cloned().unwrap_or_default();
                    ctx.insert(field.as_str().into(), json!({"branch": branch, "tree": &scope.tree.tree_usage}));
                }
            }
        }
        ctx
    }
}

fn in_flight_content(progress: Option<&crate::control_plane::speculative_tree::InFlightProgress>) -> Value {
    let [thinking, text, toolcall] = [
        progress.and_then(|p| p.thinking.as_deref()),
        progress.and_then(|p| p.text.as_deref()),
        progress.and_then(|p| p.toolcall.as_deref()),
    ]
    .map(|content| content_with_truncated(&json!(content.unwrap_or(""))));
    let source_truncated = progress.is_some_and(|p| p.source_truncated);
    let preview_truncated = thinking.1 || text.1 || toolcall.1;
    json!({
        "thinking": thinking.0,
        "text": text.0,
        "toolcall": toolcall.0,
        "source_truncated": source_truncated,
        "preview_truncated": preview_truncated,
        "truncated": source_truncated || preview_truncated,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control_plane::{MAX_OUTPUT_PREVIEW_BYTES, speculative_tree::InFlightProgress};

    #[test]
    fn predict_reads_session_tools_and_rebalance_reads_authority_stream() {
        use crate::control_plane::{gateway::agent::protocol::AgentMessage, policy::PolicyEngine,
            speculative_tree::SessionReusableTool};
        let dir = tempfile::tempdir().unwrap();
        let yaml = dir.path().join("policy.yaml");
        std::fs::write(dir.path().join("decisions.py"), "def rebalance(): return []\ndef predict(): return []\n").unwrap();
        std::fs::write(&yaml, r#"version: 1
language: python
files: [decisions.py]
select: {max_active_candidates: 1}
rebalance:
  function: rebalance
  inputs: [context.in_flight_inference, context.in_flight_content]
rules:
  - name: test
    admit:
      include: [{kind: model_inference}]
    predict:
      function: predict
      inputs: [context.session_reusable_tools]
    extent: {max_steps: 1}
    effect: allow
    match: {exact: tool_calls}
    dispose: promote_or_discard
"#).unwrap();
        let policy = PolicyEngine::offline().compile(&yaml).unwrap();
        let mut tree = SpeculativeTree::new("agent".into());
        tree.create_authority("root", "").unwrap();
        tree.session_reusable_tools.push_back(SessionReusableTool {
            branch_id: "retired".into(), action_id: "read".into(), tool_name: "read".into(),
            started_at_ms: Some(17), arguments: json!({"path":"file"}), exit_code: None,
            is_error: false, output_text: "cached".into(), source_truncated: false,
            preview_truncated: false, truncated: false, action_reads: Value::Null,
            read_paths: Default::default(), read_dirs: Default::default(), reads_incomplete: false,
        });
        let run = tree.execution_id().to_owned();
        tree.handle_message(AgentMessage::ActionStarted {
            task_id: run.clone(), branch_id: "root".into(), action_id: "model".into(),
            action_kind: ActionKind::ModelInference, name: "model".into(), arguments: json!({}),
            parent_action_id: None, checkpoint: None, timestamp_ms: 20,
        }).unwrap();
        tree.handle_message(serde_json::from_value(json!({"message":"action_progress", "task_id":run,
            "branch_id":"root", "action_id":"model", "action_kind":"model_inference", "output_chars":7,
            "approx_tokens":2, "text":"partial", "timestamp_ms":30})).unwrap()).unwrap();
        let project = |decision, rule_name| ContextBuilder::build_at(&ContextScope {
            tree: &tree, policy: &policy, decision, rule_name, branch_id: Some("root"),
            chance_id: None, parent_branch_id: None, operation_id: None, request: None,
            runtime_capabilities: None, authority_outcome: None, candidate_id: None,
        }, 50);
        let rebalance = project(Decision::Rebalance, None);
        assert_eq!(rebalance["in_flight_inference"]["action_id"], "model");
        assert_eq!(rebalance["in_flight_inference"]["elapsed_ms"], 30);
        assert_eq!(rebalance["in_flight_content"]["text"], "partial");
        assert!(!rebalance.contains_key("session_reusable_tools"));
        let predict = project(Decision::Predict, Some("test"));
        assert_eq!(predict["session_reusable_tools"][0]["started_at_ms"], 17);
        assert_eq!(predict["session_reusable_tools"][0]["output_text"], "cached");
    }

    #[test]
    fn in_flight_content_keeps_source_and_preview_truncation_independent() {
        for source in [false, true] {
            for preview in [false, true] {
                let size = if preview { MAX_OUTPUT_PREVIEW_BYTES + 1 } else { 32 * 1024 };
                let progress = InFlightProgress { text: Some("x".repeat(size)), source_truncated: source, ..Default::default() };
                let row = in_flight_content(Some(&progress));
                assert_eq!(row["source_truncated"], source);
                assert_eq!(row["preview_truncated"], preview);
                assert_eq!(row["truncated"], source || preview);
                assert_eq!(row["text"].as_str().unwrap().len(), size.min(MAX_OUTPUT_PREVIEW_BYTES));
            }
        }
    }
}

fn action_io_json(
    scope: &ContextScope<'_>,
    branch: &crate::control_plane::speculative_tree::BranchRecord,
    writes: bool,
) -> Value {
    let mut view = if scope.policy.action_io_scope(scope.decision, scope.rule_name) != Some(ActionIoScope::SinceChance)
        || scope.candidate_id.is_some()
        || branch.role == BranchRole::Candidate
    {
        branch.progress.action_io_json(writes, None)
    } else {
        let cutoff = scope.chance_id
            .and_then(|id| scope.tree.chances.get(id))
            .and_then(|c| branch.action_facts.get(&c.operation_id).map(|f| f.timestamp_ms).or(c.speculation_started_at_ms));
        let action_ids: HashSet<&str> = cutoff
            .map(|t| branch.action_facts.values().filter(|f| f.timestamp_ms >= t).map(|f| f.action_id.as_str()).collect())
            .unwrap_or_default();
        branch.progress.action_io_json(writes, Some(&action_ids))
    };
    let globs = &scope.policy.ignore_globs;
    if !globs.is_empty() && matches!(scope.decision, Decision::AdmitCheck | Decision::Extent | Decision::Effect) {
        fn filter_mounts(mounts: &mut Value, globs: &[String]) {
            if let Some(mounts) = mounts.as_object_mut() {
                mounts.retain(|_, mount| {
                    let mut has_paths = false;
                    for field in ["paths", "dir_listings"] {
                        if let Some(paths) = mount.get_mut(field).and_then(Value::as_array_mut) {
                            paths.retain(|p| p.as_str().is_none_or(|p| !crate::control_plane::policy::path_matches_any_glob(p, globs)));
                            has_paths |= !paths.is_empty();
                        }
                    }
                    has_paths
                });
            }
        }
        if let Some(mounts) = view.get_mut("mounts") { filter_mounts(mounts, globs); }
        for action in view.get_mut("by_action").and_then(Value::as_array_mut).into_iter().flatten() {
            if let Some(mounts) = action.get_mut("mounts") { filter_mounts(mounts, globs); }
        }
    }
    view
}

pub(super) fn task_end(tree: &SpeculativeTree, policy: &CompiledPolicy, started: u64, prompt: String, outcome: &str, reason: Option<&str>) -> Value {
    let mut speculations = BTreeMap::new();
    let mut actions = Vec::new();
    if let Some(trace) = &tree.task_end_trace {
        actions.clone_from(&trace.actions);
        speculations.clone_from(&trace.chances);
        for (id, chance) in &tree.chances {
            if speculations.len() >= 512 { break; }
            speculations.insert(id.clone(), chance.task_end_summary());
        }
        for (id, row) in &mut speculations {
            let settlements = trace.settlements.get(id).map(Vec::as_slice).unwrap_or_default();
            row["disposition"] = settlements.iter().find(|entry| entry["disposition"] == "Promote")
                .or_else(|| settlements.iter().find(|entry| entry["disposition"] == "Salvage"))
                .or_else(|| settlements.last()).map(|entry| entry["disposition"].clone())
                .unwrap_or_else(|| row["stage"].clone());
            row["settlements"] = json!(settlements);
        }
    }
    actions.sort_by(|(a, left), (b, right)| (a, left["action_id"].as_str()).cmp(&(b, right["action_id"].as_str())));
    let (actions, actions_truncated) = task_end_rows(actions.into_iter().map(|(_, row)| row));
    let (speculations, speculations_truncated) = task_end_rows(speculations.into_values());
    let mut user_task = json!({});
    summarize_task_end_field(&mut user_task, "prompts", Some(&json!([prompt])));
    let mut task = json!({"task_id":tree.execution_id(),"outcome":outcome,"started_at_ms":started,"finished_at_ms":crate::control_plane::coordination::execution::now_ms(),"user_task":user_task});
    summarize_task_end_field(&mut task, "reason", reason.map(Value::from).as_ref());
    let mut meta = json!({"policy_name":policy.source().parent().and_then(|p|p.file_name()).and_then(|n|n.to_str()),"authority_actions_truncated":actions_truncated,"speculations_truncated":speculations_truncated});
    summarize_task_end_field(&mut meta, "workspace", Some(&json!(tree.workspace())));
    summarize_task_end_field(&mut meta, "runtime", tree.capability_view());
    json!({"task": task, "authority_actions": actions, "speculations": speculations, "meta": meta})
}

fn task_end_rows(rows: impl Iterator<Item = Value>) -> (Vec<Value>, bool) {
    // Reserve a share of the worker frame for each list and leave room for the
    // task, metadata, and worker envelope. Keep only complete rows.
    const MAX_BYTES: usize = crate::control_plane::policy::MAX_MESSAGE_BYTES * 7 / 16;
    let mut bytes = 2;
    let mut result = Vec::new();
    for row in rows {
        bytes += row.to_string().len() + usize::from(!result.is_empty());
        if bytes > MAX_BYTES { return (result, true) }
        result.push(row);
    }
    (result, false)
}

#[cfg(test)]
mod task_end_tests {
    use super::*;

    #[test]
    fn task_end_rows_leave_room_for_worker_envelope() {
        let row = json!({"result": "\0".repeat(4096)});
        let (rows, truncated) = task_end_rows((0..512).map(|_| row.clone()));
        assert!(truncated);
        assert!(!rows.is_empty());
        assert!(rows.iter().all(|entry| *entry == row));
        let frame = json!({"decision":"on_task_end","data":{"authority_actions":rows,"speculations":rows},"request_id":1});
        assert!(frame.to_string().len() < crate::control_plane::policy::MAX_MESSAGE_BYTES);
    }
}

pub(super) fn extract_user_task(tree: &SpeculativeTree, branch_id: Option<&str>) -> Value {
    const MAX_PROMPT_CHARS: usize = 6000;
    let prompts: Vec<String> = branch_id
        .into_iter()
        .flat_map(|id| tree.transcript_history(id))
        .filter(|entry| entry["role"] == "user")
        .map(|entry| {
            let content = &entry["content"];
            let raw = match content.as_array() {
                Some(parts) => parts
                    .iter()
                    .filter(|part| part["type"] == "text")
                    .filter_map(|part| part["text"].as_str())
                    .collect::<Vec<_>>()
                    .join("\n"),
                None => content.as_str().unwrap_or_default().to_owned(),
            };
            raw.chars().take(MAX_PROMPT_CHARS).collect()
        })
        .collect();
    json!({ "prompts": prompts })
}

pub(super) fn extract_branch(tree: &SpeculativeTree, branch_id: Option<&str>) -> Value {
    let Some(id) = branch_id else {
        return json!({});
    };
    let Some(branch) = tree.branches.get(id) else {
        return json!({ "branch_id": id });
    };
    let progress = &branch.progress;
    let counts: BTreeMap<_, _> = progress
        .tool_counts
        .iter()
        .map(|(name, (succeeded, failed))| (name, json!({"succeeded": succeeded, "failed": failed})))
        .collect();
    json!({
        "branch_id": id,
        "is_candidate": branch.role == BranchRole::Candidate,
        "assumption_depth": branch.assumption_set.len(),
        "steps_completed": progress.steps_completed,
        "tool_counts": counts,
        "policy_state": branch.policy_state,
        "recent_actions": progress.recent_actions,
    })
}

pub(super) fn extract_runtime(
    tree: &SpeculativeTree,
    capabilities: Option<&RuntimeCapabilities>,
) -> Value {
    let view = tree.capability_view();
    let tools = capabilities
        .map(|c| json!(c.tools))
        .or_else(|| view.and_then(|v| v.get("tools").cloned()))
        .unwrap_or_else(|| json!([]));
    let features = view
        .and_then(|v| v.get("features").cloned())
        .unwrap_or_else(|| json!([]));
    let models = view
        .and_then(|v| v.get("models").cloned())
        .unwrap_or_else(|| json!([]));
    let mut runtime = json!({
        "tools": tools,
        "features": features,
        "models": models,
    });
    if let Some(view) = view {
        runtime["capabilities"] = view.clone();
    }
    runtime
}

pub(crate) fn extract_authority_write_summary(
    tree: &SpeculativeTree,
    chance_id: Option<&str>,
    parent_branch_id: Option<&str>,
    candidate_id: Option<&str>,
) -> crate::control_plane::speculative_tree::conflict::AuthorityWriteSummary {
    use crate::control_plane::speculative_tree::conflict::AuthorityWriteSummary;

    let chance = chance_id.and_then(|id| tree.chances.get(id));
    let candidate = candidate_id.and_then(|id| tree.branches.get(id));
    let parent = candidate.and_then(|branch| tree.chance_parent(branch))
        .or(parent_branch_id).or_else(|| chance.map(|c| c.parent_branch_id.as_str()));
    let fork_operation_id = chance.map(|c| c.operation_id.as_str());
    let start_ms = candidate_id
        .and_then(|id| tree.branches.get(id))
        .and_then(|b| b.env_fork_started_at_ms)
        .or_else(|| chance.and_then(|c| c.speculation_started_at_ms));

    let mut summary = if let Some(parent_id) = parent
        && let Some(branch) = tree.branches.get(parent_id)
    {
        let suffix_action_ids: std::collections::HashSet<&str> = branch
            .action_facts
            .values()
            .filter(|fact| {
                matches!(
                    fact.action_kind,
                    ActionKind::ModelInference | ActionKind::ToolExecution
                ) && matches!(fact.status, ActionStatus::Succeeded | ActionStatus::Failed)
                    && start_ms.is_none_or(|start| fact.timestamp_ms >= start)
            })
            .map(|fact| fact.action_id.as_str())
            .collect();
        let deferred_post = chance_id.and_then(|cid| tree.deferred_fork_post_writes(cid, &[]));
        let replacement = deferred_post.as_ref().and_then(|(paths, complete)| {
            fork_operation_id.map(|id| (id, paths, !*complete))
        });
        branch
            .progress
            .action_writes_summary_for_actions(&suffix_action_ids, replacement)
            .unwrap_or_else(|| {
                let mut fallback = AuthorityWriteSummary {
                    available: tree
                        .metrics
                        .contains(&crate::control_plane::policy::PolicyMetric::ActionWrites)
                        || replacement.is_some(),
                    ..AuthorityWriteSummary::default()
                };
                if let Some((_, rep_paths, rep_truncated)) = replacement {
                    fallback.paths.extend(rep_paths.iter().cloned());
                    fallback.truncated |= rep_truncated;
                }
                fallback
            })
    } else {
        AuthorityWriteSummary::default()
    };

    if let Some(extra_writes) = candidate_id
        .and_then(|id| tree.branches.get(id))
        .map(|b| &b.unclosed_ancestor_writes)
        .filter(|u| u.has_paths_or_truncated())
    {
        summary.available = true;
        summary.truncated |= extra_writes.truncated;
        summary.paths.extend(extra_writes.published.iter().cloned());
        summary.paths.extend(extra_writes.ephemeral.iter().cloned());
    }

    summary
}

pub(crate) fn extract_authority_suffix(
    tree: &SpeculativeTree,
    chance_id: Option<&str>,
    parent_branch_id: Option<&str>,
    candidate_id: Option<&str>,
) -> Value {
    let chance = chance_id.and_then(|id| tree.chances.get(id));
    let candidate = candidate_id.and_then(|id| tree.branches.get(id));
    let parent = candidate.and_then(|branch| tree.chance_parent(branch))
        .or(parent_branch_id).or_else(|| chance.map(|c| c.parent_branch_id.as_str()));
    let fork_operation_id = chance.map(|c| c.operation_id.as_str());
    let start_ms = candidate_id
        .and_then(|id| tree.branches.get(id))
        .and_then(|b| b.env_fork_started_at_ms)
        .or_else(|| chance.and_then(|c| c.speculation_started_at_ms));

    let mut completed_actions = Vec::new();
    let mut active_actions = Vec::new();
    let mut truncated = false;
    let mut authority_action_writes = None;

    if let Some(parent_id) = parent
        && let Some(branch) = tree.branches.get(parent_id)
    {
        let mut suffix_action_ids = std::collections::HashSet::new();
        let mut facts: Vec<_> = branch
            .action_facts
            .values()
            .filter(|fact| {
                matches!(
                    fact.action_kind,
                    ActionKind::ModelInference | ActionKind::ToolExecution
                ) && matches!(fact.status, ActionStatus::Succeeded | ActionStatus::Failed)
                    && start_ms.is_none_or(|start| fact.timestamp_ms >= start)
            })
            .collect();
        facts.sort_by(|a, b| (a.timestamp_ms, &a.action_id).cmp(&(b.timestamp_ms, &b.action_id)));

        for fact in facts {
            let result = fact.result.as_ref().unwrap_or(&Value::Null);
            let (name, input, output, exit_code, output_text) = match fact.action_kind {
                ActionKind::ToolExecution => {
                    let tool_name = result["tool_name"]
                        .as_str()
                        .map(summary)
                        .unwrap_or("tool");
                    let input = result.get("arguments").cloned().unwrap_or_else(|| json!({}));
                    let (text, was_truncated) =
                        content_with_truncated(result.get("content").unwrap_or(&result["payload"]));
                    truncated |= was_truncated;
                    let code = crate::control_plane::action_exit_code(result);
                    let output = json!({
                        "content": text,
                        "is_error": result.get("is_error"),
                        "exit_code": code,
                    });
                    (tool_name.to_owned(), input, output, code, text)
                }
                ActionKind::ModelInference => {
                    let model = branch
                        .model_usage
                        .iter()
                        .find(|u| u.action_id.as_deref() == Some(fact.action_id.as_str()))
                        .map(|u| u.model.as_str());
                    let input = json!({ "model": model });
                    let (text, was_truncated) =
                        content_with_truncated(result.get("content").unwrap_or(&Value::Null));
                    truncated |= was_truncated;
                    let tool_calls = fact
                        .tool_calls
                        .clone()
                        .or_else(|| result.get("tool_calls").cloned())
                        .unwrap_or_else(|| json!([]));
                    let output = json!({
                        "content": text,
                        "tool_calls": tool_calls,
                    });
                    ("model_inference".to_owned(), input, output, None, text)
                }
                _ => continue,
            };
            suffix_action_ids.insert(fact.action_id.as_str());
            completed_actions.push(json!({
                "action_id": summary(&fact.action_id),
                "kind": fact.action_kind,
                "name": name,
                "status": fact.status,
                "exit_code": exit_code,
                "output_text": output_text,
                "input": input,
                "output": output,
            }));
        }
        let deferred_post = chance_id.and_then(|cid| tree.deferred_fork_post_writes(cid, &[]));
        authority_action_writes = branch.progress.action_writes_for_actions(
            &suffix_action_ids,
            deferred_post.as_ref().and_then(|(paths, complete)| {
                fork_operation_id.map(|id| (id, json!({"paths": paths, "truncated": !complete})))
            }),
            &tree.mount_resolver(),
        );

        let mut active: Vec<_> = branch
            .active_actions
            .iter()
            .filter(|(_, action)| {
                matches!(
                    action.action_kind,
                    ActionKind::ModelInference | ActionKind::ToolExecution
                )
            })
            .collect();
        active.sort_by(|(a_id, a), (b_id, b)| (a.started_at_ms, a_id).cmp(&(b.started_at_ms, b_id)));
        for (action_id, action) in active {
            active_actions.push(json!({
                "action_id": summary(action_id),
                "kind": action.action_kind,
                "name": action.name,
                "input": action.arguments.clone().unwrap_or_else(|| json!({})),
            }));
        }
    }

    let mut suffix = json!({
        "fork_operation_id": fork_operation_id,
        "completed_actions": completed_actions,
        "active_actions": active_actions,
        "truncated": truncated,
    });
    if let Some(extra_writes) = candidate_id
        .and_then(|id| tree.branches.get(id))
        .map(|b| &b.unclosed_ancestor_writes)
        .filter(|u| u.has_paths_or_truncated())
    {
        let mut writes_obj = authority_action_writes
            .unwrap_or_else(|| json!({"mounts": {}, "by_action": [], "truncated": false}));
        if extra_writes.truncated {
            writes_obj["truncated"] = json!(true);
        }
        let resolver = tree.mount_resolver();
        let mut mounts_map: std::collections::BTreeMap<String, (bool, std::collections::BTreeSet<String>)> =
            std::collections::BTreeMap::new();
        if let Some(existing) = writes_obj.get("mounts").and_then(Value::as_object) {
            for (target, bucket) in existing {
                let publish = bucket
                    .get("publish")
                    .and_then(Value::as_bool)
                    .unwrap_or_else(|| resolver.publish_for_mount(target));
                let set = bucket
                    .get("paths")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(|v| v.as_str().map(str::to_owned))
                    .collect();
                mounts_map.insert(target.clone(), (publish, set));
            }
        }
        for (paths, default_pub) in [
            (&extra_writes.published, true),
            (&extra_writes.ephemeral, false),
        ] {
            for path in paths {
                let (target, publish) = resolver.attribute_single(path, default_pub);
                mounts_map
                    .entry(target)
                    .or_insert_with(|| (publish, std::collections::BTreeSet::new()))
                    .1
                    .insert(path.clone());
            }
        }
        let rendered: serde_json::Map<String, Value> = mounts_map
            .into_iter()
            .filter(|(_, (_, set))| !set.is_empty())
            .map(|(target, (publish, set))| {
                (
                    target,
                    json!({
                        "publish": publish,
                        "paths": set.into_iter().collect::<Vec<_>>(),
                    }),
                )
            })
            .collect();
        writes_obj["mounts"] = Value::Object(rendered);
        authority_action_writes = Some(writes_obj);
    }
    if let Some(action_writes) = authority_action_writes {
        suffix["action_writes"] = action_writes;
    }
    suffix
}

pub(super) fn extract_candidate_results(
    tree: &SpeculativeTree,
    candidate_id: &str,
) -> Vec<Value> {
    let Some(branch) = tree.branches.get(candidate_id) else {
        return Vec::new();
    };
    let boundary = branch.yield_boundary_results.as_ref();
    candidate_results(tree, candidate_id)
        .into_iter()
        .filter(|entry| {
            boundary.is_none_or(|ids| {
                entry["action_id"]
                    .as_str()
                    .is_some_and(|id| ids.contains(id))
            })
        })
        .collect()
}

pub(super) fn extract_scheduling(tree: &SpeculativeTree) -> Value {
    let active = tree.active_candidates();
    let blocked = active
        .iter()
        .filter(|id| matches!(tree.branches[*id].status, BranchStatus::Blocked(_)))
        .count();
    let pending = tree
        .chances
        .values()
        .filter(|chance| {
            chance.stage == crate::control_plane::speculative_tree::ChanceStage::Pending
        })
        .count();
    let branches: Vec<_> = active
        .iter()
        .map(|id| candidate_summary(tree, &tree.branches[id]))
        .collect();
    let authority = tree.authority_branch_id.as_deref();
    let recent_actions =
        authority.map_or_else(Vec::new, |id| recent_completed_actions(tree, id, "", 30));
    json!({
        "active_candidate_count": active.len(),
        "blocked_candidate_count": blocked,
        "pending_chance_count": pending,
        "active_branches": branches,
        "waiting_chance": !tree.selectable_chances().is_empty(),
        "authority_recent_actions": recent_actions,
        "authority_active_tools": active_tools(tree, authority),
    })
}
