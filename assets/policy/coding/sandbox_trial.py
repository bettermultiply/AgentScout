"""Run an isolated repair trial and return a reference, never a promotion."""
from __future__ import annotations

from collections.abc import Mapping, Sequence
from posixpath import isabs, normpath, relpath

import ascout_policy as ap
from ascout_policy.degradation import should_stop_degraded
from ascout_policy.guards import check_workspace_effect, is_scratch_write
from ascout_policy.readonly_salvage import truncate_text
from ascout_policy.shell_parse import split_shell_commands
from ascout_policy.verification import verification_entry_outcome, verification_outcome, verification_tail

_TRIAL_MAX_CHARS = 3000


def sandbox_trial_admit(
    user_task: ap.UserTask,
    policy_state: ap.PolicyState,
    branch: ap.BranchView,
    runtime: ap.RuntimeView,
    history: ap.History,
    action_writes: ap.ActionWrites,
    workspace: str,
) -> bool:
    if branch.is_candidate or not user_task.prompts:
        return False
    if 'filesystem' not in runtime.capabilities.get('backends', ()):
        return False
    if policy_state.get('sandbox_trial_prompt_count') == len(user_task.prompts):
        return False
    if any(entry.source_branch_id is None and entry.tool_name for entry in history):
        return False
    return not any(
        _wrote_workspace(write.published_paths, write.truncated, workspace)
        for write in action_writes.by_action
    )


def sandbox_trial_predict(user_task: ap.UserTask) -> ap.WithState[ap.PredictBatch]:
    proposal = ap.Proposal(provenance=ap.Provenance(source='rule', label='sandbox_trial'))
    return ap.WithState(ap.PredictBatch([proposal]), {'sandbox_trial_prompt_count': len(user_task.prompts)})


def _git_diff(entry: ap.ToolRecord) -> bool:
    if entry.tool_name != 'bash':
        return False
    commands = split_shell_commands(str(entry.arguments.get('command') or ''))
    if not commands or commands[-1].source.split()[:2] != ['git', 'diff']:
        return False
    if any(len(command.lines) != 1 or '\n' in command.source for command in commands):
        return False
    return all(command.source.split()[:1] == ['cd'] for command in commands[:-1])


def _workspace_write(path: str, workspace: str) -> bool:
    if isabs(path) and isabs(workspace):
        relative = relpath(path, workspace)
        if relative == '..' or relative.startswith('../'):
            return False
    return not is_scratch_write(path, workspace)


def _wrote_workspace(paths: Sequence[str], truncated: bool, workspace: str) -> bool:
    return truncated or any(_workspace_write(path, workspace) for path in paths)


def _entry_mutated(
    entry: ap.ToolRecord, writes_by_action: Mapping[str, ap.ActionWriteRecord], workspace: str,
) -> tuple[bool, tuple[str, ...]]:
    record = writes_by_action.get(entry.action_id)
    if record is not None:
        paths = tuple(path for path in record.published_paths if _workspace_write(path, workspace))
        return record.truncated or bool(paths), paths
    if entry.tool_name in ('edit', 'write') and entry.status is ap.ActionStatus.SUCCEEDED:
        path = entry.arguments.get('path')
        if isinstance(path, str) and path and _workspace_write(path, workspace):
            return True, (path,)
    return False, ()


def _verification_outcome(entry: ap.ToolRecord) -> int | None:
    if entry.tool_name != 'bash' or entry.status not in (ap.ActionStatus.SUCCEEDED, ap.ActionStatus.FAILED):
        return None
    code = verification_entry_outcome(entry)
    if code is not None:
        return code
    result = entry.result if isinstance(entry.result, Mapping) and entry.result else {'exit_code': entry.exit_code}
    return verification_outcome(entry.arguments.get('command'), result, compound=True)


def sandbox_trial_extent(
    progress: ap.Progress, result_facts: ap.ResultFacts, semantic_facts: ap.SemanticFacts,
    action_writes: ap.ActionWrites,
) -> ap.Extent:
    completed = result_facts.completed_tools
    writes_by_action = {write.action_id: write for write in action_writes.by_action}
    last_edit = next(
        (i for i in reversed(range(len(completed)))
         if _entry_mutated(completed[i], writes_by_action, semantic_facts.workspace)[0]),
        -1,
    )
    since_edit = completed[last_edit + 1:]
    if since_edit and should_stop_degraded(since_edit, semantic_facts.next_action, max_consecutive_errors=4)[0]:
        return ap.Extent.STOP

    if last_edit >= 0:
        for i, entry in enumerate(since_edit):
            if _verification_outcome(entry) != 0:
                continue
            # After the first pass, allow at most one follow-up action to capture the diff.
            if len(since_edit) > i + 2 or any(_git_diff(step) for step in since_edit[i + 1:]):
                return ap.Extent.STOP
            break
    return ap.Extent.CONTINUE


