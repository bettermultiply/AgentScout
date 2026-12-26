import json
import os
from pathlib import Path
import sys
import tempfile
import textwrap
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / 'scripts'))
import analysis
import corpus
import formal_verify


def write_run(root, name, events, records=None):
    run_dir = Path(root) / name
    run_dir.mkdir(parents=True, exist_ok=True)
    (run_dir / 'events.jsonl').write_text(''.join(json.dumps(event) + '\n' for event in events))
    if records is not None:
        evidence = run_dir / 'policy_evidence'
        evidence.mkdir(parents=True, exist_ok=True)
        (evidence / 'records.jsonl').write_text(
            ''.join(json.dumps(record) + '\n' for record in records))
    return run_dir


def basic_events():
    return [
        dict(message='task_started', t_ms=0),
        dict(message='action_started', branch_id='authority', action_id='m1',
             action_kind='model_inference', t_ms=0, arguments={'model': 'mock'}),
        dict(observation=dict(event='chance_created', chance_id='ch1',
                              parent_branch_id='authority', tool_name='bash',
                              speculation_started_at_ms=500), t_ms=500),
        dict(observation=dict(event='branch_created', branch_id='cand1',
                              parent_branch_id='authority', chance_id='ch1',
                              speculation_kind='tool_execution',
                              speculation_started_at_ms=500), t_ms=500),
        dict(message='branch_started', branch_id='cand1', t_ms=500),
        dict(message='action_started', branch_id='cand1', action_id='c1',
             action_kind='tool_execution', t_ms=600, name='bash',
             arguments={'command': 'pytest -q'}),
        dict(message='action_finished', branch_id='cand1', action_id='c1',
             action_kind='tool_execution', t_ms=1600, status='succeeded'),
        dict(message='action_finished', branch_id='authority', action_id='m1',
             action_kind='model_inference', t_ms=2000, status='succeeded'),
        dict(observation=dict(event='authority_changed', branch_id='cand1',
                              previous_authority='authority'), t_ms=2000),
        dict(message='phase_timing', phase='policy_evaluation', decision='admit.check',
             started_at_ms=100, ended_at_ms=150, chance_id='ch1'),
        dict(message='action_started', branch_id='cand1', action_id='t2',
             action_kind='tool_execution', t_ms=2000, name='bash',
             arguments={'command': 'cat a.py > b.py'}),
        dict(message='action_finished', branch_id='cand1', action_id='t2',
             action_kind='tool_execution', t_ms=5000, status='succeeded'),
        dict(message='task_completed', branch_id='cand1', t_ms=5000, status='succeeded'),
    ]


