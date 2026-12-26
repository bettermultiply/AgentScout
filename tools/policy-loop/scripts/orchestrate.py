"""Deterministic outer-loop orchestration and trajectory diagnosis for policy-loop.

The script owns the mechanical loop: diagnose, wake a planner only for decisions,
wake an implementer only for code changes, enforce boundaries and layered checks,
run live workloads one at a time with circuit breakers, then ingest and refresh
the boards.  Headless agent CLIs are configurable command templates.
"""
from collections import defaultdict
from datetime import datetime, timezone
import json
import math
import os
import re
import shlex
import subprocess
import sys
from pathlib import Path
from statistics import mean, median

import yaml

import board
import corpus
import loop as loop_mod
import remote_runner


ENV_ERROR_PATTERNS = (
    'is not owned by the current user',
    'permission denied',
    'no space left on device',
    'runtime adapter socket not found',
)


# ---------------------------------------------------------------------------
# Configuration and agent adapters
# ---------------------------------------------------------------------------

def _cfg(standards):
    cfg = dict(standards.get('orchestrator') or {})
    cfg.setdefault('max_fix_attempts', 2)
    cfg.setdefault('max_rounds_without_gain', 2)
    cfg.setdefault('agent_timeout_seconds', 1800)
    agents = dict(cfg.get('agents') or {})
    agents.setdefault('planner', {}).setdefault('command', ['agy', '--print', '--output-format', 'json'])
    agents.setdefault('implementer', {}).setdefault('command', ['pi', '--print', '--mode', 'json'])
    cfg['agents'] = agents
    tests = dict(cfg.get('tests') or {})
    tests.setdefault('framework', [sys.executable, '-m', 'unittest', 'discover', '-s', 'tools/policy-loop/tests'])
    tests.setdefault('policy', [sys.executable, '-m', 'unittest', 'discover', '-s', 'policy_lib/tests'])
    cfg['tests'] = tests
    breaker = dict(cfg.get('circuit_breaker') or {})
    breaker.setdefault('max_timeouts', 1)
    breaker.setdefault('min_pass_rate', 0.5)
    breaker.setdefault('min_pass_samples', 2)
    breaker.setdefault('max_consecutive_unmasked', 2)
    breaker.setdefault('max_extra_cost_without_mask', 0.25)
    cfg['circuit_breaker'] = breaker
    return cfg


def _command(value):
    if isinstance(value, str):
        text = value.strip()
        if text.startswith('['):
            return json.loads(text)
        return shlex.split(text)
    return list(value)


def _override(env_name, fallback):
    value = os.environ.get(env_name)
    return _command(value) if value else _command(fallback)


def _agent_command(cfg, role):
    env_name = 'POLICY_LOOP_PLANNER_CMD' if role == 'planner' else 'POLICY_LOOP_IMPLEMENTER_CMD'
    return _override(env_name, cfg['agents'][role]['command'])


def _parse_json(text):
    text = text.strip()
    try:
        return json.loads(text)
    except ValueError:
        pass
    for line in reversed(text.splitlines()):
        line = line.strip()
        if line.startswith(('{', '[')):
            try:
                return json.loads(line)
            except ValueError:
                continue
    match = re.search(r'```(?:json)?\s*(.*?)```', text, re.S)
    if match:
        try:
            return json.loads(match.group(1))
        except ValueError:
            pass
    start, end = text.find('{'), text.rfind('}')
    if start != -1 and end > start:
        try:
            return json.loads(text[start:end + 1])
        except ValueError:
            pass
    raise ValueError('no JSON object in agent output')


def _content_text(content):
    if isinstance(content, str):
        return content
    if isinstance(content, list):
        parts = []
        for block in content:
            if isinstance(block, str):
                parts.append(block)
            elif isinstance(block, dict):
                if isinstance(block.get('text'), str):
                    parts.append(block['text'])
                elif block.get('content') is not None:
                    nested = _content_text(block['content'])
                    if nested:
                        parts.append(nested)
        return ''.join(parts) if parts else None
    if isinstance(content, dict):
        if isinstance(content.get('text'), str):
            return content['text']
        if content.get('content') is not None:
            return _content_text(content['content'])
    return None


def _assistant_text(obj):
    messages = obj.get('messages') if isinstance(obj, dict) else None
    if not isinstance(messages, list):
        return None
    for message in reversed(messages):
        if not isinstance(message, dict):
            continue
        role = message.get('role')
        if role is not None and role != 'assistant':
            continue
        text = _content_text(message.get('content'))
        if text is None and isinstance(message.get('text'), str):
            text = message['text']
        if text is not None:
            return text
    return None


def _extract_agent_payload(obj, depth=0):
    if depth > 8:
        return {'text': str(obj)}
    if isinstance(obj, str):
        try:
            parsed = _parse_json(obj)
        except ValueError:
            return {'text': obj.strip()}
        return _extract_agent_payload(parsed, depth + 1)
    if isinstance(obj, list):
        results = [_extract_agent_payload(item, depth + 1) for item in reversed(obj)]
        for result in results:
            if isinstance(result, dict) and ('decision' in result or 'direction' in result):
                return result
        for result in results:
            if isinstance(result, dict) and (result.get('text') or result.get('status')
                                              or result.get('summary')):
                return result
        return results[0] if results and isinstance(results[0], dict) else {}
    if not isinstance(obj, dict):
        return {'text': str(obj)}
    if 'decision' in obj or 'direction' in obj:
        return obj
    assistant = _assistant_text(obj)
    if assistant is not None:
        try:
            parsed = _parse_json(assistant)
        except ValueError:
            return {'text': assistant.strip()}
        result = _extract_agent_payload(parsed, depth + 1)
        if result:
            return result
    for key in ('result', 'response', 'text', 'content', 'message'):
        if key not in obj:
            continue
        value = obj[key]
        if isinstance(value, str):
            try:
                parsed = _parse_json(value)
            except ValueError:
                return {'text': value.strip()}
            result = _extract_agent_payload(parsed, depth + 1)
            if result:
                return result
        elif isinstance(value, (dict, list)):
            if key == 'content':
                text = _content_text(value)
                if text is not None:
                    try:
                        parsed = _parse_json(text)
                    except ValueError:
                        return {'text': text.strip()}
                    result = _extract_agent_payload(parsed, depth + 1)
                    if result:
                        return result
            result = _extract_agent_payload(value, depth + 1)
            if result:
                return result
    return obj


