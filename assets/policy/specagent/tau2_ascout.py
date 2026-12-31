"""EEC-accelerated SpecAgent variant for τ²-Bench (Airline & Retail).

Reuses `admit`, `extent`, `dispose`, `on_task_end`, and verdict/payload helpers
directly from sibling `decisions.py`; only overrides `effect` (to simulate
configured domain mutations in EEC) and `match` (to tag simulated steps for
Strong review and cap rejection salvage at the leading non-simulated prefix).
"""
from __future__ import annotations

from collections.abc import Mapping, Sequence
import json
import re
from typing import Any

import ascout_policy as ap
import decisions as base

_DEFAULT_READONLY_TOOLS = frozenset({
    'read', 'grep', 'glob', 'ls', 'calculate',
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


def _effective_config(config: Mapping[str, Any]) -> dict[str, Any]:
    """Build config populated with τ²-Bench defaults so `base._is_readonly` and `base._valid_replacement` work directly."""
    return {
        **config,
        'readonly_tools': list(_tool_set(config, 'readonly_tools', _DEFAULT_READONLY_TOOLS)),
        'readonly_prefixes': list(config.get('readonly_prefixes', _DEFAULT_READONLY_PREFIXES)),
        'write_tools': list(
            _tool_set(config, 'simulate_tools', _DEFAULT_SIMULATE_TOOLS)
            | _tool_set(config, 'block_tools', _DEFAULT_BLOCK_TOOLS)
        ),
    }


def _is_simulated(record: Any) -> bool:
    evidence = record.get('evidence') if isinstance(record, Mapping) else getattr(record, 'evidence', None)
    return isinstance(evidence, Mapping) and evidence.get('simulated') is True


def _extract_verdict_json(raw: Any) -> str:
    """Extract the first JSON object from verifier output, tolerating trailing prose/fences."""
    text = raw.get('text', raw.get('output_text', raw.get('content', raw.get('result', '')))) if isinstance(raw, Mapping) else raw
    if isinstance(text, Mapping):
        text = text.get('text', text.get('content', text.get('output_text', '')))
    if isinstance(text, list):
        text = ''.join(str(x.get('text', '')) for x in text if isinstance(x, Mapping))
    stripped = str(text).strip()
    if '```' in stripped:
        fenced = re.search(r'```(?:json)?\s*(.*?)```', stripped, re.DOTALL)
        if fenced:
            stripped = fenced.group(1).strip()
    start = stripped.find('{')
    if start < 0:
        raise ValueError('verdict is not a JSON object')
    decoder = json.JSONDecoder()
    dropped_replacement = False
    try:
        value, _ = decoder.raw_decode(stripped, start)
    except json.JSONDecodeError:
        matches = list(re.finditer(r',\s*"replacement_action"\s*:', stripped[start:]))
        if not matches:
            raise
        value, _ = decoder.raw_decode(stripped[start:start + matches[-1].start()] + '}', 0)
        dropped_replacement = True
    if not isinstance(value, dict):
        raise ValueError('verdict is not a JSON object')
    if dropped_replacement:
        value.pop('replacement_action', None)
    return json.dumps(value, ensure_ascii=False)


def _action_signature(action: Any) -> tuple[str, str] | None:
    name = base._tool_name(action)
    if not name:
        return None
    try:
        return (name, json.dumps(dict(base._args(action)), sort_keys=True, separators=(',', ':'), ensure_ascii=False))
    except (TypeError, ValueError):
        return None


def _executed_action_signatures(history: Sequence[Any], accepted_results: Sequence[Any]) -> set[tuple[str, str]]:
    sigs: set[tuple[str, str]] = set()
    for record in (*history, *accepted_results):
        if getattr(record, 'kind', '') == 'model_inference':
            continue
        raw_status = getattr(record, 'status', None) if not isinstance(record, Mapping) else record.get('status')
        status = raw_status.value if isinstance(raw_status, ap.ActionStatus) else (str(raw_status) if raw_status is not None else 'succeeded')
        raw_err = getattr(record, 'is_error', None) if not isinstance(record, Mapping) else record.get('is_error')
        is_error = bool(raw_err) if raw_err is not None else (status == 'failed')
        if is_error or status == 'failed':
            continue
        sig = _action_signature(record)
        if sig is not None:
            sigs.add(sig)
    return sigs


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


def tau2_effect(effect: ap.EffectAction, policy_config: Mapping[str, Any] | None = None) -> ap.Effect:
    config = base._cfg(policy_config)
    name = base._tool_name(effect)
    if name in _tool_set(config, 'block_tools', _DEFAULT_BLOCK_TOOLS):
        return ap.Effect.block('specagent_irrevocable_action_held')
    if name in _tool_set(config, 'simulate_tools', _DEFAULT_SIMULATE_TOOLS):
        return ap.Effect.simulate('specagent_eec_simulated_mutation')
    return base.effect(effect, _effective_config(config))


def tau2_match(
    candidate: ap.CandidateFacts,
    candidate_results: Sequence[ap.ToolRecord],
    policy_config: Mapping[str, Any],
    capabilities: ap.Capabilities | None = None,
    history: ap.History = (),
    user_task: ap.UserTask | None = None,
) -> ap.Match:
    eff_cfg = _effective_config(base._cfg(policy_config))
    tool_results = [
        r for r in candidate_results
        if getattr(r, 'kind', '') != 'model_inference' and base._tool_name(r)
    ]
    executed_ids = {str(r.action_id) for r in tool_results if getattr(r, 'action_id', None)}
    held_tool = base._held_tool_action(candidate, executed_ids)
    executed_count = len(tool_results)
    simulated_count = sum(1 for r in tool_results if _is_simulated(r))
    readonly_count = sum(1 for r in tool_results if not _is_simulated(r) and base._is_readonly(r, eff_cfg))
    n = executed_count + (1 if held_tool is not None else 0)

    if held_tool is None and simulated_count == 0 and n >= int(eff_cfg.get('max_steps', 6)) and n > 0 and readonly_count == n:
        return ap.Match.compatible({
            'accepted_steps': n, 'candidate_length': n, 'executed_steps': executed_count,
            'simulated_steps': 0, 'reason': None, 'replacement_action': None,
            'strong_review': False, 'readonly_commit': True,
        })
    if n == 0 or capabilities is None:
        return ap.Match.incompatible({
            'accepted_steps': 0, 'candidate_length': n, 'executed_steps': executed_count,
            'simulated_steps': simulated_count, 'reason': 'empty_draft' if n == 0 else 'missing verifier',
            'replacement_action': None, 'strong_review': n > 0, 'policy_config': eff_cfg,
        })

    provider, sep, model = str(eff_cfg.get('verifier_model', 'zai-coding-cn/glm-5.4')).partition('/')
    if not sep:
        provider, model = 'deepseek', provider
    request: dict[str, Any] = {
        'provider': provider, 'model': model,
        'prompt': _verifier_prompt(tool_results, held_tool, eff_cfg, history, user_task),
        'max_tokens': int(eff_cfg.get('verifier_max_tokens', 2048)),
    }
    thinking = eff_cfg.get('verifier_thinking', 'low')
    if isinstance(thinking, str) and thinking.strip():
        request['thinking'] = thinking.strip()
    try:
        verdict = base._verdict(_extract_verdict_json(capabilities.model_complete(request)), n)
    except (ValueError, TypeError, json.JSONDecodeError) as exc:
        verdict = {'accepted_steps': 0, 'reason': f'Invalid verifier verdict: {exc}', 'replacement_action': None}
    verdict.update({
        'strong_review': True, 'candidate_length': n, 'executed_steps': executed_count,
        'simulated_steps': simulated_count, 'has_held_action': held_tool is not None, 'policy_config': eff_cfg,
    })

    if n > 0 and verdict['accepted_steps'] == n:
        return ap.Match.compatible(verdict)
    # Drop replacement_action if it repeats an already-succeeded call in history or accepted prefix.
    replacement = verdict.get('replacement_action')
    if replacement is not None:
        accepted_prefix = tool_results[:min(verdict['accepted_steps'], executed_count)]
        repl_sig = _action_signature(replacement)
        if repl_sig is not None and repl_sig in _executed_action_signatures(history, accepted_prefix):
            verdict['replacement_action'] = None
            verdict['dropped_duplicate_replacement'] = True
    # Never salvage unverified simulated mutations: cap accepted_steps at the leading
    # non-simulated prefix so sibling `base.dispose` salvages only safe read steps.
    salvage_count = 0
    for item in tool_results[:min(verdict['accepted_steps'], executed_count)]:
        if _is_simulated(item):
            break
        salvage_count += 1
    verdict['raw_accepted_steps'] = verdict['accepted_steps']
    verdict['accepted_steps'] = salvage_count
    salvageable = [
        ap.DeliveredResult(id=str(item.action_id), notification=f'SpecAgent accepted step: {base._tool_name(item)}', files=())
        for item in tool_results[:salvage_count]
        if getattr(item, 'action_id', None)
    ]
    return ap.Match.incompatible(verdict, salvageable_results=salvageable) if salvageable else ap.Match.incompatible(verdict)
