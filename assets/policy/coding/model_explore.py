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
from ascout_policy.guards import is_scratch_write, is_workspace_write, path_overlaps, workspace_shell_boundary
from ascout_policy.info_match import _coverage, extract_info_set, is_readonly_action
from ascout_policy.verification import is_workspace_mutation
from ascout_policy.readonly_salvage import ReadonlySalvageBatch, _format_salvage, collect_readonly_salvage
from sandbox_trial import sandbox_trial_effect, sandbox_trial_extent, sandbox_trial_verification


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
        return last_write_idx is None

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


def effect(effect: ap.EffectAction) -> ap.Effect:
    return sandbox_trial_effect(effect)


def _has_workspace_write(candidate_results, workspace: str) -> bool:
    return any(is_workspace_mutation(entry, workspace) for entry in candidate_results)


def extent(
    result_facts: ap.ResultFacts,
    semantic_facts: ap.SemanticFacts,
    action_writes: ap.ActionWrites,
    branch: ap.BranchView,
    parent_policy_state: ap.PolicyState,
) -> ap.Extent:
    if parent_policy_state.get(f'model_explore:{branch.branch_id}') == 'acceptance':
        # The normal step limit still bounds the new turn; trial evidence cannot stop it.
        return ap.Extent.CONTINUE
    if _has_workspace_write(result_facts.completed_tools, semantic_facts.workspace):
        return sandbox_trial_extent(
            ap.Progress._from_raw({}), result_facts, semantic_facts, action_writes,
        )
    completed = list(result_facts.completed_tools)
    if completed and should_stop_degraded(completed, semantic_facts.next_action)[0]:
        return ap.Extent.STOP
    return ap.Extent.CONTINUE


def _authority_deliveries(
    authority_observations: Sequence[ap.ToolRecord], workspace: str, policy_state: ap.PolicyState,
) -> list[ap.DeliveredResult]:
    entries = [
        {'action_id': entry.action_id, 'tool_name': entry.tool_name, 'arguments': dict(entry.arguments),
         'output': entry.output_text, 'content': entry.output_text,}
        for entry in authority_observations
        if entry.tool_name and _readonly_action(entry.tool_name, entry.arguments)
    ]
    return _format_salvage(entries, {}, set())


def _delivery_dicts(values: Sequence[ap.DeliveredResult]) -> list[dict[str, object]]:
    return [value.to_dict() for value in values]



def _authority_wrote(
    authority_suffix: ap.AuthoritySuffix, history: Sequence[ap.ToolRecord], workspace: str,
) -> bool:
    if authority_suffix.action_writes is not None and (
        authority_suffix.action_writes.paths or authority_suffix.action_writes.truncated
    ):
        return True
    return any(
        entry.source_branch_id is None and is_workspace_mutation(entry, workspace)
        for entry in (*history, *authority_suffix.completed_actions)
    )


def _last_verdict(candidate_results: Sequence[ap.ToolRecord]) -> tuple[str | None, str]:
    for entry in reversed(candidate_results):
        if entry.kind == 'model_inference' or entry.tool_name is None:
            text = entry.output_text or entry.content
            if 'VERDICT: PASS' in text:
                return 'PASS', text
            if 'VERDICT: FAIL' in text:
                return 'FAIL', text
    return None, ''


def _failure_notice(text: str) -> ap.DeliveredResult:
    fields = []
    for name in ('CHANGE:', 'CHECK:', 'RULED_OUT:'):
        line = next((line.strip() for line in text.splitlines() if line.strip().startswith(name)), '')
        if line:
            fields.append(line)
    return ap.DeliveredResult(
        id='model_explore:verification-fail',
        notification='\n'.join(fields) or 'VERDICT: FAIL\nCHECK: acceptance output omitted required facts',
        files=(),
    )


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
    action_writes: ap.ActionWrites | None = None,
    authority: ap.CandidateFacts | None = None,
) -> ap.Match:
    authority_suffix = authority_suffix or ap.AuthoritySuffix._from_raw({})
    action_writes = action_writes or ap.ActionWrites()
    authority = authority or candidate
    candidate_has_write = bool(action_writes.paths or action_writes.truncated) or _has_workspace_write(candidate_results, workspace)
    authority_wrote = _authority_wrote(authority_suffix, history, workspace)
    phase = policy_state.get(f'model_explore:{candidate.branch.branch_id}', 'explore')
    extra_writes = False
    trial_last = policy_state.get(f'model_explore:{candidate.branch.branch_id}:trial_last_action')
    if trial_last is not None:
        after_trial = False
        writes_by_action = {record.action_id: record for record in action_writes.by_action}
        for entry in candidate_results:
            if after_trial:
                record = writes_by_action.get(entry.action_id)
                if record is not None:
                    extra_writes = record.truncated or any(
                        is_workspace_write(path, workspace) for path in record.published_paths
                    )
                else:
                    extra_writes = is_workspace_mutation(entry, workspace)
                if extra_writes:
                    break
            if entry.action_id == trial_last:
                after_trial = True
    candidate_wrote = extra_writes if phase == 'acceptance' else candidate_has_write
    authority_results = () if candidate_wrote or authority_wrote or phase == 'acceptance' else tuple(
        _authority_deliveries(authority_observations, workspace, policy_state)
    )
    if phase == 'acceptance' or (candidate.model and authority.model and candidate.model == authority.model):
        verdict, text = _last_verdict(candidate_results)
        extra_writes = candidate_wrote and phase == 'acceptance'
        if verdict == 'PASS' and not extra_writes:
            return ap.Match.compatible({'authority_results': _delivery_dicts(authority_results), 'authority_model': authority.model})
        if verdict == 'FAIL' and not extra_writes:
            failure = _failure_notice(text)
            return ap.Match.incompatible(
                {'authority_results': _delivery_dicts(authority_results), 'verification_fail': True},
                salvageable_results=[failure],
            )
        return ap.Match.incompatible({'authority_results': _delivery_dicts(authority_results)})
    if candidate_wrote:
        trial = sandbox_trial_verification(candidate_results, action_writes, workspace)
        details = dict(trial.details or {})
        details['authority_results'] = _delivery_dicts(authority_results)
        details['authority_model'] = policy_config.get('authority_model') or authority.model
        return ap.Match(trial.verdict, reusable_tools=trial.reusable_tools,
                        salvageable_results=trial.salvageable_results, details=details)
    safe = [] if authority_wrote else collect_readonly_salvage(
        candidate_results=candidate_results, history=history, candidate=candidate,
        authority_observations=authority_observations, action_freshness=action_freshness,
        workspace=workspace, config=policy_config, policy_state=policy_state,
    )
    return ap.Match.incompatible(
        {'salvage_count': len(safe), 'authority_results': _delivery_dicts(authority_results),
         'authority_wrote': authority_wrote},
        salvageable_results=safe,
    )