def _agent_object(raw):
    """Unwrap agy JSON envelopes and pi NDJSON event streams."""
    stripped = raw.strip()
    objects = []
    try:
        whole = json.loads(stripped)
        objects = whole if isinstance(whole, list) else [whole]
    except ValueError:
        for line in stripped.splitlines():
            line = line.strip()
            if not line:
                continue
            try:
                objects.append(json.loads(line))
            except ValueError:
                continue
    if not objects:
        try:
            objects = [_parse_json(stripped)]
        except ValueError:
            return {'text': stripped}
    extracted = []
    for obj in reversed(objects):
        result = _extract_agent_payload(obj)
        if isinstance(result, dict) and ('decision' in result or 'direction' in result):
            return result
        extracted.append(result)
    for result in extracted:
        if isinstance(result, dict) and (result.get('text') or result.get('status')
                                          or result.get('summary')):
            return result
    return extracted[0] if extracted and isinstance(extracted[0], dict) else {'text': stripped}


def _invoke_agent(role, prompt, cfg, cwd):
    command = _agent_command(cfg, role)
    if any('{prompt}' in part for part in command):
        command = [part.replace('{prompt}', prompt) for part in command]
    else:
        command = [*command, prompt]
    timeout = float(cfg.get('agent_timeout_seconds', 1800))
    try:
        proc = subprocess.run(command, cwd=str(cwd), env=dict(os.environ), capture_output=True,
                              text=True, timeout=timeout)
    except (OSError, subprocess.SubprocessError) as exc:
        raise RuntimeError(f'{role} CLI failed: {exc}') from exc
    if proc.returncode:
        detail = (proc.stderr or proc.stdout or '').strip()[-1500:]
        raise RuntimeError(f'{role} CLI exit {proc.returncode}: {detail}')
    return _agent_object(proc.stdout)


def _planner_prompt(state, standards, diagnosis, args, cursor):
    schema = {
        'decision': 'continue | stop | need_human',
        'reason': 'short reason for stop/need_human',
        'direction': 'short direction label for the next round',
        'objective': 'what this round changes and why',
        'kind': list(board.KINDS),
        'predictions': {
            'per_workload': {instance: {'speedup_at_least': 1.0, 'wall_seconds_at_most': None}
                             for instance in standards['matrix']},
            'or': 'metric bounds such as {"wall_seconds": {"at_most": 30}}',
        },
    }
    return (
        'You are the outer-loop planner for the AgentScout policy iteration loop.\n'
        'Read the diagnosis below and decide whether to continue with one focused round, stop, '
        'or ask for a human. Only return a single JSON object matching this schema:\n'
        f'{json.dumps(schema, ensure_ascii=False, indent=2)}\n'
        f'Focus: {args.focus}\n'
        f'Current cursor: {json.dumps(cursor, ensure_ascii=False)}\n'
        f'Initial direction hint: {args.direction}\n'
        f'Diagnosis:\n{json.dumps(diagnosis, ensure_ascii=False, indent=2)}\n'
    )


def _implementer_prompt(direction, proposal, diagnosis, args, retry=0, failure=None):
    text = (
        'You are the policy-loop implementer. Modify the repository directly to implement this round.\n'
        'Do NOT invoke any subagents or delegated tasks.\n'
        'Stay inside the allowed boundary: you may edit tools/policy-loop/, assets/policy/ and policy_lib/; '
        'do not edit src/ or instrumentation/ unless mechanism edits were explicitly allowed.\n'
        'If you change tools/policy-loop/, its unit tests must pass. '
        'If you change assets/policy/ or policy_lib/, policy_lib tests must pass.\n'
        f'Direction: {direction}\n'
        f'Proposal:\n{yaml.safe_dump(proposal, sort_keys=False)}\n'
        f'Diagnosis (summary):\n{json.dumps(diagnosis, ensure_ascii=False, indent=2)}\n'
        'Finish by returning a JSON object with status and a concise summary.\n'
    )
    if retry:
        text += (
            f'\nPrevious validation attempt failed (fix attempt {retry}). '
            'Fix the reported errors without widening scope:\n'
            f'{failure}\n'
        )
    return text


# ---------------------------------------------------------------------------
# Diagnosis: lossless tool account vs. lossy model/end-to-end account
# ---------------------------------------------------------------------------

def _live_metrics(state):
    results = {}
    for path in sorted((state / 'live').glob('*/metrics.json')):
        try:
            metrics = corpus.load(path)
        except (OSError, ValueError):
            continue
        if isinstance(metrics, dict) and metrics.get('run_id'):
            results[metrics['run_id']] = dict(metrics, output_dir=str(path.parent))
    return results


def _events_path(row):
    run_dir = row.get('run_dir')
    if run_dir and (Path(run_dir) / 'events.jsonl').is_file():
        return Path(run_dir) / 'events.jsonl'
    output = row.get('output_dir') or row.get('output')
    if output and (Path(output) / 'events.jsonl').is_file():
        return Path(output) / 'events.jsonl'
    return None


def _event_info(row, cache):
    run_dir = row.get('run_dir')
    if not run_dir or not (Path(run_dir) / 'events.jsonl').is_file():
        return {}
    key = str(Path(run_dir))
    if key not in cache:
        try:
            cache[key] = corpus.events(Path(run_dir))
        except (OSError, ValueError, TypeError, KeyError):
            cache[key] = {}
    return cache[key]


