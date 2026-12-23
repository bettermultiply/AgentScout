"""Initial read-only handoff and coding verification speculation."""
from __future__ import annotations

from collections.abc import Mapping, Sequence
from typing import Any

import ascout_policy as ap
from ascout_policy.degradation import should_stop_degraded
from ascout_policy.guards import is_scratch_write, workspace_shell_boundary
from ascout_policy.info_match import (
    extract_info_set,
    filter_novel_readonly,
    is_readonly_action,
)
from ascout_policy.shell_parse import entry_output
from ascout_policy.shell_split import match_or_fork_trigger
from ascout_policy.verification import (
    contains_verification,
    history_verification_commands,
    is_verification_call,
    is_verification_command,
    is_verification_entry,
    tool_succeeded,
    verification_exit_code,
    verification_outcome,
    verification_stage_index,
    workspace_verification,
)

_REFERENCE_HEADER = 'Additional message for reference:'
_BASELINE_MAX_CHARS = 12000


def _mutation_call(
    tool: str | None,
    args: Mapping[str, Any],
    status: ap.ActionStatus | str | None,
    succeeded: bool,
    workspace: str | None,
) -> bool:
    if tool == 'bash' and status in (ap.ActionStatus.SUCCEEDED, ap.ActionStatus.FAILED, 'succeeded', 'failed'):
        return not is_readonly_action(tool, args) and not is_verification_command(args.get('command'))
    path = args.get('path')
    return (
        tool in ('edit', 'write')
        and succeeded
        and isinstance(path, str)
        and not is_scratch_write(path, workspace or '')
    )


def _mutation(entry: ap.ToolRecord, workspace: str | None) -> bool:
    if entry.custom_type == 'delivered_verification':
        return False
    return _mutation_call(entry.tool_name, entry.arguments, entry.status, tool_succeeded(entry), workspace)


def _started_after(started: int | None, edited: int | None) -> bool:
    return started is None or edited is None or started >= edited


def _history_verifications(entry: ap.ToolRecord, workspace: str | None):
    if entry.tool_name == 'bash' and entry.status in (ap.ActionStatus.SUCCEEDED, ap.ActionStatus.FAILED):
        code = entry.exit_code
        if code is None and isinstance(entry.result, Mapping):
            code = verification_exit_code(entry.result)
        if code is None or type(code) is int and 0 <= code < 126:
            for command in history_verification_commands(entry.arguments.get('command')):
                if workspace_verification(command, workspace):
                    yield (entry.started_at_ms, command)


def _with_delivered_results(
    history: Sequence[ap.ToolRecord],
    policy_state: ap.PolicyState,
    workspace: str,
) -> list[ap.ToolRecord]:
    delivered: list[ap.ToolRecord] = []
    for raw in (policy_state.get('delivered_results') or ()):
        if not isinstance(raw, Mapping) or raw.get('started_at_ms') is None:
            continue
        rec = ap.ToolRecord._from_raw({**raw, 'custom_type': 'delivered_verification'})
        if any(_history_verifications(rec, workspace)):
            delivered.append(rec)
    if not delivered:
        return list(history)
    return sorted([*history, *delivered], key=lambda entry: entry.timestamp_ms)


def _unverified_mutations(
    history: Sequence[ap.ToolRecord],
    verifications: Sequence[Sequence[tuple[int | None, str]]],
    workspace: str | None,
):
    latest: tuple[int | None, str] | None = None
    for entry, checks in zip(reversed(history), reversed(verifications)):
        if _mutation(entry, workspace) and (latest is None or not _started_after(latest[0], entry.timestamp_ms)):
            yield entry
        if latest is None and checks:
            latest = checks[-1]


def _candidate_overrides(config: Mapping[str, Any], prefix: str) -> dict[str, Any] | None:
    model_key = prefix + 'candidate_model'
    if model_key not in config:
        return {}
    model = config.get(model_key)
    if not model:
        return None
    thinking = config.get(prefix + 'candidate_thinking', 'off')
    settings: dict[str, Any] = {
        'model': model,
        'thinking': 'off' if thinking is False else thinking,
    }
    guidance = config.get(prefix + 'candidate_guidance')
    if isinstance(guidance, str) and guidance.strip():
        settings['candidate_guidance'] = guidance
    return settings


