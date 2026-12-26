from contextlib import ExitStack, redirect_stdout
from io import StringIO
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import textwrap
import unittest
from unittest.mock import patch

import yaml

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / 'scripts'))
import board
import corpus
import loop
import orchestrate
import verify

STANDARDS = yaml.safe_load((corpus.HERE / 'standards/v1.yaml').read_text())


def make_repo(root):
    repo = root / 'repo'
    repo.mkdir()
    subprocess.run(['git', 'init', '--quiet', '--template='], cwd=repo, check=True)
    subprocess.run(['git', '-C', str(repo), 'config', 'user.name', 'Test'], check=True)
    subprocess.run(['git', '-C', str(repo), 'config', 'user.email', 'test@example.invalid'], check=True)
    (repo / '.gitignore').write_text('__pycache__/\n')
    (repo / 'tracked.txt').write_text('base\n')
    subprocess.run(['git', '-C', str(repo), 'add', '.gitignore', 'tracked.txt'], check=True)
    subprocess.run(['git', '-C', str(repo), 'commit', '--quiet', '-m', 'base'], check=True)
    return repo


def write_script(root, name, body):
    path = root / name
    path.write_text('#!' + sys.executable + '\n' + textwrap.dedent(body))
    path.chmod(0o755)
    return [sys.executable, str(path)]


def append_log(path, entry):
    if path:
        with open(path, 'a') as handle:
            handle.write(json.dumps(entry) + '\n')


def fake_live_factory(root, bench, experiments, calls, *, cost=0.1, saved_tool=0.3, authority_tool=0.9,
                      pass_all=True, status='succeeded'):
    def fake_live(args, state, instance, host=None):
        calls.append(instance)
        label = f'mock-live-{instance}'
        run_id = f'run-{instance}'
        run_dir = bench / run_id
        (run_dir / 'policy_evidence').mkdir(parents=True, exist_ok=True)
        if saved_tool > 0:
            events = [
                dict(message='task_started', t_ms=0),
                dict(message='action_started', branch_id='candidate', action_id='c1',
                     action_kind='tool_execution', t_ms=100, name='bash', arguments={'command': 'pytest'}),
                dict(observation=dict(event='authority_changed', branch_id='candidate',
                                      previous_authority='authority'), t_ms=400),
                dict(message='action_finished', branch_id='candidate', action_id='c1',
                     action_kind='tool_execution', t_ms=1300, status='succeeded'),
                dict(message='action_started', branch_id='candidate', action_id='m1',
                     action_kind='model_inference', t_ms=1300, arguments={'model': 'mock'}),
                dict(message='action_finished', branch_id='candidate', action_id='m1',
                     action_kind='model_inference', t_ms=1500, status='succeeded'),
                dict(message='task_completed', branch_id='candidate', t_ms=1500, status='succeeded'),
            ]
        else:
            events = [
                dict(message='task_started', t_ms=0),
                dict(message='action_started', branch_id='authority', action_id='m1',
                     action_kind='model_inference', t_ms=100, arguments={'model': 'mock'}),
                dict(message='action_finished', branch_id='authority', action_id='m1',
                     action_kind='model_inference', t_ms=200, status='succeeded'),
                dict(message='action_started', branch_id='authority', action_id='t1',
                     action_kind='tool_execution', t_ms=200, name='bash', arguments={'command': 'pytest'}),
                dict(message='action_finished', branch_id='authority', action_id='t1',
                     action_kind='tool_execution', t_ms=200 + int(authority_tool * 1000), status='succeeded'),
                dict(message='task_completed', t_ms=200 + int(authority_tool * 1000), status='succeeded'),
            ]
        (run_dir / 'events.jsonl').write_text(''.join(json.dumps(event) + '\n' for event in events))
        acceptance = 0 if pass_all else 1
        timing = dict(authority_tool_seconds=authority_tool, saved_tool_seconds=saved_tool,
                      saved_model_seconds=0.0, authority_model_seconds=0.2, authority_model_count=1)
        metrics = dict(run_id=run_id, instance=instance, run_dir=str(run_dir), policy='coding',
                       model=args.model, spec_model=args.spec_model, environment='mock',
                       status=status, acceptance_exit=acceptance, wall_seconds=1.5, cost=cost,
                       candidate_branches=1 if saved_tool > 0 else 0, timing=timing)
        experiment = experiments / label
        experiment.mkdir(parents=True, exist_ok=True)
        corpus.dump(experiment / 'metrics.json', metrics)
        output = state / 'live' / label
        output.mkdir(parents=True, exist_ok=True)
        corpus.dump(output / 'metrics.json', metrics)
        return dict(runs=[dict(instance=instance, output=str(output), run_id=run_id,
                               run_dir=str(run_dir), experiment=str(experiment), exit_code=0)],
                    exit_code=0)
    return fake_live


