import shlex
import sys
import unittest
from types import SimpleNamespace
from unittest.mock import Mock

import ascout_policy as ap
from assets.policy.coding import verification
from ascout_policy.info_match import filter_novel_readonly
from ascout_policy.readonly_salvage import collect_readonly_salvage
from ascout_policy.guards import is_workspace_write
from ascout_policy.verification import is_workspace_mutation, verification_outcome
from ascout_policy.schema import _unpack_param
from ascout_policy.verification_matcher import CachedRun, DEFAULT_REGISTRY
from ascout_policy.shell_split import split_pipeline_stages, top_level_statements


class TaskEndInputTest(unittest.TestCase):
    def test_callback_preserves_structured_rows_and_legacy_keys(self):
        prediction = {'tool_calls': [{'arguments': {'command': 'git status'}}]}
        data = {
            'task': {'task_id': 'task-1', 'user_task': {'prompts': ['hello']}},
            'speculations': [
                {'prediction': prediction, 'proposals': [
                    {'proposal_id': 'p1', 'payload': prediction},
                    {'proposal_id': 'p2', 'payload': {'tool_calls': []}, 'payload_truncated': True},
                ]},
                {'prediction': 'legacy value'},
            ],
            'authority_actions': [{'arguments': {'command': 'git status'}, 'result': {'output': 'clean'}}],
            'meta': {'speculations_truncated': True},
        }
        unpack = lambda name: _unpack_param('on_task_end', name, data)
        first, legacy = unpack('speculations')
        self.assertEqual(first['prediction'], prediction)
        self.assertEqual([p['proposal_id'] for p in first['proposals']], ['p1', 'p2'])
        self.assertTrue(first['proposals'][1]['payload_truncated'])
        self.assertEqual(legacy, {'prediction': 'legacy value', 'proposals': []})
        self.assertEqual(unpack('authority_actions'), data['authority_actions'])
        self.assertEqual(unpack('task').task_id, 'task-1')
        self.assertTrue(unpack('meta').speculations_truncated)
        self.assertFalse(unpack('meta').authority_actions_truncated)
    def test_task_end_proposal_schema_accepts_rust_summary_fields(self):
        proposal = ap.ProposalView._from_raw({
            'proposal_id': 'proposal-1',
            'rule_name': 'predict',
            'payload': {'tool_calls': []},
            'provenance': {'label': 'test'},
            'base_chance_id': 'chance-0',
            'model_options': {'model': 'fake/model', 'thinking': 'low'},
        })
        self.assertEqual(proposal.id, 'proposal-1')
        self.assertEqual(proposal.rule_name, 'predict')
        self.assertEqual(proposal.model, 'fake/model')
        self.assertEqual(proposal.thinking, 'low')


