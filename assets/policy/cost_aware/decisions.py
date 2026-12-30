"""Speculate on one observed dependency at an AScout action boundary."""
import ast
import json
import posixpath
from collections import Counter
from threading import Lock

import ascout_policy as ap
from ascout_policy.guards import is_readonly_bash
from estimates import (CONFIG, LIVE, POSTERIOR, WINDOW, dependence, economics,
                       killed, now_ms, observe, posterior, read_posterior, settings, usage_sample)

TOOL = 'tool_to_model'
MODEL = 'model_to_tool'
FOLD_LOCK = Lock()


def safe_tool(name, args, workspace=''):
    keys = {'read': {'path', 'offset', 'limit'}, 'bash': {'command'}, 'write': {'path', 'content'},
            'edit': {'path', 'oldText', 'newText', 'edits'}}
    if name == 'bash':
        return bool(CONFIG.get('allow_readonly_bash') and is_readonly_bash(args.get('command')) and set(args) == {'command'})
    if name != 'read' and not (CONFIG['allow_workspace_writes'] and name in ('write', 'edit')):
        return False
    path = args.get('path')
    if isinstance(path, str) and workspace and path.startswith('/') and '..' not in path.split('/'):
        ws = posixpath.normpath(workspace); norm = posixpath.normpath(path)
        if norm.startswith(ws + '/') and not set(norm[len(ws) + 1:].split('/')).intersection({'', '..', '.git'}):
            args = dict(args); args['path'] = norm[len(ws) + 1:]
            path = args['path']
    if name == 'read' and any(type(args[key]) is not int or args[key] < 1
                              for key in ('offset', 'limit') if key in args):
        return False
    return (isinstance(path, str) and bool(path) and not path.startswith(('/', '~', '@'))
            and not set(path.split('/')).intersection({'..', '.git'})
            and '\x00' not in path and keys[name].issuperset(args))


def effect(effect, workspace=''):
    if effect.kind == 'action_effect_held':
        return {'decision': 'discard'}
    if effect.domain is not None or not safe_tool(effect.tool, effect.arguments, workspace):
        return ap.Effect.deny('not a declared read or a workspace CoW operation')
    return ap.Effect.allow()


def extent_tool(progress, resource_counters):
    if progress.phase == ap.Phase.MODEL_INFERENCE and resource_counters.model_inferences:
        return ap.Extent.STOP
    if resource_counters.tool_executions >= 1 or resource_counters.failed_tools:
        return ap.Extent.STOP
    return ap.Extent.CONTINUE


def output_text(raw):
    if isinstance(raw, str):
        return raw if len(raw.encode()) <= 8000 else None
    if not isinstance(raw, dict) or raw.get('is_error', raw.get('isError', False)) or raw.get('source_truncated', raw.get('truncated', False)):
        return None
    if any(isinstance(raw.get(key), dict) and raw[key].get('source_truncated', raw[key].get('truncated', False))
           for key in ('details', 'payload')):
        return None
    content = raw.get('content', raw.get('payload'))
    if isinstance(content, str):
        return output_text(content)
    if not isinstance(content, list) or not content or any(
        not isinstance(part, dict) or part.get('type') != 'text' or not isinstance(part.get('text'), str)
        for part in content
    ):
        return None
    return output_text('\n'.join(part['text'] for part in content))


def single_safe_call(calls, workspace=''):
    if not isinstance(calls, (tuple, list)) or len(calls) != 1 or not isinstance(calls[0], dict):
        return None
    call = calls[0]; args = call.get('arguments')
    if isinstance(args, dict) and safe_tool(call.get('name'), args, workspace):
        return {'name': call.get('name'), 'arguments': args}
    return None


single_read = single_safe_call


def predict_read_output(arguments, history, workspace=''):
    values = (output_text(entry.output_text) for entry in reversed(history)
              if safe_tool(entry.tool_name, entry.arguments, workspace) and entry.arguments == arguments
              and entry.status == ap.ActionStatus.SUCCEEDED and not entry.is_error)
    modes = Counter(value for value in values if value is not None)
    return modes.most_common(1)[0][0] if modes else None


