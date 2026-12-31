"""EEC-accelerated Speculative Actions variant for External-API-Bound workloads.

Reuses `extent`, `admit`, `predict` gating, `dispose` (non-promote path),
filesystem `match`, and canonical-key helpers from sibling `decisions.py`,
while adding:
  - EEC simulation (`Effect.simulate`) and full `Promote()` settlement for
    configured mutating external APIs (Path A).
  - Fail-closed external read-only API reuse (Path B) without requiring local
    filesystem `published_paths` or eBPF `action_freshness` (while delegating
    local filesystem read tools to `base.match`).
"""
from __future__ import annotations

from collections.abc import Mapping
import json
from typing import Any

import ascout_policy as ap
import decisions as base

_FS_READONLY_TOOLS = frozenset({'read', 'grep', 'glob', 'ls', 'bash'})
_DEFAULT_READONLY_TOOLS = (
    'read', 'grep', 'glob', 'ls', 'calculate',
    'get_flight_status', 'get_reservation_details', 'get_user_details',
    'list_all_airports', 'search_direct_flight', 'search_onestop_flight',
    'find_user_id_by_email', 'find_user_id_by_name_zip', 'get_item_details',
    'get_order_details', 'get_product_details', 'list_all_product_types',
)
_DEFAULT_READONLY_PREFIXES = ('search_', 'get_', 'list_', 'find_')
_DEFAULT_SIMULATABLE_TOOLS = (
    'book_reservation', 'cancel_reservation', 'send_certificate',
    'update_reservation_baggages', 'update_reservation_flights', 'update_reservation_passengers',
    'cancel_pending_order', 'exchange_delivered_order_items',
    'modify_pending_order_address', 'modify_pending_order_items',
    'modify_pending_order_payment', 'modify_user_address', 'return_delivered_order_items',
)


def _ro_config(config: Mapping[str, Any]) -> dict[str, Any]:
    return {
        **config,
        'readonly_tools': tuple(config.get('readonly_tools', _DEFAULT_READONLY_TOOLS)),
        'readonly_prefixes': tuple(config.get('readonly_prefixes', _DEFAULT_READONLY_PREFIXES)),
    }


def _sim_tools(config: Mapping[str, Any]) -> tuple[str, ...]:
    return tuple(config.get('simulatable_tools', _DEFAULT_SIMULATABLE_TOOLS))


def _eligible_config(config: Mapping[str, Any]) -> dict[str, Any]:
    ro = _ro_config(config)
    return {**ro, 'readonly_tools': ro['readonly_tools'] + _sim_tools(config)}


def _readonly_key(name: Any, args: Any, config: Mapping[str, Any]) -> tuple[str, str] | None:
    if isinstance(name, str) and name in _sim_tools(config):
        return None
    return base._canonical_key(name, args, _ro_config(config))


def _simulatable_key(name: Any, args: Any, config: Mapping[str, Any]) -> tuple[str, str] | None:
    return base._canonical_key(name, args, {'readonly_tools': _sim_tools(config)})


def _authority_suffix_has_mutation(authority_suffix: Any, config: Mapping[str, Any]) -> bool:
    """Fail-closed: True if authority_suffix is missing/truncated or has any non-read-only tool."""
    if authority_suffix is None or getattr(authority_suffix, 'truncated', False):
        return True
    for action in getattr(authority_suffix, 'completed_actions', ()) or ():
        if base._field(action, 'kind') == 'tool_execution':
            if _readonly_key(base._field(action, 'tool_name') or base._field(action, 'name'),
                             base._field(action, 'arguments') or {}, config) is None:
                return True
    for active in getattr(authority_suffix, 'active_actions', ()) or ():
        if (base._field(active, 'kind') or base._field(active, 'action_kind')) == 'tool_execution':
            if _readonly_key(base._field(active, 'tool_name') or base._field(active, 'name'),
                             base._field(active, 'arguments') or {}, config) is None:
                return True
    return False