class FactTableTest(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)

    def test_extract_fact_table_versioned_rows_and_cross_step_chance(self):
        run_dir = write_run(self.root, 'run1', basic_events())
        table = analysis.extract_run_fact_table(run_dir, 'run1', 'inst-a')
        self.assertEqual(table['fact_version'], analysis.FACT_TABLE_VERSION)
        rows = table['rows']
        self.assertEqual(len(rows), 3)
        for row in rows:
            self.assertEqual(row['fact_version'], '1.0')
            self.assertEqual(row['run_id'], 'run1')
            self.assertEqual(row['instance'], 'inst-a')
            self.assertIn('why_not_benefited', row)
        by_id = {row['action_id']: row for row in rows}
        self.assertEqual(by_id['m1']['action_type'], 'model_inference')
        self.assertEqual(by_id['c1']['action_type'], 'test_build_tool')
        self.assertEqual(by_id['c1']['chance']['chance_id'], 'ch1')
        self.assertEqual(by_id['c1']['chance']['link_type'], 'prior_step')
        self.assertEqual(by_id['c1']['chance']['winning_branch'], 'cand1')
        self.assertAlmostEqual(by_id['c1']['chance']['overlap_window_seconds'], 2.0)
        self.assertTrue(by_id['c1']['benefited'])
        self.assertAlmostEqual(by_id['c1']['saved_seconds'], 0.95)
        self.assertGreater(by_id['c1']['benefit_ratio'], 0.0)
        self.assertEqual(by_id['c1']['break_stage'], 'benefited')
        self.assertEqual(by_id['t2']['action_type'], 'write_tool')
        self.assertFalse(by_id['t2']['benefited'])
        self.assertEqual(by_id['t2']['break_stage'], 'no_chance')
        self.assertEqual(by_id['t2']['why_not_benefited'], '')
        self.assertEqual(by_id['t2']['chance']['link_type'], 'none')
        self.assertEqual(by_id['c1']['critical_path_seconds'], 0.0)
        self.assertEqual(by_id['t2']['critical_path_seconds'], 3.0)
        self.assertAlmostEqual(by_id['c1']['authority_wait_seconds'], 0.0)
        self.assertAlmostEqual(by_id['c1']['saved_seconds'], 0.95)
        self.assertAlmostEqual(by_id['c1']['duration_seconds'], 0.95)
        self.assertAlmostEqual(by_id['c1']['benefit_ratio'], 1.0)
        self.assertIn('model_tool_alternation', table['timeline_summary'])
        self.assertIn('no_chance_gaps', table['timeline_summary'])
        self.assertIn('long_serial_intervals', table['timeline_summary'])
        self.assertEqual(table['time_shares']['relative_to_tool']['saved_tool_seconds'], 0.95)
        self.assertAlmostEqual(table['time_shares']['relative_to_tool']['denominator_seconds'], 3.95)
        self.assertAlmostEqual(table['time_shares']['relative_to_total']['denominator_seconds'], 5.0)
        self.assertIsNotNone(table['time_shares']['relative_to_tool']['overlap_window_utilization'])

    def test_break_stages_and_evidence_and_repeated_command(self):
        events = [
            dict(message='task_started', t_ms=0),
            dict(message='action_started', branch_id='authority', action_id='m1',
                 action_kind='model_inference', t_ms=0, arguments={'model': 'mock'}),
            dict(message='action_finished', branch_id='authority', action_id='m1',
                 action_kind='model_inference', t_ms=1000, status='succeeded'),
            dict(message='action_started', branch_id='authority', action_id='t1',
                 action_kind='tool_execution', t_ms=1000, name='bash',
                 arguments={'command': 'pytest tests/a.py'}),
            dict(message='action_finished', branch_id='authority', action_id='t1',
                 action_kind='tool_execution', t_ms=3000, status='failed'),
            dict(message='action_started', branch_id='authority', action_id='t2',
                 action_kind='tool_execution', t_ms=3200, name='bash',
                 arguments={'command': 'pytest tests/a.py'}),
            dict(message='action_finished', branch_id='authority', action_id='t2',
                 action_kind='tool_execution', t_ms=5200, status='succeeded'),
            dict(message='action_started', branch_id='authority', action_id='t3',
                 action_kind='tool_execution', t_ms=5200, name='bash',
                 arguments={'command': 'grep README.md'}),
            dict(message='action_finished', branch_id='authority', action_id='t3',
                 action_kind='tool_execution', t_ms=12000, status='succeeded'),
            dict(message='action_started', branch_id='authority', action_id='t4',
                 action_kind='tool_execution', t_ms=12000, name='bash',
                 arguments={'command': 'cat tests/a.py'}),
            dict(message='action_finished', branch_id='authority', action_id='t4',
                 action_kind='tool_execution', t_ms=12500, status='succeeded'),
            dict(message='task_completed', branch_id='authority', t_ms=12500, status='succeeded'),
        ]
        run_dir = write_run(self.root, 'stages', events)
        table = analysis.extract_run_fact_table(run_dir, 'stages', 'inst')
        by_id = {row['action_id']: row for row in table['rows']}
        self.assertTrue(by_id['t2']['extra_authority_action_suspected'])
        self.assertEqual(by_id['t1']['info_ready_timing'], 'unknown')
        self.assertEqual(by_id['t3']['info_ready_timing'], 'unknown')
        self.assertEqual(by_id['t4']['info_ready_timing'], 'prior_step')
        self.assertTrue(table['timeline_summary']['long_serial_intervals'])

        # Evidence-driven discard/admit cues and overhead offset.
        def discard_events(with_admit=False):
            events = [
                dict(message='task_started', t_ms=0),
                dict(message='action_started', branch_id='authority', action_id='m1',
                     action_kind='model_inference', t_ms=0, arguments={'model': 'mock'}),
                dict(observation=dict(event='branch_created', branch_id='cand1',
                                      parent_branch_id='authority', chance_id='ch-discard',
                                      speculation_kind='tool_execution',
                                      speculation_started_at_ms=200), t_ms=200),
                dict(message='action_started', branch_id='cand1', action_id='c1',
                     action_kind='tool_execution', t_ms=300, name='bash',
                     arguments={'command': 'pytest -q'}),
                dict(message='action_finished', branch_id='cand1', action_id='c1',
                     action_kind='tool_execution', t_ms=1300, status='succeeded'),
                dict(observation=dict(event='settlement', branch_id='cand1',
                                      disposition='Discard', time_ms={'measured': 1000}), t_ms=1400),
                dict(message='action_started', branch_id='authority', action_id='t1',
                     action_kind='tool_execution', t_ms=1500, name='bash',
                     arguments={'command': 'pytest -q'}),
                dict(message='action_finished', branch_id='authority', action_id='t1',
                     action_kind='tool_execution', t_ms=2500, status='succeeded'),
                dict(message='action_finished', branch_id='authority', action_id='m1',
                     action_kind='model_inference', t_ms=2600, status='succeeded'),
                dict(message='task_completed', branch_id='authority', t_ms=2600, status='succeeded'),
            ]
            answers = [['final_disposition', [dict(branch_id='cand1', intent={'Discard': {}})]]]
            if with_admit:
                answers.insert(0, ['admit', [dict(branch_id='cand1', intent={'Reject': {}})]])
            records = [dict(record_id='r1', bundle='b', at_ms=100, settlement=dict(
                request=dict(branch_id='cand1', arguments={'command': 'pytest -q'}),
                candidates=[dict(branch='cand1', rule='test_ahead')],
                status=dict(answers=answers),
            ))]
            return events, records

        events, records = discard_events()
        run_dir = write_run(self.root, 'discard', events, records)
        table = analysis.extract_run_fact_table(run_dir, 'discard', 'inst')
        t1 = next(row for row in table['rows'] if row['action_id'] == 't1')
        self.assertEqual(t1['chance']['disposition'], 'Discard')
        self.assertEqual(t1['break_stage'], 'disposed_discard')
        events, records = discard_events(with_admit=True)
        run_dir = write_run(self.root, 'admit-rejected', events, records)
        table = analysis.extract_run_fact_table(run_dir, 'admit-rejected', 'inst')
        t1 = next(row for row in table['rows'] if row['action_id'] == 't1')
        self.assertEqual(t1['break_stage'], 'admit_rejected')

    def test_overhead_offset_marks_not_benefited(self):
        events = [
            dict(message='task_started', t_ms=0),
            dict(message='action_started', branch_id='authority', action_id='m1',
                 action_kind='model_inference', t_ms=0, arguments={'model': 'mock'}),
            dict(observation=dict(event='chance_created', chance_id='ch1',
                                  parent_branch_id='authority', tool_name='bash',
                                  speculation_started_at_ms=100), t_ms=100),
            dict(observation=dict(event='branch_created', branch_id='cand1',
                                  parent_branch_id='authority', chance_id='ch1',
                                  speculation_kind='tool_execution',
                                  speculation_started_at_ms=100), t_ms=100),
            dict(message='action_started', branch_id='cand1', action_id='c1',
                 action_kind='tool_execution', t_ms=200, name='bash',
                 arguments={'command': 'pytest'}),
            dict(message='action_finished', branch_id='cand1', action_id='c1',
                 action_kind='tool_execution', t_ms=700, status='succeeded'),
            dict(message='action_finished', branch_id='authority', action_id='m1',
                 action_kind='model_inference', t_ms=1000, status='succeeded'),
            dict(observation=dict(event='authority_changed', branch_id='cand1',
                                  previous_authority='authority'), t_ms=1000),
            dict(message='phase_timing', phase='policy_evaluation', decision='dispose',
                 started_at_ms=0, ended_at_ms=900, chance_id='ch1'),
            dict(message='task_completed', branch_id='cand1', t_ms=1000, status='succeeded'),
        ]
        run_dir = write_run(self.root, 'overhead', events)
        table = analysis.extract_run_fact_table(run_dir, 'overhead', 'inst')
        c1 = next(row for row in table['rows'] if row['action_id'] == 'c1')
        self.assertFalse(c1['benefited'])
        self.assertEqual(c1['break_stage'], 'overhead_offset')
        self.assertEqual(c1['benefit_ratio'], 0.0)