def predict_read_call(history, progress, content, workspace=''):
    if progress is not None and progress.tool_names and not (len(progress.tool_names) == 1 and progress.tool_names[0] in ('read', 'bash')):
        return None
    if progress is not None and len(progress.tool_names) == 1 and progress.tool_names[0] in ('read', 'bash') and content is not None and not getattr(content, 'source_truncated', getattr(content, 'truncated', False)):
        try:
            draft = single_safe_call([{'name': progress.tool_names[0], 'arguments': json.loads(content.toolcall)}], workspace)
        except ValueError:
            draft = None
        if draft is not None:
            return draft
    if not history and progress is None and CONFIG['bootstrap_read']:
        return single_read([{'name': 'read', 'arguments': {'path': CONFIG['bootstrap_read']}}], workspace)
    return None


def quote(rule, config, saved, policy_state, usage, tool_latency, inference_load, elapsed=0):
    row, mean, p = posterior(saved, policy_state, dependence(config, rule), config)
    return economics(rule, config, row, mean, p, usage, tool_latency, inference_load, elapsed)


def passes(estimate):
    return estimate is not None and not estimate['uncertain_cost'] and estimate['margin'] >= -1e-12


def evaluate(rule, policy_state, model_usage, tool_latency, inference_load, capabilities, elapsed=0, policy_config=None):
    config = settings(capabilities, policy_config)
    if killed(config, model_usage) or policy_state.get('cost_aware.slo_killed'):
        return None
    if policy_state.get('cost_aware.low_streak', {}).get(rule, 0) >= config['low_bound_streak']:
        return None
    return quote(rule, config, read_posterior(capabilities), policy_state,
                 usage_sample(policy_state, model_usage), tool_latency, inference_load, elapsed)


def admit_tool(op, history, runtime, policy_state, model_usage, tool_latency, inference_load, capabilities,
               workspace='', policy_config=None):
    config = settings(capabilities, policy_config)
    if (config['model'] not in runtime.models or not safe_tool(op.name, op.arguments, workspace)
            or predict_read_output(op.arguments, history, workspace) is None):
        return False
    usage = usage_sample(policy_state, model_usage)
    estimate = evaluate(TOOL, policy_state, model_usage, tool_latency, inference_load, capabilities,
                        policy_config=policy_config)
    return ap.WithState(passes(estimate), {'cost_aware.usage': usage})


def admit_model(history, in_flight_inference, in_flight_content, policy_state, model_usage,
                tool_latency, inference_load, capabilities, workspace='', policy_config=None):
    config = settings(capabilities, policy_config)
    elapsed = in_flight_inference.elapsed_ms if in_flight_inference is not None else 0
    names = in_flight_inference.tool_names if in_flight_inference is not None else ()
    if names and names != ('read',) and not (len(names) == 1 and names[0] == 'bash'):
        return False
    estimate = evaluate(MODEL, policy_state, model_usage, tool_latency, inference_load, capabilities,
                        elapsed / 1000, policy_config)
    if passes(estimate) and predict_read_call(history, in_flight_inference, in_flight_content, workspace) is not None:
        return True
    if elapsed < config['max_recheck_ms'] and not (killed(config, model_usage) or policy_state.get('cost_aware.slo_killed')):
        return ap.Admit.recheck(config['recheck_ms'])
    return False


