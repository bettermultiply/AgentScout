from __future__ import annotations

import json
import re
from collections.abc import Mapping, Sequence
from typing import Any

import ascout_policy as ap


def _graph_order(graph: Mapping[str, Any], k: int) -> list[str]:
    nodes = graph.get('nodes', {})
    edges = graph.get('edges', ())
    ids = sorted(str(n) for n in nodes)
    incoming = {n: 0 for n in ids}
    for edge in edges:
        if len(edge) >= 2 and str(edge[1]) in incoming:
            incoming[str(edge[1])] += 1
    terminals = sorted(n for n in ids if not any(str(e[0]) == n for e in edges if len(e) >= 2))
    initials = sorted(n for n in ids if incoming[n] == 0)
    terminal = terminals[0] if terminals else None
    initial = initials[0] if initials else None
    order: list[str] = []
    for item in (terminal, initial):
        if item is not None and item not in order:
            order.append(item)
    middle = [n for n in ids if n not in order]
    middle.sort(key=lambda n: (-incoming[n], n))
    order.extend(middle)
    return order[:max(0, int(k))]


def admit(op: ap.AdmitOp, policy_config: Mapping[str, Any] | None = None, policy_state: ap.PolicyState | None = None) -> bool | ap.WithState:
    cfg = policy_config or {}
    graph = cfg.get('graph', {})
    if not graph:
        state = policy_state or {}
        count = int(state.get('sherlock.verified_count', 0))
        limit = max(0, int(cfg.get('k', 2)))
        return ap.WithState(True, {'sherlock.verified_count': count + 1}) if count < limit else False
    selected = _graph_order(graph, int(cfg.get('k', 0))) if isinstance(graph, Mapping) else []
    node = str(op.arguments.get('node_id') or op.arguments.get('node') or '')
    return not selected or node in selected


def _gpu_cost(v: Mapping[str, Any], unit_price: float) -> float:
    return unit_price * float(v.get('num_gpus', 0)) * float(v.get('num_tokens', 0)) / (
        float(v.get('throughput_max', 1)) * float(v.get('cluster_utilization_avg', 1))
    )


def _winner(cfg: Mapping[str, Any]) -> tuple[Mapping[str, Any], list[float], list[float]]:
    validators = cfg.get('validators', ())
    lam = float(cfg.get('lambda', 1.0))
    price = float(cfg.get('unit_price_per_gpu_second', 0.0008))
    utilities = [
        float(v.get('P', 0)) - lam * (
            float(v['C']) if 'C' in v else _gpu_cost(v, price)
        )
        for v in validators
    ]
    mean = sum(utilities) / len(utilities) if utilities else 0.0
    advantages = [u - mean for u in utilities]
    if not validators:
        return {'name': 'default', 'model': cfg.get('default_verifier_model', 'deepseek/deepseek-flash')}, utilities, advantages
    return validators[max(range(len(validators)), key=lambda i: (utilities[i], -i))], utilities, advantages


def predict(chance: ap.ChanceInfo, history: ap.History, policy_config: Mapping[str, Any]) -> ap.PredictBatch:
    verifier, utilities, advantages = _winner(policy_config)
    original = ''
    for entry in reversed(history or ()):
        text = getattr(entry, 'output_text', None) or getattr(entry, 'content', None)
        if isinstance(text, str) and text:
            original = text
            break
    if not original:
        original = str(getattr(chance, 'original_output', '') or '')
    model = str(verifier.get('model') or policy_config.get('default_verifier_model', 'deepseek/deepseek-flash'))
    name = str(verifier.get('name') or 'verifier')
    return ap.PredictBatch([
        ap.Proposal(
            model=model,
            thinking=str(policy_config.get('verifier_thinking', 'low')),
            provenance=ap.Provenance('sherlock', 'verifier', extra={'verifier': name, 'utilities': utilities, 'advantages': advantages, 'original_output': original}),
            candidate_guidance=(
                'Verify the previous step output. Return ONLY a raw JSON object: '
                '{"verdict":"success"|"fail","revised_output":""}. Do not wrap in markdown.'
            ),
        ),
        ap.Proposal(
            model=str(policy_config.get('executor_model', 'deepseek/deepseek-flash')),
            thinking=str(policy_config.get('downstream_thinking', 'low')),
            provenance=ap.Provenance('sherlock', 'downstream', extra={'category': str(policy_config.get('category', ''))}),
            candidate_guidance='Execute downstream steps speculatively using the preceding output.',
        ),
    ])