class FactAccountingRegressionTest(unittest.TestCase):
    def test_promote_benefit_ratio_and_critical_path_match_shares(self):
        with tempfile.TemporaryDirectory() as temp:
            events = [
                dict(message='task_started', t_ms=0),
                dict(message='action_started', branch_id='candidate', action_id='c1',
                     action_kind='tool_execution', t_ms=100, name='bash',
                     arguments={'command': 'pytest -q'}),
                dict(observation=dict(event='authority_changed', branch_id='candidate',
                                      previous_authority='authority'), t_ms=400),
                dict(message='action_finished', branch_id='candidate', action_id='c1',
                     action_kind='tool_execution', t_ms=1300, status='succeeded'),
                dict(message='task_completed', branch_id='candidate', t_ms=1300,
                     status='succeeded'),
            ]
            run_dir = write_run(Path(temp), 'promote', events)
            table = analysis.extract_run_fact_table(run_dir, 'promote', 'inst')
            row = table['rows'][0]
            self.assertAlmostEqual(row['authority_wait_seconds'], 0.9)
            self.assertAlmostEqual(row['saved_seconds'], 0.3)
            self.assertAlmostEqual(row['duration_seconds'], 1.2)
            self.assertAlmostEqual(row['benefit_ratio'], 0.25)
            self.assertAlmostEqual(row['critical_path_seconds'], 0.9)
            tool_share = table['time_shares']['relative_to_tool']
            self.assertAlmostEqual(tool_share['denominator_seconds'], 1.2)
            self.assertAlmostEqual(tool_share['saved_ratio'], row['benefit_ratio'])

    def test_reuse_target_saved_uses_source_minus_target_and_excludes_from_critical_path(self):
        with tempfile.TemporaryDirectory() as temp:
            events = [
                dict(message='task_started', t_ms=0),
                dict(message='action_started', branch_id='authority', action_id='s1',
                     action_kind='tool_execution', t_ms=0, name='bash',
                     arguments={'command': 'pytest -q'}),
                dict(message='action_finished', branch_id='authority', action_id='s1',
                     action_kind='tool_execution', t_ms=2000, status='succeeded'),
                dict(message='action_started', branch_id='authority', action_id='t1',
                     action_kind='tool_execution', t_ms=2000, name='bash',
                     arguments={'command': 'pytest -q'}),
                dict(message='action_finished', branch_id='authority', action_id='t1',
                     action_kind='tool_execution', t_ms=2010, status='succeeded'),
                dict(message='task_completed', branch_id='authority', t_ms=2010,
                     status='succeeded'),
            ]
            records = [dict(record_id='r1', bundle='b', at_ms=2000, settlement=dict(
                request=dict(branch_id='authority', arguments={'command': 'pytest -q'}),
                candidates=[],
                status=dict(answers=[['final_disposition', [dict(
                    branch_id='authority',
                    intent={'Reuse': {'reuse': [{'source_action_id': 's1',
                                                 'target_action_id': 't1'}]}})] ]])
            ))]
            run_dir = write_run(Path(temp), 'reuse', events, records)
            table = analysis.extract_run_fact_table(run_dir, 'reuse', 'inst')
            target = next(row for row in table['rows'] if row['action_id'] == 't1')
            self.assertAlmostEqual(target['authority_wait_seconds'], 0.01)
            self.assertAlmostEqual(target['saved_seconds'], 1.99)
            self.assertAlmostEqual(target['duration_seconds'], 2.0)
            self.assertAlmostEqual(target['benefit_ratio'], 1.99 / 2.0, places=5)
            self.assertAlmostEqual(target['critical_path_seconds'], 0.01)
            shares = table['time_shares']
            self.assertAlmostEqual(shares['relative_to_tool']['saved_tool_seconds'], 1.99)
            self.assertAlmostEqual(shares['relative_to_tool']['authority_tool_seconds'], 2.01)
            self.assertAlmostEqual(shares['relative_to_tool']['denominator_seconds'], 4.0)
            self.assertAlmostEqual(shares['relative_to_total']['denominator_seconds'], 2.01)


