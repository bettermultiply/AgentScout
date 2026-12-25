"""State transitions, patch debt, and the five review boards."""
from collections import Counter, defaultdict
import json
from pathlib import Path
from statistics import mean, median
import subprocess

import yaml
from corpus import HERE, ROOT, dump, load
from verify import growth


KINDS = ('general_logic', 'task_patch', 'model_patch')


def ledger(config, limits, net_lines, for_pr=False):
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
    if net_lines > limits['max_net_lines_added']:
        triggers.append(f"{net_lines} net new lines (limit: {limits['max_net_lines_added']})")
    if for_pr and limits['require_clean_for_pr'] and open_patches:
        triggers.append('open temporary patches must be consolidated before a PR')
    return dict(verdict='CONSOLIDATION_REQUIRED' if triggers else 'PASS', triggers=triggers,
                open_patches=open_patches, consecutive_rounds=streaks, net_lines_added=net_lines)


def patch_debt(standards, for_pr=False):
    cfg = yaml.safe_load((HERE/'knowledge/patch_ledger.yaml').read_text())
    paths = ('assets/policy/', 'policy_lib/')

    def git(*args):
        return subprocess.check_output(['git', '-C', str(ROOT), *args])

    rev = git('rev-parse', '--verify', '--end-of-options', cfg['last_consolidation_rev']+'^{commit}').decode().strip()
    net = 0
    for row in git('diff', '--numstat', '-z', '--no-renames', rev, '--', *paths).split(b'\0'):
        if row:
            added, removed, _ = row.split(b'\t', 2)
            if added == b'-':
                raise ValueError('binary changes under policy paths cannot be counted as lines')
            net += int(added)-int(removed)
    for path in git('ls-files', '-z', '--others', '--exclude-standard', '--', *paths).decode().split('\0'):
        if path:
            file = ROOT/path
            if file.is_symlink():
                net += 1  # Git stores the symlink target as one line.
            else:
                data = file.read_bytes()
                if b'\0' in data:
                    raise ValueError(f'{path}: binary changes cannot be counted as lines')
                net += data.count(b'\n') + int(bool(data) and not data.endswith(b'\n'))
    return ledger(cfg, standards['patch_debt'], net, for_pr)