def select(pending_chances, scheduling, policy_state, model_usage, tool_latency, inference_load, capabilities,
           policy_config=None):
    config = settings(capabilities, policy_config)
    usage = usage_sample(policy_state, model_usage)
    if killed(config, model_usage) or policy_state.get('cost_aware.slo_killed'):
        return ap.WithState([], {'cost_aware.slo_killed': True})
    saved = read_posterior(capabilities)
    ranked = []
    estimates = {}
    streak = dict(policy_state.get('cost_aware.low_streak', {}))
    for chance in pending_chances:
        rule = chance.rule_name
        if rule not in (TOOL, MODEL):
            continue
        if rule not in estimates:
            estimates[rule] = quote(rule, config, saved, policy_state, usage, tool_latency, inference_load)
            if estimates[rule] is not None and streak.get(rule, 0) < config['low_bound_streak']:
                streak[rule] = streak.get(rule, 0) + 1 if estimates[rule]['low_bound'] else 0
        estimate = estimates[rule]
        if passes(estimate) and streak.get(rule, 0) < config['low_bound_streak']:
            ranked.append((estimate['margin'], chance.chance_id))
    ranked.sort(key=lambda item: item[0], reverse=True)
    capacity = max(0, config['max_active'] - scheduling.active_candidate_count)
    return ap.WithState([item[1] for item in ranked[:capacity]],
                        {'cost_aware.usage': usage, 'cost_aware.low_streak': streak})


def proposal(chance, task_id, payload, estimate, elapsed, model=None):
    return ap.PredictBatch([ap.Proposal(payload=payload, model=model, provenance=ap.Provenance(
        'rule', 'cost_aware', estimate['probability'],
        {'rule': TOOL if chance.action_kind == 'tool_execution' else MODEL, 'task': task_id,
         'chance': chance.chance_id, 'operation': chance.operation_id, 'launched_ms': now_ms(),
         'elapsed': elapsed, 'estimate': estimate, 'prediction': payload}))])


def predict_tool(chance, task_id, history, runtime, policy_state, model_usage, tool_latency, inference_load, capabilities,
                 workspace='', policy_config=None):
    model = settings(capabilities, policy_config)['model']
    if model not in runtime.models or not safe_tool(chance.name, chance.arguments, workspace):
        return ap.Abstain('unconfigured model or inadmissible read')
    text = predict_read_output(chance.arguments, history, workspace)
    estimate = evaluate(TOOL, policy_state, model_usage, tool_latency, inference_load, capabilities,
                        policy_config=policy_config)
    if text is None or not passes(estimate):
        return ap.Abstain('no usable history or EV downgrade')
    return proposal(chance, task_id, ap.ToolOutput(text), estimate, 0, model)


def predict_model(chance, task_id, history, in_flight_inference, in_flight_content, policy_state,
                  model_usage, tool_latency, inference_load, capabilities, workspace='', policy_config=None):
    elapsed = in_flight_inference.elapsed_ms / 1000 if in_flight_inference is not None else 0
    call = predict_read_call(history, in_flight_inference, in_flight_content, workspace)
    estimate = evaluate(MODEL, policy_state, model_usage, tool_latency, inference_load, capabilities,
                        elapsed, policy_config)
    if call is None or not passes(estimate):
        return ap.Abstain('no admissible prediction or EV downgrade')
    return proposal(chance, task_id, {'kind': 'predicted_tool_calls', 'tool_calls': [call]}, estimate, elapsed)