class TimeShareTest(unittest.TestCase):
    def test_three_denominators_are_explicit(self):
        rows = [
            dict(action_kind='model_inference', action_type='model_inference',
                 duration_seconds=4.0, saved_seconds=0.0, critical_path_seconds=4.0,
                 chance=dict(overlap_window_seconds=0.0)),
            dict(action_kind='tool_execution', action_type='test_build_tool',
                 duration_seconds=6.0, saved_seconds=2.0, critical_path_seconds=6.0,
                 chance=dict(overlap_window_seconds=3.0)),
            dict(action_kind='tool_execution', action_type='write_tool',
                 duration_seconds=2.0, saved_seconds=0.0, critical_path_seconds=2.0,
                 chance=dict(overlap_window_seconds=1.0)),
        ]
        shares = analysis.compute_time_shares(rows)
        self.assertAlmostEqual(shares['relative_to_tool']['denominator_seconds'], 8.0)
        self.assertAlmostEqual(shares['relative_to_tool']['saved_ratio'], 0.25)
        self.assertAlmostEqual(shares['relative_to_tool']['overlap_window_seconds'], 4.0)
        self.assertAlmostEqual(shares['relative_to_tool']['overlap_window_utilization'], 0.5)
        self.assertAlmostEqual(shares['relative_to_model']['denominator_seconds'], 4.0)
        self.assertAlmostEqual(shares['relative_to_total']['denominator_seconds'], 12.0)
        self.assertAlmostEqual(shares['relative_to_total']['saved_ratio'], 2.0 / 12.0, places=5)