def _selected_rows(state, index, cursor, live):
    folder = board.round_dir(state, cursor)
    ids = set()
    for name in ('actual.json', 'first-pass.json'):
        doc = corpus.load(folder / name)
        if isinstance(doc, dict):
            ids.update(doc.get('run_ids') or [])
    if not ids:
        ids.update(live)
    rows_by_id = {r.get('run_id'): r for r in (index or {}).get('runs', []) if r.get('run_id')}
    selected = []
    for run_id in sorted(ids):
        row = dict(rows_by_id.get(run_id) or live.get(run_id) or {'run_id': run_id})
        row.setdefault('run_id', run_id)
        local = live.get(run_id)
        if local:
            for key in ('timing', 'cost', 'wall_seconds', 'status', 'acceptance_exit', 'instance',
                        'model', 'policy', 'candidate_starts', 'error', 'run_dir', 'output_dir'):
                if row.get(key) is None and local.get(key) is not None:
                    row[key] = local[key]
        selected.append(row)
    if not selected and index:
        candidates = [r for r in index.get('runs', []) if r.get('live_benchmark')] or index.get('runs', [])
        latest = {}
        for row in candidates:
            key = (row.get('recorded_at_ms') or 0, row.get('run_id') or '')
            instance = row.get('instance')
            if instance not in latest or key > latest[instance][0]:
                latest[instance] = (key, row)
        selected = [row for _, row in sorted(latest.values(), key=lambda item: item[1].get('instance') or '')]
    return selected


def _unmasked_tools(events_path):
    if events_path is None or not events_path.is_file():
        return []
    authority = 'authority'
    task_start = None
    starts = {}
    totals = defaultdict(lambda: [0.0, 0])

    def at_ms(event):
        value = event.get('t_ms')
        if value is None:
            ts = event.get('timestamp_ms') or (event.get('observation') or {}).get('timestamp_ms')
            if ts is not None and task_start is not None:
                value = ts - task_start
        return value

    for event in corpus.jsonl(events_path):
        observation = event.get('observation') or {}
        branch = event.get('branch_id') or observation.get('branch_id')
        ts = event.get('timestamp_ms') or observation.get('timestamp_ms')
        if task_start is None and ts is not None:
            task_start = ts
        if observation.get('event') == 'authority_changed' and branch:
            authority = branch
        message = event.get('message')
        key = branch, event.get('action_id')
        if message == 'action_started' and event.get('action_kind') == 'tool_execution':
            starts[key] = (at_ms(event), branch == authority, event.get('name') or 'unknown')
        elif message == 'action_finished' and key in starts:
            begin, on_authority, name = starts.pop(key)
            end = at_ms(event)
            if on_authority and begin is not None and end is not None and end >= begin:
                totals[name][0] += (end - begin) / 1000
                totals[name][1] += 1
    return [dict(tool=tool, seconds=round(values[0], 3), count=values[1])
            for tool, values in sorted(totals.items(), key=lambda item: (-item[1][0], item[0]))]


def _stats(rows):
    walls = [r['wall_seconds'] for r in rows if isinstance(r.get('wall_seconds'), (int, float))
             and r['wall_seconds'] > 0]
    costs = [r['cost'] for r in rows if isinstance(r.get('cost'), (int, float))]
    passed = sum(r.get('acceptance_exit') == 0 and r.get('status') == 'succeeded' for r in rows)
    return dict(n=len(rows), median_seconds=median(walls) if walls else None,
                mean_cost=mean(costs) if costs else None, total_cost=sum(costs) if costs else 0.0,
                pass_rate=passed / len(rows) if rows else None, passed=passed,
                walls=walls)


def _spread(values):
    if len(values) < 2:
        return None
    center = median(values)
    return round((max(values) - min(values)) / center, 4) if center else None


def _variance(candidate, baseline):
    flags = []
    if candidate['n'] < 2 or baseline['n'] < 2:
        flags.append('insufficient_samples')
    c_spread, b_spread = _spread(candidate['walls']), _spread(baseline['walls'])
    if (c_spread is not None and c_spread > 0.5) or (b_spread is not None and b_spread > 0.5):
        flags.append('high_variance')
    return dict(candidate_spread=c_spread, baseline_spread=b_spread, flags=flags,
                hint=', '.join(flags) if flags else 'stable')


def _tool_account(rows, live, event_cache):
    runs = []
    total_saved = total_auth = 0.0
    total_cost = 0.0
    cost_seen = False
    aggregated = defaultdict(lambda: [0.0, 0])
    for row in rows:
        info = _event_info(row, event_cache)
        timing = row.get('timing') or info.get('timing') or {}
        saved = timing.get('saved_tool_seconds')
        authority = timing.get('authority_tool_seconds')
        denominator = (saved or 0.0) + (authority or 0.0)
        tool_mask = (saved or 0.0) / denominator if denominator > 0 else None
        cost = row.get('cost')
        if cost is None:
            cost = live.get(row.get('run_id'), {}).get('cost')
        if isinstance(cost, (int, float)):
            total_cost += cost
            cost_seen = True
        events = _events_path(row)
        hotspots = _unmasked_tools(events)
        for item in hotspots:
            aggregated[item['tool']][0] += item['seconds']
            aggregated[item['tool']][1] += item['count']
        if isinstance(saved, (int, float)):
            total_saved += saved
        if isinstance(authority, (int, float)):
            total_auth += authority
        runs.append(dict(
            run_id=row.get('run_id'), instance=row.get('instance'), model=row.get('model'),
            policy=row.get('policy'), tool_mask=tool_mask,
            saved_tool_seconds=saved, authority_tool_seconds=authority,
            unmasked_tool_seconds=authority, extra_cost=cost,
            candidate_starts=row.get('candidate_starts'), unmasked_tools=hotspots,
        ))
    denominator = total_saved + total_auth
    top = [dict(tool=tool, seconds=round(values[0], 3), count=values[1])
           for tool, values in sorted(aggregated.items(), key=lambda item: (-item[1][0], item[0]))]
    return dict(
        lossless=True,
        note='Tool mask is tool-only: saved_tool_seconds / (saved_tool_seconds + authority_tool_seconds); '
             'no cross-run baseline is required.',
        runs=runs,
        totals=dict(tool_mask=total_saved / denominator if denominator > 0 else None,
                    saved_tool_seconds=round(total_saved, 3), unmasked_tool_seconds=round(total_auth, 3),
                    extra_cost=total_cost if cost_seen else None),
        top_unmasked_tools=top,
    )


