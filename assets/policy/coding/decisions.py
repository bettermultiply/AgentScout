"""Coding policy for the explore → modify → verify cycle."""
from __future__ import annotations

from collections.abc import Mapping, Sequence
from typing import Any

import ascout_policy as ap
from ascout_policy.coding_verification import (
    _candidate_overrides,
    _completed_verification,
    _deliverable_results,
    _history_verifications,
    _mutation,
    _output,
    _passing_verification,
    _render_baseline_output,
    _succeeded,
    _truncate_baseline_notification,
    _verification_entry,
    _verification_exit_code,
    _verification_proposal,
    _with_delivered_results,
    _words,
    _workspace_verification,
    _workspace_verification_exit,
    effect as _base_effect,
    match_proposal as _base_match_proposal,
    verify_command as _base_verify_command,
)
from ascout_policy.degradation import should_stop_degraded
from ascout_policy.post_edit_test import (
    POST_EDIT_TEST,
    detect_stage,
    match_verification,
    predict_verification,
    verification_proposal,
    verification_running,
)
from ascout_policy.shell_observations import is_literal_readonly, split_literal_and


def _tool_dict(entry: ap.ToolRecord) -> dict[str, Any]:
    status = entry.status.value if isinstance(entry.status, ap.ActionStatus) else entry.status
    return {
        'action_id': entry.action_id,
        'kind': entry.kind,
        'action_kind': entry.kind,
        'tool_name': entry.tool_name,
        'status': status,
        'arguments': dict(entry.arguments),
        'exit_code': entry.exit_code,
        'output_text': entry.output_text,
        'is_error': entry.is_error,
        'timestamp_ms': entry.timestamp_ms,
        'started_at_ms': entry.started_at_ms,
        'role': entry.role,
        'custom_type': entry.custom_type,
        'content': entry.content,
        'result': entry.result,
        'evidence': entry.evidence,
    }


def _branch_summary_dict(b: ap.CandidateSummary) -> dict[str, Any]:
    return {
        'branch_id': b.branch_id,
        'yielded': b.yielded,
        'speculation_kind': b.speculation_kind,
        'proposal_provenance': dict(b.proposal_provenance) if b.proposal_provenance else None,
        'started_at_ms': b.started_at_ms,
        'active': b.status in (ap.BranchStatusKind.RUNNING, ap.BranchStatusKind.BLOCKED),
        'tool_counts': dict(b.tool_counts),
        'base_chance_id': b.base_chance_id,
    }


def _reads_dict(r: ap.ActionReads) -> dict[str, Any]:
    return {
        'by_action': [
            {'action_id': rec.action_id, 'paths': list(rec.paths), 'dir_listings': list(rec.dir_listings), 'truncated': rec.truncated}
            for rec in r.by_action
        ]
    }


def _writes_dict(w: ap.ActionWrites) -> dict[str, Any]:
    return {
        'by_action': [
            {'action_id': rec.action_id, 'paths': list(rec.paths), 'truncated': rec.truncated}
            for rec in w.by_action
        ]
    }


def _suffix_dict(s: ap.AuthoritySuffix) -> dict[str, Any]:
    aw = s.action_writes
    return {
        'fork_operation_id': s.fork_operation_id,
        'completed_actions': [_tool_dict(a) for a in s.completed_actions],
        'active_actions': [dict(a) for a in s.active_actions],
        'truncated': s.truncated,
        'action_writes': (
            {'paths': list(aw.paths), 'truncated': aw.truncated}
            if aw is not None and hasattr(aw, 'paths')
            else (dict(aw) if isinstance(aw, Mapping) else None)
        ),
    }


def _overlaps_dict(o: ap.UnchangedOverlaps) -> dict[str, Any]:
    return {'files': list(o.files), 'dirs': list(o.dirs)}


