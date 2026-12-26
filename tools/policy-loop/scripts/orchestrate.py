"""Deterministic inner-loop orchestration and trajectory diagnosis for policy-loop.

The script owns the mechanical inner loop: analyze and plan, modify code, run
layered static checks, verify live workloads one at a time (optionally with
pipelined prefetch), analyze each live run and apply bounded patches, then
record, ingest, render boards, and compute gain-upper-bound deviation for the
next round.  Headless agent CLIs are configurable command templates.
"""
from collections import defaultdict
from concurrent.futures import ThreadPoolExecutor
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
from tempfile import NamedTemporaryFile

import yaml

import analysis
import board
import corpus
import formal_verify
import loop as loop_mod
import remote_runner


MAX_INLINE_PROMPT_BYTES = 96_000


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
    cfg.setdefault('pipeline_live', True)
    cfg.setdefault('policy', 'coding')
    goals_cfg = dict(cfg.get('goals') or standards.get('goals') or {})
    goals_cfg.setdefault('goal', 'minimize task completion wall time')
    goals_cfg.setdefault('priority', 'improve tool masking rate without regressing pass rate or cost')
    cfg['goals'] = goals_cfg
    if not cfg.get('policy'):
        cfg['policy'] = standards.get('policy') or 'coding'
    agents = dict(cfg.get('agents') or {})
    agents.setdefault('planner', {}).setdefault('command', ['agy', '--print', '--output-format', 'json'])
    agents.setdefault('implementer', {}).setdefault('command', ['pi', '--print', '--mode', 'json'])
    agents.setdefault('analyzer', {})
    cfg['agents'] = agents
    tests = dict(cfg.get('tests') or {})
    tests.setdefault('framework', [sys.executable, '-m', 'unittest', 'discover', '-s', 'tools/policy-loop/tests'])
    tests.setdefault('policy', [sys.executable, '-m', 'unittest', 'discover', '-s', 'policy_lib/tests'])
    cfg['tests'] = tests
    live = dict(cfg.get('live_analysis') or {})
    if live.get('enabled') is False:
        live['mode'] = 'off'
    live.setdefault('mode', 'every')
    live.setdefault('max_live_patches', cfg.get('max_live_patches', 1))
    cfg['live_analysis'] = live
    breaker = dict(cfg.get('circuit_breaker') or {})
    breaker.setdefault('max_timeouts', 1)
    breaker.setdefault('min_pass_rate', 0.5)
    breaker.setdefault('min_pass_samples', 2)
    breaker.setdefault('max_consecutive_unmasked', 2)
    breaker.setdefault('max_extra_cost_without_mask', 0.25)
    cfg['circuit_breaker'] = breaker
    analysis_cfg = dict(cfg.get('analysis') or {})
    analysis_cfg.setdefault('fact_table_version', analysis.FACT_TABLE_VERSION)
    analysis_cfg.setdefault('require_claim', False)
    analysis_cfg.setdefault('min_global_gain_ratio', 0.01)
    analysis_cfg.setdefault('min_potential_saved_seconds', 0.1)
    analysis_cfg.setdefault('distribution_shift_threshold', 0.15)
    single_step = dict(analysis_cfg.get('single_step_eval') or {})
    single_step.setdefault('enabled', False)
    single_step.setdefault('command', None)
    single_step.setdefault('max_samples', 3)
    analysis_cfg['single_step_eval'] = single_step
    formal = dict(analysis_cfg.get('formal_verification') or {})
    formal.setdefault('z3', True)
    formal.setdefault('hypothesis', True)
    formal.setdefault('max_examples', 25)
    formal.setdefault('external_verifiers', [])
    analysis_cfg['formal_verification'] = formal
    cfg['analysis'] = analysis_cfg
    return cfg


def goals(standards, goal=None, priority=None):
    cfg = _cfg(standards)
    return {'goal': goal or cfg['goals']['goal'],
            'priority': priority or cfg['goals']['priority']}


def resolve_policy(standards, policy=None):
    return policy or _cfg(standards)['policy'] or 'coding'


def _effective_tool(focus, policy):
    return focus == 'tool' or policy == 'tool_only' or str(policy).startswith('tool_only')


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
    env_names = {
        'planner': 'POLICY_LOOP_PLANNER_CMD',
        'implementer': 'POLICY_LOOP_IMPLEMENTER_CMD',
        'analyzer': 'POLICY_LOOP_ANALYZER_CMD',
    }
    env_name = env_names.get(role)
    if env_name and os.environ.get(env_name):
        return _command(os.environ[env_name])
    spec = cfg['agents'].get(role) or {}
    command = spec.get('command')
    if role == 'analyzer' and not command:
        command = (cfg.get('live_analysis') or {}).get('command')
    if role == 'analyzer' and not command:
        return None
    if not command:
        command = cfg['agents'][role]['command']
    return _command(command)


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
            if isinstance(result, dict) and ('decision' in result or 'direction' in result or 'action' in result):
                return result
        for result in results:
            if isinstance(result, dict) and (result.get('text') or result.get('status')
                                              or result.get('summary')):
                return result
        return results[0] if results and isinstance(results[0], dict) else {}
    if not isinstance(obj, dict):
        return {'text': str(obj)}
    if 'decision' in obj or 'direction' in obj or 'action' in obj:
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
        if isinstance(result, dict) and ('decision' in result or 'direction' in result or 'action' in result):
            return result
        extracted.append(result)
    for result in extracted:
        if isinstance(result, dict) and (result.get('text') or result.get('status')
                                          or result.get('summary')):
            return result
    return extracted[0] if extracted and isinstance(extracted[0], dict) else {'text': stripped}


def _invoke_agent(role, prompt, cfg, cwd):
    command = _agent_command(cfg, role)
    timeout = float(cfg.get('agent_timeout_seconds', 1800))
    try:
        prompt_bytes = len(prompt.encode('utf-8'))
        if prompt_bytes > MAX_INLINE_PROMPT_BYTES or any(
            len(part.replace('{prompt}', '').encode('utf-8')) + part.count('{prompt}') * prompt_bytes
            > MAX_INLINE_PROMPT_BYTES for part in command if '{prompt}' in part
        ):
            directory = (corpus.STATE / 'prompts').resolve()
            directory.mkdir(parents=True, exist_ok=True)
            with NamedTemporaryFile(mode='w', encoding='utf-8', prefix=f'{role}-', suffix='.txt',
                                    dir=directory, delete=False) as handle:
                handle.write(prompt)
                prompt_path = handle.name
            prompt = (f'Read and follow the complete prompt and JSON context in {prompt_path}. '
                      'Return only the required JSON object.')
        if any('{prompt}' in part for part in command):
            command = [part.replace('{prompt}', prompt) for part in command]
        else:
            command = [*command, prompt]
        proc = subprocess.run(command, cwd=str(cwd), env=dict(os.environ), capture_output=True,
                              text=True, timeout=timeout)
    except (OSError, subprocess.SubprocessError) as exc:
        raise RuntimeError(f'{role} CLI failed: {exc}') from exc
    if proc.returncode:
        detail = (proc.stderr or proc.stdout or '').strip()[-1500:]
        raise RuntimeError(f'{role} CLI exit {proc.returncode}: {detail}')
    return _agent_object(proc.stdout)


# ---------------------------------------------------------------------------
# Planning and round inputs
# ---------------------------------------------------------------------------

