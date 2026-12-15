"""Standalone test-ahead policy.

Statically admits model_inference boundaries when any tool call from the
immediately preceding turn either modified non-scratch files or ran a
verification command, and launches a declarative fast-model draft branch to
pre-run the next verification command if ready. Promotes on coverage match,
waits if a matching verification is still running, and discards on miss.
"""
from __future__ import annotations

from collections.abc import Mapping, Sequence
from typing import Any

import ascout_policy as ap
from ascout_policy.guards import is_scratch_write
from ascout_policy.post_edit_test import match_verification
from ascout_policy.verification import (
    is_verification_call,
    is_verification_entry,
    verification_outcome,
)


def _last_turn_tools(history: ap.History) -> list[ap.ToolRecord]:
    tools: list[ap.ToolRecord] = []
    for entry in reversed(history):
        if entry.tool_name:
            tools.append(entry)
        elif entry.kind == 'model_inference' or entry.role == 'assistant':
            break
    return tools


def _modified_files(entry: ap.ToolRecord, action_writes: ap.ActionWrites) -> bool:
    record = next((w for w in action_writes.by_action if w.action_id == entry.action_id), None)
    if record is None:
        return False
    return record.truncated or any(not is_scratch_write(path) for path in record.paths)


def _candidate_mutated(entry: ap.ToolRecord, workspace: str | None) -> bool:
    if entry.tool_name in ('edit', 'write'):
        return not is_scratch_write(str(entry.arguments.get('path') or ''), workspace or '')
    return False


def _verification_exit(entry: ap.ToolRecord, _workspace: str | None) -> int | None:
    if not is_verification_entry(entry):
        return None
    if entry.status not in (ap.ActionStatus.SUCCEEDED, ap.ActionStatus.FAILED):
        return None
    command = entry.arguments.get('command')
    res_obj: Mapping[str, Any] = (
        entry.result
        if isinstance(entry.result, Mapping) and entry.result
        else {'exit_code': entry.exit_code, 'content': entry.output_text}
    )
    return verification_outcome(command, res_obj)


def admit(history: ap.History, action_writes: ap.ActionWrites) -> bool:
    return any(
        _modified_files(entry, action_writes) or is_verification_entry(entry)
        for entry in _last_turn_tools(history)
    )


def extent(
    progress: ap.Progress,
    result_facts: ap.ResultFacts,
    semantic_facts: ap.SemanticFacts,
) -> ap.Extent:
    if progress.phase is ap.Phase.TOOL_EXECUTION:
        if not is_verification_call(semantic_facts.next_action_name, semantic_facts.arguments):
            return ap.Extent.STOP
        return ap.Extent.CONTINUE
    if progress.phase is ap.Phase.MODEL_INFERENCE and result_facts.completed_tools:
        return ap.Extent.STOP
    return ap.Extent.CONTINUE


def effect(effect: ap.EffectAction) -> ap.Effect:
    if effect.domain:
        return ap.Effect.deny('external_network')
    if not is_verification_call(effect.tool, effect.arguments):
        return ap.Effect.deny('test_ahead_verification_only')
    return ap.Effect.allow()


def match(
    authority_outcome: Any,
    candidate: ap.CandidateFacts,
    candidate_results: Sequence[ap.ToolRecord],
    workspace: str,
) -> ap.Match:
    actions = [entry for entry in candidate_results if entry.tool_name]
    return match_verification(
        candidate.tool_calls,
        authority_outcome,
        actions,
        candidate,
        workspace,
        mutation=_candidate_mutated,
        verification_exit=_verification_exit,
    )


def dispose(candidates: list[ap.DisposeCandidate]) -> ap.Dispose:
    dispositions: dict[str, ap.Disposition] = {}
    for cand in candidates:
        details = cand.match.details if isinstance(cand.match.details, Mapping) else {}
        if (
            cand.match.verdict is ap.MatchVerdict.COMPATIBLE
            and not cand.yielded
            and cand.candidate.full_acceptance_eligible
        ):
            dispositions[cand.branch_id] = ap.Promote()
        elif not cand.is_finished and details.get('verification_running'):
            dispositions[cand.branch_id] = ap.Wait()
        else:
            dispositions[cand.branch_id] = ap.Discard()
    return ap.Dispose(dispositions)
