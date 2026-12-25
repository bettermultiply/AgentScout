"""Pre-run a verification after the preceding turn edits files or runs a check."""
from __future__ import annotations

from collections.abc import Iterator, Mapping, Sequence
from typing import Any

import ascout_policy as ap
from ascout_policy.guards import is_workspace_write
from ascout_policy.info_match import is_readonly_action
from ascout_policy.readonly_salvage import truncate_text
from ascout_policy.shell_parse import entry_output, may_expose_environment
from ascout_policy.verification import (
    covers_verification,
    covers_verification_statement,
    is_non_mutating_verification,
    is_verification_call,
    is_verification_entry,
    match_verification_calls,
    tool_succeeded,
    verification_entry_outcome,
    verification_output_covers,
    verification_pipe_filter,
    verification_ran_all_commands,
    verification_remainder,
)

_FRESH_VERIFICATION = 'Reference\nFresh speculative verification on current unmodified workspace'


def _last_turn_tools(history: ap.History) -> Iterator[ap.ToolRecord]:
    for entry in reversed(history):
        if entry.tool_name:
            yield entry
        elif entry.kind == 'model_inference' or entry.role == 'assistant':
            break


def _modified_files(entry: ap.ToolRecord, action_writes: ap.ActionWrites, workspace: str) -> bool:
    record = next((w for w in action_writes.by_action if w.action_id == entry.action_id), None)
    if record is None:
        return False
    return record.truncated or any(is_workspace_write(path, workspace) for path in record.published_paths)


def _completed_tool_actions(candidate_results: Sequence[ap.ToolRecord]) -> list[ap.ToolRecord]:
    return [entry for entry in candidate_results if entry.tool_name is not None]


def _verification_command(entry: ap.ToolRecord | Mapping[str, Any] | None) -> str | None:
    if entry is None:
        return None
    name = entry.get('name') or entry.get('tool_name') if isinstance(entry, Mapping) else entry.tool_name
    args = entry.get('arguments') if isinstance(entry, Mapping) else entry.arguments
    return str(args.get('command') or '') if is_verification_call(name, args) else None


def _candidate_verification(
    actions: Sequence[ap.ToolRecord],
    active_tools: Sequence[Mapping[str, Any]],
) -> tuple[ap.ToolRecord | None, str, Mapping[str, Any]] | None:
    if len(actions) == 1:
        action = actions[0]
        cmd = _verification_command(action)
        code = verification_entry_outcome(action)
        if cmd is None or code is None or not verification_ran_all_commands(cmd, code == 0):
            return None
        return action, cmd, action.arguments
    if not actions:
        for tool in active_tools:
            if (cmd := _verification_command(tool)) is not None:
                return None, cmd, tool.get('arguments') or {}
    return None


def _same_shell_context(source: Mapping[str, Any], target: Mapping[str, Any]) -> bool:
    return (not (source.get('run_in_background') or target.get('run_in_background'))
            and all(source.get(key) == target.get(key) for key in ('workdir', 'cwd', 'sandbox_permissions')))


def _authority_modified(authority_suffix: ap.AuthoritySuffix, workspace: str) -> bool:
    writes = authority_suffix.action_writes
    if writes is None:
        return False
    return writes.truncated or any(is_workspace_write(path, workspace) for path in writes.published_paths)


def _check_premise(
    actions: Sequence[ap.ToolRecord],
    authority_suffix: ap.AuthoritySuffix,
    action_freshness: ap.ActionFreshness,
    workspace: str,
) -> str:
    """Return 'unmodified', 'disjoint', or 'conflict'."""
    if not _authority_modified(authority_suffix, workspace):
        return 'unmodified'
    if (
        actions
        and action_freshness.available
        and all(
            action_freshness.is_fresh(a.action_id) and not action_freshness.has_waw_conflict(a.action_id)
            for a in actions
        )
    ):
        return 'disjoint'
    return 'conflict'


def _no_write_intent(
    tool: str | None, args: Mapping[str, Any] | None, references: set[str] | frozenset[str] = frozenset(),
) -> bool:
    if tool in ('read', 'grep', 'glob') or is_readonly_action(tool, args):
        return True
    command = args.get('command') if tool == 'bash' and isinstance(args, Mapping) else None
    return isinstance(command, str) and (command in references or is_non_mutating_verification(command))


