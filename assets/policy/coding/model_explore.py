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
from ascout_policy.verification import is_workspace_mutation, is_workspace_shell_mutation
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


def effect(effect: ap.EffectAction, policy_state: ap.PolicyState) -> ap.Effect | ap.WithState[ap.Effect]:
    if policy_state.get('phase') != 'acceptance':
        return sandbox_trial_effect(effect)
    if not _readonly_action(effect.tool, effect.arguments):
        return ap.Effect.deny('acceptance_readonly_only')
    calls = policy_state.get('acceptance_tool_calls', 0)
    if calls >= 2:
        return ap.Effect.deny('acceptance_tool_limit')
    return ap.WithState(ap.Effect.allow(), {'acceptance_tool_calls': calls + 1})


def _has_workspace_write(candidate_results, workspace: str) -> bool:
    return any(is_workspace_mutation(entry, workspace) for entry in candidate_results)


def extent(
    result_facts: ap.ResultFacts,
    semantic_facts: ap.SemanticFacts,
    action_writes: ap.ActionWrites,
    policy_state: ap.PolicyState,
) -> ap.Extent:
    if policy_state.get('phase') == 'acceptance':
        # The normal step limit still bounds the new turn; trial evidence cannot stop it.
        return ap.Extent.CONTINUE
    if action_writes.paths or action_writes.truncated or _has_workspace_write(result_facts.completed_tools, semantic_facts.workspace):
        return sandbox_trial_extent(result_facts, semantic_facts, action_writes)
    completed = list(result_facts.completed_tools)
    if completed and should_stop_degraded(completed, semantic_facts.next_action)[0]:
        return ap.Extent.STOP
    return ap.Extent.CONTINUE


def _authority_deliveries(
    authority_observations: Sequence[ap.ToolRecord], config: Mapping[str, Any],
) -> list[ap.DeliveredResult]:
    entries = [
        {'action_id': entry.action_id, 'tool_name': entry.tool_name, 'arguments': dict(entry.arguments),
         'output': entry.output_text, 'content': entry.output_text}
        for entry in authority_observations
        if entry.source_branch_id is None and _readonly_action(entry.tool_name, entry.arguments)
    ]
    return _format_salvage(entries, config, set())


def _authority_about_to_write(authority: ap.CandidateFacts | None) -> bool:
    return authority is not None and any(
        call.get('name') in ('edit', 'write') or call.get('name') == 'bash'
        and is_workspace_shell_mutation((call.get('arguments') or {}).get('command'))
        for call in authority.tool_calls
    )

def _authority_wrote(
    authority_suffix: ap.AuthoritySuffix, history: Sequence[ap.ToolRecord], workspace: str,
) -> bool:
    if authority_suffix.action_writes is not None and (
        authority_suffix.action_writes.truncated
        or any(is_workspace_write(path, workspace) for path in authority_suffix.action_writes.paths)
    ):
        return True
    return any(
        entry.source_branch_id is None and is_workspace_mutation(entry, workspace)
        for entry in (*history, *authority_suffix.completed_actions)
    )


def _last_verdict(candidate_results: Sequence[ap.ToolRecord]) -> tuple[str | None, ap.ToolRecord | None]:
    for entry in reversed(candidate_results):
        if entry.kind == 'model_inference':
            for line in reversed((entry.output_text or entry.content).splitlines()):
                line = line.strip().strip('*').strip()
                for verdict in ('PASS', 'FAIL'):
                    if line.startswith(f'VERDICT: {verdict}'):
                        return verdict, entry
            break
    return None, None