def cursor(state):
    return load(state/'cursor.json', dict(stage='propose', round=0, cycle_round=0, cycle=1,
        consecutive_offline_failures=0, consecutive_live_without_gain=0, consecutive_incomplete=0,
        direction=None, budget_remaining=None))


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
                **guidance, predictions=dict(wall_seconds=dict(at_most=None), positive_hits=dict(at_least=None),
                                             notification_chars=dict(at_most=None))), f, sort_keys=False)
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
    c['stage'] = stage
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
        if r.get('instance') in matrix and r.get('model') and r.get('policy_version') and (
            r.get('status') in ('succeeded','failed','task_failed','turn_failed') or r.get('acceptance_exit') is not None
        ):
            if r['timing'].get('authority_model_count') == 0 or r.get('startup_failure'):
                excluded.append(r['run_id'])
                continue
            # Older runs without explicit environment metadata are still shown but cannot qualify for Tier B.
            key = (r['model'], r.get('environment'), r.get('driver'), r.get('thinking'))
            version = baseline if r.get('policy') == baseline else r['policy_version']
            pools[key][version][r['instance']].append(r)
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
    if index is None:
        raise ValueError('run ingest before board')
    rows = index['runs']
    time = time_ledger(rows, standards, debt, main_version)
    run_ids = {r['run_id']: r for r in rows}
    offsets, history, agents, outcomes = [], [], [], []
    feedback = []
    for f in sorted((state/'rounds').glob('*/proposal.yaml')):
        p = proposal(f.parent)
        number = f.parent.name
        actual = load(f.parent/'actual.json')
        if actual:
            outcomes.append(actual)
        actual_metrics = (actual or {}).get('metrics', {})
        offsets.append(dict(round=number, status='measured' if actual else 'awaiting measurement',
                            metrics=deviation(p.get('predictions', {}), actual_metrics)))
        checks = sorted(f.parent.glob('verify*.json'))
        history.extend(dict(round=number, report=c.name, exit_code=load(c)['exit_code']) for c in checks)
        agents.append(dict(round=number, agent=p.get('agent'), direction=p['direction'],
                           expected_gain=(actual or {}).get('expected_gain')))
        if p.get('feedback') in ('false_negative','false_positive'):
            feedback.append(dict(round=number, signal=p['feedback']))
    history.extend(dict(round=None, report=f.name, exit_code=load(f)['exit_code'])
                   for f in sorted((state/'verification').glob('*.json')))
    c = cursor(state)
    limits = standards['outer_review']
    signals = [x['signal'] for x in feedback]
    if c['consecutive_incomplete'] >= limits['consecutive_incomplete_checks']:
        signals.append('repeated_incomplete: review standards or return this step to the agent')
    if c['consecutive_offline_failures'] >= limits['same_direction_offline_failures'] or c['consecutive_live_without_gain'] >= limits['live_rounds_without_gain']:
        signals.append('replace Sub Agent')
    if c['cycle_round'] >= limits['cycle_rounds'][0]:
        signals.append('cycle handoff due' if c['cycle_round'] >= limits['cycle_rounds'][1] else 'cycle handoff eligible')
    live_ids = {rid for outcome in outcomes for rid in outcome.get('run_ids', [])}
    live = [run_ids[rid] for rid in sorted(live_ids) if rid in run_ids]
    health = dict(recorded_rounds=len(offsets), live_trials=len(live_ids), unindexed_run_ids=sorted(live_ids-run_ids.keys()),
                  live_total_cost=sum(r.get('cost') or 0 for r in live), live_total_seconds=sum(r.get('wall_seconds') or 0 for r in live),
                  missing_cost=sum(r.get('cost') is None for r in live), missing_time=sum(r.get('wall_seconds') is None for r in live),
                  verify_history=history, incomplete_checks=sum(x['exit_code']==2 for x in history), index_errors=index['overview']['errors'],
                  feedback=feedback, signals=signals, live_rounds=len(outcomes),
                  live_rounds_with_expected_gain=sum(x.get('expected_gain') is True for x in outcomes))
    gaps = yaml.safe_load((HERE/'knowledge/mechanism_gaps.yaml').read_text())['gaps']
    lessons = yaml.safe_load((HERE/'knowledge/lessons.yaml').read_text())
    boards = {'01-time': time, '02-deviation': dict(status='rounds recorded' if offsets else 'baseline only', rounds=offsets),
        '03-efficiency': health, '04-debt': dict(debt=debt, mechanism_gaps=gaps),
        '05-agents': dict(history=agents, lessons=lessons)}
    summaries = {
        '01-time': time_markdown(time),
        '02-deviation': ['Baseline only: no proposals recorded.'] if not offsets else [
            line for r in offsets for line in [f"\n## Round {r['round']} — {r['status']}", *[
                f"- {d['metric']} {d['bound']} {d['target']}, actual {d['actual']}, Δ {d['delta']}"
                + (' — 🔴 **MISSED**' if d['missed'] else '') for d in r['metrics']]]],
        '03-efficiency': [f"{health['recorded_rounds']} rounds, {health['live_trials']} linked live trials; "
                          f"recorded spend {health['live_total_cost']:.4f}, time {health['live_total_seconds']:.1f}s; "
                          f"{health['missing_cost']} missing cost, {health['missing_time']} missing time; "
                          f"{health['incomplete_checks']} checks exited 2. "
                          f"Expected gains recorded in {health['live_rounds_with_expected_gain']}/{health['live_rounds']} live rounds.",
                          *[f'- {s}' for s in signals],
                          *[f"- {('Round '+h['round']) if h['round'] else 'Standalone'} {h['report']}: exit {h['exit_code']}" for h in history],
                          *[f'- Index error: {e}' for e in health['index_errors']]],
        '04-debt': [f"**{debt['verdict']}** · net lines {debt['net_lines_added']} · open patches {len(debt['open_patches'])}",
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
               'authority_tool_count', 'authority_tool_seconds', 'before_edit_wall_seconds', 'after_edit_wall_seconds')]])+' |'

    excluded = time['excluded_startup_failures']
    ids = ', '.join(f'`{rid}`' for rid in excluded['run_ids'])
    lines = [f"Serial reference pool: `{time['baseline_policy']}`. — means not recorded.", '',
             f"Excluded startup failures: {excluded['count']}" + (f' ({ids}).' if ids else '.')]
    for c in time['cohorts']:
        lines += ['', f"## {c['model']} / {c['environment'] or 'unknown environment'} / {c['driver']} / {c['thinking']}",
            '| Workload / policy | N | Median s | Mean s | Pass rate | Mean cost | Speedup | Max context chars (mean) | Model calls | Model s | Tool calls | Tool s | Before edit s | After edit s |',
            '|'+ '---|'*14]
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
