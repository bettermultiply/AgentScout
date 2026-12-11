use std::collections::{BTreeMap, BTreeSet};
use std::io;

use serde::Deserialize;
use serde_json::Value;

use super::decision::Decision;
use super::validation::{invalid, require};
use crate::control_plane::gateway::agent::protocol::ActionEffectResolution;
use crate::protocol::contract::{EffectMode, PartSelection};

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

pub(super) fn validate_decision_result(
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
                    require(!s.admit && s.split.is_none(), "invalid or currently unsupported admit.check result")?;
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
            let _: MatchOutput = serde_json::from_value(result.clone()).map_err(|_| invalid_err())?;
        }
        Decision::Dispose => {
            validate_cohort_dispose(data, result).map_err(|_| invalid_err())?;
        }
    }
    Ok(())
}

fn validate_partial_fields(
    is_salvage: bool,
    results: &[DeliveredResultOutput],
    reuse: Option<&[ToolReuseOutput]>,
    model_output: Option<&ModelOutputValue>,
) -> bool {
    if let Some(mappings) = reuse {
        if mappings.is_empty() {
            return false;
        }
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

fn validate_cohort_dispose(data: &Value, result: &Value) -> Result<(), ()> {
    let candidates = data["candidates"].as_array().ok_or(())?;
    let dispositions: BTreeMap<String, DispositionOutput> =
        serde_json::from_value(result.clone()).map_err(|_| ())?;
    if dispositions.len() != candidates.len() {
        return Err(());
    }

    let mut has_promote = false;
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
                if notification.as_deref().is_some_and(|s| !nonblank_str(s)) {
                    return Err(());
                }
                has_promote = true;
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
                    for f in &r.files {
                        if !delivered_files.insert(f.as_str()) {
                            return Err(());
                        }
                    }
                }
            }
            DispositionOutput::Discard => {}
            DispositionOutput::Wait => {
                if !matches!(resolution, "indeterminate" | "error" | "extent_reached") {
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
    Ok(())
}

/// Generates the zero-dependency Python schema module (`policy_lib/ascout_policy/_schema.py`)
/// from the authoritative Rust contract definitions.
#[cfg(test)]
pub fn generate_python_schema() -> String {
    let mut out = String::from(
        r#""""Generated from Rust Control Plane policy contract (SSOT). Do not edit manually."""
from __future__ import annotations

from collections.abc import Iterator, Mapping, Sequence
from dataclasses import dataclass, field
from enum import Enum
from types import MappingProxyType
from typing import Any, Generic, Protocol, TypeVar, overload

T = TypeVar('T')
_EMPTY_MAP: Mapping[str, Any] = MappingProxyType({})


def _freeze_map(value: Any) -> Mapping[str, Any]:
    if not value:
        return _EMPTY_MAP
    if isinstance(value, MappingProxyType):
        return value
    if isinstance(value, Mapping):
        return MappingProxyType(dict(value))
    return _EMPTY_MAP


class _LazySeq(Sequence[T]):
    __slots__ = ('_raw', '_conv', '_cache')

    def __init__(self, raw: Sequence[Any], conv: Any) -> None:
        self._raw = raw
        self._conv = conv
        self._cache: dict[int, T] = {}

    def __len__(self) -> int:
        return len(self._raw)

    @overload
    def __getitem__(self, index: int) -> T: ...
    @overload
    def __getitem__(self, index: slice) -> tuple[T, ...]: ...
    def __getitem__(self, index: int | slice) -> T | tuple[T, ...]:
        if isinstance(index, slice):
            return tuple(self[i] for i in range(*index.indices(len(self._raw))))
        if index < 0:
            index += len(self._raw)
        if index < 0 or index >= len(self._raw):
            raise IndexError(index)
        cached = self._cache.get(index)
        if cached is None:
            cached = self._conv(self._raw[index])
            self._cache[index] = cached
        return cached

    def __iter__(self) -> Iterator[T]:
        for i in range(len(self._raw)):
            yield self[i]

    def __reversed__(self) -> Iterator[T]:
        for i in range(len(self._raw) - 1, -1, -1):
            yield self[i]

    def __bool__(self) -> bool:
        return bool(self._raw)


class _PerBranchMap(Mapping[str, T]):
    __slots__ = ('_raw', '_conv', '_cache')

    def __init__(self, raw: Mapping[str, Any], conv: Any) -> None:
        self._raw = raw
        self._conv = conv
        self._cache: dict[str, T] = {}

    def __getitem__(self, key: str) -> T:
        if key not in self._raw:
            raise KeyError(key)
        cached = self._cache.get(key)
        if cached is None:
            cached = self._conv(self._raw[key])
            self._cache[key] = cached
        return cached

    def __iter__(self) -> Iterator[str]:
        return iter(self._raw)

    def __len__(self) -> int:
        return len(self._raw)


"#,
    );

    emit_rust_enums(&mut out);
    out.push_str(
        r#"


class PolicyState(Mapping[str, Any]):
    __slots__ = ('_data',)

    def __init__(self, data: Mapping[str, Any] | None = None) -> None:
        self._data = _freeze_map(data)

    def __getitem__(self, key: str) -> Any:
        return self._data[key]

    def __iter__(self) -> Iterator[str]:
        return iter(self._data)

    def __len__(self) -> int:
        return len(self._data)


class Capabilities(Protocol):
    def model_complete(self, request: dict[str, Any]) -> dict[str, Any]: ...
    def record_read(self, key: str) -> Any: ...
    def record_write(self, key: str, value: Any) -> Any: ...
    def record_delete(self, key: str) -> bool: ...
    def record_list(self, prefix: str | None = None) -> list[str]: ...


PerBranch = _PerBranchMap


def _enum_opt(cls: type[Enum], val: Any) -> Any:
    if val is None or isinstance(val, cls):
        return val
    try:
        return cls(val)
    except ValueError:
        return val


def _extract_output_text(raw: Mapping[str, Any]) -> str:
    if 'output_text' in raw and raw['output_text'] is not None:
        return str(raw['output_text'])
    if 'content' in raw and isinstance(raw['content'], str):
        return raw['content']
    res = raw.get('result')
    if isinstance(res, str):
        return res
    if isinstance(res, Mapping):
        content = res.get('content', res.get('payload', ''))
        if isinstance(content, list):
            return '\n'.join(str(p.get('text', '')) for p in content if isinstance(p, Mapping) and p.get('type') == 'text')
        return str(content or '')
    return ''


def _extract_exit_code(raw: Mapping[str, Any]) -> int | None:
    if 'exit_code' in raw:
        return raw['exit_code']
    res = raw.get('result')
    if isinstance(res, Mapping):
        if 'exit_code' in res:
            return res['exit_code']
        details = res.get('details')
        if isinstance(details, Mapping):
            return details.get('exitCode')
    return None


@dataclass(frozen=True, slots=True)
class ToolRecord:
    action_id: str
    kind: str
    tool_name: str | None
    status: ActionStatus | str | None
    arguments: Mapping[str, Any]
    exit_code: int | None
    output_text: str
    is_error: bool | None
    timestamp_ms: int
    started_at_ms: int | None
    role: str | None = None
    custom_type: str | None = None
    content: str = ''
    result: Any = None
    evidence: Any = None
    source_branch_id: str | None = None
    notification: str | None = None

    @classmethod
    def _from_raw(cls, raw: Any) -> ToolRecord:
        if isinstance(raw, ToolRecord):
            return raw
        if not isinstance(raw, Mapping):
            return cls('', '', None, None, _EMPTY_MAP, None, '', None, 0, None)
        kind = str(raw.get('kind') or raw.get('action_kind') or raw.get('role') or '')
        tool_name = raw.get('tool_name') or raw.get('name')
        return cls(
            action_id=str(raw.get('action_id') or ''),
            kind=kind,
            tool_name=str(tool_name) if tool_name is not None else None,
            status=_enum_opt(ActionStatus, raw.get('status')),
            arguments=_freeze_map(raw.get('arguments') if raw.get('arguments') is not None else raw.get('input')),
            exit_code=_extract_exit_code(raw),
            output_text=_extract_output_text(raw),
            is_error=raw.get('is_error'),
            timestamp_ms=int(raw.get('timestamp_ms') or 0),
            started_at_ms=raw.get('started_at_ms'),
            role=raw.get('role'),
            custom_type=raw.get('custom_type'),
            content=str(raw.get('content') or ''),
            result=raw.get('result') if raw.get('result') is not None else raw.get('output'),
            evidence=raw.get('evidence'),
            source_branch_id=raw.get('source_branch_id'),
            notification=raw.get('notification'),
        )


History = _LazySeq[ToolRecord]


@dataclass(frozen=True, slots=True)
class ActionWriteRecord:
    action_id: str
    paths: tuple[str, ...]
    truncated: bool

    @classmethod
    def _from_raw(cls, raw: Any) -> ActionWriteRecord:
        if isinstance(raw, ActionWriteRecord):
            return raw
        return cls(
            action_id=str(raw.get('action_id') or ''),
            paths=tuple(raw.get('paths') or ()),
            truncated=bool(raw.get('truncated', False)),
        )


@dataclass(frozen=True, slots=True)
class ActionWrites:
    by_action: Sequence[ActionWriteRecord]
    paths: tuple[str, ...]
    truncated: bool

    @classmethod
    def _from_raw(cls, raw: Any) -> ActionWrites:
        if isinstance(raw, ActionWrites):
            return raw
        if not isinstance(raw, Mapping):
            return cls((), (), False)
        return cls(
            by_action=_LazySeq(raw.get('by_action') or (), ActionWriteRecord._from_raw),
            paths=tuple(raw.get('paths') or ()),
            truncated=bool(raw.get('truncated', False)),
        )


@dataclass(frozen=True, slots=True)
class ActionReadRecord:
    action_id: str
    paths: tuple[str, ...]
    dirs: tuple[str, ...]
    truncated: bool

    @classmethod
    def _from_raw(cls, raw: Any) -> ActionReadRecord:
        if isinstance(raw, ActionReadRecord):
            return raw
        return cls(
            action_id=str(raw.get('action_id') or ''),
            paths=tuple(raw.get('paths') or ()),
            dirs=tuple(raw.get('dirs') or ()),
            truncated=bool(raw.get('truncated', False)),
        )


@dataclass(frozen=True, slots=True)
class ActionReads:
    by_action: Sequence[ActionReadRecord]
    paths: tuple[str, ...]
    dirs: tuple[str, ...]
    truncated: bool

    @classmethod
    def _from_raw(cls, raw: Any) -> ActionReads:
        if isinstance(raw, ActionReads):
            return raw
        if not isinstance(raw, Mapping):
            return cls((), (), (), False)
        return cls(
            by_action=_LazySeq(raw.get('by_action') or (), ActionReadRecord._from_raw),
            paths=tuple(raw.get('paths') or ()),
            dirs=tuple(raw.get('dirs') or ()),
            truncated=bool(raw.get('truncated', False)),
        )


@dataclass(frozen=True, slots=True)
class UnchangedOverlaps:
    files: tuple[str, ...]
    dirs: tuple[str, ...]

    @classmethod
    def _from_raw(cls, raw: Any) -> UnchangedOverlaps:
        if isinstance(raw, UnchangedOverlaps):
            return raw
        if not isinstance(raw, Mapping):
            return cls((), ())
        return cls(files=tuple(raw.get('files') or ()), dirs=tuple(raw.get('dirs') or ()))


@dataclass(frozen=True, slots=True)
class UserTask:
    prompts: tuple[str, ...]

    @classmethod
    def _from_raw(cls, raw: Any) -> UserTask:
        if isinstance(raw, UserTask):
            return raw
        return cls(prompts=tuple((raw or {}).get('prompts') or ()))


@dataclass(frozen=True, slots=True)
class BranchView:
    branch_id: str
    is_candidate: bool
    assumption_depth: int
    steps_completed: int
    tool_counts: Mapping[str, Mapping[str, int]]
    recent_actions: Sequence[ToolRecord]
    status: BranchStatusKind | str | None = None
    blocked_reason: BlockedReason | str | None = None
    execution_position: Mapping[str, Any] = field(default_factory=lambda: _EMPTY_MAP)
    execution_state: Mapping[str, Any] = field(default_factory=lambda: _EMPTY_MAP)

    @classmethod
    def _from_raw(cls, raw: Any) -> BranchView:
        if isinstance(raw, BranchView):
            return raw
        if not isinstance(raw, Mapping):
            return cls('', False, 0, 0, _EMPTY_MAP, ())
        return cls(
            branch_id=str(raw.get('branch_id') or ''),
            is_candidate=bool(raw.get('is_candidate', raw.get('role') == 'candidate')),
            assumption_depth=int(raw.get('assumption_depth', len(raw.get('assumption_set') or ()))),
            steps_completed=int(raw.get('steps_completed', 0)),
            tool_counts=_freeze_map(raw.get('tool_counts')),
            recent_actions=_LazySeq(raw.get('recent_actions') or (), ToolRecord._from_raw),
            status=_enum_opt(BranchStatusKind, raw.get('status')),
            blocked_reason=_enum_opt(BlockedReason, raw.get('blocked_reason')),
            execution_position=_freeze_map(raw.get('execution_position')),
            execution_state=_freeze_map(raw.get('execution_state')),
        )


@dataclass(frozen=True, slots=True)
class RuntimeView:
    tools: tuple[str, ...]
    features: tuple[str, ...]
    models: tuple[str, ...]
    capabilities: Mapping[str, Any]

    @classmethod
    def _from_raw(cls, raw: Any) -> RuntimeView:
        if isinstance(raw, RuntimeView):
            return raw
        raw = raw or {}
        return cls(
            tools=tuple(raw.get('tools') or ()),
            features=tuple(raw.get('features') or ()),
            models=tuple(raw.get('models') or ()),
            capabilities=_freeze_map(raw.get('capabilities')),
        )


@dataclass(frozen=True, slots=True)
class CandidateSummary:
    branch_id: str
    chance_id: str | None
    status: BranchStatusKind | str
    blocked_reason: BlockedReason | str | None
    speculation_kind: str | None
    proposal_provenance: Mapping[str, Any] | None
    yielded: bool
    active_tools: tuple[Mapping[str, Any], ...]
    assumption_depth: int
    usage: Mapping[str, Any]
    started_at_ms: int = 0
    base_chance_id: str | None = None
    tool_counts: Mapping[str, int] = field(default_factory=lambda: _EMPTY_MAP)

    @classmethod
    def _from_raw(cls, raw: Any) -> CandidateSummary:
        if isinstance(raw, CandidateSummary):
            return raw
        raw = raw or {}
        return cls(
            branch_id=str(raw.get('branch_id') or ''),
            chance_id=raw.get('chance_id'),
            status=_enum_opt(BranchStatusKind, raw.get('status') or 'running'),
            blocked_reason=_enum_opt(BlockedReason, raw.get('blocked_reason')),
            speculation_kind=raw.get('speculation_kind'),
            proposal_provenance=_freeze_map(raw.get('proposal_provenance')) if raw.get('proposal_provenance') is not None else None,
            yielded=bool(raw.get('yielded', False)),
            active_tools=tuple(raw.get('active_tools') or ()),
            assumption_depth=int(raw.get('assumption_depth', 0)),
            usage=_freeze_map(raw.get('usage')),
            started_at_ms=int(raw.get('started_at_ms', 0) or 0),
            base_chance_id=raw.get('base_chance_id'),
            tool_counts=_freeze_map(raw.get('tool_counts')),
        )


@dataclass(frozen=True, slots=True)
class SchedulingView:
    active_candidate_count: int
    blocked_candidate_count: int
    pending_chance_count: int
    active_branches: Sequence[CandidateSummary]
    waiting_chance: bool = False
    authority_recent_actions: Sequence[ToolRecord] = ()
    authority_active_tools: Sequence[ToolRecord] = ()

    @classmethod
    def _from_raw(cls, raw: Any) -> SchedulingView:
        if isinstance(raw, SchedulingView):
            return raw
        raw = raw or {}
        branches_raw = raw.get('active_branches') if 'active_branches' in raw else raw.get('branches')
        return cls(
            active_candidate_count=int(raw.get('active_candidate_count', 0)),
            blocked_candidate_count=int(raw.get('blocked_candidate_count', 0)),
            pending_chance_count=int(raw.get('pending_chance_count', 0)),
            active_branches=_LazySeq(branches_raw or (), CandidateSummary._from_raw),
            waiting_chance=bool(raw.get('waiting_chance', False)),
            authority_recent_actions=_LazySeq(raw.get('authority_recent_actions') or (), ToolRecord._from_raw),
            authority_active_tools=_LazySeq(raw.get('authority_active_tools') or (), ToolRecord._from_raw),
        )


@dataclass(frozen=True, slots=True)
class AdmitOp:
    kind: str
    name: str | None
    arguments: Mapping[str, Any]
    action_id: str | None = None

    @classmethod
    def _from_raw(cls, raw: Any) -> AdmitOp:
        if isinstance(raw, AdmitOp):
            return raw
        return cls(
            kind=str(raw.get('kind') or ''),
            name=raw.get('name'),
            arguments=_freeze_map(raw.get('arguments')),
            action_id=raw.get('action_id'),
        )


@dataclass(frozen=True, slots=True)
class PendingChance:
    chance_id: str
    operation_id: str
    action_kind: str
    name: str | None
    assumption_depth: int
    speculation_kind: str | None
    parent_branch_id: str
    rule_name: str | None = None

    @classmethod
    def _from_raw(cls, raw: Any) -> PendingChance:
        if isinstance(raw, PendingChance):
            return raw
        return cls(
            chance_id=str(raw.get('chance_id') or ''),
            operation_id=str(raw.get('operation_id') or ''),
            action_kind=str(raw.get('action_kind') or ''),
            name=raw.get('name'),
            assumption_depth=int(raw.get('assumption_depth', 0)),
            speculation_kind=raw.get('speculation_kind'),
            parent_branch_id=str(raw.get('parent_branch_id') or ''),
            rule_name=raw.get('rule_name'),
        )


@dataclass(frozen=True, slots=True)
class Progress:
    steps_completed: int
    phase: Phase | str
    action_id: str | None = None
    tool_name: str | None = None
    arguments: Mapping[str, Any] = field(default_factory=lambda: _EMPTY_MAP)

    @classmethod
    def _from_raw(cls, raw: Any) -> Progress:
        if isinstance(raw, Progress):
            return raw
        return cls(
            steps_completed=int(raw.get('steps_completed', 0)),
            phase=_enum_opt(Phase, raw.get('phase') or ''),
            action_id=raw.get('action_id'),
            tool_name=raw.get('tool_name'),
            arguments=_freeze_map(raw.get('arguments')),
        )


@dataclass(frozen=True, slots=True)
class ResultFacts:
    last_action: ToolRecord
    completed_tools: Sequence[ToolRecord]

    @classmethod
    def _from_raw(cls, raw: Any) -> ResultFacts:
        if isinstance(raw, ResultFacts):
            return raw
        raw = raw or {}
        return cls(
            last_action=ToolRecord._from_raw(raw.get('last_action') or {}),
            completed_tools=_LazySeq(raw.get('completed_tools') or (), ToolRecord._from_raw),
        )


@dataclass(frozen=True, slots=True)
class SemanticFacts:
    workspace: str
    speculation_kind: str | None
    yielded: bool
    prediction_kind: str | None
    proposal_provenance: Mapping[str, Any] | None
    base_chance_id: str | None
    parent_steps_completed: int
    next_action: Mapping[str, Any] | None
    next_action_kind: str | None
    next_action_name: str | None
    arguments: Mapping[str, Any]

    @classmethod
    def _from_raw(cls, raw: Any) -> SemanticFacts:
        if isinstance(raw, SemanticFacts):
            return raw
        raw = raw or {}
        next_action_raw = raw.get('next_action')
        next_action_map = next_action_raw if isinstance(next_action_raw, Mapping) else {}
        return cls(
            workspace=str(raw.get('workspace') or ''),
            speculation_kind=raw.get('speculation_kind'),
            yielded=bool(raw.get('yielded', False)),
            prediction_kind=raw.get('prediction_kind'),
            proposal_provenance=_freeze_map(raw.get('proposal_provenance')) if raw.get('proposal_provenance') is not None else None,
            base_chance_id=raw.get('base_chance_id'),
            parent_steps_completed=int(raw.get('parent_steps_completed', 0)),
            next_action=_freeze_map(next_action_raw) if next_action_raw is not None else None,
            next_action_kind=raw.get('next_action_kind') or next_action_map.get('kind'),
            next_action_name=raw.get('next_action_name') or next_action_map.get('name'),
            arguments=_freeze_map(raw.get('arguments') if raw.get('arguments') is not None else next_action_map.get('arguments')),
        )


@dataclass(frozen=True, slots=True)
class ResourceCounters:
    model_inferences: int
    tool_executions: int
    failed_tools: int

    @classmethod
    def _from_raw(cls, raw: Any) -> ResourceCounters:
        if isinstance(raw, ResourceCounters):
            return raw
        raw = raw or {}
        return cls(
            model_inferences=int(raw.get('model_inferences', 0)),
            tool_executions=int(raw.get('tool_executions', 0)),
            failed_tools=int(raw.get('failed_tools', 0)),
        )


@dataclass(frozen=True, slots=True)
class EffectAction:
    kind: str
    tool: str | None
    arguments: Mapping[str, Any]
    action_id: str | None = None
    domain: str | None = None
    method: str | None = None

    @classmethod
    def _from_raw(cls, raw: Any) -> EffectAction:
        if isinstance(raw, EffectAction):
            return raw
        return cls(
            kind=str(raw.get('kind') or ''),
            tool=raw.get('tool'),
            arguments=_freeze_map(raw.get('arguments')),
            action_id=raw.get('action_id'),
            domain=raw.get('domain'),
            method=raw.get('method'),
        )


@dataclass(frozen=True, slots=True)
class ChanceInfo:
    chance_id: str
    operation_id: str
    kind: str
    action_kind: str
    name: str | None
    tool_name: str | None
    arguments: Mapping[str, Any]
    assumption_depth: int
    speculation_kind: str | None
    parent_branch_id: str

    @classmethod
    def _from_raw(cls, raw: Any) -> ChanceInfo:
        if isinstance(raw, ChanceInfo):
            return raw
        raw = raw or {}
        kind_val = str(raw.get('kind') or raw.get('action_kind') or '')
        name_val = raw.get('name') or raw.get('tool_name')
        return cls(
            chance_id=str(raw.get('chance_id') or ''),
            operation_id=str(raw.get('operation_id') or ''),
            kind=kind_val,
            action_kind=str(raw.get('action_kind') or kind_val),
            name=name_val,
            tool_name=raw.get('tool_name') or name_val,
            arguments=_freeze_map(raw.get('arguments')),
            assumption_depth=int(raw.get('assumption_depth', 0)),
            speculation_kind=raw.get('speculation_kind'),
            parent_branch_id=str(raw.get('parent_branch_id') or ''),
        )


@dataclass(frozen=True, slots=True)
class AssumptionRef:
    chance_id: str
    proposal_id: str

    @classmethod
    def _from_raw(cls, raw: Any) -> AssumptionRef:
        if isinstance(raw, AssumptionRef):
            return raw
        return cls(chance_id=str(raw['chance_id']), proposal_id=str(raw['proposal_id']))


@dataclass(frozen=True, slots=True)
class ProposalView:
    id: str
    payload: Any
    provenance: Mapping[str, Any] | None
    model_options: Mapping[str, Any] | None
    base_chance_id: str | None
    model: str | None = None
    thinking: str | None = None

    @classmethod
    def _from_raw(cls, raw: Any) -> ProposalView:
        if isinstance(raw, ProposalView):
            return raw
        raw = raw or {}
        model_opts = raw.get('model_options')
        model_val = raw.get('model')
        if model_val is None and isinstance(model_opts, Mapping):
            model_val = model_opts.get('model')
        thinking_val = raw.get('thinking')
        if thinking_val is None and isinstance(model_opts, Mapping):
            thinking_val = model_opts.get('thinking')
        return cls(
            id=str(raw.get('id') or ''),
            payload=raw.get('payload'),
            provenance=_freeze_map(raw.get('provenance')) if raw.get('provenance') is not None else None,
            model_options=_freeze_map(model_opts) if model_opts is not None else None,
            base_chance_id=raw.get('base_chance_id'),
            model=model_val,
            thinking=thinking_val,
        )


@dataclass(frozen=True, slots=True)
class MatchResult:
    verdict: MatchVerdict | str
    details: Mapping[str, Any] | None = None

    @classmethod
    def _from_raw(cls, raw: Any) -> MatchResult | None:
        if raw is None or isinstance(raw, MatchResult):
            return raw
        return cls(
            verdict=_enum_opt(MatchVerdict, raw.get('verdict') or 'indeterminate'),
            details=_freeze_map(raw.get('details')) if raw.get('details') is not None else None,
        )


@dataclass(frozen=True, slots=True)
class CandidateFacts:
    branch: BranchView
    yielded: bool
    yielded_action_ids: tuple[str, ...]
    reused_source_actions: tuple[str, ...]
    active_tools: tuple[Mapping[str, Any], ...]
    action_id: str
    action_kind: str | None
    status: ActionStatus | str | None
    speculation_kind: str | None
    model: str | None
    result: Any
    evidence: Any
    usage: Mapping[str, Any]
    tool_calls: tuple[Mapping[str, Any], ...]
    pairing: Mapping[str, Any]
    full_acceptance_eligible: bool = False
    reattached: bool = False
    tool_reuse_eligible: bool = False
    round_boundary: bool = False
    arguments: Mapping[str, Any] = field(default_factory=lambda: _EMPTY_MAP)
    claimed_targets: tuple[str, ...] = ()

    @classmethod
    def _from_raw(cls, raw: Any) -> CandidateFacts:
        if isinstance(raw, CandidateFacts):
            return raw
        raw = raw or {}
        return cls(
            branch=BranchView._from_raw(raw.get('branch')),
            yielded=bool(raw.get('yielded', False)),
            yielded_action_ids=tuple(raw.get('yielded_action_ids') or ()),
            reused_source_actions=tuple(raw.get('reused_source_actions') or ()),
            active_tools=tuple(raw.get('active_tools') or ()),
            action_id=str(raw.get('action_id') or ''),
            action_kind=raw.get('action_kind'),
            status=_enum_opt(ActionStatus, raw.get('status')),
            speculation_kind=raw.get('speculation_kind'),
            model=raw.get('model'),
            result=raw.get('result'),
            evidence=raw.get('evidence'),
            usage=_freeze_map(raw.get('usage')),
            tool_calls=tuple(raw.get('tool_calls') or ()),
            pairing=_freeze_map(raw.get('pairing')),
            full_acceptance_eligible=bool(raw.get('full_acceptance_eligible', False)),
            reattached=bool(raw.get('reattached', False)),
            tool_reuse_eligible=bool(raw.get('tool_reuse_eligible', False)),
            round_boundary=bool(raw.get('round_boundary', False)),
            arguments=_freeze_map(raw.get('arguments')),
            claimed_targets=tuple(raw.get('claimed_targets') or ()),
        )


@dataclass(frozen=True, slots=True)
class DisposeCandidate:
    branch_id: str
    operation_id: str
    proposal: ProposalView
    resolution: str
    match: MatchResult | None
    yielded: bool
    is_finished: bool
    candidate: CandidateFacts
    candidate_results: Sequence[ToolRecord]
    usage: Mapping[str, Any]

    @classmethod
    def _from_raw(cls, raw: Any) -> DisposeCandidate:
        if isinstance(raw, DisposeCandidate):
            return raw
        return cls(
            branch_id=str(raw['branch_id']),
            operation_id=str(raw.get('operation_id') or ''),
            proposal=ProposalView._from_raw(raw.get('proposal')),
            resolution=str(raw.get('resolution') or ''),
            match=MatchResult._from_raw(raw.get('match')),
            yielded=bool(raw.get('yielded', False)),
            is_finished=bool(raw.get('is_finished', False)),
            candidate=CandidateFacts._from_raw(raw.get('candidate')),
            candidate_results=_LazySeq(raw.get('candidate_results') or (), ToolRecord._from_raw),
            usage=_freeze_map(raw.get('usage')),
        )


@dataclass(frozen=True, slots=True)
class AuthoritySuffix:
    fork_operation_id: str | None
    completed_actions: Sequence[ToolRecord]
    active_actions: tuple[Mapping[str, Any], ...]
    truncated: bool
    action_writes: ActionWrites | None

    @classmethod
    def _from_raw(cls, raw: Any) -> AuthoritySuffix:
        if isinstance(raw, AuthoritySuffix):
            return raw
        raw = raw or {}
        aw = raw.get('action_writes')
        return cls(
            fork_operation_id=raw.get('fork_operation_id'),
            completed_actions=_LazySeq(raw.get('completed_actions') or (), ToolRecord._from_raw),
            active_actions=tuple(raw.get('active_actions') or ()),
            truncated=bool(raw.get('truncated', False)),
            action_writes=ActionWrites._from_raw(aw) if aw is not None else None,
        )


@dataclass(frozen=True, slots=True)
class InFlightInference:
    action_id: str
    elapsed_ms: int
    output_chars: int
    output_tokens: int | None
    approx_tokens: int
    phase: str | None
    tool_names: tuple[str, ...]

    @classmethod
    def _from_raw(cls, raw: Any) -> InFlightInference | None:
        if raw is None or isinstance(raw, InFlightInference):
            return raw
        return cls(
            action_id=str(raw.get('action_id') or ''),
            elapsed_ms=int(raw.get('elapsed_ms', 0)),
            output_chars=int(raw.get('output_chars', 0)),
            output_tokens=raw.get('output_tokens'),
            approx_tokens=int(raw.get('approx_tokens', 0)),
            phase=raw.get('phase'),
            tool_names=tuple(raw.get('tool_names') or ()),
        )


@dataclass(frozen=True, slots=True)
class InFlightContent:
    thinking: str
    text: str
    toolcall: str
    truncated: bool

    @classmethod
    def _from_raw(cls, raw: Any) -> InFlightContent | None:
        if raw is None or isinstance(raw, InFlightContent):
            return raw
        return cls(
            thinking=str(raw.get('thinking') or ''),
            text=str(raw.get('text') or ''),
            toolcall=str(raw.get('toolcall') or ''),
            truncated=bool(raw.get('truncated', False)),
        )


@dataclass(frozen=True, slots=True)
class ModelUsage:
    branch: Mapping[str, Any]
    tree: Mapping[str, Any]

    @classmethod
    def _from_raw(cls, raw: Any) -> ModelUsage:
        if isinstance(raw, ModelUsage):
            return raw
        raw = raw or {}
        return cls(branch=_freeze_map(raw.get('branch')), tree=_freeze_map(raw.get('tree')))


@dataclass(frozen=True, slots=True)
class TaskSummary:
    task_id: str
    outcome: str
    reason: str | None
    started_at_ms: int
    finished_at_ms: int
    user_task: UserTask

    @classmethod
    def _from_raw(cls, raw: Any) -> TaskSummary:
        if isinstance(raw, TaskSummary):
            return raw
        raw = raw or {}
        return cls(
            task_id=str(raw.get('task_id') or ''),
            outcome=str(raw.get('outcome') or ''),
            reason=raw.get('reason'),
            started_at_ms=int(raw.get('started_at_ms', 0)),
            finished_at_ms=int(raw.get('finished_at_ms', 0)),
            user_task=UserTask._from_raw(raw.get('user_task')),
        )


@dataclass(frozen=True, slots=True)
class TaskEndMeta:
    workspace: str
    runtime: Mapping[str, Any] | None
    policy_name: str | None

    @classmethod
    def _from_raw(cls, raw: Any) -> TaskEndMeta:
        if isinstance(raw, TaskEndMeta):
            return raw
        raw = raw or {}
        return cls(
            workspace=str(raw.get('workspace') or ''),
            runtime=_freeze_map(raw.get('runtime')) if raw.get('runtime') is not None else None,
            policy_name=raw.get('policy_name'),
        )


# --- Output Primitives ---

def _serialize_value(value: Any) -> Any:
    if hasattr(value, 'to_dict') and callable(value.to_dict):
        return _serialize_value(value.to_dict())
    if isinstance(value, Enum):
        return value.value
    if isinstance(value, (list, tuple)):
        return [_serialize_value(item) for item in value]
    if isinstance(value, Mapping):
        return {k: _serialize_value(v) for k, v in value.items()}
    return value


@dataclass(frozen=True, slots=True)
class WithState(Generic[T]):
    result: T
    patch: Mapping[str, Any]

    def to_dict(self) -> dict[str, Any]:
        return {'result': _serialize_value(self.result), 'policy_state_patch': dict(self.patch)}


@dataclass(frozen=True, slots=True)
class SplitSegment:
    command: str
    op: str | None = None

    def to_dict(self) -> dict[str, Any]:
        return {'op': self.op, 'command': self.command}


class Admit:
    @staticmethod
    def recheck(ms: int) -> dict[str, Any]:
        return {'admit': False, 'recheck_after_ms': ms}

    @staticmethod
    def split_command(segments: Sequence[SplitSegment | Mapping[str, Any]]) -> dict[str, Any]:
        return {
            'admit': False,
            'split': {
                'segments': [
                    s.to_dict() if hasattr(s, 'to_dict') else dict(s) for s in segments
                ]
            },
        }


@dataclass(frozen=True, slots=True)
class Effect:
    mode: EffectMode
    reason: str | None = None

    def to_dict(self) -> dict[str, Any]:
        out: dict[str, Any] = {'mode': self.mode.value}
        if self.reason is not None:
            out['reason'] = self.reason
        return out

    @classmethod
    def allow(cls, reason: str | None = None) -> Effect:
        return cls(EffectMode.ALLOW, reason)

    @classmethod
    def deny(cls, reason: str | None = None) -> Effect:
        return cls(EffectMode.DENY, reason)

    @classmethod
    def block(cls, reason: str | None = None) -> Effect:
        return cls(EffectMode.BLOCK, reason)

    @classmethod
    def simulate(cls, reason: str | None = None) -> Effect:
        return cls(EffectMode.SIMULATE, reason)


@dataclass(frozen=True, slots=True)
class Match:
    verdict: MatchVerdict
    details: Mapping[str, Any] | None = None

    def to_dict(self) -> dict[str, Any]:
        out: dict[str, Any] = {'verdict': self.verdict.value}
        if self.details is not None:
            out['details'] = dict(self.details)
        return out

    @classmethod
    def compatible(cls, details: Mapping[str, Any] | None = None) -> Match:
        return cls(MatchVerdict.COMPATIBLE, details)

    @classmethod
    def incompatible(cls, details: Mapping[str, Any] | None = None) -> Match:
        return cls(MatchVerdict.INCOMPATIBLE, details)

    @classmethod
    def indeterminate(cls, details: Mapping[str, Any] | None = None) -> Match:
        return cls(MatchVerdict.INDETERMINATE, details)

    @classmethod
    def error(cls, details: Mapping[str, Any] | None = None) -> Match:
        return cls(MatchVerdict.ERROR, details)


@dataclass(frozen=True, slots=True)
class RebalanceAction:
    branch_id: str
    action: RebalanceOp | str

    def to_dict(self) -> dict[str, Any]:
        op = self.action.value if isinstance(self.action, Enum) else self.action
        return {'branch_id': self.branch_id, 'action': op}


@dataclass(frozen=True, slots=True)
class ToolOutput:
    text: str
    is_error: bool = False

    def to_dict(self) -> dict[str, Any]:
        return {'content': [{'type': 'text', 'text': self.text}], 'isError': self.is_error}


@dataclass(frozen=True, slots=True)
class Provenance:
    source: str
    label: str
    confidence: float | None = None
    extra: Mapping[str, Any] | None = None

    def to_dict(self) -> dict[str, Any]:
        out: dict[str, Any] = {'source': self.source, 'label': self.label}
        if self.confidence is not None:
            out['confidence'] = self.confidence
        if self.extra is not None:
            out['extra'] = dict(self.extra)
        return out


@dataclass(frozen=True, slots=True)
class Proposal:
    payload: ToolOutput | Mapping[str, Any] | Any | None = None
    provenance: Provenance | None = None
    model: str | None = None
    thinking: str | None = None
    candidate_guidance: str | None = None
    base_chance_id: str | None = None

    def to_dict(self) -> dict[str, Any]:
        out: dict[str, Any] = {}
        if self.payload is not None:
            out['payload'] = self.payload.to_dict() if hasattr(self.payload, 'to_dict') else self.payload
        if self.provenance is not None:
            out['provenance'] = self.provenance.to_dict()
        for key in ('model', 'thinking', 'candidate_guidance', 'base_chance_id'):
            value = getattr(self, key)
            if value is not None:
                out[key] = value
        return out


@dataclass(frozen=True, slots=True)
class PredictBatch:
    proposals: Sequence[Proposal] = field(default_factory=list)

    def to_dict(self) -> dict[str, Any]:
        return {'generation': 'batch', 'proposals': [p.to_dict() for p in self.proposals]}


@dataclass(frozen=True, slots=True)
class Abstain:
    reason: str | None = None

    def to_dict(self) -> dict[str, Any]:
        return {'abstain': True, **({'reason': self.reason} if self.reason else {})}


@dataclass(frozen=True, slots=True)
class DeliveredResult:
    id: str
    notification: str
    files: Sequence[str] = ()

    def to_dict(self) -> dict[str, Any]:
        out: dict[str, Any] = {'id': self.id, 'notification': self.notification}
        if self.files:
            out['files'] = list(self.files)
        return out


@dataclass(frozen=True, slots=True)
class ToolReuse:
    source_action_id: str
    target_action_id: str
    arguments: Mapping[str, Any] | None = None
    output_position: str | None = None

    def to_dict(self) -> dict[str, Any]:
        out: dict[str, Any] = {
            'source_action_id': self.source_action_id,
            'target_action_id': self.target_action_id,
        }
        if self.arguments is not None:
            out['arguments'] = dict(self.arguments)
        if self.output_position is not None:
            out['output_position'] = self.output_position
        return out


@dataclass(frozen=True, slots=True)
class ModelOutput:
    kind: str
    tool_calls: Sequence[Mapping[str, Any]] | None = None
    text: str | None = None

    def to_dict(self) -> dict[str, Any]:
        if self.kind == 'tool_calls':
            return {'kind': 'tool_calls', 'tool_calls': [dict(c) for c in (self.tool_calls or ())]}
        return {'kind': 'text', 'text': self.text or ''}


@dataclass(frozen=True, slots=True)
class Promote:
    notification: str | None = None

    def to_dict(self) -> dict[str, Any]:
        out: dict[str, Any] = {'intent': 'Promote'}
        if self.notification is not None:
            out['notification'] = self.notification
        return out


@dataclass(frozen=True, slots=True)
class Salvage:
    results: Sequence[DeliveredResult] = ()
    reuse_tool_result: Sequence[ToolReuse] | None = None
    model_output: ModelOutput | Mapping[str, Any] | None = None

    def to_dict(self) -> dict[str, Any]:
        out: dict[str, Any] = {'intent': 'Salvage'}
        if self.results:
            out['results'] = [r.to_dict() for r in self.results]
        if self.reuse_tool_result is not None:
            out['reuse_tool_result'] = [t.to_dict() for t in self.reuse_tool_result]
        if self.model_output is not None:
            out['model_output'] = (
                self.model_output.to_dict()
                if hasattr(self.model_output, 'to_dict')
                else dict(self.model_output)
            )
        return out


@dataclass(frozen=True, slots=True)
class Yield:
    results: Sequence[DeliveredResult] = ()
    reuse_tool_result: Sequence[ToolReuse] | None = None

    def to_dict(self) -> dict[str, Any]:
        out: dict[str, Any] = {'intent': 'Yield'}
        if self.results:
            out['results'] = [r.to_dict() for r in self.results]
        if self.reuse_tool_result is not None:
            out['reuse_tool_result'] = [t.to_dict() for t in self.reuse_tool_result]
        return out


@dataclass(frozen=True, slots=True)
class Discard:
    def to_dict(self) -> dict[str, Any]:
        return {'intent': 'Discard'}


@dataclass(frozen=True, slots=True)
class Wait:
    def to_dict(self) -> dict[str, Any]:
        return {'intent': 'Wait'}


Disposition = Promote | Salvage | Yield | Discard | Wait


@dataclass(frozen=True, slots=True)
class Dispose:
    by_branch: Mapping[str, Disposition]

    def to_dict(self) -> dict[str, Any]:
        return {
            bid: disp.to_dict() if hasattr(disp, 'to_dict') else disp
            for bid, disp in self.by_branch.items()
        }
"#,
    );

    // Single Rust table driving both `_PARAM_TYPES` and `_unpack_param`.
    // Tuple: (param_name, python_type, unpack_expr) where `val` is the raw field value.
    let param_specs: &[(&str, &str, Option<&str>)] = &[
        ("op", "AdmitOp", Some("AdmitOp._from_raw(val)")),
        ("pending_chances", "list[PendingChance]", Some("_LazySeq(val or (), PendingChance._from_raw)")),
        ("active", "list[CandidateSummary]", Some("_LazySeq(val or (), CandidateSummary._from_raw)")),
        ("paused", "list[CandidateSummary]", Some("_LazySeq(val or (), CandidateSummary._from_raw)")),
        ("progress", "Progress", Some("Progress._from_raw(val)")),
        ("chance", "ChanceInfo", Some("ChanceInfo._from_raw(val)")),
        ("assumption_set", "list[AssumptionRef]", Some("_LazySeq(val or (), AssumptionRef._from_raw)")),
        ("candidates", "list[CandidateSummary]", Some("_LazySeq(val or (), CandidateSummary._from_raw)")),
        ("effect", "EffectAction", Some("EffectAction._from_raw(val)")),
        ("proposal", "ProposalView", Some("ProposalView._from_raw(val)")),
        ("evidence", "Any", None),
        ("chance_id", "str", None),
        ("task", "TaskSummary", Some("TaskSummary._from_raw(val)")),
        ("authority_actions", "list[dict[str, Any]]", None),
        ("speculations", "list[dict[str, Any]]", None),
        ("meta", "TaskEndMeta", Some("TaskEndMeta._from_raw(val)")),
        ("user_task", "UserTask", Some("UserTask._from_raw(val)")),
        ("branch", "BranchView", Some("BranchView._from_raw(val)")),
        ("workspace", "str", None),
        ("runtime", "RuntimeView", Some("RuntimeView._from_raw(val)")),
        ("policy_state", "PolicyState", Some("PolicyState(val)")),
        ("history", "History", Some("_LazySeq(val or (), ToolRecord._from_raw)")),
        ("authority_suffix", "AuthoritySuffix", Some("AuthoritySuffix._from_raw(val)")),
        ("authority_outcome", "Any", None),
        ("candidate_results", "Sequence[ToolRecord]", Some("_LazySeq(val or (), ToolRecord._from_raw)")),
        ("scheduling", "SchedulingView", Some("SchedulingView._from_raw(val)")),
        ("hook_count", "int", None),
        ("active_time", "float", None),
        ("resource_counters", "ResourceCounters", Some("ResourceCounters._from_raw(val)")),
        ("result_facts", "ResultFacts", Some("ResultFacts._from_raw(val)")),
        ("semantic_facts", "SemanticFacts", Some("SemanticFacts._from_raw(val)")),
        ("action_counts", "Mapping[str, Any]", None),
        ("action_writes", "ActionWrites", Some("ActionWrites._from_raw(val)")),
        ("action_reads", "ActionReads", Some("ActionReads._from_raw(val)")),
        ("action_net_accesses", "Mapping[str, Any]", None),
        ("tool_latency", "Mapping[str, Any]", None),
        ("inference_load", "Mapping[str, Any]", None),
        ("in_flight_inference", "InFlightInference | None", Some("InFlightInference._from_raw(val)")),
        ("in_flight_content", "InFlightContent | None", Some("InFlightContent._from_raw(val)")),
        ("model_usage", "ModelUsage", Some("ModelUsage._from_raw(val)")),
        ("unchanged_overlaps", "UnchangedOverlaps", Some("UnchangedOverlaps._from_raw(val)")),
        ("observation", "Any", None),
        ("task_id", "str", None),
        ("active_branches", "Sequence[CandidateSummary]", Some("_LazySeq(val or (), CandidateSummary._from_raw)")),
        ("authority_active_tools", "Sequence[ToolRecord]", Some("_LazySeq(val or (), ToolRecord._from_raw)")),
        ("is_authority", "bool", None),
        ("runtime_backends", "Sequence[str]", None),
        ("task_branches", "Sequence[CandidateSummary]", Some("_LazySeq(val or (), CandidateSummary._from_raw)")),
        ("steps_completed", "int", None),
        ("operation_id", "str", None),
        ("authority", "CandidateFacts", Some("CandidateFacts._from_raw(val)")),
        ("candidate", "CandidateFacts", Some("CandidateFacts._from_raw(val)")),
        ("sibling_candidate_count", "int", None),
        ("authority_observations", "Sequence[ToolRecord]", Some("_LazySeq(val or (), ToolRecord._from_raw)")),
        ("policy_config", "Mapping[str, Any]", None),
        ("capabilities", "Capabilities | None", None),
    ];

    out.push_str("\n\n_PARAM_TYPES: dict[str, Any] = {\n");
    for (name, ty, _) in param_specs {
        out.push_str(&format!("    '{name}': {ty},\n"));
    }
    out.push_str("}\n");

    let overrides: &[(&str, &str, &str, &str)] = &[
        ("launch", "authority", "Mapping[str, Any]", "val"),
        ("dispose", "candidates", "list[DisposeCandidate]", "_LazySeq(val or (), DisposeCandidate._from_raw)"),
        ("dispose", "action_writes", "PerBranch[ActionWrites]", "_PerBranchMap({c['branch_id']: c.get('action_writes') for c in data['candidates']}, ActionWrites._from_raw)"),
        ("dispose", "action_reads", "PerBranch[ActionReads]", "_PerBranchMap({c['branch_id']: c.get('action_reads') for c in data['candidates']}, ActionReads._from_raw)"),
        ("dispose", "unchanged_overlaps", "PerBranch[UnchangedOverlaps]", "_PerBranchMap({c['branch_id']: c.get('unchanged_overlaps') for c in data['candidates']}, UnchangedOverlaps._from_raw)"),
    ];

    out.push_str("\n_DECISION_PARAM_OVERRIDES: dict[tuple[str, str], Any] = {\n");
    for (dec, name, ty, _) in overrides {
        out.push_str(&format!("    ('{dec}', '{name}'): {ty},\n"));
    }
    out.push_str("}\n");

    out.push_str("\n_DECISION_ALLOWED_PARAMS: dict[str, frozenset[str]] = {\n");
    let decisions = [
        Decision::AdmitCheck,
        Decision::Select,
        Decision::Rebalance,
        Decision::Extent,
        Decision::Predict,
        Decision::Launch,
        Decision::Effect,
        Decision::Match,
        Decision::Dispose,
        Decision::OnTaskEnd,
    ];
    for decision in decisions {
        let mut params = BTreeSet::new();
        for &f in decision.required_subject_fields() {
            if f != "context" {
                params.insert(f);
            }
        }
        for &f in decision.default_context_fields() {
            params.insert(f.as_str());
        }
        for &f in decision.allowed_optional_context_fields() {
            params.insert(f.as_str());
        }
        for &f in decision.scoped_context_fields() {
            params.insert(f);
        }
        params.insert("policy_config");
        params.insert("capabilities");
        let items: Vec<String> = params.into_iter().map(|p| format!("'{p}'")).collect();
        out.push_str(&format!("    '{}': frozenset({{{}}}),\n", decision.as_str(), items.join(", ")));
    }
    out.push_str("}\n");

    out.push_str("\n_UNPACKERS: dict[str, Any] = {\n");
    for (name, _, unpack) in param_specs {
        if let Some(expr) = unpack {
            out.push_str(&format!("    '{name}': lambda val: {expr},\n"));
        }
    }
    out.push_str("}\n");

    out.push_str(
        r#"

def _unpack_param(decision: str, name: str, data: Mapping[str, Any]) -> Any:
    if decision == 'dispose' and name in ('action_writes', 'action_reads', 'unchanged_overlaps'):
        conv = {
            'action_writes': ActionWrites._from_raw,
            'action_reads': ActionReads._from_raw,
            'unchanged_overlaps': UnchangedOverlaps._from_raw,
        }[name]
        return _PerBranchMap({c['branch_id']: c.get(name) for c in data['candidates']}, conv)
    val = data[name] if (name in data and name != 'context') else (data.get('context') or {}).get(name)
    if decision == 'launch' and name == 'authority':
        return val
    if decision == 'dispose' and name == 'candidates':
        return _LazySeq(val or (), DisposeCandidate._from_raw)
    unpack = _UNPACKERS.get(name)
    return unpack(val) if unpack is not None else val
"#,
    );

    out
}

#[cfg(test)]
fn emit_enum(out: &mut String, name: &str, variants: &[(&str, &str)]) {
    out.push_str(&format!("class {name}(str, Enum):\n"));
    for (member, wire) in variants {
        out.push_str(&format!("    {member} = '{wire}'\n"));
    }
    out.push_str("\n\n");
}

/// Exhaustively derives Python `Enum` definitions from the authoritative Rust enums.
/// Adding or renaming a Rust variant causes a compile error here until synchronized.
#[cfg(test)]
fn emit_rust_enums(out: &mut String) {
    use crate::control_plane::gateway::agent::protocol::{ActionStatus, BlockedReason};
    use crate::control_plane::speculative_tree::BranchStatus;

    let action_status_wire = |s: ActionStatus| match s {
        ActionStatus::Succeeded => ("SUCCEEDED", "succeeded"),
        ActionStatus::Failed => ("FAILED", "failed"),
        ActionStatus::Cancelled => ("CANCELLED", "cancelled"),
        ActionStatus::TimedOut => ("TIMED_OUT", "timed_out"),
    };
    emit_enum(
        out,
        "ActionStatus",
        &[
            action_status_wire(ActionStatus::Succeeded),
            action_status_wire(ActionStatus::Failed),
            action_status_wire(ActionStatus::Cancelled),
            action_status_wire(ActionStatus::TimedOut),
        ],
    );

    emit_enum(
        out,
        "Phase",
        &[
            ("MODEL_INFERENCE", "model_inference"),
            ("TOOL_EXECUTION", "tool_execution"),
            ("NLE_ACTION", "nle_action"),
        ],
    );

    let branch_status_wire = |s: BranchStatus| match s {
        BranchStatus::Running => ("RUNNING", "running"),
        BranchStatus::Blocked(_) => ("BLOCKED", "blocked"),
        BranchStatus::Finished => ("FINISHED", "finished"),
        BranchStatus::Promoting => ("PROMOTING", "promoting"),
        BranchStatus::Promoted => ("PROMOTED", "promoted"),
        BranchStatus::Discarded => ("DISCARDED", "discarded"),
    };
    emit_enum(
        out,
        "BranchStatusKind",
        &[
            branch_status_wire(BranchStatus::Running),
            branch_status_wire(BranchStatus::Blocked(BlockedReason::ExtentReached)),
            branch_status_wire(BranchStatus::Finished),
            branch_status_wire(BranchStatus::Promoting),
            branch_status_wire(BranchStatus::Promoted),
            branch_status_wire(BranchStatus::Discarded),
        ],
    );

    let blocked_reason_wire = |r: BlockedReason| match r {
        BlockedReason::ExtentReached => ("EXTENT_REACHED", "extent_reached"),
        BlockedReason::Rebalanced => ("REBALANCED", "rebalanced"),
        BlockedReason::EffectGate => ("EFFECT_GATE", "effect_gate"),
        BlockedReason::EffectWriteHeld => ("EFFECT_WRITE_HELD", "effect_write_held"),
    };
    emit_enum(
        out,
        "BlockedReason",
        &[
            blocked_reason_wire(BlockedReason::ExtentReached),
            blocked_reason_wire(BlockedReason::Rebalanced),
            blocked_reason_wire(BlockedReason::EffectGate),
            blocked_reason_wire(BlockedReason::EffectWriteHeld),
        ],
    );

    let extent_wire = |e: ExtentOutput| match e {
        ExtentOutput::Continue => ("CONTINUE", "continue"),
        ExtentOutput::Stop => ("STOP", "stop"),
    };
    emit_enum(
        out,
        "Extent",
        &[extent_wire(ExtentOutput::Continue), extent_wire(ExtentOutput::Stop)],
    );

    let effect_wire = |m: EffectMode| match m {
        EffectMode::Allow => ("ALLOW", "allow"),
        EffectMode::Simulate => ("SIMULATE", "simulate"),
        EffectMode::Block => ("BLOCK", "block"),
        EffectMode::Deny => ("DENY", "deny"),
    };
    emit_enum(
        out,
        "EffectMode",
        &[
            effect_wire(EffectMode::Allow),
            effect_wire(EffectMode::Deny),
            effect_wire(EffectMode::Block),
            effect_wire(EffectMode::Simulate),
        ],
    );

    let match_wire = |v: MatchVerdict| match v {
        MatchVerdict::Compatible => ("COMPATIBLE", "compatible"),
        MatchVerdict::Incompatible => ("INCOMPATIBLE", "incompatible"),
        MatchVerdict::Indeterminate => ("INDETERMINATE", "indeterminate"),
        MatchVerdict::Error => ("ERROR", "error"),
    };
    emit_enum(
        out,
        "MatchVerdict",
        &[
            match_wire(MatchVerdict::Compatible),
            match_wire(MatchVerdict::Incompatible),
            match_wire(MatchVerdict::Indeterminate),
            match_wire(MatchVerdict::Error),
        ],
    );

    let rebalance_wire = |op: RebalanceOp| match op {
        RebalanceOp::Pause => ("PAUSE", "pause"),
        RebalanceOp::Resume => ("RESUME", "resume"),
        RebalanceOp::Preempt => ("PREEMPT", "preempt"),
    };
    emit_enum(
        out,
        "RebalanceOp",
        &[
            rebalance_wire(RebalanceOp::Pause),
            rebalance_wire(RebalanceOp::Resume),
            rebalance_wire(RebalanceOp::Preempt),
        ],
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn python_schema_is_up_to_date() {
        let generated = generate_python_schema();
        if std::env::var_os("ASCOUT_UPDATE_SCHEMA").is_some() {
            let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("policy_lib/ascout_policy/_schema.py");
            std::fs::write(path, &generated).unwrap();
            return;
        }
        let checked_in = include_str!("../../../policy_lib/ascout_policy/_schema.py");
        if generated != checked_in {
            panic!(
                "policy_lib/ascout_policy/_schema.py is out of date with Rust contract.rs; run ASCOUT_UPDATE_SCHEMA=1 cargo test --lib python_schema_is_up_to_date"
            );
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

        let disjoint = serde_json::json!({
            "b1": {
                "intent": "Yield",
                "results": [{"id": "a1", "files": ["/a.txt"], "notification": "from yield"}]
            },
            "b2": {
                "intent": "Salvage",
                "results": [{"id": "a2", "files": ["/b.txt"], "notification": "from salvage"}]
            }
        });
        assert!(validate_cohort_dispose(&data, &disjoint).is_ok());
    }

    #[test]
    fn validate_proposal_value_enforces_nullable() {
        let with_null = serde_json::json!({"model": null, "payload": "ok"});
        assert!(!validate_proposal_value(&with_null, false));
        assert!(validate_proposal_value(&with_null, true));
    }
}
