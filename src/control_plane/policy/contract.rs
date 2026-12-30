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
        #[serde(default)]
        model: Option<String>,
        #[serde(default)]
        thinking: Option<String>,
        #[serde(default)]
        candidate_guidance: Option<String>,
        #[serde(default)]
        survive_promotion: bool,
        #[serde(default)]
        authority_results: Vec<DeliveredResultOutput>,
        #[serde(default)]
        candidate_policy_state: serde_json::Map<String, Value>,
    },
    Discard {
        #[serde(default)]
        notification: Option<String>,
    },
    Wait,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct DeliveredResultOutput {
    pub id: String,
    #[serde(default)]
    pub files: Option<Vec<String>>,
    pub notification: String,
    #[serde(default)]
    pub include_assistant_text: bool,
    #[serde(default)]
    pub include_thinking: bool,
}

use crate::control_plane::speculative_tree::ToolReuse as ToolReuseOutput;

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
                    require(s.fork_trigger.is_none(), "invalid or currently unsupported admit.check result")?;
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

#[test]
fn pipe_tool_reuse_requires_arguments_and_round_trips() {
    let mut value = serde_json::json!({
        "sources":[{"action_id":"source"}], "target_action_id": "target", "output_position": "pipe"
    });
    let mapping: ToolReuseOutput = serde_json::from_value(value.clone()).unwrap();
    assert!(!validate_tool_reuses(&[mapping]));
    value["arguments"] = serde_json::json!({"command": "tail -3"});
    let mapping: ToolReuseOutput = serde_json::from_value(value.clone()).unwrap();
    assert!(validate_tool_reuses(&[mapping]));
    let wire: crate::control_plane::speculative_tree::ToolReuse = serde_json::from_value(value.clone()).unwrap();
    assert_eq!(serde_json::to_value(wire).unwrap(), value);
}

fn validate_tool_reuses(mappings: &[ToolReuseOutput]) -> bool {
    let mut targets = BTreeSet::new();
    for mapping in mappings {
        if !mapping.valid_sources("")
            || mapping.model_action_id.is_some()
            || !nonblank_str(&mapping.target_action_id)
            || !targets.insert(mapping.target_action_id.as_str())
        {
            return false;
        }
        match (&mapping.arguments, mapping.output_position, &mapping.derived_output) {
            (None, None, None) | (Some(_), Some(_), None) | (None, None, Some(_)) => {}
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
            .is_some_and(|sr| files_within_ceiling(&r.files, &sr.files)
                && (!r.include_assistant_text || sr.include_assistant_text)
                && (!r.include_thinking || sr.include_thinking))
    })
}

fn reuses_within_ceiling(
    sub: Option<&[ToolReuseOutput]>,
    sup: &[ToolReuseOutput],
) -> bool {
    sub.is_none_or(|mappings| {
        mappings.iter().all(|m| {
            sup.iter().any(|sm| {
                sm.sources == m.sources
                    && sm.target_action_id == m.target_action_id
            })
        })
    })
}