def _load_boards(state):
    boards = {}
    for name in ('01-time', '02-deviation', '03-efficiency', '04-debt', '05-agents'):
        path = state / 'reviews' / f'{name}.json'
        data = corpus.load(path)
        if name == '01-time' and data is not None:
            data = dict(
                matrix=data.get('matrix'), baseline_policy=data.get('baseline_policy'),
                main_policy_version=data.get('main_policy_version'),
                excluded_startup_failures=(data.get('excluded_startup_failures') or {}).get('count'),
                cohorts=[dict(
                    model=c.get('model'), environment=c.get('environment'), driver=c.get('driver'),
                    thinking=c.get('thinking'),
                    baseline={instance: {key: stats[key] for key in
                                         ('runs', 'median_seconds', 'pass_rate', 'mean_cost')}
                              for instance, stats in c['baseline'].items()},
                    comparisons={version: {k: result[k] for k in ('tier_b', 'metrics', 'failed', 'incomplete')}
                                 for version, result in c['comparisons'].items()},
                ) for c in data.get('cohorts', [])],
            )
        elif name == '02-deviation' and data is not None:
            rounds = data.get('rounds', [])
            data = dict(data, rounds=rounds[-3:], total_rounds=len(rounds))
        elif name == '05-agents' and data is not None:
            # The planner already receives all three lesson lists separately.
            data.pop('lessons', None)
        boards[name] = dict(path=str(path.resolve()), summary=data) if data is not None else None
    return boards


def _load_lessons():
    data = yaml.safe_load((corpus.HERE / 'knowledge/lessons.yaml').read_text()) or {}
    return {key: data.get(key) or [] for key in ('shared_antipatterns', 'task_conditional', 'model_conditional')}


def _previous_round_inputs(state, cursor):
    if (cursor.get('round') or 0) <= 0:
        return None, None
    folder = board.round_dir(state, cursor)
    deviation = corpus.load(folder / 'deviation.json')
    if deviation is None:
        deviation = corpus.load(state / 'reviews/deviation.json')
    live = corpus.load(folder / 'live_analysis.json')
    return deviation, live


def _live_analysis_summary(records):
    if not isinstance(records, list):
        return records
    summary = []
    for record in records:
        if not isinstance(record, dict):
            continue
        features = record.get('features') or {}
        summary.append(dict(
            instance=record.get('instance') or features.get('instance'),
            run_id=record.get('run_id') or features.get('run_id'),
            action=record.get('action'), reason=record.get('reason'), source=record.get('source'),
            passed=features.get('passed'), tool_mask=features.get('tool_mask'),
            saved_tool_seconds=features.get('saved_tool_seconds'),
            wall_seconds=features.get('wall_seconds'), cost=features.get('cost'),
            timeout=features.get('timeout'), env_errors=features.get('env_errors'),
            error=features.get('error'), issue=record.get('issue'),
            unmasked_tools=features.get('unmasked_tools'),
        ))
    return summary


def _planner_prompt(state, standards, diagnosis, args, cursor, goals_data, previous_deviation,
                    previous_live_analysis, debt, policy, effective_tool):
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
        'last_round_gap_analysis': 'why the previous round missed its previous gain upper bound (empty note on first round)',
        'findings': {'optimizations': [], 'bugs': [], 'new_ideas': []},
        'design': 'complete reliable fix/optimization design',
        'gain_upper_bound': {
            'metric': 'tool_mask | saved_tool_seconds | speedup | wall_seconds | pass_rate | mean_cost',
            'value': 0.0,
            'unit': 'ratio | seconds | x | cost',
            'basis': 'quantitative calculation basis for this upper bound',
        },
        'track': 'local_fact_table | holistic_exploration',
        'claim': {
            'target_filter': {'action_type': 'tool_execution | read_tool | write_tool | test_build_tool | other_tool',
                              'tool_name': 'optional tool name',
                              'break_stage': 'optional break stage',
                              'command_regex': 'optional regex',
                              'min_duration_seconds': 0.0},
            'decision_surface': 'policy surface this claim changes',
            'expected_transition': 'expected before -> after behavior',
            'non_regression_scope': {'benefited': True},
        },
        'timeline_basis': 'required for holistic_exploration: whole-run critical-path compression estimate',
        'pilot_instances': 'required for holistic_exploration: 1-2 low-cost pilot instances',
        'fact_table_gap': 'required for holistic_exploration: dimensions to backfill into the fact table',
    }
    context = dict(
        goals=goals_data,
        policy=policy,
        focus=args.focus,
        effective_focus='tool' if effective_tool else args.focus,
        patch_debt=debt,
        boards=_load_boards(state),
        lessons=_load_lessons(),
        diagnosis=diagnosis,
        previous_deviation=previous_deviation,
        last_round_gap_analysis_input=previous_deviation,
        previous_live_analysis=_live_analysis_summary(previous_live_analysis),
        cursor=cursor,
        direction_hint=args.direction,
    )
    text = (
        'You are the inner-loop planner/designer for the AgentScout policy iteration loop.\n'
        'Read the top-level dual goals, 5 review boards, auto diagnosis, patch debt status, '
        '3-layer lessons, previous deviation report and per-workload live analysis before designing.\n'
        'Use track local_fact_table (default) with a mechanism claim that is evaluated against the '
        'historical fact table before coding; use holistic_exploration only with timeline_basis, '
        'pilot_instances (1-2) and fact_table_gap.\n'
        'Only return a single JSON object matching this schema:\n'
        f'{json.dumps(schema, ensure_ascii=False, indent=2)}\n'
    )
    if debt.get('verdict') == 'CONSOLIDATION_REQUIRED':
        text += ('Patch debt requires consolidation: set kind to general_logic and consolidate temporary patches.\n')
    text += f'Mandatory inputs:\n{json.dumps(context, ensure_ascii=False)}\n'
    return text


def _implementer_prompt(direction, proposal, diagnosis, args, retry=0, failure=None,
                        goals_data=None, policy='coding', counterexamples=None):
    text = (
        'You are the policy-loop implementer. Modify the repository directly to implement this round.\n'
        'Do NOT invoke any subagents or delegated tasks.\n'
        'Stay inside the allowed boundary: you may edit tools/policy-loop/, assets/policy/ and policy_lib/; '
        'do not edit src/ or instrumentation/ unless mechanism edits were explicitly allowed.\n'
        'If you change tools/policy-loop/, its unit tests must pass. '
        'If you change assets/policy/ or policy_lib/, policy_lib tests must pass.\n'
        f'Top-level goals: {json.dumps(goals_data or {}, ensure_ascii=False)}\n'
        f'Policy: {policy}\n'
        f'Direction: {direction}\n'
        f'Proposal:\n{yaml.safe_dump(proposal, sort_keys=False)}\n'
        f'Diagnosis (summary):\n{json.dumps(diagnosis, ensure_ascii=False, indent=2)}\n'
    )
    if counterexamples:
        text += (
            'Targeted counterexamples from the historical fact table '
            '(respect the non_regression_scope):\n'
            f'{json.dumps(_counterexample_brief(counterexamples), ensure_ascii=False, indent=2)}\n'
        )
    text += 'Finish by returning a JSON object with status and a concise summary.\n'
    if retry:
        text += (
            f'\nPrevious validation attempt failed (fix attempt {retry}). '
            'Fix the reported errors without widening scope:\n'
            f'{failure}\n'
        )
    return text


def _analyzer_prompt(standards, args, goals_data, policy, features, plan, diagnosis, history):
    schema = {
        'action': 'continue | patch | early_stop',
        'reason': 'why this action follows from the objective features and issues',
        'issue': 'specific implementation issue found, if any',
        'patch_instruction': 'concrete patch instruction when action is patch',
    }
    context = dict(
        goals=goals_data,
        policy=policy,
        focus=args.focus,
        features=features,
        gain_upper_bound=plan.get('gain_upper_bound'),
        design=plan.get('design'),
        diagnosis_summary=diagnosis.get('anomalies') if isinstance(diagnosis, dict) else None,
        previous_live_analysis=_live_analysis_summary(history[-3:]) if history else [],
    )
    return (
        'You are the live-run analyzer for one AgentScout policy workload.\n'
        'Explain this workload\'s objective features and any issue encountered, then choose '
        'continue (run next workload), patch (fix an implementation bug first), or early_stop.\n'
        'Only return a single JSON object matching this schema:\n'
        f'{json.dumps(schema, ensure_ascii=False, indent=2)}\n'
        f'Context:\n{json.dumps(context, ensure_ascii=False, indent=2)}\n'
    )


