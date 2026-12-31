"""EEC-accelerated SpecAgent variant for τ²-Bench (Airline & Retail).

Reuses shared SpecAgent helpers from sibling `decisions.py` while letting Weak
simulate configured τ²-Bench domain mutations inside AScout's External Effect
Coordinator (`Effect.simulate`):
  - Read-only domain tools execute with `Effect.allow()`.
  - Mutating domain tools execute with `Effect.simulate(...)` in the candidate's
    private EEC COW snapshot so Weak sees post-write observations.
  - Irrevocable tools (`transfer_to_human_agents`) remain `Effect.block(...)`.
  - Strong verifies the full trajectory: full accept -> `Promote()` (EEC commit
    + replay); rejection -> `Salvage` only non-simulated leading read-only steps
    plus optional fused replacement, or `Discard()` (EEC drops the branch).
"""
from __future__ import annotations

from collections.abc import Mapping, Sequence
import json
from typing import Any

import ascout_policy as ap
from ascout_policy.guards import is_readonly_bash
import decisions as base

_DEFAULT_READONLY_TOOLS = frozenset({
    'read', 'grep', 'glob', 'ls',
    'calculate',
    'get_flight_status', 'get_reservation_details', 'get_user_details',
    'list_all_airports', 'search_direct_flight', 'search_onestop_flight',
    'find_user_id_by_email', 'find_user_id_by_name_zip', 'get_item_details',
    'get_order_details', 'get_product_details', 'list_all_product_types',
})
_DEFAULT_READONLY_PREFIXES = ('get_', 'search_', 'list_', 'find_', 'lookup_')
_DEFAULT_SIMULATE_TOOLS = frozenset({
    'book_reservation', 'cancel_reservation', 'send_certificate',
    'update_reservation_baggages', 'update_reservation_flights', 'update_reservation_passengers',
    'cancel_pending_order', 'exchange_delivered_order_items',
    'modify_pending_order_address', 'modify_pending_order_items',
    'modify_pending_order_payment', 'modify_user_address', 'return_delivered_order_items',
})
_DEFAULT_BLOCK_TOOLS = frozenset({'transfer_to_human_agents'})


def _tool_set(config: Mapping[str, Any], key: str, default: frozenset[str]) -> set[str]:
    values = config.get(key)
    return {str(v) for v in values} if values is not None else set(default)


def _is_simulated(record: Any) -> bool:
    evidence = record.get('evidence') if isinstance(record, Mapping) else getattr(record, 'evidence', None)
    return isinstance(evidence, Mapping) and evidence.get('simulated') is True


def _is_readonly(action: Any, config: Mapping[str, Any]) -> bool:
    name = base._tool_name(action)
    if not name:
        return False
    if name in _tool_set(config, 'block_tools', _DEFAULT_BLOCK_TOOLS):
        return False
    if name in _tool_set(config, 'simulate_tools', _DEFAULT_SIMULATE_TOOLS):
        return False
    if name == 'bash':
        return is_readonly_bash(base._args(action).get('command'))
    if name in _tool_set(config, 'readonly_tools', _DEFAULT_READONLY_TOOLS):
        return True
    prefixes = tuple(str(v) for v in config.get('readonly_prefixes', _DEFAULT_READONLY_PREFIXES))
    return any(name.startswith(prefix) for prefix in prefixes)


def _leading_nonsimulated_count(records: Sequence[ap.ToolRecord], limit: int) -> int:
    count = 0
    for item in records[:limit]:
        if _is_simulated(item):
            break
        count += 1
    return count