def _fresh_verification_summary(
    action: ap.ToolRecord,
    command: str,
    candidate: ap.CandidateFacts,
    observations: Sequence[ap.ToolRecord],
    workspace: str,
) -> ap.DeliveredResult | None:
    code = verification_entry_outcome(action)
    if (
        code is None
        or action.action_id in candidate.yielded_action_ids
        or action.action_id in candidate.reused_source_actions
        or may_expose_environment(command)
        or not is_non_mutating_verification(command)
    ):
        return None

    # Only compare prior handoffs from this workspace state. The observation
    # carries the check's execution time, not the later delivery time.
    last_write = max((entry.timestamp_ms for entry in observations
                      if not entry.source_branch_id and entry.tool_name
                      and not _no_write_intent(entry.tool_name, entry.arguments)), default=0)
    for entry in observations:
        if (entry.source_branch_id and (entry.notification or '').startswith(_FRESH_VERIFICATION)
                and (entry.started_at_ms or entry.timestamp_ms) >= last_write
                and (previous := _verification_command(entry)) is not None
                and verification_entry_outcome(entry) == code
                and covers_verification(previous, command, workspace)
                and covers_verification(command, previous, workspace)):
            return None

    limit = 1500 if code == 0 else 3500
    header = f'{_FRESH_VERIFICATION}\nCommand: {truncate_text(command, 500)}\nExit code: {code}\n'
    output = entry_output(action).rstrip()
    budget = limit - len(header)
    if code == 0:
        output = '\n'.join(output.splitlines()[-20:])[-budget:]
    else:
        output = truncate_text(output, budget)
    return ap.DeliveredResult(id=action.action_id, notification=header + output, files=())


def admit(history: ap.History, action_writes: ap.ActionWrites, workspace: str = '') -> bool:
    return any(
        _modified_files(entry, action_writes, workspace) or is_verification_entry(entry)
        for entry in _last_turn_tools(history)
    )


def extent(
    progress: ap.Progress,
    result_facts: ap.ResultFacts,
    semantic_facts: ap.SemanticFacts,
) -> ap.Extent:
    if result_facts.completed_tools:
        return ap.Extent.STOP
    if progress.phase is ap.Phase.TOOL_EXECUTION:
        if not is_verification_call(semantic_facts.next_action_name, semantic_facts.arguments):
            return ap.Extent.STOP
    return ap.Extent.CONTINUE


