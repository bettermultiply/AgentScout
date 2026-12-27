"""Run an isolated repair trial and return a reference, never a promotion."""
from __future__ import annotations

from collections.abc import Mapping, Sequence
from posixpath import normpath
import re

import ascout_policy as ap
from ascout_policy.degradation import should_stop_degraded
from ascout_policy.guards import check_workspace_effect, is_workspace_write, record_wrote_workspace
from ascout_policy.readonly_salvage import truncate_text
from ascout_policy.shell_parse import split_shell_commands, strip_ansi
from ascout_policy.verification import (
    _mutating_git_command, _OUTPUT_TRUNCATION, _python_source, has_verification_stage,
    tool_succeeded, verification_entry_outcome, verification_exit_code, verification_tail,
)

_TRIAL_MAX_CHARS = 3000
_NO_FRESH_TESTS = re.compile(
    r'\b(?:no tests (?:ran|collected|to run)|(?:ran|collected) 0 tests?|0 tests? (?:ran|collected))\b|'
    r'\(cached\)|\b(?:FROM-CACHE|UP-TO-DATE)\s*$', re.I | re.M,
)
_CACHE_SELECTION = re.compile(r'(?<!\S)(?:--lf|--last-failed|--sw|--stepwise)(?=\s|$)')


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
    return not any(record_wrote_workspace(write, workspace) for write in action_writes.by_action)


def sandbox_trial_predict(user_task: ap.UserTask) -> ap.WithState[ap.PredictBatch]:
    proposal = ap.Proposal(provenance=ap.Provenance(source='rule', label='sandbox_trial'))
    return ap.WithState(ap.PredictBatch([proposal]), {'sandbox_trial_prompt_count': len(user_task.prompts)})


def _git_diff_spans(entry: ap.ToolRecord, lines: Sequence[str]):
    if entry.tool_name != 'bash' or not tool_succeeded(entry) or _entry_failed(entry) or _incomplete(entry):
        return
    statements = split_shell_commands(str(entry.arguments.get('command') or '')) or []
    for i, statement in enumerate(statements):
        if (statement.source.split()[:2] == ['git', 'diff'] and len(statement.lines) == 1
                and '\n' not in statement.source and not any(
                    prior.source.split()[:1] == ['cd'] and prior.lines != statement.lines
                    for prior in statements[:i]
                )):
            break
    else:
        return

    i = 0
    while i < len(lines):
        if not lines[i].startswith('diff --git '):
            i += 1
            continue
        start = i
        i += 1
        while i < len(lines) and lines[i].startswith((
            'index ', '--- ', '+++ ', 'old mode ', 'new mode ', 'new file mode ', 'deleted file mode ',
            'similarity index ', 'dissimilarity index ', 'rename from ', 'rename to ', 'copy from ', 'copy to ',
        )):
            i += 1
        while i < len(lines) and (hunk := re.match(r'@@ -\d+(?:,(\d+))? \+\d+(?:,(\d+))? @@', lines[i])):
            old, new = (int(count) if count is not None else 1 for count in hunk.groups())
            i += 1
            # Hunk counts keep trailing tool output out even if it starts with a diff marker.
            while i < len(lines):
                marker = lines[i][:1]
                if lines[i] == r'\ No newline at end of file':
                    i += 1
                    continue
                if not ((marker == ' ' and old and new) or (marker == '-' and old) or (marker == '+' and new)):
                    break
                old -= marker != '+'
                new -= marker != '-'
                i += 1
            if old or new:
                return  # Never present a cut-off hunk as a complete change.
        if i > start + 1:
            yield start, i


def _extract_git_diff(entry: ap.ToolRecord) -> str:
    lines = entry.output_text.splitlines()
    return '\n'.join(line for start, end in _git_diff_spans(entry, lines) for line in lines[start:end])


def _entry_mutated(
    entry: ap.ToolRecord, writes_by_action: Mapping[str, ap.ActionWriteRecord], workspace: str,
) -> tuple[bool, tuple[str, ...]]:
    record = writes_by_action.get(entry.action_id)
    if record is not None:
        paths = tuple(path for path in record.published_paths if is_workspace_write(path, workspace))
        return record.truncated or bool(paths), paths
    if entry.tool_name in ('edit', 'write') and entry.status is ap.ActionStatus.SUCCEEDED:
        path = entry.arguments.get('path')
        if is_workspace_write(path, workspace):
            return True, (path,)
    return False, ()


def _entry_failed(entry: ap.ToolRecord) -> bool:
    if entry.status is ap.ActionStatus.FAILED or entry.is_error is True:
        return True
    if type(entry.exit_code) is int and entry.exit_code != 0:
        return True
    if isinstance(entry.result, Mapping):
        return entry.result.get('is_error') is True or verification_exit_code(entry.result) not in (None, 0)
    return False


def _is_inline_python(entry: ap.ToolRecord) -> bool:
    command = entry.arguments.get('command')
    if entry.tool_name != 'bash' or not isinstance(command, str):
        return False
    statements = split_shell_commands(command)
    # A later command could mask the repro's exit, and || could skip it entirely.
    return bool(statements and all(stmt.before != '||' for stmt in statements)
                and _python_source(statements[-1].source) is not None)