def _model_account(rows, index, standards):
    baseline_policy = standards['live']['baseline_policy']
    all_rows = (index or {}).get('runs', [])
    baseline_rows = [r for r in all_rows if r.get('live_benchmark') and r.get('policy') == baseline_policy]
    workloads = []
    for instance in sorted({r.get('instance') for r in rows if r.get('instance')}):
        candidate_rows = [r for r in rows if r.get('instance') == instance]
        candidate = _stats(candidate_rows)
        cohort = board.cohort_key(candidate_rows[0]) if candidate_rows else (None, None, None, None)
        refs = [r for r in baseline_rows if r.get('instance') == instance and board.cohort_key(r) == cohort]
        if not refs:
            refs = [r for r in baseline_rows if r.get('instance') == instance
                    and (r.get('model'), r.get('driver'), r.get('thinking'))
                    == (cohort[0], cohort[2], cohort[3])]
        baseline = _stats(refs)
        speedup = (baseline['median_seconds'] / candidate['median_seconds']
                   if baseline['median_seconds'] and candidate['median_seconds'] else None)
        variance = _variance(candidate, baseline)
        workloads.append(dict(
            instance=instance, n=candidate['n'], baseline_n=baseline['n'],
            median_seconds=candidate['median_seconds'], baseline_median_seconds=baseline['median_seconds'],
            speedup=speedup, pass_rate=candidate['pass_rate'], baseline_pass_rate=baseline['pass_rate'],
            mean_cost=candidate['mean_cost'], baseline_mean_cost=baseline['mean_cost'],
            variance=variance, variance_hint=variance['hint'],
        ))
    totals = _stats(rows)
    speedups = [w['speedup'] for w in workloads if w['speedup'] is not None]
    return dict(
        lossy=True,
        note='End-to-end/model speculation is lossy and compared with the serial baseline median.',
        workloads=workloads,
        totals=dict(runs=totals['n'], pass_rate=totals['pass_rate'], mean_cost=totals['mean_cost'],
                    total_cost=totals['total_cost'],
                    median_speedup=median(speedups) if speedups else None),
    )


def _anomalies(rows, live, event_cache):
    timeouts, startup_failures, environment_errors, redlines = [], [], [], []
    for row in rows:
        run_id = row.get('run_id')
        info = _event_info(row, event_cache)
        tags = row.get('snippets') or info.get('tags') or {}
        failure = row.get('failure_reason') or info.get('failure_reason')
        local = live.get(run_id, {})
        error_text = ' '.join(str(value) for value in (
            failure, row.get('error'), local.get('error')) if value)
        timeout = (any('timeout' in str(key) for key in tags)
                   or bool(re.search(r'timeout|timed out', error_text, re.I)))
        if timeout:
            timeouts.append(dict(run_id=run_id, instance=row.get('instance'),
                                 detail=error_text or 'timeout tag recorded'))
            redlines.append(f'timeout:{run_id}')
        startup = bool(row.get('startup_failure') or info.get('startup_failure'))
        if not startup:
            startup = bool(re.search(r'startup|HTTP (?:402|503)|failed before readiness|control plane exited',
                                     error_text, re.I))
        if startup:
            startup_failures.append(dict(run_id=run_id, instance=row.get('instance'),
                                         detail=error_text or f"HTTP {row.get('startup_failure')}"))
            redlines.append(f'startup_failure:{run_id}')
        events = _events_path(row)
        raw_text = ''
        if events is not None:
            try:
                raw_text = events.read_text(errors='replace').lower()
            except OSError:
                raw_text = ''
        haystack = (error_text + '\n' + raw_text).lower()
        for pattern in ENV_ERROR_PATTERNS:
            if pattern.lower() in haystack:
                index = haystack.find(pattern.lower())
                snippet = haystack[max(0, index - 80):index + len(pattern) + 80].replace('\n', ' ')
                environment_errors.append(dict(run_id=run_id, instance=row.get('instance'),
                                               pattern=pattern, detail=snippet.strip()))
                redlines.append(f'environment_error:{pattern}:{run_id}')
    return dict(timeouts=timeouts, startup_failures=startup_failures,
                environment_errors=environment_errors, redlines=redlines)


def _relevant_lessons(rows, focus):
    data = yaml.safe_load((corpus.HERE / 'knowledge/lessons.yaml').read_text()) or {}
    tokens = {str(token).lower() for row in rows for token in (
        row.get('instance'), row.get('model'), row.get('policy')) if token}
    tokens.add(str(focus).lower())
    lessons = []
    for source in ('shared_antipatterns', 'task_conditional', 'model_conditional'):
        for item in data.get(source) or []:
            text = json.dumps(item, ensure_ascii=False).lower()
            if source == 'shared_antipatterns' or any(token and token in text for token in tokens):
                lessons.append(dict(source=source, **item))
    return lessons


def diagnose(state, standards, focus='all'):
    cursor = board.cursor(state)
    index = corpus.load(state / 'corpus.json') or {}
    live = _live_metrics(state)
    rows = _selected_rows(state, index, cursor, live)
    event_cache = {}
    report = dict(
        generated_at=datetime.now(timezone.utc).isoformat(),
        round=cursor.get('round'), stage=cursor.get('stage'), focus=focus,
        tool_account=_tool_account(rows, live, event_cache),
        model_account=_model_account(rows, index, standards),
        anomalies=_anomalies(rows, live, event_cache),
        lessons=_relevant_lessons(rows, focus),
    )
    corpus.dump(state / 'reviews/diagnosis.json', report)
    folder = board.round_dir(state, cursor)
    if folder.is_dir():
        corpus.dump(folder / 'diagnosis.json', report)
    return report