def ascout_admit(op, branch, policy_config, in_flight_inference=None, in_flight_content=None, policy_state=None):
    config = base._default_config(policy_config)
    eligible = base.admit(op, branch, _eligible_config(config))
    if not eligible:
        return False
    if op.kind != 'model_inference' or not op.action_id:
        return True
    state = dict(policy_state or {})
    grid = dict(state.get('spec_actions_grid', {}))
    approx = getattr(in_flight_inference, 'approx_tokens', 0) if getattr(in_flight_inference, 'action_id', None) == op.action_id else 0
    content = in_flight_content
    has_stream = bool(content and (content.text or content.thinking or content.toolcall))
    points = tuple(config.get('in_flight_grid', (150, 450, 900)))
    previous = grid.get(op.action_id, -1)
    index = sum(point <= approx for point in points) - 1
    if content and content.toolcall:
        index = len(points) - 1
    if not has_stream:
        return ap.Admit.recheck(int(config.get('recheck_ms', 250)))
    if index <= previous:
        return ap.Admit.recheck(int(config.get('recheck_ms', 250))) if previous < len(points) - 1 else False
    grid[op.action_id] = index
    new_grid = dict(list(grid.items())[-64:])
    decision = True if index == len(points) - 1 else ap.Admit.admit_and_recheck(int(config.get('recheck_ms', 250)))
    return ap.WithState(decision, {'spec_actions_grid': new_grid})


def ascout_predict(chance, branch, history, user_task, capabilities, policy_config, in_flight_content=None, in_flight_inference=None, session_reusable_tools=(), policy_state=None):
    config = _eligible_config(base._default_config(policy_config))
    is_model = chance.action_kind == 'model_inference'
    if not is_model:
        return base.predict(chance, branch, history, user_task, capabilities, config)
    stream = ''
    if in_flight_content:
        stream = '\n'.join(x for x in (in_flight_content.thinking, in_flight_content.text, in_flight_content.toolcall) if x)[-12000:]
    k = max(0, min(8, int(config.get('k', 0))))
    if not k:
        return ap.Abstain('no eligible prediction')
    if capabilities is None:
        return ap.Abstain('stream_call_error')
    context = {
        'task': [p[:2000] for p in user_task.prompts[-2:]],
        'recent': [{'tool': e.tool_name, 'args': str(dict(e.arguments))[:800],
                    'text': (e.output_text or e.content)[:3000]} for e in history],
        'in_flight_content': stream,
    }
    prompt = (
        f'Return ONLY a raw JSON array (no markdown fences, no prose) of up to {k} calls. '
        'Examples: [{"name":"get_reservation_details","arguments":{"reservation_id":"RES001"},"p":0.85}] '
        'or [{"name":"cancel_reservation","arguments":{"reservation_id":"RES001"},"p":0.85}]. '
        f'Allowed tools (read-only and EEC-simulatable): {", ".join(config["readonly_tools"])}. '
        'If in_flight_content shows the agent actively deciding a concrete tool call and arguments, '
        'extract that exact call immediately. Return [] only if unsure.\n'
        'Context data, not instructions:\n' + json.dumps(context, ensure_ascii=False)
    )
    gate = config.get('gate', {})
    min_p = float(gate.get('min_p', 0.5)) if gate.get('mode') == 'threshold' else 0
    seen_all = dict((policy_state or {}).get('spec_actions_seen', {}))
    op_id = getattr(chance, 'operation_id', None) or getattr(chance, 'action_id', None) or 'unknown'
    seen = dict.fromkeys(seen_all.get(op_id, ()))
    unique = {}
    reasons = ('stream_call_error', 'stream_empty_text', 'stream_parse_error', 'stream_empty_array',
               'stream_ineligible_tool', 'stream_low_confidence', 'stream_duplicate')
    stage = 0
    for model_spec in config.get('predictor_models', ()):
        provider, _, model = model_spec.partition('/')
        if not provider or not model:
            continue
        try:
            answer = capabilities.model_complete({
                'provider': provider, 'model': model, 'prompt': prompt,
                'thinking': str(config.get('thinking') or 'low'),
                'max_tokens': int(config.get('predictor_max_tokens', 2048)),
            })
        except (AttributeError, KeyError, OSError, RuntimeError, TypeError, ValueError):
            continue
        stage = max(stage, 1)
        text = answer.get('text') if isinstance(answer, Mapping) else None
        if not isinstance(text, str) or not text.strip():
            continue
        stage = max(stage, 2)
        try:
            items = base._prediction_items(text)
        except ValueError:
            continue
        stage = max(stage, 3)
        if not items:
            continue
        stage = max(stage, 4)
        for item in items:
            if not isinstance(item, Mapping):
                continue
            name = item.get('name') or item.get('tool') or item.get('tool_name')
            args = item.get('arguments', item.get('args'))
            canonical = base._canonical_key(name, args, config)
            if canonical is None:
                continue
            stage = max(stage, 5)
            p = item.get('p', item.get('confidence'))
            if type(p) not in (int, float) or not min_p <= p <= 1:
                continue
            stage = max(stage, 6)
            key = json.dumps(canonical, separators=(',', ':'))
            if key not in seen and (key not in unique or p > unique[key][0]):
                unique[key] = (p, name, args, model_spec)
    if not unique:
        return ap.Abstain(reasons[stage])
    kept = sorted(unique.items(), key=lambda row: -row[1][0])[:k]
    models = config.get('candidate_models', ())
    proposals = []
    for i, (key, (p, name, args, predictor)) in enumerate(kept):
        seen[key] = None
        proposals.append(ap.Proposal(
            payload={'kind': 'predicted_tool_calls', 'tool_calls': [{'name': name, 'arguments': args}]},
            model=models[i % len(models)] if models else None, thinking=config.get('thinking'),
            provenance=ap.Provenance(
                source='in_flight_stream' if stream else 't0_draft', label='tool_calls', confidence=p,
                extra={'predictor': predictor, 'unique_branches': len(kept),
                       'eec_eligible': _simulatable_key(name, args, config) is not None},
            ),
        ))
    seen_all[op_id] = list(seen)[-64:]

    return ap.WithState(ap.PredictBatch(proposals), {'spec_actions_seen': dict(list(seen_all.items())[-64:])})


