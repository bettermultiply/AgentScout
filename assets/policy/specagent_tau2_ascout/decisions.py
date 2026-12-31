"""EEC-accelerated SpecAgent policy for τ²-Bench (Airline & Retail).

Lets Weak simulate state-changing τ²-Bench domain mutations inside AScout's
External Effect Coordinator (`Effect.simulate`) so Weak can draft past write
barriers without touching the authority DB:
  - Read-only domain tools execute with `Effect.allow()`.
  - Configured mutating domain tools execute with `Effect.simulate(...)` in the
    candidate's private EEC COW snapshot.
  - Irrevocable tools (`transfer_to_human_agents`) remain `Effect.block(...)`.
  - Strong reviews the full trajectory (including simulated mutations and their
    simulated post-write observations):
      * Full accept (`accepted_steps == K`) -> `Promote()` -> EEC commits & replays.
      * Rejection (`accepted_steps < K`) -> `Salvage` only non-simulated leading
        read-only steps (never salvaging unverified simulated mutations) + optional
        fused `replacement_action`, or `Discard()` -> EEC drops the branch cleanly.
"""
from __future__ import annotations

from collections.abc import Mapping, Sequence
import json
import re
from typing import Any

import ascout_policy as ap
from ascout_policy.guards import is_readonly_bash

_MAX_OBSERVATION_CHARS = 1600
_MAX_HISTORY_TEXT_CHARS = 600
_MAX_TASK_PROMPT_CHARS = 4000
_MAX_REASON_CHARS = 800
_MAX_REPLACEMENT_ACTION_CHARS = 4000
_DEFAULT_PROMPT_BYTE_BUDGET = 262144


def _cfg(config: Mapping[str, Any] | None) -> Mapping[str, Any]:
    return config or {}


def _tool_name(action: Any) -> str:
    if isinstance(action, Mapping):
        return str(action.get('tool') or action.get('name') or action.get('tool_name') or '')
    return str(
        getattr(action, 'tool_name', '')
        or getattr(action, 'tool', '')
        or getattr(action, 'name', '')
        or ''
    )


def _args(action: Any) -> Mapping[str, Any]:
    value = (
        action.get('arguments', action.get('input', {}))
        if isinstance(action, Mapping)
        else getattr(action, 'arguments', {})
    )
    return value if isinstance(value, Mapping) else {}


def _tool_set(config: Mapping[str, Any], key: str, default: tuple[str, ...] = ()) -> set[str]:
    values = config.get(key)
    return {str(v) for v in values} if values is not None else set(default)


def _is_simulated_record(record: Any) -> bool:
    evidence = record.get('evidence') if isinstance(record, Mapping) else getattr(record, 'evidence', None)
    return isinstance(evidence, Mapping) and evidence.get('simulated') is True


def _is_readonly(action: Any, config: Mapping[str, Any]) -> bool:
    name = _tool_name(action)
    if not name:
        return False
    if name in _tool_set(config, 'block_tools') or name in _tool_set(config, 'simulate_tools'):
        return False
    if name == 'bash':
        return is_readonly_bash(_args(action).get('command'))
    if name in _tool_set(config, 'readonly_tools', ('read', 'grep', 'glob', 'ls')):
        return True
    prefixes = tuple(str(v) for v in config.get('readonly_prefixes', ()))
    return any(name.startswith(prefix) for prefix in prefixes)


def _truncate(text: str, limit: int) -> str:
    if limit <= 0 or len(text) <= limit:
        return text
    marker = '... [truncated]'
    if limit <= len(marker):
        return text[:limit]
    return text[:limit - len(marker)] + marker


def admit(op: ap.AdmitOp) -> bool:
    return True


def extent(
    progress: ap.Progress, result_facts: ap.ResultFacts, semantic_facts: ap.SemanticFacts
) -> ap.Extent:
    return ap.Extent.CONTINUE


