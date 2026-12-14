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
    pub fork_trigger: Option<ForkTrigger>,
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

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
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

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct DeliveredResultOutput {
    pub id: String,
    #[serde(default)]
    pub files: Option<Vec<String>>,
    pub notification: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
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

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum ModelOutputValue {
    ToolCalls {
        tool_calls: Vec<PredictedToolCall>,
    },
    Text {
        text: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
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
                    require(!s.admit && s.fork_trigger.is_none(), "invalid or currently unsupported admit.check result")?;
                }
                if let Some(trigger) = &s.fork_trigger {
                    require(
                        s.admit && trigger.is_valid(),
                        "invalid or currently unsupported admit.check result",
                    )?;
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
            files: r.files.clone().unwrap_or_default(),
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

fn files_within_ceiling(
    disp_files: &Option<Vec<String>>,
    ceiling_files: &Option<Vec<String>>,
) -> bool {
    match ceiling_files {
        None => true,
        Some(ceiling) => disp_files
            .as_ref()
            .is_some_and(|df| df.iter().all(|f| ceiling.contains(f))),
    }
}

fn results_within_ceiling(
    sub: &[DeliveredResultOutput],
    sup: &[DeliveredResultOutput],
) -> bool {
    sub.iter().all(|r| {
        sup.iter()
            .find(|sr| sr.id == r.id)
            .is_some_and(|sr| files_within_ceiling(&r.files, &sr.files))
    })
}

fn reuses_within_ceiling(
    sub: Option<&[ToolReuseOutput]>,
    sup: &[ToolReuseOutput],
) -> bool {
    sub.is_none_or(|mappings| {
        mappings.iter().all(|m| {
            sup.iter().any(|sm| {
                sm.source_action_id == m.source_action_id
                    && sm.target_action_id == m.target_action_id
            })
        })
    })
}

fn validate_monotonic_downgrade(local: &DispositionOutput, global: &DispositionOutput) -> bool {
    match (local, global) {
        (_, DispositionOutput::Discard) => true,
        (DispositionOutput::Wait, DispositionOutput::Wait) => true,
        (DispositionOutput::Promote { .. }, DispositionOutput::Promote { .. } | DispositionOutput::Salvage { .. }) => true,
        (
            DispositionOutput::Yield { results: lr, reuse_tool_result: lreuse },
            DispositionOutput::Yield { results: gr, reuse_tool_result: greuse }
            | DispositionOutput::Salvage { results: gr, reuse_tool_result: greuse, model_output: None },
        ) => results_within_ceiling(gr, lr) && reuses_within_ceiling(greuse.as_deref(), lreuse.as_deref().unwrap_or(&[])),
        (
            DispositionOutput::Salvage { results: lr, reuse_tool_result: lreuse, model_output: lmo },
            DispositionOutput::Salvage { results: gr, reuse_tool_result: greuse, model_output: gmo },
        ) => {
            results_within_ceiling(gr, lr)
                && reuses_within_ceiling(greuse.as_deref(), lreuse.as_deref().unwrap_or(&[]))
                && (gmo.is_none() || gmo == lmo)
        }
        _ => false,
    }
}

fn validate_entry_against_match_and_lifecycle(
    entry: &Value,
    top_deferred: Option<&serde_json::Map<String, Value>>,
    disp: &DispositionOutput,
) -> Result<(), ()> {
    let match_out: MatchOutput = serde_json::from_value(entry.get("match").ok_or(())?.clone()).map_err(|_| ())?;
    if !validate_match_assets(&match_out) {
        return Err(());
    }
    let is_finished = entry.get("is_finished").and_then(Value::as_bool).ok_or(())?;
    let yielded = entry.get("yielded").and_then(Value::as_bool).ok_or(())?;
    let facts = &entry["candidate"];
    let full_eligible = facts.get("full_acceptance_eligible").and_then(Value::as_bool).unwrap_or(false);
    let model_eligible = facts.get("model_output_eligible").and_then(Value::as_bool).unwrap_or(false);
    let yield_eligible = facts.get("yield_eligible").and_then(Value::as_bool).unwrap_or(!is_finished);
    let post_writes = entry.get("deferred_fork_post_writes").and_then(Value::as_object).or(top_deferred);
    let pw_flags = post_writes.map(|pw| (
        pw.get("complete").and_then(Value::as_bool).unwrap_or(false),
        pw.get("empty").and_then(Value::as_bool).unwrap_or(false),
    ));

    match disp {
        DispositionOutput::Discard => {}
        DispositionOutput::Wait if !is_finished => {}
        DispositionOutput::Wait => return Err(()),
        DispositionOutput::Promote { notification } => {
            if notification.as_deref().is_some_and(|s| !nonblank_str(s))
                || match_out.verdict != MatchVerdict::Compatible
                || yielded
                || !full_eligible
                || pw_flags.is_some_and(|(complete, empty)| !(complete && empty))
            {
                return Err(());
            }
        }
        DispositionOutput::Salvage { results, reuse_tool_result, model_output } => {
            validate_partial_against_ceiling(true, results, reuse_tool_result.as_deref(), model_output.as_ref(), model_eligible, &match_out, entry, pw_flags)?;
        }
        DispositionOutput::Yield { results, reuse_tool_result } if yield_eligible => {
            validate_partial_against_ceiling(false, results, reuse_tool_result.as_deref(), None, false, &match_out, entry, pw_flags)?;
        }
        DispositionOutput::Yield { .. } => return Err(()),
    }
    Ok(())
}

fn validate_partial_against_ceiling(
    is_salvage: bool,
    results: &[DeliveredResultOutput],
    reuse: Option<&[ToolReuseOutput]>,
    model_output: Option<&ModelOutputValue>,
    model_eligible: bool,
    match_out: &MatchOutput,
    entry: &Value,
    pw_flags: Option<(bool, bool)>,
) -> Result<(), ()> {
    if !validate_partial_fields(is_salvage, results, reuse, model_output)
        || !results_within_ceiling(results, &match_out.salvageable_results)
        || !reuses_within_ceiling(reuse, &match_out.reusable_tools)
        || (model_output.is_some() && !model_eligible)
    {
        return Err(());
    }
    if let Some((complete, empty)) = pw_flags {
        if !complete || (!is_salvage && !empty) {
            return Err(());
        }
        if model_output.is_some() && !entry.get("deferred_model_output_safe").and_then(Value::as_bool).unwrap_or(false) {
            return Err(());
        }
        let unsalvageable: BTreeSet<&str> = entry
            .get("deferred_unsalvageable_actions")
            .and_then(Value::as_array)
            .map(|arr| arr.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        if results.iter().any(|r| (!empty && !r.files.as_ref().is_some_and(Vec::is_empty)) || unsalvageable.contains(r.id.as_str()))
            || reuse.is_some_and(|ms| ms.iter().any(|m| unsalvageable.contains(m.source_action_id.as_str())))
        {
            return Err(());
        }
    }
    Ok(())
}

fn validate_cohort_dispose(data: &Value, result: &Value) -> Result<(), ()> {
    let candidates = data["candidates"].as_array().ok_or(())?;
    let dispositions: BTreeMap<String, DispositionOutput> =
        serde_json::from_value(result.clone()).map_err(|_| ())?;
    if dispositions.len() != candidates.len() {
        return Err(());
    }
    let top_deferred = data.get("deferred_fork_post_writes").and_then(Value::as_object);

    for entry in candidates {
        let branch_id = entry["branch_id"].as_str().ok_or(())?;
        let disp = dispositions.get(branch_id).ok_or(())?;
        validate_entry_against_match_and_lifecycle(entry, top_deferred, disp)?;
        if let Some(local_val) = entry.get("local_disposition").filter(|v| !v.is_null()) {
            let local_disp: DispositionOutput =
                serde_json::from_value(local_val.clone()).map_err(|_| ())?;
            if !validate_monotonic_downgrade(&local_disp, disp) {
                return Err(());
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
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
fixtures = [
    ('admit.check', {}, schema._serialize_value(True)),
    ('admit.check', {}, schema._serialize_value(ap.Admit.recheck(50))),
    ('admit.check', {}, schema._serialize_value(ap.Admit.deferred(ap.ForkTrigger(statement_offset=24)))),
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
    ('dispose', {
        'parent_branch_id': 'auth',
        'candidates': [
            {
                'branch_id': 'b1',
                'chance_id': 'c1',
                'match': {'verdict': 'compatible'},
                'is_finished': True,
                'yielded': False,
                'candidate': {'full_acceptance_eligible': True},
            },
            {
                'branch_id': 'b2',
                'chance_id': 'c1',
                'match': {'verdict': 'incompatible'},
                'is_finished': True,
                'yielded': False,
                'candidate': {'full_acceptance_eligible': False},
            },
        ],
    }, schema._serialize_value({'b1': ap.Promote(), 'b2': ap.Discard()})),
    ('dispose', {
        'parent_branch_id': 'auth',
        'candidates': [{
            'branch_id': 'b1',
            'chance_id': 'c1',
            'match': {
                'verdict': 'incompatible',
                'salvageable_results': [{'id': 'a1', 'notification': 'obs', 'files': []}],
            },
            'is_finished': True,
            'yielded': False,
            'candidate': {'full_acceptance_eligible': False},
        }],
    }, schema._serialize_value({'b1': ap.Salvage(results=(ap.DeliveredResult(id='a1', notification='hi', files=()),))})),
    ('on_task_end', {}, schema._serialize_value(None)),
]
assert 'files' not in ap.DeliveredResult(id='a1', notification='hi').to_dict()
assert ap.DeliveredResult(id='a1', notification='hi', files=()).to_dict()['files'] == []
assert not hasattr(ap.Match, 'indeterminate')
assert not hasattr(ap.Match, 'error')
print(json.dumps({'enums': enums, 'fixtures': fixtures}))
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

        // 2. Verify serialized Python output fixtures pass Rust serde validation.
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
    fn validate_proposal_value_enforces_nullable() {
        let with_null = serde_json::json!({"model": null, "payload": "ok"});
        assert!(!validate_proposal_value(&with_null, false));
        assert!(validate_proposal_value(&with_null, true));
    }

    #[test]
    fn monotonic_downgrade_and_is_finished_orthogonality_enforced() {
        use serde_json::json;

        // 1. is_finished == true strictly rejects Wait; Yield follows yield_eligible (defaulting to !is_finished).
        let finished_cand = json!({
            "parent_branch_id": "auth",
            "candidates": [{
                "branch_id": "b1",
                "chance_id": "c1",
                "match": {
                    "verdict": "compatible",
                    "salvageable_results": [{"id": "a1", "files": [], "notification": "obs"}],
                    "reusable_tools": [{"source_action_id": "s1", "target_action_id": "t1"}]
                },
                "is_finished": true,
                "yielded": false,
                "candidate": {"full_acceptance_eligible": true, "model_output_eligible": false}
            }]
        });
        assert!(validate_cohort_dispose(&finished_cand, &json!({"b1": {"intent": "Wait"}})).is_err());
        assert!(validate_cohort_dispose(&finished_cand, &json!({"b1": {"intent": "Yield"}})).is_err());
        assert!(validate_cohort_dispose(&finished_cand, &json!({"b1": {"intent": "Promote"}})).is_ok());

        let stopped_yieldable = json!({
            "parent_branch_id": "auth",
            "candidates": [{
                "branch_id": "b1",
                "chance_id": "c1",
                "match": {
                    "verdict": "incompatible",
                    "salvageable_results": [{"id": "a1", "files": [], "notification": "obs"}],
                    "reusable_tools": [{"source_action_id": "s1", "target_action_id": "t1"}]
                },
                "is_finished": true,
                "yielded": false,
                "candidate": {
                    "full_acceptance_eligible": false,
                    "model_output_eligible": false,
                    "yield_eligible": true
                }
            }]
        });
        assert!(validate_cohort_dispose(&stopped_yieldable, &json!({"b1": {"intent": "Wait"}})).is_err());
        assert!(validate_cohort_dispose(&stopped_yieldable, &json!({"b1": {"intent": "Yield"}})).is_ok());
        assert!(validate_cohort_dispose(
            &stopped_yieldable,
            &json!({"b1": {"intent": "Yield", "reuse_tool_result": [{"source_action_id": "s1", "target_action_id": "t1"}]}})
        ).is_ok());

        // 2. match >= rule.dispose ceiling enforcement (files: [], explicit files subset, reusable_tools, model_output_eligible).
        let match_ceiling = json!({
            "parent_branch_id": "auth",
            "candidates": [{
                "branch_id": "b1",
                "chance_id": "c1",
                "match": {
                    "verdict": "incompatible",
                    "salvageable_results": [
                        {"id": "ro", "files": [], "notification": "obs"},
                        {"id": "wr", "files": ["/a.py", "/b.py"], "notification": "edit"}
                    ],
                    "reusable_tools": [{"source_action_id": "s1", "target_action_id": "t1"}]
                },
                "is_finished": false,
                "yielded": false,
                "candidate": {"full_acceptance_eligible": false, "model_output_eligible": false}
            }]
        });
        // Omitting files when match declared files: [] is rejected (would publish all action writes).
        assert!(validate_cohort_dispose(
            &match_ceiling,
            &json!({"b1": {"intent": "Salvage", "results": [{"id": "ro", "notification": "obs"}]}})
        ).is_err());
        // Omitting files when match declared explicit file subset is rejected.
        assert!(validate_cohort_dispose(
            &match_ceiling,
            &json!({"b1": {"intent": "Salvage", "results": [{"id": "wr", "notification": "edit"}]}})
        ).is_err());
        // Delivering file outside match file subset is rejected.
        assert!(validate_cohort_dispose(
            &match_ceiling,
            &json!({"b1": {"intent": "Salvage", "results": [{"id": "wr", "files": ["/c.py"], "notification": "edit"}]}})
        ).is_err());
        // Delivering valid file subset and declared tool reuse is accepted.
        assert!(validate_cohort_dispose(
            &match_ceiling,
            &json!({"b1": {
                "intent": "Yield",
                "results": [
                    {"id": "ro", "files": [], "notification": "obs"},
                    {"id": "wr", "files": ["/a.py"], "notification": "edit"}
                ],
                "reuse_tool_result": [{"source_action_id": "s1", "target_action_id": "t1"}]
            }})
        ).is_ok());
        // Undeclared tool reuse pair is rejected.
        assert!(validate_cohort_dispose(
            &match_ceiling,
            &json!({"b1": {
                "intent": "Salvage",
                "reuse_tool_result": [{"source_action_id": "s1", "target_action_id": "t2"}]
            }})
        ).is_err());
        // model_output without model_output_eligible is rejected.
        assert!(validate_cohort_dispose(
            &match_ceiling,
            &json!({"b1": {
                "intent": "Salvage",
                "model_output": {"kind": "text", "text": "hello"}
            }})
        ).is_err());

        // 3. rule.dispose >= global.dispose monotonic downgrade enforcement.
        let global_data = |local: Value| {
            json!({
                "parent_branch_id": "auth",
                "candidates": [{
                    "branch_id": "b1",
                    "chance_id": "c1",
                    "match": {
                        "verdict": "compatible",
                        "salvageable_results": [{"id": "wr", "files": ["/a.py", "/b.py"], "notification": "edit"}],
                        "reusable_tools": [{"source_action_id": "s1", "target_action_id": "t1"}]
                    },
                    "is_finished": false,
                    "yielded": false,
                    "candidate": {"full_acceptance_eligible": true, "model_output_eligible": true},
                    "local_disposition": local
                }]
            })
        };
        // Discard cannot upgrade to Wait or Salvage or Promote.
        assert!(validate_cohort_dispose(
            &global_data(json!({"intent": "Discard"})),
            &json!({"b1": {"intent": "Wait"}})
        ).is_err());
        // Wait can stay Wait or downgrade to Discard, cannot upgrade to Promote.
        assert!(validate_cohort_dispose(
            &global_data(json!({"intent": "Wait"})),
            &json!({"b1": {"intent": "Discard"}})
        ).is_ok());
        assert!(validate_cohort_dispose(
            &global_data(json!({"intent": "Wait"})),
            &json!({"b1": {"intent": "Promote"}})
        ).is_err());
        // Yield can convert to subset Salvage (no model_output) or Discard, cannot upgrade to Promote or add model_output.
        let local_yield = json!({
            "intent": "Yield",
            "results": [{"id": "wr", "files": ["/a.py", "/b.py"], "notification": "edit"}]
        });
        assert!(validate_cohort_dispose(
            &global_data(local_yield.clone()),
            &json!({"b1": {"intent": "Salvage", "results": [{"id": "wr", "files": ["/a.py"], "notification": "edit"}]}})
        ).is_ok());
        assert!(validate_cohort_dispose(
            &global_data(local_yield),
            &json!({"b1": {"intent": "Salvage", "model_output": {"kind": "text", "text": "up"}}})
        ).is_err());
        // Promote can downgrade to match-bounded Salvage or Discard.
        assert!(validate_cohort_dispose(
            &global_data(json!({"intent": "Promote"})),
            &json!({"b1": {"intent": "Salvage", "results": [{"id": "wr", "files": ["/a.py"], "notification": "edit"}]}})
        ).is_ok());

        // 4. Non-empty deferred_fork_post_writes rejects omitted files (None) and non-empty files, allowing only explicit files: [].
        let deferred_non_empty = json!({
            "parent_branch_id": "auth",
            "deferred_fork_post_writes": {"complete": true, "empty": false},
            "candidates": [{
                "branch_id": "b1",
                "chance_id": "c1",
                "match": {
                    "verdict": "incompatible",
                    "salvageable_results": [{"id": "a1", "notification": "obs"}]
                },
                "is_finished": true,
                "yielded": false,
                "candidate": {"full_acceptance_eligible": false, "model_output_eligible": false}
            }]
        });
        assert!(validate_cohort_dispose(
            &deferred_non_empty,
            &json!({"b1": {"intent": "Salvage", "results": [{"id": "a1", "notification": "obs"}]}})
        ).is_err());
        assert!(validate_cohort_dispose(
            &deferred_non_empty,
            &json!({"b1": {"intent": "Salvage", "results": [{"id": "a1", "files": ["/a.py"], "notification": "obs"}]}})
        ).is_err());
        assert!(validate_cohort_dispose(
            &deferred_non_empty,
            &json!({"b1": {"intent": "Salvage", "results": [{"id": "a1", "files": [], "notification": "obs"}]}})
        ).is_ok());
    }
}
