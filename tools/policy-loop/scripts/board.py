"""State transitions, patch debt, and the five review boards."""
from collections import defaultdict
from datetime import datetime, timezone
import math
from statistics import mean, median
import subprocess

import yaml
from corpus import HERE, POOLS, dump, load
from verify import growth


KINDS = ('general_logic', 'task_patch', 'model_patch')


def ledger(config, limits, for_pr=False):
    patches = config['patches']
    by_module = defaultdict(set)
    open_patches = []
    for p in patches:
        if p['kind'] not in KINDS or p['status'] not in ('open', 'consolidated'):
            raise ValueError(f"invalid patch ledger entry: {p['id']}")
        if p['status'] == 'open' and p['kind'] != 'general_logic':
            open_patches.append(p['id'])
            by_module[p['module']].add(int(p['round']))
    streaks = {}
    for module, rounds in sorted(by_module.items()):
        ends = {}
        for n in sorted(rounds):
            ends[n] = ends.get(n-1, 0)+1
        streaks[module] = max(ends.values())
    triggers = []
    if len(open_patches) >= limits['max_open_patches']:
        triggers.append(f"{len(open_patches)} open temporary patches (trigger: {limits['max_open_patches']})")
    for module,n in streaks.items():
        if n >= limits['max_consecutive_same_module']:
            triggers.append(f'{module}: {n} consecutive rounds with open patches')
    if for_pr and limits['require_clean_for_pr'] and open_patches:
        triggers.append('open temporary patches must be consolidated before a PR')
    return dict(verdict='CONSOLIDATION_REQUIRED' if triggers else 'PASS', triggers=triggers,
                open_patches=open_patches, consecutive_rounds=streaks)


def patch_debt(standards, for_pr=False):
    cfg = yaml.safe_load((HERE/'knowledge/patch_ledger.yaml').read_text())
    return ledger(cfg, standards['patch_debt'], for_pr)


def cursor(state):
    c = load(state/'cursor.json', dict(stage='propose', round=0, cycle_round=0, cycle=1,
        consecutive_offline_failures=0, consecutive_live_without_gain=0, consecutive_incomplete=0,
        direction=None, budget_remaining=None))
    c.setdefault('aborted_spend', 0)
    return c


def record_aborted_spend(state, run_id, cost):
    if not math.isfinite(cost) or cost < 0:
        raise ValueError('aborted spend must be a finite nonnegative amount')
    c = cursor(state)
    entries = c.setdefault('aborted_runs', {})
    if run_id in entries:
        if entries[run_id] != cost:
            raise ValueError('aborted spend for this run was already recorded with a different cost')
        return c
    for pattern in ('*/actual.json', '*/first-pass.json'):
        if any(run_id in load(path)['run_ids'] for path in (state/'rounds').glob(pattern)):
            raise ValueError('aborted run is already linked to a round')
    entries[run_id] = cost
    c['aborted_spend'] += cost
    if c['budget_remaining'] is not None:
        c['budget_remaining'] -= cost
    dump(state/'cursor.json', c)
    return c


def round_dir(state, c):
    return state/'rounds'/f"{c['round']:04d}"


def proposal(folder):
    return yaml.safe_load((folder/'proposal.yaml').read_text())