def dispose(
    candidates: list[ap.DisposeCandidate], workspace: str, policy_config: Mapping[str, Any],
    policy_state: ap.PolicyState | None = None,
    user_task: ap.UserTask = ap.UserTask(()),
) -> ap.WithState[ap.Dispose]:
    updates: dict[str, Any] = {}
    policy_state = policy_state or {}
    batch = ReadonlySalvageBatch(workspace, policy_config.get('max_batch_chars', 16000))
    dispositions: dict[str, ap.Disposition] = {}
    authority_model = str(policy_config.get('authority_model') or '')
    for cand in candidates:
        safe = batch.select(cand, cand.match.salvageable_results)
        details = cand.match.details or {}
        authority_model_for_branch = str(details.get('authority_model') or authority_model)
        phase_key = f'model_explore:{cand.branch_id}'
        phase = policy_state.get(phase_key, updates.get(phase_key, 'explore'))
        if phase_key in updates:
            phase = updates[phase_key]
        authority_results = tuple(
            ap.DeliveredResult(id=str(item['id']), notification=str(item['notification']),
                files=tuple(item['files']) if item.get('files') is not None else None)
            for item in details.get('authority_results', ())
        )
        if cand.match.verdict is ap.MatchVerdict.COMPATIBLE:
            dispositions[cand.branch_id] = ap.Promote(notification='Independent verification passed.')
            continue
        verified_pass = bool(details.get('verified_pass'))
        branch = cand.candidate.branch
        stopped = (
            branch.status is ap.BranchStatusKind.BLOCKED and branch.blocked_reason is ap.BlockedReason.EXTENT_REACHED
            or (branch.status is ap.BranchStatusKind.FINISHED or (branch.status is None and cand.is_finished))
            and not branch.execution_state.get('turn_active', False)
        )
        if stopped and verified_pass and phase != 'acceptance':
            updates[phase_key] = 'acceptance'
            updates[f'{phase_key}:trial_last_action'] = (
                cand.candidate_results[-1].action_id if cand.candidate_results else ''
            )
            target = authority_model_for_branch or cand.candidate.model
            dispositions[cand.branch_id] = ap.Yield(
                model=target or None,
                thinking=str(policy_config.get('acceptance_thinking') or 'medium'),
                candidate_guidance=(
                    'Perform independent acceptance only. Do not edit files or add tests.\n'
                    + ('Original task:\n' + '\n\n'.join(user_task.prompts) + '\n\n' if user_task.prompts else '')
                    + 'First inspect the complete git diff and check every requirement and boundary condition '
                    'from the original task description. Search for other callers of the changed symbols '
                    'and for related tests. Run read-only checks for those paths as well as the direct fix; '
                    'do not pass a fix that misses an edge case or causes a regression in another caller.\n'
                    'Output exactly VERDICT: PASS or VERDICT: FAIL. For FAIL, output exactly three short facts:\n'
                    'CHANGE: what change was tried\nCHECK: which objective check failed\n'
                    'RULED_OUT: which direction was ruled out'
                ), authority_results=authority_results, survive_promotion=True,
            )
        elif verified_pass and not stopped:
            dispositions[cand.branch_id] = ap.Yield(survive_promotion=True)
        elif details.get('verification_fail'):
            dispositions[cand.branch_id] = ap.Salvage(results=safe)
        elif not cand.is_finished:
            dispositions[cand.branch_id] = ap.Yield(results=safe, authority_results=authority_results, survive_promotion=True)
        else:
            dispositions[cand.branch_id] = ap.Salvage(results=safe) if safe else ap.Discard()
    return ap.WithState(ap.Dispose(dispositions), updates)