def _failure_notice(entry: ap.ToolRecord) -> ap.DeliveredResult:
    fields = dict.fromkeys(('CHANGE:', 'CHECK:', 'RULED_OUT:'))
    for line in (entry.output_text or entry.content).splitlines():
        line = line.strip()
        if line.startswith('**'):
            line = line[2:].removesuffix('**').strip()
        label, colon, value = line.partition(':')
        name = label + colon
        if name in fields and fields[name] is None:
            fields[name] = f'{name} {value.removeprefix("**").strip()}'.rstrip()
    return ap.DeliveredResult(
        id=f'model_explore:{entry.action_id}',
        notification='\n'.join(line or f'{name} not stated' for name, line in fields.items()), files=(),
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
    phase = candidate.branch.policy_state.get('phase', 'explore')
    if phase == 'acceptance':
        if candidate.branch.execution_state.get('turn_active', False):
            # No final verdict yet; dispose keeps the running branch alive.
            return ap.Match.incompatible()
        verdict, answer = _last_verdict(candidate_results)
        if verdict == 'PASS':
            return ap.Match.compatible()
        if verdict == 'FAIL' and answer is not None:
            return ap.Match.incompatible({'verification_fail': True}, salvageable_results=[_failure_notice(answer)])
        return ap.Match.incompatible()
    if action_writes.paths or action_writes.truncated or _has_workspace_write(candidate_results, workspace):
        return ap.Match.incompatible({
            'verified_pass': sandbox_trial_verification(candidate_results, action_writes, workspace),
            'authority_model': authority.model if authority is not None else None,
        })
    if (_authority_about_to_write(authority) or _authority_wrote(authority_suffix, (*history, *authority_observations), workspace)):
        return ap.Match.incompatible({'authority_wrote': True})
    safe = collect_readonly_salvage(
        candidate_results=candidate_results, history=history, candidate=candidate,
        authority_observations=authority_observations, action_freshness=action_freshness,
        workspace=workspace, config=policy_config, policy_state=policy_state,
    )
    return ap.Match.incompatible(salvageable_results=safe)



def dispose(
    candidates: list[ap.DisposeCandidate], workspace: str, policy_config: Mapping[str, Any],
    authority_observations: Sequence[ap.ToolRecord] = (),
    user_task: ap.UserTask = ap.UserTask(()),
) -> ap.Dispose:
    batch = ReadonlySalvageBatch(workspace, policy_config.get('max_batch_chars', 16000))
    dispositions: dict[str, ap.Disposition] = {}
    authority_model = str(policy_config.get('authority_model') or '')
    for cand in candidates:
        safe = batch.select(cand, cand.match.salvageable_results)
        details = cand.match.details or {}
        branch = cand.candidate.branch
        phase = branch.policy_state.get('phase', 'explore')
        if cand.match.verdict is ap.MatchVerdict.COMPATIBLE:
            dispositions[cand.branch_id] = ap.Promote(notification='Independent verification passed.')
            continue
        verified_pass = bool(details.get('verified_pass'))
        stopped = (
            branch.status is ap.BranchStatusKind.BLOCKED and branch.blocked_reason is ap.BlockedReason.EXTENT_REACHED
            or branch.status is ap.BranchStatusKind.FINISHED and not branch.execution_state.get('turn_active', False)
        )
        if stopped and verified_pass and phase != 'acceptance':
            target = authority_model or details.get('authority_model') or cand.candidate.model
            dispositions[cand.branch_id] = ap.Yield(
                model=target or None,
                thinking=str(policy_config.get('acceptance_thinking') or 'medium'),
                candidate_guidance=(
                    'Perform a brief independent acceptance review.\n\n'
                    + ('Original task:\n' + '\n\n'.join(user_task.prompts) + '\n\n' if user_task.prompts else '')
                    + 'Review the edits, test results, and any attached authority findings against the original task. '
                    'Check for missed sibling code paths, parallel implementations, or related callers of the same bug or pattern.\n'
                    'If no concrete doubt remains, output VERDICT: PASS immediately without tools. '
                    'If you suspect a missed sibling site, caller, or edge case, you may run at most 2 quick read-only checks '
                    '(read, grep, glob, or read-only bash). Do not edit files or run tests.\n'
                    'Output VERDICT: FAIL only if you identify a concrete defect, missed requirement, or regression. '
                    'Do not fail solely because broader test suites were not run, no regression test file was added, '
                    'or docs/release notes were not updated (unless explicitly requested).\n\n'
                    'Be concise. Output VERDICT: PASS or VERDICT: FAIL on its own line. For FAIL, also output exactly three short facts:\n'
                    'CHANGE: what change was tried\nCHECK: what concrete defect, missed requirement, or regression was found\n'
                    'RULED_OUT: which direction or assumption was ruled out'
                ),
                authority_results=_authority_deliveries(authority_observations, policy_config),
                candidate_policy_state={'phase': 'acceptance', 'acceptance_tool_calls': 0},
                survive_promotion=True,
            )
        elif verified_pass and not stopped:
            dispositions[cand.branch_id] = ap.Yield(survive_promotion=True)
        elif details.get('verification_fail'):
            dispositions[cand.branch_id] = ap.Salvage(results=safe)
        elif not cand.is_finished:
            authority_results = ()
            if phase != 'acceptance' and 'verified_pass' not in details and not details.get('authority_wrote'):
                authority_results = _authority_deliveries(authority_observations, policy_config)
            dispositions[cand.branch_id] = ap.Yield(results=safe, authority_results=authority_results, survive_promotion=True)
        else:
            dispositions[cand.branch_id] = ap.Salvage(results=safe) if safe else ap.Discard()
    return ap.Dispose(dispositions)
