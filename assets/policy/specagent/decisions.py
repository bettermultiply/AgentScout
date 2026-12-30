"""SpecAgent trajectory drafting, semantic review, and prefix disposal."""
from __future__ import annotations

import json
import re
from collections.abc import Mapping, Sequence
from typing import Any

import ascout_policy as ap
from ascout_policy.guards import is_readonly_bash


def _cfg(config: Mapping[str, Any] | None) -> Mapping[str, Any]:
    return config or {}


def _tool_name(action: Any) -> str:
    if isinstance(action, Mapping):
        return str(action.get('tool') or action.get('name') or action.get('tool_name') or '')
    return str(getattr(action, 'tool_name', '') or getattr(action, 'tool', '') or '')


def _args(action: Any) -> Mapping[str, Any]:
    value = action.get('arguments', action.get('input', {})) if isinstance(action, Mapping) else getattr(action, 'arguments', {})
    return value if isinstance(value, Mapping) else {}


def _is_readonly(action: Any, config: Mapping[str, Any]) -> bool:
    name = _tool_name(action)
    if name == 'bash':
        return is_readonly_bash(_args(action).get('command'))
    if not name:
        return False
    exact = {str(v) for v in config.get('readonly_tools', ())}
    prefixes = tuple(str(v) for v in config.get('readonly_prefixes', ()))
    if name in exact or any(name.startswith(prefix) for prefix in prefixes):
        return True
    return False


def _is_held(action: Any, config: Mapping[str, Any]) -> bool:
    name = _tool_name(action)
    return name in {str(v) for v in config.get('write_tools', ())} or (
        bool(config.get('hold_final_answer', False)) and str(action.get('kind', '') if isinstance(action, Mapping) else '') in ('final', 'message', 'text')
    )


def admit(op: ap.AdmitOp) -> bool:
    return True


def predict(chance: ap.ChanceInfo, history: ap.History, policy_config: Mapping[str, Any], capabilities: ap.Capabilities | None = None) -> ap.PredictBatch:
    return ap.PredictBatch([ap.Proposal(candidate_guidance='Draft sequential read-only steps and stop before the first held action.')])


def extent(progress: ap.Progress, result_facts: ap.ResultFacts, semantic_facts: ap.SemanticFacts) -> ap.Extent:
    return ap.Extent.CONTINUE


def effect(effect: ap.EffectAction, policy_config: Mapping[str, Any] | None = None) -> ap.Effect:
    config = _cfg(policy_config)
    if _is_held(effect, config):
        return ap.Effect.block('specagent_pending_strong_review')
    if _is_readonly(effect, config):
        return ap.Effect.allow()
    return ap.Effect.block('specagent_pending_strong_review')


def _record_action(record: Any) -> Mapping[str, Any]:
    return {
        'tool': _tool_name(record),
        'arguments': dict(_args(record)),
        'action_id': str(getattr(record, 'action_id', '') or (record.get('action_id', '') if isinstance(record, Mapping) else '')),
    }


def _valid_replacement(value: Any, config: Mapping[str, Any]) -> bool:
    if not isinstance(value, Mapping) or not _tool_name(value) or not isinstance(value.get('arguments', value.get('input', {})), Mapping):
        return False
    if any(value == 'missing' for value in value.get('arguments', value.get('input', {})).values()):
        return False
    return _is_readonly(value, config) or _is_held(value, config)