def sandbox_trial_effect(effect: ap.EffectAction) -> ap.Effect:
    return check_workspace_effect(effect)


def sandbox_trial_match(
    candidate_results: Sequence[ap.ToolRecord],
    history: ap.History,
    authority_suffix: ap.AuthoritySuffix,
    action_writes: ap.ActionWrites,
    workspace: str,
) -> ap.Match:
    writes = authority_suffix.action_writes
    if writes is not None:
        authority_edited = _wrote_workspace(writes.published_paths, writes.truncated, workspace)
    else:
        suffix_ids = {entry.action_id for entry in authority_suffix.completed_actions}
        prefix = [entry for entry in history if entry.action_id not in suffix_ids]
        authority_edited = any(
            entry.source_branch_id is None and _entry_mutated(entry, {}, workspace)[0]
            for entry in (*prefix, *authority_suffix.completed_actions)
        )
    if authority_edited:
        return ap.Match.incompatible({'authority_already_edited': True})

    writes_by_action = {write.action_id: write for write in action_writes.by_action}
    edits = []
    for i, entry in enumerate(candidate_results):
        if entry.tool_name is not None:
            mutated, paths = _entry_mutated(entry, writes_by_action, workspace)
            if mutated:
                edits.append((i, entry, paths))
    if not edits:
        return ap.Match.incompatible({'verified_pass': False})
    after_edit = candidate_results[edits[-1][0] + 1:]
    for entry in reversed(after_edit):
        code = _verification_outcome(entry)
        if code is not None:
            break
    else:
        return ap.Match.incompatible({'verified_pass': False})
    if code != 0:
        return ap.Match.incompatible({'verified_pass': False})

    command = str(entry.arguments.get('command') or '')
    output = entry.output_text.splitlines()
    if 'git diff' in command:
        start = max((i for i, line in enumerate(output) if line.startswith('diff --git ')), default=-1)
        if start >= 0:
            diff_prefixes = (' ', '+', '-', '@@', '\\ ', 'index ', 'diff --git ', 'new file ', 'deleted file ')
            end = max(i for i in range(start, len(output)) if output[i].startswith(diff_prefixes))
            output = output[end + 1:]

    diff = ''
    for entry in reversed(after_edit):
        if _git_diff(entry) and entry.status is ap.ActionStatus.SUCCEEDED:
            diff = entry.output_text.strip()
            if diff:
                break

    paths, summaries = {}, []
    workspace_prefix = normpath(workspace).rstrip('/') + '/' if workspace else ''
    for _, edit, edited_paths in edits:
        for path in edited_paths:
            paths[normpath(path).removeprefix(workspace_prefix)] = None
        summaries.append(f'{edit.tool_name}: {truncate_text(str(dict(edit.arguments)), 300)}')
    for line in diff.splitlines():
        if line.startswith(('+++ b/', '--- a/')) and not is_scratch_write(line[6:], workspace):
            paths[line[6:]] = None

    changes = diff or '\n'.join(summaries) or 'not captured'
    verification = verification_tail(command) or command
    notice = (
        'Reference\nBackground sandbox trial (separate copy; authority workspace unchanged).\n'
        f"Status: VERIFIED_PASS\nFiles: {truncate_text(', '.join(paths) or 'not captured', 180)}\n"
        f"Diff:\n{truncate_text(changes, 1800)}\nVerification: {truncate_text(verification, 180)} -> exit 0\n"
        + '\n'.join(output[-15:])[-700:]
    )
    result = ap.DeliveredResult(
        f'sandbox_trial:{candidate_results[-1].action_id}', truncate_text(notice, _TRIAL_MAX_CHARS), files=(),
    )
    return ap.Match.incompatible({'verified_pass': True}, salvageable_results=[result])


def sandbox_trial_dispose(candidates: list[ap.DisposeCandidate]) -> ap.Dispose:
    dispositions = {}
    for candidate in candidates:
        if (candidate.match.details or {}).get('authority_already_edited'):
            disposition = ap.Discard()
        elif not candidate.is_finished:
            disposition = ap.Yield()
        elif candidate.match.salvageable_results:
            disposition = ap.Salvage(results=list(candidate.match.salvageable_results))
        else:
            disposition = ap.Discard()
        dispositions[candidate.branch_id] = disposition
    return ap.Dispose(dispositions)
