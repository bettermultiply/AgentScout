import unittest

import ascout_policy as ap
from ascout_policy.info_match import filter_novel_readonly
from ascout_policy.readonly_salvage import collect_readonly_salvage
from ascout_policy.verification import verification_outcome


class VerificationOutcomeTest(unittest.TestCase):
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