def advance(state, action, **data):
    c = cursor(state)
    transitions = {('propose', 'init'): 'verify', ('verify', 'pass'): 'run',
        ('verify', 'fail'): 'propose', ('verify', 'incomplete'): 'outer_review',
        ('run', 'finish'): 'ingest', ('ingest', 'ingested'): 'outer_review', ('outer_review', 'resume'): 'propose'}
    stage = transitions.get((c['stage'], action))
    if stage is None:
        raise ValueError(f"cannot {action} during {c['stage']}")
    started = c.get('stage_started_at')
    now = datetime.now(timezone.utc)
    elapsed = max(0, (now-datetime.fromisoformat(started)).total_seconds()) if started else None
    previous = c['stage']
    low, high = data['outer']['cycle_rounds']
    if action == 'init' and c['cycle_round'] >= high:
        raise ValueError('cycle limit reached; resume with --new-cycle')
    if action == 'init':
        debt = data['debt']
        guidance = dict(mode='consolidation_required' if debt['verdict'] == 'CONSOLIDATION_REQUIRED' else 'normal',
                        triggers=debt['triggers'])
        c.update(round=c['round']+1, cycle_round=c['cycle_round']+1)
        path = round_dir(state, c)/'proposal.yaml'
        path.parent.mkdir(parents=True, exist_ok=True)
        with path.open('x') as f:
            yaml.safe_dump(dict(direction=data['direction'], objective=None, kind=None, agent=data.get('agent'),
                **guidance, predictions=dict(per_workload={instance: dict(wall_seconds_at_most=None, speedup_at_least=None)
                    for instance in data['matrix']})), f, sort_keys=False)
    if action in ('pass','fail','incomplete'):
        direction = proposal(round_dir(state,c))['direction']
        if direction != c['direction']:
            c['consecutive_offline_failures'] = 0
        c['direction'] = direction
        c['consecutive_offline_failures'] = c['consecutive_offline_failures']+1 if action == 'fail' else 0
        c['consecutive_incomplete'] = c['consecutive_incomplete']+1 if action == 'incomplete' else 0
        if action == 'fail' and (c['consecutive_offline_failures'] >= data['outer']['same_direction_offline_failures']
                                 or c['cycle_round'] >= high):
            stage = 'outer_review'
    if action == 'finish':
        c['consecutive_live_without_gain'] = (0 if data['expected_gain'] else c['consecutive_live_without_gain']+1)
    if action == 'ingested' and data.get('cost') is not None and c['budget_remaining'] is not None:
        c['budget_remaining'] -= data['cost']
    if action == 'resume':
        if data.get('new_cycle'):
            if c['cycle_round'] < low:
                raise ValueError(f'need at least {low} rounds to start a new cycle')
            c.update(cycle=c['cycle']+1, cycle_round=0)
        elif c['cycle_round'] >= high:
            raise ValueError('cycle limit reached; resume with --new-cycle')
    timing_keys = dict(propose='propose_seconds', verify='verify_seconds', run='live_seconds', ingest='ingest_seconds')
    if previous in timing_keys:
        path = round_dir(state, c)/'timings.json'
        timings = load(path, dict.fromkeys(timing_keys.values()))
        key = timing_keys[previous]
        if previous == 'verify' and (seconds := data.get('verify_seconds')) is not None:
            # The template is opened before coding begins; only the formal replay belongs to verify.
            if elapsed is not None:
                timings['propose_seconds'] = (timings['propose_seconds'] or 0)+max(0, elapsed-seconds)
            elapsed = seconds
        if elapsed is not None:
            timings[key] = (timings[key] or 0)+elapsed
        dump(path, timings)
    c.update(stage=stage, stage_started_at=now.isoformat())
    dump(state/'cursor.json', c)
    return dict(c, **guidance) if action == 'init' else c


def deviation(predictions, actual):
    table = []
    for metric, bounds in predictions.items():
        value = (actual or {}).get(metric)
        for bound, target in (bounds or {}).items():
            if bound not in ('at_least', 'at_most'):
                raise ValueError(f'unsupported prediction bound: {bound}')
            delta = value-target if value is not None and target is not None else None
            missed = None if delta is None else (delta < 0 if bound == 'at_least' else delta > 0)
            table.append(dict(metric=metric, bound=bound, target=target, actual=value, delta=delta, missed=missed))
    return table


def cohort_key(row):
    return tuple(row.get(k) for k in ('model', 'environment', 'driver', 'thinking'))


def workload_measurements(actual, run_ids, rows, baseline):
    refs, samples = defaultdict(list), defaultdict(list)
    for r in rows:
        if r['live_benchmark'] and r['policy'] == baseline and r['wall_seconds'] > 0:
            refs[(r['instance'], cohort_key(r))].append(r['wall_seconds'])
    for rid in (actual or {}).get('run_ids', []):
        if (r := run_ids.get(rid)) and r['live_benchmark'] and r['wall_seconds'] > 0:
            samples[r['instance']].append((r['wall_seconds'], cohort_key(r)))
    measured = {}
    for instance, runs in samples.items():
        wall = median(seconds for seconds, _ in runs)
        cohorts = {key for _, key in runs}
        refs_for_cohort = None
        if len(cohorts) == 1:
            model, environment, driver, thinking = next(iter(cohorts))
            # Round deviations can use historical runs without environment metadata; Tier B cannot.
            refs_for_cohort = (refs.get((instance, (model, environment, driver, thinking)))
                               or refs.get((instance, (model, None, driver, thinking))))
        measured[instance] = dict(wall_seconds=wall, speedup=median(refs_for_cohort)/wall if refs_for_cohort else None)
    return measured


