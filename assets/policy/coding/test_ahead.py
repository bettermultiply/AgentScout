"""Standalone test-ahead policy (with optional early_modify + failure-experiment feedback variant).

Statically admits model_inference boundaries when any tool call from the
immediately preceding turn either modified non-scratch files or ran a
verification command, and launches a declarative fast-model draft branch to
pre-run the next verification command (or, in early_modify.yaml, attempt a
small follow-up edit + verification and salvage failed experiment records).
"""
from __future__ import annotations

import json
from collections.abc import Mapping, Sequence
from typing import Any

import ascout_policy as ap
from ascout_policy.degradation import should_stop_degraded
from ascout_policy.guards import is_scratch_write
from ascout_policy.info_match import is_readonly_action
from ascout_policy.readonly_salvage import truncate_text
from ascout_policy.shell_parse import entry_output, may_expose_environment
from ascout_policy.verification import (
    covers_verification,
    covers_verification_statement,
    is_non_mutating_verification,
    is_verification_call,
    is_verification_command,
    is_verification_entry,
    match_verification_calls,
    tool_succeeded,
    verification_outcome,
    verification_output_covers,
    verification_ran_all_commands,
)

_DEFAULT_MAX_NOTIFICATION_CHARS = 12000
_FRESH_VERIFICATION = 'Reference\nFresh speculative verification on current unmodified workspace'


def _last_turn_tools(history: ap.History) -> list[ap.ToolRecord]:
    tools: list[ap.ToolRecord] = []
    for entry in reversed(history):
        if entry.tool_name:
            tools.append(entry)
        elif entry.kind == 'model_inference' or entry.role == 'assistant':
            break
    return tools


def _modified_files(entry: ap.ToolRecord, action_writes: ap.ActionWrites) -> bool:
    record = next((w for w in action_writes.by_action if w.action_id == entry.action_id), None)
    if record is None:
        return False
    return record.truncated or any(not is_scratch_write(path) for path in record.paths)


def _completed_tool_actions(candidate_results: Sequence[ap.ToolRecord]) -> list[ap.ToolRecord]:
    return [entry for entry in candidate_results if entry.tool_name is not None]


def _verification_command(entry: ap.ToolRecord | Mapping[str, Any] | None) -> str | None:
    if entry is None:
        return None
    name = entry.get('name') or entry.get('tool_name') if isinstance(entry, Mapping) else entry.tool_name
    args = entry.get('arguments') if isinstance(entry, Mapping) else entry.arguments
    return str(args.get('command') or '') if is_verification_call(name, args) else None


def _verification_exit(action: ap.ToolRecord) -> int | None:
    cmd = _verification_command(action)
    if cmd is None or action.status not in (ap.ActionStatus.SUCCEEDED, ap.ActionStatus.FAILED):
        return None
    res_obj: Mapping[str, Any] = (
        action.result
        if isinstance(action.result, Mapping) and action.result
        else {'exit_code': action.exit_code, 'content': action.output_text}
    )
    return verification_outcome(cmd, res_obj)


def _is_mutation(entry: ap.ToolRecord, workspace: str | None) -> bool:
    tool, args = entry.tool_name, entry.arguments
    if tool == 'bash' and entry.status in (ap.ActionStatus.SUCCEEDED, ap.ActionStatus.FAILED):
        return not is_readonly_action(tool, args) and not is_verification_command(args.get('command'))
    path = args.get('path')
    return (
        tool in ('edit', 'write')
        and tool_succeeded(entry)
        and isinstance(path, str)
        and not is_scratch_write(path, workspace or '')
    )


def _has_verified_latest_state(actions: Sequence[ap.ToolRecord], workspace: str | None) -> bool:
    last_mut = next(
        (idx for idx in range(len(actions) - 1, -1, -1) if _is_mutation(actions[idx], workspace)),
        -1,
    )
    return any(_verification_exit(entry) is not None for entry in actions[last_mut + 1:])


def _started_after(started: int | None, edited: int | None) -> bool:
    return started is None or edited is None or started >= edited


def _candidate_verification(
    actions: Sequence[ap.ToolRecord],
    active_tools: Sequence[ap.ToolRecord],
) -> tuple[ap.ToolRecord | None, str] | None:
    if len(actions) == 1:
        action = actions[0]
        cmd = _verification_command(action)
        code = _verification_exit(action)
        if cmd is None or code is None or not verification_ran_all_commands(cmd, code == 0):
            return None
        return action, cmd
    if not actions:
        for tool in active_tools:
            if (cmd := _verification_command(tool)) is not None:
                return None, cmd
    return None


def _authority_modified(authority_suffix: ap.AuthoritySuffix) -> bool:
    writes = authority_suffix.action_writes
    if writes is None:
        return False
    return writes.truncated or any(not is_scratch_write(path) for path in writes.paths)


def _check_premise(
    actions: Sequence[ap.ToolRecord],
    authority_suffix: ap.AuthoritySuffix,
    action_freshness: ap.ActionFreshness,
) -> str:
    """Return 'unmodified', 'disjoint', or 'conflict'."""
    if not _authority_modified(authority_suffix):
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


def _no_write_intent(tool: str | None, args: Mapping[str, Any] | None) -> bool:
    return (
        tool in ('read', 'grep', 'glob')
        or is_readonly_action(tool, args)
        or tool == 'bash' and isinstance(args, Mapping) and is_non_mutating_verification(args.get('command'))
    )


def _fresh_verification_summary(
    action: ap.ToolRecord,
    command: str,
    candidate: ap.CandidateFacts,
    observations: Sequence[ap.ToolRecord],
    workspace: str,
) -> ap.DeliveredResult | None:
    code = _verification_exit(action)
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
                and _verification_exit(entry) == code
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


