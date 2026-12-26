from contextlib import redirect_stdout
from io import StringIO
import json
from pathlib import Path
from types import SimpleNamespace
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

import yaml

sys.path.insert(0, str(Path(__file__).resolve().parents[1]/'scripts'))
import board
import corpus
import loop
import run_live
import verify

STANDARDS = yaml.safe_load((corpus.HERE/'standards/v1.yaml').read_text())


class PolicyLoopTest(unittest.TestCase):
    def cli(self, state, *args):
        stdout = StringIO()
        with patch.object(corpus, 'STATE', state), patch.object(sys, 'argv', ['loop.py', *args]), redirect_stdout(stdout):
            code = loop.main()
        return code, json.loads(stdout.getvalue())

    def test_run_live_parses_selected_and_default_policy(self):
        argv = ['run-live', '--remote', '193', 'a__b-1']
        self.assertEqual(loop.parser().parse_args(argv).policy, 'coding')
        selected = loop.parser().parse_args([*argv, '--policy', 'serial-baseline'])
        self.assertEqual(selected.policy, 'serial-baseline')
        self.assertIsNone(selected.policy_dir)

    def test_task_status_detects_terminal_run_status_errors(self):
        stopped = dict(event='run_status', running=False, connected=False, notice='Stopped',
                       error='Agent execution/shutdown: Agent cleanup failed')
        with tempfile.TemporaryDirectory() as temp:
            path = Path(temp)/'events.jsonl'
            for observation, expected in (
                (stopped, 'failed'),
                (dict(stopped, connected=True, notice='Task ended'), 'failed'),
                (dict(stopped, notice=None), 'failed'),
                (dict(stopped, running=True), None),
                (dict(stopped, running=None), None),
                (dict(stopped, connected=True, notice='Ready'), None),
                (dict(stopped, error=None), None),
            ):
                with self.subTest(observation=observation):
                    path.write_text(json.dumps(dict(message='observation', observation=observation))+'\n')
                    self.assertEqual(run_live.task_status(path), expected)

    def test_task_status_preserves_failure_reason_detail(self):
        with tempfile.TemporaryDirectory() as temp:
            path = Path(temp)/'events.jsonl'
            path.write_text(json.dumps(dict(message='turn_failed', branch_id='authority',
                                            reason='fast failure: provider unavailable'))+'\n')
            self.assertEqual(run_live.task_status(path), 'failed')
            self.assertEqual(run_live.task_status_detail(path),
                             ('failed', 'fast failure: provider unavailable'))

    def test_corpus_events_records_failure_reason(self):
        cases = (
            (dict(message='turn_failed', branch_id='authority', reason='turn exploded'), 'turn exploded'),
            (dict(message='materialization_failed', branch_id='authority', error='write failed'), 'write failed'),
            (dict(message='observation', observation=dict(event='run_status', error='run stopped')), 'run stopped'),
        )
        with tempfile.TemporaryDirectory() as temp:
            for event, expected in cases:
                path = Path(temp)/'events.jsonl'
                path.write_text(json.dumps(event)+'\n')
                self.assertEqual(corpus.events(Path(temp))['failure_reason'], expected)
            path.write_text(json.dumps(dict(message='task_completed', status='succeeded'))+'\n')
            self.assertIsNone(corpus.events(Path(temp))['failure_reason'])

        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp).resolve()
            instance = root/'bench/example'
            out = root/'out'
            workspace = out/'workspace'
            source = instance/'repo'
            source.mkdir(parents=True)
            git = ['git', '-C', str(source)]
            subprocess.run([*git, 'init', '--quiet', '--template='], check=True)
            (source/'tracked.so').write_text('checked out')
            subprocess.run([*git, 'add', '--force', 'tracked.so'], check=True)
            subprocess.run([*git, '-c', 'user.name=Test', '-c', 'user.email=test@example.invalid',
                            'commit', '--quiet', '-m', 'base'], check=True)
            base = subprocess.check_output([*git, 'rev-parse', 'HEAD'], text=True).strip()
            (source/'tracked.so').write_bytes(b'dirty')
            (source/'nested').mkdir()
            (source/'nested/generated.so').write_bytes(b'generated')
            (instance/'problem_statement.txt').write_text('Mock issue.')
            policy = root/'assets/policy/coding/policy.yaml'
            policy.parent.mkdir(parents=True)
            policy.write_text('{}')
            args = SimpleNamespace(instance=instance.name, home=root/'home', spec_model='mock',
                                   policy_dir=None, pi_agent_dir=None, skip_acceptance=True)
            meta = instance/'public.json'
            with patch.multiple(run_live, BENCH=instance.parent, ROOT=root, MAIN_REPO=root/'main'):
                corpus.dump(meta, dict(base_commit=base, test_generated_files=['nested/generated.so', 'tracked.so']))
                run_live.prepare(args, out)
                self.assertEqual((workspace/'nested/generated.so').read_bytes(), b'generated')
                self.assertEqual((workspace/'tracked.so').read_text(), 'checked out')
                (source/'outside').symlink_to(root, target_is_directory=True)
                # Track the symlink so that cleaning the checkout does not remove it.
                subprocess.run([*git, 'add', 'outside'], check=True)
                subprocess.run([*git, '-c', 'user.name=Test', '-c', 'user.email=test@example.invalid',
                                'commit', '--quiet', '-m', 'symlink'], check=True)
                base = subprocess.check_output([*git, 'rev-parse', 'HEAD'], text=True).strip()
                for i, path in enumerate(('../escape.so', 'outside/escape.so')):
                    with self.subTest(path=path):
                        corpus.dump(meta, dict(base_commit=base, test_generated_files=[path]))
                        with self.assertRaisesRegex(ValueError, 'escapes workspace checkout'):
                            run_live.prepare(args, root/f'escape-{i}')

    def test_skip_acceptance_writes_unscored_metrics_without_invoking_tests(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            args = SimpleNamespace(instance='example', policy='coding', home=root, model='fake', thinking='high',
                                   spec_model='fake', environment='test', ascout_bin='fake', runtime_socket='fake',
                                   timeout=1, skip_acceptance=True, no_verify=False)
            with (patch.object(run_live, 'prepare', return_value=(root, 'base', root, 'task', {})),
                  patch.object(run_live, 'wait_for', side_effect=[True, True, 'succeeded']),
                  patch.object(run_live, 'request', return_value=b'{"run_id":"run-fake"}'),
                  patch.object(run_live, 'shutdown', return_value=True),
                  patch.object(run_live.subprocess, 'Popen'), patch.object(run_live.subprocess, 'run') as command,
                  redirect_stdout(StringIO())):
                self.assertEqual(run_live.run(args, root), 0)
            self.assertEqual([call.args[0][0] for call in command.call_args_list], ['git', 'git'])
            self.assertIsNone(corpus.load(root/'metrics.json')['acceptance_exit'])
            self.assertIsNone(corpus.load(root/'metrics.json')['error'])
            self.assertFalse((root/'acceptance_exit').exists())
            self.assertFalse((root/'acceptance.log').exists())

    def test_run_records_task_failure_reason_in_metrics(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            args = SimpleNamespace(instance='example', policy='coding', home=root, model='fake', thinking='high',
                                   spec_model='fake', environment='test', ascout_bin='fake', runtime_socket='fake',
                                   timeout=1, skip_acceptance=True, no_verify=False)
            with (patch.object(run_live, 'prepare', return_value=(root, 'base', root, 'task', {})),
                  patch.object(run_live, 'wait_for', side_effect=[True, True, ('failed', 'provider stopped')]),
                  patch.object(run_live, 'request', return_value=b'{"run_id":"run-fake"}'),
                  patch.object(run_live, 'shutdown', return_value=True),
                  patch.object(run_live.subprocess, 'Popen'), patch.object(run_live.subprocess, 'run'),
                  redirect_stdout(StringIO())):
                self.assertEqual(run_live.run(args, root), 1)
            self.assertEqual(corpus.load(root/'metrics.json')['error'], 'provider stopped')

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

    def test_tool_masking_for_pure_and_partial_reuse(self):
        def tool(branch, aid, began, ended):
            action = dict(branch_id=branch, action_id=aid, action_kind='tool_execution')
            return [dict(message='action_started', t_ms=began, **action),
                    dict(message='action_finished', t_ms=ended, **action)]

        reuse = dict(source_action_id='source', target_action_id='target')
        ignored = dict(source_action_id='source', target_action_id='not-applied')
        for remainder in (0, 1000):
            for field in ('sent_reuse_tool_result', 'part'):
                with self.subTest(remainder=remainder, field=field), tempfile.TemporaryDirectory() as temp:
                    run = Path(temp)
                    delivery = (dict(sent_reuse_tool_result=[reuse], part=dict(reuse_tool_result=[ignored]))
                                if field == 'sent_reuse_tool_result' else dict(part=dict(reuse_tool_result=[reuse])))
                    rows = [*tool('candidate', 'source', 0, 4000),
                            *tool('candidate', 'target', 4000, 9000),
                            *tool('authority', 'other', 9000, 11000),
                            dict(disposition='Salvage', sent_reuse_tool_result=[], part=dict(reuse_tool_result=[ignored])),
                            *[dict(disposition='Salvage', **delivery)]*2]
                    if remainder:
                        rows.extend(tool('authority', 'target', 11000, 11000 + remainder))
                    (run/'events.jsonl').write_text(''.join(json.dumps(row)+'\n' for row in rows))
                    timing = corpus.events(run)['timing']
                    self.assertEqual(timing['authority_tool_seconds'], 2 + remainder/1000)
                    self.assertEqual(timing['saved_tool_seconds'], 4 - remainder/1000)
                    self.assertEqual(timing['tool_masking_rate'], (4 - remainder/1000)/6)

    def test_cross_branch_reuse_sums_sources_and_subtracts_remainder_once(self):
        def tool(branch, action, start, end, **fields):
            common = dict(branch_id=branch, action_id=action, action_kind='tool_execution')
            return [dict(common, message='action_started', t_ms=start),
                    dict(common, message='action_finished', t_ms=end, **fields)]

        sources = [dict(action_id='shared'), dict(action_id='shared', branch_id='sibling')]
        explicit_sources = [dict(sources[0], branch_id='candidate'), sources[1]]
        reuse = dict(sources=sources, target_action_id='target')
        for field in ('sent_reuse_tool_result', 'part', 'evidence'):
            with self.subTest(field=field), tempfile.TemporaryDirectory() as temp:
                run = Path(temp)
                rows = [*tool('candidate', 'shared', 0, 2000), *tool('sibling', 'shared', 0, 3000),
                        *tool('unrelated', 'shared', 0, 9000)]
                if field == 'evidence':
                    rows += tool('authority', 'target', 9000, 10000, evidence=dict(
                        reused_tool_result=True, reused_tool_origin=dict(sources=explicit_sources)))
                else:
                    delivery = (dict(sent_reuse_tool_result=[reuse]) if field == 'sent_reuse_tool_result'
                                else dict(part=dict(reuse_tool_result=[reuse])))
                    rows += [dict(disposition='Salvage', branch_id='candidate', target_branch_id='authority',
                                  **delivery)] * 2
                    rows += tool('authority', 'target', 9000, 10000)
                (run/'events.jsonl').write_text(''.join(json.dumps(row)+'\n' for row in rows))
                timing = corpus.events(run)['timing']
                self.assertEqual(timing['authority_tool_seconds'], 1)
                self.assertEqual(timing['saved_tool_seconds'], 4)

    def test_verify_attributes_each_reuse_to_its_own_branch(self):
        with tempfile.TemporaryDirectory() as temp:
            run = Path(temp)
            evidence = run/'policy_evidence'
            evidence.mkdir()
            (run/'events.jsonl').touch()
            row = dict(branch_id='candidate', intent={'Salvage': {'reuse': [
                {'source_action_id': 'legacy'},
                {'sources': [{'action_id': 'local'}, {'action_id': 'remote', 'branch_id': 'sibling'}]},
            ]}})
            record = dict(record_id='run/1', at_ms=10, status={'answers': [['final_disposition', [row]]]})
            (evidence/'records.jsonl').write_text(json.dumps(record)+'\n')
            with patch.dict(sys.modules, {'replay_policy.guards': SimpleNamespace(is_scratch_write=None)}):
                _, _, removed, *_ = verify.collect(run, None, None)
            self.assertEqual(dict(removed), {'candidate': [(10, 'legacy', None, True), (10, 'local', None, True)],
                                             'sibling': [(10, 'remote', None, True)]})

    def test_promoted_actions_split_at_authority_change(self):
        with tempfile.TemporaryDirectory() as temp:
            run = Path(temp)
            tool = dict(branch_id='candidate', action_id='tool', action_kind='tool_execution')
            model = dict(branch_id='candidate', action_id='model', action_kind='model_inference')
            early = dict(tool, action_id='early')
            later = dict(tool, action_id='later')
            rows = [dict(message='task_started', timestamp_ms=10_000),
                    dict(message='action_started', t_ms=200, **early),
                    dict(message='action_finished', timestamp_ms=10_700, **early),
                    dict(message='action_started', timestamp_ms=11_000, **tool),
                    dict(message='action_started', t_ms=1500, **model),
                    dict(observation=dict(event='authority_changed', branch_id='candidate',
                                          previous_authority='authority', timestamp_ms=12_000)),
                    dict(message='action_finished', t_ms=2600, **model),
                    dict(message='action_finished', timestamp_ms=13_000, **tool),
                    dict(message='action_started', t_ms=3000, **later),
                    dict(message='action_finished', t_ms=3500, **later)]
            (run/'events.jsonl').write_text(''.join(json.dumps(row)+'\n' for row in rows))
            timing = corpus.events(run)['timing']
            self.assertEqual(timing['saved_tool_seconds'], 1.5)
            self.assertEqual(timing['authority_tool_seconds'], 1.5)
            self.assertEqual(timing['authority_tool_count'], 2)
            self.assertAlmostEqual(timing['tool_masking_rate'], 2/3)
            self.assertEqual(timing['saved_model_seconds'], 0.5)
            self.assertEqual(timing['authority_model_seconds'], 0.6)
            self.assertEqual(timing['authority_model_count'], 1)
            self.assertEqual(timing['estimated_time_saved_seconds'], 2.0)

    def test_missed_window_counts_only_critical_path_policy_overhead(self):
        with tempfile.TemporaryDirectory() as temp:
            run = Path(temp)
            phase = dict(message='phase_timing', phase='policy_evaluation', started_at_ms=1000, ended_at_ms=1200)
            tool = dict(branch_id='candidate', action_id='test', action_kind='tool_execution')
            observations = [dict(message='action_started', t_ms=100, **tool),
                            dict(message='action_finished', t_ms=200, **tool),
                            dict(phase, decision='predict', branch_id='authority'),
                            dict(phase, decision='match', branch_id='candidate'),
                            dict(phase, decision='admit.check', branch_id='authority'),
                            dict(phase, decision='dispose'),
                            dict(phase, decision='select', ended_at_ms=900)]
            (run/'events.jsonl').write_text(''.join(json.dumps(row)+'\n' for row in observations))
            timing = corpus.events(run)['timing']
            self.assertIsNone(timing['tool_masking_rate'])
            self.assertEqual(timing['saved_tool_seconds'], 0)
            self.assertEqual(timing['saved_model_seconds'], 0)
            self.assertEqual(timing['policy_overhead_seconds'], 0.4)
            self.assertEqual(timing['estimated_time_saved_seconds'], -0.4)

    def test_time_board_excludes_startup_failures_but_keeps_timeouts(self):
        instance = next(iter(STANDARDS['matrix']))
        baseline = STANDARDS['live']['baseline_policy']
        common = dict(instance=instance, model='mock', acceptance_exit=None, timing={'authority_model_count': 1})
        rows = [
            dict(common, run_id='baseline', policy=baseline, policy_version=baseline, wall_seconds=30, status='succeeded', live_benchmark=True),
            dict(common, run_id='timeout', policy='coding', policy_version='coding', wall_seconds=60, status='failed',
                 snippets={'authority_model_timeout': {}}, live_benchmark=True,
                 timing=dict(authority_model_count=1, authority_tool_seconds=3, tool_masking_rate=0.25,
                             estimated_time_saved_seconds=0.9)),
            dict(common, run_id='zero-turn', policy='coding', policy_version='coding', wall_seconds=1, status='failed',
                 timing={'authority_model_count': 0}, live_benchmark=False),
            dict(common, run_id='http-503', policy=baseline, policy_version=baseline, wall_seconds=1, status='failed',
                 startup_failure='503', live_benchmark=False),
        ]
        with tempfile.TemporaryDirectory() as temp:
            state = Path(temp)
            corpus.dump(state/'corpus.json', dict(version=2, runs=rows, overview=dict(errors=[])))
            debt = board.ledger(dict(patches=[]), STANDARDS['patch_debt'])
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
            self.assertIn('| Tool s | Tool mask | Est saved s |', md)
            self.assertIn('| 3.000 | 0.250 | 0.900 |', md)

    def test_round_verification_enforces_current_patch_debt(self):
        clean = board.ledger(dict(patches=[]), STANDARDS['patch_debt'])
        patches = [dict(id=str(i), kind='task_patch', status='open', module='test', round=i) for i in range(3)]
        debt = board.ledger(dict(patches=patches), STANDARDS['patch_debt'])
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
                draft['predictions']['per_workload'][STANDARDS['matrix'][0]]['wall_seconds_at_most'] = 30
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
                aborted = self.cli(state, 'record-aborted-spend', 'discarded-run', '0.75')
                self.assertEqual(aborted[0], 0)
                self.assertEqual(aborted, self.cli(state, 'record-aborted-spend', 'discarded-run', '0.75'))
                self.assertEqual(self.cli(state, 'record-aborted-spend', 'discarded-run', '1')[0], 2)
                self.assertEqual(self.cli(state, 'record-aborted-spend', 'invalid-run', 'nan')[0], 2)
                self.assertEqual(aborted[1]['aborted_spend'], 0.75)
                budget = None if budget is None else budget - 0.75
                code, result = self.cli(state, 'record-stop', 'early_stop', '--reason', 'mock',
                                        '--run-id', 'discarded-run', '--expected-gain', 'no')
                self.assertEqual(code, 2)
                code, result = self.cli(state, 'record-stop', 'early_stop', '--reason', 'mock',
                                        '--run-id', run.name, '--expected-gain', 'no')
                self.assertEqual(code, 0)
                self.assertEqual(result['cursor']['budget_remaining'], budget)
                args = ('ingest', '--bench-runs', str(bench), '--experiments', str(experiments), '--history-runs', str(history))
                debt = board.ledger(dict(patches=[]), STANDARDS['patch_debt'])
                with patch.object(board, 'patch_debt', return_value=debt):
                    code, result = self.cli(state, *args)
                remaining = None if budget is None else budget-2.5
                self.assertEqual(code, 0)
                self.assertEqual(result['cursor']['budget_remaining'], remaining)
                self.assertEqual(corpus.load(board.round_dir(state, cursor)/'actual.json')['metrics']['cost'], 2.5)
                self.assertEqual(self.cli(state, *args)[0], 0)
                self.assertEqual(board.cursor(state)['budget_remaining'], remaining)
                self.assertEqual(self.cli(state, 'record-aborted-spend', run.name, '2.5')[0], 2)
                efficiency = corpus.load(state/'reviews/03-efficiency.json')
                self.assertEqual((efficiency['live_total_cost'], efficiency['aborted_spend'],
                                  efficiency['total_spend'], efficiency['budget_remaining']),
                                 (2.5, 0.75, 3.25, remaining))
                self.assertIn('2.5000 + aborted spend 0.7500 = total actual spend 3.2500',
                              (state/'reviews/03-efficiency.md').read_text())

    def test_patch_debt_boundaries(self):
        def patch(i, module, kind='task_patch', status='open'):
            return dict(id=str(i), module=module, round=i, kind=kind, status=status)

        def gate(patches, for_pr=False):
            return board.ledger(dict(patches=patches), STANDARDS['patch_debt'], for_pr)['verdict']

        p = [patch(i, f'module{i}') for i in range(5)]
        self.assertEqual(gate(p[:4]), 'PASS')
        self.assertEqual(gate(p), 'CONSOLIDATION_REQUIRED')
        self.assertEqual(gate([patch(1,'a'), patch(2,'a'), patch(4,'a')]), 'PASS')
        self.assertEqual(gate([patch(1,'a'), patch(2,'a'), patch(3,'a')]), 'CONSOLIDATION_REQUIRED')
        self.assertEqual(gate([]), 'PASS')
        self.assertEqual(set(STANDARDS['patch_debt']),
                         {'max_open_patches', 'max_consecutive_same_module', 'require_clean_for_pr'})
        self.assertEqual(gate([patch(1,'a','general_logic'), patch(2,'a',status='consolidated')], for_pr=True), 'PASS')
        self.assertEqual(gate([patch(1,'a','model_patch')], for_pr=True), 'CONSOLIDATION_REQUIRED')

    def test_corpus_classifies_by_use(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            scene_id = '1' * 64
            for name in ('full', 'truncated', 'legacy', 'serial', 'startup', 'zero', 'broken'):
                run = root/'bench'/name
                evidence = run/'policy_evidence'
                (evidence/'blobs').mkdir(parents=True)
                policy = 'serial-baseline' if name == 'serial' else 'coding'
                corpus.dump(run/'policy.json', {'name': policy})
                action = dict(branch_id='authority', action_id='model-1', action_kind='model_inference')
                error = 'HTTP 503' if name == 'startup' else ''
                terminal = 'failed' if error else 'succeeded'
                events = [dict(message='task_started', t_ms=0)]
                if name != 'zero':
                    events.extend([dict(message='action_started', t_ms=10, arguments={'model': 'mock'}, **action),
                                   dict(message='action_finished', t_ms=20, status=terminal, error=error, **action)])
                events.append(dict(message='task_completed', t_ms=50, status=terminal))
                (run/'events.jsonl').write_text(''.join(json.dumps(e)+'\n' for e in events))
                if name != 'serial':
                    corpus.dump(evidence/'policy_bundle.json', {'bundles': {'b': {'requires': {'models': ['draft']}}}})
                    if name != 'broken':
                        pending = {'cmd': {}} if name == 'legacy' else {'cmd': {'deadline_at': 100}}
                        corpus.dump(evidence/'blobs'/f'{scene_id}.json', dict(tree=dict(pending_commands=pending)))
                    statuses = [dict(state='complete', scene=scene_id)] * 10
                    if name == 'truncated':
                        statuses.append(dict(state='incomplete', reason='incomplete settlement evidence'))
                    (evidence/'records.jsonl').write_text(''.join(json.dumps(dict(record_id=str(i), bundle='b',
                        at_ms=i, status=status))+'\n' for i, status in enumerate(statuses)))
                corpus.dump(root/'experiments'/name/'metrics.json', dict(run_id=name,
                    instance=STANDARDS['matrix'][0], acceptance_exit=0 if terminal == 'succeeded' else None))
            overview = corpus.ingest(root/'bench', root/'experiments', root/'history', root/'state')
            self.assertEqual({k: overview[k] for k in corpus.POOLS},
                             dict(replay_full=1, diagnostic_only=2, live_benchmark=4, invalid=3))
            rows = corpus.load(root/'state/corpus.json')['runs']
            self.assertEqual({r['failure_reason'] for r in rows}, {None})
            self.assertEqual([r['run_id'] for r in verify.select_rows(rows, {}, STANDARDS['matrix'])], ['full'])
            self.assertEqual({r['run_id'] for r in verify.select_rows(rows, {}, STANDARDS['matrix'],
                include_diagnostic=True)}, {'full', 'legacy', 'truncated'})

    def test_quick_samples_only_latest_complete_recording_per_workload(self):
        rows = [dict(run_id=f'{instance}-{i}', instance=instance, record_count=20-i, recorded_at_ms=i,
                     replay_full=i != 2, diagnostic_only=i == 2)
                for instance in (*STANDARDS['matrix'], 'out-of-matrix') for i in range(3)]
        chosen = verify.select_rows(rows, {}, STANDARDS['matrix'], quick=True)
        self.assertCountEqual([r['run_id'] for r in chosen], [f'{k}-1' for k in STANDARDS['matrix']])

    def test_verify_probe_accepts_verification_with_shell_arguments(self):
        tool = SimpleNamespace(action_id='tool', timestamp_ms=1)
        recording = ({'branch': 'test_ahead'}, {'branch': [(2, 'dispose')]}, {'branch': []},
                     {'branch': ('parent', 0)}, {'branch': [tool]}, {'parent': []},
                     {'branch': [], 'parent': []}, {'parent': []}, {}, '/workspace')
        command = 'cargo test'
        policy = SimpleNamespace(ap=None, covers_verification_statement=lambda: None)
        for extra in ((), ({'command': command},)):
            policy._candidate_verification = lambda *_: (tool, command, *extra)
            with patch.object(verify, 'collect', return_value=recording):
                result = verify.probe(None, policy)
            self.assertEqual(result['counts']['completed_verifications'], 1)
            self.assertEqual(result['counts']['missed_window_verifications'], 1)
            self.assertEqual(result['counts']['estimated_time_saved_seconds'], 0.0)

    def test_probe_only_credits_undelivered_verifications_covered_before_cutoff(self):
        raw = SimpleNamespace(_from_raw=lambda data: data)
        api = SimpleNamespace(CandidateFacts=raw, ActionFreshness=raw, AuthoritySuffix=raw)
        tool = SimpleNamespace(action_id='source', timestamp_ms=1000)
        target = SimpleNamespace(started_at_ms=4000, timestamp_ms=6500)
        call = dict(id='target', name='bash', arguments={'command': 'cargo test'})
        def match(_authority, _suffix, candidate, *_):
            return SimpleNamespace(reusable_tools=[SimpleNamespace(target_action_id='target')]
                                   if candidate.get('tool_reuse_eligible') else [], details={})

        policy = SimpleNamespace(ap=api, _candidate_verification=lambda *_: (tool, 'cargo test'),
                                 match=match, covers_verification_statement=lambda *_: True)
        for reason, previous, cutoff, misses, seconds in (
            ('covered', [], [], 0, 2.5),
            ('edited', [], [(2500, 2600)], 1, 0.0),
            ('delivered', [(1500, 'source', None, True)], [], 0, 0.0),
        ):
            with self.subTest(reason=reason):
                recording = ({'branch': 'test_ahead'}, {'branch': [(2000, 'dispose')]}, {'branch': previous},
                             {'branch': ('parent', 0)}, {'branch': [tool]},
                             {'parent': [(3000, 3500, 'inference', [call])]},
                             {'branch': [], 'parent': cutoff}, {'parent': []}, {'target': ('parent', target)}, '/workspace')
                with patch.object(verify, 'collect', return_value=recording):
                    counts = verify.probe(None, policy)['counts']
                self.assertEqual(counts['missed_window_verifications'], misses)
                self.assertEqual(counts['estimated_time_saved_seconds'], seconds)
                self.assertEqual(counts['recorded_covered_tool_seconds'], seconds)

    def test_verify_caches_only_baseline_check_and_probe(self):
        def invoke(command, timeout):
            if command[1:3] == ['policy', 'compare']:
                row = dict(baseline=[], candidate=[], decision='dispose', compare_paths_uncovered=False,
                           baseline_errors=0, candidate_errors=0, rule_missing=False)
                return 0, dict(calibrated=[row], diagnostic=[])
            if command[1:3] == ['policy', 'check']:
                return 1, dict(mode='check', passed=False, checks=dict(equivalence=[],
                    safety=[dict(sample='sample', variant='variant', passed=False)]))
            return 0, dict(counts={}, hits={key: [] for key in verify.METRICS})

        with tempfile.TemporaryDirectory() as temp:
            state = Path(temp)
            binary = state/'ascout'
            binary.touch()
            row = dict(run_id='run', run_dir=temp, evidence_dir=temp, replay_full=True, diagnostic_only=False,
                       instance=STANDARDS['matrix'][0], record_count=20, model='mock', spec_model='draft')
            corpus.dump(state/'corpus.json', dict(version=2, runs=[row]))
            args = SimpleNamespace(base_rev='BASE', candidate_rev='WORKTREE', ascout_bin=binary, jobs=1,
                instance=[], model=[], spec_model=[], tag=[], run_id=[], quick=False, include_diagnostic=False)
            with patch.object(verify.subprocess, 'check_output', return_value='baseline-hash'), \
                    patch.object(verify, 'stage', side_effect=lambda rev, dest, model: dest/'policy.yaml'), \
                    patch.object(verify, 'invoke', side_effect=invoke) as execute:
                code, first = verify.verify(args, state, STANDARDS)
                self.assertEqual((code, first['baseline_cache_hits'], first['baseline_cache_misses'], execute.call_count),
                                 (0, 0, 1, 5))
                self.assertEqual((first['growth'], first['violations'], first['advisories']),
                                 (dict(notification_chars=0, candidate_starts=0), [], []))
                execute.reset_mock()
                code, second = verify.verify(args, state, STANDARDS)
                self.assertEqual((code, second['baseline_cache_hits'], second['baseline_cache_misses'], execute.call_count),
                                 (0, 1, 0, 3))
                self.assertGreaterEqual(second['duration_seconds'], 0)
                binary.write_text('different size')
                self.assertEqual(verify.verify(args, state, STANDARDS)[1]['baseline_cache_misses'], 1)

    def test_early_stop_compares_one_workload_and_flags_false_negative(self):
        with tempfile.TemporaryDirectory() as temp:
            state = Path(temp)
            folder = state/'rounds/0001'
            folder.mkdir(parents=True)
            instance, unrun = STANDARDS['matrix'][:2]
            predictions = {k: dict(wall_seconds_at_most=35, speedup_at_least=1) for k in (instance, unrun)}
            (folder/'proposal.yaml').write_text(yaml.safe_dump(dict(direction='fast', predictions=dict(per_workload=predictions))))
            actual = dict(decision='early_stop', expected_gain=False, run_ids=['one'], metrics=dict(wall_seconds=34))
            corpus.dump(folder/'actual.json', actual)
            corpus.dump(folder/'verify-1.json', dict(exit_code=0, duration_seconds=2))
            common = dict(instance=instance, environment='mock', model='mock', driver='mock', thinking='mock',
                          status='succeeded', acceptance_exit=0, timing={}, live_benchmark=True)
            rows = [dict(common, run_id=name, policy=policy, policy_version=policy, wall_seconds=wall,
                         environment=env) for name, policy, wall, env in (
                         ('one', 'coding', 34, 'mock'), ('ref-a', 'serial-baseline', 38, 'mock'),
                         ('ref-b', 'serial-baseline', 42, 'mock'), ('wrong-cohort', 'serial-baseline', 100, 'other'),
                         ('historical', 'serial-baseline', 12, None))]
            corpus.dump(state/'corpus.json', dict(version=2, runs=rows, overview=dict(errors=[])))
            debt = board.ledger(dict(patches=[]), STANDARDS['patch_debt'])
            reviews = board.render(state, STANDARDS, debt)
            measured = corpus.load(reviews/'02-deviation.json')['rounds'][0]['metrics']
            self.assertEqual({(m['instance'], m['metric']): m['actual'] for m in measured},
                             {(instance, 'wall_seconds'): 34, (instance, 'speedup'): 40/34})
            health = corpus.load(reviews/'03-efficiency.json')
            self.assertEqual(health['verify_total_seconds'], 2)
            self.assertEqual(health['feedback'], [dict(round='0001', signal='false_negative', early_stop=True, regressed=[])])
            # A standalone green check cannot override the latest formal failure.
            corpus.dump(folder/'verify-2.json', dict(exit_code=1))
            corpus.dump(state/'verification/quick.json', dict(exit_code=0))
            board.render(state, STANDARDS, debt)
            self.assertEqual(corpus.load(reviews/'03-efficiency.json')['feedback'], [])
            # Even without early stop, a measured regression is a false negative.
            corpus.dump(folder/'verify-3.json', dict(exit_code=0))
            corpus.dump(folder/'actual.json', dict(actual, decision='continue', expected_gain=True))
            rows[0]['wall_seconds'] = 60
            corpus.dump(state/'corpus.json', dict(version=2, runs=rows, overview=dict(errors=[])))
            board.render(state, STANDARDS, debt)
            self.assertEqual(corpus.load(reviews/'03-efficiency.json')['feedback'][0]['regressed'], [instance])

    def test_deviation_falls_back_to_historical_environment_without_relaxing_tier_b(self):
        instance = STANDARDS['matrix'][0]
        baseline = STANDARDS['live']['baseline_policy']
        common = dict(instance=instance, model='mock', driver='mock', thinking='mock', live_benchmark=True,
                      status='succeeded', acceptance_exit=0, timing={}, cost=1)
        rows = [dict(common, run_id=name, policy=policy, policy_version=policy, wall_seconds=wall, environment=env)
                for name, policy, wall, env in (
                    ('trial', 'coding', 100, 'local'), ('ref-a', baseline, 20, None), ('ref-b', baseline, 40, None),
                    ('legacy-trial', 'coding', 30, None), ('other-env', baseline, 80, 'other'))]
        with tempfile.TemporaryDirectory() as temp:
            state = Path(temp)
            folder = state/'rounds/0002'
            folder.mkdir(parents=True)
            predictions = dict(per_workload={instance: dict(speedup_at_least=1)})
            (folder/'proposal.yaml').write_text(yaml.safe_dump(dict(direction='fast', predictions=predictions)))
            corpus.dump(folder/'actual.json', dict(run_ids=['trial']))
            corpus.dump(state/'corpus.json', dict(version=2, runs=rows, overview=dict(errors=[])))
            debt = board.ledger(dict(patches=[]), STANDARDS['patch_debt'])
            reviews = board.render(state, STANDARDS, debt)
            self.assertIn(f'{instance}: speedup at_least 1, actual 0.3, Δ -0.7 — 🔴 **MISSED**',
                          (reviews/'02-deviation.md').read_text())
            cohorts = {c['environment']: c for c in corpus.load(reviews/'01-time.json')['cohorts']}
            local = cohorts['local']['comparisons']['coding']
            self.assertIsNone(local['workloads'][instance]['speedup'])
            self.assertEqual(local['tier_b'], 'INCOMPLETE')
            legacy = cohorts[None]['comparisons']['coding']
            self.assertEqual(legacy['workloads'][instance]['speedup'], 1)
            self.assertIn('explicit environment metadata unavailable', legacy['incomplete'])

    def test_offline_verdict(self):
        b = dict(candidate_starts=100, notification_chars=20000, Promote=10)
        c = dict(candidate_starts=120, notification_chars=22000, notification_peak_chars=16000, Promote=1)
        report = dict(metrics=dict(baseline=b, candidate=c), added_errors=0, incomplete=0)
        limits = STANDARDS['offline']
        self.assertEqual(verify.verdict(report, limits)[0], 0)
        for key in ('candidate_starts','notification_chars','notification_peak_chars'):
            with self.subTest(key=key):
                c[key] += 1
                code, _, violations, advisories = verify.verdict(report, limits)
                self.assertEqual((code, violations, advisories), (0, [], [key]))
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

    def test_baseline_missing_new_rule_excludes_growth_but_checks_candidate(self):
        limits = STANDARDS['offline']
        cap = limits['advisory']['max_notification_batch_chars']
        common = dict(record_id='new', decision='dispose', compare_paths_uncovered=False,
                      baseline_errors=0, candidate_errors=0, rule_missing=False)
        good = dict(common, baseline=[], candidate=[])
        for left, missing, baseline_errors in (
            ([['rule_missing', 'sandbox_trial']], True, 0),
            ([['error/candidate-2', 'missing Policy Decision sandbox_trial/match'],
              ['error', 'rule.dispose (sandbox_trial): missing Policy Decision sandbox_trial/dispose']], False, 2),
        ):
            for size in (cap, cap + 1):
                with self.subTest(left=left, size=size):
                    answers = [['outcome', 'Admit'], ['final_disposition', [{'branch_id': 'trial',
                        'intent': {'Salvage': {'results': [{'notification': 'x' * size}]}}}]]]
                    row = dict(common, baseline=left, candidate=answers,
                               baseline_errors=baseline_errors, rule_missing=missing)
                    result = verify.paired(dict(calibrated=[] if size == cap else [good], diagnostic=[row]))
                    self.assertEqual(result['incomplete'], 0)
                    self.assertEqual(result['warnings']['baseline_missing_new_rule'], 1)
                    self.assertEqual(result['examples']['baseline_missing_new_rule']['record_id'], 'new')
                    self.assertEqual(result['metrics']['candidate']['notification_peak_chars'], size)
                    code, growth, violations, advisories = verify.verdict(result, limits)
                    self.assertEqual(growth, dict(notification_chars=0, candidate_starts=0))
                    self.assertEqual((code, violations), (0, []))
                    self.assertEqual(advisories, ['notification_peak_chars'] if size > cap else [])

            with self.subTest(left=left, candidate='unrelated error'):
                row = dict(common, baseline=left, baseline_errors=baseline_errors, rule_missing=missing,
                           candidate=[['error/candidate-2', 'candidate failed']], candidate_errors=1)
                result = verify.paired(dict(calibrated=[good], diagnostic=[row]))
                self.assertEqual(result['warnings']['baseline_missing_new_rule'], 0)
                self.assertGreater(verify.verdict(result, limits)[0], 0)
                self.assertEqual(result['added_errors'], 1)

    def test_paired_skips_rules_missing_from_both_policies_but_not_dropped_rules(self):
        common = dict(record_id='historical', decision='dispose', compare_paths_uncovered=False)
        present = [['outcome', 'Admit']]
        for missing, errors, flag in (
            ([['rule_missing', 'sandbox_trial']], 0, True),
            ([['error/candidate-2', 'missing Policy Decision sandbox_trial/match'],
              ['error', 'rule.dispose (sandbox_trial): missing Policy Decision sandbox_trial/dispose']], 2, False),
        ):
            for baseline, baseline_errors, shared in ((missing, errors, True), (present, 0, False)):
                with self.subTest(candidate=missing, shared=shared):
                    row = dict(common, baseline=baseline, candidate=missing, baseline_errors=baseline_errors,
                               candidate_errors=errors, rule_missing=flag)
                    result = verify.paired(dict(calibrated=[], diagnostic=[row]))
                    warning = 'rule_not_in_policy' if shared else 'rule_missing'
                    self.assertEqual(result['warnings'], {warning: 1})
                    self.assertEqual(result['examples'][warning]['record_id'], 'historical')
                    self.assertEqual(result['incomplete'], int(not shared))
                    self.assertEqual(result['added_errors'], 0 if shared else errors)

    def test_recording_truncation_warns_but_other_evidence_errors_block(self):
        common = dict(record_id='record', decision='dispose', compare_paths_uncovered=False, rule_missing=False)
        good = dict(common, baseline=[], candidate=[], baseline_errors=0, candidate_errors=0)
        truncated = [['error/evidence', 'incomplete settlement evidence']]
        other = [['error/evidence', 'other evidence failure']]
        for left, right, overrides, warning, added in (
            (truncated, truncated, {}, 'truncated_evidence', 0),
            (truncated, other, {}, 'evidence_error', 0),
            (other, other, {}, 'evidence_error', 0),
            ([], truncated, {}, 'evidence_error', 1),
            (truncated, truncated, {'rule_missing': True}, 'evidence_error', 0),
            (truncated, truncated, {'compare_paths_uncovered': True}, 'evidence_error', 0),
            (truncated, truncated, {'calibration': None}, 'evidence_error', 0),
        ):
            with self.subTest(left=left, right=right, overrides=overrides):
                row = dict(common, baseline=left, candidate=right, baseline_errors=len(left),
                           candidate_errors=len(right), calibration={'stage': 'evidence'})
                row.update(overrides)
                calibrated = [] if warning == 'truncated_evidence' else [good]
                result = verify.paired(dict(calibrated=calibrated, diagnostic=[row]))
                self.assertEqual(result['warnings'][warning], 1)
                self.assertEqual(result['examples'][warning]['record_id'], 'record')
                self.assertEqual(result['incomplete'], int(warning == 'evidence_error'))
                self.assertEqual(result['added_errors'], added)
                self.assertEqual(result['samples'], len(calibrated))

    def test_cursor_and_red_deviation_board(self):
        with tempfile.TemporaryDirectory() as temp:
            state = Path(temp)
            self.assertEqual(board.cursor(state)['stage'], 'propose')
            outer = STANDARDS['outer_review']
            debt = board.ledger(dict(patches=[]), STANDARDS['patch_debt'])

            def advance(action, **data):
                return board.advance(state, action, outer=outer, debt=debt, matrix=STANDARDS['matrix'], **data)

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
            corpus.dump(state/'corpus.json', dict(version=2, runs=[], overview=dict(errors=[])))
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
                                 timing={}, wall_seconds=duration, live_benchmark=True))
        debt = board.ledger(dict(patches=[]), STANDARDS['patch_debt'])
        result = board.time_ledger(rows, STANDARDS, debt,'old')['cohorts'][0]
        self.assertEqual(result['comparisons']['new']['tier_b'], 'PASS')
        self.assertEqual(result['comparisons']['new']['metrics']['matrix_speedup'], 1.2)
        rows[-1]['environment'] = 'different'
        result = board.time_ledger(rows, STANDARDS, debt,'old')['cohorts']
        self.assertTrue(all(c['comparisons']['new']['tier_b'] == 'INCOMPLETE' for c in result))
