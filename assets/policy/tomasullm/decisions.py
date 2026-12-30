"""TomasuLLM-style drafting; only verified Pi workspace text reads can cross the frontier."""
from __future__ import annotations

import json
from collections.abc import Mapping, Sequence
from posixpath import join, normpath
from typing import Any

import ascout_policy as ap
from ascout_policy.guards import bash_commands, is_readonly_bash, workspace_shell_boundary

TOOL_RUNAHEAD = 'tool_runahead'
MODEL_ACTION_DRAFT = 'model_action_draft'


def _read_key(tool: str | None, arguments: Any, workspace: str = '') -> tuple[str, int | None, int | None] | None:
    if tool != 'read' or not isinstance(arguments, Mapping) or set(arguments) - {'path', 'offset', 'limit'}:
        return None
    path = arguments.get('path')
    if isinstance(path, str) and path.startswith('/') and workspace:
        ws = normpath(workspace)
        norm = normpath(path)
        if norm.startswith(ws + '/') and '..' not in path.split('/'):
            path = norm[len(ws) + 1:]
    if (not isinstance(path, str) or '\x00' in path
            or any(part in ('', '.', '..', '.git') for part in path.split('/'))
            or path.startswith(('~', '@'))):
        return None
    for key, minimum in (('offset', 1), ('limit', 0)):
        if key in arguments and (type(arguments[key]) is not int or arguments[key] < minimum):
            return None
    # Missing offset/limit is distinct from an explicit value. Do not rewrite shell or file paths.
    return path, arguments.get('offset'), arguments.get('limit')


def _speculatable_key(tool: str | None, arguments: Any, workspace: str = '') -> tuple[str, Any] | None:
    read = _read_key(tool, arguments, workspace)
    if read is not None:
        return 'read', read
    if tool == 'bash' and isinstance(arguments, Mapping) and set(arguments) == {'command'}:
        command = arguments.get('command')
        if is_readonly_bash(command):
            return 'bash', ' '.join(command.split())
    return None
def _dispatch_weight(tool: str | None, arguments: Mapping[str, Any]) -> int:
    if tool != 'bash':
        return 1
    weights = [5] if not arguments.get('command') else []
    for words in bash_commands(arguments.get('command')):
        if not words:
            continue
        binary = words[0].rsplit('/', 1)[-1]
        if binary in ('pytest', 'tox', 'cargo', 'make', 'ninja', 'bazel', 'gradle', 'mvn'):
            weights.append(30)
        elif binary in ('mypy', 'pyright', 'ruff', 'flake8', 'eslint', 'tsc'):
            weights.append(3)
        elif binary in ('rg', 'grep', 'find', 'cat', 'head', 'tail', 'ls', 'git', 'sed'):
            weights.append(1)
        else:
            weights.append(5)
    return max(weights, default=5)


def select_weighted(
    pending_chances: list[ap.PendingChance],
    scheduling: ap.SchedulingView,
    policy_config: Mapping[str, Any],
) -> list[str]:
    budget = min(policy_config['max_select_batch'],
                 policy_config['max_active_candidates'] - scheduling.active_candidate_count)
    if budget <= 0:
        return []

    # Recompute from the bounded, chronologically ordered authority sample window;
    # do not reapply last_ms on every controller epoch. These are priors, in ms.
    ema = {1: 250.0, 3: 750.0, 5: 1250.0, 30: 7500.0}
    for entry in scheduling.authority_recent_actions:
        start = entry.started_at_ms
        if entry.kind == 'tool_execution' and start is not None and entry.timestamp_ms >= start:
            weight = _dispatch_weight(entry.tool_name, entry.arguments)
            ema[weight] += 0.25 * (entry.timestamp_ms - start - ema[weight])

    def priority(chance: ap.PendingChance) -> tuple[float, int, str]:
        weight = _dispatch_weight(chance.tool_name, chance.arguments)
        return -(weight * ema[weight]), -chance.assumption_depth, chance.chance_id

    return [chance.chance_id for chance in sorted(pending_chances, key=priority)[:budget]]


def admit_tool_runahead(op: ap.AdmitOp, branch: ap.BranchView, policy_config: Mapping[str, Any]) -> bool:
    if op.name not in ('bash', 'read'):
        return False
    if branch.assumption_depth >= policy_config['chain_depth']:
        return False
    if op.name == 'read':
        return branch.assumption_depth > 0 and _speculatable_key(op.name, op.arguments) is not None
    if branch.assumption_depth == 0 and _dispatch_weight(op.name, op.arguments) < 5:
        return False
    return _speculatable_key(op.name, op.arguments) is not None or (
        isinstance(op.arguments.get('command'), str)
        and workspace_shell_boundary(op.arguments['command'])
        and bool(op.arguments['command'].strip())
    )


def admit_model_draft(branch: ap.BranchView) -> bool:
    return not branch.is_candidate and branch.assumption_depth == 0