def _candidate_facts_dict(c: ap.CandidateFacts) -> dict[str, Any]:
    status_val = c.status.value if isinstance(c.status, ap.ActionStatus) else c.status
    branch_status = c.branch.status.value if isinstance(c.branch.status, ap.BranchStatusKind) else c.branch.status
    blocked_reason = c.branch.blocked_reason.value if isinstance(c.branch.blocked_reason, ap.BlockedReason) else c.branch.blocked_reason
    return {
        'branch': {
            'branch_id': c.branch.branch_id,
            'status': branch_status,
            'blocked_reason': blocked_reason,
            'execution_state': dict(c.branch.execution_state),
        },
        'yielded': c.yielded,
        'yielded_action_ids': list(c.yielded_action_ids),
        'reused_source_actions': list(c.reused_source_actions),
        'active_tools': [dict(t) for t in c.active_tools],
        'action_id': c.action_id,
        'action_kind': c.action_kind,
        'status': status_val,
        'speculation_kind': c.speculation_kind,
        'model': c.model,
        'result': c.result,
        'evidence': c.evidence,
        'usage': dict(c.usage),
        'tool_calls': [dict(t) for t in c.tool_calls],
        'pairing': dict(c.pairing),
        'full_acceptance_eligible': c.full_acceptance_eligible,
        'reattached': c.reattached,
        'tool_reuse_eligible': c.tool_reuse_eligible,
        'round_boundary': c.round_boundary,
        'arguments': dict(c.arguments),
        'claimed_targets': list(c.claimed_targets),
    }


def _detect_stage(history, current_op, readonly_reset_steps, workspace, *, mutations=None):
    stage, main_command, unverified = detect_stage(
        history, current_op, readonly_reset_steps, workspace,
        history_verifications=_history_verifications, unverified_mutations=_unverified_mutations_compat,
        succeeded=_succeeded, words=_words,
    )
    if mutations is not None:
        mutations.extend(unverified)
    return stage, main_command, bool(unverified)


def _unverified_mutations_compat(history, verifications, workspace):
    from ascout_policy.coding_verification import _unverified_mutations
    return _unverified_mutations(history, verifications, workspace)


def _fast_model_text(capabilities: ap.Capabilities | None, prompt: str, max_tokens: int) -> str | None:
    try:
        return capabilities.model_complete({
            'provider': 'deepseek',
            'model': 'deepseek-flash',
            'prompt': prompt,
            'max_tokens': max_tokens,
        })['text']
    except (AttributeError, KeyError, OSError, RuntimeError, ValueError):
        return None


def _predict_verification(history, mutations, main_command, workspace, capabilities, *,
                          allow_simple_remaining=False, edit_only=False):
    return predict_verification(
        history, mutations, main_command, workspace, capabilities,
        complete=_fast_model_text, output=_output, workspace_verification=_workspace_verification,
        allow_simple_remaining=allow_simple_remaining, edit_only=edit_only,
    )


def predict(
    chance: ap.ChanceInfo,
    history: ap.History,
    workspace: str,
    active_branches: Sequence[ap.CandidateSummary],
    authority_active_tools: Sequence[ap.ToolRecord],
    policy_state: ap.PolicyState,
    policy_config: Mapping[str, Any],
    capabilities: ap.Capabilities | None,
) -> dict[str, Any]:
    return _predict(
        chance, history, workspace, active_branches, authority_active_tools,
        policy_state, policy_config, capabilities, use_history=False,
    )


def predict_from_history(
    chance: ap.ChanceInfo,
    history: ap.History,
    workspace: str,
    active_branches: Sequence[ap.CandidateSummary],
    authority_active_tools: Sequence[ap.ToolRecord],
    policy_state: ap.PolicyState,
    policy_config: Mapping[str, Any],
    capabilities: ap.Capabilities | None,
) -> dict[str, Any]:
    return _predict(
        chance, history, workspace, active_branches, authority_active_tools,
        policy_state, policy_config, capabilities, use_history=True,
    )