def rebalance(active, paused, scheduling, policy_state, model_usage, tool_latency, inference_load,
              in_flight_inference=None, in_flight_content=None, capabilities=None, workspace='', policy_config=None):
    config = settings(capabilities, policy_config)
    usage = usage_sample(policy_state, model_usage)
    kill = killed(config, model_usage) or policy_state.get('cost_aware.slo_killed', False)
    saved = read_posterior(capabilities)
    completed = {entry.action_id for entry in scheduling.authority_recent_actions}
    summaries = {branch.branch_id: branch for branch in scheduling.active_branches}
    streak = dict(policy_state.get('cost_aware.low_streak', {}))
    actions = []
    stream_names = tuple(in_flight_inference.tool_names) if in_flight_inference is not None else ()
    stream_conflict = bool(stream_names and not (len(stream_names) == 1 and stream_names[0] in ('read', 'bash')))
    stream_complete = False
    actual_stream = None
    if stream_names and not stream_conflict and in_flight_content is not None and in_flight_content.toolcall:
        try:
            parsed = json.loads(in_flight_content.toolcall)
        except ValueError:
            pass  # Partial tool arguments are normal during streaming.
        else:
            stream_complete = True
            actual_stream = single_safe_call([{'name': stream_names[0], 'arguments': parsed}], workspace)
            stream_conflict = actual_stream is None
    for branch in (*active, *paused):
        if kill or stream_conflict:
            actions.append(ap.RebalanceAction(branch.branch_id, ap.RebalanceOp.PREEMPT))
            continue
        summary = summaries.get(branch.branch_id)
        provenance = (summary.proposal_provenance or {}) if summary is not None else {}
        if provenance.get('label') != 'cost_aware':
            continue
        trial = provenance['extra']
        rule = trial['rule']
        if rule == MODEL and stream_complete:
            expected = single_read((trial.get('prediction') or {}).get('tool_calls', ()), workspace)
            if actual_stream != expected:
                actions.append(ap.RebalanceAction(branch.branch_id, ap.RebalanceOp.PREEMPT))
                continue
        if trial['operation'] in completed:
            continue  # Let match/dispose arbitrate an already known result.
        elapsed = trial['elapsed'] + max(0, now_ms() - trial['launched_ms']) / 1000
        estimate = quote(rule, config, saved, policy_state, usage, tool_latency, inference_load, elapsed)
        if estimate is not None and streak.get(rule, 0) < config['low_bound_streak']:
            streak[rule] = streak.get(rule, 0) + 1 if estimate['low_bound'] else 0
        if not passes(estimate) or streak.get(rule, 0) >= config['low_bound_streak']:
            actions.append(ap.RebalanceAction(branch.branch_id, ap.RebalanceOp.PREEMPT))
    return ap.WithState(actions, {'cost_aware.usage': usage, 'cost_aware.low_streak': streak,
                                  'cost_aware.slo_killed': kill})


def unique_members(pairs):
    members = dict(pairs)
    if len(members) != len(pairs):
        raise ValueError('duplicate JSON member')
    return members


def semantic_json_equal(left, right):
    # Preserve JSON booleans vs numbers, array order, and exact member names.
    try:
        return json.dumps(json.loads(left, object_pairs_hook=unique_members), sort_keys=True, allow_nan=False) == json.dumps(
            json.loads(right, object_pairs_hook=unique_members), sort_keys=True, allow_nan=False)
    except (ValueError, RecursionError):
        return False


def tier(rule, predicted, actual, workspace=''):
    if rule == MODEL:
        expected = single_read(predicted.get('tool_calls'), workspace)
        if expected is None or not isinstance(actual.get('tool_calls'), (tuple, list)):
            return None
        observed = single_read(actual['tool_calls'], workspace)
        if observed == expected:
            return 1
        # Read's omitted defaults are equivalent to the explicit first-line offset.
        if observed is not None and ({'offset': 1, **observed['arguments']} == {'offset': 1, **expected['arguments']}):
            return 2
        return 0
    expected, observed = output_text(predicted), output_text(actual)
    if expected is None or observed is None:
        return None
    if expected == observed:
        return 1
    mode = CONFIG['tool_output_equivalence']
    if mode == 'json' and semantic_json_equal(expected, observed):
        return 2
    if mode == 'text' and ' '.join(expected.split()) == ' '.join(observed.split()):
        return 2
    if mode == 'python':
        try:
            if ast.dump(ast.parse(expected)) == ast.dump(ast.parse(observed)):
                return 2
        except (SyntaxError, ValueError, RecursionError):
            pass
    return 0


def normalize_read_arguments(arguments, workspace=''):
    normalized = dict(arguments)
    path = normalized.get('path')
    if isinstance(path, str) and workspace and path.startswith('/'):
        ws = posixpath.normpath(workspace)
        norm = posixpath.normpath(path)
        if norm == ws:
            normalized['path'] = ''
        elif norm.startswith(ws + '/'):
            normalized['path'] = norm[len(ws) + 1:]
    normalized.setdefault('offset', 1)
    return normalized


