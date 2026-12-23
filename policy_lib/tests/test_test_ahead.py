import importlib.util
from pathlib import Path
import unittest

import ascout_policy as ap
from ascout_policy.verification import covers_verification, is_verification_command


COMMAND = 'cargo test --lib runtime::backends::filesystem'
POLICIES = Path(__file__).resolve().parents[2] / 'assets/policy'
spec = importlib.util.spec_from_file_location('test_ahead_policy', POLICIES / 'coding/test_ahead.py')
policy = importlib.util.module_from_spec(spec)
spec.loader.exec_module(policy)


def bash(command):
    return {'id': 'target', 'name': 'bash', 'arguments': {'command': command}}


def result(*, code=0, output='', action_id='source', timestamp_ms=10):
    return ap.ToolRecord._from_raw(dict(
        bash(COMMAND), action_id=action_id, status='failed' if code else 'succeeded',
        result={'exit_code': code, 'content': output}, timestamp_ms=timestamp_ms,
    ))


class VerificationPrefixTest(unittest.TestCase):
    def test_unset_noise_matches_plain_command(self):
        for prefix in ('env -u TMPDIR', 'env --unset=TMPDIR',
                       'env -u TMPDIR --unset=LC_ALL --'):
            with self.subTest(prefix=prefix):
                wrapped = f'{prefix} {COMMAND}'
                self.assertTrue(is_verification_command(wrapped))
                self.assertTrue(covers_verification(COMMAND, wrapped))
                self.assertTrue(covers_verification(wrapped, COMMAND))

    def test_semantic_environment_changes_do_not_match(self):
        for prefix in ('env -u RUSTFLAGS', 'env --unset=PATH', 'env -i',
                       'env -- -u TMPDIR', 'env -u HOME', 'env -u TMPDIR RUSTFLAGS=-Dwarnings'):
            with self.subTest(prefix=prefix):
                self.assertFalse(covers_verification(COMMAND, f'{prefix} {COMMAND}'))


class TestAheadSalvageTest(unittest.TestCase):
    def disposition(self, calls=(), *, action=result(), observations=(), eligible=False,
                    yielded_ids=(), finished=True, writes=(), freshness=None, authority_status='succeeded',
                    completed_actions=(), yielded=False):
        candidate = ap.CandidateFacts._from_raw({
            'full_acceptance_eligible': eligible, 'tool_reuse_eligible': True,
            'yielded_action_ids': yielded_ids, 'yielded': yielded, 'active_tools': [bash(COMMAND)] if action is None else [],
        })
        match = policy.match(
            ap.CandidateFacts._from_raw({'tool_calls': calls, 'status': authority_status}),
            ap.AuthoritySuffix._from_raw({
                'action_writes': {'mounts': {'workspace': {'paths': writes}}},
                'completed_actions': completed_actions,
            }),
            candidate, [action] if action is not None else [],
            ap.ActionFreshness._from_raw(freshness), '/workspace', (), observations,
        )
        return policy.dispose([ap.DisposeCandidate._from_raw({
            'branch_id': 'candidate', 'is_finished': finished,
            'candidate': candidate, 'match': match.to_dict(),
        })]).by_branch['candidate']

    def test_write_intent_blocks_text_delivery(self):
        for call in ({'name': 'edit', 'arguments': {'path': 'src/lib.rs'}},
                     {'name': 'write', 'arguments': {'path': 'src/lib.rs'}},
                     bash('touch src/lib.rs'), bash(COMMAND + '; git add src/lib.rs'),
                     bash(COMMAND + ' >check.log; tail -15 check.log'),
                     bash('mkdir -p .cache && ' + COMMAND)):
            with self.subTest(call=call):
                self.assertIsInstance(self.disposition([bash('git diff'), call]), ap.Discard)

    def test_yielded_candidate_checks_later_turn_write_intent(self):
        later = {'kind': 'model_inference', 'output': {'tool_calls': [bash('touch src/lib.rs')]}}
        self.assertIsInstance(self.disposition(yielded=True, completed_actions=[later]), ap.Discard)

    def test_pass_summary_on_readonly_and_text_turns(self):
        for calls in ([], [bash('git diff')], [bash(COMMAND + '; git diff --check')],
                      [{'name': 'grep', 'arguments': {'pattern': 'test'}},
                       {'name': 'glob', 'arguments': {'pattern': '*.rs'}}]):
            with self.subTest(calls=calls):
                action = result(output='old warning\n' * 200 + 'test result: ok. 10 passed\n')
                disp = self.disposition(calls, action=action, eligible=True)
                self.assertIsInstance(disp, ap.Salvage)
                self.assertFalse(disp.reuse_tool_result)
                note = disp.results[0].notification
                self.assertIn('Fresh speculative verification on current unmodified workspace', note)
                self.assertIn(COMMAND, note)
                self.assertIn('Exit code: 0', note)
                self.assertIn('10 passed', note)
                self.assertLessEqual(note.count('old warning'), 19)
                self.assertLessEqual(len(note), 1500)

    def test_failure_summary_ends_candidate_and_preserves_exit_code(self):
        disp = self.disposition([bash('git status')], finished=False, action=result(
            code=101, output='error[E1234]: failed to compile\n' + 'details\n' * 600 + 'test failed\n',
        ))
        self.assertIsInstance(disp, ap.Salvage)
        note = disp.results[0].notification
        self.assertIn('Exit code: 101', note)
        self.assertIn('error[E1234]', note)
        self.assertIn('test failed', note)
        self.assertLessEqual(len(note), 3500)

    def test_match_still_prefers_promote_and_reuse(self):
        self.assertIsInstance(self.disposition([bash(COMMAND)], eligible=True), ap.Promote)
        disp = self.disposition([bash('env -u TMPDIR ' + COMMAND), bash('git diff')])
        self.assertIsInstance(disp, ap.Salvage)
        self.assertEqual(disp.reuse_tool_result[0].target_action_id, 'target')
        self.assertNotIn('Fresh speculative verification', disp.results[0].notification)

    def test_running_invalid_and_stale_results_are_not_delivered(self):
        self.assertIsInstance(self.disposition(action=None, finished=False), ap.Yield)
        self.assertIsInstance(self.disposition(authority_status=None), ap.Yield)
        self.assertIsInstance(self.disposition(action=result(code=127)), ap.Discard)
        self.assertIsInstance(self.disposition(writes=['src/lib.rs']), ap.Discard)
        self.assertIsInstance(self.disposition(writes=['README.md'], freshness={
            'available': True, 'statuses': {'source': 'fresh'},
        }), ap.Salvage)

    def test_suppresses_already_delivered_conclusion(self):
        first = self.disposition()
        self.assertIsInstance(first, ap.Salvage)
        previous = ap.ToolRecord._from_raw(dict(
            bash('env -u TMPDIR ' + COMMAND), action_id='other', status='succeeded',
            result={'exit_code': 0}, source_branch_id='other-branch', timestamp_ms=5,
            notification=first.results[0].notification,
        ))
        self.assertIsInstance(self.disposition(observations=[previous]), ap.Discard)
        self.assertIsInstance(self.disposition(yielded_ids=['source']), ap.Discard)
        edit = ap.ToolRecord._from_raw({'tool_name': 'edit', 'status': 'succeeded', 'timestamp_ms': 8})
        self.assertIsInstance(self.disposition(observations=[edit, previous]), ap.Salvage)