def _predict(
    chance: ap.ChanceInfo,
    history: ap.History,
    workspace: str,
    active_branches: Sequence[ap.CandidateSummary],
    authority_active_tools: Sequence[ap.ToolRecord],
    policy_state: ap.PolicyState,
    policy_config: Mapping[str, Any],
    capabilities: ap.Capabilities | None,
    *,
    use_history: bool,
) -> dict[str, Any]:
    chance_dict = {'kind': chance.kind, 'name': chance.name, 'arguments': dict(chance.arguments)}
    branches = [_branch_summary_dict(b) for b in active_branches]
    process = {
        'workspace': workspace,
        'active_branches': branches,
        'authority_active_tools': [_tool_dict(t) for t in authority_active_tools],
    }
    raw_history = [_tool_dict(e) for e in history]
    data_stub = {'context': {'policy_state': dict(policy_state), 'workspace': workspace}}
    hist = _with_delivered_results(raw_history, data_stub)
    mutations: list[Any] = []
    stage, main_command, edits = _detect_stage(
        hist, chance_dict, policy_config.get('readonly_reset_steps', 2), workspace, mutations=mutations,
    )
    if stage == 'verify':
        command = chance.arguments.get('command')
        if not _workspace_verification(command, workspace):
            return {'abstain': True, 'reason': 'non_workspace_verification'}
        phase, failures = ('post_edit' if edits else 'pre_edit'), [False]
        if edits and policy_config.get('adaptive_dual_tool_speculation', True):
            failures.append(True)
        proposals = [_verification_proposal(failure, phase, dict(policy_config)) for failure in failures]
        return {'generation': 'batch', 'proposals': proposals}

    if chance.kind not in ('model_inference', 'modelinference'):
        return {'abstain': True, 'reason': 'unrecognized_command'}
    if stage in ('modify_ready', 'modify_early'):
        if verification_running(process):
            return {'abstain': True, 'reason': 'verification_running'}
        test_enabled = policy_config.get('active_post_edit_test', True)
        modify_enabled = policy_config.get('speculate_early_modify', False)
        if test_enabled or modify_enabled:
            command = main_command if use_history and test_enabled and _workspace_verification(main_command, workspace) else None
            simple_remaining = False
            if not use_history or (command is None and modify_enabled):
                predicted_command, simple_remaining = _predict_verification(
                    hist, mutations, main_command, workspace, capabilities,
                    allow_simple_remaining=modify_enabled, edit_only=use_history or not test_enabled,
                )
                if not use_history:
                    command = predicted_command
            if test_enabled and command:
                return {'generation': 'batch', 'proposals': [verification_proposal(command)]}
            if (
                simple_remaining
                and modify_enabled
                and not any(not b['yielded'] and b['speculation_kind'] == 'model_inference' for b in branches)
            ):
                settings = _candidate_overrides(dict(policy_config), 'early_modify_')
                if settings is not None:
                    return {'generation': 'batch', 'proposals': [{'candidate_guidance': None, **settings}]}
            return {
                'abstain': True,
                'reason': stage if stage == 'modify_early' and not modify_enabled else 'verification_not_ready',
            }
        return {'abstain': True, 'reason': 'verification_disabled'}

    if stage == 'explore' and any(
        not b['yielded']
        and b['speculation_kind'] == 'model_inference'
        and (b.get('proposal_provenance') or {}).get('label') != 'active_post_edit_test'
        for b in branches
    ):
        return {'abstain': True, 'reason': 'active_explore_branch'}

    candidate_count = policy_config.get('candidate_count', 1)
    if candidate_count <= 0:
        return {'abstain': True, 'reason': 'candidate_count_disabled'}
    settings = _candidate_overrides(dict(policy_config), '')
    if settings is None:
        return {'abstain': True, 'reason': 'candidate_model_disabled'}
    if stage == 'explore' and (guidance := policy_config.get('explore_candidate_guidance')):
        settings['candidate_guidance'] = guidance
    return {'generation': 'batch', 'proposals': [dict(settings) for _ in range(candidate_count)]}