def effect(effect: ap.EffectAction, policy_config: Mapping[str, Any] | None = None) -> ap.Effect:
    config = _cfg(policy_config)
    name = _tool_name(effect)
    if name in _tool_set(config, 'block_tools', ('transfer_to_human_agents',)):
        return ap.Effect.block('specagent_irrevocable_action_held')
    if name in _tool_set(config, 'simulate_tools'):
        return ap.Effect.simulate('specagent_eec_simulated_mutation')
    if _is_readonly(effect, config):
        return ap.Effect.allow()
    return ap.Effect.block('specagent_pending_strong_review')


def _held_tool_action(candidate: ap.CandidateFacts, executed_ids: set[str]) -> ap.BlockedAction | None:
    blocked = getattr(candidate, 'blocked_action', None)
    if blocked is None:
        return None
    if blocked.reason not in (ap.BlockedReason.EFFECT_GATE, 'effect_gate'):
        return None
    if blocked.action_kind not in (None, 'tool_execution', ap.Phase.TOOL_EXECUTION):
        return None
    if not _tool_name(blocked):
        return None
    if blocked.action_id and blocked.action_id in executed_ids:
        return None
    return blocked


def _record_action(record: Any, index: int, max_obs_chars: int) -> dict[str, Any]:
    raw_status = getattr(record, 'status', None) if not isinstance(record, Mapping) else record.get('status')
    status = (
        raw_status.value
        if isinstance(raw_status, ap.ActionStatus)
        else (str(raw_status) if raw_status is not None else 'succeeded')
    )
    raw_is_error = getattr(record, 'is_error', None) if not isinstance(record, Mapping) else record.get('is_error')
    is_error = bool(raw_is_error) if raw_is_error is not None else (status == 'failed')
    obs = (
        getattr(record, 'output_text', '')
        if not isinstance(record, Mapping)
        else str(record.get('output_text', record.get('observation', '')) or '')
    )
    simulated = _is_simulated_record(record)
    return {
        'index': index,
        'tool': _tool_name(record),
        'arguments': dict(_args(record)),
        'pending': False,
        'simulated': simulated,
        'pending_commit': simulated,
        'status': status,
        'is_error': is_error,
        'output_text': _truncate(str(obs), max_obs_chars),
    }


def _record_held_tool(blocked: ap.BlockedAction, index: int) -> dict[str, Any]:
    return {
        'index': index,
        'tool': _tool_name(blocked),
        'arguments': dict(_args(blocked)),
        'pending': True,
        'simulated': False,
        'pending_commit': True,
        'observation': None,
    }


def _valid_replacement(value: Any, config: Mapping[str, Any]) -> bool:
    if not isinstance(value, Mapping):
        return False
    if value.get('type') == 'message':
        return False
    name = _tool_name(value)
    raw_args = value.get('arguments', value.get('input'))
    if not name or not isinstance(raw_args, Mapping):
        return False
    if any(v == 'missing' for v in raw_args.values()):
        return False
    try:
        serialized = json.dumps({'tool': name, 'arguments': dict(raw_args)}, ensure_ascii=False)
    except (TypeError, ValueError):
        return False
    if len(serialized) > _MAX_REPLACEMENT_ACTION_CHARS:
        return False
    known = (
        _is_readonly(value, config)
        or name in _tool_set(config, 'simulate_tools')
        or name in _tool_set(config, 'block_tools')
    )
    return known


def _action_signature(action: Any) -> tuple[str, str] | None:
    """Return `(tool_name, canonical_arguments_json)` for duplicate-call detection."""
    name = _tool_name(action)
    if not name:
        return None
    raw_args = _args(action)
    try:
        canonical = json.dumps(dict(raw_args), sort_keys=True, separators=(',', ':'), ensure_ascii=False)
    except (TypeError, ValueError):
        return None
    return (name, canonical)


def _record_succeeded(record: Any) -> bool:
    raw_status = getattr(record, 'status', None) if not isinstance(record, Mapping) else record.get('status')
    status = (
        raw_status.value
        if isinstance(raw_status, ap.ActionStatus)
        else (str(raw_status) if raw_status is not None else 'succeeded')
    )
    raw_is_error = getattr(record, 'is_error', None) if not isinstance(record, Mapping) else record.get('is_error')
    is_error = bool(raw_is_error) if raw_is_error is not None else (status == 'failed')
    return not is_error and status != 'failed'