def match_prediction(proposal, authority, candidate, candidate_results, action_freshness, policy_state, capabilities, workspace=''):
    provenance = proposal.provenance or {}
    trial = provenance.get('extra', {})
    rule = trial.get('rule')
    if rule not in (TOOL, MODEL) or not isinstance(proposal.payload, dict):
        return ap.Match.incompatible()
    if authority.status != ap.ActionStatus.SUCCEEDED:
        return ap.Match.incompatible()
    actual = {'tool_calls': authority.tool_calls} if rule == MODEL else authority.result
    if not isinstance(actual, dict):
        return ap.Match.incompatible()
    result = tier(rule, proposal.payload, actual, workspace)
    details = {'tier': result, 'rule': rule}
    reuse = []
    if result and rule == MODEL and candidate.tool_reuse_eligible and authority.tool_calls:
        target = authority.tool_calls[0].get('id')
        expected = single_read(proposal.payload.get('tool_calls'), workspace)
        if target and target not in authority.claimed_targets:
            for entry in candidate_results:
                if expected is not None and ((CONFIG.get('allow_readonly_bash') and entry.tool_name == expected['name']) or entry.tool_name == 'read') and entry.status == ap.ActionStatus.SUCCEEDED:
                    if not action_freshness.is_fresh(entry.action_id):
                        return ap.Match.incompatible({'reason': 'stale_tool_result'})
                    observed_args = normalize_read_arguments(entry.arguments, workspace)
                    expected_args = normalize_read_arguments(expected['arguments'], workspace)
                    if expected['name'] == entry.tool_name and expected_args == observed_args:
                        reuse.append(ap.ToolReuse([ap.ToolReuseSource(entry.action_id)], target))
                        break
    verdict = (ap.Match.compatible(details, reusable_tools=reuse) if result else ap.Match.incompatible(details))
    if result is None:
        return verdict
    live = list(policy_state.get(LIVE, ()))
    key = (trial['task'], trial['chance'])
    if any(tuple(row[:2]) == key for row in live):
        return verdict
    row = [*key, dependence(CONFIG, rule), bool(result), now_ms()]
    if capabilities is not None:
        capabilities.record_write(trial_prefix(trial['task']) + trial['chance'], row)
    live.append(row)
    return ap.WithState(verdict, {LIVE: live[-WINDOW:]})


def dispose(candidates):
    intents = {}
    for entry in candidates:
        details = entry.match.details or {}
        if not entry.match.premise_compatible:
            intent = ap.Discard()
        elif entry.match.reusable_tools:
            intent = ap.Salvage(reuse_tool_result=entry.match.reusable_tools)
        elif details.get('rule') == TOOL and entry.candidate.full_acceptance_eligible:
            intent = ap.Promote()
        elif not entry.is_finished:
            intent = ap.Wait()
        else:
            intent = ap.Discard()
        intents[entry.branch_id] = intent
    return ap.Dispose(intents)


def trial_prefix(task_id):
    return 'cost_aware.trial.' + json.dumps(task_id) + ':'


def on_task_end(task, capabilities):
    if capabilities is None:
        return
    with FOLD_LOCK:
        saved = capabilities.record_read(POSTERIOR, scope='run') or {}
        finished = saved.get('tasks', [])
        keys = capabilities.record_list(trial_prefix(task.task_id), scope='run')
        if task.task_id not in finished:
            types = saved.get('types', {})
            rows = [capabilities.record_read(key, scope='run') for key in keys]
            rows = sorted((row for row in rows if row is not None), key=lambda row: row[-1])
            for _, _, kind, hit, timestamp in rows:
                types[kind] = observe(types.get(kind, {}), hit, timestamp, CONFIG)
            capabilities.record_write(POSTERIOR, {'types': types, 'tasks': [*finished, task.task_id][-WINDOW:]})
        for key in keys:
            capabilities.record_delete(key)
