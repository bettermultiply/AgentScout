"""Check the unmodified initial snapshot and report results without adopting the scout."""
from __future__ import annotations

import json
import re
from collections.abc import Sequence

from ascout_policy.repo_profile import RepoProfile
from ascout_policy.verification_matcher import CachedRun, DEFAULT_REGISTRY
import ascout_policy as ap
from ascout_policy.degradation import should_stop_degraded
from ascout_policy.guards import check_workspace_effect, last_turn_authority_tools, record_wrote_workspace
from ascout_policy.readonly_salvage import truncate_text
from ascout_policy.shell_parse import strip_ansi
from ascout_policy.verification import (
    _mutating_git_command,
    contains_verification,
    has_verification_stage,
    is_verification_command,
    is_workspace_mutation,
    is_workspace_shell_mutation,
    normalize_verification_command,
    verification_entry_outcome,
    verification_tail,
)

_BASELINE_MAX_CHARS = 12000
def _profile_tests(workspace: str, history: Sequence[ap.ToolRecord]) -> str:
    try:
        profile = RepoProfile.load(workspace)
    except (OSError, ValueError, RuntimeError):
        return ''
    changed = [str(path) for entry in history for path in (
        (getattr(entry, 'arguments', {}) or {}).get('path'),)
               if isinstance(path, str)]
    profile.index.update(changed_paths=changed)
    tests = profile.index.affected_tests(changed)
    if not tests:
        return ''
    return '\nIndexed affected tests:\n' + '\n'.join(f'- {item.path}' for item in tests)

_TEST_FAILURE = re.compile(
    r'^(?:(?:FAILED|ERROR)[ \t]+\S+|(?:FAIL|ERROR):[ \t]+\S+)'
    r'|\b[1-9]\d*\s+(?:failed|errors?)\b', re.M,
)


def _masked_verification_failure(entry: ap.ToolRecord) -> bool:
    cmd = entry.arguments.get('command')
    return (
        entry.tool_name == 'bash'
        and entry.status in (ap.ActionStatus.SUCCEEDED, ap.ActionStatus.FAILED)
        and isinstance(cmd, str)
        and bool(_TEST_FAILURE.search(strip_ansi(entry.output_text)))
        and not _mutating_git_command(cmd)
        and (is_verification_command(cmd) or contains_verification(cmd))
    )


def _failing_check_key(cmd: str) -> str:
    tail = verification_tail(cmd) or cmd
    normalized = normalize_verification_command(tail)
    if normalized is None:
        return ' '.join(tail.split())
    return json.dumps(normalized, default=sorted, separators=(',', ':'))


def _baseline_trigger(
    user_task: ap.UserTask,
    policy_state: ap.PolicyState,
    history: ap.History,
    action_writes: ap.ActionWrites,
    workspace: str,
) -> tuple[dict[str, int | list[str]], tuple[ap.ToolRecord, int] | None] | None:
    writes_by_action = {w.action_id: w for w in action_writes.by_action}
    if not any(record_wrote_workspace(writes_by_action.get(entry.action_id), workspace) for entry in reversed(history)):
        return None
    prompt_count = len(user_task.prompts)
    checked = (policy_state.get('baseline_checked_keys', [])
               if policy_state.get('baseline_checked_prompt_count') == prompt_count else [])
    if checked is not None:
        last_turn = [entry for entry in last_turn_authority_tools(history) if entry.tool_name == 'bash']
        if not any(_mutating_git_command(entry.arguments.get('command')) for entry in last_turn):
            for entry in last_turn:
                code = verification_entry_outcome(entry, compound=True)
                if code is None and _masked_verification_failure(entry):
                    code = 1
                if code is not None and 1 <= code < 126:
                    cmd = entry.arguments['command']
                    key = _failing_check_key(cmd)
                    if key not in checked:
                        return {
                            'baseline_checked_prompt_count': prompt_count,
                            'baseline_checked_keys': [*checked, key],
                        }, (entry, code)
                    break  # Only the most recent qualifying failure can trigger.
    if policy_state.get('baseline_prompt_count') != prompt_count and not any(
        entry.source_branch_id is None
        and (verification_entry_outcome(entry, compound=True) is not None or _masked_verification_failure(entry))
        for entry in history
    ):
        return {'baseline_prompt_count': prompt_count}, None
    return None


def admit(
    user_task: ap.UserTask,
    policy_state: ap.PolicyState,
    history: ap.History,
    action_writes: ap.ActionWrites,
    workspace: str,
) -> bool:
    return _baseline_trigger(user_task, policy_state, history, action_writes, workspace) is not None


