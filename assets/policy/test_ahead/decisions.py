"""Standalone test-ahead policy.

Statically admits model_inference boundaries when any tool call from the
immediately preceding turn either modified non-scratch files or ran a
verification command, and launches a declarative fast-model draft branch to
pre-run the next verification command if ready.
"""
from __future__ import annotations

from collections.abc import Mapping, Sequence
from typing import Any

import ascout_policy as ap
from ascout_policy.guards import is_scratch_write
from ascout_policy.verification import (
    covers_verification,
    is_verification_call,
    is_verification_entry,
    verification_outcome,
    verification_ran_all_commands,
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


def _completed_tool_actions(candidate_results: Sequence[ap.ToolRecord]) -> list[ap.ToolRecord]:
    return [entry for entry in candidate_results if entry.tool_name is not None]


def _verification_command(entry: ap.ToolRecord | Mapping[str, Any] | None) -> str | None:
    if entry is None:
        return None
    name = entry.get('name') or entry.get('tool_name') if isinstance(entry, Mapping) else entry.tool_name
    args = entry.get('arguments') if isinstance(entry, Mapping) else entry.arguments
    return str(args.get('command') or '') if is_verification_call(name, args) else None


def _candidate_verification(
    actions: Sequence[ap.ToolRecord],
    active_tools: Sequence[ap.ToolRecord],
) -> tuple[ap.ToolRecord | None, str] | None:
    if len(actions) == 1:
        action = actions[0]
        cmd = _verification_command(action)
        if cmd is None or action.status not in (ap.ActionStatus.SUCCEEDED, ap.ActionStatus.FAILED):
            return None
        res_obj: Mapping[str, Any] = (
            action.result
            if isinstance(action.result, Mapping) and action.result
            else {'exit_code': action.exit_code, 'content': action.output_text}
        )
        code = verification_outcome(cmd, res_obj)
        if code is None or not verification_ran_all_commands(cmd, code == 0):
            return None
        return action, cmd
    if not actions:
        for tool in active_tools:
            if (cmd := _verification_command(tool)) is not None:
                return None, cmd
    return None


def _authority_modified(authority_suffix: ap.AuthoritySuffix) -> bool:
    writes = authority_suffix.action_writes
    if writes is None:
        return False
    return writes.truncated or any(not is_scratch_write(path) for path in writes.paths)


def _check_premise(
    actions: Sequence[ap.ToolRecord],
    authority_suffix: ap.AuthoritySuffix,
    action_freshness: ap.ActionFreshness,
) -> str:
    """Return 'unmodified', 'disjoint', or 'conflict'."""
    if not _authority_modified(authority_suffix):
        return 'unmodified'
    if (
        actions
        and action_freshness.available
        and all(
            action_freshness.is_fresh(a.action_id) and not action_freshness.has_waw_conflict(a.action_id)
            for a in actions
        )
    ):
        return 'disjoint'
    return 'conflict'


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
    if result_facts.completed_tools:
        return ap.Extent.STOP
    if progress.phase is ap.Phase.TOOL_EXECUTION:
        if not is_verification_call(semantic_facts.next_action_name, semantic_facts.arguments):
            return ap.Extent.STOP
    return ap.Extent.CONTINUE


def match(
    authority: ap.CandidateFacts,
    authority_suffix: ap.AuthoritySuffix,
    candidate: ap.CandidateFacts,
    candidate_results: Sequence[ap.ToolRecord],
    action_freshness: ap.ActionFreshness,
    workspace: str,
) -> ap.Match:
    actions = _completed_tool_actions(candidate_results)
    cand = _candidate_verification(actions, candidate.active_tools)
    if cand is None:
        return ap.Match.incompatible({'has_candidate_verification': False})
    action, cand_cmd = cand

    premise = _check_premise(actions, authority_suffix, action_freshness)
    if premise == 'conflict':
        return ap.Match.incompatible({'premise': 'conflict'})

    claimed = set(authority.claimed_targets)
    auth_verifications = [
        (call, cmd)
        for call in authority.tool_calls
        if call.get('id') not in claimed and (cmd := _verification_command(call)) is not None
    ]
    if not auth_verifications:
        return ap.Match.incompatible({'premise': premise, 'await_next': True})

    matched_call = next(
        (
            call
            for call, auth_cmd in auth_verifications
            if covers_verification(cand_cmd, auth_cmd, workspace)
            and (action is not None or covers_verification(auth_cmd, cand_cmd, workspace))
        ),
        None,
    )
    if matched_call is None:
        return ap.Match.incompatible({'premise': premise, 'command_matched': False})

    if (
        premise == 'unmodified'
        and len(authority.tool_calls) == 1
        and not candidate.yielded
        and candidate.full_acceptance_eligible
    ):
        return ap.Match.compatible({'premise': premise, 'command_matched': True})

    target_id = matched_call.get('id')
    if not isinstance(target_id, str):
        return ap.Match.incompatible({'premise': premise, 'command_matched': False})

    if action is None:
        return ap.Match.incompatible({
            'premise': premise,
            'command_matched': True,
            'verification_running': True,
            'target_action_id': target_id,
        })

    return ap.Match.incompatible(
        {'premise': premise, 'command_matched': True},
        reusable_tools=[ap.ToolReuse(source_action_id=action.action_id, target_action_id=target_id)],
        salvageable_results=[
            ap.DeliveredResult(id=action.action_id, notification='Reused fresh verification.', files=())
        ],
    )


def dispose(candidates: list[ap.DisposeCandidate]) -> ap.Dispose:
    promotable = [
        cand for cand in candidates
        if (
            cand.match.verdict is ap.MatchVerdict.COMPATIBLE
            and not cand.yielded
            and cand.candidate.full_acceptance_eligible
        )
    ]
    if promotable:
        winner = min(promotable, key=lambda c: not c.is_finished)
        return ap.Dispose({
            cand.branch_id: ap.Promote() if cand.branch_id == winner.branch_id else ap.Discard()
            for cand in candidates
        })

    dispositions: dict[str, ap.Disposition] = {}
    claimed_targets: set[str] = set()

    for cand in candidates:
        if not (cand.candidate.tool_reuse_eligible and cand.match.reusable_tools):
            continue
        reuses = [
            reuse for reuse in cand.match.reusable_tools
            if reuse.target_action_id not in claimed_targets
        ]
        if not reuses:
            continue
        source_ids = {reuse.source_action_id for reuse in reuses}
        results = [res for res in cand.match.salvageable_results if res.id in source_ids]
        claimed_targets.update(reuse.target_action_id for reuse in reuses)
        dispositions[cand.branch_id] = ap.Salvage(results=results, reuse_tool_result=reuses)

    for cand in candidates:
        if cand.branch_id in dispositions:
            continue
        details = cand.match.details if isinstance(cand.match.details, Mapping) else {}
        wait_target = details.get('target_action_id')
        if (
            not cand.is_finished
            and details.get('verification_running')
            and isinstance(wait_target, str)
            and wait_target not in claimed_targets
        ):
            claimed_targets.add(wait_target)
            dispositions[cand.branch_id] = ap.Wait()
        elif details.get('await_next'):
            dispositions[cand.branch_id] = ap.Yield()
        else:
            dispositions[cand.branch_id] = ap.Discard()

    return ap.Dispose(dispositions)