def _fixture_experiment(
    actions: Sequence[ap.ToolRecord],
    candidate: ap.CandidateFacts,
    observations: Sequence[ap.ToolRecord],
    workspace: str,
    max_chars: int | None = _DEFAULT_MAX_NOTIFICATION_CHARS,
) -> ap.DeliveredResult | None:
    """Package an attempted edit + failing verification as a reference note."""
    source = candidate.branch.branch_id if candidate.branch else None
    delivered = [
        entry for entry in observations
        if entry.source_branch_id and (entry.notification or '').startswith('Reference\n')
    ]
    known = {entry.notification for entry in delivered}
    anchors = {entry.action_id for entry in delivered if entry.source_branch_id == source}
    yielded = set(candidate.yielded_action_ids)
    material: list[tuple[str, str]] = []
    changed = False
    edited: int | None = None
    latest: tuple[str, int] | None = None

    for entry in sorted(actions, key=lambda e: e.started_at_ms or e.timestamp_ms or 0):
        tool, args, action_id = entry.tool_name, entry.arguments, entry.action_id
        output = entry_output(entry)
        mutation = _is_mutation(entry, workspace)
        path = args.get('path')
        edit_attempt = tool in ('edit', 'write') and isinstance(path, str) and not is_scratch_write(path, workspace)
        check = False
        if tool == 'bash':
            command = str(args.get('command') or '')
            if may_expose_environment(command):
                continue
            check = is_verification_command(command)
        elif edit_attempt:
            command = f'{tool}\n' + json.dumps(dict(args), ensure_ascii=False, indent=2)
        else:
            continue
        if mutation:
            changed = True
            edited = entry.timestamp_ms
        if not (mutation or edit_attempt or (changed and check)):
            continue
        material.append((action_id, f'Command:\n{command}\nOutput:\n{output}'))
        if action_id in anchors:
            material.clear()
            latest = None
        elif (
            action_id not in yielded
            and check
            and changed
            and _started_after(entry.started_at_ms, edited)
            and _verification_exit(entry) not in (None, 0)
        ):
            latest = (action_id, len(material))

    if latest is None:
        return None
    action_id, count = latest
    notification = truncate_text(
        'Reference\n' + '\n\n'.join(block for _, block in material[:count]),
        max_chars,
    )
    if notification in known:
        return None
    return ap.DeliveredResult(id=action_id, notification=notification, files=())


def admit(history: ap.History, action_writes: ap.ActionWrites) -> bool:
    return any(
        _modified_files(entry, action_writes) or is_verification_entry(entry)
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


def extent_early_modify(
    result_facts: ap.ResultFacts,
    semantic_facts: ap.SemanticFacts,
) -> ap.Extent:
    completed = list(result_facts.completed_tools)
    if _has_verified_latest_state(completed, semantic_facts.workspace):
        return ap.Extent.STOP
    if completed and should_stop_degraded(completed, semantic_facts.next_action)[0]:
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
    premise = _check_premise(actions, authority_suffix, action_freshness)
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
        and isinstance(path := (call.get('arguments') or {}).get('path'), str)
        and not is_scratch_write(path, workspace)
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
    action, cand_cmd = cand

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
    details = {'premise': premise, 'command_matched': target_id is not None}
    if target_id is not None:
        if (
            premise == 'unmodified'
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
                reusable_tools=[ap.ToolReuse(source_action_id=action.action_id, target_action_id=target_id)],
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
        _no_write_intent(tool := call.get('name') or call.get('tool_name'), args := call.get('arguments'))
        or (tool == 'bash' and isinstance(args, Mapping) and isinstance(command := args.get('command'), str)
            and command in references)
        for call in authority_tools
    ):
        return ap.Match.incompatible({**details, 'await_next': premise == 'unmodified'})
    summary = _fresh_verification_summary(action, cand_cmd, candidate, authority_observations, workspace)
    if summary is not None:
        return ap.Match.incompatible({**details, 'fresh_verification': True}, salvageable_results=[summary])
    return ap.Match.incompatible(details)


def match_early_modify(
    authority: ap.CandidateFacts,
    authority_suffix: ap.AuthoritySuffix,
    candidate: ap.CandidateFacts,
    candidate_results: Sequence[ap.ToolRecord],
    action_freshness: ap.ActionFreshness,
    workspace: str,
    history: ap.History,
    authority_observations: Sequence[ap.ToolRecord],
    policy_config: Mapping[str, Any],
) -> ap.Match:
    actions = _completed_tool_actions(candidate_results)
    if not any(_is_mutation(entry, workspace) for entry in actions):
        return match(
            authority, authority_suffix, candidate, candidate_results, action_freshness, workspace,
            history, authority_observations,
        )

    premise = _check_premise(actions, authority_suffix, action_freshness)
    if premise == 'conflict':
        return ap.Match.incompatible({'premise': 'conflict'})
    experiment = _fixture_experiment(
        actions,
        candidate,
        authority_observations,
        workspace,
        max_chars=policy_config.get('max_notification_chars', _DEFAULT_MAX_NOTIFICATION_CHARS),
    )
    if experiment is not None:
        return ap.Match.incompatible(
            {'premise': premise, 'fixture_experiment': True},
            salvageable_results=[experiment],
        )
    if not _has_verified_latest_state(actions, workspace):
        return ap.Match.incompatible({'premise': premise, 'await_next': True})
    return ap.Match.incompatible({'premise': premise, 'fixture_experiment': False})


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