def _verification_proposal(failure: bool, phase: str, config: Mapping[str, Any]) -> ap.Proposal:
    if failure:
        kind = 'expected_test_failure'
        message = (
            'The command failed. Do not rerun it. '
            'Inspect the source code you think may have caused the test failure.'
        )
    else:
        kind, message = 'verification_pass', 'All tests passed.'
    settings = _candidate_overrides(config, 'fail_') if failure else None
    if settings is not None and (guidance := config.get('fail_candidate_guidance')):
        settings['candidate_guidance'] = guidance
    return ap.Proposal(
        payload=ap.ToolOutput(text=message, is_error=failure),
        provenance=ap.Provenance(
            source='fast_model' if settings is not None else 'rule',
            label=kind,
            extra={'phase': phase, 'uses_candidate_model': settings is not None},
        ),
        model=settings.get('model') if settings is not None else None,
        thinking=settings.get('thinking') if settings is not None else None,
        candidate_guidance=settings.get('candidate_guidance') if settings is not None else None,
    )


def verify_command(op: ap.AdmitOp) -> bool | dict[str, Any]:
    command = op.arguments.get('command')
    result = match_or_fork_trigger(command, lambda stmt: verification_stage_index(stmt) is not None)
    if isinstance(result, ap.ForkTrigger):
        return ap.Admit.deferred(result)
    return bool(result)


def _truncate_baseline_notification(text: str) -> str:
    if len(text) <= _BASELINE_MAX_CHARS:
        return text
    marker = '\n... [truncated {} chars] ...\n'
    kept = _BASELINE_MAX_CHARS - len(marker.format(len(text)))
    if kept >= 2:
        head = (kept + 1) // 2
        tail = kept // 2
        return text[:head] + marker.format(len(text) - kept) + text[-tail:]
    return text[:_BASELINE_MAX_CHARS]


def _baseline_salvageable(candidate_results: Sequence[ap.ToolRecord]) -> list[ap.DeliveredResult]:
    outputs = []
    for item in candidate_results:
        if not is_verification_entry(item) or item.status not in (ap.ActionStatus.SUCCEEDED, ap.ActionStatus.FAILED):
            continue
        result = item.result if isinstance(item.result, Mapping) and item.result else {'exit_code': item.exit_code}
        code = verification_outcome(item.arguments.get('command'), result)
        if code is not None:
            outputs.append((item, code, item.output_text))
    if not outputs:
        return []
    notice = (
        'Initial baseline verification:\nRan in an isolated unmodified initial-repository snapshot, '
        'so it does not reflect your edits and does not touch your workspace.\n'
    )
    for item, code, text in outputs:
        notice += (
            f"\nCommand: {item.arguments.get('command', '')}\n"
            f"Exit code: {code}\nOutput:\n{text}\n"
        )
    return [ap.DeliveredResult(id=outputs[0][0].action_id, notification=_truncate_baseline_notification(notice), files=())]


def _readonly_action(tool: str | None, arguments: Mapping[str, Any]) -> bool:
    if tool in ('read', 'grep', 'glob'):
        path = arguments.get('path', '.')
        return (
            isinstance(path, str)
            and '..' not in path.split('/')
            and (tool != 'read' or extract_info_set([{'name': tool, 'arguments': dict(arguments)}]).pure_readonly)
        )
    if tool == 'bash':
        command = arguments.get('command')
        return (
            isinstance(command, str)
            and bool(command.strip())
            and extract_info_set([{'name': tool, 'arguments': dict(arguments)}]).pure_readonly
            and workspace_shell_boundary(command)
        )
    return False


def admit_readonly_handoff(branch: ap.BranchView) -> bool:
    if branch.is_candidate or branch.steps_completed != 1:
        return False
    tools = [
        (entry.tool_name, entry.arguments)
        for entry in branch.recent_actions
        if entry.kind == 'tool_execution'
    ]
    return (
        all(
            sum(totals.values()) <= sum(name == tool for name, _ in tools)
            for tool, totals in branch.tool_counts.items()
        )
        and all(_readonly_action(tool, arguments) for tool, arguments in tools)
    )