class VerificationOutcomeTest(unittest.TestCase):

    def test_expected_failure_stops_before_workspace_mutation(self):
        for command, expected in (
            ('git stash && git status --short && git stash list', ap.Extent.STOP),
            ('git checkout -- module.py', ap.Extent.STOP),
            ('git diff', ap.Extent.CONTINUE),
            ('git status', ap.Extent.CONTINUE),
            ('git log', ap.Extent.CONTINUE),
            ('git show', ap.Extent.CONTINUE),
            ('git rev-parse HEAD', ap.Extent.CONTINUE),
            ('git branch --show-current', ap.Extent.CONTINUE),
            ('grep foo module.py', ap.Extent.CONTINUE),
        ):
            with self.subTest(command=command):
                facts = ap.SemanticFacts._from_raw({
                    'workspace': '/workspace', 'proposal_provenance': {'label': 'expected_test_failure'},
                    'next_action': {'name': 'bash', 'arguments': {'command': command}},
                })
                self.assertIs(verification.extent(ap.Progress(0, ap.Phase.TOOL_EXECUTION),
                                                   ap.ResultFacts._from_raw({}), facts), expected)

    def test_pass_continues_to_follow_up_verification_but_expected_failure_stops(self):
        for label, expected in (('verification_pass', ap.Extent.CONTINUE),
                                ('expected_test_failure', ap.Extent.STOP)):
            with self.subTest(label=label):
                facts = ap.SemanticFacts._from_raw({
                    'proposal_provenance': {'label': label},
                    'next_action': {'name': 'bash', 'arguments': {'command': 'python -m pytest tests -q'}},
                })
                self.assertIs(verification.extent(ap.Progress(0, ap.Phase.TOOL_EXECUTION),
                                                   ap.ResultFacts._from_raw({}), facts), expected)

    def test_predict_keeps_pass_proposal_even_when_model_predicts_failure(self):
        for prediction, expected in (('fail', ['verification_pass', 'expected_test_failure']),
                                     ('pass', ['verification_pass']),
                                     ('both', ['verification_pass', 'expected_test_failure'])):
            with self.subTest(prediction=prediction):
                complete = Mock(return_value={'text': prediction})
                batch = verification.predict(SimpleNamespace(arguments={'command': 'pytest -q'}), (), {
                    'predictor_model': 'fake/model',
                    'on_failure': {'model': 'fake/model', 'thinking': 'low', 'guidance': 'Find the cause.'},
                }, SimpleNamespace(model_complete=complete))
                complete.assert_called_once()
                self.assertEqual([p.provenance.label for p in batch.proposals], expected)

    def test_verification_effect_denies_workspace_traversal(self):
        action = ap.EffectAction('tool', 'bash', {'command': 'cd .. && git status'})
        self.assertEqual(verification.effect(action), ap.Effect.deny('outside_workspace_boundary'))

    def test_runner_exit_codes_with_and_without_pipeline(self):
        for runner, failure in [('cargo test --lib runtime::backends::filesystem::materialize', 101),
                                ('tsc --noEmit', 2)]:
            stage = runner + ' 2>&1'
            pipeline = stage + ' | tail -30'
            for compound in (False, True):
                cases = [(0, 0), (failure, failure), (125, 125),
                         (-9, None), (126, None), (127, None), (137, None), (True, None)]
                for code, expected in cases:
                    with self.subTest(command=runner, compound=compound, code=code):
                        self.assertEqual(verification_outcome(runner, {'exit_code': code}, compound=compound),
                                         expected)
                for code, tail_code, expected in [*((code, 0, expected) for code, expected in cases),
                                                  (failure, 127, None)]:
                    with self.subTest(command=pipeline, compound=compound, codes=(code, tail_code)):
                        result = {'details': {'exitCode': tail_code, 'subcommands': [{
                            'command': stage, 'pipeline_commands': [stage, 'tail -30'],
                            'exit_code': tail_code, 'pipestatus': [code, tail_code],
                        }]}}
                        self.assertEqual(verification_outcome(pipeline, result, compound=compound), expected)

    def test_observes_replayed_pipeline_status(self):
        pytest = 'python -m pytest astropy/nddata -q -p no:cacheprovider -x'
        unittest_donor = CachedRun('python3 -m unittest sample -v', '\n'.join((
            'test_one (sample.Case) ... ok', '-' * 70, 'Ran 1 test in 0.001s', '', 'OK', '',
        )), 0)
        for runner, donor, function in (
            (pytest, CachedRun(pytest, '1 passed in 0.1s', 0), '_copy_replay'),
            (pytest.replace('astropy/nddata', '"astropy/nddata"'),
             CachedRun(pytest.replace('astropy/nddata', 'astropy/nddata/tests/test_nddata.py'),
                       '1 passed in 0.1s', 0), '_pytest_replay'),
            ('python3 -m unittest sample -q', unittest_donor, '_runner_replay'),
        ):
            command = 'cd /workspace && ' + runner + ' 2>&1 | tail -4'
            plan = DEFAULT_REGISTRY.match(donor, command, '/workspace')
            self.assertIsNotNone(plan, function)
            (_, cd), (_, pipeline) = top_level_statements(plan.command)
            stage, tail = split_pipeline_stages(pipeline)
            self.assertIn(function + '(', stage)
            for compound in (False, True):
                for code in (0, 1):
                    with self.subTest(function=function, compound=compound, code=code):
                        result = {'details': {'exitCode': 0, 'subcommands': [
                            dict(command=cd, pipestatus=[0], exit_code=0),
                            dict(command=stage, pipeline_commands=[stage, tail],
                                 pipestatus=[code, 0], exit_code=0),
                        ]}}
                        self.assertEqual(verification_outcome(command, result, compound=compound), code)

    def test_rejects_unrelated_replay_pipeline_stages(self):
        runner = 'python -m pytest tests -q'
        command = runner + ' 2>&1 | tail -4'
        donor = CachedRun(runner, '1 passed in 0.1s', 0)
        stage, tail = split_pipeline_stages(DEFAULT_REGISTRY.match(donor, command, '/workspace').command)
        spoof = shlex.join((sys.executable, '-c', 'print("<ascout-replay>")')) + ' 2>&1'
        executable, flag, code, _ = shlex.split(stage)
        tampered = shlex.join((executable, flag, code + '; print("extra code")')) + ' 2>&1'
        other = runner.replace(' tests ', ' other ')
        other_plan = DEFAULT_REGISTRY.match(CachedRun(other, donor.output_text, 0),
                                            other + ' 2>&1 | tail -4', '/workspace')
        other_stage, _ = split_pipeline_stages(other_plan.command)
        for case, unrelated in (('marker only', spoof), ('tampered wrapper', tampered),
                                ('different argv', other_stage), ('missing redirection', stage.removesuffix(' 2>&1'))):
            result = {'details': {'exitCode': 0, 'subcommands': [
                dict(command=unrelated, pipeline_commands=[unrelated, tail], pipestatus=[0, 0], exit_code=0),
            ]}}
            for compound in (False, True):
                with self.subTest(compound=compound, case=case):
                    self.assertIsNone(verification_outcome(command, result, compound=compound))

    def test_replays_historical_cargo_failure(self):
        cargo = 'cargo test --lib runtime::backends::filesystem'
        stage = cargo + ' 2>&1'
        command = stage + ' | tail -40'
        record = dict(command=stage, exit_code=0, pipestatus=[101, 0])
        self.assertEqual(verification_outcome(command, dict(exit_code=0, subcommands=[record])), 101)
        # Legacy results lack downstream command identity, so cannot support
        # compound verification; the modern record can.
        self.assertIsNone(verification_outcome(command, dict(exit_code=0, subcommands=[record]), compound=True))
        record['pipeline_commands'] = [stage, 'tail -40']
        self.assertEqual(verification_outcome(command, dict(exit_code=0, subcommands=[record]), compound=True), 101)

        source = 'TMPDIR=/dev/shm cargo test >log 2>&1'
        command = source + '; code=$?; tail -65 log; exit "$code"'
        records = [dict(command=text, exit_code=code, pipestatus=[code]) for text, code in (
            (source.replace('>log', '> log'), 101), ('code=$?', 0), ('tail -65 log', 0), ('exit "$code"', 101),
        )]
        for compound in (False, True):
            self.assertEqual(verification_outcome(command, dict(exit_code=101, subcommands=records), compound=compound), 101)
        records[0]['command'] = source.replace('2>&1', '2 >&1')
        self.assertIsNone(verification_outcome(command, dict(exit_code=101, subcommands=records), compound=True))

    def test_later_passing_check_does_not_hide_cargo_failure(self):
        stages = ['cargo test --offline --lib', 'git diff --check',
                  'PYTHONPATH=.:policy_lib python3 -m unittest discover -s policy_lib/tests -v']
        records = [dict(command=stage, exit_code=code, pipestatus=[code])
                   for stage, code in zip(stages, [101, 0, 0])]
        for compound in (False, True):
            self.assertEqual(verification_outcome('; '.join(stages),
                             dict(exit_code=0, subcommands=records), compound=compound), 101)

    def test_batch_keeps_failures_but_rejects_invalid_or_missing_checks(self):
        command = 'cargo test; tsc --noEmit'
        for compound in (False, True):
            for codes, overall, expected in [((101, 0), 0, 101), ((101, 2), 2, 101),
                                             ((101, 127), 0, None), ((101,), 0, None),
                                             ((101, 0), 137, None)]:
                with self.subTest(compound=compound, codes=codes, overall=overall):
                    records = [{'command': stage, 'exit_code': code, 'pipestatus': [code]}
                               for stage, code in zip(command.split('; '), codes)]
                    result = {'exit_code': overall, 'subcommands': records}
                    self.assertEqual(verification_outcome(command, result, compound=compound), expected)


