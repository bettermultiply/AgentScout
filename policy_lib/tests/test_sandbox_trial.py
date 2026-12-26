import importlib.util
from pathlib import Path
import sys
import unittest
from unittest.mock import patch

import ascout_policy as ap


CODING = Path(__file__).resolve().parents[2] / 'assets/policy/coding'
with patch.object(sys, 'path', [str(CODING), *sys.path]):
    import decisions

spec = importlib.util.spec_from_file_location('sandbox_trial_policy', CODING / 'sandbox_trial.py')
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
    def test_effect_denies_mutating_git_but_allows_verification_and_edits(self):
        denied = ap.Effect.deny('sandbox_trial_no_mutating_git')
        for command, expected in (
            ('git stash', denied), ('git checkout -- module.py', denied),
            (f'{REPRO} && git stash && {PYTEST} && git stash pop', denied),
            ('git diff', ap.Effect.allow()), ('git status', ap.Effect.allow()), (PYTEST, ap.Effect.allow()),
        ):
            with self.subTest(command=command):
                effect = ap.EffectAction('tool', 'bash', {'command': command})
                self.assertEqual(policy.sandbox_trial_effect(effect), expected)
        effect = ap.EffectAction('tool', 'edit', {'path': 'module.py'})
        self.assertEqual(policy.sandbox_trial_effect(effect), ap.Effect.allow())

    def test_index_refresh_does_not_discard_live_trial(self):
        authority = ap.AuthoritySuffix._from_raw({'action_writes': {'mounts': {'workspace': {
            'paths': [f'{WORKSPACE}/.git/index'],
        }}}})
        matched = policy.sandbox_trial_match((), (), authority, WRITES, WORKSPACE)
        self.assertEqual(matched.details, {'verified_pass': False})

    def test_verified_pass_is_delivered_before_trial_finishes(self):
        matched = match(EDIT, bash('pass', PYTEST, output='23 passed'))
        for edited in (False, True):
            with self.subTest(edited=edited):
                raw = matched.to_dict()
                raw['details']['authority_already_edited'] = edited
                trial = ap.DisposeCandidate._from_raw({'branch_id': 'trial', 'match': raw, 'is_finished': False})
                disposition = policy.sandbox_trial_dispose([trial]).by_branch['trial']
                if edited:
                    self.assertEqual(disposition, ap.Discard())
                else:
                    self.assertEqual(disposition, ap.Salvage(results=list(matched.salvageable_results)))

    def test_global_dispose_keeps_yielding_trial_over_promotion(self):
        promotion = ap.DisposeCandidate._from_raw({
            'branch_id': 'verification', 'chance_id': 'check', 'local_disposition': {'intent': 'Promote'},
        })
        for intent in ('Yield', 'Discard', None):
            with self.subTest(intent=intent):
                trial = ap.DisposeCandidate._from_raw({
                    'branch_id': 'trial', 'chance_id': 'trial', 'local_disposition': {'intent': intent},
                    'proposal': {'provenance': {'label': 'sandbox_trial'}},
                }) if intent else None
                candidates = [promotion, trial] if trial else [promotion]
                dispositions = decisions.global_dispose(candidates, WORKSPACE, {}).by_branch
                self.assertEqual(dispositions['verification'], ap.Discard() if intent == 'Yield' else ap.Promote())
                if intent == 'Yield':
                    self.assertIsInstance(dispositions['trial'], ap.Yield)

    def test_compound_pass_delivers_salvageable_result(self):
        matched = match(EDIT, compound([0, 0]), bash('diff', 'git diff', output=DIFF))
        self.assertEqual(matched.details, {'verified_pass': True})
        result, = matched.salvageable_results
        self.assertIsInstance(result, ap.DeliveredResult)
        self.assertIn('Status: VERIFIED_PASS', result.notification)
        self.assertIn(DIFF, result.notification)
        self.assertIn(f'Verification: {PYTEST}', result.notification)
        self.assertTrue(result.notification.endswith('23 passed'))

    def test_failed_repro_after_passing_pytest_keeps_trial_open(self):
        check = bash('pass', PYTEST, output='23 passed')
        repro = bash('repro', 'python -c "print(1 + None)"', exit_code=1, output='TypeError')
        with self.subTest(decision='extent'):
            self.assertIs(extent(EDIT, check, repro), ap.Extent.CONTINUE)
        with self.subTest(decision='match'):
            matched = match(EDIT, check, repro)
            self.assertEqual(matched.details, {'verified_pass': False})
            self.assertFalse(matched.salvageable_results)

    def test_inline_repro_pass_after_edit_with_unrelated_pytest_failure(self):
        diff = bash('diff', 'git diff', output=DIFF)
        unrelated = bash('unrelated', PYTEST, exit_code=1)
        for command in ('python -c "assert fixed()"', 'cd /workspace && python3 -c "assert fixed()"',
                        "cd /workspace && python3 - <<'PY'\nassert fixed()\nPY"):
            before = bash('before', command, exit_code=1)
            after = bash('after', command)
            for entries in ((unrelated, before, EDIT, after), (before, EDIT, unrelated, after)):
                with self.subTest(command=command, unrelated_before_edit=entries[0] is unrelated):
                    self.assertIs(extent(*entries), ap.Extent.CONTINUE)
                    self.assertIs(extent(*entries, diff), ap.Extent.STOP)
                    matched = match(*entries, diff)
                    self.assertEqual(matched.details, {'verified_pass': True})
                    result, = matched.salvageable_results
                    self.assertIn('Status: VERIFIED_PASS', result.notification)
                    self.assertIn(DIFF, result.notification)
                    self.assertIn(f'Verification: {command} -> exit 0', result.notification)

    def test_cache_truncation_or_failure_do_not_verify_a_trial(self):
        for check in (
            bash('cached', PYTEST, output='ok   package   (cached)'),
            bash('selection', f'{PYTEST} --last-failed', output='1 passed'),
            bash('empty', PYTEST, output='Ran 0 tests'),
            bash('truncated', PYTEST, output='23 passed\n[truncated output]'),
            bash('failed', PYTEST, exit_code=1),
            bash('failed-cleanup', f'{PYTEST}; false', exit_code=1, details={'subcommands': [
                dict(command=PYTEST, pipestatus=[0]), dict(command='false', pipestatus=[1]),
            ]}),
        ):
            with self.subTest(check=check.action_id):
                self.assertFalse(match(EDIT, check).salvageable_results)
        failed_edit = bash('edit', 'python apply_change.py', exit_code=1)
        self.assertFalse(match(failed_edit, bash('pass', PYTEST)).salvageable_results)

    def test_inline_repro_requires_pre_edit_failure_and_no_later_failure(self):
        command = 'python -c "assert fixed()"'
        before = bash('before', command, exit_code=1)
        after = bash('after', command)
        diff = bash('diff', 'git diff', output=DIFF)
        for entries in ((EDIT, after, diff), (before, EDIT, after, bash('failed', PYTEST, exit_code=1), diff),
                        (EDIT, before, after, diff),
                        (before, EDIT, bash('masked', f'{command}; true'), diff),
                        (before, EDIT, bash('different', 'python -c "assert True"'), diff),
                        (before, EDIT, bash('skipped', f'true || {command}'), diff),
                        (before, EDIT, bash('pass', PYTEST), bash('failed', command, exit_code=1), after, diff)):
            with self.subTest(actions=[entry.action_id for entry in entries]):
                self.assertIs(extent(*entries), ap.Extent.CONTINUE)
                matched = match(*entries)
                self.assertEqual(matched.details, {'verified_pass': False})
                self.assertFalse(matched.salvageable_results)

    def test_verification_notification_has_no_ansi_escape_codes(self):
        output = '\x1b[32m.\x1b[0m' * 100 + '\n\x1b[1;32m23 passed\x1b[0m'
        matched = match(EDIT, bash('pass', PYTEST, output=output))
        result, = matched.salvageable_results
        self.assertNotIn('\x1b', result.notification)
        self.assertTrue(result.notification.endswith('.' * 100 + '\n23 passed'))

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
