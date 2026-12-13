use std::collections::{BTreeMap, BTreeSet};
use std::io;

use serde::Deserialize;
use serde_json::Value;

use super::decision::Decision;
use super::validation::{invalid, require};
use crate::control_plane::gateway::agent::protocol::ActionEffectResolution;
use crate::protocol::contract::{EffectMode, ForkTrigger, PartSelection};

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
#[allow(dead_code)]
pub(super) enum AdmitOutput {
    Bool(bool),
    Structured(AdmitStructured),
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct AdmitStructured {
    pub admit: bool,
    #[serde(default)]
    pub recheck_after_ms: Option<u64>,
    #[serde(default)]
    pub split: Option<AdmitSplit>,
    #[serde(default)]
    pub fork_trigger: Option<ForkTrigger>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct AdmitSplit {
    pub segments: Vec<AdmitSplitSegment>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct AdmitSplitSegment {
    pub command: String,
    #[serde(default)]
    pub op: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum RebalanceOp {
    Pause,
    Resume,
    Preempt,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
#[allow(dead_code)]
pub(super) struct RebalanceActionOutput {
    pub branch_id: String,
    pub action: RebalanceOp,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum ExtentOutput {
    Continue,
    Stop,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub(super) enum PredictOutput {
    Batch(PredictBatchOutput),
    Abstain(PredictAbstainOutput),
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct PredictBatchOutput {
    pub generation: String,
    pub proposals: Vec<ProposalOutput>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
#[allow(dead_code)]
pub(super) struct PredictAbstainOutput {
    pub abstain: bool,
    #[serde(default)]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ProposalOutput {
    #[serde(default)]
    pub payload: Option<Value>,
    #[serde(default)]
    pub provenance: Option<ProvenanceOutput>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub thinking: Option<String>,
    #[serde(default)]
    pub candidate_guidance: Option<String>,
    #[serde(default)]
    pub base_chance_id: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
#[allow(dead_code)]
pub(super) struct ProvenanceOutput {
    #[serde(default)]
    pub source: Option<String>,
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub confidence: Option<f64>,
    #[serde(default)]
    pub extra: Option<serde_json::Map<String, Value>>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
#[allow(dead_code)]
pub(super) struct EffectOutput {
    pub mode: EffectMode,
    #[serde(default)]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum MatchVerdict {
    Compatible,
    Incompatible,
    Indeterminate,
    Error,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
#[allow(dead_code)]
pub(super) struct MatchOutput {
    pub verdict: MatchVerdict,
    #[serde(default)]
    pub reusable_tools: Vec<ToolReuseOutput>,
    #[serde(default)]
    pub salvageable_results: Vec<DeliveredResultOutput>,
    #[serde(default)]
    pub details: Option<serde_json::Map<String, Value>>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "intent", deny_unknown_fields)]
pub(super) enum DispositionOutput {
    Promote {
        #[serde(default)]
        notification: Option<String>,
    },
    Salvage {
        #[serde(default)]
        results: Vec<DeliveredResultOutput>,
        #[serde(default)]
        reuse_tool_result: Option<Vec<ToolReuseOutput>>,
        #[serde(default)]
        model_output: Option<ModelOutputValue>,
    },
    Yield {
        #[serde(default)]
        results: Vec<DeliveredResultOutput>,
        #[serde(default)]
        reuse_tool_result: Option<Vec<ToolReuseOutput>>,
    },
    Discard,
    Wait,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct DeliveredResultOutput {
    pub id: String,
    #[serde(default)]
    pub files: Vec<String>,
    pub notification: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ToolReuseOutput {
    pub source_action_id: String,
    pub target_action_id: String,
    #[serde(default)]
    pub arguments: Option<serde_json::Map<String, Value>>,
    #[serde(default)]
    pub output_position: Option<OutputPosition>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum OutputPosition {
    Before,
    After,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum ModelOutputValue {
    ToolCalls {
        tool_calls: Vec<PredictedToolCall>,
    },
    Text {
        text: String,
    },
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
#[allow(dead_code)]
pub(super) struct PredictedToolCall {
    pub name: String,
    pub arguments: serde_json::Map<String, Value>,
}

fn nonblank_str(value: &str) -> bool {
    !value.trim().is_empty()
}

pub(super) fn validate_proposal_value(value: &Value, nullable: bool) -> bool {
    if !nullable
        && let Some(obj) = value.as_object()
        && ["model", "thinking", "candidate_guidance", "base_chance_id", "provenance"]
            .iter()
            .any(|k| matches!(obj.get(*k), Some(Value::Null)))
    {
        return false;
    }
    let Ok(prop) = ProposalOutput::deserialize(value) else {
        return false;
    };
    validate_proposal_output(&prop)
}

pub(super) fn validate_candidate_fields_value(value: &Value, nullable: bool) -> bool {
    let Some(obj) = value.as_object() else {
        return false;
    };
    let check_field = |key: &str| match obj.get(key) {
        None => true,
        Some(Value::Null) => nullable,
        Some(Value::String(s)) => nonblank_str(s),
        _ => false,
    };
    check_field("model") && check_field("thinking") && check_field("candidate_guidance")
}

fn validate_proposal_output(prop: &ProposalOutput) -> bool {
    let has_payload = match &prop.payload {
        Some(Value::Null) => return false,
        Some(_) => true,
        None => false,
    };
    if !has_payload
        && prop.model.is_none()
        && prop.thinking.is_none()
        && prop.candidate_guidance.is_none()
    {
        return false;
    }
    if prop.base_chance_id.as_deref().is_some_and(|s| !nonblank_str(s)) {
        return false;
    }
    if let Some(prov) = &prop.provenance {
        if prov.source.as_deref().is_some_and(|s| !nonblank_str(s))
            || prov.label.as_deref().is_some_and(|s| !nonblank_str(s))
            || prov.confidence.is_some_and(|c| !(0.0..=1.0).contains(&c))
        {
            return false;
        }
    }
    let valid_text = |opt: &Option<String>| opt.as_deref().is_none_or(nonblank_str);
    valid_text(&prop.model) && valid_text(&prop.thinking) && valid_text(&prop.candidate_guidance)
}

pub(crate) fn validate_decision_result(
    decision: Decision,
    data: &Value,
    result: &Value,
) -> io::Result<()> {
    let invalid_err = || invalid(format!("invalid or currently unsupported {} result", decision.as_str()));
    match decision {
        Decision::OnTaskEnd => {
            require(result.is_null() || result.is_object(), "invalid or currently unsupported on_task_end result")?;
        }
        Decision::AdmitCheck => {
            let parsed: AdmitOutput = serde_json::from_value(result.clone()).map_err(|_| invalid_err())?;
            if let AdmitOutput::Structured(s) = parsed {
                if s.recheck_after_ms.is_some() {
                    require(!s.admit && s.split.is_none() && s.fork_trigger.is_none(), "invalid or currently unsupported admit.check result")?;
                }
                if let Some(trigger) = &s.fork_trigger {
                    require(
                        s.admit && s.split.is_none() && trigger.is_valid(),
                        "invalid or currently unsupported admit.check result",
                    )?;
                }
                if let Some(split) = s.split {
                    require(!s.admit && split.segments.len() >= 2, "invalid or currently unsupported admit.check result")?;
                    for (idx, seg) in split.segments.iter().enumerate() {
                        require(nonblank_str(&seg.command), "invalid or currently unsupported admit.check result")?;
                        if idx == 0 {
                            require(seg.op.is_none(), "invalid or currently unsupported admit.check result")?;
                        } else {
                            require(
                                seg.op.as_deref().is_some_and(|op| matches!(op, "&&" | "||" | ";" | "\n")),
                                "invalid or currently unsupported admit.check result",
                            )?;
                        }
                    }
                }
            }
        }
        Decision::Launch => {
            let _: bool = serde_json::from_value(result.clone()).map_err(|_| invalid_err())?;
        }
        Decision::Extent => {
            let _: ExtentOutput = serde_json::from_value(result.clone()).map_err(|_| invalid_err())?;
        }
        Decision::Select => {
            let candidates = super::validation::ids(&data["pending_chances"], "chance_id")?;
            let selected: Vec<String> = serde_json::from_value(result.clone()).map_err(|_| invalid_err())?;
            let mut seen = BTreeSet::new();
            for id in &selected {
                require(candidates.contains(id) && seen.insert(id.as_str()), "invalid or currently unsupported select result")?;
            }
        }
        Decision::Rebalance => {
            let mut candidates = super::validation::ids(&data["active"], "branch_id")?;
            candidates.extend(super::validation::ids(&data["paused"], "branch_id")?);
            let actions: Vec<RebalanceActionOutput> =
                serde_json::from_value(result.clone()).map_err(|_| invalid_err())?;
            let mut seen = BTreeSet::new();
            for action in &actions {
                require(
                    candidates.contains(&action.branch_id) && seen.insert(action.branch_id.as_str()),
                    "invalid or currently unsupported rebalance result",
                )?;
            }
        }
        Decision::Predict => {
            let parsed: PredictOutput = serde_json::from_value(result.clone()).map_err(|_| invalid_err())?;
            match parsed {
                PredictOutput::Batch(batch) => {
                    require(
                        batch.generation == "batch"
                            && !batch.proposals.is_empty()
                            && batch.proposals.iter().all(|p| validate_proposal_output(p)),
                        "invalid or currently unsupported predict result",
                    )?;
                }
                PredictOutput::Abstain(abstain) => {
                    require(abstain.abstain, "invalid or currently unsupported predict result")?;
                }
            }
        }
        Decision::Effect => {
            if data["effect"]["kind"] == "action_effect_held" {
                let _: ActionEffectResolution = serde_json::from_value(result.clone())
                    .map_err(|_| invalid("invalid action effect resolution"))?;
            } else {
                let _: EffectOutput = serde_json::from_value(result.clone()).map_err(|_| invalid_err())?;
            }
        }
        Decision::Match => {
            let facts_valid = data["context"].as_object().is_some_and(|context| {
                ["operation_id", "authority", "candidate"]
                    .iter()
                    .all(|key| context.get(*key).is_some())
            });
            require(facts_valid, "invalid or currently unsupported match result")?;
            let parsed: MatchOutput =
                serde_json::from_value(result.clone()).map_err(|_| invalid_err())?;
            require(
                validate_match_assets(&parsed),
                "invalid or currently unsupported match result",
            )?;
        }
        Decision::Dispose => {
            validate_cohort_dispose(data, result).map_err(|_| invalid_err())?;
        }
    }
    Ok(())
}

fn validate_tool_reuses(mappings: &[ToolReuseOutput]) -> bool {
    let mut targets = BTreeSet::new();
    for mapping in mappings {
        if !nonblank_str(&mapping.source_action_id)
            || !nonblank_str(&mapping.target_action_id)
            || !targets.insert(mapping.target_action_id.as_str())
        {
            return false;
        }
        match (&mapping.arguments, mapping.output_position) {
            (None, None) | (Some(_), Some(_)) => {}
            _ => return false,
        }
    }
    true
}

fn validate_delivered_results(results: &[DeliveredResultOutput]) -> bool {
    let selections: Vec<crate::protocol::contract::PartResult> = results
        .iter()
        .map(|r| crate::protocol::contract::PartResult {
            id: r.id.clone(),
            files: r.files.clone(),
        })
        .collect();
    PartSelection::valid_results(&selections)
        && results.iter().all(|r| nonblank_str(&r.notification))
}

fn validate_match_assets(parsed: &MatchOutput) -> bool {
    (parsed.reusable_tools.is_empty() || validate_tool_reuses(&parsed.reusable_tools))
        && (parsed.salvageable_results.is_empty()
            || validate_delivered_results(&parsed.salvageable_results))
}

fn validate_partial_fields(
    is_salvage: bool,
    results: &[DeliveredResultOutput],
    reuse: Option<&[ToolReuseOutput]>,
    model_output: Option<&ModelOutputValue>,
) -> bool {
    if let Some(mappings) = reuse {
        if mappings.is_empty() || !validate_tool_reuses(mappings) {
            return false;
        }
    }
    if let Some(mo) = model_output {
        if !is_salvage || reuse.is_some() {
            return false;
        }
        match mo {
            ModelOutputValue::ToolCalls { tool_calls } => {
                if tool_calls.is_empty() || !tool_calls.iter().all(|c| nonblank_str(&c.name)) {
                    return false;
                }
            }
            ModelOutputValue::Text { text } => {
                if !nonblank_str(text) {
                    return false;
                }
            }
        }
    }
    let has_handoff = reuse.is_some() || model_output.is_some();
    if results.is_empty() {
        return !is_salvage || has_handoff;
    }
    validate_delivered_results(results)
}

fn validate_cohort_dispose(data: &Value, result: &Value) -> Result<(), ()> {
    let candidates = data["candidates"].as_array().ok_or(())?;
    let dispositions: BTreeMap<String, DispositionOutput> =
        serde_json::from_value(result.clone()).map_err(|_| ())?;
    if dispositions.len() != candidates.len() {
        return Err(());
    }

    let mut has_promote = false;
    let mut writer_branch: Option<&str> = None;
    let mut has_model_output = false;
    let mut reuse_targets: BTreeSet<&str> = BTreeSet::new();
    let mut delivered_files: BTreeSet<&str> = BTreeSet::new();

    for entry in candidates {
        let branch_id = entry["branch_id"].as_str().ok_or(())?;
        let resolution = entry["resolution"].as_str().ok_or(())?;
        let disp = dispositions.get(branch_id).ok_or(())?;
        match disp {
            DispositionOutput::Promote { notification } => {
                if has_promote || resolution != "accepted" {
                    return Err(());
                }
                if writer_branch.is_some_and(|w| w != branch_id) {
                    return Err(());
                }
                if notification.as_deref().is_some_and(|s| !nonblank_str(s)) {
                    return Err(());
                }
                has_promote = true;
                writer_branch = Some(branch_id);
            }
            DispositionOutput::Salvage {
                results,
                reuse_tool_result,
                model_output,
            } => {
                if !validate_partial_fields(
                    true,
                    results,
                    reuse_tool_result.as_deref(),
                    model_output.as_ref(),
                ) {
                    return Err(());
                }
                if let Some(mappings) = reuse_tool_result {
                    for mapping in mappings {
                        if !reuse_targets.insert(mapping.target_action_id.as_str()) {
                            return Err(());
                        }
                    }
                }
                for r in results {
                    if !r.files.is_empty() {
                        if writer_branch.is_some_and(|w| w != branch_id) {
                            return Err(());
                        }
                        writer_branch = Some(branch_id);
                    }
                    for f in &r.files {
                        if !delivered_files.insert(f.as_str()) {
                            return Err(());
                        }
                    }
                }
                if model_output.is_some() {
                    if has_model_output {
                        return Err(());
                    }
                    has_model_output = true;
                }
            }
            DispositionOutput::Yield {
                results,
                reuse_tool_result,
            } => {
                if !validate_partial_fields(false, results, reuse_tool_result.as_deref(), None) {
                    return Err(());
                }
                if let Some(mappings) = reuse_tool_result {
                    for mapping in mappings {
                        if !reuse_targets.insert(mapping.target_action_id.as_str()) {
                            return Err(());
                        }
                    }
                }
                for r in results {
                    if !r.files.is_empty() {
                        if writer_branch.is_some_and(|w| w != branch_id) {
                            return Err(());
                        }
                        writer_branch = Some(branch_id);
                    }
                    for f in &r.files {
                        if !delivered_files.insert(f.as_str()) {
                            return Err(());
                        }
                    }
                }
            }
            DispositionOutput::Discard => {}
            DispositionOutput::Wait => {
                if !matches!(resolution, "accepted" | "indeterminate" | "error" | "extent_reached") {
                    return Err(());
                }
            }
        }
    }

    if has_promote {
        for disp in dispositions.values() {
            match disp {
                DispositionOutput::Promote { .. } | DispositionOutput::Discard => {}
                DispositionOutput::Salvage {
                    results,
                    reuse_tool_result: None,
                    model_output: None,
                } if results.iter().all(|r| r.files.is_empty()) => {}
                _ => return Err(()),
            }
        }
    }

    if let Some(post_writes) = data.get("deferred_fork_post_writes").and_then(Value::as_object) {
        let complete = post_writes.get("complete").and_then(Value::as_bool).unwrap_or(false);
        let empty = post_writes.get("empty").and_then(Value::as_bool).unwrap_or(false);
        let can_promote_or_yield = complete && empty;
        for entry in candidates {
            let branch_id = entry["branch_id"].as_str().ok_or(())?;
            let disp = dispositions.get(branch_id).ok_or(())?;
            let unsalvageable: BTreeSet<&str> = entry
                .get("deferred_unsalvageable_actions")
                .and_then(Value::as_array)
                .map(|arr| arr.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            let model_output_safe = entry
                .get("deferred_model_output_safe")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            match disp {
                DispositionOutput::Promote { .. } | DispositionOutput::Yield { .. } => {
                    if !can_promote_or_yield {
                        return Err(());
                    }
                }
                DispositionOutput::Salvage {
                    results,
                    reuse_tool_result,
                    model_output,
                } => {
                    if !complete {
                        return Err(());
                    }
                    if model_output.is_some() && !model_output_safe {
                        return Err(());
                    }
                    for r in results {
                        if !r.files.is_empty() || unsalvageable.contains(r.id.as_str()) {
                            return Err(());
                        }
                    }
                    if let Some(mappings) = reuse_tool_result {
                        for m in mappings {
                            if unsalvageable.contains(m.source_action_id.as_str()) {
                                return Err(());
                            }
                        }
                    }
                }
                DispositionOutput::Discard | DispositionOutput::Wait => {}
            }
        }
    }

    if let Some(winner) = writer_branch {
        for entry in candidates {
            let branch_id = entry["branch_id"].as_str().ok_or(())?;
            if branch_id == winner {
                continue;
            }
            let Some(conflicts) = entry.get("action_writer_conflicts").and_then(Value::as_object)
            else {
                continue;
            };
            let conflicts_with_winner = |action_id: &str| {
                conflicts
                    .get(action_id)
                    .and_then(Value::as_array)
                    .is_some_and(|writers| writers.iter().any(|w| w.as_str() == Some(winner)))
            };
            match dispositions.get(branch_id).ok_or(())? {
                DispositionOutput::Salvage {
                    results,
                    reuse_tool_result,
                    ..
                }
                | DispositionOutput::Yield {
                    results,
                    reuse_tool_result,
                } => {
                    if results.iter().any(|r| conflicts_with_winner(&r.id)) {
                        return Err(());
                    }
                    if reuse_tool_result
                        .as_deref()
                        .is_some_and(|ms| ms.iter().any(|m| conflicts_with_winner(&m.source_action_id)))
                    {
                        return Err(());
                    }
                }
                _ => {}
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{BTreeMap, BTreeSet};
    use std::process::Command;

    fn expected_rust_enums() -> BTreeMap<&'static str, Vec<(&'static str, &'static str)>> {
        use crate::control_plane::gateway::agent::protocol::{ActionStatus, BlockedReason};
        use crate::control_plane::speculative_tree::BranchStatus;

        let action_status = |s: ActionStatus| match s {
            ActionStatus::Succeeded => ("SUCCEEDED", "succeeded"),
            ActionStatus::Failed => ("FAILED", "failed"),
            ActionStatus::Cancelled => ("CANCELLED", "cancelled"),
            ActionStatus::TimedOut => ("TIMED_OUT", "timed_out"),
        };
        let branch_status = |s: BranchStatus| match s {
            BranchStatus::Running => ("RUNNING", "running"),
            BranchStatus::Blocked(_) => ("BLOCKED", "blocked"),
            BranchStatus::Finished => ("FINISHED", "finished"),
            BranchStatus::Promoting => ("PROMOTING", "promoting"),
            BranchStatus::Promoted => ("PROMOTED", "promoted"),
            BranchStatus::Discarded => ("DISCARDED", "discarded"),
        };
        let blocked_reason = |r: BlockedReason| match r {
            BlockedReason::ExtentReached => ("EXTENT_REACHED", "extent_reached"),
            BlockedReason::Rebalanced => ("REBALANCED", "rebalanced"),
            BlockedReason::EffectGate => ("EFFECT_GATE", "effect_gate"),
            BlockedReason::EffectWriteHeld => ("EFFECT_WRITE_HELD", "effect_write_held"),
        };
        let extent = |e: ExtentOutput| match e {
            ExtentOutput::Continue => ("CONTINUE", "continue"),
            ExtentOutput::Stop => ("STOP", "stop"),
        };
        let effect = |m: EffectMode| match m {
            EffectMode::Allow => ("ALLOW", "allow"),
            EffectMode::Simulate => ("SIMULATE", "simulate"),
            EffectMode::Block => ("BLOCK", "block"),
            EffectMode::Deny => ("DENY", "deny"),
        };
        let verdict = |v: MatchVerdict| match v {
            MatchVerdict::Compatible => ("COMPATIBLE", "compatible"),
            MatchVerdict::Incompatible => ("INCOMPATIBLE", "incompatible"),
            MatchVerdict::Indeterminate => ("INDETERMINATE", "indeterminate"),
            MatchVerdict::Error => ("ERROR", "error"),
        };
        let rebalance = |op: RebalanceOp| match op {
            RebalanceOp::Pause => ("PAUSE", "pause"),
            RebalanceOp::Resume => ("RESUME", "resume"),
            RebalanceOp::Preempt => ("PREEMPT", "preempt"),
        };

        BTreeMap::from([
            ("ActionStatus", vec![
                action_status(ActionStatus::Succeeded),
                action_status(ActionStatus::Failed),
                action_status(ActionStatus::Cancelled),
                action_status(ActionStatus::TimedOut),
            ]),
            ("Phase", vec![
                ("MODEL_INFERENCE", "model_inference"),
                ("TOOL_EXECUTION", "tool_execution"),
                ("NLE_ACTION", "nle_action"),
            ]),
            ("BranchStatusKind", vec![
                branch_status(BranchStatus::Running),
                branch_status(BranchStatus::Blocked(BlockedReason::ExtentReached)),
                branch_status(BranchStatus::Finished),
                branch_status(BranchStatus::Promoting),
                branch_status(BranchStatus::Promoted),
                branch_status(BranchStatus::Discarded),
            ]),
            ("BlockedReason", vec![
                blocked_reason(BlockedReason::ExtentReached),
                blocked_reason(BlockedReason::Rebalanced),
                blocked_reason(BlockedReason::EffectGate),
                blocked_reason(BlockedReason::EffectWriteHeld),
            ]),
            ("Extent", vec![
                extent(ExtentOutput::Continue),
                extent(ExtentOutput::Stop),
            ]),
            ("EffectMode", vec![
                effect(EffectMode::Allow),
                effect(EffectMode::Deny),
                effect(EffectMode::Block),
                effect(EffectMode::Simulate),
            ]),
            ("MatchVerdict", vec![
                verdict(MatchVerdict::Compatible),
                verdict(MatchVerdict::Incompatible),
                verdict(MatchVerdict::Indeterminate),
                verdict(MatchVerdict::Error),
            ]),
            ("RebalanceOp", vec![
                rebalance(RebalanceOp::Pause),
                rebalance(RebalanceOp::Resume),
                rebalance(RebalanceOp::Preempt),
            ]),
        ])
    }

    #[test]
    fn python_schema_matches_rust_contract() {
        let script = r#"
import json
import ascout_policy as ap
from ascout_policy import schema

enum_names = [
    'ActionStatus', 'Phase', 'BranchStatusKind', 'BlockedReason',
    'Extent', 'EffectMode', 'MatchVerdict', 'RebalanceOp',
]
enums = {
    name: [[m.name, m.value] for m in getattr(schema, name)]
    for name in enum_names
}
allowed_params = {
    k: sorted(v) for k, v in schema._DECISION_ALLOWED_PARAMS.items()
}
fixtures = [
    ('admit.check', {}, schema._serialize_value(True)),
    ('admit.check', {}, schema._serialize_value(ap.Admit.recheck(50))),
    ('admit.check', {}, schema._serialize_value(ap.Admit.split_command((ap.SplitSegment('a'), ap.SplitSegment('b', op='&&'))))),
    ('admit.check', {}, schema._serialize_value(ap.Admit.deferred(ap.ForkTrigger(patterns=(ap.ArgvPattern(program_basename='pytest'),))))),
    ('select', {'pending_chances': [{'chance_id': 'c1'}]}, schema._serialize_value(['c1'])),
    ('rebalance', {'active': [{'branch_id': 'b1'}], 'paused': [{'branch_id': 'b2'}]},
     schema._serialize_value([ap.RebalanceAction(branch_id='b1', action=ap.RebalanceOp.PAUSE), ap.RebalanceAction(branch_id='b2', action=ap.RebalanceOp.RESUME)])),
    ('extent', {}, schema._serialize_value(ap.Extent.CONTINUE)),
    ('extent', {}, schema._serialize_value(ap.Extent.STOP)),
    ('predict', {}, schema._serialize_value(ap.PredictBatch(proposals=(ap.Proposal(payload={'ok': True}),)))),
    ('predict', {}, schema._serialize_value(ap.Abstain(reason='skip'))),
    ('launch', {}, schema._serialize_value(True)),
    ('effect', {}, schema._serialize_value(ap.Effect.allow())),
    ('effect', {}, schema._serialize_value(ap.Effect.block('hold'))),
    ('match', {'context': {'operation_id': 'op1', 'authority': {}, 'candidate': {}}}, schema._serialize_value(ap.Match.compatible())),
    ('match', {'context': {'operation_id': 'op1', 'authority': {}, 'candidate': {}}}, schema._serialize_value(ap.Match.incompatible(salvageable_results=(ap.DeliveredResult(id='a1', notification='obs', files=()),), reusable_tools=(ap.ToolReuse(source_action_id='s1', target_action_id='t1'),)))),
    ('match', {'context': {'operation_id': 'op1', 'authority': {}, 'candidate': {}}}, schema._serialize_value(ap.Match.indeterminate())),
    ('dispose', {'candidates': [{'branch_id': 'b1', 'resolution': 'accepted'}, {'branch_id': 'b2', 'resolution': 'rejected'}]},
     schema._serialize_value({'b1': ap.Promote(), 'b2': ap.Discard()})),
    ('dispose', {'candidates': [{'branch_id': 'b1', 'resolution': 'rejected'}]},
     schema._serialize_value({'b1': ap.Salvage(results=(ap.DeliveredResult(id='a1', notification='hi', files=()),))})),
    ('on_task_end', {}, schema._serialize_value(None)),
]
assert 'files' not in ap.DeliveredResult(id='a1', notification='hi').to_dict()
assert ap.DeliveredResult(id='a1', notification='hi', files=()).to_dict()['files'] == []
print(json.dumps({'enums': enums, 'allowed_params': allowed_params, 'fixtures': fixtures}))
"#;
        let policy_lib = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("policy_lib");
        let output = Command::new("python3")
            .args(["-c", script])
            .env("PYTHONPATH", &policy_lib)
            .output()
            .expect("run python3 for contract verification");
        assert!(
            output.status.success(),
            "python3 contract check failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let payload: Value = serde_json::from_slice(&output.stdout).expect("valid JSON from python3");

        // 1. Verify enums match Rust definitions exhaustively.
        let py_enums: BTreeMap<String, Vec<(String, String)>> =
            serde_json::from_value(payload["enums"].clone()).expect("enums map");
        for (name, expected) in expected_rust_enums() {
            let expected_owned: Vec<(String, String)> =
                expected.into_iter().map(|(m, v)| (m.to_owned(), v.to_owned())).collect();
            assert_eq!(
                py_enums.get(name),
                Some(&expected_owned),
                "Python enum {name} drifted from Rust contract"
            );
        }

        // 2. Verify _DECISION_ALLOWED_PARAMS matches Decision::allowed_param_names().
        let py_params: BTreeMap<String, BTreeSet<String>> =
            serde_json::from_value(payload["allowed_params"].clone()).expect("allowed_params map");
        assert_eq!(py_params.len(), Decision::ALL.len());
        for decision in Decision::ALL {
            let expected: BTreeSet<String> =
                decision.allowed_param_names().into_iter().map(str::to_owned).collect();
            assert_eq!(
                py_params.get(decision.as_str()),
                Some(&expected),
                "Python _DECISION_ALLOWED_PARAMS[{}] drifted from Rust decision.rs",
                decision.as_str()
            );
        }

        // 3. Verify serialized Python output fixtures pass Rust serde validation.
        let fixtures = payload["fixtures"].as_array().expect("fixtures array");
        for item in fixtures {
            let decision_str = item[0].as_str().expect("decision name");
            let decision: Decision = serde_json::from_value(Value::String(decision_str.to_owned()))
                .expect("valid decision");
            validate_decision_result(decision, &item[1], &item[2])
                .unwrap_or_else(|e| panic!("fixture for {decision_str} failed Rust validation: {e}"));
        }
    }

    #[test]
    fn validate_cohort_dispose_rejects_yield_salvage_file_conflict() {
        let data = serde_json::json!({
            "candidates": [
                {"branch_id": "b1", "resolution": "rejected"},
                {"branch_id": "b2", "resolution": "rejected"}
            ]
        });
        let conflicting = serde_json::json!({
            "b1": {
                "intent": "Yield",
                "results": [{"id": "a1", "files": ["/shared.txt"], "notification": "from yield"}]
            },
            "b2": {
                "intent": "Salvage",
                "results": [{"id": "a2", "files": ["/shared.txt"], "notification": "from salvage"}]
            }
        });
        assert!(validate_cohort_dispose(&data, &conflicting).is_err());

        let two_writers = serde_json::json!({
            "b1": {
                "intent": "Yield",
                "results": [{"id": "a1", "files": ["/a.txt"], "notification": "from yield"}]
            },
            "b2": {
                "intent": "Salvage",
                "results": [{"id": "a2", "files": ["/b.txt"], "notification": "from salvage"}]
            }
        });
        assert!(validate_cohort_dispose(&data, &two_writers).is_err());

        let single_writer_with_readonly = serde_json::json!({
            "b1": {
                "intent": "Yield",
                "results": [{"id": "a1", "files": ["/a.txt"], "notification": "from yield"}]
            },
            "b2": {
                "intent": "Salvage",
                "results": [{"id": "a2", "files": [], "notification": "readonly obs"}]
            }
        });
        assert!(validate_cohort_dispose(&data, &single_writer_with_readonly).is_ok());
    }

    #[test]
    fn validate_proposal_value_enforces_nullable() {
        let with_null = serde_json::json!({"model": null, "payload": "ok"});
        assert!(!validate_proposal_value(&with_null, false));
        assert!(validate_proposal_value(&with_null, true));
    }

    #[test]
    fn occ_invariants_enforced_in_dispose() {
        use serde_json::json;

        // Single-Writer: two Salvage branches delivering files must be rejected even if files are disjoint.
        let data = json!({
            "candidates": [
                {"branch_id": "b1", "resolution": "rejected"},
                {"branch_id": "b2", "resolution": "rejected"},
            ]
        });
        let two_writers = json!({
            "b1": {"intent": "Salvage", "results": [{"id": "a1", "files": ["a.py"], "notification": "n1"}]},
            "b2": {"intent": "Salvage", "results": [{"id": "a2", "files": ["b.py"], "notification": "n2"}]},
        });
        assert!(validate_cohort_dispose(&data, &two_writers).is_err());

        // Cross-branch read-write conflict: sibling Salvage conflicting with Promote writer is rejected,
        // while non-conflicting sibling Salvage is accepted.
        let conflict_data = json!({
            "candidates": [
                {"branch_id": "w", "resolution": "accepted", "action_writer_conflicts": {}},
                {"branch_id": "s", "resolution": "rejected", "action_writer_conflicts": {"r_stale": ["w"]}},
            ]
        });
        let stale_salvage = json!({
            "w": {"intent": "Promote"},
            "s": {"intent": "Salvage", "results": [{"id": "r_stale", "files": [], "notification": "stale"}]},
        });
        assert!(validate_cohort_dispose(&conflict_data, &stale_salvage).is_err());

        let fresh_salvage = json!({
            "w": {"intent": "Promote"},
            "s": {"intent": "Salvage", "results": [{"id": "r_fresh", "files": [], "notification": "fresh"}]},
        });
        assert!(validate_cohort_dispose(&conflict_data, &fresh_salvage).is_ok());
    }
}