def _normalize_gain_bound(raw, focus, policy):
    default_metric = 'tool_mask' if _effective_tool(focus, policy) else 'speedup'
    if isinstance(raw, dict):
        out = dict(raw)
        metric = raw.get('metric') or raw.get('name') or raw.get('target') or raw.get('dimension') or default_metric
        value = None
        for key in ('value', 'upper_bound', 'amount', 'max_gain', 'gain', 'bound', 'estimate'):
            if key in raw and raw[key] is not None:
                value = raw[key]
                break
        if isinstance(value, str):
            try:
                value = float(value)
            except ValueError:
                pass
        out['metric'] = metric
        out['value'] = value
        basis = None
        for key in ('basis', 'calculation', 'rationale', 'explanation', 'reasoning',
                    'justification', 'evidence'):
            if raw.get(key):
                basis = raw[key]
                break
        out['basis'] = basis or ''
        out.setdefault('unit', raw.get('unit') or raw.get('units') or '')
        return out
    if isinstance(raw, (int, float)):
        return {'metric': default_metric, 'value': raw, 'unit': '', 'basis': ''}
    return {'metric': default_metric, 'value': None, 'unit': '', 'basis': str(raw or '')}


def _normalize_findings(raw):
    findings = dict(raw) if isinstance(raw, dict) else {}
    for key in ('optimizations', 'bugs', 'new_ideas'):
        value = findings.get(key)
        if value is None:
            value = []
        elif not isinstance(value, list):
            value = [value]
        findings[key] = value
    return findings


def _normalize_plan(plan, direction, proposal_template, standards, goals_data, policy, focus,
                    previous_deviation):
    out = dict(plan)
    decision = str(plan.get('decision') or 'continue').lower()
    out['decision'] = decision if decision in ('continue', 'stop', 'need_human') else 'continue'
    out['direction'] = plan.get('direction') or direction
    out['objective'] = plan.get('objective') or out['direction']
    out['kind'] = plan.get('kind') if plan.get('kind') in board.KINDS else 'general_logic'
    template = (proposal_template or {}).get('predictions')
    out['predictions'] = _normalize_predictions(plan.get('predictions'), standards['matrix'], template)
    out['findings'] = _normalize_findings(plan.get('findings'))
    out['design'] = plan.get('design') if plan.get('design') not in (None, '') else out['objective']
    gap = plan.get('last_round_gap_analysis')
    if gap in (None, ''):
        gap = (previous_deviation or {}).get('summary') or ''
    out['last_round_gap_analysis'] = gap
    out['gain_upper_bound'] = _normalize_gain_bound(plan.get('gain_upper_bound'), focus, policy)
    track = plan.get('track')
    out['track'] = track if track in ('local_fact_table', 'holistic_exploration') else 'local_fact_table'
    out['claim'] = plan.get('claim') if isinstance(plan.get('claim'), dict) else None
    for key in ('timeline_basis', 'pilot_instances', 'fact_table_gap'):
        out[key] = plan.get(key)
    out['goals'] = goals_data
    out['policy'] = policy
    return out


# ---------------------------------------------------------------------------
# Diagnosis: lossless tool account vs. lossy model/end-to-end account
# ---------------------------------------------------------------------------

def _live_metrics(state):
    results = {}
    for path in sorted((state / 'live').glob('*/metrics.json')):
        try:
            metrics = corpus.load(path)
            mtime_ms = path.stat().st_mtime_ns // 1_000_000
        except (OSError, ValueError):
            continue
        if isinstance(metrics, dict) and metrics.get('run_id'):
            results[metrics['run_id']] = dict(metrics, output_dir=str(path.parent),
                                              metrics_mtime_ms=mtime_ms)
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


def _run_dir_for_row(row, live):
    for key in ('run_dir',):
        value = row.get(key)
        if value and (Path(value) / 'events.jsonl').is_file():
            return Path(value)
    for key in ('output_dir', 'output'):
        value = row.get(key)
        if value and (Path(value) / 'events.jsonl').is_file():
            return Path(value)
    run_id = row.get('run_id')
    local = (live or {}).get(run_id) or {}
    for key in ('run_dir', 'output_dir'):
        value = local.get(key)
        if value and (Path(value) / 'events.jsonl').is_file():
            return Path(value)
    return None


def _fact_rows(state, rows):
    index = corpus.load(state / 'corpus.json') or {}
    by_id = {r.get('run_id'): r for r in index.get('runs', []) if r.get('run_id')}
    live = _live_metrics(state)
    fact_rows = []
    seen_runs = set()
    for row in rows or []:
        run_id = row.get('run_id')
        if run_id and run_id in seen_runs:
            continue
        candidate = dict(by_id.get(run_id) or {})
        for key, value in row.items():
            if value is not None:
                candidate[key] = value
        run_dir = _run_dir_for_row(candidate, live)
        if run_dir is None:
            continue
        if run_id:
            seen_runs.add(run_id)
        table = analysis.extract_run_fact_table(
            run_dir, run_id=run_id or candidate.get('run_id'),
            instance=row.get('instance') or candidate.get('instance'))
        fact_rows.extend(table['rows'])
    return fact_rows


def fact_table(state, standards, focus='all', run_dir=None, run_id=None, instance=None):
    if run_dir is not None:
        return analysis.extract_run_fact_table(Path(run_dir), run_id=run_id, instance=instance)
    cursor = board.cursor(state)
    index = corpus.load(state / 'corpus.json') or {}
    live = _live_metrics(state)
    rows = _selected_rows(state, index, cursor, live)
    fact_rows = _fact_rows(state, rows)
    return dict(
        fact_version=analysis.FACT_TABLE_VERSION,
        runs=[row.get('run_id') for row in rows if row.get('run_id')],
        run_count=len(rows),
        row_count=len(fact_rows),
        rows=fact_rows,
        timeline_summary=analysis.timeline_summary(fact_rows),
        time_shares=analysis.compute_time_shares(fact_rows),
    )


def _fact_table_summary(fact_rows, fact_table_path, run_count, time_shares, timeline):
    aggregate = defaultdict(lambda: dict(
        action_type=None, break_stage=None, count=0, duration_seconds=0.0,
        authority_wait_seconds=0.0, saved_seconds=0.0, benefited_count=0,
    ))
    for row in fact_rows:
        action_type = row.get('action_type') or 'other_tool'
        break_stage = row.get('break_stage') or 'no_chance'
        key = (action_type, break_stage)
        bucket = aggregate[key]
        bucket['action_type'] = action_type
        bucket['break_stage'] = break_stage
        bucket['count'] += 1
        bucket['duration_seconds'] += float(row.get('duration_seconds') or 0.0)
        bucket['authority_wait_seconds'] += float(row.get('authority_wait_seconds') or 0.0)
        bucket['saved_seconds'] += float(row.get('saved_seconds') or 0.0)
        bucket['benefited_count'] += int(bool(row.get('benefited')))
    summary = []
    for bucket in sorted(aggregate.values(),
                         key=lambda item: (item['action_type'], item['break_stage'])):
        summary.append(dict(
            action_type=bucket['action_type'], break_stage=bucket['break_stage'],
            count=bucket['count'],
            duration_seconds=round(bucket['duration_seconds'], 6),
            authority_wait_seconds=round(bucket['authority_wait_seconds'], 6),
            saved_seconds=round(bucket['saved_seconds'], 6),
            benefited_count=bucket['benefited_count'],
        ))
    unbenefited = sorted(
        [row for row in fact_rows if not row.get('benefited')],
        key=lambda row: (-float(row.get('duration_seconds') or 0.0),
                         str(row.get('run_id') or ''), int(row.get('seq_index') or 0)),
    )[:20]
    return dict(
        fact_version=analysis.FACT_TABLE_VERSION,
        fact_table_path=str(fact_table_path),
        run_count=run_count,
        row_count=len(fact_rows),
        action_type_break_stage_summary=summary,
        top_unbenefited_rows=unbenefited,
        time_shares=time_shares,
        timeline_summary=timeline,
    )