def _executed_action_signatures(
    history: Sequence[Any],
    accepted_results: Sequence[Any],
) -> set[tuple[str, str]]:
    sigs: set[tuple[str, str]] = set()
    for record in (*history, *accepted_results):
        if getattr(record, 'kind', '') == 'model_inference':
            continue
        if not _record_succeeded(record):
            continue
        sig = _action_signature(record)
        if sig is not None:
            sigs.add(sig)
    return sigs


def _coerce_verdict_dict(text: str) -> tuple[dict[str, Any], bool]:
    stripped = text.strip()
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
    return value, dropped_replacement


def _verdict(raw: Any, n: int) -> dict[str, Any]:
    if isinstance(raw, Mapping):
        text = raw.get('text', raw.get('output_text', raw.get('content', raw.get('result', ''))))
    else:
        text = raw
    if isinstance(text, Mapping):
        text = text.get('text', text.get('content', text.get('output_text', '')))
    if isinstance(text, list):
        text = ''.join(str(x.get('text', '')) for x in text if isinstance(x, Mapping))
    value, dropped_replacement = _coerce_verdict_dict(str(text))
    if 'accepted_steps' not in value:
        raise ValueError('verdict missing accepted_steps')
    j = value['accepted_steps']
    if type(j) is not int or not 0 <= j <= n:
        raise ValueError('accepted_steps out of range')
    if n > 0 and j == n:
        return {'accepted_steps': j, 'reason': None, 'replacement_action': None}
    raw_reason = value.get('reason')
    if raw_reason is not None and not isinstance(raw_reason, str):
        raise ValueError('reason must be string or null')
    reason = ' '.join((raw_reason or '').split())[:_MAX_REASON_CHARS]
    if not reason:
        reason = 'Strong verifier rejected the next step.'
    replacement = None if dropped_replacement else value.get('replacement_action')
    if replacement is not None and not isinstance(replacement, Mapping):
        replacement = None
    return {
        'accepted_steps': j,
        'reason': reason,
        'replacement_action': dict(replacement) if isinstance(replacement, Mapping) else None,
    }