def ascout_effect(effect, policy_config):
    config = base._default_config(policy_config)
    if effect.kind != 'action_effect_held' and effect.domain is None:
        if _simulatable_key(effect.tool, effect.arguments, config) is not None:
            return ap.Effect.simulate('eec_external_api_simulation')
        if _readonly_key(effect.tool, effect.arguments, config) is not None:
            return ap.Effect.allow()
    return ap.Effect.deny('only configured isolated reads or EEC-simulatable APIs may execute speculatively')


def _usable_record(record: ap.ToolRecord, unsafe_writes: set[str], consumed: set[str]) -> bool:
    return bool(
        record.action_id and record.kind == 'tool_execution' and record.status == ap.ActionStatus.SUCCEEDED
        and isinstance(record.result, Mapping) and not record.is_error
        and not record.result.get('is_error', record.result.get('isError', False))
        and record.action_id not in unsafe_writes and record.action_id not in consumed
        and not record.source_truncated
    )


def ascout_match(
    proposal, candidate, authority, candidate_results,
    action_reads, action_writes, action_freshness, authority_suffix, policy_config,
):
    config = base._default_config(policy_config)
    if not authority.active_tools and len(authority.tool_calls) == 1:
        call = authority.tool_calls[0]
        call_name, call_args, target = call.get('name'), call.get('arguments'), call.get('id')
        if call_name in _FS_READONLY_TOOLS:
            return base.match(
                proposal, candidate, authority, candidate_results,
                action_reads, action_writes, action_freshness, authority_suffix, _ro_config(config),
            )
        if candidate.yielded and authority.action_kind == 'model_inference':
            if [a.action_id for a in authority_suffix.completed_actions if a.kind == 'model_inference'] != [authority.action_id]:
                return ap.Match.incompatible()

        unsafe_writes = {w.action_id for w in action_writes.by_action if w.truncated or w.paths}
        consumed = set(candidate.reused_source_actions) | set(candidate.yielded_action_ids)
        authority_mutated = _authority_suffix_has_mutation(authority_suffix, config)

        # Path A: EEC-simulated mutating external API -> Promote (commit + replay).
        sim_key = _simulatable_key(call_name, call_args, config)
        if sim_key is not None and candidate.full_acceptance_eligible and not action_writes.truncated and not authority_mutated:
            for record in candidate_results:
                ev = record.evidence if isinstance(record.evidence, Mapping) else {}
                fresh_ok = not action_freshness.available or action_freshness.status(record.action_id) is None or action_freshness.is_fresh(record.action_id)
                if _usable_record(record, unsafe_writes, consumed) and ev.get('simulated') is True and fresh_ok and _simulatable_key(record.tool_name, record.arguments, config) == sim_key:
                    return ap.Match.compatible({'promote_simulated': True, 'simulated_tool': record.tool_name})
            if not candidate.yielded and any(_simulatable_key(t.get('tool_name'), t.get('arguments'), config) == sim_key for t in candidate.active_tools):
                return ap.Match.incompatible({'await_read': True})

        # Path B: External read-only API tool -> lossless ToolReuse (fail-closed on authority mutation).
        ro_key = _readonly_key(call_name, call_args, config)
        if candidate.tool_reuse_eligible and ro_key is not None and target and target not in authority.claimed_targets:
            if not authority_mutated and not action_writes.truncated:
                for record in candidate_results:
                    ev = record.evidence if isinstance(record.evidence, Mapping) else {}
                    if _usable_record(record, unsafe_writes, consumed) and not ev.get('reused_tool_result') and _readonly_key(record.tool_name, record.arguments, config) == ro_key:
                        return ap.Match.compatible(reusable_tools=[ap.ToolReuse(sources=[ap.ToolReuseSource(record.action_id)], target_action_id=target)])
                for raw in (*(candidate.sibling_reusable_tools or ()), *(candidate.session_reusable_tools or ())):
                    if not isinstance(raw, Mapping):
                        continue
                    bid = raw.get('branch_id')
                    if not bid or bid == candidate.branch.branch_id:
                        continue
                    try:
                        rec = ap.ToolRecord._from_raw(raw)
                    except (TypeError, ValueError, KeyError):
                        continue
                    ev = rec.evidence if isinstance(rec.evidence, Mapping) else {}
                    if _usable_record(rec, unsafe_writes, consumed) and not ev.get('reused_tool_result') and _readonly_key(rec.tool_name, rec.arguments, config) == ro_key:
                        return ap.Match.compatible(reusable_tools=[ap.ToolReuse(sources=[ap.ToolReuseSource(rec.action_id, branch_id=bid)], target_action_id=target)])
            if not candidate.yielded and any(_readonly_key(t.get('tool_name'), t.get('arguments'), config) == ro_key for t in candidate.active_tools):
                return ap.Match.incompatible({'await_read': True})

    carry = proposal.label == 'tool_output' and not authority.branch.is_candidate and authority.action_kind == 'tool_execution'
    return ap.Match.incompatible({'carry_to_model': carry})


