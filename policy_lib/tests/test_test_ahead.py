import importlib.util
from pathlib import Path
import unittest

import ascout_policy as ap
from ascout_policy.verification import covers_verification, is_verification_command, verification_output_covers


COMMAND = 'cargo test --lib runtime::backends::filesystem'
POLICIES = Path(__file__).resolve().parents[2] / 'assets/policy'
spec = importlib.util.spec_from_file_location('test_ahead_policy', POLICIES / 'coding/test_ahead.py')
policy = importlib.util.module_from_spec(spec)
spec.loader.exec_module(policy)


def bash(command):
    return {'id': 'target', 'name': 'bash', 'arguments': {'command': command}}


def result(*, code=0, output='', action_id='source', timestamp_ms=10, command=COMMAND):
    return ap.ToolRecord._from_raw(dict(
        bash(command), action_id=action_id, status='failed' if code else 'succeeded',
        result={'exit_code': code, 'content': output, 'subcommands': [
            {'command': COMMAND, 'pipestatus': [code, 0]},
        ]} if ' | ' in command else {'exit_code': code, 'content': output}, timestamp_ms=timestamp_ms,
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

    def test_readonly_stream_filters(self):
        for suffix in (r"sed -n '/AssertionError\|E  /p' | head -40",
                       "head -40 | rg 'error' | sed --quiet -e '1,5p' -e '/error$/p'",
                       "sed -n '1,$p'"):
            self.assertTrue(is_verification_command(f'{COMMAND} 2>&1 | {suffix}'), suffix)
        for suffix in ("sed -n '1w /tmp/out'", "sed -n '1e id'", "sed -ni 'p'",
                       "sed -n 'p;w /tmp/out'", "sed -n 'p' input", "sed -n -f script",
                       "sed 'p'", "rg -r replacement pattern", "rg pattern path"):
            self.assertFalse(is_verification_command(f'{COMMAND} | {suffix}'), suffix)

    def test_pytest_maxfail_coverage_is_directional(self):
        broad = 'pytest file.py'
        for flag in ('-x', '--exitfirst', '-qx', '-xq', '-vx', '-xv'):
            narrow = f'pytest file.py::test_fn {flag}'
            self.assertTrue(covers_verification(broad, narrow))
            self.assertFalse(covers_verification(narrow, broad))
            self.assertFalse(covers_verification(f'{broad} {flag}', broad))
            self.assertTrue(covers_verification(f'{broad} --maxfail=3', narrow))
            self.assertFalse(covers_verification(narrow, f'{narrow} --maxfail=3'))
        self.assertTrue(covers_verification(f'{broad} --maxfail=0', f'{broad} -x'))

    def test_semantic_environment_changes_do_not_match(self):
        for prefix in ('env -u RUSTFLAGS', 'env --unset=PATH', 'env -i',
                       'env -- -u TMPDIR', 'env -u HOME', 'env -u TMPDIR RUSTFLAGS=-Dwarnings'):
            with self.subTest(prefix=prefix):
                self.assertFalse(covers_verification(COMMAND, f'{prefix} {COMMAND}'))


class TestAheadSalvageTest(unittest.TestCase):
    def disposition(self, calls=(), *, action=result(), observations=(), eligible=False,
                    yielded_ids=(), finished=True, writes=(), freshness=None, authority_status='succeeded',
                    completed_actions=(), yielded=False, reuse_eligible=True):
        candidate = ap.CandidateFacts._from_raw({
            'full_acceptance_eligible': eligible, 'tool_reuse_eligible': reuse_eligible,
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
                self.assertIsInstance(self.disposition([bash(COMMAND + '; git diff --check'), call]), ap.Discard)

    def test_yielded_candidate_uses_latest_turn_not_fork_calls(self):
        for calls, expected in (
            ([], ap.Discard),
            ([bash('git status')], ap.Yield),
            ([bash('touch src/lib.rs')], ap.Discard),
            ([bash(COMMAND)], ap.Salvage),
        ):
            with self.subTest(calls=calls):
                later = {'kind': 'model_inference', 'output': {'tool_calls': calls}}
                self.assertIsInstance(self.disposition(
                    [bash(COMMAND)], yielded=True, reuse_eligible=False, completed_actions=[later],
                ), expected)

    def test_text_only_turn_discards_even_while_candidate_is_running(self):
        self.assertEqual(self.disposition(), ap.Discard())
        self.assertEqual(self.disposition(action=None, finished=False), ap.Discard())

    def test_unrelated_readonly_turn_yields_without_text(self):
        for calls in ([bash('git status')], [bash('git diff')],
                      [{'name': 'read', 'arguments': {'path': 'src/lib.rs'}},
                       {'name': 'grep', 'arguments': {'pattern': 'test'}}],
                      [bash('cargo test --doc; git diff --check')],
                      [bash('cd other && ' + COMMAND + '; git status')]):
            with self.subTest(calls=calls):
                self.assertEqual(self.disposition(calls), ap.Yield())

    def test_pass_summary_only_for_covered_statement_in_compound_command(self):
        for calls in ([bash(COMMAND + '; git diff --check')],
                      [bash('env -u TMPDIR ' + COMMAND + ' && git status')],
                      [bash('cargo test --doc; ' + COMMAND + '; git status')]):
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
        disp = self.disposition([bash(COMMAND)], reuse_eligible=False, finished=False, action=result(
            code=101, output='error[E1234]: failed to compile\n' + 'details\n' * 600 + 'test failed\n',
        ))
        self.assertIsInstance(disp, ap.Salvage)
        self.assertFalse(disp.reuse_tool_result)
        note = disp.results[0].notification
        self.assertIn('Exit code: 101', note)
        self.assertIn('error[E1234]', note)
        self.assertIn('test failed', note)
        self.assertLessEqual(len(note), 3500)

    def test_match_still_prefers_promote_and_reuse(self):
        self.assertIsInstance(self.disposition([bash(COMMAND)], eligible=True), ap.Promote)
        disp = self.disposition([bash('env -u TMPDIR ' + COMMAND)])
        self.assertIsInstance(disp, ap.Salvage)
        self.assertEqual(disp.reuse_tool_result[0].target_action_id, 'target')
        self.assertNotIn('Fresh speculative verification', disp.results[0].notification)

    def test_filtered_candidate_cannot_replace_differently_filtered_output(self):
        filtered = COMMAND + ' | tail -5'
        for required in (COMMAND, COMMAND + ' | tail -40'):
            disp = self.disposition([bash(required)], action=result(command=filtered), eligible=True)
            self.assertIsInstance(disp, ap.Salvage)
            self.assertFalse(disp.reuse_tool_result)
            self.assertIn(filtered, disp.results[0].notification)
            self.assertTrue(self.disposition([bash(required)]).reuse_tool_result)
        self.assertTrue(self.disposition([bash(filtered)], action=result(command=filtered)).reuse_tool_result)
        self.assertTrue(verification_output_covers('cd tests && pytest file.py | tail -5',
                                                   'cd tests && pytest file.py::test_fn | tail -5'))
        self.assertFalse(verification_output_covers(filtered, COMMAND + ' 2>&1 | tail -5'))

    def test_losing_same_reuse_target_does_not_deliver_text(self):
        candidate = ap.CandidateFacts._from_raw({'tool_reuse_eligible': True})
        match = policy.match(
            ap.CandidateFacts._from_raw({'tool_calls': [bash(COMMAND)]}),
            ap.AuthoritySuffix._from_raw(None), candidate, [result()],
            ap.ActionFreshness._from_raw(None), '/workspace', (), (),
        )
        dispositions = policy.dispose([ap.DisposeCandidate._from_raw({
            'branch_id': branch_id, 'is_finished': True,
            'candidate': candidate, 'match': match.to_dict(),
        }) for branch_id in ('first', 'second')]).by_branch
        self.assertTrue(dispositions['first'].reuse_tool_result)
        self.assertEqual(dispositions['second'], ap.Discard())

    def test_waits_for_running_matching_verification_when_reuse_is_eligible(self):
        calls = [bash(COMMAND)]
        self.assertEqual(self.disposition(calls, action=None, finished=False), ap.Wait())
        self.assertEqual(self.disposition(calls, action=None, finished=False, reuse_eligible=False), ap.Yield())

    def test_invalid_and_stale_results_are_not_delivered(self):
        self.assertIsInstance(self.disposition(authority_status=None), ap.Yield)
        self.assertIsInstance(self.disposition([bash(COMMAND)], action=result(code=127)), ap.Discard)
        self.assertIsInstance(self.disposition([bash(COMMAND)], writes=['src/lib.rs']), ap.Discard)
        self.assertIsInstance(self.disposition([bash(COMMAND)], reuse_eligible=False, writes=['README.md'], freshness={
            'available': True, 'statuses': {'source': 'fresh'},
        }), ap.Salvage)

    def test_suppresses_already_delivered_conclusion(self):
        calls = [bash(COMMAND)]
        first = self.disposition(calls, reuse_eligible=False)
        self.assertIsInstance(first, ap.Salvage)
        previous = ap.ToolRecord._from_raw(dict(
            bash('env -u TMPDIR ' + COMMAND), action_id='other', status='succeeded',
            result={'exit_code': 0}, source_branch_id='other-branch', timestamp_ms=5,
            notification=first.results[0].notification,
        ))
        self.assertIsInstance(self.disposition(calls, reuse_eligible=False, observations=[previous]), ap.Discard)
        self.assertIsInstance(self.disposition(calls, reuse_eligible=False, yielded_ids=['source']), ap.Discard)
        edit = ap.ToolRecord._from_raw({'tool_name': 'edit', 'status': 'succeeded', 'timestamp_ms': 8})
        self.assertIsInstance(self.disposition(calls, reuse_eligible=False, observations=[edit, previous]), ap.Salvage)