def _incomplete(entry: ap.ToolRecord) -> bool:
    result = entry.result if isinstance(entry.result, Mapping) else {}
    details = result.get('details')
    if not isinstance(details, Mapping):
        details = {}
    return bool(
        result.get('truncated') or result.get('output_truncated') or result.get('subcommands_truncated')
        or result.get('cached') or details.get('truncation') or details.get('subcommandsTruncated')
        or details.get('cached') or _OUTPUT_TRUNCATION.search(entry.output_text)
    )


def _passing_check(before_edit, after_edit) -> tuple[int, bool] | None:
    failed_repros = {step.arguments.get('command') for step in before_edit
                     if _entry_failed(step) and _is_inline_python(step) and not _incomplete(step)}
    inline = None
    for i in reversed(range(len(after_edit))):
        entry = after_edit[i]
        if not entry.tool_name:
            continue
        if not tool_succeeded(entry) or _entry_failed(entry) or _incomplete(entry):
            return inline
        command = entry.arguments.get('command')
        code = verification_entry_outcome(entry, compound=True)
        if code is not None or (entry.tool_name == 'bash' and has_verification_stage(command)):
            if (code != 0 or _NO_FRESH_TESTS.search(strip_ansi(entry.output_text))
                    or isinstance(command, str) and _CACHE_SELECTION.search(command)):
                return None
            return (i, False) if inline is None else inline
        if inline is None and _is_inline_python(entry) and command in failed_repros and entry.exit_code == 0:
            # An inline repro supplements a check, but cannot override an earlier pass
            # invalidated by a later failed action.
            if any(verification_entry_outcome(step, compound=True) == 0 for step in after_edit[:i]):
                continue
            inline = i, True
    return inline


def sandbox_trial_extent(
    progress: ap.Progress, result_facts: ap.ResultFacts, semantic_facts: ap.SemanticFacts,
    action_writes: ap.ActionWrites,
) -> ap.Extent:
    completed = result_facts.completed_tools
    writes_by_action = {write.action_id: write for write in action_writes.by_action}
    edits = [i for i, entry in enumerate(completed)
             if _entry_mutated(entry, writes_by_action, semantic_facts.workspace)[0]]
    since_edit = completed[edits[-1] + 1:] if edits else completed
    if since_edit and should_stop_degraded(
        since_edit, semantic_facts.next_action, max_consecutive_errors=4, max_stagnant_steps=0,
    )[0]:
        return ap.Extent.STOP

    if edits and (passing := _passing_check(completed[:edits[0]], since_edit)) is not None:
        i, _ = passing
        # A clean follow-up can capture the diff; a failed one can invalidate the pass.
        if len(since_edit) > i + 1 or _extract_git_diff(since_edit[i]):
            return ap.Extent.STOP
    return ap.Extent.CONTINUE


def sandbox_trial_effect(effect: ap.EffectAction) -> ap.Effect:
    if effect.tool == 'bash' and _mutating_git_command(effect.arguments.get('command')):
        return ap.Effect.deny('sandbox_trial_no_mutating_git')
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
        authority_edited = record_wrote_workspace(writes, workspace)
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
    if (not edits or action_writes.truncated or not edits[-1][2] or not tool_succeeded(edits[-1][1])
            or any(record.truncated for record in writes_by_action.values())):
        return ap.Match.incompatible({'verified_pass': False})
    after_edit = candidate_results[edits[-1][0] + 1:]
    passing = _passing_check(candidate_results[:edits[0][0]], after_edit)
    if passing is None:
        return ap.Match.incompatible({'verified_pass': False})
    i, inline = passing
    entry = after_edit[i]

    command = str(entry.arguments.get('command') or '')
    output = strip_ansi(entry.output_text).splitlines()
    for start, end in reversed(list(_git_diff_spans(entry, output))):
        del output[start:end]

    diff = next((diff for step in reversed(after_edit) if (diff := _extract_git_diff(step))), '')

    paths, summaries = {}, []
    workspace_prefix = normpath(workspace).rstrip('/') + '/' if workspace else ''
    for _, edit, edited_paths in edits:
        for path in edited_paths:
            paths[normpath(path).removeprefix(workspace_prefix)] = None
        summaries.append(f'{edit.tool_name}: {truncate_text(str(dict(edit.arguments)), 300)}')
    for line in diff.splitlines():
        if line.startswith(('+++ b/', '--- a/')) and is_workspace_write(line[6:], workspace):
            paths[line[6:]] = None

    changes = diff or '\n'.join(summaries) or 'not captured'
    verification = command if inline else verification_tail(command) or command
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
        elif candidate.match.salvageable_results:
            disposition = ap.Salvage(results=list(candidate.match.salvageable_results))
        elif not candidate.is_finished:
            disposition = ap.Yield()
        else:
            disposition = ap.Discard()
        dispositions[candidate.branch_id] = disposition
    return ap.Dispose(dispositions)