def _full_fact_rows(diagnosis):
    fact_table = (diagnosis or {}).get('fact_table') or {}
    if isinstance(fact_table.get('rows'), list):
        return fact_table['rows']
    path = fact_table.get('fact_table_path')
    if path:
        document = corpus.load(Path(path))
        if isinstance(document, dict):
            return document.get('rows') or []
    return []


def _counterexample_brief(counterexamples):
    if not isinstance(counterexamples, dict):
        return None
    def brief_rows(rows, limit=10):
        result = []
        for row in (rows or [])[:limit]:
            result.append(dict(
                run_id=row.get('run_id'), instance=row.get('instance'),
                action_id=row.get('action_id'), action_type=row.get('action_type'),
                tool_name=row.get('tool_name'), command=row.get('command'),
                duration_seconds=row.get('duration_seconds'),
                saved_seconds=row.get('saved_seconds'),
                benefited=row.get('benefited'), break_stage=row.get('break_stage'),
                reason=row.get('contradiction_reason') or row.get('boundary_reason'),
            ))
        return result
    return dict(
        fact_version=counterexamples.get('fact_version'),
        counts=counterexamples.get('counts') or {},
        contradicting_samples=brief_rows(counterexamples.get('contradicting_samples')),
        boundary_risk_samples=brief_rows(counterexamples.get('boundary_risk_samples')),
        skipped_reason=counterexamples.get('skipped_reason'),
    )


def _selected_rows(state, index, cursor, live):
    folder = board.round_dir(state, cursor)
    ids = set()
    has_round_record = False
    for name in ('actual.json', 'first-pass.json'):
        doc = corpus.load(folder / name)
        if isinstance(doc, dict):
            has_round_record = True
            ids.update(doc.get('run_ids') or [])
    rows_by_id = {r['run_id']: r for r in (index or {}).get('runs', []) if r.get('run_id')}
    if not has_round_record:
        latest = {}
        for run_id in live.keys() | {rid for rid, row in rows_by_id.items() if row.get('live_benchmark')}:
            indexed = rows_by_id.get(run_id) or {}
            local = live.get(run_id) or {}
            instance = indexed.get('instance') or local.get('instance')
            key = (indexed.get('recorded_at_ms') or local.get('recorded_at_ms')
                   or local.get('metrics_mtime_ms') or 0, run_id)
            if instance not in latest or key > latest[instance]:
                latest[instance] = key
        ids.update(run_id for _, run_id in latest.values())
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
    passed = sum(_run_passed(r) for r in rows)
    return dict(n=len(rows), median_seconds=median(walls) if walls else None,
                mean_cost=mean(costs) if costs else None, total_cost=sum(costs) if costs else 0.0,
                pass_rate=passed / len(rows) if rows else None, passed=passed,
                walls=walls)


def _run_passed(row):
    if row.get('status') is not None:
        return row.get('status') == 'succeeded' and row.get('acceptance_exit') == 0
    return bool(row.get('passed'))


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


def diagnose(state, standards, focus='all', goals=None, policy=None, goal=None, priority=None):
    cursor = board.cursor(state)
    index = corpus.load(state / 'corpus.json') or {}
    live = _live_metrics(state)
    rows = _selected_rows(state, index, cursor, live)
    event_cache = {}
    if goals is None:
        cfg = _cfg(standards)
        goals = {'goal': goal or cfg['goals']['goal'],
                 'priority': priority or cfg['goals']['priority']}
    goals_data = goals
    policy = resolve_policy(standards, policy)
    fact_rows = _fact_rows(state, rows)
    time_shares = analysis.compute_time_shares(fact_rows)
    timeline = analysis.timeline_summary(fact_rows)
    folder = board.round_dir(state, cursor)
    fact_table_path = state / 'reviews/fact_table.json'
    full_fact_table = dict(
        fact_version=analysis.FACT_TABLE_VERSION,
        generated_at=datetime.now(timezone.utc).isoformat(),
        run_count=len(rows),
        row_count=len(fact_rows),
        runs=[row.get('run_id') for row in rows if row.get('run_id')],
        rows=fact_rows,
        time_shares=time_shares,
        timeline_summary=timeline,
    )
    corpus.dump(fact_table_path, full_fact_table)
    if folder.is_dir():
        corpus.dump(folder / 'fact_table.json', full_fact_table)
    fact_summary = _fact_table_summary(
        fact_rows, fact_table_path, len(rows), time_shares, timeline)
    report = dict(
        generated_at=datetime.now(timezone.utc).isoformat(),
        round=cursor.get('round'), stage=cursor.get('stage'), focus=focus,
        effective_focus='tool' if _effective_tool(focus, policy) else focus,
        goals=goals_data, policy=policy,
        tool_account=_tool_account(rows, live, event_cache),
        model_account=_model_account(rows, index, standards),
        anomalies=_anomalies(rows, live, event_cache),
        lessons=_relevant_lessons(rows, focus),
        fact_table=fact_summary,
        time_shares=time_shares,
        timeline_summary=timeline,
    )
    corpus.dump(state / 'reviews/diagnosis.json', report)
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
        policy=getattr(args, 'policy', 'coding') or 'coding',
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


def _verify_failure(report, code):
    summary = {key: report.get(key) for key in (
        'exit_code', 'error', 'violations', 'advisories', 'added_errors', 'incomplete',
        'growth', 'samples', 'run_count', 'quick') if report.get(key) is not None}
    summary.setdefault('exit_code', code)
    run_errors = [row.get('errors') for row in report.get('runs', []) if row.get('errors')]
    if run_errors:
        summary['run_errors'] = run_errors[:3]
    return _concise(json.dumps(summary, ensure_ascii=False, sort_keys=True, default=str))


def _recover_verify_stage(state, outer):
    if board.cursor(state)['stage'] == 'verify':
        try:
            board.advance(state, 'fail', outer=outer)
        except ValueError:
            pass