def extent(
    progress: ap.Progress,
    result_facts: ap.ResultFacts,
    semantic_facts: ap.SemanticFacts,
) -> ap.Extent:
    phase = progress.phase.value if isinstance(progress.phase, ap.Phase) else progress.phase
    next_action = dict(semantic_facts.next_action or {})
    kind = semantic_facts.next_action_kind or phase
    model_boundary = phase == 'model_inference' or kind == 'model_inference'
    completed = [_tool_dict(item) for item in result_facts.completed_tools]
    if semantic_facts.prediction_kind == 'predicted_tool_calls' and model_boundary:
        return ap.Extent.STOP
    if (
        semantic_facts.speculation_kind == 'model_inference'
        and model_boundary
        and len(completed) == 1
        and _verification_entry(completed[0])
    ):
        return ap.Extent.STOP

    provenance = dict(semantic_facts.proposal_provenance or {})
    if provenance.get('label') == 'baseline_verification':
        limit = provenance['extra']['max_steps']
        done = any(_completed_verification(entry, semantic_facts.workspace) for entry in completed)
        return ap.Extent.STOP if model_boundary and (progress.steps_completed >= limit or done) else ap.Extent.CONTINUE
    if semantic_facts.yielded:
        return ap.Extent.STOP if model_boundary else ap.Extent.CONTINUE
    if semantic_facts.speculation_kind == 'tool_execution' and kind == 'tool_execution':
        if _verification_entry({'tool_name': semantic_facts.next_action_name, 'arguments': dict(semantic_facts.arguments)}):
            workspace = semantic_facts.workspace
            for index in range(len(completed) - 1, -1, -1):
                mutation = completed[index]
                if _mutation(mutation, workspace):
                    verified = any(_passing_verification(entry, mutation, workspace) for entry in completed[index + 1:])
                    return ap.Extent.STOP if verified else ap.Extent.CONTINUE
            return ap.Extent.STOP
    if completed and should_stop_degraded(completed, next_action)[0]:
        return ap.Extent.STOP
    return ap.Extent.CONTINUE


def rebalance(
    active: Sequence[ap.CandidateSummary],
    paused: Sequence[ap.CandidateSummary],
    scheduling: ap.SchedulingView,
    policy_config: Mapping[str, Any],
) -> list[ap.RebalanceAction]:
    last_edit = max(
        (entry.timestamp_ms for entry in scheduling.authority_recent_actions if _mutation(_tool_dict(entry), None)),
        default=0,
    )
    failed_limit = policy_config.get('preempt_failed_tools', 2)
    preempt = [
        branch for branch in (*active, *paused)
        if branch.tool_counts.get('failed', 0) >= failed_limit
        or (
            branch.yielded
            and branch.speculation_kind == 'model_inference'
            and branch.base_chance_id != 'initial'
            and last_edit > branch.started_at_ms
        )
    ]
    removed = {branch.branch_id for branch in preempt}
    waiting = scheduling.waiting_chance
    limit = policy_config['max_active_candidates']
    running = [branch for branch in active if branch.branch_id not in removed]
    excess = max(0, len(running) - limit + int(bool(waiting and limit > 0)))
    yielding = sorted(
        (branch for branch in running if branch.yielded),
        key=lambda branch: (branch.started_at_ms, branch.branch_id),
    )
    evicted = yielding[:excess]
    available = max(0, limit - len(running) + len(evicted) - int(bool(waiting)))
    resumable = sorted(
        (branch for branch in paused if branch.branch_id not in removed),
        key=lambda branch: (branch.started_at_ms, branch.branch_id),
    )
    return (
        [ap.RebalanceAction(branch_id=b.branch_id, action=ap.RebalanceOp.PREEMPT) for b in (*preempt, *evicted)]
        + [ap.RebalanceAction(branch_id=b.branch_id, action=ap.RebalanceOp.RESUME) for b in resumable[:available]]
    )


