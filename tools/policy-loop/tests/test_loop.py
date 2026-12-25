from contextlib import redirect_stdout
from io import StringIO
import json
from pathlib import Path
import sys
import tempfile
import unittest
from unittest.mock import patch

import yaml

sys.path.insert(0, str(Path(__file__).resolve().parents[1]/'scripts'))
import board
import corpus
import loop
import verify

STANDARDS = yaml.safe_load((corpus.HERE/'standards/v1.yaml').read_text())


class PolicyLoopTest(unittest.TestCase):
    def cli(self, state, *args):
        stdout = StringIO()
        with patch.object(corpus, 'STATE', state), patch.object(sys, 'argv', ['loop.py', *args]), redirect_stdout(stdout):
            code = loop.main()
        return code, json.loads(stdout.getvalue())

    def test_task_wall_timing_uses_relative_origin(self):
        with tempfile.TemporaryDirectory() as temp:
            run = Path(temp)
            for start, origin in (({'t_ms': None}, 0), ({}, 0), ({'t_ms': 100}, 100), (None, 0)):
                with self.subTest(start=start):
                    rows = [dict(message='run_metadata', workspace_path=temp)]
                    if start is not None:
                        rows.append(dict(message='task_started', **start))
                    action = dict(branch_id='authority', action_id='one', action_kind='tool_execution')
                    rows.extend([
                        dict(message='action_started', t_ms=163, name='write', arguments={'path': 'file'}, **action),
                        dict(message='action_finished', t_ms=500, status='succeeded', **action),
                        dict(message='task_completed', t_ms=1200, status='succeeded'),
                    ])
                    (run/'events.jsonl').write_text(''.join(json.dumps(row)+'\n' for row in rows))
                    result = corpus.events(run)
                    self.assertEqual(result['timing']['before_edit_wall_seconds'], (500-origin)/1000)
                    self.assertEqual(result['timing']['after_edit_wall_seconds'], 0.7)
                    self.assertEqual(result['wall_seconds'], (1200-origin)/1000)

    def test_time_board_excludes_startup_failures_but_keeps_timeouts(self):
        instance = next(iter(STANDARDS['matrix']))
        baseline = STANDARDS['live']['baseline_policy']
        common = dict(instance=instance, model='mock', acceptance_exit=None, timing={'authority_model_count': 1})
        rows = [
            dict(common, run_id='baseline', policy=baseline, policy_version=baseline, wall_seconds=30, status='succeeded'),
            dict(common, run_id='timeout', policy='coding', policy_version='coding', wall_seconds=60, status='failed',
                 snippets={'authority_model_timeout': {}}),
            dict(common, run_id='zero-turn', policy='coding', policy_version='coding', wall_seconds=1, status='failed',
                 timing={'authority_model_count': 0}),
            dict(common, run_id='http-503', policy=baseline, policy_version=baseline, wall_seconds=1, status='failed',
                 startup_failure='503'),
        ]
        with tempfile.TemporaryDirectory() as temp:
            state = Path(temp)
            corpus.dump(state/'corpus.json', dict(runs=rows, overview=dict(errors=[])))
            debt = board.ledger(dict(patches=[]), STANDARDS['patch_debt'], 0)
            reviews = board.render(state, STANDARDS, debt)
            result = corpus.load(reviews/'01-time.json')
            cohort, = result['cohorts']
            self.assertEqual(cohort['baseline'][instance]['runs'], 1)
            comparison = cohort['comparisons']['coding']['workloads'][instance]
            self.assertEqual((comparison['runs'], comparison['speedup']), (1, 0.5))
            self.assertEqual(result['excluded_startup_failures'], dict(count=2, run_ids=['http-503', 'zero-turn']))
            md = (reviews/'01-time.md').read_text()
            self.assertIn('Excluded startup failures: 2', md)
            self.assertIn('`http-503`, `zero-turn`', md)

    def test_round_verification_enforces_current_patch_debt(self):
        clean = board.ledger(dict(patches=[]), STANDARDS['patch_debt'], 0)
        debt = board.ledger(dict(patches=[]), STANDARDS['patch_debt'], 151)
        for initial in (clean, debt):
            with self.subTest(initial=initial['verdict']), tempfile.TemporaryDirectory() as temp:
                state = Path(temp)
                with patch.object(board, 'patch_debt', return_value=initial):
                    code, result = self.cli(state, 'init-round', '--direction', 'faster')
                self.assertEqual(code, 0)
                expected_mode = 'normal' if initial is clean else 'consolidation_required'
                self.assertEqual((result['mode'], result['triggers']), (expected_mode, initial['triggers']))
                folder = board.round_dir(state, result)
                draft = board.proposal(folder)
                self.assertEqual((draft['mode'], draft['triggers']), (expected_mode, initial['triggers']))
                draft['objective'] = 'speed up'
                draft['predictions']['wall_seconds']['at_most'] = 30
                with patch.object(board, 'patch_debt', return_value=debt), patch.object(verify, 'verify', return_value=(0, {})) as replay:
                    for kind in ('task_patch', 'model_patch', 'general_logic'):
                        draft['kind'] = kind
                        (folder/'proposal.yaml').write_text(yaml.safe_dump(draft))
                        code, result = self.cli(state, 'verify', '--round')
                        if kind != 'general_logic':
                            self.assertNotEqual(code, 0)
                            self.assertIn('CONSOLIDATION_REQUIRED', result['error'])
                            self.assertIn('general_logic', result['error'])
                            self.assertEqual(board.cursor(state)['stage'], 'verify')
                            self.assertFalse(list(folder.glob('verify-*.json')))
                            replay.assert_not_called()
                        else:
                            self.assertEqual(code, 0)
                            self.assertEqual(board.cursor(state)['stage'], 'run')
                            replay.assert_called_once()

    def test_ingest_charges_measured_cost_once(self):
        for budget in (10, None):
            with self.subTest(budget=budget), tempfile.TemporaryDirectory() as temp:
                root = Path(temp)
                state, bench, experiments, history = (root/p for p in ('state', 'bench', 'experiments', 'history'))
                cursor = dict(board.cursor(state), stage='run', round=1, budget_remaining=budget)
                corpus.dump(state/'cursor.json', cursor)
                run = bench/'recorded-run'
                (run/'policy_evidence').mkdir(parents=True)
                (run/'events.jsonl').write_text(json.dumps(dict(message='usage', usage={'cost': {'total': 2.5}}))+'\n')
                code, result = self.cli(state, 'record-stop', 'early_stop', '--reason', 'mock',
                                        '--run-id', run.name, '--expected-gain', 'no')
                self.assertEqual(code, 0)
                self.assertEqual(result['cursor']['budget_remaining'], budget)
                args = ('ingest', '--bench-runs', str(bench), '--experiments', str(experiments), '--history-runs', str(history))
                debt = board.ledger(dict(patches=[]), STANDARDS['patch_debt'], 0)
                with patch.object(board, 'patch_debt', return_value=debt):
                    code, result = self.cli(state, *args)
                remaining = None if budget is None else budget-2.5
                self.assertEqual(code, 0)
                self.assertEqual(result['cursor']['budget_remaining'], remaining)
                self.assertEqual(corpus.load(board.round_dir(state, cursor)/'actual.json')['metrics']['cost'], 2.5)
                self.assertEqual(self.cli(state, *args)[0], 0)
                self.assertEqual(board.cursor(state)['budget_remaining'], remaining)

    def test_patch_debt_boundaries(self):
        def patch(i, module, kind='task_patch', status='open'):
            return dict(id=str(i), module=module, round=i, kind=kind, status=status)

        def gate(patches, net=0, for_pr=False):
            return board.ledger(dict(patches=patches), STANDARDS['patch_debt'], net, for_pr)['verdict']

        p = [patch(i, f'module{i}') for i in range(5)]
        self.assertEqual(gate(p[:4]), 'PASS')
        self.assertEqual(gate(p), 'CONSOLIDATION_REQUIRED')
        self.assertEqual(gate([patch(1,'a'), patch(2,'a'), patch(4,'a')]), 'PASS')
        self.assertEqual(gate([patch(1,'a'), patch(2,'a'), patch(3,'a')]), 'CONSOLIDATION_REQUIRED')
        self.assertEqual(gate([], 150), 'PASS')
        self.assertEqual(gate([], 151), 'CONSOLIDATION_REQUIRED')
        self.assertEqual(gate([patch(1,'a','general_logic'), patch(2,'a',status='consolidated')], for_pr=True), 'PASS')
        self.assertEqual(gate([patch(1,'a','model_patch')], for_pr=True), 'CONSOLIDATION_REQUIRED')

    def test_offline_verdict(self):
        b = dict(candidate_starts=100, notification_chars=20000, Promote=10)
        c = dict(candidate_starts=120, notification_chars=22000, notification_peak_chars=16000, Promote=1)
        report = dict(metrics=dict(baseline=b, candidate=c), added_errors=0, incomplete=0)
        limits = STANDARDS['offline']
        self.assertEqual(verify.verdict(report, limits)[0], 0)
        for key in ('candidate_starts','notification_chars','notification_peak_chars'):
            with self.subTest(key=key):
                c[key] += 1
                self.assertEqual(verify.verdict(report, limits)[0], 1)
                c[key] -= 1
        report['added_errors'] = 1
        self.assertEqual(verify.verdict(report, limits)[0], 1)
        report['incomplete'] = 1
        self.assertEqual(verify.verdict(report, limits)[0], 2)
        report['added_errors'] = 0
        self.assertEqual(verify.verdict(report, limits)[0], 2)

    def test_incomplete_compare_and_final_batch(self):
        intent = {'Salvage': {'results': [{'notification':'你好'}], 'reuse': [{'source_action_id':'src'}]}}
        answers = [['match', {'salvageable_results':[{'notification':'not delivered'}]}],
                   ['final_disposition', [{'branch_id':'a', 'intent':intent}]]]
        pair = dict(baseline=answers, candidate=answers, record_id='one', decision='dispose',
                    baseline_errors=0, candidate_errors=0, compare_paths_uncovered=False, rule_missing=False)
        result = verify.paired(dict(calibrated=[pair], diagnostic=[{'reason':'missing record'}]))
        self.assertEqual(result['incomplete'], 1)
        self.assertEqual(result['metrics']['candidate']['notification_chars'], 2)
        self.assertEqual(result['metrics']['candidate']['notification_peak_chars'], 2)
        self.assertEqual(result['metrics']['candidate']['Reuse'], 1)

    def test_cursor_and_red_deviation_board(self):
        with tempfile.TemporaryDirectory() as temp:
            state = Path(temp)
            self.assertEqual(board.cursor(state)['stage'], 'propose')
            outer = STANDARDS['outer_review']
            debt = board.ledger(dict(patches=[]), STANDARDS['patch_debt'], 0)

            def advance(action, **data):
                return board.advance(state, action, outer=outer, debt=debt, **data)

            self.assertEqual(advance('init', direction='faster', agent='mock')['stage'], 'verify')
            with self.assertRaises(ValueError):
                advance('ingested')
            self.assertEqual(advance('pass')['stage'], 'run')
            self.assertEqual(advance('finish', expected_gain=False)['stage'], 'ingest')
            self.assertEqual(advance('ingested')['stage'], 'outer_review')
            self.assertEqual(advance('resume')['stage'], 'propose')
            advance('init', direction='faster')
            self.assertEqual(advance('fail')['stage'], 'propose')
            advance('init', direction='faster')
            self.assertEqual(advance('fail')['stage'], 'outer_review')
            self.assertEqual(advance('resume',new_cycle=True)['cycle_round'], 0)
            folder = state/'rounds/0001'
            proposal = board.proposal(folder)
            proposal['predictions'] = {'wall_seconds': {'at_most': 20}, 'positive_hits':{'at_least': 1}}
            (folder/'proposal.yaml').write_text(yaml.safe_dump(proposal))
            corpus.dump(folder/'actual.json', dict(metrics=dict(wall_seconds=23, positive_hits=1)))
            corpus.dump(state/'corpus.json', dict(runs=[], overview=dict(errors=[])))
            reviews = board.render(state, STANDARDS, debt)
            self.assertEqual(len(list(reviews.iterdir())), 10)
            self.assertIn('🔴 **MISSED**', (reviews/'02-deviation.md').read_text())
            deviations = json.loads((reviews/'02-deviation.json').read_text())['rounds'][0]['metrics']
            self.assertEqual({r['metric']: (r['missed'],r['delta']) for r in deviations},
                             {'wall_seconds':(True,3), 'positive_hits':(False,0)})

    def test_tier_b_requires_matching_environment_and_main(self):
        rows = []
        for k in STANDARDS['matrix']:
            for policy, version, duration in [('serial-baseline','serial',120), ('coding','old',105), ('coding','new',100)]:
                rows.append(dict(instance=k, policy=policy, policy_version=version, environment='mock-env',
                                 model='mock', driver='mock', cost=1, status='succeeded', acceptance_exit=0,
                                 timing={}, wall_seconds=duration))
        debt = board.ledger(dict(patches=[]), STANDARDS['patch_debt'], 0)
        result = board.time_ledger(rows, STANDARDS, debt,'old')['cohorts'][0]
        self.assertEqual(result['comparisons']['new']['tier_b'], 'PASS')
        self.assertEqual(result['comparisons']['new']['metrics']['matrix_speedup'], 1.2)
        rows[-1]['environment'] = 'different'
        result = board.time_ledger(rows, STANDARDS, debt,'old')['cohorts']
        self.assertTrue(all(c['comparisons']['new']['tier_b'] == 'INCOMPLETE' for c in result))
