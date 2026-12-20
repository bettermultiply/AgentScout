"""Standalone read-only handoff policy.

Lazily admits the authority branch after its first pure read-only tool turn,
runs a short fast-model read-only scout draft (blocking any non-readonly
effect), and promotes the scout's exploration context back to the authority
branch.
"""
from __future__ import annotations

from collections.abc import Mapping, Sequence
from typing import Any

import ascout_policy as ap
from ascout_policy.degradation import should_stop_degraded
from ascout_policy.guards import workspace_shell_boundary
from ascout_policy.info_match import is_readonly_action

_HANDOFF_NOTE = (
    'The preceding read-only exploration steps were executed by a fast scout model and may be incomplete. '
    'Independently verify all affected source files, domains, and tests before deciding on edits or finishing.'
)


def _readonly_action(tool: str | None, arguments: Mapping[str, Any]) -> bool:
    if tool in ('grep', 'glob'):
        path = arguments.get('path', '.')
        return isinstance(path, str) and '..' not in path.split('/')
    if tool == 'read':
        path = arguments.get('path', '.')
        return isinstance(path, str) and '..' not in path.split('/') and is_readonly_action(tool, dict(arguments))
    if tool == 'bash':
        command = arguments.get('command')
        return (
            isinstance(command, str)
            and bool(command.strip())
            and is_readonly_action(tool, dict(arguments))
            and workspace_shell_boundary(command)
        )
    return False


def admit(branch: ap.BranchView) -> bool:
    if branch.is_candidate or branch.steps_completed != 1:
        return False
    tools = [
        (entry.tool_name, entry.arguments)
        for entry in branch.recent_actions
        if entry.kind == 'tool_execution'
    ]
    return (
        bool(tools)
        and all(
            sum(totals.values()) <= sum(name == tool for name, _ in tools)
            for tool, totals in branch.tool_counts.items()
        )
        and all(_readonly_action(tool, arguments) for tool, arguments in tools)
    )


def extent(
    result_facts: ap.ResultFacts,
    semantic_facts: ap.SemanticFacts,
) -> ap.Extent:
    completed = list(result_facts.completed_tools)
    if completed and should_stop_degraded(completed, semantic_facts.next_action)[0]:
        return ap.Extent.STOP
    return ap.Extent.CONTINUE


def effect(effect: ap.EffectAction) -> ap.Effect:
    if _readonly_action(effect.tool, effect.arguments):
        return ap.Effect.allow()
    return ap.Effect.block('readonly_handoff')


def match(
    candidate: ap.CandidateFacts,
    candidate_results: Sequence[ap.ToolRecord],
) -> ap.Match:
    branch = candidate.branch
    stopped = (
        branch.status is ap.BranchStatusKind.BLOCKED
        and branch.blocked_reason in (ap.BlockedReason.EXTENT_REACHED, ap.BlockedReason.EFFECT_GATE)
    )
    failed = any(
        entry.kind == 'model_inference' and entry.status is ap.ActionStatus.FAILED
        for entry in candidate_results
    )
    if not stopped or failed:
        return ap.Match.incompatible({'stopped': stopped, 'failed': failed})
    for entry in candidate_results:
        ok = (
            entry.status is ap.ActionStatus.SUCCEEDED
            and entry.is_error is not True
            and (not isinstance(entry.result, Mapping) or entry.result.get('is_error') is not True)
        )
        if ok and _readonly_action(entry.tool_name, entry.arguments):
            return ap.Match.compatible({'readonly_handoff': True})
    return ap.Match.incompatible({'has_readonly_results': False})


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
            cand.branch_id: (
                ap.Promote(notification=_HANDOFF_NOTE)
                if cand.branch_id == winner.branch_id
                else ap.Discard()
            )
            for cand in candidates
        })
    return ap.Dispose({
        cand.branch_id: ap.Discard() if cand.is_finished else ap.Wait()
        for cand in candidates
    })