def _matched_tool_pairs(calls, actions, candidate, workspace):
    """Pair completed tools in execution order and keep their effect dependencies together."""
    if not calls or not candidate.get('tool_reuse_eligible'):
        return None, False
    if any(not isinstance(call.get('id'), str) for call in calls):
        return None, False

    def relative(path):
        return isinstance(path, str) and all(piece not in ('', '.', '..') and '\0' not in piece for piece in path.split('/'))

    def separate(path, other):
        return relative(other) and path != other and not path.startswith(other + '/') and not other.startswith(path + '/')

    def pair(source, target, running=False):
        name, args = source.get('tool_name'), source.get('arguments') or {}
        target_args = target.get('arguments') or {}
        if name != target.get('name'):
            return None
        result = source.get('result') or {}
        code = _verification_exit_code(result)
        if not running and (source.get('status') not in ('succeeded', 'failed') or type(result.get('is_error')) is not bool):
            return None
        mapping = {'source_action_id': source['action_id'], 'target_action_id': target['id']}
        if name == 'write' and args == target_args and len(calls) > 1:
            path = args.get('path')
            if (
                isinstance(workspace, str)
                and workspace.startswith('/')
                and relative(path)
                and set(args) == {'path', 'content'}
                and isinstance(args['content'], str)
                and (running or not result['is_error'])
                and all(
                    call is target or call['name'] == 'read' and separate(path, (call.get('arguments') or {}).get('path'))
                    for call in calls
                )
            ):
                return mapping, path
        if name != 'bash' or (not running and (code is None or (code != 0) != result['is_error'])):
            return None
        command = args.get('command')
        if not is_literal_readonly(command):
            return None
        if args == target_args and len(calls) > 1:
            return mapping, None
        parts = split_literal_and(target_args.get('command'))
        if not parts or {**args, 'command': target_args['command']} != target_args:
            return None
        if command == parts[0]:
            if running or code == 0:
                mapping.update(arguments={**target_args, 'command': ' && '.join(parts[1:])}, output_position='before')
            return mapping, None
        if command == parts[-1]:
            mapping.update(arguments={**target_args, 'command': ' && '.join(parts[:-1])}, output_position='after')
            return mapping, None
        return None

    active = candidate.get('active_tools') or []
    if active:
        return None, not actions and any(
            entry.get('started_at_ms') is not None and pair(entry, target, True)
            for entry in active
            for target in calls
        )
    available = iter(calls)
    pairs = []
    for entry in actions:
        for target in available:
            paired = pair(entry, target)
            if paired:
                pairs.append(paired)
                break
        else:
            return None, False
    if not pairs:
        return None, False
    return [{'mapping': mapping, 'file_dependency': dependency} for mapping, dependency in pairs], False


def _match_model(proposal_dict, outcome, context):
    candidate = context.get('candidate') or {}
    calls = outcome.get('tool_calls') if isinstance(outcome, dict) else None
    actions = [entry for entry in context.get('candidate_results', []) if entry.get('tool_name')]
    payload = proposal_dict.get('payload')
    if payload is None:
        payload = candidate.get('result')
    payload = payload if isinstance(payload, dict) else {}
    predicted = candidate.get('tool_calls') if proposal_dict.get('payload') is None else payload.get('tool_calls')
    predicted = predicted or []
    proactive = (proposal_dict.get('provenance') or {}).get('label') == POST_EDIT_TEST
    workspace = context.get('workspace')
    pairs, running = _matched_tool_pairs(calls, actions, candidate, workspace)
    if pairs:
        return {'verdict': 'compatible', 'details': {'matched_tool_pairs': pairs}}
    if running:
        return {
            'verdict': 'indeterminate',
            'details': {'matching_tool_running': True, 'audit': 'waiting for matching candidate tool result'},
        }
    sole_check = (
        len(predicted) == 1
        and predicted[0].get('name') == 'bash'
        and _workspace_verification((predicted[0].get('arguments') or {}).get('command'), workspace)
        and payload.get('content') == predicted
    )
    if proactive or sole_check:
        if len(calls or []) > 1:
            return {'verdict': 'incompatible'}
        verdict = match_verification(
            predicted, outcome, actions, candidate, workspace,
            mutation=_mutation, verification_exit=_workspace_verification_exit,
        )
        if proactive or verdict['verdict'] != 'incompatible':
            return verdict

    if not candidate.get('yielded', False) and calls:
        return {'verdict': 'indeterminate'}
    verdict_str = 'incompatible' if isinstance(outcome, dict) and calls == [] else 'indeterminate'
    return {'verdict': verdict_str}