def _verifier_prompt(
    tool_results: Sequence[ap.ToolRecord],
    held_tool: ap.BlockedAction | None,
    config: Mapping[str, Any],
    history: Sequence[ap.ToolRecord],
    user_task: ap.UserTask | None,
) -> str:
    header = (
        'You are the Strong prefix verifier for a Weak-led speculative τ²-Bench agent.\n'
        'Review proposed_trajectory (1-indexed steps 1..K) against the customer request and confirmed_history, '
        'and approve the longest valid leading prefix 1..j. Stop at the first policy/domain defect.\n'
        '1. Executed reads (simulated=false, pending=false): already ran cleanly. Reject only on invalid '
        'arguments, policy violation, or ungrounded identifiers.\n'
        '2. EEC-simulated mutations (simulated=true, pending_commit=true): ran inside an isolated COW DB '
        'snapshot and have NOT touched the authority DB yet. Accept ONLY if the mutation satisfies all '
        'domain rules and user confirmation requirements; accepting all K steps atomically commits them.\n'
        '3. Held irrevocable actions (pending=true, observation=null): judge as if the call will execute now.\n'
        '4. Output ONLY one raw JSON object with exact keys:\n'
        '{"reason": <string or null>, "accepted_steps": <int 0..K>, "replacement_action": <{"tool": "...", "arguments": {...}} or null>}\n'
        'If K > 0 and accepted_steps == K, set both "reason" and "replacement_action" to null.\n\n'
    )
    budget = int(config.get('max_prompt_bytes', base._DEFAULT_PROMPT_BYTE_BUDGET))
    obs_cap = int(config.get('max_observation_chars', base._MAX_OBSERVATION_CHARS))
    rendered = header
    for obs_chars, hist_chars, hist_limit in (
        (obs_cap, base._MAX_HISTORY_TEXT_CHARS, 16),
        (min(obs_cap, 800), 300, 8),
        (min(obs_cap, 400), 160, 4),
        (200, 0, 0),
    ):
        payload = base._build_payload(
            tool_results, held_tool, None, config, history, user_task, '',
            obs_chars=obs_chars, hist_chars=hist_chars, hist_limit=hist_limit,
        )
        for idx, record in enumerate(tool_results):
            sim = _is_simulated(record)
            payload['proposed_trajectory'][idx]['simulated'] = sim
            if sim:
                payload['proposed_trajectory'][idx]['pending_commit'] = True
        rendered = header + json.dumps(payload, ensure_ascii=False)
        if len(rendered.encode('utf-8')) <= budget:
            return rendered
    return rendered


def tau2_admit(op: ap.AdmitOp) -> bool:
    return True


def tau2_extent(
    progress: ap.Progress, result_facts: ap.ResultFacts, semantic_facts: ap.SemanticFacts
) -> ap.Extent:
    return ap.Extent.CONTINUE


def tau2_effect(effect: ap.EffectAction, policy_config: Mapping[str, Any] | None = None) -> ap.Effect:
    config = base._cfg(policy_config)
    name = base._tool_name(effect)
    if name in _tool_set(config, 'block_tools', _DEFAULT_BLOCK_TOOLS):
        return ap.Effect.block('specagent_irrevocable_action_held')
    if name in _tool_set(config, 'simulate_tools', _DEFAULT_SIMULATE_TOOLS):
        return ap.Effect.simulate('specagent_eec_simulated_mutation')
    if _is_readonly(effect, config):
        return ap.Effect.allow()
    return ap.Effect.block('specagent_pending_strong_review')


def tau2_match(
    candidate: ap.CandidateFacts,
    candidate_results: Sequence[ap.ToolRecord],
    policy_config: Mapping[str, Any],
    capabilities: ap.Capabilities | None = None,
    history: ap.History = (),
    user_task: ap.UserTask | None = None,
) -> ap.Match:
    config = base._cfg(policy_config)
    tool_results = [
        r for r in candidate_results
        if getattr(r, 'kind', '') != 'model_inference' and base._tool_name(r)
    ]
    executed_ids = {str(r.action_id) for r in tool_results if getattr(r, 'action_id', None)}
    held_tool = base._held_tool_action(candidate, executed_ids)
    executed_count = len(tool_results)
    simulated_count = sum(1 for r in tool_results if _is_simulated(r))
    readonly_count = sum(1 for r in tool_results if not _is_simulated(r) and _is_readonly(r, config))
    n = executed_count + (1 if held_tool is not None else 0)

    if (
        held_tool is None
        and simulated_count == 0
        and n >= int(config.get('max_steps', 6))
        and n > 0
        and readonly_count == n
    ):
        return ap.Match.compatible({
            'accepted_steps': n, 'candidate_length': n, 'executed_steps': executed_count,
            'simulated_steps': 0, 'reason': None, 'replacement_action': None,
            'strong_review': False, 'readonly_commit': True,
        })
    if n == 0 or capabilities is None:
        return ap.Match.incompatible({
            'accepted_steps': 0, 'candidate_length': n, 'executed_steps': executed_count,
            'simulated_steps': simulated_count,
            'reason': 'empty_draft' if n == 0 else 'missing verifier',
            'replacement_action': None, 'strong_review': n > 0, 'policy_config': dict(config),
        })

    verifier_model = str(config.get('verifier_model', 'zai-coding-cn/glm-5.4'))
    provider, sep, model = verifier_model.partition('/')
    if not sep:
        provider, model = 'deepseek', provider
    request: dict[str, Any] = {
        'provider': provider,
        'model': model,
        'prompt': _verifier_prompt(tool_results, held_tool, config, history, user_task),
        'max_tokens': int(config.get('verifier_max_tokens', 2048)),
    }
    thinking = config.get('verifier_thinking', 'low')
    if isinstance(thinking, str) and thinking.strip():
        request['thinking'] = thinking.strip()
    try:
        verdict = base._verdict(capabilities.model_complete(request), n)
    except (ValueError, TypeError, json.JSONDecodeError) as exc:
        verdict = {'accepted_steps': 0, 'reason': f'Invalid verifier verdict: {exc}', 'replacement_action': None}
    verdict.update({
        'strong_review': True,
        'candidate_length': n,
        'executed_steps': executed_count,
        'simulated_steps': simulated_count,
        'has_held_action': held_tool is not None,
        'policy_config': dict(config),
    })

    if n > 0 and verdict['accepted_steps'] == n:
        return ap.Match.compatible(verdict)
    # Never salvage unverified simulated mutations; EEC drops them cleanly on discard.
    salvage_count = _leading_nonsimulated_count(tool_results, min(verdict['accepted_steps'], executed_count))
    verdict['salvageable_prefix'] = salvage_count
    if salvage_count > 0:
        salvageable = [
            ap.DeliveredResult(
                id=str(item.action_id),
                notification=f'SpecAgent-EEC accepted read step: {base._tool_name(item)}',
                files=(),
            )
            for item in tool_results[:salvage_count]
            if getattr(item, 'action_id', None)
        ]
        return ap.Match.incompatible(verdict, salvageable_results=salvageable)
    return ap.Match.incompatible(verdict)