def _verdict(raw: Any, n: int) -> dict[str, Any]:
    if isinstance(raw, Mapping):
        text = raw.get('text', raw.get('output_text', raw.get('content', raw.get('result', ''))))
    else:
        text = raw
    if isinstance(text, Mapping):
        text = text.get('text', text.get('content', text.get('output_text', '')))
    if isinstance(text, list):
        text = ''.join(str(x.get('text', '')) for x in text if isinstance(x, Mapping))
    text = str(text)
    if '```' in text:
        fenced = re.search(r'```(?:json)?\s*(\{.*\})\s*```', text, re.DOTALL)
        if fenced:
            text = fenced.group(1)
    start = text.find('{')
    end = text.rfind('}') + 1
    if start < 0 or end <= start:
        raise ValueError('verdict is not a JSON object')
    value = json.loads(text[start:end])
    if not isinstance(value, dict) or set(value) != {'accepted_steps', 'reason', 'replacement_action'}:
        raise ValueError('unknown verdict fields')
    j = value['accepted_steps']
    if type(j) is not int or not 0 <= j <= n:
        raise ValueError('accepted_steps out of range')
    if n > 0 and j == n:
        if value['reason'] is not None or value['replacement_action'] is not None:
            raise ValueError('full verdict must have null repair fields')
    elif not isinstance(value['reason'], str) or not value['reason'].strip():
        raise ValueError('partial verdict requires reason')
    if value['replacement_action'] is not None and not isinstance(value['replacement_action'], Mapping):
        raise ValueError('replacement_action must be object or null')
    return value


def _prompt(candidate_results: Sequence[Any], config: Mapping[str, Any], history: Sequence[ap.ToolRecord]) -> str:
    recent = [
        {'source': entry.tool_name or entry.role or entry.kind, 'text': (entry.output_text or entry.content)[:600]}
        for entry in history[-16:]
    ]
    return (
        'You are the Strong trajectory reviewer. Check whether each step advances the user task. '
        'Accept only the valid prefix, stopping at the first incorrect step. '
        'Return ONLY a JSON object with exact keys '
        '{"accepted_steps": <int 0..N>, "reason": <string or null>, '
        '"replacement_action": <{"tool": "...", "arguments": {...}} or null>}. No Markdown or prose. '
        'Let n = len(trajectory). If n > 0 and accepted_steps == n, set both "reason" and '
        '"replacement_action" to null. Otherwise give a short, nonempty "reason" and include '
        'a replacement only if its arguments are known.\n\n'
        + json.dumps({'n': len(candidate_results), 'trajectory': [_record_action(x) for x in candidate_results],
                      'history': recent, 'policy': dict(config)}, sort_keys=True)
    )


def match(candidate: ap.CandidateFacts, candidate_results: Sequence[ap.ToolRecord], policy_config: Mapping[str, Any], capabilities: ap.Capabilities | None = None, history: ap.History = ()) -> ap.Match:
    config = _cfg(policy_config)
    tool_results = [r for r in candidate_results if getattr(r, 'kind', '') != 'model_inference' and _tool_name(r)]
    n = len(tool_results)
    readonly_count = sum(_is_readonly(item, config) for item in tool_results)
    if n >= int(config.get('max_steps', 6)) and n > 0 and readonly_count == n and not any(_is_held(item, config) for item in tool_results):
        return ap.Match.compatible({'accepted_steps': n, 'reason': None, 'replacement_action': None, 'strong_review': False, 'readonly_commit': True})
    if n == 0:
        return ap.Match.incompatible({'accepted_steps': 0, 'reason': 'empty_draft', 'replacement_action': None, 'strong_review': False, 'policy_config': dict(config)})
    if capabilities is None:
        return ap.Match.incompatible({'accepted_steps': 0, 'reason': 'missing verifier', 'replacement_action': None, 'strong_review': True})
    verifier_model = str(config.get('verifier_model', 'zai-coding-cn/glm-5.4'))
    provider, separator, model = verifier_model.partition('/')
    if not separator:
        model = provider
        provider = 'deepseek'
    raw = capabilities.model_complete({'provider': provider, 'model': model, 'prompt': _prompt(tool_results, config, history), 'max_tokens': 1024})
    try:
        verdict = _verdict(raw, n)
    except (ValueError, TypeError, json.JSONDecodeError) as exc:
        verdict = {'accepted_steps': 0, 'reason': f'Invalid verifier verdict: {exc}', 'replacement_action': None}
    verdict['strong_review'] = True
    verdict['policy_config'] = dict(config)
    if 0 < verdict['accepted_steps'] < n:
        salvageable = [ap.DeliveredResult(id=str(item.action_id), notification=f'SpecAgent accepted step: {_tool_name(item)}', files=())
                       for item in tool_results[:verdict['accepted_steps']]
                       if getattr(item, 'action_id', None)]
        return ap.Match.incompatible(verdict, salvageable_results=salvageable)
    return ap.Match.compatible(verdict) if n > 0 and verdict['accepted_steps'] == n else ap.Match.incompatible(verdict)