def match(
    authority: ap.CandidateFacts,
    authority_suffix: ap.AuthoritySuffix,
    candidate: ap.CandidateFacts,
    candidate_results: Sequence[ap.ToolRecord],
    action_freshness: ap.ActionFreshness,
    workspace: str,
    history: ap.History,
    authority_observations: Sequence[ap.ToolRecord],
) -> ap.Match:
    _ = history  # Requests authority_observations from context.rs.
    actions = _completed_tool_actions(candidate_results)
    cand = _candidate_verification(actions, candidate.active_tools)
    premise = _check_premise(actions, authority_suffix, action_freshness, workspace)
    calls = authority.tool_calls
    latest = None
    if candidate.yielded and not candidate.tool_reuse_eligible:
        # Outside a live reuse boundary, the authority facts may still describe the fork.
        latest = next((entry for entry in reversed(authority_suffix.completed_actions)
                       if entry.kind == 'model_inference' and isinstance(entry.result, Mapping)), None)
        if latest is not None:
            calls = tuple(latest.result.get('tool_calls') or ())

    authority_tools = (*calls, *authority.active_tools)
    pending_authority = latest is None and authority.status is None and authority.result is None
    if premise == 'conflict' or any(
        (call.get('name') or call.get('tool_name')) in ('edit', 'write')
        and is_workspace_write((call.get('arguments') or {}).get('path'), workspace)
        for call in authority_tools
    ):
        return ap.Match.incompatible({'premise': premise})
    if not calls and not pending_authority:
        return ap.Match.incompatible({'premise': premise})

    if cand is None:
        details = {'has_candidate_verification': False}
        if (
            premise == 'unmodified'
            and candidate.branch.status != ap.BranchStatusKind.FINISHED
            and not actions and not candidate.active_tools
            # Before the candidate's own model result, tool_calls can come from the authority's evidence.
            and (candidate.status is None or (
                candidate.status is ap.ActionStatus.SUCCEEDED and candidate.tool_calls
                and all(_verification_command(call) is not None for call in candidate.tool_calls)
            ))
        ):
            details.update(premise=premise, await_next=True)
        return ap.Match.incompatible(details)
    action, cand_cmd, source_args = cand

    claimed = set(authority.claimed_targets)
    source = {'name': 'bash', 'arguments': {'command': cand_cmd}}
    matching_calls = [
        (call['id'], auth_cmd)
        for call in calls
        if isinstance(call.get('id'), str) and call['id'] not in claimed
        and is_non_mutating_verification(auth_cmd := _verification_command(call))
        and match_verification_calls([source], [call], workspace=workspace)['matched']
    ]
    target_id = next((action_id for action_id, auth_cmd in matching_calls
                      if verification_output_covers(cand_cmd, auth_cmd)
                      and (action is not None or covers_verification(auth_cmd, cand_cmd, workspace))), None)
    remainder = {}
    if target_id is None and candidate.tool_reuse_eligible and (action is None or action.action_id.strip()):
        succeeded = action is not None and tool_succeeded(action) and verification_entry_outcome(action) == 0
        bash_calls = [call for call in calls if isinstance(call.get('id'), str) and call['id'].strip()
                      and call['id'] not in claimed and (call.get('name') or call.get('tool_name')) == 'bash']
        for call in bash_calls:
            args = call.get('arguments') or {}
            if action is None and not _same_shell_context(source_args, args):
                continue
            if split := verification_remainder(cand_cmd, args.get('command'), workspace, succeeded=succeeded):
                target_id = call['id']
                rest, position = split
                remainder = {'arguments': {'command': rest}, 'output_position': position}
                break
        if target_id is None:
            result = action.result if action is not None and isinstance(action.result, Mapping) else {}
            truncated = any(isinstance(fields, Mapping) and fields.get('truncated')
                            for fields in (result, result.get('details'), result.get('payload')))
            # Before completion only match the command shape; recheck the actual output before reuse.
            output = entry_output(action) if action is not None else ''
            for call in bash_calls:
                args = call.get('arguments') or {}
                if not _same_shell_context(source_args, args):
                    continue
                if filter_cmd := verification_pipe_filter(cand_cmd, args.get('command'), workspace,
                                                          output_text=output, truncated=truncated):
                    target_id = call['id']
                    remainder = {'arguments': {'command': filter_cmd}, 'output_position': 'pipe'}
                    break
    details = {'premise': premise, 'command_matched': target_id is not None}
    if target_id is not None:
        if (
            not remainder
            and premise == 'unmodified'
            and len(calls) == 1
            and not candidate.yielded
            and candidate.full_acceptance_eligible
        ):
            return ap.Match.compatible(details)
        if candidate.tool_reuse_eligible:
            if action is None:
                return ap.Match.incompatible({
                    **details, 'verification_running': True, 'target_action_id': target_id,
                })
            return ap.Match.incompatible(
                details,
                reusable_tools=[ap.ToolReuse(source_action_id=action.action_id, target_action_id=target_id,
                                             **remainder)],
                salvageable_results=[
                    ap.DeliveredResult(id=action.action_id, notification='Reused fresh verification.', files=())
                ],
            )

    if not calls:
        # An absent outcome is not a text-only turn.
        return ap.Match.incompatible({**details, 'await_next': True})

    references = {
        command for call in calls
        if call.get('id') not in claimed
        and (call.get('name') or call.get('tool_name')) == 'bash'
        and isinstance(command := (call.get('arguments') or {}).get('command'), str)
        and covers_verification_statement(cand_cmd, command, workspace, require_non_mutating=True)
    }
    # Unknown calls may still write. Wait for observed writes before handing off text.
    if action is None or not (matching_calls or references) or not all(
        _no_write_intent(call.get('name') or call.get('tool_name'), call.get('arguments'), references)
        for call in authority_tools
    ):
        return ap.Match.incompatible({**details, 'await_next': premise == 'unmodified'})
    summary = _fresh_verification_summary(action, cand_cmd, candidate, authority_observations, workspace)
    if summary is not None:
        return ap.Match.incompatible({**details, 'fresh_verification': True}, salvageable_results=[summary])
    return ap.Match.incompatible(details)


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
            cand.branch_id: ap.Promote() if cand.branch_id == winner.branch_id else ap.Discard()
            for cand in candidates
        })

    dispositions: dict[str, ap.Disposition] = {}
    claimed_targets: set[str] = set()
    seen_notes: set[str] = set()

    for cand in candidates:
        if not (cand.candidate.tool_reuse_eligible and cand.match.reusable_tools):
            continue
        reuses = [
            reuse for reuse in cand.match.reusable_tools
            if reuse.target_action_id not in claimed_targets
        ]
        if not reuses:
            continue
        source_ids = {reuse.source_action_id for reuse in reuses}
        results = [res for res in cand.match.salvageable_results if res.id in source_ids]
        claimed_targets.update(reuse.target_action_id for reuse in reuses)
        dispositions[cand.branch_id] = ap.Salvage(results=results, reuse_tool_result=reuses)

    for cand in candidates:
        if cand.branch_id in dispositions:
            continue
        if cand.match.reusable_tools:
            # A reuse-only result must not turn into a text handoff if its target was claimed.
            dispositions[cand.branch_id] = ap.Discard()
            continue
        details = cand.match.details if isinstance(cand.match.details, Mapping) else {}
        safe = [
            res for res in cand.match.salvageable_results
            if not (res.notification in seen_notes or seen_notes.add(res.notification))
        ]
        wait_target = details.get('target_action_id')
        if (
            not cand.is_finished
            and details.get('verification_running')
            and isinstance(wait_target, str)
            and wait_target not in claimed_targets
        ):
            claimed_targets.add(wait_target)
            dispositions[cand.branch_id] = ap.Wait()
        elif safe:
            dispositions[cand.branch_id] = (
                ap.Salvage(results=safe) if cand.is_finished or details.get('fresh_verification')
                else ap.Yield(results=safe)
            )
        elif details.get('await_next') and (not cand.is_finished or details.get('has_candidate_verification') is not False):
            dispositions[cand.branch_id] = ap.Yield()
        else:
            dispositions[cand.branch_id] = ap.Discard()

    return ap.Dispose(dispositions)