def readonly_effect(effect: ap.EffectAction) -> ap.Effect:
    if _readonly_action(effect.tool, effect.arguments):
        return ap.Effect.allow()
    return ap.Effect.block('readonly_handoff')


def match_readonly_handoff(
    candidate: ap.CandidateFacts,
    candidate_results: Sequence[ap.ToolRecord],
) -> ap.Match:
    branch = candidate.branch
    stopped = (
        branch.status is ap.BranchStatusKind.BLOCKED
        and branch.blocked_reason in (ap.BlockedReason.EXTENT_REACHED, ap.BlockedReason.EFFECT_GATE)
    )
    failed = any(
        entry.kind == 'model_inference' and entry.status is ap.ActionStatus.FAILED
        for entry in candidate_results
    )
    if not stopped or failed:
        return ap.Match(ap.MatchVerdict.INCOMPATIBLE)
    for entry in candidate_results:
        tool = entry.tool_name
        args = entry.arguments
        ok = (
            entry.status is ap.ActionStatus.SUCCEEDED
            and entry.is_error is not True
            and (not isinstance(entry.result, Mapping) or entry.result.get('is_error') is not True)
        )
        if ok and _readonly_action(tool, args) and (tool != 'bash' or is_readonly_action(tool, dict(args))):
            return ap.Match(ap.MatchVerdict.COMPATIBLE)
    return ap.Match(ap.MatchVerdict.INCOMPATIBLE)


def dispose_readonly_handoff(candidates: list[ap.DisposeCandidate]) -> ap.Dispose:
    note = (
        'The preceding read-only exploration steps were executed by a fast scout model and may be incomplete. '
        'Independently verify all affected source files, domains, and tests before deciding on edits or finishing.'
    )
    promotable = lambda e: e.match.verdict == ap.MatchVerdict.COMPATIBLE and not e.yielded and e.candidate.full_acceptance_eligible
    has_winner = any(promotable(e) for e in candidates)
    return ap.Dispose({
        e.branch_id: ap.Promote(notification=note) if promotable(e) else (ap.Wait() if not has_winner and not e.is_finished else ap.Discard())
        for e in candidates
    })


def specagent_predict(
    history: ap.History,
    workspace: str,
    is_authority: bool,
    runtime_backends: Sequence[str],
    task_id: str,
    task_branches: Sequence[ap.CandidateSummary],
    policy_state: ap.PolicyState,
    policy_config: Mapping[str, Any],
) -> ap.PredictBatch | ap.WithState[ap.PredictBatch]:
    hist_recs = _with_delivered_results(history, policy_state, workspace)
    checks = [list(_history_verifications(entry, workspace)) for entry in hist_recs]
    edits = next(_unverified_mutations(hist_recs, checks, workspace), None) is not None
    phase = 'post_edit' if edits else 'pre_edit'
    failures = [False]
    if edits and policy_config.get('adaptive_dual_tool_speculation', True):
        failures.append(True)
    proposals = [_verification_proposal(failure, phase, policy_config) for failure in failures]

    patch: dict[str, Any] | None = None
    if (
        policy_config.get('baseline_enabled', True)
        and is_authority
        and 'filesystem' in runtime_backends
        and (task_id is None or policy_state.get('baseline_task') != task_id)
        and not any(
            (b.proposal_provenance or {}).get('label') == 'baseline_verification'
            and (b.status in (ap.BranchStatusKind.RUNNING, ap.BranchStatusKind.BLOCKED) or b.tool_counts.get('bash'))
            for b in task_branches
        )
    ):
        settings = _candidate_overrides(policy_config, 'baseline_')
        if settings is not None:
            proposals.append(ap.Proposal(
                model=settings.get('model'),
                thinking=settings.get('thinking'),
                base_chance_id='initial',
                candidate_guidance=(
                    'Based on the current task, run baseline tests covering the files or modules already '
                    'affected or likely to be affected (including files that may be modified next). Cover relevant test files '
                    'or modules rather than a single narrow test case, without running the entire repository suite. Stop as '
                    'soon as you have the test results; do not modify repository files.'
                ),
                provenance=ap.Provenance(source='rule', label='baseline_verification', extra={'max_steps': 4}),
            ))
            if task_id is not None:
                patch = {'baseline_task': task_id}

    batch = ap.PredictBatch(proposals)
    return ap.WithState(batch, patch) if patch is not None else batch


