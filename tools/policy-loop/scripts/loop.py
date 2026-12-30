#!/usr/bin/env python3
"""Operate the policy iteration loop locally or on an Overstand server."""
import argparse
from datetime import datetime, timezone
import json
import os
from pathlib import Path
import subprocess
import sys

import yaml
import board
import corpus
import remote_runner
import verify


def parser():
    p = argparse.ArgumentParser(description=__doc__)
    commands = p.add_subparsers(dest='command', required=True)
    status = commands.add_parser('status', help='show the cursor or resume after outer review')
    status.add_argument('--resume', action='store_true')
    status.add_argument('--new-cycle', action='store_true', help='resume after handoff')
    ingest = commands.add_parser('ingest', help='index existing recordings without changing them')
    ingest.add_argument('--bench-runs', type=Path, default=corpus.BENCH)
    ingest.add_argument('--experiments', type=Path, default=corpus.EXPERIMENT)
    ingest.add_argument('--remote')
    build = commands.add_parser('remote-build', help='build shared binaries on an Overstand server')
    build.add_argument('--remote', default='193')
    build.add_argument('--cpus', type=int, default=32)
    build.add_argument('--memory', type=int, default=32768)
    live = commands.add_parser('run-live', help='run SWE-bench instances in disposable remote guests')
    live.add_argument('--remote', required=True)
    live.add_argument('--image', default='ascout')
    live.add_argument('instances', nargs='+')
    live.add_argument('--parallel', type=int, default=1)
    live.add_argument('--policy', default='coding')
    live.add_argument('--policy-dir', type=Path, help='replace the selected policy with this directory')
    live.add_argument('--policy-state', help='persist policy records in this server-side namespace')
    live.add_argument('--model', default='zai/glm-5.4')
    live.add_argument('--thinking', default='high')
    live.add_argument('--execution-mode', choices=('ascout', 'native'), default='ascout')
    live.add_argument('--spec-model', default='zai/glm-5.3-flash')
    live.add_argument('--timeout', type=float, default=900)
    live.add_argument('--out-dir', type=Path, default=corpus.STATE/'live')
    live.add_argument('--smoke-no-model', action='store_true')
    ingest.add_argument('--history-runs', type=Path, default=corpus.HISTORY)
    debt = commands.add_parser('ledger', help='check patch debt')
    debt.add_argument('--for-pr', action='store_true')
    check = commands.add_parser('verify', help='replay a pair of revisions on existing recordings')
    check.add_argument('--remote')
    check.add_argument('--base-rev', default='HEAD')
    check.add_argument('--candidate-rev', default='WORKTREE')
    check.add_argument('--ascout-bin', type=Path, default=corpus.ROOT/'target/release/ascout-control-plane')
    check.add_argument('--jobs', type=int)
    check.add_argument('--policy', default='coding')
    mode = check.add_mutually_exclusive_group()
    mode.add_argument('--round', action='store_true', help='apply an unfiltered verification result to the current round')
    mode.add_argument('--quick', action='store_true', help='replay the latest complete recording per matrix workload')
    mode.add_argument('--include-diagnostic', action='store_true', help='also inspect truncated or legacy recordings')
    for name in ('instance','model','spec-model','tag','run-id'):
        check.add_argument(f'--{name}', action='append', default=[], help='repeat to accept alternate values')
    review = commands.add_parser('board', help='generate all five review boards')
    review.add_argument('--main-policy-version', help='recorded coding policy version for the previous main comparison')
    init = commands.add_parser('init-round', help='create the next proposal template')
    init.add_argument('--direction', required=True)
    init.add_argument('--agent')
    aborted = commands.add_parser('record-aborted-spend', help='charge a discarded run without adding it to a round')
    aborted.add_argument('run_id')
    aborted.add_argument('cost', type=float)
    stop = commands.add_parser('record-stop', help='record the first-pass decision or finish a live round')
    stop.add_argument('decision', choices=('continue','early_stop'))
    stop.add_argument('--reason', required=True)
    stop.add_argument('--run-id', action='append', default=[], help='repeat for all recorded live runs')
    stop.add_argument('--finish', action='store_true', help='close the live stage after a continue decision')
    stop.add_argument('--expected-gain', choices=('yes','no'), help='required when closing the live stage')
    diagnose = commands.add_parser('diagnose', help='summarize tool and model speculation accounts from recordings')
    diagnose.add_argument('--focus', choices=('tool','model','all'), default='all')
    diagnose.add_argument('--goal', help='top-level goal override')
    diagnose.add_argument('--priority', help='current priority override')
    diagnose.add_argument('--policy', help='policy name to diagnose (default from standards)')
    facts = commands.add_parser('facts', help='emit the versioned authority-action fact table')
    facts.add_argument('--focus', choices=('tool','model','all'), default='all')
    facts.add_argument('--run-dir', type=Path, help='extract one run directory instead of indexed runs')
    facts.add_argument('--run-id')
    facts.add_argument('--instance')
    evaluate = commands.add_parser('evaluate-claim', help='evaluate a planner claim on the historical fact table')
    evaluate.add_argument('--claim', help='claim JSON string or path to a JSON file')
    evaluate.add_argument('--claim-file', type=Path)
    evaluate.add_argument('--focus', choices=('tool','model','all'), default='all')
    orchestrate = commands.add_parser('orchestrate', help='drive policy-loop rounds with headless agents')
    orchestrate.add_argument('--max-rounds', type=int, default=1)
    orchestrate.add_argument('--focus', choices=('tool','model','all'), default='all')
    orchestrate.add_argument('--goal', help='top-level goal override')
    orchestrate.add_argument('--priority', help='current priority override')
    orchestrate.add_argument('--policy', help='policy name to optimize (default from standards)')
    orchestrate.add_argument('--remote')
    orchestrate.add_argument('--model', default='zai/glm-5.4')
    orchestrate.add_argument('--spec-model', default='zai/glm-5.3-flash')
    orchestrate.add_argument('--max-spend', type=float)
    orchestrate.add_argument('--dry-run', action='store_true')
    orchestrate.add_argument('--allow-mechanism', action='store_true')
    orchestrate.add_argument('--direction', help='initial direction hint for the planner')
    orchestrate.add_argument('--agent', default='orchestrator')
    orchestrate.add_argument('--timeout', type=float, default=900)
    return p