def workload_deviation(predictions, measured):
    table = []
    for instance, values in measured.items():
        if instance not in predictions:
            continue
        bounds = defaultdict(dict)
        for key, target in predictions[instance].items():
            metric, separator, bound = key.partition('_at_')
            if not separator or metric not in ('wall_seconds', 'speedup'):
                raise ValueError(f'unsupported workload prediction: {key}')
            bounds[metric][f'at_{bound}'] = target
        table.extend(dict(row, instance=instance) for row in deviation(bounds, values))
    return table


def summarize(rows):
    def series(key):
        return [x[key] for x in rows if x.get(key) is not None]
    wall, cost = series('wall_seconds'), series('cost')
    accepted = sum(x.get('acceptance_exit') == 0 and x['status'] == 'succeeded' for x in rows)
    timing = defaultdict(list)
    for row in rows:
        for k, v in row['timing'].items():
            if v is not None:
                timing[k].append(v)
    return dict(runs=len(rows), passed=accepted, pass_rate=accepted/len(rows) if rows else None,
                median_seconds=median(wall) if wall else None, mean_seconds=mean(wall) if wall else None,
                mean_cost=mean(cost) if cost else None, total_cost=sum(cost), timed=len(wall), priced=len(cost),
                mean_context_chars=mean(ctx) if (ctx := series('max_context_chars')) else None,
                mean_timing={k: mean(v) for k,v in timing.items()})


def time_ledger(rows, standards, debt, main_version=None):
    matrix = standards['matrix']
    baseline = standards['live']['baseline_policy']
    pools = defaultdict(lambda: defaultdict(lambda: defaultdict(list)))
    excluded = []
    for r in rows:
        if r.get('instance') not in matrix:
            continue
        if r.get('startup_failure') or r.get('timing', {}).get('authority_model_count') == 0:
            excluded.append(r['run_id'])
        if r['live_benchmark']:
            # Older runs without explicit environment metadata are still shown but cannot qualify for Tier B.
            version = baseline if r['policy'] == baseline else r['policy_version']
            pools[cohort_key(r)][version][r['instance']].append(r)
    limits = standards['live']['tier_b']
    cohorts = []
    for (model, env, driver, thinking), versions in sorted(pools.items(), key=lambda pair: str(pair[0])):
        refs = {k:summarize(versions.get(baseline, {}).get(k, [])) for k in matrix}
        comparisons = {}
        for version, runs in sorted(versions.items()):
            if version == baseline:
                continue
            workloads = {k:summarize(runs.get(k, [])) for k in matrix}
            pairs = [(refs[k], workloads[k]) for k in matrix]
            incomplete, failed = [], []
            for k, (b, c) in zip(matrix, pairs):
                speed = b['median_seconds']/c['median_seconds'] if b['median_seconds'] and c['median_seconds'] else None
                c['speedup'] = speed
                if speed is None or any(a['timed'] != a['runs'] or a['priced'] != a['runs'] for a in (b,c)):
                    incomplete.append(k)
                elif speed < limits['min_workload_speedup']:
                    failed.append(f'{k}: workload speedup')
                if b['passed'] and not c['passed'] and c['runs']:
                    failed.append(f'{k}: no candidate passes')
            metrics = {}
            if not incomplete:
                base_rows = [r for k in matrix for r in versions[baseline][k]]
                cand_rows = [r for k in matrix for r in runs[k]]
                b, c = summarize(base_rows), summarize(cand_rows)
                speed = sum(x['median_seconds'] for x,_ in pairs) / sum(y['median_seconds'] for _,y in pairs)
                cost = growth(b['mean_cost'], c['mean_cost'])
                metrics = dict(matrix_speedup=speed, pass_rate_delta=c['pass_rate']-b['pass_rate'], mean_cost_growth=cost)
                if speed < limits['min_matrix_speedup']:
                    failed.append('matrix speedup')
                if metrics['pass_rate_delta'] < limits['min_pass_rate_delta']:
                    failed.append('overall pass rate')
                if cost is None or cost > limits['max_mean_cost_growth']:
                    # v1 also permits cost not worsening relative to the previous main.
                    old = [summarize(versions.get(main_version, {}).get(k, [])) for k in matrix]
                    if not all(x['runs'] and x['priced'] == x['runs'] for x in old) or c['mean_cost'] > (
                        sum(x['total_cost'] for x in old)/sum(x['runs'] for x in old)
                    ):
                        failed.append('mean cost growth')
            if limits['require_improvement_over_main']:
                previous = [summarize(versions.get(main_version, {}).get(k, []))['median_seconds'] for k in matrix]
                if not all(previous):
                    incomplete.append('previous main policy version is not represented across the matrix')
                elif not incomplete and sum(x['median_seconds'] for x in workloads.values()) >= sum(previous):
                    failed.append('no speedup over previous main')
            if env is None:
                incomplete.append('explicit environment metadata unavailable')
            if limits['require_clean_patch_debt'] and (debt['open_patches'] or debt['verdict'] != 'PASS'):
                failed.append('patch debt is not clean')
            comparisons[version] = dict(workloads=workloads, metrics=metrics, incomplete=incomplete, failed=failed,
                tier_b='FAIL' if failed else 'INCOMPLETE' if incomplete else 'PASS')
        cohorts.append(dict(model=model, environment=env, driver=driver, thinking=thinking,
                            baseline=refs, comparisons=comparisons))
    return dict(matrix=matrix, cohorts=cohorts, baseline_policy=baseline, main_policy_version=main_version,
                excluded_startup_failures=dict(count=len(excluded), run_ids=sorted(excluded)))