# ---------------------------------------------------------------------------
# Boundary gate, local tests and layered verification
# ---------------------------------------------------------------------------

def _boundary(allow_mechanism):
    changes = loop_mod.worktree_changes()
    categories = changes['uncommitted_categories']
    forbidden = [p for p in categories['mechanism']
                 if p.startswith(('src/', 'instrumentation/'))]
    return dict(
        changes=changes,
        forbidden=forbidden,
        allowed=allow_mechanism or not forbidden,
        policy_loop_changed=bool(categories['policy_loop']),
        policy_changed=bool(categories['policy']),
        mechanism_changed=bool(forbidden),
        required_suites=([name for name, needed in (
            ('framework', bool(categories['policy_loop'])),
            ('policy', bool(categories['policy'])),
        ) if needed]),
    )


def _concise(output, limit=3000):
    text = (output or '').strip()
    if len(text) <= limit:
        return text
    return text[-limit:]


def _run_suite(command, cwd):
    env = dict(os.environ)
    paths = [str(cwd), str(Path(cwd) / 'policy_lib')]
    if env.get('PYTHONPATH'):
        paths.append(env['PYTHONPATH'])
    env['PYTHONPATH'] = os.pathsep.join(paths)
    try:
        proc = subprocess.run(command, cwd=str(cwd), env=env, capture_output=True, text=True, timeout=600)
    except (OSError, subprocess.SubprocessError) as exc:
        return dict(command=command, returncode=2, output=str(exc), concise=str(exc))
    output = (proc.stdout or '') + (proc.stderr or '')
    return dict(command=command, returncode=proc.returncode, output=output, concise=_concise(output))


def _run_tests(cwd, cfg):
    framework = _override('POLICY_LOOP_FRAMEWORK_TEST_CMD', cfg['tests']['framework'])
    policy = _override('POLICY_LOOP_POLICY_TEST_CMD', cfg['tests']['policy'])
    suites = {'policy': _run_suite(policy, cwd), 'framework': _run_suite(framework, cwd)}
    passed = all(suite['returncode'] == 0 for suite in suites.values())
    failures = [f"{name}: {suite['concise']}" for name, suite in suites.items() if suite['returncode']]
    return dict(passed=passed, suites=suites, concise='\n'.join(failures))


def _verify_namespace(args, quick=False, round_=False):
    from argparse import Namespace
    return Namespace(
        remote=args.remote, base_rev='HEAD', candidate_rev='WORKTREE',
        ascout_bin=corpus.ROOT / 'target/release/ascout-control-plane',
        jobs=None, round=round_, quick=quick, include_diagnostic=False,
        instance=[], model=[], spec_model=[], tag=[], run_id=[],
    )


def _normalize_predictions(predictions, matrix, template):
    if isinstance(predictions, dict) and predictions:
        if 'per_workload' in predictions or any(
                isinstance(value, dict) and any(k in value for k in ('at_least', 'at_most'))
                for value in predictions.values()):
            return predictions
    result = dict(template or {})
    per_workload = dict(result.get('per_workload') or {})
    for instance in matrix:
        bounds = dict(per_workload.get(instance) or {})
        if bounds.get('speedup_at_least') is None:
            bounds['speedup_at_least'] = 1.0
        bounds.setdefault('wall_seconds_at_most', None)
        per_workload[instance] = bounds
    result['per_workload'] = per_workload
    return result


# ---------------------------------------------------------------------------
# Live execution and per-workload circuit breaker
# ---------------------------------------------------------------------------

def run_live_instance(args, state, instance, host=None):
    if not args.remote:
        raise ValueError('live stage requires --remote or --dry-run')
    host = host or remote_runner.Host(args.remote)
    from argparse import Namespace
    live_args = Namespace(
        remote=args.remote, instances=[instance], parallel=1, policy='coding', policy_dir=None,
        model=args.model, spec_model=args.spec_model, timeout=args.timeout,
        out_dir=state / 'live', smoke_no_model=False,
    )
    code, info = remote_runner.run_live(host, live_args)
    return dict(info, exit_code=code)


def _live_run(info, instance):
    runs = info.get('runs') or []
    if not runs:
        return dict(instance=instance, exit_code=info.get('exit_code', 2),
                    error=info.get('error') or 'live runner returned no run result')
    result = dict(runs[0])
    output = result.get('output')
    if output:
        metrics = corpus.load(Path(output) / 'metrics.json')
        if isinstance(metrics, dict):
            merged = dict(metrics)
            merged.update({key: value for key, value in result.items() if value is not None})
            result = merged
    result.setdefault('instance', instance)
    timing = result.get('timing') or {}
    saved = timing.get('saved_tool_seconds') or 0.0
    authority = timing.get('authority_tool_seconds') or 0.0
    denominator = saved + authority
    if denominator > 0:
        result['tool_mask'] = saved / denominator
    else:
        result.setdefault('tool_mask', None)
    if result.get('status') is not None:
        result['passed'] = result.get('status') == 'succeeded' and result.get('acceptance_exit') == 0
    else:
        result['passed'] = result.get('exit_code') == 0
    return result


def _budget_stop(cursor, round_spent, total_spent, max_spend):
    remaining = cursor.get('budget_remaining')
    if remaining is not None and remaining - round_spent <= 0:
        return 'budget_exhausted'
    if max_spend is not None and total_spent >= max_spend:
        return 'max_spend_exceeded'
    return None


