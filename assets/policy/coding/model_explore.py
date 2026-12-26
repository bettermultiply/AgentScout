"""Read-only model exploration when the authority discovers new code.

Optionally re-enters after edits when the latest turn explores untouched code.
Runs a bounded fast-model draft and salvages novel untainted context.
"""
from __future__ import annotations

from collections.abc import Mapping, Sequence
from posixpath import join, normpath
from typing import Any

import ascout_policy as ap
from ascout_policy.degradation import should_stop_degraded
from ascout_policy.guards import (
    is_scratch_write, is_workspace_write, path_overlaps, record_wrote_workspace, workspace_shell_boundary,
)
from ascout_policy.info_match import _coverage, extract_info_set, is_readonly_action
from ascout_policy.readonly_salvage import ReadonlySalvageBatch, collect_readonly_salvage
from ascout_policy.verification import _OUTPUT_TRUNCATION, tool_succeeded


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
        for path in record.published_paths if is_workspace_write(path, workspace)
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
        if is_workspace_write(path, workspace):
            return True, {_normalize_path(path, workspace)}
    return False, set()


def _latest_read_shift(
    history: ap.History,
    last_write_idx: int | None,
    reads_by_action: Mapping[str, ap.ActionReadRecord],
    written_paths: set[str],
    workspace: str,
) -> bool:
    turn_start = 0
    has_authority_tools = False
    for idx, entry in enumerate(history):
        if entry.source_branch_id is not None:
            continue
        if entry.tool_name and entry.status in (ap.ActionStatus.SUCCEEDED, ap.ActionStatus.FAILED):
            has_authority_tools = True
        elif entry.kind == 'model_inference' or entry.role == 'assistant':
            turn_start = idx + 1

    if not has_authority_tools:
        return False

    # Keep reads from before the last write as coverage, not as a reason to wake.
    latest_start = turn_start if last_write_idx is None else max(turn_start, last_write_idx + 1)

    def untouched(path: str, *, scope: bool = False) -> bool:
        if last_write_idx is None:
            return True
        normalized = _normalize_path(path, workspace)
        if scope and normalized.rstrip('/') == (workspace or '.').rstrip('/'):
            return True
        return not is_scratch_write(normalized, workspace) and not any(
            path_overlaps(normalized, written) or scope and written.startswith(normalized.rstrip('/') + '/')
            for written in written_paths
        )

    earlier, latest = [], []
    earlier_native, latest_native = [], []
    for idx, entry in enumerate(history):
        if (entry.source_branch_id is not None or entry.status is not ap.ActionStatus.SUCCEEDED
                or entry.is_error or not _readonly_action(entry.tool_name, entry.arguments)):
            continue
        args = dict(entry.arguments)
        if entry.tool_name in ('grep', 'glob'):
            # Native search arguments have no shell equivalent in the info parser.
            args['path'] = _normalize_path(args.get('path', '.'), workspace)
            if idx < latest_start:
                earlier_native.append((entry.tool_name, args))
            elif untouched(args['path'], scope=True):
                latest_native.append((entry.tool_name, args))
        else:
            call = {'name': entry.tool_name, 'arguments': args}
            if idx < latest_start:
                earlier.append(call)
            else:
                latest.append((entry.action_id, call))

    if any(call not in earlier_native for call in latest_native):
        return True
    if not latest:
        return False
    previous = extract_info_set(earlier, workspace=workspace)
    discovery = {'ls', 'find', 'rg_files'}
    for action_id, call in latest:
        current = extract_info_set([call], workspace=workspace)
        record = reads_by_action.get(action_id)
        # Standalone callers may provide published read paths in addition to arguments.
        read_untouched = record is not None and any(untouched(path) for path in record.published_paths)
        if not read_untouched:
            current.file_ranges = {path: ranges for path, ranges in current.file_ranges.items() if untouched(path)}
            current.tail_ranges = {path: ranges for path, ranges in current.tail_ranges.items() if untouched(path)}
        current.searches = {item for item in current.searches if all(untouched(p, scope=True) for p in item.scopes)}
        current.observations = {item for item in current.observations
                                if item[0] in discovery and untouched(item[1], scope=True)}
        current.limited = {fact for fact in current.limited if (
            all(untouched(p, scope=True) for p in fact[1].scopes) if fact[0] == 'search'
            else fact[1][0] in discovery and untouched(fact[1][1], scope=True)
        )}
        if any(ratio < 1 for ratio in _coverage(previous, current)):
            return True
    return False


def admit(
    history: ap.History,
    action_writes: ap.ActionWrites,
    workspace: str,
    policy_config: Mapping[str, Any],
    *,
    action_reads: ap.ActionReads | None = None,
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

    if last_write_idx is not None and not policy_config.get('reenter_on_read_shift', False):
        return False

    reads_by_action = {r.action_id: r for r in action_reads.by_action} if action_reads is not None else {}
    return _latest_read_shift(history, last_write_idx, reads_by_action, written_paths, workspace)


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
    policy_state: ap.PolicyState,
    authority_suffix: ap.AuthoritySuffix | None = None,
) -> ap.Match:
    if authority_suffix is not None and (
        record_wrote_workspace(authority_suffix.action_writes, workspace)
        or any(_entry_write_paths(entry, {}, workspace)[0] for entry in authority_suffix.completed_actions)
    ):
        return ap.Match.incompatible({'authority_already_edited': True})

    complete = {
        entry.action_id: entry for entry in candidate_results
        if tool_succeeded(entry) and _readonly_action(entry.tool_name, entry.arguments)
        and entry.output_text.strip() and not _OUTPUT_TRUNCATION.search(entry.output_text)
        and len(entry.output_text) < policy_config.get('max_notification_chars', 12000)
    }
    safe = collect_readonly_salvage(
        candidate_results=list(complete.values()),
        history=history,
        candidate=candidate,
        authority_observations=authority_observations,
        action_freshness=action_freshness,
        workspace=workspace,
        config=policy_config,
        policy_state=policy_state,
    )
    safe = [result for result in safe if result.notification.endswith('\n' + complete[result.id].output_text)
            and '\n... [truncated ' not in result.notification]
    return ap.Match.incompatible({'salvage_count': len(safe)}, salvageable_results=safe)


def dispose(
    candidates: list[ap.DisposeCandidate], workspace: str, policy_config: Mapping[str, Any],
) -> ap.Dispose:
    batch = ReadonlySalvageBatch(workspace, policy_config.get('max_batch_chars', 16000))
    dispositions: dict[str, ap.Disposition] = {}
    for cand in candidates:
        if (cand.match.details or {}).get('authority_already_edited'):
            dispositions[cand.branch_id] = ap.Discard()
            continue
        safe = batch.select(cand, cand.match.salvageable_results)
        if not cand.is_finished:
            dispositions[cand.branch_id] = ap.Yield(results=safe)
        else:
            dispositions[cand.branch_id] = ap.Salvage(results=safe) if safe else ap.Discard()
    return ap.Dispose(dispositions)