def match_proposal(
    proposal: ap.ProposalView,
    candidate: ap.CandidateFacts,
    authority: ap.CandidateFacts,
    candidate_results: Sequence[ap.ToolRecord],
    authority_outcome: Any,
    evidence: Any,
    workspace: str,
    policy_config: Mapping[str, Any],
    capabilities: ap.Capabilities | None,
) -> dict[str, Any]:
    outcome = (evidence or {}).get('outcome', authority_outcome)
    proposal_dict = {
        'payload': proposal.payload,
        'provenance': dict(proposal.provenance) if proposal.provenance else None,
        'model': proposal.model,
        'thinking': proposal.thinking,
        'candidate_guidance': None,
        'base_chance_id': proposal.base_chance_id,
    }
    context = {
        'candidate': _candidate_facts_dict(candidate),
        'authority': _candidate_facts_dict(authority),
        'candidate_results': [_tool_dict(r) for r in candidate_results],
        'authority_outcome': authority_outcome,
        'workspace': workspace,
    }
    if candidate.speculation_kind == 'model_inference':
        return _match_model(proposal_dict, outcome, context)
    return _base_match_proposal(
        {'proposal': proposal_dict, 'evidence': dict(evidence) if evidence else {}, 'context': context},
        policy_config=policy_config,
        capabilities=capabilities,
    )


def _to_delivered(items: list[dict[str, Any]]) -> list[ap.DeliveredResult]:
    return [
        ap.DeliveredResult(id=item['id'], notification=item['notification'], files=list(item.get('files') or ()))
        for item in items
    ]


def _dispose_one(
    entry: ap.DisposeCandidate,
    history_dicts: list[dict[str, Any]],
    obs_dicts: list[dict[str, Any]] | None,
    authority_suffix_dict: dict[str, Any],
    reads_dict: dict[str, Any],
    writes_dict: dict[str, Any],
    overlaps_dict: dict[str, Any],
    authority_outcome: Any,
    workspace: str,
    policy_state_dict: dict[str, Any],
    policy_config: Mapping[str, Any],
) -> ap.Disposition:
    cand = entry.candidate
    cand_dict = _candidate_facts_dict(cand)
    provenance = entry.proposal.provenance or {}
    details = (entry.match.details if entry.match else None) or {}
    cand_ctx = {
        'history': history_dicts,
        'authority_observations': obs_dicts,
        'authority_suffix': authority_suffix_dict,
        'candidate_results': [_tool_dict(r) for r in entry.candidate_results],
        'action_reads': reads_dict,
        'action_writes': writes_dict,
        'unchanged_overlaps': overlaps_dict,
        'authority_outcome': authority_outcome,
        'workspace': workspace,
        'policy_state': policy_state_dict,
    }
    model = entry.proposal.model or (
        entry.proposal.payload.get('model') if isinstance(entry.proposal.payload, Mapping) else None
    )
    authority_model = authority_outcome.get('model') if isinstance(authority_outcome, Mapping) else None
    fast = model != authority_model if model else bool((provenance.get('extra') or {}).get('uses_candidate_model'))
    accepted = entry.resolution == 'accepted'

    if accepted and details.get('matched_tool_pairs'):
        pairs = details['matched_tool_pairs']
        return ap.Salvage(
            reuse_tool_result=[
                ap.ToolReuse(
                    source_action_id=p['mapping']['source_action_id'],
                    target_action_id=p['mapping']['target_action_id'],
                    arguments=p['mapping'].get('arguments'),
                    output_position=p['mapping'].get('output_position'),
                )
                for p in pairs
            ],
            results=[
                ap.DeliveredResult(id=p['mapping']['source_action_id'], notification='Matching tool result transferred.')
                for p in pairs
                if p.get('file_dependency') is None
            ],
        )

    if accepted and (not fast or details.get('matched_tool_calls')):
        return ap.Promote()
    if details.get('verification_running') or details.get('matching_tool_running'):
        return ap.Wait()
    if entry.resolution in ('extent_reached', 'indeterminate') and authority_outcome is None and not entry.yielded:
        return ap.Wait()
    if (
        entry.resolution == 'indeterminate'
        and cand.speculation_kind == 'model_inference'
        and not entry.yielded
        and isinstance(authority_outcome, Mapping)
        and authority_outcome.get('tool_calls')
    ):
        return ap.Yield()

    if provenance.get('label') == 'active_post_edit_test':
        safe = _deliverable_results(cand_ctx, cand_dict, dict(policy_config), outcome=authority_outcome, references=False)
        return ap.Salvage(results=_to_delivered(safe)) if safe else ap.Discard()

    stopped = (
        entry.resolution in ('preempted', 'extent_reached')
        or (cand.branch.status is ap.BranchStatusKind.BLOCKED and cand.branch.blocked_reason is ap.BlockedReason.EXTENT_REACHED)
        or cand.branch.execution_state.get('turn_active') is False
    )
    safe = _deliverable_results(cand_ctx, cand_dict, dict(policy_config), outcome=authority_outcome)
    if not accepted and cand.speculation_kind == 'model_inference' and (not stopped or cand.round_boundary):
        return ap.Yield(results=_to_delivered(safe))
    return ap.Salvage(results=_to_delivered(safe)) if safe else ap.Discard()