class ClaimEvaluationTest(unittest.TestCase):
    def setUp(self):
        self.rows = [
            dict(fact_version='1.0', run_id='r1', instance='i1', action_id='a1', seq_index=0,
                 action_kind='tool_execution', action_type='test_build_tool', tool_name='bash',
                 command='pytest -q', duration_seconds=4.0, saved_seconds=0.0, benefited=False,
                 break_stage='no_chance', chance=dict(chance_id=None, link_type='none',
                                                      overlap_window_seconds=2.0)),
            dict(fact_version='1.0', run_id='r1', instance='i1', action_id='a2', seq_index=1,
                 action_kind='tool_execution', action_type='write_tool', tool_name='bash',
                 command='cat a > b', duration_seconds=6.0, saved_seconds=0.0, benefited=False,
                 break_stage='no_chance', chance=dict(chance_id=None, link_type='none',
                                                      overlap_window_seconds=1.0)),
            dict(fact_version='1.0', run_id='r1', instance='i1', action_id='a3', seq_index=2,
                 action_kind='tool_execution', action_type='test_build_tool', tool_name='bash',
                 command='pytest tests/a.py', duration_seconds=2.0, saved_seconds=1.0, benefited=True,
                 break_stage='benefited', chance=dict(chance_id='ch1', link_type='prior_step',
                                                      overlap_window_seconds=1.5)),
        ]

    def test_claim_realistic_vs_unconstrained_and_ratios(self):
        claim = dict(
            target_filter=dict(action_type='test_build_tool', benefited=False,
                               min_duration_seconds=1.0),
            decision_surface='speculation window',
            expected_transition='mask pytest',
            non_regression_scope=dict(benefited=True),
        )
        result = analysis.evaluate_claim(claim, self.rows, analysis_cfg=dict(
            min_global_gain_ratio=0.01, min_potential_saved_seconds=0.1))
        self.assertFalse(result['rejected'])
        self.assertEqual(result['matched_count'], 1)
        self.assertAlmostEqual(result['unconstrained_saved_seconds'], 4.0)
        self.assertAlmostEqual(result['realistic_saved_seconds'], 2.0)
        self.assertIn('relative_to_tool', result['potential_gain_ratios'])
        self.assertIn('relative_to_model', result['potential_gain_ratios'])
        self.assertIn('relative_to_total', result['potential_gain_ratios'])

    def test_low_gain_and_zero_match_rejection_and_legacy_mode(self):
        claim = dict(target_filter=dict(action_type='other_tool'), non_regression_scope={})
        rejected = analysis.evaluate_claim(claim, self.rows, analysis_cfg={})
        self.assertTrue(rejected['rejected'])
        self.assertEqual(rejected['rejection_reason'], 'claim_rejected_low_gain')
        self.assertEqual(rejected['matched_count'], 0)

        threshold_claim = dict(target_filter=dict(action_type='test_build_tool',
                                                   benefited=False),
                               non_regression_scope={})
        low = analysis.evaluate_claim(threshold_claim, self.rows, analysis_cfg=dict(
            min_global_gain_ratio=0.99, min_potential_saved_seconds=10.0))
        self.assertTrue(low['rejected'])
        self.assertEqual(low['rejection_reason'], 'claim_rejected_low_gain')

        legacy = analysis.evaluate_claim(None, self.rows, analysis_cfg={})
        self.assertFalse(legacy['rejected'])
        strict = analysis.evaluate_claim(None, self.rows, analysis_cfg=dict(require_claim=True))
        self.assertTrue(strict['rejected'])
        self.assertEqual(strict['rejection_reason'], 'claim_missing')

    def test_single_step_eval_hook_writes_bounded_preview(self):
        script = Path(self.temp_dir()) / 'predictor.py'
        script.write_text(textwrap.dedent('''\
            import json, sys
            payload = json.loads(sys.stdin.read())
            print(json.dumps({"action_id": payload["action_id"],
                              "ideal": "could mask if predicted"}))
        '''))
        claim = dict(target_filter=dict(action_type='test_build_tool', benefited=False),
                     non_regression_scope={})
        out = Path(self.temp_dir()) / 'single_step_eval.json'
        result = analysis.evaluate_claim(claim, self.rows, analysis_cfg=dict(
            min_global_gain_ratio=0.0, min_potential_saved_seconds=0.0,
            single_step_eval=dict(enabled=True, command=[sys.executable, str(script)],
                                  max_samples=1)), output_path=out)
        self.assertTrue(out.is_file())
        document = json.loads(out.read_text())
        self.assertTrue(document['single_step_ideal_upper_bound'])
        self.assertEqual(len(document['samples']), 1)
        self.assertEqual(result['single_step_eval']['samples'][0]['prediction']['action_id'], 'a1')

    def temp_dir(self):
        if not hasattr(self, '_temp'):
            self._temp = tempfile.TemporaryDirectory()
            self.addCleanup(self._temp.cleanup)
        return self._temp.name

    def test_select_counterexamples_targeted(self):
        claim = dict(
            target_filter=dict(action_type='test_build_tool', benefited=False,
                               min_duration_seconds=4.0, command_regex='pytest.*'),
            non_regression_scope=dict(benefited=True),
        )
        selected = analysis.select_counterexamples(claim, self.rows)
        self.assertEqual(selected['counts']['contradicting'], 1)
        self.assertEqual(selected['contradicting_samples'][0]['action_id'], 'a1')
        self.assertGreaterEqual(selected['counts']['boundary_risk'], 1)
        reasons = {row['boundary_reason'] for row in selected['boundary_risk_samples']}
        self.assertTrue(reasons)