def _can_draft(runtime: ap.RuntimeView, active_branches: Sequence[ap.CandidateSummary], policy_config: Mapping[str, Any]) -> bool:
    protection = runtime.capabilities.get('effect_protection') or {}
    return (
        all(protection.get(key) is True for key in ('fs_cow', 'fs_intercept'))
        and len(active_branches) < policy_config['max_live_candidates']
    )


def predict_tool_runahead(
    chance: ap.ChanceInfo,
    history: ap.History,
    runtime: ap.RuntimeView,
    active_branches: Sequence[ap.CandidateSummary],
    capabilities: ap.Capabilities | None,
    policy_config: Mapping[str, Any],
) -> ap.PredictBatch | ap.Abstain:
    if capabilities is None or not _can_draft(runtime, active_branches, policy_config):
        return ap.Abstain('drafter_or_protected_slot_unavailable')
    recent = [f'{entry.tool_name or entry.role or entry.kind}: {(entry.output_text or entry.content)[:300]}'
              for entry in history]
    provider, model = policy_config['obs_drafter_model'].split('/', 1)
    prompt = (
        'Predict the next model-visible tool observation. Return only a JSON object with '
        '"text" (exact predicted tool text) and "is_error" (a boolean). Do not draft an action.\n'
        f'Recent history:\n{chr(10).join(recent)}\n'
        f'In-flight {chance.tool_name}: {json.dumps(dict(chance.arguments), ensure_ascii=False)[:4096]}'
    )
    try:
        response = capabilities.model_complete({'provider': provider, 'model': model, 'prompt': prompt, 'max_tokens': 1024})
        text = response['text']
        if isinstance(text, str):
            text = text.strip()
            if text.startswith('```') and text.endswith('```'):
                text = text.partition('\n')[2][:-3]
        draft = json.loads(text)
    except (KeyError, OSError, RuntimeError, TypeError, ValueError):
        return ap.Abstain('observation_draft_unavailable')
    if not isinstance(draft, dict) or type(draft.get('is_error')) is not bool or not isinstance(draft.get('text'), str):
        return ap.Abstain('invalid_observation_draft')
    return ap.PredictBatch([ap.Proposal(
        payload=ap.ToolOutput(text=draft['text'], is_error=draft['is_error']),
        provenance=ap.Provenance(source='draft_model', label=TOOL_RUNAHEAD),
    )])


def predict_model_action(
    runtime: ap.RuntimeView,
    active_branches: Sequence[ap.CandidateSummary],
    policy_config: Mapping[str, Any],
) -> ap.PredictBatch | ap.Abstain:
    if not _can_draft(runtime, active_branches, policy_config):
        return ap.Abstain('protected_slot_unavailable')
    # No payload: use the candidate model in the private environment to draft the action.
    return ap.PredictBatch([ap.Proposal(provenance=ap.Provenance(source='draft_model', label=MODEL_ACTION_DRAFT))])


def extent_runahead(progress: ap.Progress, semantic_facts: ap.SemanticFacts, result_facts: ap.ResultFacts) -> ap.Extent:
    # Stop at the first completed real tool. Pi may already have dispatched
    # sibling calls from the same model batch; match rejects multi-tool evidence.
    if not result_facts.completed_tools:
        if progress.phase is ap.Phase.MODEL_INFERENCE:
            return ap.Extent.CONTINUE
        if progress.phase is ap.Phase.TOOL_EXECUTION and _speculatable_key(semantic_facts.next_action_name, semantic_facts.arguments):
            return ap.Extent.CONTINUE
    return ap.Extent.STOP


def effect_runahead(effect: ap.EffectAction, workspace: str = '') -> ap.Effect:
    if effect.kind == 'tool_execution' and effect.domain is None and _speculatable_key(effect.tool, effect.arguments, workspace):
        return ap.Effect.allow('workspace read or readonly bash')
    return ap.Effect.deny('unverifiable_or_external_effect')


def _text_observation(result: Any) -> tuple[bool, str] | None:
    if not isinstance(result, Mapping):
        return None
    error = result.get('is_error', result.get('isError'))
    content = result.get('content')
    if type(error) is not bool or result.get('source_truncated') or result.get('simulated'):
        return None
    if not isinstance(content, list) or len(content) != 1:
        return None
    part = content[0]
    if not isinstance(part, Mapping) or part.get('type') != 'text' or not isinstance(part.get('text'), str):
        return None
    details = result.get('details')
    if isinstance(details, Mapping) and details.get('source_truncated'):
        return None
    return error, part['text']