def extent(progress: ap.Progress, result_facts: ap.ResultFacts, policy_config: Mapping[str, Any] | None = None) -> ap.Extent:
    cfg = policy_config or {}
    completed = list(result_facts.completed_tools)
    source = cfg.get('source', {})
    lat_vrf = float(source.get('lat_vrf', cfg.get('lat_vrf', 0)))
    budget = float(cfg.get('budget', 0.05))
    elapsed = 0.0
    cost = 0.0
    layers = cfg.get('layers') or []
    for layer in layers:
        rows = layer if isinstance(layer, list) else [layer]
        elapsed += max((float(r.get('lat_exec', 0)) for r in rows if isinstance(r, Mapping)), default=0.0)
        cost += sum(float(r.get('C_exec', 0)) + float(r.get('C_vrf', 0)) for r in rows if isinstance(r, Mapping))
        if (lat_vrf and elapsed >= lat_vrf) or ((1 - float(source.get('match_rate', 1))) * cost > budget):
            return ap.Extent.STOP
    depth = int(cfg.get('depth', len(layers)))
    return ap.Extent.STOP if len(completed) >= depth and depth > 0 else ap.Extent.CONTINUE


def _tokens(text: str) -> list[str]:
    return re.findall(r'<=|>=|==|!=|\w+|[^\w\s]', text, re.UNICODE)


def _rouge_l(a: str, b: str) -> float:
    x, y = _tokens(a), _tokens(b)
    row = [0] * (len(y) + 1)
    for token in x:
        old = row[:]
        for j, other in enumerate(y, 1):
            row[j] = old[j - 1] + 1 if token == other else max(old[j], row[j - 1])
    lcs = row[-1]
    return (2 * lcs / (len(x) + len(y))) if x or y else 1.0


def _verdict(output: str) -> tuple[str, str]:
    text = output.strip()
    if text.startswith('```') and text.endswith('```'):
        text = text.partition('\n')[2][:-3]
    try:
        raw = json.loads(text[text.find('{'):text.rfind('}') + 1])
        if isinstance(raw, Mapping):
            revised = raw.get('revised_output')
            return str(raw.get('verdict', '')), revised if isinstance(revised, str) and revised.strip() else ''
    except (TypeError, ValueError):
        pass
    lower = output.lower()
    return ('success' if 'success' in lower and 'fail' not in lower else 'fail' if 'fail' in lower else ''), ''


def _candidate_text(candidate: ap.CandidateFacts, candidate_results: Sequence[ap.ToolRecord] = ()) -> str:
    value = candidate.result
    if isinstance(value, str):
        return value
    if isinstance(value, Mapping):
        for key in ('text', 'output_text', 'content', 'result'):
            if isinstance(value.get(key), str):
                return value[key]
        content = value.get('content')
        if isinstance(content, list):
            parts = [part['text'] for part in content if isinstance(part, Mapping)
                     and part.get('type') == 'text' and isinstance(part.get('text'), str)]
            if parts:
                return '\n'.join(parts)
    for item in reversed(candidate_results):
        if item.output_text:
            return item.output_text
    return ''