def _verifier_instructions() -> str:
    return (
        'You are the Strong prefix verifier for an EEC-accelerated τ²-Bench agent.\n'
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


def _prompt(
    tool_results: Sequence[ap.ToolRecord],
    held_tool: ap.BlockedAction | None,
    config: Mapping[str, Any],
    history: Sequence[ap.ToolRecord],
    user_task: ap.UserTask | None,
) -> str:
    header = _verifier_instructions()
    budget = int(config.get('max_prompt_bytes', _DEFAULT_PROMPT_BYTE_BUDGET))
    obs_cap = int(config.get('max_observation_chars', _MAX_OBSERVATION_CHARS))
    rendered = header
    for obs_chars, hist_chars, hist_limit in (
        (obs_cap, _MAX_HISTORY_TEXT_CHARS, 16),
        (min(obs_cap, 800), 300, 8),
        (min(obs_cap, 400), 160, 4),
        (200, 0, 0),
    ):
        trajectory = [
            _record_action(record, index=idx, max_obs_chars=obs_chars)
            for idx, record in enumerate(tool_results, start=1)
        ]
        if held_tool is not None:
            trajectory.append(_record_held_tool(held_tool, index=len(trajectory) + 1))
        confirmed = []
        for entry in history[-hist_limit:] if hist_limit > 0 else ():
            item: dict[str, Any] = {
                'source': entry.tool_name or entry.role or entry.kind,
                'text': _truncate(entry.output_text or entry.content, hist_chars),
            }
            if entry.tool_name and entry.arguments:
                item['arguments'] = dict(entry.arguments)
            if entry.is_error is not None:
                item['is_error'] = entry.is_error
            confirmed.append(item)
        payload: dict[str, Any] = {}
        prompts = tuple(getattr(user_task, 'prompts', ()) or ()) if user_task is not None else ()
        if prompts:
            payload['task'] = [_truncate(p, _MAX_TASK_PROMPT_CHARS) for p in prompts[-2:]]
        payload['confirmed_history'] = confirmed
        payload['candidate_length'] = len(trajectory)
        payload['proposed_trajectory'] = trajectory
        rendered = header + json.dumps(payload, ensure_ascii=False)
        if len(rendered.encode('utf-8')) <= budget:
            return rendered
    return rendered


def _leading_nonsimulated_count(tool_results: Sequence[ap.ToolRecord], limit: int) -> int:
    count = 0
    for item in tool_results[:limit]:
        if _is_simulated_record(item):
            break
        count += 1
    return count


def match(
    candidate: ap.CandidateFacts,
    candidate_results: Sequence[ap.ToolRecord],
    policy_config: Mapping[str, Any],
    capabilities: ap.Capabilities | None = None,
    history: ap.History = (),
    user_task: ap.UserTask | None = None,
) -> ap.Match:
    config = _cfg(policy_config)
    tool_results = [
        r
        for r in candidate_results
        if getattr(r, 'kind', '') != 'model_inference' and _tool_name(r)
    ]
    executed_ids = {str(r.action_id) for r in tool_results if getattr(r, 'action_id', None)}
    held_tool = _held_tool_action(candidate, executed_ids)
    executed_count = len(tool_results)
    simulated_count = sum(1 for r in tool_results if _is_simulated_record(r))
    readonly_count = sum(1 for r in tool_results if not _is_simulated_record(r) and _is_readonly(r, config))
    n = executed_count + (1 if held_tool is not None else 0)

    # Pure read-only horizon chunks commit without burning a Strong review call.
    if (
        held_tool is None
        and simulated_count == 0
        and n >= int(config.get('max_steps', 6))
        and n > 0
        and readonly_count == n
    ):
        return ap.Match.compatible({
            'accepted_steps': n,
            'candidate_length': n,
            'executed_steps': executed_count,
            'simulated_steps': 0,
            'reason': None,
            'replacement_action': None,
            'strong_review': False,
            'readonly_commit': True,
        })

    if n == 0:
        return ap.Match.incompatible({
            'accepted_steps': 0,
            'candidate_length': 0,
            'executed_steps': 0,
            'simulated_steps': 0,
            'reason': 'empty_draft',
            'replacement_action': None,
            'strong_review': False,
            'policy_config': dict(config),
        })

    if capabilities is None:
        return ap.Match.incompatible({
            'accepted_steps': 0,
            'candidate_length': n,
            'executed_steps': executed_count,
            'simulated_steps': simulated_count,
            'reason': 'missing verifier',
            'replacement_action': None,
            'strong_review': True,
            'policy_config': dict(config),
        })

    verifier_model = str(config.get('verifier_model', 'zai-coding-cn/glm-5.4'))
    provider, separator, model = verifier_model.partition('/')
    if not separator:
        model = provider
        provider = 'deepseek'
    request: dict[str, Any] = {
        'provider': provider,
        'model': model,
        'prompt': _prompt(tool_results, held_tool, config, history, user_task),
        'max_tokens': int(config.get('verifier_max_tokens', 2048)),
    }
    thinking = config.get('verifier_thinking', 'low')
    if isinstance(thinking, str) and thinking.strip():
        request['thinking'] = thinking.strip()
    raw = capabilities.model_complete(request)
    try:
        verdict = _verdict(raw, n)
    except (ValueError, TypeError, json.JSONDecodeError) as exc:
        verdict = {
            'accepted_steps': 0,
            'reason': f'Invalid verifier verdict: {exc}',
            'replacement_action': None,
        }
    verdict['strong_review'] = True
    verdict['candidate_length'] = n
    verdict['executed_steps'] = executed_count
    verdict['simulated_steps'] = simulated_count
    verdict['has_held_action'] = held_tool is not None
    verdict['policy_config'] = dict(config)

    if n > 0 and verdict['accepted_steps'] == n:
        return ap.Match.compatible(verdict)

    # Guard against verifier replacement loops: if replacement_action repeats an
    # already-succeeded call in confirmed_history or the accepted prefix, drop it
    # so Authority takes a fresh Strong repair turn instead of re-running it.
    replacement = verdict.get('replacement_action')
    if replacement is not None:
        accepted_prefix = tool_results[:min(verdict['accepted_steps'], executed_count)]
        executed_sigs = _executed_action_signatures(history, accepted_prefix)
        repl_sig = _action_signature(replacement)
        if repl_sig is not None and repl_sig in executed_sigs:
            verdict['replacement_action'] = None
            verdict['dropped_duplicate_replacement'] = True

    # On rejection, only salvage non-simulated leading read-only steps; simulated
    # mutations are discarded cleanly by EEC when the candidate branch is dropped.
    salvage_count = _leading_nonsimulated_count(
        tool_results, min(verdict['accepted_steps'], executed_count)
    )
    verdict['salvageable_prefix'] = salvage_count
    if salvage_count > 0:
        salvageable = [
            ap.DeliveredResult(
                id=str(item.action_id),
                notification=f'SpecAgent-EEC accepted read step: {_tool_name(item)}',
                files=(),
            )
            for item in tool_results[:salvage_count]
            if getattr(item, 'action_id', None)
        ]
        return ap.Match.incompatible(verdict, salvageable_results=salvageable)
    return ap.Match.incompatible(verdict)


def dispose(candidates: list[ap.DisposeCandidate]) -> ap.Dispose:
    output: dict[str, ap.Disposition] = {}
    for cand in candidates:
        details = cand.match.details or {}
        j = int(details.get('accepted_steps', 0))
        records = [
            r
            for r in (getattr(cand, 'candidate_results', ()) or ())
            if getattr(r, 'kind', '') != 'model_inference' and _tool_name(r)
        ]
        total_steps = int(details.get('candidate_length', len(records)))
        if details.get('readonly_commit') or (
            cand.match.premise_compatible and total_steps > 0 and j == total_steps
        ):
            output[cand.branch_id] = ap.Promote()
            continue

        reason = str(details.get('reason') or 'Strong rejected the simulated trajectory.')
        replacement = details.get('replacement_action')
        config = details.get('policy_config', {})
        salvage_count = int(details.get('salvageable_prefix', _leading_nonsimulated_count(records, min(max(j, 0), len(records)))))
        results = [
            ap.DeliveredResult(
                id=str(item.action_id),
                notification=f'SpecAgent-EEC accepted read step: {_tool_name(item)}',
                files=(),
            )
            for item in records[:salvage_count]
            if getattr(item, 'action_id', None)
        ]
        can_fuse = cand.candidate.model_output_eligible and cand.deferred_model_output_safe
        if _valid_replacement(replacement, config) and can_fuse:
            output[cand.branch_id] = ap.Salvage(
                results=results,
                model_output=ap.ModelOutput(
                    kind='tool_calls',
                    tool_calls=[{'name': _tool_name(replacement), 'arguments': dict(_args(replacement))}],
                ),
            )
        elif results:
            last = results[-1]
            results[-1] = ap.DeliveredResult(
                id=last.id,
                notification=f'{last.notification} {reason}'.strip(),
                files=last.files,
            )
            output[cand.branch_id] = ap.Salvage(results=results, model_output=None)
        else:
            output[cand.branch_id] = ap.Discard(notification=reason)
    return ap.Dispose(output)


def on_task_end(
    task: Any,
    authority_actions: Sequence[Any],
    speculations: Sequence[Any],
    meta: Any,
    capabilities: ap.Capabilities,
) -> None:
    rows = []
    for speculation in speculations:
        if isinstance(speculation, Mapping):
            nested = speculation.get('settlements', ())
            if isinstance(nested, Sequence) and not isinstance(nested, (str, bytes, Mapping)):
                rows.extend(nested)
    counts = {'Promote': 0, 'Salvage': 0, 'Discard': 0}
    for item in rows:
        kind = item.get('disposition', item.get('kind')) if isinstance(item, Mapping) else type(item).__name__
        if kind in counts:
            counts[kind] += 1
    total = sum(counts.values())
    capabilities.record_write(
        'specagent_tau2_ascout/latest',
        {
            'accepted_steps': counts['Promote'],
            'review_calls': total,
            'repair_calls': counts['Salvage'],
            'settlements': counts,
            'acceptance_rate': counts['Promote'] / total if total else 0.0,
        },
    )