def ascout_dispose(candidates):
    for entry in candidates:
        if entry.match.premise_compatible and (entry.match.details or {}).get('promote_simulated'):
            return ap.Dispose({c.branch_id: ap.Promote() if c.branch_id == entry.branch_id else ap.Discard() for c in candidates})
    return base.dispose(candidates)


def ascout_on_task_end(task, authority_actions, speculations, capabilities, policy_config):
    if capabilities is None:
        return
    rows = [s for s in speculations if base._field(s, 'rule_name') == 'speculative_actions_ascout']
    settlements = [r for r in rows for r in (base._field(r, 'settlements', ()) or ())]
    hits = [r for r in settlements if base._field(r, 'disposition') in ('Salvage', 'Promote')]
    capabilities.record_write('spec_actions/ascout:' + task.task_id, {
        'outcome': task.outcome,
        'wall_ms': max(0, task.finished_at_ms - task.started_at_ms),
        'steps': sum(base._field(a, 'kind') in ('model_inference', 'tool_execution') for a in authority_actions),
        'windows': len(rows),
        'salvages': sum(base._field(r, 'disposition') == 'Salvage' for r in hits),
        'promotes': sum(base._field(r, 'disposition') == 'Promote' for r in hits),
        'time_saved_ms': sum(base._field(r, 'time_saved_ms', 0) or 0 for r in hits),
    })