def match(proposal: ap.ProposalView, candidate: ap.CandidateFacts, policy_config: Mapping[str, Any] | None = None,
          policy_state: ap.PolicyState | None = None) -> ap.Match | ap.WithState[ap.Match]:
    label = proposal.label
    op_key = str(getattr(candidate.branch, 'chance_id', None) or candidate.branch.execution_position.get('operation_id') or '')
    verdicts = (policy_state or {}).get('sherlock.verdicts', {})
    if label == 'verifier':
        verdict, revised = _verdict(_candidate_text(candidate))
        result = ap.Match.incompatible({
            'role': 'verifier', 'verdict': verdict, 'revised_output': revised,
            'salvage_as_text': bool((policy_config or {}).get('salvage_as_text', False)),
        })
        if not op_key:
            return result
        # JSON object order need not survive a controller round trip.
        recent = sorted(verdicts.items(), key=lambda item: item[1].get('sequence', 0))
        sequence = recent[-1][1].get('sequence', 0) + 1 if recent else 1
        retained = dict([(key, value) for key, value in recent if key != op_key][-31:])
        retained[op_key] = {
            'verdict': verdict, 'revised_output': revised, 'sequence': sequence,
            'original_output': str((proposal.provenance or {}).get('original_output', '')),
        }
        return ap.WithState(result, {'sherlock.verdicts': retained})
    if label != 'downstream':
        return ap.Match.incompatible({'reason': 'unknown proposal role'})
    verifier = next((s for s in candidate.sibling_outputs if s.is_finished and s.provenance and s.provenance.get('label') == 'verifier'), None)
    if verifier is not None:
        verdict, revised = _verdict(verifier.output_text)
        original = str((verifier.provenance or {}).get('original_output', ''))
    elif (cached := verdicts.get(op_key)) is not None:
        verdict, revised = cached['verdict'], cached['revised_output']
        original = cached.get('original_output', '')
    else:
        return ap.Match.incompatible({'await_verifier': True})
    unchanged = bool(revised and revised == original)
    details = {'role': 'downstream', 'verdict': verdict}
    if verdict == 'success' or unchanged:
        return ap.Match.compatible(details)
    if verdict == 'fail' and revised:
        category = str((proposal.provenance or {}).get('category', '')) if isinstance(proposal.provenance, Mapping) else ''
        threshold = float((policy_config or {}).get('threshold', 0.85))
        score = _rouge_l(original, revised)
        if category not in ('coding', 'math') and score > threshold:
            details['rouge_l'] = score
            return ap.Match.compatible(details)
    return ap.Match.incompatible(details)


def dispose(candidates: Sequence[ap.DisposeCandidate]) -> ap.Dispose:
    downstream_won = any(c.proposal.label == 'downstream' and c.match.premise_compatible for c in candidates)
    out: dict[str, ap.Disposition] = {}
    for cand in candidates:
        details = cand.match.details or {}
        if cand.proposal.label == 'downstream':
            if cand.match.premise_compatible:
                out[cand.branch_id] = ap.Promote()
            elif details.get('await_verifier') and not cand.is_finished:
                out[cand.branch_id] = ap.Wait()
            else:
                out[cand.branch_id] = ap.Discard()
        elif cand.proposal.label == 'verifier':
            if downstream_won:
                out[cand.branch_id] = ap.Discard()
            elif not cand.is_finished:
                out[cand.branch_id] = ap.Wait()
            elif details.get('verdict') == 'fail' and details.get('revised_output'):
                revised = str(details['revised_output'])
                if details.get('salvage_as_text', False):
                    out[cand.branch_id] = ap.Salvage(model_output=ap.ModelOutput('text', text=revised))
                else:
                    out[cand.branch_id] = ap.Discard(notification=f'Verification failed; revised guidance: {revised}')
            else:
                out[cand.branch_id] = ap.Discard()
        else:
            out[cand.branch_id] = ap.Discard()
    return ap.Dispose(out)


def on_task_end(task: ap.TaskSummary, authority_actions: Sequence[Any], speculations: Sequence[Mapping[str, Any]], meta: ap.TaskEndMeta, capabilities: ap.Capabilities) -> None:
    capabilities.record_write('sherlock/latest', {
        'task_id': task.task_id, 'outcome': task.outcome, 'reason': task.reason,
        'started_at_ms': task.started_at_ms, 'finished_at_ms': task.finished_at_ms,
        'speculation_count': len(speculations), 'authority_action_count': len(authority_actions),
    })