class ReadonlySalvageTest(unittest.TestCase):
    def test_git_index_refresh_is_not_a_workspace_mutation(self):
        for path in ('/workspace/.git/index', '.git/index.lock'):
            with self.subTest(path=path):
                record = ap.ActionWriteRecord._from_raw({'mounts': {'workspace': {'paths': [path]}}})
                self.assertFalse(is_workspace_write(path, '/workspace'))
                for command, expected in (('git status', False), ('git stash', True),
                                          ('git stash pop', True), ('git reset HEAD', True)):
                    entry = ap.ToolRecord._from_raw(dict(name='bash', status='succeeded',
                                                         arguments={'command': command}))
                    self.assertEqual(is_workspace_mutation(entry, '/workspace', record=record), expected)

    def test_stops_salvage_at_first_workspace_mutation(self):
        stash_paths = (None, [], ['/workspace/.git/index'], ['/workspace/.git/refs/stash'])
        for command, path_cases in (
            ('git stash && git status --short && git stash list', stash_paths),
            ('git stash pop && git status --short', stash_paths),
            # Read-only command classification must not hide recorded Git metadata mutations.
            ('git status', tuple([f'/workspace/.git/{path}'] for path in (
                'refs/stash', 'HEAD', 'ORIG_HEAD', 'objects/aa/bb', 'logs/HEAD', 'AUTO_MERGE',
            ))),
        ):
            for paths in path_cases:
                with self.subTest(command=command, paths=paths):
                    entries = [ap.ToolRecord._from_raw(dict(
                        action_id=action_id, tool_name='bash', status='succeeded', exit_code=0,
                        arguments={'command': shell}, content=output,
                    )) for action_id, shell, output in (
                        ('before', 'cat module.py', 'original content'),
                        ('mutation', command, 'Updated workspace'),
                        ('after', 'git status --short', 'M module.py'),
                    )]
                    writes = {} if paths is None else {'action_writes': ap.ActionWrites._from_raw({'by_action': [
                        {'action_id': 'mutation', 'mounts': {'workspace': {'paths': paths}}},
                    ]})}
                    delivered = collect_readonly_salvage(candidate_results=entries, history=(),
                                                         authority_observations=None, action_freshness=None,
                                                         workspace='/workspace', **writes)
                    self.assertEqual([item.id for item in delivered], ['before'])

    def test_only_delivers_usable_bash_output(self):
        def bash(action_id, command, content, **fields):
            return dict(action_id=action_id, tool_name='bash', arguments={'command': command},
                        content=content, **fields)

        entries = [
            bash('missing', 'rg -n materialize src', '/bin/bash: line 1: rg: command not found', exit_code=127),
            bash('permission', 'ls src', 'Permission denied', exit_code=126),
            bash('signal', 'ls src', 'Killed', exit_code=137),
            bash('grep-error', 'grep foo missing', 'grep: missing: No such file or directory',
                 result={'content': 'grep: missing: No such file or directory', 'details': {'exitCode': 2}}),
            bash('reference-error', 'missing-tool', 'Command not found', exit_code=127),
            bash('status', 'cat Cargo.toml', 'Tool failed', status='failed', exit_code=0),
            bash('error', 'cat Cargo.toml', 'Tool error', result={'content': 'Tool error', 'is_error': True}),
            bash('no-match', 'grep foo Cargo.toml', '', exit_code=1),
            bash('readable', 'cat Cargo.toml', '[package]', status='succeeded', exit_code=0),
            bash('diff', 'git diff --exit-code', 'diff --git a/src/lib.rs b/src/lib.rs', exit_code=1),
        ]
        expected = ['readable', 'diff']
        for include_shell_references in (False, True):
            with self.subTest(include_shell_references=include_shell_references):
                selected = filter_novel_readonly(entries, include_shell_references=include_shell_references)
                self.assertEqual([entry['action_id'] for entry in selected], expected)
        delivered = collect_readonly_salvage(candidate_results=[ap.ToolRecord._from_raw(e) for e in entries],
                                             history=(), authority_observations=None,
                                             action_freshness=None, workspace=None)
        self.assertEqual([item.id for item in delivered], expected)
        self.assertIn('[package]', delivered[0].notification)
