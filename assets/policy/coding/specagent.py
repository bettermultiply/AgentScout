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
from decisions import (
    _baseline_salvageable,
    _candidate_overrides,
    _history_verifications,
    _mutation,
    _started_after,
    _unverified_mutations,
    _verification_proposal,
    _with_delivered_results,
)
from ascout_policy.verification import (
    contains_verification,
    is_verification_call,
    is_verification_entry,
    tool_succeeded,
    verification_outcome,
)

_REFERENCE_HEADER = 'Additional message for reference:'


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
        if settings is None:
            settings = _candidate_overrides(policy_config, '')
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
            and verification_outcome(entry.arguments.get('command'), entry.result if isinstance(entry.result, Mapping) else {'exit_code': entry.exit_code, 'content': entry.output_text}) is not None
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

        model = cand.proposal.model or (cand.proposal.payload.get('model') if isinstance(cand.proposal.payload, Mapping) else None)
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