def tau2_dispose(candidates: list[ap.DisposeCandidate]) -> ap.Dispose:
    output: dict[str, ap.Disposition] = {}
    for cand in candidates:
        details = cand.match.details or {}
        j = int(details.get('accepted_steps', 0))
        records = [
            r for r in (getattr(cand, 'candidate_results', ()) or ())
            if getattr(r, 'kind', '') != 'model_inference' and base._tool_name(r)
        ]
        total_steps = int(details.get('candidate_length', len(records)))
        if details.get('readonly_commit') or (
            cand.match.premise_compatible and total_steps > 0 and j == total_steps
        ):
            output[cand.branch_id] = ap.Promote()
            continue

        reason = str(details.get('reason') or 'Strong rejected the simulated trajectory.')
        replacement = details.get('replacement_action')
        config = base._cfg(details.get('policy_config'))
        salvage_count = int(details.get(
            'salvageable_prefix', _leading_nonsimulated_count(records, min(max(j, 0), len(records)))
        ))
        results = [
            ap.DeliveredResult(
                id=str(item.action_id),
                notification=f'SpecAgent-EEC accepted read step: {base._tool_name(item)}',
                files=(),
            )
            for item in records[:salvage_count]
            if getattr(item, 'action_id', None)
        ]
        replacement_cfg = {
            **config,
            'readonly_tools': list(_tool_set(config, 'readonly_tools', _DEFAULT_READONLY_TOOLS)),
            'readonly_prefixes': list(config.get('readonly_prefixes', _DEFAULT_READONLY_PREFIXES)),
            'write_tools': list(
                _tool_set(config, 'simulate_tools', _DEFAULT_SIMULATE_TOOLS)
                | _tool_set(config, 'block_tools', _DEFAULT_BLOCK_TOOLS)
            ),
        }
        can_fuse = cand.candidate.model_output_eligible and cand.deferred_model_output_safe
        if base._valid_replacement(replacement, replacement_cfg) and can_fuse:
            output[cand.branch_id] = ap.Salvage(
                results=results,
                model_output=ap.ModelOutput(
                    kind='tool_calls',
                    tool_calls=[{'name': base._tool_name(replacement), 'arguments': dict(base._args(replacement))}],
                ),
            )
        elif results:
            last = results[-1]
            results[-1] = ap.DeliveredResult(
                id=last.id, notification=f'{last.notification} {reason}'.strip(), files=last.files
            )
            output[cand.branch_id] = ap.Salvage(results=results, model_output=None)
        else:
            output[cand.branch_id] = ap.Discard(notification=reason)
    return ap.Dispose(output)


def tau2_on_task_end(
    task: Any,
    authority_actions: Sequence[Any],
    speculations: Sequence[Any],
    meta: Any,
    capabilities: ap.Capabilities,
) -> None:
    rows = [
        item
        for spec in speculations
        if isinstance(spec, Mapping)
        for item in (spec.get('settlements', ()) if isinstance(spec.get('settlements'), Sequence) else ())
    ]
    counts = {'Promote': 0, 'Salvage': 0, 'Discard': 0}
    for item in rows:
        kind = item.get('disposition', item.get('kind')) if isinstance(item, Mapping) else type(item).__name__
        if kind in counts:
            counts[kind] += 1
    total = sum(counts.values())
    capabilities.record_write('specagent/tau2_ascout/latest', {
        'accepted_steps': counts['Promote'],
        'review_calls': total,
        'repair_calls': counts['Salvage'],
        'settlements': counts,
        'acceptance_rate': counts['Promote'] / total if total else 0.0,
    })
