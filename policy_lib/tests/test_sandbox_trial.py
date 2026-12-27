from pathlib import Path
import sys
import unittest
from unittest.mock import patch

import ascout_policy as ap

CODING = Path(__file__).resolve().parents[2] / 'assets/policy/coding'
with patch.object(sys, 'path', [str(CODING), *sys.path]):
    import sandbox_trial as policy

WORKSPACE = '/workspace'
PYTEST = 'python -m pytest tests/test_module.py -q'
REPRO = 'python -c "assert fixed()"'
DIFF = 'diff --git a/module.py b/module.py\n--- a/module.py\n+++ b/module.py\n@@ -1 +1 @@\n-old\n+new'
WRITES = ap.ActionWrites._from_raw({'by_action': [
    {'action_id': 'edit', 'mounts': {'workspace': {'paths': [f'{WORKSPACE}/module.py']}}},
    {'action_id': 'compound', 'mounts': {'workspace': {'paths': [
        '/var/tmp/trial/cache', f'{WORKSPACE}/.pytest_cache/v/cache/nodeids',
    ]}}},
]})


def bash(action_id, command, *, exit_code=0, output='', details=None):
    return ap.ToolRecord._from_raw(dict(
        action_id=action_id, name='bash', status='failed' if exit_code else 'succeeded',
        arguments={'command': command}, result=dict(exit_code=exit_code, content=output, details=details),
    ))


EDIT = bash('edit', 'python apply_change.py')
PASS = bash('pass', PYTEST, output='23 passed')
FAIL = bash('fail', PYTEST, exit_code=1)
FOLLOWUP = bash('diff', 'git diff', output=DIFF)


def compound(pipestatus, *, diff=False):
    runner, tail = f'{PYTEST} 2>&1', 'tail -3'
    command = f'{REPRO} && {runner} | {tail}' + ('; git diff' if diff else '')
    return bash('compound', command, exit_code=pipestatus[-1], output=f'23 passed\n{DIFF}' if diff else '23 passed',
                details={'subcommands': [dict(command=REPRO, pipestatus=[0]),
                    dict(command=runner, pipeline_commands=[runner, tail], pipestatus=pipestatus),
                    *([dict(command='git diff', pipestatus=[0])] if diff else [])]})


def verified(*entries):
    return policy.sandbox_trial_verification(entries, WRITES, WORKSPACE)


def extent(*entries):
    return policy.sandbox_trial_extent(ap.ResultFacts(entries[-1], entries),
                                      ap.SemanticFacts._from_raw({'workspace': WORKSPACE}), WRITES)


class SandboxTrialTest(unittest.TestCase):
    def test_effect_denies_mutating_git_but_allows_verification_and_edits(self):
        denied = ap.Effect.deny('sandbox_trial_no_mutating_git')
        for command, expected in (
            ('git stash', denied), ('git checkout -- module.py', denied),
            (f'{REPRO} && git stash && {PYTEST} && git stash pop', denied),
            ('git diff', ap.Effect.allow()), ('git status', ap.Effect.allow()), (PYTEST, ap.Effect.allow()),
        ):
            with self.subTest(command=command):
                self.assertEqual(policy.sandbox_trial_effect(ap.EffectAction('tool', 'bash', {'command': command})), expected)
        self.assertEqual(policy.sandbox_trial_effect(ap.EffectAction('tool', 'edit', {'path': 'module.py'})), ap.Effect.allow())

    def test_compound_result_requires_every_verification_stage_to_pass(self):
        self.assertTrue(verified(EDIT, compound([0, 0])))
        self.assertFalse(verified(EDIT, compound([0, 1])))
        self.assertFalse(verified(EDIT, PASS, compound([1, 0])))

    def test_pass_allows_one_successful_follow_up_or_stops_if_diff_already_captured(self):
        self.assertIs(extent(EDIT, compound([0, 0])), ap.Extent.CONTINUE)
        self.assertIs(extent(EDIT, compound([0, 0]), FOLLOWUP), ap.Extent.STOP)
        self.assertIs(extent(EDIT, compound([0, 0], diff=True)), ap.Extent.STOP)

    def test_later_failure_invalidates_pass(self):
        failure = bash('repro', REPRO, exit_code=1)
        self.assertIs(extent(EDIT, PASS, failure), ap.Extent.CONTINUE)
        self.assertFalse(verified(EDIT, PASS, failure))

    def test_inline_repro_requires_pre_edit_failure_and_no_later_failure(self):
        for command in (REPRO, 'cd /workspace && python3 -c "assert fixed()"',
                        "cd /workspace && python3 - <<'PY'\nassert fixed()\nPY"):
            before = bash('before', command, exit_code=1)
            after = bash('after', command)
            self.assertTrue(verified(FAIL, before, EDIT, after))
            self.assertTrue(verified(before, EDIT, FAIL, after))
            for entries in ((EDIT, after), (before, EDIT, after, FAIL), (EDIT, before, after),
                            (before, EDIT, bash('masked', f'{command}; true')),
                            (before, EDIT, bash('skipped', f'true || {command}')),
                            (before, EDIT, PASS, bash('failed', command, exit_code=1), after)):
                with self.subTest(actions=[entry.action_id for entry in entries]):
                    self.assertFalse(verified(*entries, FOLLOWUP))
