from contextlib import ExitStack, redirect_stdout
from io import StringIO
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import textwrap
import time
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
    seen = {}
    def fake_live(args, state, instance, host=None):
        calls.append(instance)
        seen[instance] = seen.get(instance, 0) + 1
        suffix = '' if seen[instance] == 1 else f'-{seen[instance]}'
        label = f'mock-live-{instance}{suffix}'
        run_id = f'run-{instance}{suffix}'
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
        self.planner_counter = self.root / 'planner.counter'
        self.analyzer_counter = self.root / 'analyzer.counter'
        self.broken = self.root / 'broken.marker'

        self.planner = write_script(self.root, 'planner.py', '''
            import json, os, pathlib, sys
            log = os.environ.get('MOCK_LOG')
            counter = pathlib.Path(os.environ['MOCK_PLANNER_COUNTER'])
            count = int(counter.read_text()) + 1 if counter.exists() else 1
            counter.write_text(str(count))
            if log:
                with open(log, 'a') as handle:
                    handle.write(json.dumps({'role': 'planner', 'count': count, 'prompt': sys.argv[-1]}) + '\\n')
            sequence = os.environ.get('MOCK_PLANNER_RESPONSES')
            if sequence:
                responses = json.loads(sequence)
                response = responses[min(count - 1, len(responses) - 1)]
            else:
                response = os.environ.get('MOCK_PLANNER_RESPONSE') or {
                    'decision': 'continue', 'direction': 'faster tool masking',
                    'objective': 'speed up tool reuse', 'kind': 'general_logic',
                    'last_round_gap_analysis': 'first round baseline check',
                    'findings': {'optimizations': ['improve tool reuse'], 'bugs': [], 'new_ideas': []},
                    'design': 'implement tool reuse improvement',
                    'gain_upper_bound': {'metric': 'tool_mask', 'value': 0.5, 'unit': 'ratio',
                                         'basis': 'saved_tool / (saved_tool + authority_tool)'}}
            print(response if isinstance(response, str) else json.dumps(response))
        ''')
        self.analyzer = write_script(self.root, 'analyzer.py', '''
            import json, os, pathlib, sys
            log = os.environ.get('MOCK_LOG')
            counter = pathlib.Path(os.environ['MOCK_ANALYZER_COUNTER'])
            count = int(counter.read_text()) + 1 if counter.exists() else 1
            counter.write_text(str(count))
            if log:
                with open(log, 'a') as handle:
                    handle.write(json.dumps({'role': 'analyzer', 'count': count, 'prompt': sys.argv[-1]}) + '\\n')
            sequence = os.environ.get('MOCK_ANALYZER_RESPONSES')
            if sequence:
                responses = json.loads(sequence)
                response = responses[min(count - 1, len(responses) - 1)]
            else:
                response = os.environ.get('MOCK_ANALYZER_RESPONSE') or {
                    'action': 'continue', 'reason': 'workload looks healthy'}
            print(response if isinstance(response, str) else json.dumps(response))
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
            elif mode == 'fail':
                print('mock implementer failed', file=sys.stderr)
                sys.exit(3)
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
            'MOCK_PLANNER_COUNTER': str(self.planner_counter),
            'MOCK_ANALYZER_COUNTER': str(self.analyzer_counter),
            'MOCK_BROKEN_MARKER': str(self.broken),
            'POLICY_LOOP_PLANNER_CMD': json.dumps(self.planner),
            'POLICY_LOOP_IMPLEMENTER_CMD': json.dumps(self.implementer),
            'POLICY_LOOP_ANALYZER_CMD': json.dumps(self.analyzer),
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
        self.assertEqual(roles[:2], ['planner', 'implementer'])
        self.assertEqual(roles.count('analyzer'), len(STANDARDS['matrix']))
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

    def test_agent_object_unwraps_pi_ndjson_and_status_envelopes(self):
        pi_stream = '\n'.join([
            json.dumps({'type': 'message_update', 'delta': 'ignored'}),
            json.dumps({'type': 'agent_end', 'messages': [
                {'role': 'user', 'content': [{'type': 'text', 'text': 'ignore me'}]},
                {'role': 'assistant', 'content': [
                    {'type': 'text', 'text': '{"decision":"need_human",'},
                    {'type': 'text', 'text': '"reason":"pi envelope"}'},
                ]},
            ]}),
        ])
        parsed = orchestrate._agent_object(pi_stream)
        self.assertEqual((parsed['decision'], parsed['reason']), ('need_human', 'pi envelope'))
        cases = [
            {'status': 'ok', 'result': json.dumps({'decision': 'stop', 'reason': 'wrapped string'})},
            {'status': 'ok', 'response': {'decision': 'stop', 'reason': 'nested object'}},
            {'status': 'ok', 'content': [{'type': 'text',
                                         'text': json.dumps({'decision': 'need_human', 'reason': 'blocks'})}]},
        ]
        for envelope in cases:
            with self.subTest(envelope=envelope):
                parsed = orchestrate._agent_object(json.dumps(envelope))
                self.assertIn(parsed['decision'], ('stop', 'need_human'))
                self.assertNotEqual(parsed['decision'], 'continue')

    def test_invoke_agent_spills_only_oversized_prompts(self):
        prompts_dir = self.state / 'prompts'
        prefix = 'Read and follow the complete prompt and JSON context in '
        suffix = '. Return only the required JSON object.'
        with patch.object(corpus, 'STATE', self.state), patch.dict(os.environ, self.base_env()):
            orchestrate._invoke_agent('planner', 'small prompt', {}, self.repo)
            self.assertEqual(self.calls()[-1]['prompt'], 'small prompt')
            self.assertFalse(prompts_dir.exists())
            for template, prompt in [(False, 'x' * 140_000), (True, '测' * 33_000)]:
                with self.subTest(template=template):
                    command = [*self.planner, '{prompt}'] if template else self.planner
                    with patch.dict(os.environ, POLICY_LOOP_PLANNER_CMD=json.dumps(command)):
                        result = orchestrate._invoke_agent('planner', prompt, {}, self.repo)
                    self.assertEqual(result['decision'], 'continue')
                    pointer = self.calls()[-1]['prompt']
                    self.assertTrue(pointer.startswith(prefix) and pointer.endswith(suffix))
                    self.assertLess(len(pointer.encode('utf-8')), 1000)
                    path = Path(pointer[len(prefix):-len(suffix)])
                    self.assertEqual(path.parent, prompts_dir)
                    self.assertEqual(path.read_text(encoding='utf-8'), prompt)

    def test_selected_rows_prefers_latest_per_instance_only_without_round_records(self):
        cursor = board.cursor(self.state)
        folder = board.round_dir(self.state, cursor)
        for n in range(20):
            path = self.state / 'live' / f'{20 - n:02d}' / 'metrics.json'
            corpus.dump(path, dict(run_id=f'local-{20 - n:02d}', instance='a', cost=n))
            os.utime(path, (n + 1, n + 1))
        live = orchestrate._live_metrics(self.state)
        index = dict(runs=[
            dict(run_id='local-01', instance='a', live_benchmark=True, recorded_at_ms=0),
            dict(run_id='indexed-old', instance='a', live_benchmark=True, recorded_at_ms=15_000),
            dict(run_id='indexed-only', instance='b', live_benchmark=True, recorded_at_ms=30_000),
            dict(run_id='replay', instance='a', live_benchmark=False, recorded_at_ms=40_000),
        ])
        selected = orchestrate._selected_rows(self.state, index, cursor, live)
        self.assertEqual({row['run_id'] for row in selected}, {'local-01', 'indexed-only'})
        self.assertEqual(next(row['cost'] for row in selected if row['run_id'] == 'local-01'), 19)
        corpus.dump(folder / 'first-pass.json', dict(run_ids=['local-02']))
        corpus.dump(folder / 'actual.json', dict(run_ids=['local-03']))
        selected = orchestrate._selected_rows(self.state, index, cursor, live)
        self.assertEqual([row['run_id'] for row in selected], ['local-02', 'local-03'])
        corpus.dump(folder / 'first-pass.json', dict(run_ids=[]))
        corpus.dump(folder / 'actual.json', dict(run_ids=[]))
        self.assertEqual(orchestrate._selected_rows(self.state, index, cursor, live), [])

    def test_load_boards_summarizes_time_ledger_without_raw_samples(self):
        path = self.state / 'reviews/01-time.json'
        corpus.dump(path, dict(
            matrix=['a'], baseline_policy='serial', main_policy_version='tool_only@test',
            excluded_startup_failures=dict(count=0, run_ids=[]), cohorts=[dict(
                model='mock', environment='mock', driver='mock', thinking='high',
                baseline={'a': dict(runs=1, median_seconds=10, pass_rate=1, mean_cost=0.1)},
                comparisons={'tool_only@test': dict(tier_b='PASS', metrics=dict(matrix_speedup=2),
                                                    failed=[], incomplete=[],
                                                    workloads={'a': dict(run_ids=['x' * 140_000])})},
            )],
        ))
        snapshot = orchestrate._load_boards(self.state)['01-time']
        self.assertEqual(snapshot['path'], str(path))
        self.assertLess(len(json.dumps(snapshot).encode('utf-8')), 2000)
        comparison = snapshot['summary']['cohorts'][0]['comparisons']['tool_only@test']
        self.assertEqual((comparison['tier_b'], comparison['metrics']['matrix_speedup']), ('PASS', 2))

    def test_budget_guard_stops_mid_round_before_next_workload(self):
        live_calls = []
        fake_live = fake_live_factory(self.root, self.bench, self.experiments, live_calls, cost=0.6)
        cursor = board.cursor(self.state)
        cursor['budget_remaining'] = 1.0
        corpus.dump(self.state / 'cursor.json', cursor)
        with patch.object(verify, 'verify', side_effect=[
                (0, dict(exit_code=0, duration_seconds=0.01)),
                (0, dict(exit_code=0, duration_seconds=0.02)),
            ]), patch.object(orchestrate, 'run_live_instance', side_effect=fake_live):
            code, result = self.run_cli('orchestrate', '--max-rounds', '1', '--focus', 'all')
        self.assertEqual(code, 0)
        self.assertEqual((result['status'], result['reason']), ('stopped', 'budget_exhausted'))
        self.assertEqual(live_calls, STANDARDS['matrix'][:2])
        cursor = corpus.load(self.state / 'cursor.json')
        actual = corpus.load(board.round_dir(self.state, cursor) / 'actual.json')
        self.assertEqual((actual['decision'], actual['expected_gain']), ('early_stop', False))
        self.assertEqual(len(actual['run_ids']), 2)

    def test_breaker_checks_local_logs_status_and_wall_timeout(self):
        cb = orchestrate._cfg(STANDARDS)['circuit_breaker']
        for filename in ('events.jsonl', 'live-stderr.log', 'acceptance.log'):
            with self.subTest(filename=filename):
                with tempfile.TemporaryDirectory() as temp:
                    output = Path(temp)
                    (output / filename).write_text('fatal: repository is not owned by the current user\n')
                    run = dict(output=str(output), error='', status='succeeded', passed=True,
                               wall_seconds=1, timing={})
                    tracker = dict(completed=0, passed=0, timeouts=0, consecutive_unmasked=0,
                                   unmasked_cost=0.0)
                    self.assertEqual(
                        orchestrate._breaker_trip(tracker, run, 'all', cb, timeout_limit=900),
                        'startup_or_environment_error')
        for run, timeout_limit in (
            (dict(status='timed_out', passed=False, error='', wall_seconds=1, timing={}), 900),
            (dict(status='succeeded', passed=True, error='', wall_seconds=900, timing={}), 900),
        ):
            with self.subTest(run=run):
                tracker = dict(completed=0, passed=0, timeouts=0, consecutive_unmasked=0,
                               unmasked_cost=0.0)
                self.assertEqual(orchestrate._breaker_trip(tracker, run, 'all', cb, timeout_limit=timeout_limit),
                                 'timeout_redline')

    def test_expected_gain_differentiates_tool_and_model_focus(self):
        instance = STANDARDS['matrix'][0]
        base = dict(instance=instance, model='mock', environment='mock', driver='mock', thinking='high',
                    wall_seconds=100, status='succeeded', acceptance_exit=0, live_benchmark=True,
                    policy='serial-baseline')
        corpus.dump(self.state / 'corpus.json', dict(version=2, runs=[base], overview=dict(errors=[])))
        tool_only = dict(instance=instance, model='mock', environment='mock', driver='mock', thinking='high',
                         wall_seconds=100, passed=True, timing=dict(saved_tool_seconds=0.4,
                                                                    saved_model_seconds=0.0), tool_mask=0.3)
        self.assertTrue(orchestrate._expected_gain([tool_only], 'tool', self.state, STANDARDS))
        self.assertFalse(orchestrate._expected_gain([tool_only], 'model', self.state, STANDARDS))
        model_saved = dict(tool_only, timing=dict(saved_tool_seconds=0.0, saved_model_seconds=0.2), tool_mask=0)
        self.assertTrue(orchestrate._expected_gain([model_saved], 'model', self.state, STANDARDS))
        failed_model = dict(model_saved, passed=False)
        self.assertFalse(orchestrate._expected_gain([failed_model], 'model', self.state, STANDARDS))
        faster = dict(model_saved, wall_seconds=50, timing=dict(saved_tool_seconds=0.0, saved_model_seconds=0.0),
                      tool_mask=0, passed=True)
        self.assertTrue(orchestrate._expected_gain([faster], 'model', self.state, STANDARDS))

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
        self.assertEqual(board.cursor(self.state)['stage'], 'propose')
        folder = board.round_dir(self.state, board.cursor(self.state))
        self.assertTrue((folder / 'orchestration.json').is_file())

    def test_boundary_gate_blocks_mechanism_edits(self):
        env = self.base_env(MOCK_IMPL_MODE='src')
        with patch.object(verify, 'verify') as replay, patch.object(orchestrate, 'run_live_instance') as live:
            code, result = self.run_cli('orchestrate', '--max-rounds', '1', env=env)
        self.assertEqual(code, 0)
        self.assertEqual((result['status'], result['reason']), ('stopped', 'boundary_violation'))
        self.assertIn('src/bad.py', result['summary'])
        self.assertEqual(board.cursor(self.state)['stage'], 'propose')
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

    def test_pre_verify_failure_cursor_resumes_and_prompt_forbids_subagents(self):
        with patch.object(verify, 'verify') as replay, patch.object(orchestrate, 'run_live_instance') as live:
            code, result = self.run_cli('orchestrate', '--max-rounds', '1',
                                        env=self.base_env(MOCK_IMPL_MODE='fail'))
        self.assertEqual(code, 0)
        self.assertEqual((result['status'], result['reason']), ('stopped', 'implementer_failed'))
        self.assertEqual(board.cursor(self.state)['stage'], 'propose')
        replay.assert_not_called()
        live.assert_not_called()
        live_calls = []
        fake_live = fake_live_factory(self.root, self.bench, self.experiments, live_calls)
        with patch.object(verify, 'verify', side_effect=[
                (0, dict(exit_code=0, duration_seconds=0.01)),
                (0, dict(exit_code=0, duration_seconds=0.02)),
            ]), patch.object(orchestrate, 'run_live_instance', side_effect=fake_live):
            code, result = self.run_cli('orchestrate', '--max-rounds', '1', '--focus', 'all',
                                        env=self.base_env(MOCK_IMPL_MODE='policy'))
        self.assertEqual(code, 0)
        self.assertEqual(result['status'], 'completed')
        self.assertEqual(result['rounds'][0]['round'], 2)
        implementers = [call for call in self.calls() if call['role'] == 'implementer']
        self.assertTrue(any('Do NOT invoke any subagents or delegated tasks.' in call['prompt']
                            for call in implementers))

    def test_planner_stop_or_need_human_hands_off_cleanly(self):
        cases = [
            ('stop', json.dumps({'decision': 'stop', 'reason': 'human review requested'})),
            ('need_human', json.dumps({'decision': 'need_human', 'reason': 'human review requested'})),
            ('stop', json.dumps({'status': 'ok', 'result': json.dumps(
                {'decision': 'stop', 'reason': 'human review requested'})})),
        ]
        for decision, response in cases:
            with self.subTest(decision=decision, response=response):
                self.reset()
                env = self.base_env(MOCK_PLANNER_RESPONSE=response)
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

    def test_goals_priority_and_policy_are_forwarded(self):
        live_policies = []
        base_live = fake_live_factory(self.root, self.bench, self.experiments, [])
        def fake_live(args, state, instance, host=None):
            live_policies.append(args.policy)
            return base_live(args, state, instance, host=host)
        verify_args = []
        def fake_verify(a, state, standards):
            verify_args.append(a)
            return (0, dict(exit_code=0, duration_seconds=0.01))
        with patch.object(verify, 'verify', side_effect=fake_verify), \
                patch.object(orchestrate, 'run_live_instance', side_effect=fake_live):
            code, result = self.run_cli(
                'orchestrate', '--max-rounds', '1', '--focus', 'all',
                '--goal', 'custom total goal', '--priority', 'custom priority focus',
                '--policy', 'tool_only', '--model', 'mock', '--spec-model', 'mock')
        self.assertEqual(code, 0)
        self.assertEqual(result['status'], 'completed')
        planner = next(c for c in self.calls() if c['role'] == 'planner')
        for token in ('custom total goal', 'custom priority focus', '"policy": "tool_only"',
                      '"effective_focus": "tool"'):
            self.assertIn(token, planner['prompt'])
        implementer = next(c for c in self.calls() if c['role'] == 'implementer')
        self.assertIn('custom total goal', implementer['prompt'])
        self.assertIn('tool_only', implementer['prompt'])
        analyzer = next(c for c in self.calls() if c['role'] == 'analyzer')
        self.assertIn('custom total goal', analyzer['prompt'])
        self.assertIn('tool_only', analyzer['prompt'])
        self.assertTrue(verify_args)
        self.assertTrue(all(a.policy == 'tool_only' for a in verify_args))
        self.assertEqual(set(live_policies), {'tool_only'})
        diagnosis = corpus.load(self.state / 'reviews/diagnosis.json')
        self.assertEqual(diagnosis['goals'],
                         {'goal': 'custom total goal', 'priority': 'custom priority focus'})
        self.assertEqual((diagnosis['policy'], diagnosis['effective_focus']), ('tool_only', 'tool'))
        folder = board.round_dir(self.state, board.cursor(self.state))
        plan = corpus.load(folder / 'plan.json')
        proposal = yaml.safe_load((folder / 'proposal.yaml').read_text())
        self.assertEqual(plan['goals'], diagnosis['goals'])
        self.assertEqual(plan['policy'], 'tool_only')
        self.assertEqual((proposal['goal'], proposal['priority'], proposal['policy']),
                         ('custom total goal', 'custom priority focus', 'tool_only'))
        deviation = corpus.load(folder / 'deviation.json')
        self.assertEqual(deviation['goals'], diagnosis['goals'])
        self.assertEqual(deviation['policy'], 'tool_only')

    def test_verify_stage_reads_selected_policy_directory(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            for name in ('coding', 'tool_only'):
                directory = root / 'assets/policy' / name
                directory.mkdir(parents=True)
                (directory / 'policy.yaml').write_text(yaml.safe_dump(
                    {'requires': {'models': ['old-model']}, 'files': ['p.py']}))
                (directory / 'p.py').write_text(f'NAME = {name!r}\n')
            lib = root / 'policy_lib/ascout_policy'
            lib.mkdir(parents=True)
            (lib / '__init__.py').write_text('')
            (lib / 'schema.py').write_text('X = 1\n')
            with patch.object(verify, 'ROOT', root):
                dest = root / 'staged'
                cfg = yaml.safe_load(verify.stage('WORKTREE', dest, 'new-model', 'tool_only').read_text())
                self.assertEqual(cfg['requires']['models'], ['new-model'])
                self.assertIn("NAME = 'tool_only'", (dest / 'p.py').read_text())

    def test_step2_quick_and_round_failures_retry_implementer_until_green(self):
        live_calls = []
        fake_live = fake_live_factory(self.root, self.bench, self.experiments, live_calls)
        responses = [
            (1, {'exit_code': 1, 'error': 'mock quick regression', 'added_errors': 1, 'incomplete': 0}),
            (0, {'exit_code': 0, 'duration_seconds': 0.01}),
            (1, {'exit_code': 1, 'error': 'mock round regression', 'added_errors': 2, 'incomplete': 0}),
            (0, {'exit_code': 0, 'duration_seconds': 0.01}),
            (0, {'exit_code': 0, 'duration_seconds': 0.02}),
        ]
        with patch.object(verify, 'verify', side_effect=responses) as replay, \
                patch.object(orchestrate, 'run_live_instance', side_effect=fake_live):
            code, result = self.run_cli('orchestrate', '--max-rounds', '1', '--focus', 'all')
        self.assertEqual(code, 0)
        self.assertEqual(result['status'], 'completed')
        self.assertEqual(replay.call_count, 5)
        implementers = [c for c in self.calls() if c['role'] == 'implementer']
        self.assertEqual([c['count'] for c in implementers], [1, 2, 3])
        self.assertIn('mock quick regression', implementers[1]['prompt'])
        self.assertIn('mock round regression', implementers[2]['prompt'])
        self.assertEqual(live_calls, STANDARDS['matrix'])

    def test_step2_incomplete_exit2_stops_without_retry(self):
        with patch.object(verify, 'verify', return_value=(2, {
                'exit_code': 2, 'error': 'incomplete env', 'incomplete': 1})) as replay, \
                patch.object(orchestrate, 'run_live_instance') as live:
            code, result = self.run_cli('orchestrate', '--max-rounds', '1', '--focus', 'all')
        self.assertEqual(code, 0)
        self.assertEqual((result['status'], result['reason']), ('stopped', 'quick_verify_incomplete'))
        self.assertEqual(replay.call_count, 1)
        implementers = [c for c in self.calls() if c['role'] == 'implementer']
        self.assertEqual(len(implementers), 1)
        live.assert_not_called()
        self.assertEqual(board.cursor(self.state)['stage'], 'outer_review')

    def test_step3_pipeline_overlaps_next_workload_with_analysis(self):
        marker_dir = self.root / 'pipeline'
        marker_dir.mkdir()
        pipeline_analyzer = write_script(self.root, 'pipeline_analyzer.py', '''
            import json, os, pathlib, sys, time
            base = pathlib.Path(os.environ['MOCK_PIPELINE_DIR'])
            called = base / 'analyzer_called'
            if not called.exists():
                called.write_text('1')
                (base / 'analyzer_started').write_text('1')
                deadline = time.monotonic() + 3
                while not (base / 'next_started').exists() and time.monotonic() < deadline:
                    time.sleep(0.01)
                (base / 'saw_next').write_text('1' if (base / 'next_started').exists() else '0')
                (base / 'analyzer_done').write_text('1')
            else:
                (base / 'analyzer_done').write_text('1')
            print(json.dumps({'action': 'continue', 'reason': 'overlapped ok'}))
        ''')
        live_calls = []
        base_live = fake_live_factory(self.root, self.bench, self.experiments, [])
        next_instance = STANDARDS['matrix'][1]
        def fake_live(args, state, instance, host=None):
            live_calls.append(instance)
            if instance == next_instance:
                (marker_dir / 'next_started').write_text('1')
                deadline = time.monotonic() + 3
                while not (marker_dir / 'analyzer_done').exists() and time.monotonic() < deadline:
                    time.sleep(0.01)
                (marker_dir / 'next_finished').write_text('1')
            return base_live(args, state, instance, host=host)
        env = self.base_env()
        env['POLICY_LOOP_ANALYZER_CMD'] = json.dumps(pipeline_analyzer)
        env['MOCK_PIPELINE_DIR'] = str(marker_dir)
        with patch.object(verify, 'verify', return_value=(0, dict(exit_code=0, duration_seconds=0.01))), \
                patch.object(orchestrate, 'run_live_instance', side_effect=fake_live):
            code, result = self.run_cli('orchestrate', '--max-rounds', '1', '--focus', 'all', env=env)
        self.assertEqual(code, 0)
        self.assertEqual(result['status'], 'completed')
        self.assertEqual((marker_dir / 'saw_next').read_text(), '1')
        self.assertTrue((marker_dir / 'next_finished').is_file())
        self.assertEqual(live_calls, STANDARDS['matrix'])
        folder = board.round_dir(self.state, board.cursor(self.state))
        analyses = corpus.load(folder / 'live_analysis.json')
        self.assertEqual(len(analyses), len(STANDARDS['matrix']))
        self.assertTrue(all(record['action'] == 'continue' for record in analyses))

    def test_step3_patch_reclaims_pipeline_and_revalidates_then_continues(self):
        live_calls = []
        fake_live = fake_live_factory(self.root, self.bench, self.experiments, live_calls)
        verify_calls = []
        def fake_verify(a, state, standards):
            verify_calls.append((a.quick, a.round))
            return (0, dict(exit_code=0, duration_seconds=0.01))
        env = self.base_env(MOCK_ANALYZER_RESPONSES=json.dumps([
            {'action': 'patch', 'reason': 'implementation bug', 'issue': 'bad tool mask',
             'patch_instruction': 'fix bug now'},
            {'action': 'continue', 'reason': 'ok'},
        ]))
        with patch.object(verify, 'verify', side_effect=fake_verify), \
                patch.object(orchestrate, 'run_live_instance', side_effect=fake_live):
            code, result = self.run_cli('orchestrate', '--max-rounds', '1', '--focus', 'all', env=env)
        self.assertEqual(code, 0)
        self.assertEqual(result['status'], 'completed')
        self.assertEqual(live_calls, STANDARDS['matrix'])
        self.assertEqual(len(verify_calls), 4)
        implementers = [c for c in self.calls() if c['role'] == 'implementer']
        self.assertEqual([c['count'] for c in implementers], [1, 2])
        self.assertIn('Live analysis requested a patch', implementers[1]['prompt'])
        self.assertIn('fix bug now', implementers[1]['prompt'])
        self.assertEqual(result['rounds'][0]['live_patches'], 1)
        folder = board.round_dir(self.state, board.cursor(self.state))
        analyses = corpus.load(folder / 'live_analysis.json')
        self.assertTrue(any(r['action'] == 'patch' and r['source'] == 'agent' for r in analyses))
        self.assertTrue(any(r['source'] == 'pipeline_reclaim' for r in analyses))
        self.assertEqual(corpus.load(folder / 'actual.json')['decision'], 'continue')

    def test_step3_early_stop_reclaims_inflight_and_skips_remaining(self):
        live_calls, completed = [], []
        base_live = fake_live_factory(self.root, self.bench, self.experiments, [])
        def fake_live(args, state, instance, host=None):
            live_calls.append(instance)
            if instance == STANDARDS['matrix'][1]:
                time.sleep(0.1)
            result = base_live(args, state, instance, host=host)
            completed.append(instance)
            return result
        env = self.base_env(MOCK_ANALYZER_RESPONSE=json.dumps({'action': 'early_stop', 'reason': 'no gain'}))
        with patch.object(verify, 'verify', return_value=(0, dict(exit_code=0, duration_seconds=0.01))), \
                patch.object(orchestrate, 'run_live_instance', side_effect=fake_live):
            code, result = self.run_cli('orchestrate', '--max-rounds', '1', '--focus', 'all', env=env)
        self.assertEqual(code, 0)
        self.assertEqual((result['status'], result['reason']),
                         ('stopped', 'analyzer_early_stop:no gain'))
        self.assertEqual(live_calls, STANDARDS['matrix'][:2])
        self.assertEqual(completed, STANDARDS['matrix'][:2])
        cursor = board.cursor(self.state)
        self.assertEqual(cursor['stage'], 'outer_review')
        folder = board.round_dir(self.state, cursor)
        actual = corpus.load(folder / 'actual.json')
        self.assertEqual((actual['decision'], actual['expected_gain']), ('early_stop', False))
        self.assertEqual(set(actual['run_ids']),
                         {f'run-{instance}' for instance in STANDARDS['matrix'][:2]})
        analyses = corpus.load(folder / 'live_analysis.json')
        self.assertEqual(len(analyses), 2)
        self.assertEqual(analyses[0]['action'], 'early_stop')
        self.assertEqual(analyses[1]['source'], 'pipeline_reclaim')
        self.assertTrue((folder / 'deviation.json').is_file())

    def test_step4_deviation_feeds_next_round_planner_and_plan_files(self):
        live_calls = []
        fake_live = fake_live_factory(self.root, self.bench, self.experiments, live_calls)
        plan1 = {
            'decision': 'continue', 'direction': 'improve tool', 'objective': 'improve tool',
            'kind': 'general_logic', 'last_round_gap_analysis': 'first round: no previous deviation',
            'findings': {'optimizations': ['opt1'], 'bugs': ['bug1'], 'new_ideas': ['idea1']},
            'design': 'design one',
            'gain_upper_bound': {'metric': 'tool_mask', 'value': 0.8, 'unit': 'ratio',
                                 'basis': 'saved/(saved+authority) upper bound'},
        }
        plan2 = dict(plan1, last_round_gap_analysis='round1 missed bound because measured 0.25 < 0.8',
                     gain_upper_bound={'metric': 'tool_mask', 'value': 0.9, 'unit': 'ratio',
                                       'basis': 'next bound'})
        env = self.base_env(MOCK_PLANNER_RESPONSES=json.dumps([json.dumps(plan1), json.dumps(plan2)]))
        with patch.object(verify, 'verify', return_value=(0, dict(exit_code=0, duration_seconds=0.01))), \
                patch.object(orchestrate, 'run_live_instance', side_effect=fake_live):
            code, result = self.run_cli('orchestrate', '--max-rounds', '2', '--focus', 'all',
                                        '--model', 'mock', '--spec-model', 'mock', env=env)
        self.assertEqual(code, 0)
        self.assertEqual((result['status'], result['reason']), ('completed', 'max_rounds'))
        self.assertEqual(len(result['rounds']), 2)
        planners = [c for c in self.calls() if c['role'] == 'planner']
        self.assertEqual([c['count'] for c in planners], [1, 2])
        second_prompt = planners[1]['prompt']
        self.assertIn('"expected": 0.8', second_prompt)
        self.assertIn('0.55', second_prompt)
        self.assertIn('"previous_live_analysis"', second_prompt)
        self.assertIn(f'run-{STANDARDS["matrix"][0]}', second_prompt)
        folder1, folder2 = self.state / 'rounds/0001', self.state / 'rounds/0002'
        plan_json = corpus.load(folder1 / 'plan.json')
        proposal = yaml.safe_load((folder1 / 'proposal.yaml').read_text())
        for key in ('last_round_gap_analysis', 'findings', 'design', 'gain_upper_bound'):
            self.assertIn(key, plan_json)
            self.assertIn(key, proposal)
        self.assertEqual(plan_json['findings'], plan1['findings'])
        self.assertEqual(plan_json['gain_upper_bound']['value'], 0.8)
        dev1 = corpus.load(folder1 / 'deviation.json')
        dev2 = corpus.load(folder2 / 'deviation.json')
        self.assertEqual(dev1['round'], 1)
        self.assertEqual(dev1['comparison']['expected'], 0.8)
        self.assertAlmostEqual(dev1['comparison']['actual'], 0.25)
        self.assertAlmostEqual(dev1['comparison']['gap'], 0.55)
        self.assertIs(dev1['comparison']['met'], False)
        self.assertEqual(corpus.load(self.state / 'reviews/deviation.json')['round'], 2)
        self.assertEqual(dev2['comparison']['expected'], 0.9)
        self.assertEqual(corpus.load(folder2 / 'plan.json')['last_round_gap_analysis'],
                         plan2['last_round_gap_analysis'])


    def _seed_historical_run(self, events, run_id='seed-run', instance=None):
        instance = instance or STANDARDS['matrix'][0]
        run_dir = self.root / run_id
        run_dir.mkdir(parents=True, exist_ok=True)
        (run_dir / 'events.jsonl').write_text(''.join(json.dumps(event) + '\n' for event in events))
        row = dict(
            run_id=run_id, instance=instance, policy='coding', model='mock', environment='mock',
            driver='mock', thinking='high', live_benchmark=True, replay_full=False,
            diagnostic_only=False, invalid=False, status='succeeded', acceptance_exit=0,
            wall_seconds=10, cost=0.1, candidate_starts=0, snippets={}, failure_reason=None,
            timing=dict(saved_tool_seconds=0.0, authority_tool_seconds=1.0,
                        saved_model_seconds=0.0, authority_model_seconds=1.0,
                        authority_model_count=1),
            run_dir=str(run_dir),
        )
        corpus.dump(self.state / 'corpus.json',
                    dict(version=2, runs=[row], overview=dict(errors=[])))
        return run_dir

    def test_claim_rejected_low_gain_stops_before_implementer(self):
        events = [
            dict(message='task_started', t_ms=0),
            dict(message='action_started', branch_id='authority', action_id='m1',
                 action_kind='model_inference', t_ms=0, arguments={'model': 'mock'}),
            dict(message='action_finished', branch_id='authority', action_id='m1',
                 action_kind='model_inference', t_ms=1000, status='succeeded'),
            dict(message='action_started', branch_id='authority', action_id='t1',
                 action_kind='tool_execution', t_ms=1000, name='bash',
                 arguments={'command': 'pytest -q'}),
            dict(message='action_finished', branch_id='authority', action_id='t1',
                 action_kind='tool_execution', t_ms=2000, status='succeeded'),
            dict(message='task_completed', branch_id='authority', t_ms=2000, status='succeeded'),
        ]
        self._seed_historical_run(events)
        plan = {
            'decision': 'continue', 'direction': 'fix writes', 'objective': 'fix writes',
            'kind': 'general_logic', 'design': 'x',
            'gain_upper_bound': {'metric': 'tool_mask', 'value': 0.5, 'unit': 'ratio', 'basis': 'x'},
            'track': 'local_fact_table',
            'claim': {'target_filter': {'action_type': 'write_tool'},
                      'decision_surface': 'tool masking',
                      'expected_transition': 'mask writes',
                      'non_regression_scope': {'benefited': True}},
        }
        env = self.base_env(MOCK_PLANNER_RESPONSE=json.dumps(plan))
        code, result = self.run_cli('orchestrate', '--max-rounds', '1', '--focus', 'all',
                                    '--dry-run', env=env)
        self.assertEqual(code, 0)
        self.assertEqual((result['status'], result['reason']),
                         ('stopped', 'claim_rejected_low_gain'))
        roles = [call['role'] for call in self.calls()]
        self.assertEqual(roles, ['planner'])
        folder = board.round_dir(self.state, board.cursor(self.state))
        evaluation = corpus.load(folder / 'claim_evaluation.json')
        self.assertTrue(evaluation['rejected'])
        self.assertEqual(evaluation['matched_count'], 0)
        self.assertEqual(board.cursor(self.state)['stage'], 'propose')

    def test_holistic_exploration_validation_and_pilot_instances(self):
        missing = {
            'decision': 'continue', 'direction': 'holistic', 'objective': 'holistic',
            'kind': 'general_logic', 'design': 'x',
            'gain_upper_bound': {'metric': 'tool_mask', 'value': 0.5, 'unit': 'ratio', 'basis': 'x'},
            'track': 'holistic_exploration',
        }
        env = self.base_env(MOCK_PLANNER_RESPONSE=json.dumps(missing))
        code, result = self.run_cli('orchestrate', '--max-rounds', '1', '--focus', 'all',
                                    '--dry-run', env=env)
        self.assertEqual(code, 0)
        self.assertEqual((result['status'], result['reason']),
                         ('stopped', 'holistic_exploration_incomplete'))
        self.assertNotIn('implementer', [call['role'] for call in self.calls()])

        self.reset()
        live_calls = []
        fake_live = fake_live_factory(self.root, self.bench, self.experiments, live_calls)
        pilot = STANDARDS['matrix'][0]
        valid = dict(
            missing, track='holistic_exploration',
            timeline_basis='compress model wait by 2s per task',
            pilot_instances=[pilot],
            fact_table_gap=['model latency dimension'],
        )
        env = self.base_env(MOCK_PLANNER_RESPONSE=json.dumps(valid))
        with patch.object(verify, 'verify', side_effect=[
                (0, dict(exit_code=0, duration_seconds=0.01)),
                (0, dict(exit_code=0, duration_seconds=0.02)),
            ]), patch.object(orchestrate, 'run_live_instance', side_effect=fake_live):
            code, result = self.run_cli('orchestrate', '--max-rounds', '1', '--focus', 'all',
                                        '--model', 'mock', '--spec-model', 'mock', env=env)
        self.assertEqual(code, 0)
        self.assertEqual((result['status'], result['reason']), ('completed', 'max_rounds'))
        self.assertEqual(live_calls, [pilot])

    def test_formal_claim_verification_blocks_conflicting_claim_before_coding(self):
        plan = {
            'decision': 'continue', 'direction': 'write change', 'objective': 'write change',
            'kind': 'general_logic', 'design': 'x',
            'gain_upper_bound': {'metric': 'tool_mask', 'value': 0.5, 'unit': 'ratio', 'basis': 'x'},
            'track': 'local_fact_table',
            'claim': {'target_filter': {'action_type': 'write_tool'},
                      'decision_surface': 'write surface',
                      'expected_transition': 'change writes',
                      'non_regression_scope': {'action_type': 'write_tool'}},
        }
        env = self.base_env(MOCK_PLANNER_RESPONSE=json.dumps(plan))
        code, result = self.run_cli('orchestrate', '--max-rounds', '1', '--focus', 'all',
                                    '--dry-run', env=env)
        self.assertEqual(code, 0)
        self.assertEqual((result['status'], result['reason']),
                         ('stopped', 'formal_verification_failed'))
        self.assertEqual([call['role'] for call in self.calls()], ['planner'])
        folder = board.round_dir(self.state, board.cursor(self.state))
        formal = corpus.load(folder / 'formal_claim_verification.json')
        self.assertFalse(formal['passed'])
        self.assertTrue(any(isinstance(c, dict) and c.get('solver') == 'z3'
                            for c in formal['counterexamples']))

    def test_layer0_formal_failure_feeds_counterexamples_to_retry_loop(self):
        passed = dict(passed=True, status='passed', tool='formal_verify',
                      checked_properties=['invariants'], counterexamples=[], unavailable=[])
        failed = dict(passed=False, status='failed', tool='formal_verify',
                      checked_properties=['invariants'],
                      counterexamples=['minimal-counterexample'], unavailable=[])
        with patch.object(orchestrate.formal_verify, 'verify_claim',
                          side_effect=[passed, failed, passed]), \
                patch.object(verify, 'verify', side_effect=[
                    (0, dict(exit_code=0, duration_seconds=0.01)),
                    (0, dict(exit_code=0, duration_seconds=0.02)),
                ]), patch.object(orchestrate, 'run_live_instance') as live:
            code, result = self.run_cli('orchestrate', '--max-rounds', '1', '--focus', 'all',
                                        '--dry-run')
        self.assertEqual(code, 0)
        self.assertEqual((result['status'], result['reason']), ('stopped', 'dry_run'))
        implementers = [call for call in self.calls() if call['role'] == 'implementer']
        self.assertEqual([call['count'] for call in implementers], [1, 2])
        self.assertIn('minimal-counterexample', implementers[1]['prompt'])
        live.assert_not_called()

    def test_fact_table_diagnose_cli_and_bidirectional_deviation(self):
        live_calls = []
        fake_live = fake_live_factory(self.root, self.bench, self.experiments, live_calls)
        plan = {
            'decision': 'continue', 'direction': 'mask pytest', 'objective': 'mask pytest',
            'kind': 'general_logic', 'design': 'x',
            'last_round_gap_analysis': 'first round',
            'findings': {'optimizations': ['mask pytest'], 'bugs': [], 'new_ideas': []},
            'gain_upper_bound': {'metric': 'tool_mask', 'value': 0.8, 'unit': 'ratio',
                                 'basis': 'saved/(saved+authority)'},
            'track': 'local_fact_table',
            'claim': {'target_filter': {'action_type': 'test_build_tool'},
                      'decision_surface': 'tool masking',
                      'expected_transition': 'mask pytest',
                      'non_regression_scope': {}},
        }
        env = self.base_env(MOCK_PLANNER_RESPONSE=json.dumps(plan))
        with patch.object(verify, 'verify', side_effect=[
                (0, dict(exit_code=0, duration_seconds=0.01)),
                (0, dict(exit_code=0, duration_seconds=0.02)),
            ]), patch.object(orchestrate, 'run_live_instance', side_effect=fake_live):
            code, result = self.run_cli('orchestrate', '--max-rounds', '1', '--focus', 'all',
                                        '--model', 'mock', '--spec-model', 'mock', env=env)
        self.assertEqual(code, 0)
        self.assertEqual((result['status'], result['reason']), ('completed', 'max_rounds'))
        folder = self.state / 'rounds/0001'
        deviation = corpus.load(folder / 'deviation.json')
        self.assertEqual(deviation['classification'], 'underperformed')
        self.assertEqual(deviation['fact_version'], '1.0')
        self.assertIn('attribution_consistency', deviation)
        self.assertIn('distribution_shift', deviation)
        self.assertIn('cross_task_replication', deviation)
        self.assertIn('coincidence_flags', deviation)
        self.assertGreater(deviation['round_fact_row_count'], 0)
        self.assertAlmostEqual(
            deviation['attribution_consistency']['target_saved_seconds'], 0.3 * len(STANDARDS['matrix']))
        self.assertEqual(deviation['cross_task_replication']['tasks_total'], len(STANDARDS['matrix']))

        self.assertTrue((self.state / 'reviews/fact_table.json').is_file())
        self.assertTrue((folder / 'fact_table.json').is_file())
        self.assertTrue((folder / 'counterexamples.json').is_file())

        code, diag = self.run_cli('diagnose', '--focus', 'all')
        self.assertEqual(code, 0)
        full_table = corpus.load(self.state / 'reviews/fact_table.json')
        self.assertGreater(len(full_table['rows']), 0)
        self.assertGreater(len(corpus.load(folder / 'fact_table.json')['rows']), 0)
        self.assertIn('fact_table', diag)
        self.assertEqual(diag['fact_table']['fact_version'], '1.0')
        self.assertIn('fact_table_path', diag['fact_table'])
        self.assertIn('action_type_break_stage_summary', diag['fact_table'])
        self.assertIn('top_unbenefited_rows', diag['fact_table'])
        self.assertLessEqual(len(diag['fact_table']['top_unbenefited_rows']), 20)
        self.assertNotIn('rows', diag['fact_table'])
        self.assertIn('time_shares', diag)
        self.assertIn('timeline_summary', diag)
        self.assertIn('relative_to_tool', diag['time_shares'])
        self.assertIn('relative_to_model', diag['time_shares'])
        self.assertIn('relative_to_total', diag['time_shares'])
        saved_diag = corpus.load(self.state / 'reviews/diagnosis.json')
        self.assertEqual(saved_diag['fact_table'], diag['fact_table'])
        self.assertNotIn('rows', saved_diag['fact_table'])

        code, facts = self.run_cli('facts')
        self.assertEqual(code, 0)
        self.assertEqual(facts['fact_version'], '1.0')
        self.assertGreater(facts['row_count'], 0)
        self.assertTrue(all(row['fact_version'] == '1.0' for row in facts['rows']))

        claim = json.dumps({'target_filter': {'action_type': 'test_build_tool'},
                            'non_regression_scope': {}})
        code, evaluated = self.run_cli('evaluate-claim', '--claim', claim)
        self.assertEqual(code, 0)
        self.assertEqual(evaluated['fact_version'], '1.0')
        self.assertGreater(evaluated['matched_count'], 0)
        self.assertIn('realistic_saved_seconds', evaluated)
        self.assertIn('counterexamples', evaluated)
        self.assertIn('contradicting_samples', evaluated['counterexamples'])
        self.assertIn('boundary_risk_samples', evaluated['counterexamples'])
        self.assertIn('formal_verification', evaluated)
        self.assertTrue(evaluated['formal_verification']['passed'])


    def test_holistic_track_skips_local_claim_gate_even_with_require_claim(self):
        events = [
            dict(message='task_started', t_ms=0),
            dict(message='action_started', branch_id='authority', action_id='m1',
                 action_kind='model_inference', t_ms=0, arguments={'model': 'mock'}),
            dict(message='action_finished', branch_id='authority', action_id='m1',
                 action_kind='model_inference', t_ms=1000, status='succeeded'),
            dict(message='action_started', branch_id='authority', action_id='t1',
                 action_kind='tool_execution', t_ms=1000, name='bash',
                 arguments={'command': 'pytest -q'}),
            dict(message='action_finished', branch_id='authority', action_id='t1',
                 action_kind='tool_execution', t_ms=2000, status='succeeded'),
            dict(message='task_completed', branch_id='authority', t_ms=2000, status='succeeded'),
        ]
        self._seed_historical_run(events)
        pilot = STANDARDS['matrix'][0]
        base_plan = {
            'decision': 'continue', 'direction': 'holistic', 'objective': 'holistic',
            'kind': 'general_logic', 'design': 'x',
            'gain_upper_bound': {'metric': 'tool_mask', 'value': 0.5, 'unit': 'ratio', 'basis': 'x'},
            'track': 'holistic_exploration',
            'timeline_basis': 'compress model wait by 2s per task',
            'pilot_instances': [pilot],
            'fact_table_gap': ['model latency dimension'],
        }
        original_cfg = orchestrate._cfg

        def require_claim_cfg(standards):
            cfg = original_cfg(standards)
            cfg['analysis'] = dict(cfg['analysis'], require_claim=True)
            return cfg

        for claim in (None, {'target_filter': {'action_type': 'write_tool'},
                             'non_regression_scope': {}}):
            with self.subTest(claim=claim):
                self.reset()
                self._seed_historical_run(events)
                plan = dict(base_plan)
                if claim is not None:
                    plan['claim'] = claim
                env = self.base_env(MOCK_PLANNER_RESPONSE=json.dumps(plan))
                with patch.object(orchestrate, '_cfg', side_effect=require_claim_cfg), \
                        patch.object(verify, 'verify', side_effect=[
                            (0, dict(exit_code=0, duration_seconds=0.01)),
                            (0, dict(exit_code=0, duration_seconds=0.02)),
                        ]):
                    code, result = self.run_cli(
                        'orchestrate', '--max-rounds', '1', '--focus', 'all',
                        '--dry-run', env=env)
                self.assertEqual(code, 0)
                self.assertEqual((result['status'], result['reason']),
                                 ('stopped', 'dry_run'))
                folder = board.round_dir(self.state, board.cursor(self.state))
                evaluation = corpus.load(folder / 'claim_evaluation.json')
                self.assertTrue(evaluation.get('skipped'))
                self.assertFalse(evaluation.get('rejected'))

    def test_counterexamples_persisted_and_passed_to_implementer_and_handoff(self):
        events = [
            dict(message='task_started', t_ms=0),
            dict(message='action_started', branch_id='authority', action_id='m1',
                 action_kind='model_inference', t_ms=0, arguments={'model': 'mock'}),
            dict(message='action_finished', branch_id='authority', action_id='m1',
                 action_kind='model_inference', t_ms=1000, status='succeeded'),
            dict(message='action_started', branch_id='authority', action_id='t1',
                 action_kind='tool_execution', t_ms=1000, name='bash',
                 arguments={'command': 'pytest -q'}),
            dict(message='action_finished', branch_id='authority', action_id='t1',
                 action_kind='tool_execution', t_ms=2000, status='succeeded'),
            dict(message='task_completed', branch_id='authority', t_ms=2000, status='succeeded'),
        ]
        self._seed_historical_run(events)
        plan = {
            'decision': 'continue', 'direction': 'mask pytest', 'objective': 'mask pytest',
            'kind': 'general_logic', 'design': 'x',
            'gain_upper_bound': {'metric': 'tool_mask', 'value': 0.5, 'unit': 'ratio', 'basis': 'x'},
            'track': 'local_fact_table',
            'claim': {'target_filter': {'action_type': 'test_build_tool',
                                         'benefited': False},
                      'decision_surface': 'tool masking',
                      'expected_transition': 'mask pytest',
                      'non_regression_scope': {'benefited': True}},
        }
        env = self.base_env(MOCK_PLANNER_RESPONSE=json.dumps(plan))
        with patch.object(verify, 'verify', side_effect=[
                (0, dict(exit_code=0, duration_seconds=0.01)),
                (0, dict(exit_code=0, duration_seconds=0.02)),
            ]):
            code, result = self.run_cli('orchestrate', '--max-rounds', '1', '--focus', 'all',
                                        '--dry-run', env=env)
        self.assertEqual(code, 0)
        self.assertEqual((result['status'], result['reason']), ('stopped', 'dry_run'))
        folder = board.round_dir(self.state, board.cursor(self.state))
        saved = corpus.load(folder / 'counterexamples.json')
        self.assertGreaterEqual(saved['counts']['contradicting'], 1)
        self.assertEqual(saved['contradicting_samples'][0]['action_id'], 't1')
        implementers = [call for call in self.calls() if call['role'] == 'implementer']
        self.assertTrue(implementers)
        self.assertIn('Targeted counterexamples', implementers[0]['prompt'])
        self.assertIn('"contradicting_samples"', implementers[0]['prompt'])
        self.assertEqual(result['counterexamples']['counts'], saved['counts'])
        self.assertEqual(result['counterexamples']['contradicting_samples'][0]['action_id'], 't1')


if __name__ == '__main__':
    unittest.main()