def _prefix(cand: ap.DisposeCandidate, j: int) -> list[ap.DeliveredResult]:
    records = [r for r in (getattr(cand, 'candidate_results', ()) or ()) if getattr(r, 'kind', '') != 'model_inference' and _tool_name(r)]
    out = []
    for item in records[:j]:
        action_id = str(getattr(item, 'action_id', '') or '')
        if action_id:
            out.append(ap.DeliveredResult(id=action_id, notification=f'SpecAgent accepted step: {_tool_name(item)}', files=()))
    return out


def dispose(candidates: list[ap.DisposeCandidate]) -> ap.Dispose:
    output: dict[str, ap.Disposition] = {}
    for cand in candidates:
        details = cand.match.details or {}
        j = int(details.get('accepted_steps', 0))
        records = [r for r in (getattr(cand, 'candidate_results', ()) or ()) if getattr(r, 'kind', '') != 'model_inference' and _tool_name(r)]
        n = len(records)

        if details.get('readonly_commit') or (cand.match.premise_compatible and n > 0 and j == n):
            output[cand.branch_id] = ap.Promote()
            continue
        reason = str(details.get('reason') or 'Strong rejected the next action.')
        replacement = details.get('replacement_action')
        config = details.get('policy_config', {})
        results = _prefix(cand, j)
        if _valid_replacement(replacement, config):
            output[cand.branch_id] = ap.Salvage(
                results=results,
                model_output=ap.ModelOutput(
                    kind='tool_calls',
                    tool_calls=[{'name': _tool_name(replacement), 'arguments': dict(_args(replacement))}],
                ),
            )
        elif j == 0:
            output[cand.branch_id] = ap.Discard(notification=reason)
        else:
            if results:
                last = results[-1]
                results[-1] = ap.DeliveredResult(id=last.id, notification=f'{last.notification} {reason}'.strip(), files=last.files)
                output[cand.branch_id] = ap.Salvage(results=results, model_output=None)
            else:
                output[cand.branch_id] = ap.Discard(notification=reason)
    return ap.Dispose(output)


def on_task_end(task: Any, authority_actions: Sequence[Any], speculations: Sequence[Any], meta: Any, capabilities: ap.Capabilities) -> None:
    rows = []
    for speculation in speculations:
        if isinstance(speculation, Mapping):
            nested = speculation.get('settlements', ())
            if isinstance(nested, Sequence) and not isinstance(nested, (str, bytes, Mapping)):
                rows.extend(nested)
    if not rows:
        settlements = getattr(task, 'settlements', None)
        if settlements is None and isinstance(task, Mapping):
            settlements = task.get('settlements', ())
        if isinstance(settlements, Sequence) and not isinstance(settlements, (str, bytes, Mapping)):
            rows = list(settlements)
    counts = {'Promote': 0, 'Salvage': 0, 'Discard': 0}
    rules: dict[str, int] = {}
    for item in rows:
        kind = item.get('disposition', item.get('kind')) if isinstance(item, Mapping) else type(item).__name__
        if kind in counts:
            counts[kind] += 1
        rule = item.get('rule_name') if isinstance(item, Mapping) else getattr(item, 'rule_name', None)
        if rule:
            rules[str(rule)] = rules.get(str(rule), 0) + 1
    if not rows:  # compatibility with the old test summary format
        accepted = sum(1 for item in speculations if isinstance(item, Mapping) and item.get('accepted_steps') is not None)
        reviews = sum(1 for item in speculations if isinstance(item, Mapping) and item.get('strong_review'))
        repairs = sum(1 for item in speculations if isinstance(item, Mapping) and item.get('repair'))
    else:
        accepted, reviews, repairs = counts['Promote'], sum(counts.values()), counts['Salvage']
    capabilities.record_write('specagent/latest', {
        'accepted_steps': accepted, 'review_calls': reviews, 'repair_calls': repairs,
        'settlements': counts, 'rules': rules,
        'acceptance_rate': accepted / reviews if reviews else 0.0,
    })
