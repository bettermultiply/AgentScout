import importlib.util
from pathlib import Path
import unittest

import ascout_policy as ap


spec = importlib.util.spec_from_file_location(
    'sandbox_trial_policy', Path(__file__).resolve().parents[2] / 'assets/policy/coding/sandbox_trial.py',
)
policy = importlib.util.module_from_spec(spec)
spec.loader.exec_module(policy)

WORKSPACE = '/workspace'
PYTEST = 'python -m pytest astropy/nddata/mixins/tests/test_ndarithmetic.py -q'
REPRO = f'python -c "print({"123 + " * 42}0)"'
RUNNER = f'{PYTEST} 2>&1'
TAIL = 'tail -3'
COMMAND = f'{REPRO} && {RUNNER} | {TAIL}'
DIFF = 'diff --git a/module.py b/module.py\n--- a/module.py\n+++ b/module.py\n@@ -1 +1 @@\n-old\n+new'
SECOND_DIFF = DIFF.replace('module.py', 'other.py').replace('+new', '+other')
WRITES = ap.ActionWrites._from_raw({'by_action': [
    {'action_id': 'edit', 'mounts': {'workspace': {'paths': [f'{WORKSPACE}/module.py']}}},
    {'action_id': 'compound', 'mounts': {'workspace': {'paths': [
        '/var/tmp/trial/tmp/astropy_cache', f'{WORKSPACE}/.pytest_cache/v/cache/nodeids',
    ]}}},
]})
EDIT = ap.ToolRecord._from_raw(dict(action_id='edit', name='bash', status='succeeded',
                                   arguments={'command': 'python apply_change.py'}))


def bash(action_id, command, *, exit_code=0, output='', details=None):
    return ap.ToolRecord._from_raw(dict(
        action_id=action_id, name='bash', status='failed' if exit_code else 'succeeded',
        arguments={'command': command}, result=dict(exit_code=exit_code, content=output, details=details),
    ))


def compound(pipestatus):
    return bash('compound', COMMAND, exit_code=pipestatus[-1], output='23 passed', details={'subcommands': [
        dict(command=REPRO, pipestatus=[0]),
        dict(command=RUNNER, pipeline_commands=[RUNNER, TAIL], pipestatus=pipestatus),
    ]})


def match(*entries):
    return policy.sandbox_trial_match(entries, (), ap.AuthoritySuffix._from_raw({}), WRITES, WORKSPACE)


def extent(*entries, next_command=None):
    next_action = {'name': 'bash', 'arguments': {'command': next_command}} if next_command else None
    return policy.sandbox_trial_extent(
        ap.Progress(len(entries), 'model'), ap.ResultFacts(entries[-1], entries),
        ap.SemanticFacts._from_raw({'workspace': WORKSPACE, 'next_action': next_action}), WRITES,
    )


class SandboxTrialTest(unittest.TestCase):
    def test_compound_pass_delivers_salvageable_result(self):
        matched = match(EDIT, compound([0, 0]), bash('diff', 'git diff', output=DIFF))
        self.assertEqual(matched.details, {'verified_pass': True})
        result, = matched.salvageable_results
        self.assertIsInstance(result, ap.DeliveredResult)
        self.assertIn('Status: VERIFIED_PASS', result.notification)
        self.assertIn(DIFF, result.notification)
        self.assertIn(f'Verification: {PYTEST}', result.notification)
        self.assertTrue(result.notification.endswith('23 passed'))

    def test_compound_failure_does_not_salvage(self):
        matched = match(EDIT, compound([0, 1]))
        self.assertEqual(matched.details, {'verified_pass': False})
        self.assertFalse(matched.salvageable_results)
        matched = match(EDIT, bash('pass', PYTEST), compound([1, 0]))
        self.assertEqual(matched.details, {'verified_pass': False})
        self.assertFalse(matched.salvageable_results)

    def test_compound_pass_allows_only_one_follow_up_to_capture_diff(self):
        entries = (EDIT, compound([0, 0]))
        extra = bash('extra', 'python report.py')
        self.assertIs(extent(*entries), ap.Extent.CONTINUE)
        self.assertIs(extent(*entries, extra), ap.Extent.STOP)
        self.assertIs(extent(*entries, bash('diff', 'git diff')), ap.Extent.STOP)

    def test_passing_verification_with_diff_stops_and_delivers_both(self):
        for command, tail, output, diff in (
            (f'{RUNNER} | {TAIL}; git diff', TAIL, f'23 passed\n{DIFF}', DIFF),
            (f'git diff && {RUNNER} | tail -1', 'tail -1',
             f'{DIFF}\n{SECOND_DIFF}\n===== 23 passed =====', f'{DIFF}\n{SECOND_DIFF}'),
        ):
            with self.subTest(command=command):
                check = bash('compound', command, output=output, details={'subcommands': [
                    dict(command=RUNNER, pipeline_commands=[RUNNER, tail], pipestatus=[0, 0]),
                    dict(command='git diff', pipestatus=[0]),
                ]})
                self.assertIs(extent(EDIT, check), ap.Extent.STOP)
                matched = match(EDIT, check)
                self.assertEqual(matched.details, {'verified_pass': True})
                result, = matched.salvageable_results
                changes, verification = result.notification.split('Diff:\n', 1)[1].split('\nVerification: ')
                self.assertEqual(changes, diff)
                self.assertEqual(verification.splitlines()[1:], [next(
                    line for line in output.splitlines() if '23 passed' in line
                )])

    def test_distinct_piped_searches_do_not_stop_trial(self):
        commands = (
            '''rg -n "meta public|:meta" sphinx --glob '*.py' | head -30''',
            'ls tests | grep -i autodoc',
            'grep -rn "meta" sphinx/ext/autodoc/*.py | grep -i public',
        )
        entries = [bash(f'search-{i}', command) for i, command in enumerate(commands)]
        self.assertIs(extent(*entries), ap.Extent.CONTINUE)
        self.assertIs(extent(*entries, next_command=commands[-1]), ap.Extent.STOP)
        self.assertIs(extent(*entries, bash('repeat', commands[-1])), ap.Extent.STOP)

    def test_four_consecutive_failures_stop_with_or_without_an_edit(self):
        failures = [bash(f'repro-{i}', f'python repro_{i}.py', exit_code=1) for i in range(4)]
        for prefix in ((), (EDIT,)):
            for count in (2, 3, 4):
                with self.subTest(after_edit=bool(prefix), count=count):
                    expected = ap.Extent.STOP if count == 4 else ap.Extent.CONTINUE
                    self.assertIs(extent(*prefix, *failures[:count], next_command=PYTEST), expected)

    def test_edit_allows_rerunning_a_check_but_not_repeating_it_without_editing(self):
        failed = bash('before', PYTEST, exit_code=1)
        rerun = bash('after', PYTEST)
        self.assertIs(extent(failed, next_command=PYTEST), ap.Extent.STOP)
        self.assertIs(extent(failed, EDIT, next_command=PYTEST), ap.Extent.CONTINUE)
        self.assertIs(extent(failed, EDIT, rerun), ap.Extent.CONTINUE)
        self.assertIs(extent(failed, EDIT, rerun, next_command=PYTEST), ap.Extent.STOP)