def _live_log_text(run):
    parts = []
    paths = []
    for key in ('output', 'output_dir'):
        base = run.get(key)
        if base:
            base = Path(base)
            paths.extend(base / name for name in (
                'events.jsonl', 'live-stderr.log', 'acceptance.log', 'control.log', 'ascout.log', 'agent.log'))
    run_dir = run.get('run_dir')
    if run_dir:
        base = Path(run_dir)
        paths.extend(base / name for name in ('events.jsonl', 'live-stderr.log', 'acceptance.log'))
    seen = set()
    for path in paths:
        if path in seen:
            continue
        seen.add(path)
        if path.is_file():
            try:
                parts.append(path.read_text(errors='replace'))
            except OSError:
                pass
    return '\n'.join(parts)


def _breaker_trip(tracker, run, focus, cfg, timeout_limit=None):
    error = ' '.join(str(value) for value in (run.get('error'),) if value)
    status = str(run.get('status') or '').lower()
    haystack = (error + '\n' + _live_log_text(run)).lower()
    env_error = any(pattern in haystack for pattern in ENV_ERROR_PATTERNS)
    startup = bool(re.search(r'startup|HTTP (?:402|503)|failed before readiness|control plane exited',
                             error, re.I))
    wall = run.get('wall_seconds')
    timeout = (bool(re.search(r'timeout|timed out', error, re.I))
               or 'timeout' in status or 'timed_out' in status or 'timed out' in status
               or (timeout_limit is not None and isinstance(wall, (int, float)) and wall >= timeout_limit))
    tracker['completed'] += 1
    tracker['passed'] += int(bool(run.get('passed')))
    if env_error or startup:
        return 'startup_or_environment_error'
    if timeout:
        tracker['timeouts'] += 1
        if tracker['timeouts'] >= cfg['max_timeouts']:
            return 'timeout_redline'
    tool_mask = run.get('tool_mask')
    if focus == 'tool' and (tool_mask is None or tool_mask <= 0):
        tracker['consecutive_unmasked'] += 1
        tracker['unmasked_cost'] += float(run.get('cost') or 0.0)
        if (tracker['consecutive_unmasked'] >= cfg['max_consecutive_unmasked']
                and tracker['unmasked_cost'] > cfg['max_extra_cost_without_mask']):
            return 'tool_no_masking_cost_redline'
    else:
        tracker['consecutive_unmasked'] = 0
        tracker['unmasked_cost'] = 0.0
    if (tracker['completed'] >= cfg['min_pass_samples']
            and tracker['passed'] / tracker['completed'] < cfg['min_pass_rate']):
        return 'pass_rate_redline'
    return None


def _baseline_context(state, standards, runs):
    index = corpus.load(state / 'corpus.json') or {}
    baseline_policy = standards['live']['baseline_policy']
    baseline_rows = [r for r in index.get('runs', [])
                     if r.get('live_benchmark') and r.get('policy') == baseline_policy]
    speedups = []
    base_passed = base_total = 0
    for run in runs:
        instance = run.get('instance')
        wall = run.get('wall_seconds')
        cohort = board.cohort_key(run)
        refs = [r for r in baseline_rows if r.get('instance') == instance and board.cohort_key(r) == cohort]
        if not refs:
            refs = [r for r in baseline_rows if r.get('instance') == instance
                    and (r.get('model'), r.get('driver'), r.get('thinking'))
                    == (cohort[0], cohort[2], cohort[3])]
        ref_walls = [r['wall_seconds'] for r in refs
                     if isinstance(r.get('wall_seconds'), (int, float)) and r['wall_seconds'] > 0]
        if ref_walls and isinstance(wall, (int, float)) and wall > 0:
            speedups.append(median(ref_walls) / wall)
        base_total += len(refs)
        base_passed += sum(r.get('acceptance_exit') == 0 and r.get('status') == 'succeeded' for r in refs)
    return speedups, (base_passed / base_total if base_total else None)


def _expected_gain(runs, focus, state=None, standards=None):
    tool_gain = any(((run.get('timing') or {}).get('saved_tool_seconds') or 0) > 0
                    or (run.get('tool_mask') or 0) > 0 for run in runs)
    if focus == 'tool':
        return tool_gain
    saved_model = any(((run.get('timing') or {}).get('saved_model_seconds') or 0) > 0 for run in runs)
    speedups, baseline_pass = ([], None)
    if state is not None and standards is not None:
        speedups, baseline_pass = _baseline_context(state, standards, runs)
    end_to_end = bool(speedups) and median(speedups) > 1.0
    passed = [bool(run.get('passed')) for run in runs if 'passed' in run]
    candidate_pass = sum(passed) / len(passed) if passed else None
    pass_ok = True
    if candidate_pass is not None:
        pass_ok = candidate_pass >= baseline_pass if baseline_pass is not None else all(passed)
    model_gain = (end_to_end or saved_model) and pass_ok
    return model_gain if focus == 'model' else (tool_gain or model_gain)


def _recover_verify_stage(state, outer):
    if board.cursor(state)['stage'] == 'verify':
        try:
            board.advance(state, 'fail', outer=outer)
        except ValueError:
            pass


# ---------------------------------------------------------------------------
# Orchestration loop
# ---------------------------------------------------------------------------

def _handoff(state, status, reason, rounds, summary, folder=None, **extra):
    result = dict(status=status, reason=reason, rounds=rounds, summary=summary, **extra)
    corpus.dump(state / 'orchestrator.json', result)
    if folder is not None:
        corpus.dump(folder / 'orchestration.json', result)
    return result


def _round_summary(cursor, **extra):
    return dict(round=cursor.get('round'), stage=cursor.get('stage'), **extra)