def render(state, standards, debt, main_version=None):
    index = load(state/'corpus.json')
    if index is None or index.get('version') != 2:
        raise ValueError('run ingest before board to refresh the corpus index')
    rows = index['runs']
    time = time_ledger(rows, standards, debt, main_version)
    run_ids = {r['run_id']: r for r in rows}
    offsets, history, agents, outcomes = [], [], [], []
    feedback, timings = [], []
    for f in sorted((state/'rounds').glob('*/proposal.yaml')):
        p = proposal(f.parent)
        number = f.parent.name
        actual = load(f.parent/'actual.json')
        if actual:
            outcomes.append(actual)
        predictions = p.get('predictions', {})
        measured = workload_measurements(actual, run_ids, rows, time['baseline_policy'])
        deviations = (workload_deviation(predictions['per_workload'], measured) if 'per_workload' in predictions
                      else deviation(predictions, (actual or {}).get('metrics', {})))
        offsets.append(dict(round=number, status='measured' if actual else 'awaiting measurement', metrics=deviations))
        checks = [dict(load(path), report=path.name) for path in sorted(f.parent.glob('verify-*.json'))]
        history.extend(dict(round=number, **{k: check.get(k) for k in ('report', 'exit_code', 'duration_seconds')})
                       for check in checks)
        stages = load(f.parent/'timings.json', {})
        durations = [stages.get(key) for key in ('propose_seconds', 'verify_seconds', 'live_seconds', 'ingest_seconds')]
        timings.append(dict(round=number, **stages, total_seconds=sum(durations) if None not in durations else None))
        min_speedup = standards['live']['tier_b']['min_workload_speedup']
        regressed = sorted(k for k, m in measured.items() if m['speedup'] is not None and m['speedup'] < min_speedup)
        early_stop = actual and actual.get('decision') == 'early_stop' and actual.get('expected_gain') is False
        if checks and checks[-1]['exit_code'] == 0 and (early_stop or regressed):
            feedback.append(dict(round=number, signal='false_negative', early_stop=bool(early_stop), regressed=regressed))
        agents.append(dict(round=number, agent=p.get('agent'), direction=p['direction'],
                           expected_gain=(actual or {}).get('expected_gain')))
        if p.get('feedback') in ('false_negative','false_positive') and not any(
            x['round'] == number and x['signal'] == p['feedback'] for x in feedback
        ):
            feedback.append(dict(round=number, signal=p['feedback']))
    for f in sorted((state/'verification').glob('*.json')):
        report = load(f)
        history.append(dict(round=None, report=f.name, exit_code=report['exit_code'],
                            duration_seconds=report.get('duration_seconds')))
    c = cursor(state)
    limits = standards['outer_review']
    signals = [f"Round {x['round']}: {x['signal']}" for x in feedback]
    if c['consecutive_incomplete'] >= limits['consecutive_incomplete_checks']:
        signals.append('repeated_incomplete: review standards or return this step to the agent')
    if c['consecutive_offline_failures'] >= limits['same_direction_offline_failures'] or c['consecutive_live_without_gain'] >= limits['live_rounds_without_gain']:
        signals.append('replace Sub Agent')
    if c['cycle_round'] >= limits['cycle_rounds'][0]:
        signals.append('cycle handoff due' if c['cycle_round'] >= limits['cycle_rounds'][1] else 'cycle handoff eligible')
    live_ids = {rid for outcome in outcomes for rid in outcome.get('run_ids', [])}
    live = [run_ids[rid] for rid in sorted(live_ids) if rid in run_ids]
    charged = [load(path) for path in (state/'rounds').glob('*/actual.json')
               if c['stage'] != 'ingest' or path.parent != round_dir(state, c)]
    recorded_spend = math.fsum((outcome.get('metrics') or {}).get('cost', 0) for outcome in charged)
    aborted_spend = c['aborted_spend']
    durations = [h['duration_seconds'] for h in history if h['duration_seconds'] is not None]
    health = dict(recorded_rounds=len(offsets), live_trials=len(live_ids), unindexed_run_ids=sorted(live_ids-run_ids.keys()),
                  corpus_counts={k: index['overview'].get(k, 0) for k in POOLS}, round_timings=timings,
                  verify_total_seconds=sum(durations), verify_timed_checks=len(durations),
                  live_total_cost=recorded_spend, aborted_spend=aborted_spend, total_spend=recorded_spend+aborted_spend,
                  budget_remaining=c['budget_remaining'], live_total_seconds=sum(r.get('wall_seconds') or 0 for r in live),
                  missing_cost=sum(r.get('cost') is None for r in live), missing_time=sum(r.get('wall_seconds') is None for r in live),
                  verify_history=history, incomplete_checks=sum(x['exit_code']==2 for x in history), index_errors=index['overview']['errors'],
                  feedback=feedback, signals=signals, live_rounds=len(outcomes),
                  live_rounds_with_expected_gain=sum(x.get('expected_gain') is True for x in outcomes))
    gaps = yaml.safe_load((HERE/'knowledge/mechanism_gaps.yaml').read_text())['gaps']
    lessons = yaml.safe_load((HERE/'knowledge/lessons.yaml').read_text())
    boards = {'01-time': time, '02-deviation': dict(status='rounds recorded' if offsets else 'baseline only', rounds=offsets),
        '03-efficiency': health, '04-debt': dict(debt=debt, mechanism_gaps=gaps),
        '05-agents': dict(history=agents, lessons=lessons)}
    def seconds(value):
        return '—' if value is None else f'{value:.1f}s'

    summaries = {
        '01-time': time_markdown(time),
        '02-deviation': ['Baseline only: no proposals recorded.'] if not offsets else [
            line for r in offsets for line in [f"\n## Round {r['round']} — {r['status']}", *[
                (f"- {d['instance']}: " if 'instance' in d else '- ')
                + f"{d['metric']} {d['bound']} {d['target']}, actual {d['actual']}, Δ {d['delta']}"
                + (' — 🔴 **MISSED**' if d['missed'] else '') for d in r['metrics']]]],
        '03-efficiency': [f"{health['recorded_rounds']} rounds, {health['live_trials']} linked live trials; "
                          f"live time {health['live_total_seconds']:.1f}s; "
                          f"{health['missing_cost']} missing cost, {health['missing_time']} missing time; "
                          f"{health['incomplete_checks']} checks exited 2. "
                          f"Expected gains recorded in {health['live_rounds_with_expected_gain']}/{health['live_rounds']} live rounds.",
                          f"Recorded run spend {recorded_spend:.4f} + aborted spend {aborted_spend:.4f}"
                          f" = total actual spend {health['total_spend']:.4f}.",
                          ('Budget remaining: not set.' if c['budget_remaining'] is None
                           else f"Budget remaining: {c['budget_remaining']:.4f}."),
                          'Corpus pools (benchmark membership can overlap replay/diagnostic): '
                          + ', '.join(f'{k}: {v}' for k, v in health['corpus_counts'].items()) + '.',
                          f"Offline checks: {seconds(health['verify_total_seconds'])} across {len(durations)}/{len(history)} timed reports.",
                          'Include development and verification time when judging overall efficiency.', '',
                          '| Round | End to end | Propose | Verify | Live | Ingest |', '|---|---|---|---|---|---|',
                          *['| '+t['round']+' | '+' | '.join(seconds(t.get(k)) for k in (
                              'total_seconds','propose_seconds','verify_seconds','live_seconds','ingest_seconds'))+' |'
                            for t in timings], '',
                          *[f'- {s}' for s in signals],
                          *[f"- {('Round '+h['round']) if h['round'] else 'Standalone'} {h['report']}: exit {h['exit_code']}" for h in history],
                          *[f'- Index error: {e}' for e in health['index_errors']]],
        '04-debt': [f"**{debt['verdict']}** · open patches {len(debt['open_patches'])}",
                    *[f'- {s}' for s in debt['triggers']], f'Mechanism gaps: {len(gaps)}.',
                    *[f'- {g}' for g in gaps]],
        '05-agents': [f'{len(agents)} rounds with proposals.', *[f"- {x['round']}: {x['agent'] or 'unassigned'} / {x['direction']}" for x in agents],
                      *[f'- {k}: {len(v)}' for k,v in lessons.items() if k != 'version'],
                      *[f"  - {item['lesson']} (when: {item['precondition']}; revisit: {item['unblock_when']})"
                        for k in ('shared_antipatterns','task_conditional','model_conditional') for item in lessons[k]]]}
    target = state/'reviews'
    titles = {'01-time': 'Results and time ledger', '02-deviation': 'Predictions vs. observations',
              '03-efficiency': 'Iteration cost and script health', '04-debt': 'Patch debt and mechanism gaps',
              '05-agents': 'Sub Agent history and lessons'}
    for name, value in boards.items():
        dump(target/f'{name}.json', value)
        (target/f'{name}.md').write_text(f'# {titles[name]}\n\n'+'\n'.join(summaries[name])+'\n')
    return target