def timestamp():
    return datetime.now(timezone.utc).strftime('%Y%m%dT%H%M%S.%fZ')


def worktree_changes():
    status = subprocess.check_output(['git', '-C', str(corpus.ROOT), 'status', '--porcelain=v1',
                                      '-z', '--no-renames', '--untracked-files=all'])
    paths = sorted(os.fsdecode(entry[3:]) for entry in status.split(b'\0') if entry)
    categories = dict(mechanism=[], policy_loop=[], policy=[])
    knowledge = False
    for path in paths:
        knowledge |= path.startswith('tools/policy-loop/knowledge/')
        if path == 'tools/policy-loop/knowledge/mechanism_gaps.yaml' or path.startswith(('src/', 'instrumentation/')):
            categories['mechanism'].append(path)
        elif path.startswith('tools/policy-loop/'):
            categories['policy_loop'].append(path)
        elif path.startswith(('assets/policy/', 'policy_lib/')):
            categories['policy'].append(path)
    return dict(knowledge_modified=knowledge, uncommitted_categories=categories)


def do_ingest(state, a, standards, c, folder, outer):
    result = (remote_runner.ingest(remote_runner.Host(a.remote), state) if a.remote else
              corpus.ingest(a.bench_runs, a.experiments, a.history_runs, state))
    if c['stage'] == 'ingest':
        actual = corpus.load(folder/'actual.json')
        ids = set(actual['run_ids'])
        if ids & c.get('aborted_runs', {}).keys():
            raise ValueError('cannot ingest a run already charged as aborted spend')
        runs = [r for r in corpus.load(state/'corpus.json')['runs'] if r['run_id'] in ids]
        if {r['run_id'] for r in runs} != ids:
            raise ValueError('some round recordings are not indexed; ingest again with the correct paths')
        metrics = {}
        for key in ('wall_seconds','cost','notification_chars','candidate_starts'):
            values = [r[key] for r in runs if r.get(key) is not None]
            if len(values) == len(runs) or (key == 'cost' and values):
                metrics[key] = sum(values)
        if all(r.get('outcomes') is not None for r in runs):
            metrics['positive_hits'] = sum(sum(r['outcomes'][k] for k in ('Promote','Salvage','Reuse')) for r in runs)
        if any('timing' not in r for r in runs):
            raise ValueError('some round recordings could not be indexed successfully')
        actual['metrics'] = metrics
        corpus.dump(folder/'actual.json', actual)
        result['cursor'] = board.advance(state,'ingested',cost=metrics.get('cost'),outer=outer)
        result['reviews'] = str(board.render(state, standards, board.patch_debt(standards)))
    return result