class BidirectionalDeviationTest(unittest.TestCase):
    def test_classification_attribution_distribution_and_flags(self):
        plan = dict(claim=dict(target_filter=dict(action_type='test_build_tool')))
        rows = [
            dict(fact_version='1.0', run_id='r1', instance='i1', action_id='a1', seq_index=0,
                 action_kind='tool_execution', action_type='test_build_tool',
                 duration_seconds=4.0, saved_seconds=1.0, benefited=True,
                 chance=dict(overlap_window_seconds=3.0)),
            dict(fact_version='1.0', run_id='r1', instance='i1', action_id='a2', seq_index=1,
                 action_kind='tool_execution', action_type='write_tool',
                 duration_seconds=2.0, saved_seconds=2.0, benefited=True,
                 chance=dict(overlap_window_seconds=1.0)),
        ]
        history = [
            dict(fact_version='1.0', run_id='old', instance='i1', action_id='a0', seq_index=0,
                 action_kind='tool_execution', action_type='test_build_tool',
                 duration_seconds=1.0, saved_seconds=0.0, benefited=False,
                 chance=dict(overlap_window_seconds=1.0)),
            dict(fact_version='1.0', run_id='old', instance='i1', action_id='a0b', seq_index=1,
                 action_kind='tool_execution', action_type='write_tool',
                 duration_seconds=9.0, saved_seconds=0.0, benefited=False,
                 chance=dict(overlap_window_seconds=1.0)),
        ]
        deviation = dict(comparison=dict(expected=0.2, actual=0.5, direction='higher_is_better'))
        result = analysis.compute_bidirectional_deviation(plan, deviation, rows, history)
        self.assertEqual(result['classification'], 'overperformed')
        attribution = result['attribution_consistency']
        self.assertAlmostEqual(attribution['target_saved_seconds'], 1.0)
        self.assertAlmostEqual(attribution['unrelated_saved_seconds'], 2.0)
        self.assertAlmostEqual(attribution['target_saved_share'], 1.0 / 3.0, places=5)
        self.assertTrue(result['distribution_shift']['significant_shift'])
        self.assertEqual(result['cross_task_replication']['tasks_total'], 1)
        flags = set(result['coincidence_flags'])
        self.assertIn('unrelated_step_gain', flags)
        self.assertIn('single_task_only', flags)
        self.assertIn('tool_overlap_verified', flags)
        self.assertIn('distribution_shift_tailwind', flags)

        # fact version mismatch and underperformance classification.
        bad_rows = [dict(rows[0], fact_version='0.9')]
        under = analysis.compute_bidirectional_deviation(
            plan, dict(comparison=dict(expected=0.8, actual=0.2,
                                       direction='higher_is_better')),
            bad_rows, history)
        self.assertEqual(under['classification'], 'underperformed')
        self.assertIn('fact_version_mismatch', under['coincidence_flags'])


class BidirectionalFilterRegressionTest(unittest.TestCase):
    def test_result_state_keys_are_stripped_when_attributing_next_round(self):
        plan = dict(claim=dict(target_filter=dict(
            action_type='test_build_tool', break_stage='no_chance', benefited=False,
            min_duration_seconds=1.0)))
        rows = [
            dict(fact_version='1.0', run_id='r1', instance='i1', action_id='a1', seq_index=0,
                 action_kind='tool_execution', action_type='test_build_tool',
                 duration_seconds=2.0, saved_seconds=2.0, benefited=True,
                 break_stage='benefited', chance=dict(overlap_window_seconds=2.0)),
            dict(fact_version='1.0', run_id='r2', instance='i2', action_id='a2', seq_index=0,
                 action_kind='tool_execution', action_type='test_build_tool',
                 duration_seconds=2.0, saved_seconds=1.0, benefited=True,
                 break_stage='benefited', chance=dict(overlap_window_seconds=2.0)),
            dict(fact_version='1.0', run_id='r1', instance='i1', action_id='a3', seq_index=1,
                 action_kind='tool_execution', action_type='write_tool',
                 duration_seconds=2.0, saved_seconds=1.0, benefited=True,
                 break_stage='benefited', chance=dict(overlap_window_seconds=2.0)),
        ]
        history = [dict(fact_version='1.0', run_id='old', instance='i1', action_id='a0',
                        seq_index=0, action_kind='tool_execution', action_type='test_build_tool',
                        duration_seconds=8.0, saved_seconds=0.0, benefited=False,
                        break_stage='no_chance', chance=dict(overlap_window_seconds=2.0))]
        result = analysis.compute_bidirectional_deviation(
            plan, dict(comparison=dict(expected=0.5, actual=0.5,
                                       direction='higher_is_better')),
            rows, history)
        attribution = result['attribution_consistency']
        self.assertAlmostEqual(attribution['target_saved_seconds'], 3.0)
        self.assertAlmostEqual(attribution['unrelated_saved_seconds'], 1.0)
        self.assertAlmostEqual(attribution['target_saved_share'], 0.75)
        self.assertNotIn('unrelated_step_gain', result['coincidence_flags'])
        replication = result['cross_task_replication']
        self.assertEqual(replication['tasks_total'], 2)
        self.assertEqual(replication['tasks_with_target_benefit'], 2)
        self.assertTrue(replication['replicated'])


