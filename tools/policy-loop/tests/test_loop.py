import json
from pathlib import Path
import sys
import tempfile
import unittest

import yaml

sys.path.insert(0, str(Path(__file__).resolve().parents[1]/'scripts'))
import board
import corpus
import verify

STANDARDS = yaml.safe_load((corpus.HERE/'standards/v1.yaml').read_text())


class PolicyLoopTest(unittest.TestCase):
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

            def advance(action, **data):
                return board.advance(state, action, outer=outer, **data)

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
            debt = board.ledger(dict(patches=[]), STANDARDS['patch_debt'], 0)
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