def do_verify(state, a, standards, c, folder, outer, *, apply_result=True, require_stage=True):
    if a.round:
        if (require_stage and c['stage'] != 'verify') or any((a.instance, a.model, a.spec_model, a.tag, a.run_id)):
            raise ValueError('--round requires the verify stage and an unfiltered scan')
        draft = board.proposal(folder)
        debt = board.patch_debt(standards)
        if debt['verdict'] == 'CONSOLIDATION_REQUIRED' and draft['kind'] != 'general_logic':
            raise ValueError('CONSOLIDATION_REQUIRED: verify --round requires kind general_logic; '
                             + '; '.join(debt['triggers']))
        bounds = draft['predictions']
        if 'per_workload' in bounds:
            bounds = bounds['per_workload']
        predictions = [v for b in bounds.values() if b for v in b.values()]
        if not draft['objective'] or draft['kind'] not in board.KINDS or not any(type(v) in (float,int) for v in predictions):
            raise ValueError('complete the proposal objective, kind and a numeric prediction first')
    if a.jobs is None:
        a.jobs = 32 if a.remote else min(12, os.cpu_count() or 4)
    code, result = (remote_runner.remote_verify(remote_runner.Host(a.remote), a) if a.remote else
                    verify.verify(a, state, standards))
    target = folder/f'verify-{timestamp()}.json' if a.round else state/'verification'/f'{timestamp()}.json'
    result['report_path'] = str(target)
    corpus.dump(target, result)
    if a.round and apply_result:
        board.advance(state, ('pass','fail','incomplete')[code], outer=outer,
                      verify_seconds=result.get('duration_seconds'))
    return code, result


def do_record_stop(state, a, c, folder, outer):
    if c['stage'] != 'run':
        raise ValueError('record-stop requires the run stage')
    first = corpus.load(folder/'first-pass.json')
    if first and (a.decision != first['decision'] or not a.finish):
        raise ValueError('first-pass decision already recorded; use --finish with the same decision')
    finish = a.finish or a.decision == 'early_stop'
    ids = sorted(set(a.run_id) | set((first or {}).get('run_ids', [])))
    if not ids or (finish and a.expected_gain is None):
        raise ValueError('provide run IDs and, when finishing, --expected-gain yes|no')
    if set(ids) & c.get('aborted_runs', {}).keys():
        raise ValueError('cannot link a run already charged as aborted spend')
    if any(set(ids) & set(corpus.load(path)['run_ids']) for path in (state/'rounds').glob('*/actual.json')
           if path.parent != folder):
        raise ValueError('cannot charge a run already linked to another round')
    result = dict(decision=a.decision, reason=a.reason, run_ids=ids)
    if not first:
        corpus.dump(folder/'first-pass.json', result)
    if finish:
        corpus.dump(folder/'actual.json', dict(result, expected_gain=a.expected_gain == 'yes'))
        result['cursor'] = board.advance(state,'finish',expected_gain=a.expected_gain == 'yes',outer=outer)
    return result


