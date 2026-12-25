"""Run an isolated repair trial and return a reference, never a promotion."""
from __future__ import annotations

from collections.abc import Sequence
from posixpath import normpath

import ascout_policy as ap
from ascout_policy.degradation import should_stop_degraded
from ascout_policy.guards import check_workspace_effect, is_scratch_write
from ascout_policy.readonly_salvage import truncate_text
from ascout_policy.shell_parse import split_shell_commands
from ascout_policy.verification import is_workspace_mutation, verification_entry_outcome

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
    for write in action_writes.by_action:
        if write.truncated or any(not is_scratch_write(path, workspace) for path in write.published_paths):
            return False
    return True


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


def sandbox_trial_extent(
    progress: ap.Progress, result_facts: ap.ResultFacts, semantic_facts: ap.SemanticFacts,
) -> ap.Extent:
    completed = result_facts.completed_tools
    if completed and should_stop_degraded(completed, semantic_facts.next_action)[0]:
        return ap.Extent.STOP

    last_edit = max(
        (i for i, entry in enumerate(completed) if is_workspace_mutation(entry, semantic_facts.workspace)),
        default=-1,
    )
    if last_edit >= 0:
        for i in range(last_edit + 1, len(completed)):
            if verification_entry_outcome(completed[i]) != 0:
                continue
            # After the first pass, allow at most one follow-up action to capture the diff.
            if len(completed) > i + 2 or any(_git_diff(entry) for entry in completed[i + 1:]):
                return ap.Extent.STOP
            break
    return ap.Extent.CONTINUE


def sandbox_trial_effect(effect: ap.EffectAction) -> ap.Effect:
    return check_workspace_effect(effect)


def sandbox_trial_match(
    candidate_results: Sequence[ap.ToolRecord],
    history: ap.History,
    authority_suffix: ap.AuthoritySuffix,
    workspace: str,
) -> ap.Match:
    suffix_ids = {entry.action_id for entry in authority_suffix.completed_actions}
    prefix = [entry for entry in history if entry.action_id not in suffix_ids]
    for entry in (*prefix, *authority_suffix.completed_actions):
        if entry.source_branch_id is None and is_workspace_mutation(entry, workspace):
            return ap.Match.incompatible({'authority_already_edited': True})

    edits = [(i, entry) for i, entry in enumerate(candidate_results) if is_workspace_mutation(entry, workspace)]
    if not edits:
        return ap.Match.incompatible({'verified_pass': False})
    after_edit = candidate_results[edits[-1][0] + 1:]
    for entry in reversed(after_edit):
        code = verification_entry_outcome(entry)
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
    for _, edit in edits:
        if path := edit.arguments.get('path'):
            paths[normpath(path).removeprefix(workspace_prefix)] = None
        summaries.append(f'{edit.tool_name}: {truncate_text(str(dict(edit.arguments)), 300)}')
    for line in diff.splitlines():
        if line.startswith(('+++ b/', '--- a/')) and not is_scratch_write(line[6:], workspace):
            paths[line[6:]] = None

    changes = diff or '\n'.join(summaries) or 'not captured'
    notice = (
        'Reference\nBackground sandbox trial (separate copy; authority workspace unchanged).\n'
        f"Status: VERIFIED_PASS\nFiles: {truncate_text(', '.join(paths) or 'not captured', 180)}\n"
        f"Diff:\n{truncate_text(changes, 1800)}\nVerification: {truncate_text(command, 180)} -> exit 0\n"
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