def predict(
    user_task: ap.UserTask,
    policy_state: ap.PolicyState,
    history: ap.History,
    action_writes: ap.ActionWrites,
    workspace: str,
) -> ap.WithState[ap.PredictBatch]:
    trigger = _baseline_trigger(user_task, policy_state, history, action_writes, workspace)
    if trigger is None:
        return ap.WithState(ap.PredictBatch([]), {})
    patch, failure = trigger
    guidance = None
    if failure is not None:
        entry, code = failure
        cmd = entry.arguments['command']
        output_tail = strip_ansi(entry.output_text)[-1200:]
        guidance = (
            'Run the exact failing verification command on this unmodified initial snapshot '
            'to determine whether the failure was already present. If the failing test is newly '
            'added and absent here, run the relevant existing test target instead. '
            'Never run the entire repository test suite (e.g. `pytest tests/`); if the failing '
            'command ran a broad directory, run only the specific failing test file(s) or node ID(s) '
            'shown in the output tail. Do not modify repository files.\n\n'
            f'Command: {cmd}\nObserved verification exit code: {code}\nOutput tail:\n{output_tail}'
        )
        guidance += _profile_tests(workspace, history)

    return ap.WithState(ap.PredictBatch([
        ap.Proposal(
            base_chance_id='initial',
            provenance=ap.Provenance(source='rule', label='baseline_verification'),
            candidate_guidance=guidance,
        )
    ]), patch)


def effect(effect: ap.EffectAction) -> ap.Effect:
    if effect.tool in ('edit', 'write') or (
        effect.tool == 'bash' and _mutating_git_command(effect.arguments.get('command'))
    ):
        return ap.Effect.deny('baseline_requires_unmodified_workspace')
    return check_workspace_effect(effect)


def extent(
    progress: ap.Progress,
    result_facts: ap.ResultFacts,
    semantic_facts: ap.SemanticFacts,
) -> ap.Extent:
    completed = result_facts.completed_tools
    if progress.phase is ap.Phase.TOOL_EXECUTION:
        name = semantic_facts.next_action_name
        cmd = semantic_facts.arguments.get('command')
        if name in ('edit', 'write') or (name == 'bash' and (
            _mutating_git_command(cmd) or (is_workspace_shell_mutation(cmd) and not (
                has_verification_stage(cmd) or (isinstance(cmd, str) and contains_verification(cmd))
            ))
        )):
            return ap.Extent.STOP
    if progress.phase is ap.Phase.MODEL_INFERENCE and any(
        verification_entry_outcome(item, compound=True) is not None for item in completed
    ):
        return ap.Extent.STOP
    if completed and should_stop_degraded(completed, semantic_facts.next_action)[0]:
        return ap.Extent.STOP
    return ap.Extent.CONTINUE


def _baseline_salvage(
    candidate_results: Sequence[ap.ToolRecord], action_writes: ap.ActionWrites | None, workspace: str,
) -> list[ap.DeliveredResult]:
    writes_by_action = {w.action_id: w for w in action_writes.by_action} if action_writes else {}
    selected = []
    for item in candidate_results:
        if is_workspace_mutation(item, workspace, record=writes_by_action.get(item.action_id)):
            break
        if (code := verification_entry_outcome(item, compound=True)) is not None:
            selected.append((item, code))
    if not selected:
        return []
    source_runs = [CachedRun(item.arguments['command'], strip_ansi(item.output_text), code)
                   for item, code in selected]
    replay = DEFAULT_REGISTRY.match(source_runs, selected[0][0].arguments['command'], workspace)
    sections = [
        'Initial baseline verification (ran in an isolated unmodified initial-repository snapshot; '
        'does not reflect your edits):'
    ]
    if replay is not None:
        sections.append(f'Replay plan: {replay.command}')
    for item, code in selected:
        cmd = item.arguments['command']
        output = strip_ansi(item.output_text)
        sections.append(f'Command: {cmd}\nExit code: {code}\nOutput:\n{output}')
    notice = truncate_text('\n\n'.join(sections), _BASELINE_MAX_CHARS)
    return [ap.DeliveredResult(id=f'baseline_verification:{selected[0][0].action_id}', notification=notice, files=())]


def match(
    candidate_results: Sequence[ap.ToolRecord], action_writes: ap.ActionWrites | None = None, workspace: str = '',
) -> ap.Match:
    salvageable = _baseline_salvage(candidate_results, action_writes, workspace)
    return ap.Match.incompatible(
        {'has_baseline_verification': bool(salvageable)},
        salvageable_results=salvageable,
    )


def dispose(candidates: list[ap.DisposeCandidate]) -> ap.Dispose:
    seen: set[str] = set()
    dispositions: dict[str, ap.Disposition] = {}
    for cand in candidates:
        results = [
            res for res in cand.match.salvageable_results
            if not (res.notification in seen or seen.add(res.notification))
        ]
        if results:
            dispositions[cand.branch_id] = ap.Salvage(results=results)
        else:
            dispositions[cand.branch_id] = ap.Discard() if cand.is_finished else ap.Yield()
    return ap.Dispose(dispositions)