def _notification_only_salvage(disp: ap.Salvage) -> bool:
    return not disp.reuse_tool_result and disp.model_output is None and all(not r.files for r in disp.results)


def _finalize_dispose(candidates: list[ap.DisposeCandidate], raw: dict[str, ap.Disposition]) -> ap.Dispose:
    promote_winner = next((c.branch_id for c in candidates if isinstance(raw[c.branch_id], ap.Promote)), None)
    if promote_winner is None:
        return ap.Dispose(raw)
    out: dict[str, ap.Disposition] = {}
    for c in candidates:
        bid = c.branch_id
        disp = raw[bid]
        if bid == promote_winner:
            out[bid] = disp
        elif isinstance(disp, (ap.Wait, ap.Promote)):
            out[bid] = ap.Discard()
        elif isinstance(disp, ap.Salvage):
            out[bid] = disp if _notification_only_salvage(disp) else ap.Discard()
        elif isinstance(disp, ap.Yield):
            if disp.results and not disp.reuse_tool_result and all(not r.files for r in disp.results):
                out[bid] = ap.Salvage(results=disp.results)
            else:
                out[bid] = ap.Discard()
        else:
            out[bid] = disp
    return ap.Dispose(out)


def dispose(
    candidates: list[ap.DisposeCandidate],
    history: ap.History,
    authority_outcome: Any,
    authority_observations: Sequence[ap.ToolRecord],
    authority_suffix: ap.AuthoritySuffix,
    action_reads: ap.PerBranch[ap.ActionReads],
    action_writes: ap.PerBranch[ap.ActionWrites],
    unchanged_overlaps: ap.PerBranch[ap.UnchangedOverlaps],
    workspace: str,
    policy_state: ap.PolicyState,
    policy_config: Mapping[str, Any],
) -> ap.Dispose:
    history_dicts = [_tool_dict(e) for e in history]
    obs_dicts = [_tool_dict(e) for e in authority_observations] if authority_observations is not None else None
    suffix_dict = _suffix_dict(authority_suffix)
    state_dict = dict(policy_state)
    raw = {
        entry.branch_id: _dispose_one(
            entry,
            history_dicts,
            obs_dicts,
            suffix_dict,
            _reads_dict(action_reads[entry.branch_id]),
            _writes_dict(action_writes[entry.branch_id]),
            _overlaps_dict(unchanged_overlaps[entry.branch_id]),
            authority_outcome,
            workspace,
            state_dict,
            policy_config,
        )
        for entry in candidates
    }
    return _finalize_dispose(candidates, raw)


def verify_command(op: ap.AdmitOp, policy_config: Mapping[str, Any], capabilities: ap.Capabilities | None) -> dict[str, Any]:
    return _base_verify_command(
        {'op': {'kind': op.kind, 'name': op.name, 'arguments': dict(op.arguments)}},
        policy_config=policy_config,
        capabilities=capabilities,
    )