class FormalVerifyTest(unittest.TestCase):
    def test_real_z3_and_hypothesis_pass_valid_claim(self):
        claim = dict(
            target_filter=dict(action_type='read_tool', benefited=False,
                               command_regex=r'^pytest$'),
            decision_surface='read-only verification reuse',
            expected_transition='reuse without writes',
            non_regression_scope=dict(benefited=True),
        )
        result = formal_verify.verify_claim(claim, rows=[])
        self.assertTrue(result['passed'])
        self.assertEqual(result['status'], 'passed')
        self.assertIn('pure_tool_no_authority_notification_or_workspace_write',
                      result['checked_properties'])
        self.assertIn('single_winner_no_two_promotions_same_chance',
                      result['checked_properties'])
        self.assertIn('inline_python_verification_rejects_writes',
                      result['checked_properties'])
        self.assertEqual(result['results']['z3']['status'], 'passed')
        self.assertEqual(result['results']['hypothesis']['status'], 'passed')

    def test_z3_conflict_returns_model_counterexample(self):
        claim = dict(
            target_filter=dict(action_type='write_tool'),
            decision_surface='x',
            expected_transition='x',
            non_regression_scope=dict(action_type='write_tool'),
        )
        result = formal_verify.verify_claim(claim, rows=[])
        self.assertFalse(result['passed'])
        self.assertEqual(result['status'], 'failed')
        z3_cex = [c for c in result['counterexamples']
                  if isinstance(c, dict) and c.get('solver') == 'z3']
        self.assertTrue(z3_cex)
        self.assertEqual(z3_cex[0]['solver_result'], 'sat')
        self.assertEqual(z3_cex[0]['reason'], 'non_regression_conflict')
        self.assertEqual(z3_cex[0]['model']['action_type'], 'write_tool')
        self.assertTrue(z3_cex[0]['model']['in_non_regression_scope'])

    def test_z3_readonly_write_side_effect_and_invariant_violation(self):
        claim = dict(
            target_filter=dict(action_kind='tool_execution', read_only=True),
            decision_surface='read only', expected_transition='x', non_regression_scope={},
        )
        result = formal_verify.verify_claim(claim, rows=[])
        self.assertFalse(result['passed'])
        reasons = [c.get('reason') for c in result['counterexamples'] if isinstance(c, dict)]
        self.assertIn('write_side_effect_allowed', reasons)
        import z3
        invariant = formal_verify.z3_policy_invariants(z3, enforce_single_winner=False)
        self.assertFalse(invariant['passed'])
        self.assertTrue(any(c['reason'] == 'multiple_promotions_same_chance_allowed'
                            for c in invariant['counterexamples']))
        pure = formal_verify.z3_policy_invariants(z3, enforce_pure_tool=False)
        self.assertFalse(pure['passed'])
        self.assertTrue(any(c['reason'] == 'pure_tool_interference_allowed'
                            for c in pure['counterexamples']))

    def test_hypothesis_returns_minimal_regex_counterexample(self):
        bad_claim = dict(
            target_filter=dict(action_type='read_tool', command_regex='.*'),
            decision_surface='read only', expected_transition='x', non_regression_scope={},
        )
        result = formal_verify.verify_claim(bad_claim, rows=[])
        self.assertFalse(result['passed'])
        self.assertEqual(result['status'], 'failed')
        hyp_cex = [c for c in result['counterexamples'] if isinstance(c, str)]
        self.assertTrue(hyp_cex)
        self.assertTrue(any('>' in c for c in hyp_cex), hyp_cex)
        self.assertTrue(any(c == '>' for c in hyp_cex), hyp_cex)
        self.assertEqual(result['results']['hypothesis']['status'], 'failed')

    def test_z3_reads_real_policy_source_facts_and_detects_injections(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        policy_dir = Path(temp.name)
        policy_file = policy_dir / 'policy.py'
        policy_file.write_text(textwrap.dedent('''\
            def dispose(candidates, winner):
                return {c.branch_id: Promote() if c.branch_id == winner else Discard()
                        for c in candidates}
        '''))
        cfg = dict(formal_verification=dict(z3=True, hypothesis=False, external_verifiers=[]))
        clean = formal_verify.verify_claim(None, rows=[], analysis_cfg=cfg,
                                           policy='tool_only', policy_dir=policy_dir)
        self.assertTrue(clean['passed'], clean)
        self.assertFalse(clean['results']['z3']['facts']['notification_injected'])
        self.assertTrue(clean['results']['z3']['pure_tool_mode'])

        policy_file.write_text(textwrap.dedent('''\
            def dispose(candidates, winner):
                return {c.branch_id: Promote(notification="hello")
                        if c.branch_id == winner else Discard()
                        for c in candidates}
        '''))
        injected = formal_verify.verify_claim(None, rows=[], analysis_cfg=cfg,
                                              policy='tool_only', policy_dir=policy_dir)
        self.assertFalse(injected['passed'])
        self.assertEqual(injected['status'], 'failed')
        cex = injected['results']['z3']['counterexamples'][0]
        self.assertEqual(cex['reason'], 'policy_notification_injection')
        self.assertEqual(cex['file'], str(policy_file))
        self.assertEqual(cex['symbol'], 'dispose')
        self.assertTrue(cex['model']['allow_notification'])
        self.assertTrue(cex['facts']['notification_injected'])

        policy_file.write_text(textwrap.dedent('''\
            from pathlib import Path

            def dispose(candidates):
                Path("out.txt").write_text("bad")
                return {}
        '''))
        write_injected = formal_verify.verify_claim(None, rows=[], analysis_cfg=cfg,
                                                    policy='tool_only', policy_dir=policy_dir)
        self.assertFalse(write_injected['passed'])
        write_cex = write_injected['results']['z3']['counterexamples'][0]
        self.assertEqual(write_cex['reason'], 'policy_workspace_write_intent')
        self.assertEqual(write_cex['symbol'], 'dispose')
        self.assertEqual(write_cex['file'], str(policy_file))

        policy_file.write_text(textwrap.dedent('''\
            def dispose(a, b):
                return {a: Promote(), b: Promote()}
        '''))
        multi = formal_verify.verify_claim(None, rows=[], analysis_cfg=cfg,
                                           policy='tool_only', policy_dir=policy_dir)
        self.assertFalse(multi['passed'])
        multi_cex = multi['results']['z3']['counterexamples'][0]
        self.assertEqual(multi_cex['reason'], 'multiple_promotions_same_chance_allowed')
        self.assertEqual(multi_cex['symbol'], 'dispose')

    def test_unavailable_formal_checker_fails_explicitly(self):
        with patch.object(formal_verify, '_load_z3', side_effect=ImportError('no z3')):
            result = formal_verify.verify_claim(None, rows=[])
        self.assertFalse(result['passed'])
        self.assertEqual(result['status'], 'unavailable')
        self.assertTrue(any('z3' in item for item in result['unavailable']))
        with patch.object(formal_verify, '_load_hypothesis', side_effect=ImportError('no hyp')):
            result = formal_verify.verify_claim(None, rows=[])
        self.assertFalse(result['passed'])
        self.assertEqual(result['status'], 'unavailable')
        self.assertTrue(any('hypothesis' in item for item in result['unavailable']))

    def test_external_verifier_protocol(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        root = Path(temp.name)
        passing = root / 'pass.py'
        passing.write_text(textwrap.dedent('''\
            import json, sys
            payload = json.loads(sys.stdin.read())
            print(json.dumps({"passed": True, "tool": "external-pass",
                              "checked_properties": ["custom_" + payload["policy"]],
                              "counterexamples": []}))
        '''))
        failing = root / 'fail.py'
        failing.write_text(textwrap.dedent('''\
            import json, sys
            json.loads(sys.stdin.read())
            print(json.dumps({"passed": False, "tool": "external-fail",
                              "checked_properties": ["custom_rule"],
                              "counterexamples": ["bad assignment"]}))
        '''))
        ok_cfg = dict(formal_verification=dict(
            z3=False, hypothesis=False,
            external_verifiers=[dict(name='pass', command=[sys.executable, str(passing)])]))
        ok = formal_verify.verify_claim(None, rows=[], analysis_cfg=ok_cfg)
        self.assertTrue(ok['passed'])
        self.assertEqual(ok['status'], 'passed')
        self.assertIn('custom_coding', ok['checked_properties'])

        bad_cfg = dict(formal_verification=dict(
            z3=False, hypothesis=False,
            external_verifiers=[dict(name='fail', command=[sys.executable, str(failing)])]))
        bad = formal_verify.verify_claim(None, rows=[], analysis_cfg=bad_cfg)
        self.assertFalse(bad['passed'])
        self.assertEqual(bad['status'], 'failed')
        self.assertIn('bad assignment', bad['counterexamples'])


if __name__ == '__main__':
    unittest.main()