def verify_extent(
    progress: ap.Progress,
    result_facts: ap.ResultFacts,
    semantic_facts: ap.SemanticFacts,
) -> ap.Extent:
    model_boundary = progress.phase is ap.Phase.MODEL_INFERENCE or semantic_facts.next_action_kind == 'model_inference'
    completed = list(result_facts.completed_tools)
    provenance = semantic_facts.proposal_provenance or {}
    workspace = semantic_facts.workspace
    if provenance.get('label') == 'baseline_verification':
        limit = (provenance.get('extra') or {}).get('max_steps', 4)
        done = any(
            is_verification_entry(entry)
            and workspace_verification(entry.arguments.get('command'), workspace)
            and verification_outcome(entry.arguments.get('command'), entry.result if isinstance(entry.result, Mapping) and entry.result else {'exit_code': entry.exit_code, 'content': entry.output_text}) is not None
            for entry in completed
        )
        return ap.Extent.STOP if model_boundary and (progress.steps_completed >= limit or done) else ap.Extent.CONTINUE
    if semantic_facts.yielded:
        return ap.Extent.STOP if model_boundary else ap.Extent.CONTINUE
    if semantic_facts.speculation_kind == 'tool_execution' and semantic_facts.next_action_kind == 'tool_execution':
        if is_verification_call(semantic_facts.next_action_name, semantic_facts.arguments):
            for index in range(len(completed) - 1, -1, -1):
                mutation = completed[index]
                if _mutation(mutation, workspace):
                    verified = any(
                        _started_after(entry.started_at_ms, mutation.timestamp_ms)
                        and is_verification_entry(entry)
                        and workspace_verification(entry.arguments.get('command'), workspace)
                        and verification_outcome(
                            entry.arguments.get('command'),
                            entry.result if isinstance(entry.result, Mapping) and entry.result else {'exit_code': entry.exit_code, 'content': entry.output_text},
                        ) == 0
                        for entry in completed[index + 1:]
                    )
                    return ap.Extent.STOP if verified else ap.Extent.CONTINUE
            return ap.Extent.STOP
    if completed and should_stop_degraded(completed, semantic_facts.next_action)[0]:
        return ap.Extent.STOP
    return ap.Extent.CONTINUE


def specagent_match(
    proposal: ap.ProposalView,
    candidate: ap.CandidateFacts,
    authority: ap.CandidateFacts,
    candidate_results: Sequence[ap.ToolRecord],
    evidence: Any,
    authority_outcome: Any,
    workspace: str,
    history: ap.History = (),
    authority_observations: Sequence[ap.ToolRecord] | None = None,
    action_freshness: ap.ActionFreshness | None = None,
    policy_state: ap.PolicyState | None = None,
    policy_config: Mapping[str, Any] | None = None,
) -> ap.Match:
    outcome = (evidence or {}).get('outcome', authority_outcome) if isinstance(evidence, Mapping) else authority_outcome
    label = (proposal.provenance or {}).get('label')
    if label == 'baseline_verification':
        return ap.Match.incompatible(salvageable_results=_baseline_salvageable(candidate_results))
    state = policy_state if policy_state is not None else ap.PolicyState({})
    hist_recs = _with_delivered_results(history, state, workspace)
    fresh = action_freshness if action_freshness is not None else ap.ActionFreshness._from_raw(None)
    safe = _salvageable_results(
        candidate,
        candidate_results,
        hist_recs,
        authority_observations,
        fresh,
        workspace,
        outcome,
        policy_config or {},
    )
    if isinstance(outcome, Mapping) and label == 'verification_pass':
        code = verification_outcome(authority.arguments.get('command'), outcome, compound=True)
        if code == 0:
            return ap.Match.compatible(salvageable_results=safe)
    return ap.Match.incompatible(salvageable_results=safe)