def time_markdown(time):
    def fmt(x):
        return '—' if x is None else f'{x:.3f}'

    def row(label, value):
        return '| ' + ' | '.join([label, str(value['runs']), *[fmt(value.get(k)) for k in
            ('median_seconds','mean_seconds','pass_rate','mean_cost','speedup','mean_context_chars')],
            *[fmt(value['mean_timing'].get(k)) for k in ('authority_model_count', 'authority_model_seconds',
               'authority_tool_count', 'authority_tool_seconds', 'tool_masking_rate', 'estimated_time_saved_seconds',
               'before_edit_wall_seconds', 'after_edit_wall_seconds')]])+' |'

    excluded = time['excluded_startup_failures']
    ids = ', '.join(f'`{rid}`' for rid in excluded['run_ids'])
    lines = [f"Serial reference pool: `{time['baseline_policy']}`. — means not recorded.", '',
             f"Excluded startup failures: {excluded['count']}" + (f' ({ids}).' if ids else '.')]
    for c in time['cohorts']:
        lines += ['', f"## {c['model']} / {c['environment'] or 'unknown environment'} / {c['driver']} / {c['thinking']}",
            '| Workload / policy | N | Median s | Mean s | Pass rate | Mean cost | Speedup | Max context chars (mean) | Model calls | Model s | Tool calls | Tool s | Tool mask | Est saved s | Before edit s | After edit s |',
            '|'+ '---|'*16]
        lines += [row(k+' (serial)', v) for k,v in c['baseline'].items()]
        for name, comparison in c['comparisons'].items():
            lines += [row(k+' '+name, v) for k,v in comparison['workloads'].items()]
        for name, comparison in c['comparisons'].items():
            m = comparison['metrics']
            reasons = '; '.join(comparison['failed']+comparison['incomplete'])
            score = (f" · matrix {fmt(m['matrix_speedup'])}x · pass-rate Δ {fmt(m['pass_rate_delta'])}"
                     f" · mean cost Δ {fmt(m['mean_cost_growth'])}") if m else ''
            lines += ['', f"- `{name}`: **{comparison['tier_b']}**{score}" + (f' — {reasons}' if reasons else '')]
    return lines