def match_runahead(
    proposal: ap.ProposalView,
    candidate: ap.CandidateFacts,
    authority: ap.CandidateFacts,
    authority_outcome: Any,
    candidate_results: Sequence[ap.ToolRecord],
    action_reads: ap.ActionReads,
    action_writes: ap.ActionWrites,
    action_freshness: ap.ActionFreshness,
    authority_suffix: ap.AuthoritySuffix,
    workspace: str,
) -> ap.Match:
    observation_draft = (proposal.provenance or {}).get('label') == TOOL_RUNAHEAD
    v_pred = None
    if observation_draft and not candidate.yielded:
        actual = _text_observation(authority_outcome)
        predicted = _text_observation(proposal.payload)
        v_pred = actual is not None and actual == predicted

    calls = authority.tool_calls
    tools = [entry for entry in candidate_results if entry.kind == 'tool_execution']
    parent_writes = authority_suffix.action_writes
    parent_tools = [entry for entry in authority_suffix.completed_actions if entry.kind == 'tool_execution']
    parent_write_records = {entry.action_id for entry in parent_writes.by_action} if parent_writes else set()
    quiet = (
        not authority_suffix.truncated
        and not any(entry.get('kind') == 'tool_execution' for entry in authority_suffix.active_actions)
        and (parent_writes is None or (not parent_writes.truncated and not parent_writes.paths))
        and all(entry.tool_name == 'read' or entry.action_id in parent_write_records for entry in parent_tools)
    )
    effect_empty = not action_writes.truncated and not action_writes.paths and not any(
        entry.truncated or entry.paths for entry in action_writes.by_action
    )
    details = {'v_pred': v_pred, 'retain': False, 'wait_for_read': False}
    if candidate.reattached or not quiet or not effect_empty or len(tools) > 1:
        return ap.Match.incompatible(details)
    if observation_draft and not candidate.yielded and v_pred is True:
        # Park verified-premise work until authority actually generates the next tool call.
        details['retain'] = True
    if not candidate.tool_reuse_eligible or len(calls) != 1:
        return ap.Match.incompatible(details)
    if not tools and not observation_draft and len(candidate.tool_calls) == 1:
        target = calls[0]
        drafted = candidate.tool_calls[0]
        key = _read_key(target.get('name'), target.get('arguments'), workspace)
        drafted_key = _read_key(drafted.get('name'), drafted.get('arguments'), workspace)
        details['wait_for_read'] = (
            bool(target.get('id')) and target['id'] not in authority.claimed_targets
            and key is not None and key == drafted_key
        )
    if len(tools) != 1 or candidate.active_tools:
        return ap.Match.incompatible(details)

    call, source = calls[0], tools[0]
    target = call.get('id')
    key = _speculatable_key(source.tool_name, source.arguments, workspace)
    target_key = _speculatable_key(call.get('name'), call.get('arguments'), workspace)
    v_act = (key is not None and key == target_key
             and isinstance(target, str) and bool(target) and target not in authority.claimed_targets)
    if not v_act or key is None or not workspace.startswith('/'):
        return ap.Match.incompatible(details)
    aid = source.action_id
    reads = next((entry for entry in action_reads.by_action if entry.action_id == aid), None)
    if key[0] == 'read':
        dep_ok = (reads is not None and not reads.dirs and set(reads.published_paths) == {normpath(join(workspace, key[1][0]))}
                  and not reads.unpublished_paths)
    else:
        dep_ok = reads is not None and not reads.unpublished_paths
    v_dep = (
        not action_reads.truncated and reads is not None and not reads.truncated
        and dep_ok and action_freshness.is_fresh(aid)
        and not action_freshness.raw_deps_for(aid) and not action_freshness.waw_deps_for(aid)
    )
    observation = _text_observation(source.result)
    evidence = source.evidence if isinstance(source.evidence, Mapping) else {}
    v_record = (
        not source.source_truncated
        and source.status is ap.ActionStatus.SUCCEEDED and observation is not None and not observation[0]
        and not any(evidence.get(key) for key in ('simulated', 'source_truncated', 'reused_tool_result'))
        and aid not in candidate.reused_source_actions and aid not in candidate.yielded_action_ids
    )
    net = evidence.get('action_net_accesses')
    v_effect = (effect_empty and not action_freshness.has_waw_conflict(aid)
                and (net is None or (isinstance(net, Mapping) and net.get('truncated') is False and not net.get('accesses'))))
    if v_act and v_dep and v_record and v_effect:
        return ap.Match.incompatible(details, reusable_tools=[
            ap.ToolReuse(sources=(ap.ToolReuseSource(action_id=aid),), target_action_id=target),
        ])
    return ap.Match.incompatible(details)


def dispose_runahead(candidates: list[ap.DisposeCandidate]) -> ap.Dispose:
    actions = {}
    claimed_targets = set()
    for entry in candidates:
        details = entry.match.details or {}
        reuses = []
        for reuse in entry.match.reusable_tools:
            target = reuse.target_action_id
            if target not in claimed_targets and not any(entry.action_writer_conflicts.get(source.action_id) for source in reuse.sources):
                claimed_targets.add(target)
                reuses.append(reuse)
        if reuses:
            # Retire this candidate (and its subtree), not the already accepted real result.
            actions[entry.branch_id] = ap.Salvage(reuse_tool_result=reuses)
        elif details.get('wait_for_read') and not entry.is_finished:
            actions[entry.branch_id] = ap.Wait()
        elif details.get('retain') and (not entry.is_finished or entry.candidate_results):
            actions[entry.branch_id] = ap.Yield()
        else:
            actions[entry.branch_id] = ap.Discard()
    return ap.Dispose(actions)