def _static_validate(state, standards, args, cfg, outer, folder, direction, proposal, diagnosis,
                     goals_data, *, live_patch=False, claim=None, counterexamples=None):
    attempt = 0
    boundary = tests = qreport = rreport = formal = None
    while True:
        failure = None
        boundary = _boundary(args.allow_mechanism)
        tests = None
        formal = None
        qreport = rreport = None
        qcode = rcode = None
        if not boundary['allowed']:
            failure = dict(layer='boundary', reason='boundary_violation',
                           detail=f"forbidden mechanism edits: {', '.join(boundary['forbidden'])}",
                           retryable=True)
        else:
            tests = _run_tests(corpus.ROOT, cfg)
            if not tests['passed']:
                failure = dict(layer='layer0', reason='tests_failed', detail=tests['concise'],
                               retryable=True)
            else:
                formal = formal_verify.verify_claim(
                    claim, standards=standards, analysis_cfg=cfg.get('analysis'),
                    policy=getattr(args, 'policy', 'coding'), cwd=corpus.ROOT)
                if not formal.get('passed'):
                    unavailable = formal.get('status') == 'unavailable'
                    detail = _concise(json.dumps({
                        'status': formal.get('status'),
                        'checked_properties': formal.get('checked_properties'),
                        'counterexamples': formal.get('counterexamples'),
                        'unavailable': formal.get('unavailable'),
                    }, ensure_ascii=False, sort_keys=True, default=str))
                    failure = dict(
                        layer='layer0',
                        reason='formal_verification_unavailable' if unavailable else 'formal_verification_failed',
                        detail=detail, retryable=not unavailable, report=formal)
        if failure is None:
            try:
                qcode, qreport = loop_mod.do_verify(
                    state, _verify_namespace(args, quick=True), standards, board.cursor(state),
                    folder, outer, apply_result=False)
            except (OSError, RuntimeError, ValueError, KeyError, TypeError) as exc:
                failure = dict(layer='layer1', reason='quick_verify_error', detail=str(exc),
                               retryable=False)
            else:
                if qcode == 2:
                    failure = dict(layer='layer1', reason='quick_verify_incomplete',
                                   detail=_verify_failure(qreport, qcode), retryable=False,
                                   report=qreport)
                elif qcode != 0:
                    failure = dict(layer='layer1', reason='quick_verify_failed',
                                   detail=_verify_failure(qreport, qcode), retryable=True,
                                   report=qreport)
        if failure is None:
            try:
                rcode, rreport = loop_mod.do_verify(
                    state, _verify_namespace(args, round_=True), standards, board.cursor(state),
                    folder, outer, apply_result=False, require_stage=not live_patch)
            except (OSError, RuntimeError, ValueError, KeyError, TypeError) as exc:
                failure = dict(layer='layer2', reason='verify_error', detail=str(exc),
                               retryable=False)
            else:
                if rcode == 2:
                    failure = dict(layer='layer2', reason='verify_incomplete',
                                   detail=_verify_failure(rreport, rcode), retryable=False,
                                   report=rreport)
                elif rcode != 0:
                    failure = dict(layer='layer2', reason='verify_failed',
                                   detail=_verify_failure(rreport, rcode), retryable=True,
                                   report=rreport)
        if failure is None:
            if not live_patch:
                board.advance(state, 'pass', outer=outer,
                              verify_seconds=rreport.get('duration_seconds'))
            return dict(ok=True, attempts=attempt, boundary=boundary, tests=tests,
                        formal=formal, quick_code=qcode, verify_code=rcode,
                        quick_report=qreport, verify_report=rreport)
        if not failure['retryable'] or attempt >= cfg['max_fix_attempts']:
            if not live_patch:
                if failure['layer'] == 'layer2' and rreport is not None:
                    action = 'incomplete' if failure['reason'] == 'verify_incomplete' else 'fail'
                    board.advance(state, action, outer=outer,
                                  verify_seconds=rreport.get('duration_seconds'))
                elif failure['reason'] == 'quick_verify_incomplete':
                    board.advance(state, 'incomplete', outer=outer)
                else:
                    _recover_verify_stage(state, outer)
            return dict(ok=False, failure=failure, attempts=attempt, boundary=boundary, tests=tests,
                        formal=formal, quick_code=qcode, verify_code=rcode,
                        quick_report=qreport, verify_report=rreport)
        attempt += 1
        retry_prompt = _implementer_prompt(
            direction, proposal, diagnosis, args, retry=attempt,
            failure=f"{failure['layer']} {failure['reason']}:\n{failure['detail']}",
            goals_data=goals_data, policy=getattr(args, 'policy', 'coding'),
            counterexamples=counterexamples)
        try:
            _invoke_agent('implementer', retry_prompt, cfg, corpus.ROOT)
        except (OSError, RuntimeError, ValueError) as exc:
            if not live_patch:
                _recover_verify_stage(state, outer)
            return dict(ok=False, failure=dict(layer='implementer', reason='implementer_failed',
                                               detail=str(exc), retryable=False),
                        attempts=attempt, boundary=boundary, tests=tests, formal=formal,
                        quick_code=qcode, verify_code=rcode, quick_report=qreport,
                        verify_report=rreport)


# ---------------------------------------------------------------------------
# Live execution, analysis, pipeline and circuit breaker
# ---------------------------------------------------------------------------