fn validate_monotonic_downgrade(local: &DispositionOutput, global: &DispositionOutput) -> bool {
    match (local, global) {
        (_, DispositionOutput::Discard { .. }) => true,
        (DispositionOutput::Wait, DispositionOutput::Wait) => true,
        (DispositionOutput::Promote { .. }, DispositionOutput::Promote { .. } | DispositionOutput::Salvage { .. }) => true,
        (
            DispositionOutput::Yield { results: lr, reuse_tool_result: lreuse, model: lm,
                thinking: lt, candidate_guidance: lg, survive_promotion: ls, authority_results: la, candidate_policy_state: lcps },
            DispositionOutput::Yield { results: gr, reuse_tool_result: greuse, model: gm,
                thinking: gt, candidate_guidance: gg, survive_promotion: gs, authority_results: ga, candidate_policy_state: gcps },
        ) => results_within_ceiling(gr, lr)
            && reuses_within_ceiling(greuse.as_deref(), lreuse.as_deref().unwrap_or(&[]))
            && (gm.is_none() || gm == lm) && (gt.is_none() || gt == lt) && (gg.is_none() || gg == lg)
            && (!gs || *ls)
            && ga.iter().all(|result| la.contains(result))
            && gcps.iter().all(|(key, value)| lcps.get(key) == Some(value)),
        (
            DispositionOutput::Yield { results: lr, reuse_tool_result: lreuse, .. },
            DispositionOutput::Salvage { results: gr, reuse_tool_result: greuse, model_output: None },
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
    let _yielded = entry.get("yielded").and_then(Value::as_bool).ok_or(())?;
    let facts = &entry["candidate"];
    let full_eligible = facts.get("full_acceptance_eligible").and_then(Value::as_bool).unwrap_or(false);
    let model_eligible = facts.get("model_output_eligible").and_then(Value::as_bool).unwrap_or(false);
    let post_writes = entry.get("deferred_fork_post_writes").and_then(Value::as_object).or(top_deferred);
    let pw_flags = post_writes.map(|pw| (
        pw.get("complete").and_then(Value::as_bool).unwrap_or(false),
        pw.get("empty").and_then(Value::as_bool).unwrap_or(false),
    ));

    match disp {
        DispositionOutput::Discard { notification } => {
            if notification.as_deref().is_some_and(|s| !nonblank_str(s)) {
                return Err(());
            }
        }
        DispositionOutput::Wait if !is_finished => {}
        DispositionOutput::Wait => return Err(()),
        DispositionOutput::Promote { notification } => {
            if notification.as_deref().is_some_and(|s| !nonblank_str(s))
                || match_out.verdict != MatchVerdict::Compatible
                || !full_eligible
                || post_writes.zip(pw_flags).is_some_and(|(pw, (complete, empty))| {
                    !complete || !pw.get("promote_eligible").map_or(empty, |v| v.as_bool() == Some(true))
                })
            {
                return Err(());
            }
        }
        DispositionOutput::Salvage { results, reuse_tool_result, model_output } => {
            validate_partial_against_ceiling(true, results, reuse_tool_result.as_deref(), model_output.as_ref(), model_eligible, &match_out, entry, pw_flags)?;
        }
        DispositionOutput::Yield { results, reuse_tool_result, model, thinking, candidate_guidance, authority_results, .. } => {
            if model.as_deref().is_some_and(|s| !nonblank_str(s))
                || thinking.as_deref().is_some_and(|s| !nonblank_str(s))
                || candidate_guidance.as_deref().is_some_and(|s| !nonblank_str(s))
                || (!authority_results.is_empty() && !validate_delivered_results(authority_results))
                || authority_results.iter().any(|result| result.files.as_ref().is_some_and(|files| !files.is_empty()))
            {
                return Err(());
            }
            validate_partial_against_ceiling(false, results, reuse_tool_result.as_deref(), None, false, &match_out, entry, pw_flags)?;
        }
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
            || reuse.is_some_and(|ms| ms.iter().any(|m| {
                let candidate = entry["branch_id"].as_str().unwrap_or_default();
                m.source_ids(candidate).any(|(branch, action)| branch == candidate && unsalvageable.contains(action))
            }))
        {
            return Err(());
        }
    }
    Ok(())
}

#[cfg(test)]
mod dispose_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn delivered_text_flags_are_allowed_but_global_dispose_cannot_enable_them() {
        let delivered = json!({"id":"result", "files":[], "notification":"review",
            "include_assistant_text":true, "include_thinking":true});
        let mut data = json!({"candidates":[{"branch_id":"candidate", "is_finished":false,
            "yielded":true, "match":{"verdict":"compatible", "salvageable_results":[delivered]}}]});
        let global = json!({"candidate":{"intent":"Yield", "results":[delivered]}});
        validate_decision_result(Decision::Dispose, &data, &global).unwrap();

        for flag in ["include_assistant_text", "include_thinking"] {
            let mut local = global["candidate"].clone();
            local["results"][0][flag] = json!(false);
            data["candidates"][0]["local_disposition"] = local.clone();
            validate_decision_result(Decision::Dispose, &data, &json!({"candidate":local})).unwrap();
            assert!(validate_decision_result(Decision::Dispose, &data, &global).is_err(), "{flag}");
        }
    }

    #[test]
    fn discard_notification_must_not_be_blank() {
        let data = json!({"candidates":[{"branch_id":"candidate", "is_finished":true,
            "yielded":false, "match":{"verdict":"incompatible"}}]});
        let validate = |notification| validate_decision_result(Decision::Dispose, &data,
            &json!({"candidate":{"intent":"Discard", "notification":notification}}));
        validate("reason").unwrap();
        assert!(validate("   ").is_err());
    }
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
