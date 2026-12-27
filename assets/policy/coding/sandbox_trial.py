"""Verification evidence and effect rules for an isolated repair trial."""
from __future__ import annotations

from collections.abc import Mapping, Sequence
import re

import ascout_policy as ap
from ascout_policy.degradation import should_stop_degraded
from ascout_policy.guards import check_workspace_effect, is_workspace_write
from ascout_policy.shell_parse import split_shell_commands
from ascout_policy.verification import (
    _mutating_git_command, _python_source, verification_entry_outcome, verification_exit_code,
)

def _git_diff_spans(entry: ap.ToolRecord, lines: Sequence[str]):
    if entry.tool_name != 'bash' or entry.status is not ap.ActionStatus.SUCCEEDED:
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
        if i > start + 1:
            yield start, i


def _entry_mutated(
    entry: ap.ToolRecord, writes_by_action: Mapping[str, ap.ActionWriteRecord], workspace: str,
) -> bool:
    record = writes_by_action.get(entry.action_id)
    if record is not None:
        return record.truncated or any(is_workspace_write(path, workspace) for path in record.published_paths)
    return (entry.tool_name in ('edit', 'write') and entry.status is ap.ActionStatus.SUCCEEDED
            and is_workspace_write(entry.arguments.get('path'), workspace))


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


def _passing_check(before_edit, after_edit) -> int | None:
    checks = [(i, code) for i, entry in enumerate(after_edit)
              if (code := verification_entry_outcome(entry, compound=True)) is not None]
    if checks and checks[-1][1] == 0:
        i = checks[-1][0]
        if not any(_entry_failed(step) for step in after_edit[i + 1:]):
            return i
    if any(code == 0 for _, code in checks):
        return None  # Do not use the fallback to override an invalidated verification pass.
    if any(_entry_failed(step) and _is_inline_python(step) for step in before_edit):
        failed_checks = {i for i, _ in checks}
        for i in reversed(range(len(after_edit))):
            step = after_edit[i]
            if _entry_failed(step):
                break  # An earlier pass cannot survive this failure.
            if i not in failed_checks and step.status is ap.ActionStatus.SUCCEEDED and _is_inline_python(step):
                return i
    return None


def sandbox_trial_extent(
    result_facts: ap.ResultFacts, semantic_facts: ap.SemanticFacts,
    action_writes: ap.ActionWrites,
) -> ap.Extent:
    completed = result_facts.completed_tools
    writes_by_action = {write.action_id: write for write in action_writes.by_action}
    edits = [i for i, entry in enumerate(completed)
             if _entry_mutated(entry, writes_by_action, semantic_facts.workspace)]
    since_edit = completed[edits[-1] + 1:] if edits else completed
    if since_edit and should_stop_degraded(
        since_edit, semantic_facts.next_action, max_consecutive_errors=4, max_stagnant_steps=0,
    )[0]:
        return ap.Extent.STOP

    if edits and (i := _passing_check(completed[:edits[0]], since_edit)) is not None:
        # A clean follow-up can capture the diff; a failed one can invalidate the pass.
        if len(since_edit) > i + 1 or next(_git_diff_spans(since_edit[i], since_edit[i].output_text.splitlines()), None):
            return ap.Extent.STOP
    return ap.Extent.CONTINUE


def sandbox_trial_effect(effect: ap.EffectAction) -> ap.Effect:
    if effect.tool == 'bash' and _mutating_git_command(effect.arguments.get('command')):
        return ap.Effect.deny('sandbox_trial_no_mutating_git')
    return check_workspace_effect(effect)


def sandbox_trial_verification(
    candidate_results: Sequence[ap.ToolRecord], action_writes: ap.ActionWrites, workspace: str,
) -> bool:
    writes_by_action = {write.action_id: write for write in action_writes.by_action}
    edits = [i for i, entry in enumerate(candidate_results)
             if entry.tool_name is not None and _entry_mutated(entry, writes_by_action, workspace)]
    return bool(edits) and _passing_check(candidate_results[:edits[0]], candidate_results[edits[-1] + 1:]) is not None