def main():
    p = parser()
    a = p.parse_args()
    state = corpus.STATE
    cmd = a.command
    try:
        standards = yaml.safe_load((corpus.HERE/'standards/v1.yaml').read_text())
        outer = standards['outer_review']
        c = board.cursor(state)
        folder = board.round_dir(state, c)
        code = 0
        if cmd == 'status':
            if a.resume or a.new_cycle:
                result = board.advance(state,'resume',new_cycle=a.new_cycle,outer=outer)
            else:
                result = c
                if not (state/'cursor.json').exists():
                    c['stage_started_at'] = datetime.now(timezone.utc).isoformat()
                    corpus.dump(state/'cursor.json', c)
            result.update(worktree_changes())
        elif cmd == 'init-round':
            result = board.advance(state,'init',direction=a.direction,agent=a.agent,outer=outer,
                                   matrix=standards['matrix'], debt=board.patch_debt(standards))
        elif cmd == 'remote-build':
            result = remote_runner.build(remote_runner.Host(a.remote), a.cpus, a.memory)
        elif cmd == 'run-live':
            code, result = remote_runner.run_live(remote_runner.Host(a.remote), a)
        elif cmd == 'ingest':
            result = do_ingest(state, a, standards, c, folder, outer)
        elif cmd == 'ledger':
            result = board.patch_debt(standards, a.for_pr)
            code = int(result['verdict'] != 'PASS')
        elif cmd == 'verify':
            code, result = do_verify(state, a, standards, c, folder, outer)
        elif cmd == 'board':
            result = {'reviews': str(board.render(state,standards,board.patch_debt(standards),a.main_policy_version))}
        elif cmd == 'record-aborted-spend':
            result = board.record_aborted_spend(state, a.run_id, a.cost)
        elif cmd == 'record-stop':
            result = do_record_stop(state, a, c, folder, outer)
        elif cmd == 'diagnose':
            import orchestrate
            result = orchestrate.diagnose(
                state, standards, focus=a.focus,
                goals=orchestrate.goals(standards, a.goal, a.priority),
                policy=orchestrate.resolve_policy(standards, a.policy))
        elif cmd == 'facts':
            import orchestrate
            result = orchestrate.fact_table(
                state, standards, focus=a.focus, run_dir=a.run_dir,
                run_id=a.run_id, instance=a.instance)
        elif cmd == 'evaluate-claim':
            import analysis
            import formal_verify
            import orchestrate
            raw = None
            if a.claim_file is not None:
                raw = a.claim_file.read_text()
            elif a.claim:
                candidate = Path(a.claim)
                try:
                    is_file = candidate.is_file()
                except OSError:
                    is_file = False
                raw = candidate.read_text() if is_file else a.claim
            if raw is None:
                raise ValueError('provide --claim JSON/file or --claim-file')
            claim = json.loads(raw)
            table = orchestrate.fact_table(state, standards, focus=a.focus)
            analysis_cfg = orchestrate._cfg(standards).get('analysis')
            result = analysis.evaluate_claim(
                claim, table['rows'], analysis_cfg=analysis_cfg)
            result['counterexamples'] = analysis.select_counterexamples(claim, table['rows'])
            result['formal_verification'] = formal_verify.verify_claim(
                claim, rows=table['rows'], standards=standards,
                analysis_cfg=analysis_cfg,
                policy=orchestrate.resolve_policy(standards), cwd=corpus.ROOT)
        elif cmd == 'orchestrate':
            import orchestrate
            result = orchestrate.orchestrate(a, state, standards)
    except (OSError, ValueError, RuntimeError, TypeError, KeyError, subprocess.SubprocessError, yaml.YAMLError) as exc:
        result, code = dict(error=str(exc), exit_code=2), 2
    print(json.dumps(result, ensure_ascii=False, indent=2, sort_keys=True))
    return code


if __name__ == '__main__':
    sys.exit(main())