def orchestrate(args, state, standards):
    cfg = _cfg(standards)
    outer = standards['outer_review']
    if args.max_rounds < 1:
        raise ValueError('--max-rounds must be positive')
    if args.max_spend is not None and (not math.isfinite(args.max_spend) or args.max_spend < 0):
        raise ValueError('--max-spend must be a finite nonnegative amount')
    if not 0 < args.timeout < float('inf'):
        raise ValueError('--timeout must be positive and finite')
    rounds = []
    spent = 0.0
    c = board.cursor(state)
    if c['stage'] == 'outer_review':
        if c['cycle_round'] >= outer['cycle_rounds'][1]:
            return _handoff(state, 'stopped', 'cycle_limit', rounds,
                            f"cycle limit reached at round {c['round']}; review with a human")
        board.advance(state, 'resume', outer=outer)
        c = board.cursor(state)
    if c['stage'] != 'propose':
        return _handoff(state, 'stopped', f"cursor_stage_{c['stage']}", rounds,
                        f"cursor is in stage {c['stage']}; finish or reset it before orchestrating")

    for _ in range(args.max_rounds):
        c = board.cursor(state)
        round_spent = 0.0
        guard = _budget_stop(c, round_spent, spent, args.max_spend)
        if guard == 'max_spend_exceeded':
            return _handoff(state, 'stopped', 'max_spend_exceeded', rounds,
                            f"max spend {args.max_spend} reached before round {c['round'] + 1}")
        if guard == 'budget_exhausted':
            return _handoff(state, 'stopped', 'budget_exhausted', rounds,
                            f"remaining budget is {c['budget_remaining']}; stopping before live")
        if c.get('consecutive_live_without_gain', 0) >= cfg['max_rounds_without_gain']:
            return _handoff(state, 'stopped', 'no_gain', rounds,
                            f"{c['consecutive_live_without_gain']} live rounds without gain")

        diagnosis = diagnose(state, standards, focus=args.focus)
        try:
            plan = _invoke_agent('planner', _planner_prompt(state, standards, diagnosis, args, c),
                                 cfg, corpus.ROOT)
        except (OSError, RuntimeError, ValueError) as exc:
            return _handoff(state, 'stopped', 'planner_failed', rounds, str(exc), diagnosis=diagnosis)
        decision = str(plan.get('decision') or 'continue').lower()
        if decision in ('stop', 'need_human'):
            reason = plan.get('reason') or f'planner requested {decision}'
            return _handoff(state, 'stopped', decision, rounds, reason,
                            diagnosis=diagnosis, planner=plan)
        direction = plan.get('direction') or args.direction or f'{args.focus} round {c["round"] + 1}'
        try:
            board.advance(state, 'init', direction=direction, agent=args.agent, outer=outer,
                          matrix=standards['matrix'], debt=board.patch_debt(standards))
        except ValueError as exc:
            return _handoff(state, 'stopped', 'init_failed', rounds, str(exc))
        c = board.cursor(state)
        folder = board.round_dir(state, c)
        proposal = board.proposal(folder)
        proposal['objective'] = plan.get('objective') or direction
        proposal['kind'] = plan.get('kind') if plan.get('kind') in board.KINDS else 'general_logic'
        proposal['predictions'] = _normalize_predictions(plan.get('predictions'), standards['matrix'],
                                                         proposal.get('predictions'))
        (folder / 'proposal.yaml').write_text(yaml.safe_dump(proposal, sort_keys=False))
        corpus.dump(folder / 'diagnosis.json', diagnosis)

        prompt = _implementer_prompt(direction, proposal, diagnosis, args)
        try:
            implementation = _invoke_agent('implementer', prompt, cfg, corpus.ROOT)
        except (OSError, RuntimeError, ValueError) as exc:
            _recover_verify_stage(state, outer)
            return _handoff(state, 'stopped', 'implementer_failed', rounds, str(exc),
                            folder=folder, diagnosis=diagnosis)

        attempt = 0
        tests = None
        boundary = None
        while True:
            boundary = _boundary(args.allow_mechanism)
            if not boundary['allowed']:
                detail = f"forbidden mechanism edits: {', '.join(boundary['forbidden'])}"
                _recover_verify_stage(state, outer)
                return _handoff(state, 'stopped', 'boundary_violation', rounds, detail,
                                folder=folder, boundary=boundary)
            tests = _run_tests(corpus.ROOT, cfg)
            if tests['passed']:
                break
            if attempt >= cfg['max_fix_attempts']:
                detail = f"local tests failed after {attempt} fix attempts: {tests['concise']}"
                _recover_verify_stage(state, outer)
                return _handoff(state, 'stopped', 'tests_failed', rounds, detail,
                                folder=folder, tests=tests, boundary=boundary)
            attempt += 1
            retry_prompt = _implementer_prompt(direction, proposal, diagnosis, args,
                                               retry=attempt, failure=tests['concise'])
            try:
                implementation = _invoke_agent('implementer', retry_prompt, cfg, corpus.ROOT)
            except (OSError, RuntimeError, ValueError) as exc:
                _recover_verify_stage(state, outer)
                return _handoff(state, 'stopped', 'implementer_failed', rounds, str(exc),
                                folder=folder, tests=tests)

        # Layer 1: quick offline replay short-circuits the full replay.
        c = board.cursor(state)
        try:
            qcode, qreport = loop_mod.do_verify(state, _verify_namespace(args, quick=True),
                                                standards, c, folder, outer)
        except (OSError, RuntimeError, ValueError, KeyError, TypeError) as exc:
            _recover_verify_stage(state, outer)
            return _handoff(state, 'stopped', 'quick_verify_error', rounds, str(exc),
                            folder=folder, diagnosis=diagnosis)
        if qcode != 0:
            _recover_verify_stage(state, outer)
            return _handoff(state, 'stopped', 'quick_verify_failed', rounds,
                            f"quick offline replay exited {qcode}", folder=folder,
                            verify=qreport, diagnosis=diagnosis)

        # Layer 2: formal round verification.
        c = board.cursor(state)
        try:
            rcode, rreport = loop_mod.do_verify(state, _verify_namespace(args, round_=True),
                                                standards, c, folder, outer)
        except (OSError, RuntimeError, ValueError, KeyError, TypeError) as exc:
            _recover_verify_stage(state, outer)
            return _handoff(state, 'stopped', 'verify_error', rounds, str(exc),
                            folder=folder, diagnosis=diagnosis)
        if rcode != 0:
            reason = 'verify_failed' if rcode == 1 else 'verify_incomplete'
            return _handoff(state, 'stopped', reason, rounds,
                            f"formal offline replay exited {rcode}", folder=folder,
                            verify=rreport, diagnosis=diagnosis)

        c = board.cursor(state)
        if args.dry_run:
            return _handoff(state, 'stopped', 'dry_run', rounds,
                            f"round {c['round']} passed offline checks; live execution skipped",
                            folder=folder, diagnosis=diagnosis,
                            round_result=_round_summary(c, dry_run=True, tests=tests['passed'],
                                                        attempts=attempt))
        guard = _budget_stop(c, round_spent, spent, args.max_spend)
        if guard:
            return _handoff(state, 'stopped', guard, rounds,
                            f"refusing to start live runs: {guard}", folder=folder,
                            diagnosis=diagnosis, cursor=c)

        tracker = dict(completed=0, passed=0, timeouts=0, consecutive_unmasked=0, unmasked_cost=0.0)
        results, run_ids = [], []
        host = remote_runner.Host(args.remote) if args.remote else None
        trip = None
        trip_run = None
        for instance in standards['matrix']:
            guard = _budget_stop(board.cursor(state), round_spent, spent, args.max_spend)
            if guard:
                trip, trip_run = guard, None
                break
            info = run_live_instance(args, state, instance, host=host)
            run = _live_run(info, instance)
            results.append(run)
            if run.get('run_id'):
                run_ids.append(run['run_id'])
            cost = float(run.get('cost') or 0.0)
            spent += cost
            round_spent += cost
            reason = _breaker_trip(tracker, run, args.focus, cfg['circuit_breaker'],
                                   timeout_limit=args.timeout)
            if reason:
                trip, trip_run = reason, run
                break

        if trip:
            stop_reason = trip if trip in ('budget_exhausted', 'max_spend_exceeded') else f'circuit_breaker:{trip}'
            if run_ids:
                from argparse import Namespace
                try:
                    loop_mod.do_record_stop(state, Namespace(
                        decision='early_stop', reason=stop_reason, run_id=run_ids,
                        finish=True, expected_gain='no'), board.cursor(state), folder, outer)
                    loop_mod.do_ingest(state, Namespace(
                        remote=args.remote, bench_runs=corpus.BENCH, experiments=corpus.EXPERIMENT,
                        history_runs=corpus.HISTORY), standards, board.cursor(state), folder, outer)
                except (OSError, RuntimeError, ValueError, KeyError, TypeError) as exc:
                    trip_run = dict(trip_run or {}, ingest_error=str(exc))
            detail = (f"early stop after {len(results)} live run(s): {stop_reason}"
                      + (f" ({trip_run.get('run_id')})" if trip_run and trip_run.get('run_id') else ''))
            return _handoff(state, 'stopped', stop_reason, rounds, detail, folder=folder,
                            diagnosis=diagnosis, live_runs=results, trip_run=trip_run,
                            cursor=board.cursor(state))

        if not run_ids:
            return _handoff(state, 'stopped', 'no_live_runs', rounds,
                            'live stage produced no run IDs to record', folder=folder,
                            diagnosis=diagnosis, live_runs=results)

        gain = _expected_gain(results, args.focus, state=state, standards=standards)
        from argparse import Namespace
        loop_mod.do_record_stop(state, Namespace(
            decision='continue', reason=f'orchestrated {args.focus} round',
            run_id=run_ids, finish=True, expected_gain='yes' if gain else 'no'),
            board.cursor(state), folder, outer)
        ingested = loop_mod.do_ingest(state, Namespace(
            remote=args.remote, bench_runs=corpus.BENCH, experiments=corpus.EXPERIMENT,
            history_runs=corpus.HISTORY), standards, board.cursor(state), folder, outer)
        c = board.cursor(state)
        rounds.append(_round_summary(
            c, direction=direction, focus=args.focus, attempts=attempt,
            tests_passed=tests['passed'], framework_suite_ran=True,
            required_suites=boundary['required_suites'],
            quick_exit=qcode, verify_exit=rcode, live_run_ids=run_ids,
            expected_gain=gain, reviews=ingested.get('reviews'),
            live_runs=[{k: run.get(k) for k in ('run_id', 'instance', 'passed', 'tool_mask', 'cost')}
                       for run in results],
        ))

        if len(rounds) >= args.max_rounds:
            return _handoff(state, 'completed', 'max_rounds', rounds,
                            f"completed {len(rounds)} round(s)", folder=folder)
        if args.max_spend is not None and spent >= args.max_spend:
            return _handoff(state, 'stopped', 'max_spend_exceeded', rounds,
                            f"max spend {args.max_spend} reached after round {c['round']}", folder=folder)
        if c.get('budget_remaining') is not None and c['budget_remaining'] <= 0:
            return _handoff(state, 'stopped', 'budget_exhausted', rounds,
                            f"remaining budget is {c['budget_remaining']}", folder=folder)
        if c.get('consecutive_live_without_gain', 0) >= cfg['max_rounds_without_gain']:
            return _handoff(state, 'stopped', 'no_gain', rounds,
                            f"{c['consecutive_live_without_gain']} live rounds without gain", folder=folder)
        if c['stage'] == 'outer_review':
            if c['cycle_round'] >= outer['cycle_rounds'][1]:
                return _handoff(state, 'stopped', 'cycle_limit', rounds,
                                f"cycle limit reached at round {c['round']}", folder=folder)
            board.advance(state, 'resume', outer=outer)
        elif c['stage'] != 'propose':
            return _handoff(state, 'stopped', f"unexpected_stage_{c['stage']}", rounds,
                            f"cursor moved to unexpected stage {c['stage']}", folder=folder)
    return _handoff(state, 'completed', 'max_rounds', rounds,
                    f"completed {len(rounds)} round(s)")
