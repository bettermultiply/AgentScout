"""Standalone baseline verification policy.

Admits once per user prompt after the authority branch makes its first
non-scratch file modification without having run a verification command yet,
forks a fast-model draft from the unmodified initial snapshot
(`base_chance_id='initial'`) to run baseline tests, and salvages the completed
baseline test output back to the authority branch.
"""
from __future__ import annotations

from collections.abc import Mapping, Sequence
from typing import Any

import ascout_policy as ap
from ascout_policy.degradation import should_stop_degraded
from ascout_policy.guards import is_scratch_write
from ascout_policy.readonly_salvage import truncate_text
from ascout_policy.verification import is_verification_entry, verification_outcome

_BASELINE_MAX_CHARS = 12000


def _completed_verification(item: ap.ToolRecord) -> bool:
    if not is_verification_entry(item) or item.status not in (ap.ActionStatus.SUCCEEDED, ap.ActionStatus.FAILED):
        return False
    res_obj: Mapping[str, Any] = (
        item.result
        if isinstance(item.result, Mapping) and item.result
        else {'exit_code': item.exit_code, 'content': item.output_text}
    )
    return verification_outcome(item.arguments.get('command'), res_obj) is not None


def _has_non_scratch_edit(history: ap.History, action_writes: ap.ActionWrites, workspace: str) -> bool:
    writes_by_action = {w.action_id: w for w in action_writes.by_action}
    for entry in reversed(history):
        record = writes_by_action.get(entry.action_id)
        if record is not None and (
            record.truncated or any(not is_scratch_write(p, workspace) for p in record.published_paths)
        ):
            return True
    return False


def admit(
    user_task: ap.UserTask,
    policy_state: ap.PolicyState,
    history: ap.History,
    action_writes: ap.ActionWrites,
    workspace: str,
) -> bool:
    if policy_state.get('baseline_prompt_count') == len(user_task.prompts):
        return False
    if any(_completed_verification(entry) for entry in history):
        return False
    return _has_non_scratch_edit(history, action_writes, workspace)


def predict(user_task: ap.UserTask) -> ap.WithState[ap.PredictBatch]:
    batch = ap.PredictBatch([
        ap.Proposal(
            base_chance_id='initial',
            provenance=ap.Provenance(source='rule', label='baseline_verification'),
        )
    ])
    return ap.WithState(batch, {'baseline_prompt_count': len(user_task.prompts)})


def extent(
    progress: ap.Progress,
    result_facts: ap.ResultFacts,
    semantic_facts: ap.SemanticFacts,
) -> ap.Extent:
    completed = list(result_facts.completed_tools)
    if progress.phase is ap.Phase.MODEL_INFERENCE and any(
        _completed_verification(item) for item in completed
    ):
        return ap.Extent.STOP
    if completed and should_stop_degraded(completed, semantic_facts.next_action)[0]:
        return ap.Extent.STOP
    return ap.Extent.CONTINUE


def _baseline_salvage(candidate_results: Sequence[ap.ToolRecord]) -> list[ap.DeliveredResult]:
    selected = [
        item for item in candidate_results
        if _completed_verification(item) and (item.output_text or item.exit_code is not None)
    ]
    if not selected:
        return []
    sections = [
        'Initial baseline verification (ran in an isolated unmodified initial-repository snapshot; '
        'does not reflect your edits):'
    ]
    for item in selected:
        cmd = str(item.arguments.get('command') or '')
        code = item.exit_code if item.exit_code is not None else 'unavailable'
        sections.append(f'Command: {cmd}\nExit code: {code}\nOutput:\n{item.output_text}')
    notice = truncate_text('\n\n'.join(sections), _BASELINE_MAX_CHARS)
    return [ap.DeliveredResult(id=selected[0].action_id, notification=notice, files=())]


def match(candidate_results: Sequence[ap.ToolRecord]) -> ap.Match:
    salvageable = _baseline_salvage(candidate_results)
    return ap.Match.incompatible(
        {'has_baseline_verification': bool(salvageable)},
        salvageable_results=salvageable,
    )


def dispose(candidates: list[ap.DisposeCandidate]) -> ap.Dispose:
    seen: set[str] = set()
    dispositions: dict[str, ap.Disposition] = {}
    for cand in candidates:
        if not cand.is_finished:
            dispositions[cand.branch_id] = ap.Yield()
            continue
        results = [
            res for res in cand.match.salvageable_results
            if not (res.notification in seen or seen.add(res.notification))
        ]
        dispositions[cand.branch_id] = ap.Salvage(results=results) if results else ap.Discard()
    return ap.Dispose(dispositions)