def effect(effect: ap.EffectAction, policy_config: Mapping[str, Any], capabilities: ap.Capabilities | None) -> dict[str, Any]:
    return _base_effect(
        {'effect': {'tool': effect.tool, 'arguments': dict(effect.arguments), 'kind': effect.kind}},
        policy_config=policy_config,
        capabilities=capabilities,
    )


def baseline_admit(
    branch: ap.BranchView,
    user_task: ap.UserTask,
    policy_state: ap.PolicyState,
    policy_config: Mapping[str, Any],
) -> bool:
    if not policy_config.get('baseline_enabled', True):
        return False
    if branch.is_candidate or branch.assumption_depth > 0:
        return False
    return bool(user_task.prompts) and policy_state.get('baseline_prompt_count') != len(user_task.prompts)


def baseline_predict(
    user_task: ap.UserTask,
    policy_state: ap.PolicyState,
    policy_config: Mapping[str, Any],
) -> dict[str, Any]:
    if not policy_config.get('baseline_enabled', True):
        return {'abstain': True, 'reason': 'baseline_disabled'}
    settings = _candidate_overrides(dict(policy_config), 'baseline_')
    if settings is None:
        settings = _candidate_overrides(dict(policy_config), '')
    if settings is None:
        return {'abstain': True, 'reason': 'candidate_model_disabled'}
    result = {
        'generation': 'batch',
        'proposals': [{
            **settings,
            'base_chance_id': 'initial',
            'provenance': {'source': 'rule', 'label': 'baseline_verification', 'extra': {'max_steps': 4}},
        }],
    }
    if user_task.prompts:
        return {'result': result, 'policy_state_patch': {'baseline_prompt_count': len(user_task.prompts)}}
    return result


def baseline_extent(
    progress: ap.Progress,
    result_facts: ap.ResultFacts,
    semantic_facts: ap.SemanticFacts,
) -> ap.Extent:
    phase = progress.phase.value if isinstance(progress.phase, ap.Phase) else progress.phase
    model_boundary = phase == 'model_inference' or semantic_facts.next_action_kind == 'model_inference'
    completed = [_tool_dict(e) for e in result_facts.completed_tools]
    if model_boundary and (
        progress.steps_completed >= 4
        or any(_completed_verification(entry, semantic_facts.workspace) for entry in completed)
    ):
        return ap.Extent.STOP
    return ap.Extent.CONTINUE


def baseline_dispose(candidates: list[ap.DisposeCandidate]) -> ap.Dispose:
    raw: dict[str, ap.Disposition] = {}
    for entry in candidates:
        if not entry.is_finished and entry.resolution not in ('preempted', 'extent_reached', 'task_finished'):
            raw[entry.branch_id] = ap.Yield()
            continue
        outputs = []
        for item in entry.candidate_results:
            if item.tool_name != 'bash' or item.status not in (ap.ActionStatus.SUCCEEDED, ap.ActionStatus.FAILED):
                continue
            text = _render_baseline_output((item.result or {}).get('content') if isinstance(item.result, Mapping) else item.output_text)
            if text or item.exit_code is not None:
                outputs.append((item, item.exit_code, text))
        outputs = [item for item in outputs if item[1] in (0, 1)] or outputs
        if not outputs:
            raw[entry.branch_id] = ap.Discard()
            continue
        notice = (
            'Initial baseline verification:\nRan in an isolated unmodified initial-repository snapshot, '
            'so it does not reflect your edits and does not touch your workspace.\n'
        )
        for item, code, text in outputs:
            notice += (
                f"\nCommand: {item.arguments.get('command', '')}\n"
                f"Exit code: {code if code is not None else 'unavailable'}\nOutput:\n{text}\n"
            )
        raw[entry.branch_id] = ap.Salvage(
            results=[ap.DeliveredResult(id=outputs[0][0].action_id, notification=_truncate_baseline_notification(notice))]
        )
    return ap.Dispose(raw)