def run_live_instance(args, state, instance, host=None):
    if not args.remote:
        raise ValueError('live stage requires --remote or --dry-run')
    host = host or remote_runner.Host(args.remote)
    from argparse import Namespace
    live_args = Namespace(
        remote=args.remote, instances=[instance], parallel=1,
        policy=getattr(args, 'policy', 'coding') or 'coding', policy_dir=None,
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
        base_passed += sum(_run_passed(r) for r in refs)
    return speedups, (base_passed / base_total if base_total else None)


def _expected_gain(runs, focus, state=None, standards=None, policy='coding'):
    tool_mode = _effective_tool(focus, policy)
    tool_gain = any(((run.get('timing') or {}).get('saved_tool_seconds') or 0) > 0
                    or (run.get('tool_mask') or 0) > 0 for run in runs)
    if tool_mode:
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


def _live_features(run, args):
    timing = run.get('timing') or {}
    tool_secs = float(timing.get('authority_tool_seconds') or 0.0)
    model_secs = float(timing.get('authority_model_seconds') or 0.0)
    total = tool_secs + model_secs
    events = _events_path(run)
    unmasked = _unmasked_tools(events)
    error_text = str(run.get('error') or '')
    status = str(run.get('status') or '')
    logs = _live_log_text(run).lower()
    haystack = (error_text + '\n' + logs).lower()
    wall = run.get('wall_seconds')
    timeout = (bool(re.search(r'timeout|timed out', error_text, re.I))
               or 'timeout' in status.lower() or 'timed_out' in status.lower()
               or (isinstance(wall, (int, float)) and wall >= args.timeout))
    env_errors = [pattern for pattern in ENV_ERROR_PATTERNS if pattern in haystack]
    has_issue = (not bool(run.get('passed')) or bool(error_text) or timeout or bool(env_errors)
                 or (status and status != 'succeeded'))
    return dict(
        run_id=run.get('run_id'), instance=run.get('instance'), passed=bool(run.get('passed')),
        status=status, wall_seconds=wall, cost=run.get('cost'), timeout=timeout,
        env_errors=env_errors, error=error_text or None,
        tool_mask=run.get('tool_mask'), saved_tool_seconds=timing.get('saved_tool_seconds'),
        authority_tool_seconds=timing.get('authority_tool_seconds'),
        saved_model_seconds=timing.get('saved_model_seconds'),
        authority_model_seconds=timing.get('authority_model_seconds'),
        tool_time_ratio=(tool_secs / total if total > 0 else None),
        model_time_ratio=(model_secs / total if total > 0 else None),
        unmasked_tools=unmasked, has_issue=has_issue,
    )


def _make_analysis_record(features, action, reason, source, issue=None, patch_instruction=None):
    return dict(
        timestamp=datetime.now(timezone.utc).isoformat(),
        run_id=features.get('run_id'), instance=features.get('instance'),
        features=features, action=action, reason=reason, source=source,
        issue=issue, patch_instruction=patch_instruction,
    )


def _append_live_analysis(folder, records, record):
    records.append(record)
    corpus.dump(folder / 'live_analysis.json', records)


def _deterministic_action(features):
    if not features.get('passed'):
        return 'early_stop', 'workload did not pass and no analyzer override was requested'
    return 'continue', 'no issue detected'


def _analyze_live_run(standards, args, cfg, goals_data, policy, plan, diagnosis, features,
                      history, folder):
    mode = cfg['live_analysis']['mode']
    if mode == 'off':
        action, reason = _deterministic_action(features)
        return _make_analysis_record(features, action, reason, 'deterministic')
    if mode == 'deterministic':
        action, reason = _deterministic_action(features)
        return _make_analysis_record(features, action, reason, 'deterministic')
    if mode == 'on_issue' and not features.get('has_issue'):
        return _make_analysis_record(features, 'continue', 'no issue detected', 'deterministic')
    if not _agent_command(cfg, 'analyzer'):
        action, reason = _deterministic_action(features)
        return _make_analysis_record(features, action, reason, 'deterministic')
    prompt = _analyzer_prompt(standards, args, goals_data, policy, features, plan, diagnosis, history)
    try:
        output = _invoke_agent('analyzer', prompt, cfg, corpus.ROOT)
    except (OSError, RuntimeError, ValueError) as exc:
        action, reason = _deterministic_action(features)
        return _make_analysis_record(features, action, f'analyzer failed: {exc}', 'analyzer_failed')
    action = str(output.get('action') or output.get('decision') or 'continue').lower()
    if action in ('stop', 'need_human'):
        action = 'early_stop'
    if action not in ('continue', 'patch', 'early_stop'):
        action = 'continue'
    return _make_analysis_record(
        features, action, output.get('reason') or '', 'agent',
        issue=output.get('issue'),
        patch_instruction=(output.get('patch_instruction') or output.get('instruction')
                           or output.get('design')),
    )


# ---------------------------------------------------------------------------
# Step 4: ingest, boards and gain upper bound deviation
# ---------------------------------------------------------------------------

def _round_rows(state, results):
    index = corpus.load(state / 'corpus.json') or {}
    rows_by_id = {r.get('run_id'): r for r in index.get('runs', []) if r.get('run_id')}
    rows = []
    for run in results:
        run_id = run.get('run_id')
        row = dict(rows_by_id.get(run_id) or {})
        for key in ('run_id', 'instance', 'wall_seconds', 'cost', 'status', 'acceptance_exit',
                    'timing', 'model', 'environment', 'driver', 'thinking', 'candidate_starts',
                    'tool_mask', 'passed'):
            if row.get(key) is None and run.get(key) is not None:
                row[key] = run[key]
        if run_id and row.get('run_id') is None:
            row['run_id'] = run_id
        rows.append(row)
    return rows


def _measured_round(state, standards, rows):
    saved_tool = authority_tool = saved_model = authority_model = 0.0
    for row in rows:
        timing = row.get('timing') or {}
        saved_tool += float(timing.get('saved_tool_seconds') or 0.0)
        authority_tool += float(timing.get('authority_tool_seconds') or 0.0)
        saved_model += float(timing.get('saved_model_seconds') or 0.0)
        authority_model += float(timing.get('authority_model_seconds') or 0.0)
    tool_denom = saved_tool + authority_tool
    walls = [row['wall_seconds'] for row in rows
             if isinstance(row.get('wall_seconds'), (int, float)) and row['wall_seconds'] > 0]
    costs = [row['cost'] for row in rows if isinstance(row.get('cost'), (int, float))]
    passed = sum(_run_passed(row) for row in rows)
    speedups, baseline_pass = _baseline_context(state, standards, rows)
    return dict(
        runs=len(rows), tool_mask=(saved_tool / tool_denom if tool_denom > 0 else None),
        saved_tool_seconds=round(saved_tool, 3), authority_tool_seconds=round(authority_tool, 3),
        saved_model_seconds=round(saved_model, 3), authority_model_seconds=round(authority_model, 3),
        median_wall_seconds=median(walls) if walls else None,
        mean_wall_seconds=mean(walls) if walls else None,
        pass_rate=passed / len(rows) if rows else None,
        mean_cost=mean(costs) if costs else None,
        total_cost=sum(costs) if costs else None,
        baseline_speedup=median(speedups) if speedups else None,
        baseline_pass_rate=baseline_pass,
    )


def _deviation_analysis(state, standards, folder, plan, goals_data, policy, results, decision):
    rows = _round_rows(state, results)
    measured = _measured_round(state, standards, rows)
    bound = plan.get('gain_upper_bound') or {}
    metric = bound.get('metric') or ('tool_mask' if _effective_tool(
        plan.get('effective_focus') or 'all', policy) else 'speedup')
    aliases = {
        'tool_mask': 'tool_mask', 'tool_masking_rate': 'tool_mask', 'tool_mask_rate': 'tool_mask',
        'saved_tool_seconds': 'saved_tool_seconds', 'tool_saved_seconds': 'saved_tool_seconds',
        'saved_model_seconds': 'saved_model_seconds', 'model_saved_seconds': 'saved_model_seconds',
        'wall_seconds': 'median_wall_seconds', 'median_wall_seconds': 'median_wall_seconds',
        'end_to_end_wall_seconds': 'median_wall_seconds', 'mean_wall_seconds': 'mean_wall_seconds',
        'speedup': 'baseline_speedup', 'baseline_speedup': 'baseline_speedup',
        'end_to_end_speedup': 'baseline_speedup', 'pass_rate': 'pass_rate',
        'mean_cost': 'mean_cost', 'cost': 'mean_cost', 'total_cost': 'total_cost',
    }
    key = aliases.get(str(metric), str(metric))
    actual = measured.get(key)
    expected = bound.get('value')
    if isinstance(expected, str):
        try:
            expected = float(expected)
        except ValueError:
            pass
    expected_num = expected if isinstance(expected, (int, float)) else None
    actual_num = actual if isinstance(actual, (int, float)) else None
    lower_is_better = key in ('median_wall_seconds', 'mean_wall_seconds', 'mean_cost', 'total_cost')
    gap = ratio = met = None
    if expected_num is not None and actual_num is not None:
        gap = (actual_num - expected_num) if lower_is_better else (expected_num - actual_num)
        ratio = gap / expected_num if expected_num else None
        met = (actual_num <= expected_num) if lower_is_better else (actual_num >= expected_num)
    items = []
    for label, measured_key in (
        ('tool_mask', 'tool_mask'), ('saved_tool_seconds', 'saved_tool_seconds'),
        ('median_wall_seconds', 'median_wall_seconds'), ('pass_rate', 'pass_rate'),
        ('mean_cost', 'mean_cost'), ('baseline_speedup', 'baseline_speedup'),
    ):
        item = dict(metric=label, actual=measured.get(measured_key),
                    expected=expected_num if key == measured_key else None)
        if key == measured_key and gap is not None:
            item.update(gap=gap, gap_ratio=ratio, met=met)
        items.append(item)
    if expected_num is not None and actual_num is not None:
        summary = (f"gain_upper_bound {metric}={expected_num} vs measured {actual_num}: "
                   f"gap={gap}, met={met}; tool_mask={measured['tool_mask']}, "
                   f"wall={measured['median_wall_seconds']}, pass_rate={measured['pass_rate']}, "
                   f"cost={measured['mean_cost']}")
    else:
        summary = (f"gain_upper_bound {metric}={expected_num} not comparable; "
                   f"tool_mask={measured['tool_mask']}, wall={measured['median_wall_seconds']}, "
                   f"pass_rate={measured['pass_rate']}, cost={measured['mean_cost']}")
    deviation = dict(
        generated_at=datetime.now(timezone.utc).isoformat(),
        round=plan.get('round'), decision=decision, goals=goals_data, policy=policy,
        gain_upper_bound=bound, measured=measured,
        comparison=dict(metric=metric, measured_key=key, expected=expected_num, actual=actual_num,
                        gap=gap, gap_ratio=ratio, met=met,
                        direction='lower_is_better' if lower_is_better else 'higher_is_better',
                        basis=bound.get('basis')),
        items=items, summary=summary,
        fact_version=analysis.FACT_TABLE_VERSION,
    )
    round_fact_rows = _fact_rows(state, results)
    current_ids = {row.get('run_id') for row in results if row.get('run_id')}
    index = corpus.load(state / 'corpus.json') or {}
    history_rows = [row for row in index.get('runs', [])
                    if row.get('run_id') not in current_ids]
    history_fact_rows = _fact_rows(state, history_rows)
    deviation.update(analysis.compute_bidirectional_deviation(
        plan, deviation, round_fact_rows, history_fact_rows,
        analysis_cfg=_cfg(standards).get('analysis')))
    deviation['round_fact_row_count'] = len(round_fact_rows)
    deviation['history_fact_row_count'] = len(history_fact_rows)
    return deviation


def _finish_round(state, standards, args, outer, folder, *, decision, reason, expected_gain,
                  run_ids, results, plan, goals_data, policy):
    from argparse import Namespace
    loop_mod.do_record_stop(state, Namespace(
        decision=decision, reason=reason, run_id=run_ids, finish=True,
        expected_gain='yes' if expected_gain else 'no'),
        board.cursor(state), folder, outer)
    ingested = loop_mod.do_ingest(state, Namespace(
        remote=args.remote, bench_runs=corpus.BENCH, experiments=corpus.EXPERIMENT,
        history_runs=corpus.HISTORY), standards, board.cursor(state), folder, outer)
    deviation = _deviation_analysis(state, standards, folder, plan, goals_data, policy,
                                    results, decision)
    corpus.dump(folder / 'deviation.json', deviation)
    corpus.dump(state / 'reviews/deviation.json', deviation)
    return ingested, deviation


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
    goals_data = goals(standards, getattr(args, 'goal', None), getattr(args, 'priority', None))
    policy = resolve_policy(standards, getattr(args, 'policy', None))
    args.policy = policy
    effective_tool = _effective_tool(args.focus, policy)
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

        diagnosis = diagnose(state, standards, focus=args.focus, goals=goals_data, policy=policy)
        previous_deviation, previous_live_analysis = _previous_round_inputs(state, c)
        debt = board.patch_debt(standards)
        try:
            plan = _invoke_agent('planner', _planner_prompt(
                state, standards, diagnosis, args, c, goals_data, previous_deviation,
                previous_live_analysis, debt, policy, effective_tool), cfg, corpus.ROOT)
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
                          matrix=standards['matrix'], debt=debt)
        except ValueError as exc:
            return _handoff(state, 'stopped', 'init_failed', rounds, str(exc))
        c = board.cursor(state)
        folder = board.round_dir(state, c)
        fact_table_path = ((diagnosis or {}).get('fact_table') or {}).get('fact_table_path')
        if fact_table_path and Path(fact_table_path).is_file():
            full_fact_table = corpus.load(Path(fact_table_path))
            if isinstance(full_fact_table, dict):
                corpus.dump(folder / 'fact_table.json', full_fact_table)
        proposal = board.proposal(folder)
        plan = _normalize_plan(plan, direction, proposal, standards, goals_data, policy,
                               args.focus, previous_deviation)
        plan.update(round=c['round'], focus=args.focus,
                    effective_focus='tool' if effective_tool else args.focus)
        proposal['objective'] = plan['objective']
        proposal['kind'] = plan['kind']
        proposal['predictions'] = plan['predictions']
        for key in ('last_round_gap_analysis', 'findings', 'design', 'gain_upper_bound'):
            proposal[key] = plan[key]
        proposal['goal'] = goals_data['goal']
        proposal['priority'] = goals_data['priority']
        proposal['policy'] = policy
        proposal['track'] = plan.get('track')
        if plan.get('claim') is not None:
            proposal['claim'] = plan['claim']
        (folder / 'proposal.yaml').write_text(yaml.safe_dump(proposal, sort_keys=False))
        corpus.dump(folder / 'plan.json', plan)
        corpus.dump(folder / 'diagnosis.json', diagnosis)

        track = plan.get('track') or 'local_fact_table'
        if track == 'holistic_exploration':
            pilots = plan.get('pilot_instances')
            missing = []
            if not plan.get('timeline_basis'):
                missing.append('timeline_basis')
            if not plan.get('fact_table_gap'):
                missing.append('fact_table_gap')
            if (not isinstance(pilots, list) or not 1 <= len(pilots) <= 2
                    or any(not isinstance(item, str) or not item.strip() for item in pilots)):
                missing.append('pilot_instances')
            if missing:
                _recover_verify_stage(state, outer)
                return _handoff(
                    state, 'stopped', 'holistic_exploration_incomplete', rounds,
                    'holistic_exploration requires timeline_basis, 1-2 pilot_instances and '
                    f'fact_table_gap; missing: {", ".join(missing)}',
                    folder=folder, diagnosis=diagnosis, plan=plan)

        fact_rows = _full_fact_rows(diagnosis)
        analysis_cfg = cfg.get('analysis') or {}
        counterexamples = None
        if track == 'holistic_exploration':
            claim_evaluation = dict(
                fact_version=analysis.FACT_TABLE_VERSION,
                claim=plan.get('claim'),
                total_rows=len(fact_rows),
                matched_count=0,
                rejected=False,
                rejection_reason=None,
                rejection_details=[],
                skipped=True,
                skip_reason='holistic_exploration_track',
            )
            counterexamples = dict(
                fact_version=analysis.FACT_TABLE_VERSION,
                claim=plan.get('claim'),
                contradicting_samples=[],
                boundary_risk_samples=[],
                counts=dict(contradicting=0, boundary_risk=0),
                skipped_reason='holistic_exploration_track',
            )
            corpus.dump(folder / 'claim_evaluation.json', claim_evaluation)
            corpus.dump(folder / 'counterexamples.json', counterexamples)
        else:
            claim_evaluation = analysis.evaluate_claim(
                plan.get('claim'), fact_rows, analysis_cfg=analysis_cfg,
                output_path=folder / 'single_step_eval.json')
            corpus.dump(folder / 'claim_evaluation.json', claim_evaluation)
            if claim_evaluation.get('rejected'):
                _recover_verify_stage(state, outer)
                return _handoff(
                    state, 'stopped',
                    claim_evaluation.get('rejection_reason') or 'claim_rejected_low_gain',
                    rounds,
                    'claim rejected before coding: '
                    f"{', '.join(claim_evaluation.get('rejection_details') or [])}; "
                    f"matched={claim_evaluation.get('matched_count')}, "
                    f"realistic_saved_seconds={claim_evaluation.get('realistic_saved_seconds')}, "
                    f"global_gain_ratio={claim_evaluation.get('potential_gain_ratio')}",
                    folder=folder, diagnosis=diagnosis, plan=plan,
                    claim_evaluation=claim_evaluation)
            counterexamples = analysis.select_counterexamples(plan.get('claim'), fact_rows)
            corpus.dump(folder / 'counterexamples.json', counterexamples)

        counterexample_brief = _counterexample_brief(counterexamples)
        formal = formal_verify.verify_claim(
            plan.get('claim'), rows=fact_rows, standards=standards,
            analysis_cfg=analysis_cfg, policy=policy, cwd=corpus.ROOT)
        corpus.dump(folder / 'formal_claim_verification.json', formal)
        if not formal.get('passed'):
            _recover_verify_stage(state, outer)
            reason = ('formal_verification_unavailable'
                      if formal.get('status') == 'unavailable'
                      else 'formal_verification_failed')
            detail = _concise(json.dumps({
                'status': formal.get('status'),
                'counterexamples': formal.get('counterexamples'),
                'unavailable': formal.get('unavailable'),
            }, ensure_ascii=False, sort_keys=True, default=str))
            return _handoff(state, 'stopped', reason, rounds, detail,
                            folder=folder, diagnosis=diagnosis, plan=plan,
                            formal_verification=formal,
                            claim_evaluation=claim_evaluation,
                            counterexamples=counterexample_brief)

        prompt = _implementer_prompt(direction, proposal, diagnosis, args, goals_data=goals_data,
                                     policy=policy, counterexamples=counterexamples)
        try:
            _invoke_agent('implementer', prompt, cfg, corpus.ROOT)
        except (OSError, RuntimeError, ValueError) as exc:
            _recover_verify_stage(state, outer)
            return _handoff(state, 'stopped', 'implementer_failed', rounds, str(exc),
                            folder=folder, diagnosis=diagnosis, plan=plan,
                            counterexamples=counterexample_brief)

        static = _static_validate(state, standards, args, cfg, outer, folder, direction,
                                  proposal, diagnosis, goals_data, claim=plan.get('claim'),
                                  counterexamples=counterexamples)
        if not static['ok']:
            failure = static['failure']
            detail = failure.get('detail') or ''
            return _handoff(state, 'stopped', failure['reason'], rounds,
                            detail, folder=folder, diagnosis=diagnosis, plan=plan,
                            boundary=static.get('boundary'), tests=static.get('tests'),
                            quick_report=static.get('quick_report'),
                            verify_report=static.get('verify_report'),
                            counterexamples=counterexample_brief)

        c = board.cursor(state)
        if args.dry_run:
            return _handoff(state, 'stopped', 'dry_run', rounds,
                            f"round {c['round']} passed offline checks; live execution skipped",
                            folder=folder, diagnosis=diagnosis, plan=plan,
                            counterexamples=counterexample_brief,
                            round_result=_round_summary(c, dry_run=True,
                                                        tests=static['tests']['passed'],
                                                        attempts=static['attempts']))
        guard = _budget_stop(c, round_spent, spent, args.max_spend)
        if guard:
            return _handoff(state, 'stopped', guard, rounds,
                            f"refusing to start live runs: {guard}", folder=folder,
                            diagnosis=diagnosis, plan=plan, cursor=c)

        tracker = dict(completed=0, passed=0, timeouts=0, consecutive_unmasked=0, unmasked_cost=0.0)
        results, run_ids, analysis_records = [], [], []
        host = remote_runner.Host(args.remote) if args.remote else None
        stop_reason = None
        stop_run = None
        patch_count = 0
        matrix = standards['matrix']
        if plan.get('track') == 'holistic_exploration' and plan.get('pilot_instances'):
            matrix = list(plan['pilot_instances'])[:2]
        next_index = 0
        pending = None
        current = None
        breaker_focus = 'tool' if effective_tool else args.focus

        def account_run(run):
            nonlocal spent, round_spent
            results.append(run)
            if run.get('run_id'):
                run_ids.append(run['run_id'])
            cost = float(run.get('cost') or 0.0)
            spent += cost
            round_spent += cost

        def reclaim(pending_work, reason):
            try:
                info = pending_work['future'].result()
            except Exception as exc:
                info = dict(exit_code=2, runs=[dict(
                    instance=pending_work['instance'], exit_code=2,
                    error=str(exc), status='failed')])
            run = _live_run(info, pending_work['instance'])
            account_run(run)
            features = _live_features(run, args)
            hard = _breaker_trip(tracker, run, breaker_focus, cfg['circuit_breaker'],
                                 timeout_limit=args.timeout)
            action = 'early_stop' if hard or reason == 'reclaimed_after_early_stop' else 'continue'
            record = _make_analysis_record(
                features, action,
                f'circuit_breaker:{hard}' if hard else reason, 'pipeline_reclaim')
            _append_live_analysis(folder, analysis_records, record)
            return run, hard

        pool = ThreadPoolExecutor(max_workers=1)
        try:
            def submit(instance):
                return dict(future=pool.submit(run_live_instance, args, state, instance, host=host),
                            instance=instance)

            guard = _budget_stop(board.cursor(state), round_spent, spent, args.max_spend)
            if guard:
                return _handoff(state, 'stopped', guard, rounds,
                                f"refusing to start live runs: {guard}", folder=folder,
                                diagnosis=diagnosis, plan=plan, cursor=board.cursor(state))
            current = submit(matrix[next_index])
            next_index += 1
            while current is not None:
                instance = current['instance']
                try:
                    info = current['future'].result()
                except Exception as exc:
                    info = dict(exit_code=2, runs=[dict(
                        instance=instance, exit_code=2, error=str(exc), status='failed')])
                run = _live_run(info, instance)
                account_run(run)
                features = _live_features(run, args)
                hard = _breaker_trip(tracker, run, breaker_focus, cfg['circuit_breaker'],
                                     timeout_limit=args.timeout)
                if hard:
                    record = _make_analysis_record(features, 'early_stop',
                                                   f'circuit_breaker:{hard}', 'hard_breaker')
                    _append_live_analysis(folder, analysis_records, record)
                    stop_reason, stop_run = f'circuit_breaker:{hard}', run
                    break
                guard = None
                if next_index < len(matrix):
                    guard = _budget_stop(board.cursor(state), round_spent, spent, args.max_spend)
                if guard:
                    record = _make_analysis_record(features, 'early_stop', guard, 'hard_breaker')
                    _append_live_analysis(folder, analysis_records, record)
                    stop_reason, stop_run = guard, run
                    break
                if cfg.get('pipeline_live', True) and next_index < len(matrix):
                    pending = submit(matrix[next_index])
                    next_index += 1
                record = _analyze_live_run(standards, args, cfg, goals_data, policy, plan,
                                           diagnosis, features, analysis_records, folder)
                _append_live_analysis(folder, analysis_records, record)
                action = record['action']
                if action == 'early_stop':
                    stop_reason = f"analyzer_early_stop:{record.get('reason') or 'requested'}"
                    stop_run = run
                    if pending is not None:
                        reclaim(pending, 'reclaimed_after_early_stop')
                        pending = None
                    break
                if action == 'patch':
                    if pending is not None:
                        reclaimed_run, hard = reclaim(pending, 'reclaimed_for_patch')
                        pending = None
                        if hard:
                            stop_reason, stop_run = f'circuit_breaker:{hard}', reclaimed_run
                            break
                    if patch_count >= cfg['live_analysis']['max_live_patches']:
                        stop_reason, stop_run = 'live_patch_limit', run
                        break
                    patch_count += 1
                    patch_prompt = _implementer_prompt(
                        direction, proposal, diagnosis, args, retry=patch_count,
                        failure='Live analysis requested a patch:\n' + json.dumps(record, ensure_ascii=False),
                        goals_data=goals_data, policy=policy,
                        counterexamples=counterexamples)
                    try:
                        _invoke_agent('implementer', patch_prompt, cfg, corpus.ROOT)
                    except (OSError, RuntimeError, ValueError) as exc:
                        stop_reason, stop_run = f'live_patch_implementer_failed:{exc}', run
                        break
                    validated = _static_validate(
                        state, standards, args, cfg, outer, folder, direction, proposal,
                        diagnosis, goals_data, live_patch=True, claim=plan.get('claim'),
                        counterexamples=counterexamples)
                    if not validated['ok']:
                        stop_reason = (f"live_patch_validation_failed:"
                                       f"{validated['failure']['reason']}")
                        stop_run = run
                        break
                    if next_index < len(matrix):
                        guard = _budget_stop(board.cursor(state), round_spent, spent, args.max_spend)
                        if guard:
                            stop_reason, stop_run = guard, run
                            break
                        current = submit(matrix[next_index])
                        next_index += 1
                    else:
                        current = None
                    continue
                if pending is not None:
                    current, pending = pending, None
                elif next_index < len(matrix):
                    guard = _budget_stop(board.cursor(state), round_spent, spent, args.max_spend)
                    if guard:
                        stop_reason, stop_run = guard, run
                        break
                    current = submit(matrix[next_index])
                    next_index += 1
                else:
                    current = None
        finally:
            if pending is not None:
                try:
                    pending['future'].result()
                except Exception:
                    pass
            pool.shutdown(wait=True)

        if stop_reason is not None:
            deviation = None
            ingested = None
            if run_ids:
                ingested, deviation = _finish_round(
                    state, standards, args, outer, folder, decision='early_stop',
                    reason=stop_reason, expected_gain=False, run_ids=run_ids, results=results,
                    plan=plan, goals_data=goals_data, policy=policy)
            detail = (f"early stop after {len(results)} live run(s): {stop_reason}"
                      + (f" ({stop_run.get('run_id')})" if stop_run and stop_run.get('run_id') else ''))
            return _handoff(state, 'stopped', stop_reason, rounds, detail, folder=folder,
                            diagnosis=diagnosis, plan=plan, live_runs=results,
                            live_analysis=analysis_records, deviation=deviation,
                            trip_run=stop_run, cursor=board.cursor(state))

        if not run_ids:
            return _handoff(state, 'stopped', 'no_live_runs', rounds,
                            'live stage produced no run IDs to record', folder=folder,
                            diagnosis=diagnosis, plan=plan, live_runs=results,
                            live_analysis=analysis_records)

        gain = _expected_gain(results, args.focus, state=state, standards=standards, policy=policy)
        ingested, deviation = _finish_round(
            state, standards, args, outer, folder, decision='continue',
            reason=f'orchestrated {args.focus} round', expected_gain=gain,
            run_ids=run_ids, results=results, plan=plan, goals_data=goals_data, policy=policy)
        c = board.cursor(state)
        rounds.append(_round_summary(
            c, direction=direction, focus=args.focus, policy=policy, goals=goals_data,
            attempts=static['attempts'], live_patches=patch_count,
            tests_passed=static['tests']['passed'], framework_suite_ran=True,
            required_suites=static['boundary']['required_suites'],
            quick_exit=static['quick_code'], verify_exit=static['verify_code'],
            live_run_ids=run_ids, expected_gain=gain,
            gain_upper_bound=plan['gain_upper_bound'], deviation=deviation,
            reviews=ingested.get('reviews'),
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