class OrchestrateTest(unittest.TestCase):
    def setUp(self):
        self.reset()

    def reset(self):
        if hasattr(self, 'temp'):
            self.temp.cleanup()
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.repo = make_repo(self.root)
        self.state = self.root / 'state'
        self.bench = self.root / 'bench'
        self.experiments = self.root / 'experiments'
        self.history = self.root / 'history'
        self.log = self.root / 'calls.jsonl'
        self.test_log = self.root / 'tests.log'
        self.impl_counter = self.root / 'impl.counter'
        self.broken = self.root / 'broken.marker'

        self.planner = write_script(self.root, 'planner.py', '''
            import json, os, sys
            log = os.environ.get('MOCK_LOG')
            if log:
                with open(log, 'a') as handle:
                    handle.write(json.dumps({'role': 'planner', 'prompt': sys.argv[-1]}) + '\\n')
            response = os.environ.get('MOCK_PLANNER_RESPONSE') or json.dumps({
                'decision': 'continue', 'direction': 'faster tool masking',
                'objective': 'speed up tool reuse', 'kind': 'general_logic'})
            print(response)
        ''')
        self.implementer = write_script(self.root, 'implementer.py', '''
            import json, os, pathlib, sys
            prompt = sys.argv[-1]
            log = os.environ.get('MOCK_LOG')
            counter = pathlib.Path(os.environ['MOCK_IMPL_COUNTER'])
            count = int(counter.read_text()) + 1 if counter.exists() else 1
            counter.write_text(str(count))
            if log:
                with open(log, 'a') as handle:
                    handle.write(json.dumps({'role': 'implementer', 'count': count, 'prompt': prompt}) + '\\n')
            mode = os.environ.get('MOCK_IMPL_MODE', 'policy')
            marker = pathlib.Path(os.environ['MOCK_BROKEN_MARKER'])
            if mode == 'src':
                path = pathlib.Path('src/bad.py')
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text('bad')
            elif mode == 'policy-loop':
                path = pathlib.Path('tools/policy-loop/scripts/new_script.py')
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text('# change')
            elif mode == 'policy':
                path = pathlib.Path('assets/policy/coding/note.txt')
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text('changed')
            elif mode == 'fix-marker':
                if count == 1:
                    marker.write_text('broken')
                else:
                    marker.unlink(missing_ok=True)
                path = pathlib.Path('assets/policy/coding/note.txt')
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text(f'fix {count}')
            elif mode == 'never-fix':
                marker.write_text('broken')
                path = pathlib.Path('assets/policy/coding/note.txt')
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text(f'still broken {count}')
            print(json.dumps({'status': 'done', 'summary': f'mock implementation {count}'}))
        ''')
        self.test_cmd = write_script(self.root, 'tests.py', '''
            import os, pathlib, sys
            name = sys.argv[1] if len(sys.argv) > 1 else 'test'
            log = os.environ.get('MOCK_TEST_LOG')
            if log:
                with open(log, 'a') as handle:
                    handle.write(name + '\\n')
            marker = pathlib.Path(os.environ['MOCK_BROKEN_MARKER'])
            if marker.exists():
                print(f'FAIL: {name} failed because broken marker exists')
                print('AssertionError: mock failure detail')
                sys.exit(1)
            print('OK')
        ''')

    def base_env(self, **extra):
        env = {
            'MOCK_LOG': str(self.log),
            'MOCK_TEST_LOG': str(self.test_log),
            'MOCK_IMPL_COUNTER': str(self.impl_counter),
            'MOCK_BROKEN_MARKER': str(self.broken),
            'POLICY_LOOP_PLANNER_CMD': json.dumps(self.planner),
            'POLICY_LOOP_IMPLEMENTER_CMD': json.dumps(self.implementer),
            'POLICY_LOOP_FRAMEWORK_TEST_CMD': json.dumps([*self.test_cmd, 'framework']),
            'POLICY_LOOP_POLICY_TEST_CMD': json.dumps([*self.test_cmd, 'policy']),
        }
        env.update(extra)
        return env

    def run_cli(self, *args, env=None, patches=()):
        stdout = StringIO()
        with ExitStack() as stack:
            stack.enter_context(patch.multiple(corpus, STATE=self.state, ROOT=self.repo, BENCH=self.bench,
                                               EXPERIMENT=self.experiments, HISTORY=self.history))
            stack.enter_context(patch.object(sys, 'argv', ['loop.py', *args]))
            stack.enter_context(redirect_stdout(stdout))
            stack.enter_context(patch.dict(os.environ, env or self.base_env()))
            for item in patches:
                stack.enter_context(item)
            code = loop.main()
        return code, json.loads(stdout.getvalue())

    def calls(self):
        if not self.log.exists():
            return []
        return [json.loads(line) for line in self.log.read_text().splitlines() if line.strip()]

    def test_full_orchestration_flow_ingests_and_refreshes_boards(self):
        live_calls = []
        fake_live = fake_live_factory(self.root, self.bench, self.experiments, live_calls)
        with patch.object(verify, 'verify', side_effect=[
                (0, dict(exit_code=0, duration_seconds=0.01)),
                (0, dict(exit_code=0, duration_seconds=0.02)),
            ]) as replay, patch.object(orchestrate, 'run_live_instance', side_effect=fake_live):
            code, result = self.run_cli('orchestrate', '--max-rounds', '1', '--focus', 'all',
                                        '--model', 'mock', '--spec-model', 'mock')
        self.assertEqual(code, 0)
        self.assertEqual((result['status'], result['reason']), ('completed', 'max_rounds'))
        self.assertEqual(len(result['rounds']), 1)
        self.assertEqual(live_calls, STANDARDS['matrix'])
        self.assertEqual(replay.call_count, 2)
        roles = [call['role'] for call in self.calls()]
        self.assertEqual(roles, ['planner', 'implementer'])
        self.assertEqual((self.state / 'reviews/diagnosis.json').is_file(), True)
        cursor = corpus.load(self.state / 'cursor.json')
        self.assertEqual(cursor['stage'], 'outer_review')
        actual = corpus.load(board.round_dir(self.state, cursor) / 'actual.json')
        self.assertEqual((actual['decision'], actual['expected_gain']), ('continue', True))
        self.assertEqual(set(actual['run_ids']), {f'run-{instance}' for instance in STANDARDS['matrix']})
        index = corpus.load(self.state / 'corpus.json')
        self.assertEqual({row['run_id'] for row in index['runs']},
                         {f'run-{instance}' for instance in STANDARDS['matrix']})
        for name in ('01-time.json', '02-deviation.json', '03-efficiency.json', '04-debt.json',
                     '05-agents.json'):
            self.assertTrue((self.state / 'reviews' / name).is_file(), name)

    def test_diagnose_splits_lossless_tool_and_lossy_model_accounts(self):
        run_dir = self.root / 'candidate-events'
        run_dir.mkdir()
        events = [
            dict(message='task_started', t_ms=0),
            dict(message='action_started', branch_id='authority', action_id='t1',
                 action_kind='tool_execution', t_ms=100, name='bash', arguments={'command': 'pytest'}),
            dict(message='action_finished', branch_id='authority', action_id='t1',
                 action_kind='tool_execution', t_ms=5100, status='succeeded'),
            dict(message='action_started', branch_id='authority', action_id='t2',
                 action_kind='tool_execution', t_ms=5100, name='bash', arguments={'command': 'pytest -q'}),
            dict(message='action_finished', branch_id='authority', action_id='t2',
                 action_kind='tool_execution', t_ms=7100, status='succeeded'),
            dict(message='action_started', branch_id='authority', action_id='t3',
                 action_kind='tool_execution', t_ms=7100, name='edit', arguments={'path': 'a.py'}),
            dict(message='action_finished', branch_id='authority', action_id='t3',
                 action_kind='tool_execution', t_ms=8100, status='succeeded'),
            dict(message='task_completed', t_ms=8100, status='succeeded'),
        ]
        (run_dir / 'events.jsonl').write_text(''.join(json.dumps(e) + '\n' for e in events))
        common = dict(model='mock', driver='mock', thinking='high', environment='env1',
                      live_benchmark=True, replay_full=False, diagnostic_only=False, invalid=False)
        runs = [
            dict(common, run_id='cand-1', instance=STANDARDS['matrix'][0], policy='coding',
                 policy_version='coding@x', status='succeeded', acceptance_exit=0,
                 wall_seconds=20, cost=1.5, candidate_starts=2, snippets={}, failure_reason=None,
                 timing=dict(saved_tool_seconds=3.0, authority_tool_seconds=9.0,
                             saved_model_seconds=4.0, authority_model_seconds=5.0),
                 run_dir=str(run_dir)),
            dict(common, run_id='cand-timeout', instance=STANDARDS['matrix'][1], policy='coding',
                 policy_version='coding@x', status='failed', acceptance_exit=None,
                 wall_seconds=None, cost=0.5, candidate_starts=1,
                 snippets={'authority_model_timeout': {}}, failure_reason='authority model timeout',
                 timing=dict(saved_tool_seconds=0.0, authority_tool_seconds=1.0)),
            dict(common, run_id='cand-start', instance=STANDARDS['matrix'][2], policy='coding',
                 policy_version='coding@x', status='failed', acceptance_exit=None,
                 wall_seconds=None, cost=None, candidate_starts=0, snippets={},
                 failure_reason='HTTP 503 startup', startup_failure='503',
                 timing=dict(saved_tool_seconds=0.0, authority_tool_seconds=0.0)),
            dict(common, run_id='cand-env', instance=STANDARDS['matrix'][3], policy='coding',
                 policy_version='coding@x', status='failed', acceptance_exit=None,
                 wall_seconds=None, cost=None, candidate_starts=0, snippets={},
                 failure_reason='workspace is not owned by the current user',
                 timing=dict(saved_tool_seconds=0.0, authority_tool_seconds=0.0)),
            dict(common, run_id='base-1', instance=STANDARDS['matrix'][0], policy='serial-baseline',
                 policy_version='serial-baseline', status='succeeded', acceptance_exit=0,
                 wall_seconds=40, cost=1.0, candidate_starts=0, snippets={}, failure_reason=None,
                 timing=dict(saved_tool_seconds=0.0, authority_tool_seconds=10.0)),
            dict(common, run_id='base-2', instance=STANDARDS['matrix'][0], policy='serial-baseline',
                 policy_version='serial-baseline', status='succeeded', acceptance_exit=0,
                 wall_seconds=50, cost=1.0, candidate_starts=0, snippets={}, failure_reason=None,
                 timing=dict(saved_tool_seconds=0.0, authority_tool_seconds=10.0)),
        ]
        corpus.dump(self.state / 'corpus.json', dict(version=2, runs=runs, overview=dict(errors=[])))
        cursor = board.cursor(self.state)
        cursor.update(round=1, stage='propose')
        corpus.dump(self.state / 'cursor.json', cursor)
        folder = board.round_dir(self.state, cursor)
        corpus.dump(folder / 'actual.json', dict(run_ids=['cand-1', 'cand-timeout', 'cand-start', 'cand-env']))
        code, result = self.run_cli('diagnose', '--focus', 'all')
        self.assertEqual(code, 0)
        tool = result['tool_account']
        self.assertTrue(tool['lossless'])
        cand = next(row for row in tool['runs'] if row['run_id'] == 'cand-1')
        self.assertAlmostEqual(cand['tool_mask'], 3.0 / (3.0 + 9.0))
        self.assertEqual(cand['unmasked_tool_seconds'], 9.0)
        self.assertEqual(tool['top_unmasked_tools'][0], dict(tool='bash', seconds=7.0, count=2))
        self.assertEqual(tool['totals']['extra_cost'], 2.0)
        model = result['model_account']
        self.assertTrue(model['lossy'])
        workload = next(row for row in model['workloads'] if row['instance'] == STANDARDS['matrix'][0])
        self.assertEqual((workload['n'], workload['baseline_n']), (1, 2))
        self.assertAlmostEqual(workload['speedup'], 45 / 20)
        self.assertIn('insufficient_samples', workload['variance_hint'])
        anomalies = result['anomalies']
        self.assertEqual([x['run_id'] for x in anomalies['timeouts']], ['cand-timeout'])
        self.assertEqual([x['run_id'] for x in anomalies['startup_failures']], ['cand-start'])
        self.assertTrue(any(x['run_id'] == 'cand-env' and 'is not owned by the current user' in x['pattern']
                            for x in anomalies['environment_errors']))
        self.assertTrue(anomalies['redlines'])
        self.assertTrue(result['lessons'])
        self.assertEqual(corpus.load(self.state / 'reviews/diagnosis.json'), result)

    def test_dry_run_skips_live_after_offline_checks(self):
        with patch.object(verify, 'verify', side_effect=[
                (0, dict(exit_code=0, duration_seconds=0.01)),
                (0, dict(exit_code=0, duration_seconds=0.02)),
            ]) as replay, patch.object(orchestrate, 'run_live_instance') as live:
            code, result = self.run_cli('orchestrate', '--max-rounds', '1', '--focus', 'all', '--dry-run')
        self.assertEqual(code, 0)
        self.assertEqual((result['status'], result['reason']), ('stopped', 'dry_run'))
        self.assertEqual(replay.call_count, 2)
        live.assert_not_called()
        self.assertEqual(board.cursor(self.state)['stage'], 'run')

    def test_layer0_failure_retries_implementer_then_passes(self):
        live_calls = []
        fake_live = fake_live_factory(self.root, self.bench, self.experiments, live_calls)
        env = self.base_env(MOCK_IMPL_MODE='fix-marker')
        with patch.object(verify, 'verify', side_effect=[
                (0, dict(exit_code=0, duration_seconds=0.01)),
                (0, dict(exit_code=0, duration_seconds=0.02)),
            ]), patch.object(orchestrate, 'run_live_instance', side_effect=fake_live):
            code, result = self.run_cli('orchestrate', '--max-rounds', '1', '--focus', 'all',
                                        env=env)
        self.assertEqual(code, 0)
        self.assertEqual(result['status'], 'completed')
        implementers = [call for call in self.calls() if call['role'] == 'implementer']
        self.assertEqual([call['count'] for call in implementers], [1, 2])
        self.assertIn('mock failure detail', implementers[1]['prompt'])
        test_runs = self.test_log.read_text().splitlines()
        self.assertEqual(test_runs, ['policy', 'framework', 'policy', 'framework'])
        self.assertEqual(live_calls, STANDARDS['matrix'])

    def test_layer0_failure_stops_after_bounded_retries(self):
        env = self.base_env(MOCK_IMPL_MODE='never-fix')
        with patch.object(verify, 'verify') as replay, patch.object(orchestrate, 'run_live_instance') as live:
            code, result = self.run_cli('orchestrate', '--max-rounds', '1', env=env)
        self.assertEqual(code, 0)
        self.assertEqual((result['status'], result['reason']), ('stopped', 'tests_failed'))
        implementers = [call for call in self.calls() if call['role'] == 'implementer']
        self.assertEqual([call['count'] for call in implementers], [1, 2, 3])
        self.assertIn('mock failure detail', implementers[1]['prompt'])
        self.assertEqual(self.test_log.read_text().splitlines(),
                         ['policy', 'framework'] * 3)
        replay.assert_not_called()
        live.assert_not_called()
        self.assertIn('mock failure detail', result['summary'])
        self.assertEqual(corpus.load(self.state / 'orchestrator.json')['reason'], 'tests_failed')
        folder = board.round_dir(self.state, board.cursor(self.state))
        self.assertTrue((folder / 'orchestration.json').is_file())

    def test_boundary_gate_blocks_mechanism_edits(self):
        env = self.base_env(MOCK_IMPL_MODE='src')
        with patch.object(verify, 'verify') as replay, patch.object(orchestrate, 'run_live_instance') as live:
            code, result = self.run_cli('orchestrate', '--max-rounds', '1', env=env)
        self.assertEqual(code, 0)
        self.assertEqual((result['status'], result['reason']), ('stopped', 'boundary_violation'))
        self.assertIn('src/bad.py', result['summary'])
        self.assertFalse(self.test_log.exists())
        replay.assert_not_called()
        live.assert_not_called()

    def test_agent_editing_policy_loop_triggers_framework_tests(self):
        live_calls = []
        fake_live = fake_live_factory(self.root, self.bench, self.experiments, live_calls)
        env = self.base_env(MOCK_IMPL_MODE='policy-loop')
        with patch.object(verify, 'verify', side_effect=[
                (0, dict(exit_code=0, duration_seconds=0.01)),
                (0, dict(exit_code=0, duration_seconds=0.02)),
            ]), patch.object(orchestrate, 'run_live_instance', side_effect=fake_live):
            code, result = self.run_cli('orchestrate', '--max-rounds', '1', '--focus', 'all', env=env)
        self.assertEqual(code, 0)
        self.assertEqual(result['status'], 'completed')
        self.assertEqual(self.test_log.read_text().splitlines(), ['policy', 'framework'])
        self.assertTrue(result['rounds'][0]['framework_suite_ran'])

    def test_budget_guard_refuses_live_stage(self):
        for budget, max_spend, expected in ((0, None, 'budget_exhausted'),
                                            (10, 0, 'max_spend_exceeded')):
            with self.subTest(budget=budget, max_spend=max_spend):
                self.reset()
                cursor = board.cursor(self.state)
                cursor['budget_remaining'] = budget
                corpus.dump(self.state / 'cursor.json', cursor)
                args = ['orchestrate', '--max-rounds', '1', '--focus', 'all']
                if max_spend is not None:
                    args += ['--max-spend', str(max_spend)]
                with patch.object(orchestrate, 'run_live_instance') as live:
                    code, result = self.run_cli(*args)
                self.assertEqual(code, 0)
                self.assertEqual((result['status'], result['reason']), ('stopped', expected))
                live.assert_not_called()

    def test_live_circuit_breaker_early_stops_remaining_workloads(self):
        live_calls = []
        fake_live = fake_live_factory(self.root, self.bench, self.experiments, live_calls,
                                      cost=1.0, saved_tool=0.0, authority_tool=1.0)
        with patch.object(verify, 'verify', side_effect=[
                (0, dict(exit_code=0, duration_seconds=0.01)),
                (0, dict(exit_code=0, duration_seconds=0.02)),
            ]), patch.object(orchestrate, 'run_live_instance', side_effect=fake_live):
            code, result = self.run_cli('orchestrate', '--max-rounds', '1', '--focus', 'tool')
        self.assertEqual(code, 0)
        self.assertEqual((result['status'], result['reason']),
                         ('stopped', 'circuit_breaker:tool_no_masking_cost_redline'))
        self.assertEqual(live_calls, STANDARDS['matrix'][:2])
        self.assertEqual(len(result['live_runs']), 2)
        cursor = corpus.load(self.state / 'cursor.json')
        self.assertEqual(cursor['stage'], 'outer_review')
        actual = corpus.load(board.round_dir(self.state, cursor) / 'actual.json')
        self.assertEqual((actual['decision'], actual['expected_gain']), ('early_stop', False))
        self.assertEqual(len(actual['run_ids']), 2)
        index = corpus.load(self.state / 'corpus.json')
        self.assertEqual({row['run_id'] for row in index['runs']},
                         {f'run-{instance}' for instance in STANDARDS['matrix'][:2]})

    def test_planner_stop_or_need_human_hands_off_cleanly(self):
        for decision in ('stop', 'need_human'):
            with self.subTest(decision=decision):
                self.reset()
                env = self.base_env(MOCK_PLANNER_RESPONSE=json.dumps(
                    {'decision': decision, 'reason': 'human review requested'}))
                with patch.object(verify, 'verify') as replay, patch.object(orchestrate, 'run_live_instance') as live:
                    code, result = self.run_cli('orchestrate', '--max-rounds', '1', env=env)
                self.assertEqual(code, 0)
                self.assertEqual((result['status'], result['reason']), ('stopped', decision))
                self.assertIn('human review requested', result['summary'])
                self.assertFalse(self.impl_counter.exists())
                self.assertFalse((self.state / 'rounds').exists())
                self.assertEqual(board.cursor(self.state)['stage'], 'propose')
                replay.assert_not_called()
                live.assert_not_called()


if __name__ == '__main__':
    unittest.main()
