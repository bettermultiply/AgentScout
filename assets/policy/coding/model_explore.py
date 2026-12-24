"""Standalone read-only model exploration policy.

Admits authority model_inference boundaries prior to file edits (and optionally
re-enters when the authority shifts back to reading untouched files), runs a
bounded read-only fast-model scout draft, and salvages novel untainted read-only
context back to the authority branch.
"""
from __future__ import annotations

from collections.abc import Mapping, Sequence
from posixpath import join, normpath
from typing import Any

import ascout_policy as ap
from ascout_policy.degradation import should_stop_degraded
from ascout_policy.guards import is_scratch_write, path_overlaps, workspace_shell_boundary
from ascout_policy.info_match import extract_info_set, is_readonly_action
from ascout_policy.readonly_salvage import ReadonlySalvageBatch, collect_readonly_salvage


def _normalize_path(path: str, workspace: str) -> str:
    is_dir = path.endswith('/')
    if workspace and not path.startswith('/'):
        normalized = normpath(join(workspace, path))
    else:
        normalized = normpath(path)
    if is_dir:
        return '/' if normalized == '/' else normalized.rstrip('/') + '/'
    return normalized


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


def _write_paths(record: ap.ActionWriteRecord, workspace: str) -> set[str]:
    return {
        _normalize_path(path, workspace)
        for path in record.published_paths if not is_scratch_write(path, workspace)
    }


def _entry_write_paths(
    entry: ap.ToolRecord,
    writes_by_action: Mapping[str, ap.ActionWriteRecord],
    workspace: str,
) -> tuple[bool, set[str]]:
    record = writes_by_action.get(entry.action_id)
    if record is not None:
        paths = _write_paths(record, workspace)
        return bool(paths) or record.truncated, paths

    if entry.tool_name in ('edit', 'write') and entry.status is ap.ActionStatus.SUCCEEDED:
        path = entry.arguments.get('path')
        if isinstance(path, str) and path and not is_scratch_write(path, workspace):
            return True, {_normalize_path(path, workspace)}
    return False, set()


def _is_read_shift(
    entry: ap.ToolRecord,
    reads_by_action: Mapping[str, ap.ActionReadRecord],
    written_paths: set[str],
    workspace: str,
) -> bool:
    if entry.status is not ap.ActionStatus.SUCCEEDED:
        return False
    if not _readonly_action(entry.tool_name, entry.arguments):
        return False

    record = reads_by_action.get(entry.action_id)
    if record is not None:
        for path in record.published_paths:
            if is_scratch_write(path, workspace):
                continue
            norm = _normalize_path(path, workspace)
            if not any(path_overlaps(norm, w) for w in written_paths):
                return True

    tool, args = entry.tool_name, entry.arguments
    if tool == 'read':
        path = args.get('path')
        return (
            isinstance(path, str)
            and bool(path)
            and not is_scratch_write(path, workspace)
            and not any(path_overlaps(_normalize_path(path, workspace), w) for w in written_paths)
        )
    if tool in ('grep', 'glob'):
        path = args.get('path')
        if not isinstance(path, str) or not path or path in ('.', './'):
            return True
        norm = _normalize_path(path, workspace)
        return not is_scratch_write(norm, workspace) and not any(path_overlaps(norm, w) for w in written_paths)
    if tool == 'bash':
        info = extract_info_set([{'name': 'bash', 'arguments': dict(args)}])
        if info.searches:
            return True
        for path in (*info.file_ranges.keys(), *info.tail_ranges.keys()):
            norm = _normalize_path(path, workspace)
            if not is_scratch_write(norm, workspace) and not any(path_overlaps(norm, w) for w in written_paths):
                return True
    return False


def admit(
    history: ap.History,
    action_writes: ap.ActionWrites,
    action_reads: ap.ActionReads,
    workspace: str,
    policy_config: Mapping[str, Any],
) -> bool:
    writes_by_action = {w.action_id: w for w in action_writes.by_action}
    visible_actions = {entry.action_id for entry in history}
    last_write_idx: int | None = None
    written_paths: set[str] = set()
    for action_id, record in writes_by_action.items():
        if action_id not in visible_actions:
            paths = _write_paths(record, workspace)
            if paths or record.truncated:
                last_write_idx = -1
                written_paths.update(paths)
    for idx, entry in enumerate(history):
        wrote, paths = _entry_write_paths(entry, writes_by_action, workspace)
        if wrote:
            last_write_idx = idx
            written_paths.update(paths)

    if last_write_idx is None:
        return True
    if not policy_config.get('reenter_on_read_shift', False):
        return False

    reads_by_action = {r.action_id: r for r in action_reads.by_action}
    return any(
        _is_read_shift(entry, reads_by_action, written_paths, workspace)
        for entry in history[last_write_idx + 1:]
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
    return ap.Effect.deny('readonly_model_explore')


def match(
    candidate: ap.CandidateFacts,
    candidate_results: Sequence[ap.ToolRecord],
    history: ap.History,
    authority_observations: Sequence[ap.ToolRecord],
    action_freshness: ap.ActionFreshness,
    workspace: str,
    policy_config: Mapping[str, Any],
) -> ap.Match:
    safe = collect_readonly_salvage(
        candidate_results=candidate_results,
        history=history,
        candidate=candidate,
        authority_observations=authority_observations,
        action_freshness=action_freshness,
        workspace=workspace,
        config=policy_config,
    )
    return ap.Match.incompatible({'salvage_count': len(safe)}, salvageable_results=safe)


def dispose(
    candidates: list[ap.DisposeCandidate], workspace: str, policy_config: Mapping[str, Any],
) -> ap.Dispose:
    batch = ReadonlySalvageBatch(workspace, policy_config.get('max_batch_chars', 16000))
    dispositions: dict[str, ap.Disposition] = {}
    for cand in candidates:
        safe = batch.select(cand, cand.match.salvageable_results)
        if not cand.is_finished:
            dispositions[cand.branch_id] = ap.Yield(results=safe)
        else:
            dispositions[cand.branch_id] = ap.Salvage(results=safe) if safe else ap.Discard()
    return ap.Dispose(dispositions)