def _salvageable_results(
    candidate: ap.CandidateFacts,
    candidate_results: Sequence[ap.ToolRecord],
    history: Sequence[ap.ToolRecord],
    observations: Sequence[ap.ToolRecord] | None,
    freshness: ap.ActionFreshness,
    workspace: str,
    outcome: Any,
    policy_config: Mapping[str, Any],
) -> list[ap.DeliveredResult]:
    actions = [entry for entry in candidate_results if entry.tool_name]
    if not actions:
        return []
    own_obs = list(observations or ())
    observed_ids = {entry.action_id for entry in own_obs if entry.action_id}
    merged_history = sorted(
        [*(entry for entry in history if entry.action_id not in observed_ids), *own_obs],
        key=lambda e: e.timestamp_ms,
    )
    last_edit_ts = next((e.timestamp_ms for e in reversed(merged_history) if _mutation(e, workspace)), None)
    readonly = filter_novel_readonly(
        actions,
        observations if observations is not None else merged_history,
        workspace=workspace,
        authority_after=last_edit_ts,
        authority_summaries=observations is None,
        include_shell_references=True,
        mutation=lambda e: _mutation(e, workspace),
        exclude_candidate=lambda e: is_verification_entry(e) or (
            e.tool_name == 'bash' and contains_verification(str(e.arguments.get('command') or ''))
        ),
    )
    if freshness.available:
        readonly = [e for e in readonly if not freshness.is_tainted(e.get('action_id'))]

    yielded = set(candidate.yielded_action_ids)
    latest: dict[Any, dict[str, Any]] = {}
    for entry in readonly:
        name, args = entry['tool_name'], entry['arguments']
        key = (name, args.get('command') or args.get('path'), args.get('offset'), args.get('limit'), entry_output(entry))
        latest.pop(key, None)
        latest[key] = entry

    max_chars = policy_config.get('max_notification_chars', 12000)
    max_batch_chars = policy_config.get('max_batch_chars', 24000)
    batch_chars = 0
    results: list[ap.DeliveredResult] = []
    for entry in latest.values():
        if entry['action_id'] in yielded:
            continue
        output = entry['cropped_output'] if 'cropped_output' in entry else entry_output(entry)
        name, args = entry['tool_name'], entry['arguments']
        target = args.get('command') or args.get('path')
        if not target or not output.strip():
            continue
        label = entry.get('cropped_label', f'{name} {target}')
        notification = f'{_REFERENCE_HEADER} {label}\n{output}'
        if max_chars is not None and len(notification) > max_chars:
            notification = notification[:max_chars]
        batch_chars += len(notification)
        if results and max_batch_chars and batch_chars > max_batch_chars:
            break
        results.append(ap.DeliveredResult(id=entry['action_id'], notification=notification, files=()))
    return results


def specagent_dispose(
    candidates: list[ap.DisposeCandidate],
    authority_outcome: Any,
) -> ap.Dispose:
    raw: dict[str, ap.Disposition] = {}
    for cand in candidates:
        provenance = cand.proposal.provenance or {}
        if provenance.get('label') == 'baseline_verification':
            if not cand.is_finished:
                raw[cand.branch_id] = ap.Yield()
            else:
                results = list(cand.match.salvageable_results)
                raw[cand.branch_id] = ap.Salvage(results=results) if results else ap.Discard()
            continue

        model = cand.proposal.model
        authority_model = authority_outcome.get('model') if isinstance(authority_outcome, Mapping) else None
        fast = model != authority_model if model else bool((provenance.get('extra') or {}).get('uses_candidate_model'))
        if (
            cand.match.verdict == ap.MatchVerdict.COMPATIBLE
            and not fast
            and not cand.yielded
            and cand.candidate.full_acceptance_eligible
        ):
            raw[cand.branch_id] = ap.Promote()
            continue
        safe = list(cand.match.salvageable_results)
        raw[cand.branch_id] = ap.Salvage(results=safe) if safe else ap.Discard()
    return ap.Dispose(raw)
