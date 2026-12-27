import json
import subprocess
from pathlib import Path
import sys
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch

import ascout_policy as ap
from ascout_policy.repo_profile import ProbeCases, RepoProfile
from ascout_policy.verification_matcher import RunnerSpec
from ascout_policy.verification import (
    covers_verification, covers_verification_statement, is_verification_command,
    is_inline_python_verification, match_verification_calls, verification_output_covers, verification_pipe_filter,
    verification_remainder,
)


COMMAND = 'cargo test --lib runtime::backends::filesystem'
READONLY_COMMANDS = (
    'grep -n 8394 testing/test_unittest.py; git status --short; git diff -- src/_pytest/unittest.py',
    'git diff -- src/_pytest/python.py && git diff --no-index /dev/null changelog/8394.bugfix.rst || true',
    r'grep -n "\[testenv\|commands\|black\|flake8" tox.ini | head -30',
    'git show HEAD | rg FIXME | grep test | tail -10 | wc -l || :',
)
WRITING_COMMANDS = (
    'tmp=$(mktemp -d); cat > "$tmp/test_issue.py"', 'git status; mktemp -d',
    'git status >> report', 'git status > report', 'cat "$(touch report)"',
    'cat "`touch report`"', 'X=value; git status', 'git status | tee report',
    "sed -i -n '1p' tox.ini", "sed -n '1w report' tox.ini", 'find . -delete',
    'find . -exec touch report \\;', 'git diff --output=report',
)
POLICIES = Path(__file__).resolve().parents[2] / 'assets/policy'
with patch.object(sys, 'path', [str(POLICIES / 'coding'), *sys.path]):
    import decisions

policy = decisions.test_ahead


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
    def setUp(self):
        cache = patch.dict(policy._INDEX_CACHE, clear=True)
        cache.start()
        self.addCleanup(cache.stop)
    def test_unset_noise_matches_plain_command(self):
        for prefix in ('env -u TMPDIR', 'env --unset=TMPDIR',
                       'env -u TMPDIR --unset=LC_ALL --'):
            with self.subTest(prefix=prefix):
                wrapped = f'{prefix} {COMMAND}'
                self.assertTrue(is_verification_command(wrapped))
                self.assertTrue(covers_verification(COMMAND, wrapped))
                self.assertTrue(covers_verification(wrapped, COMMAND))

    def test_python_interpreter_flags_match_plain_verification_and_pipe(self):
        required = 'python -m pytest test_requests.py -q -p no:cacheprovider'
        for flags in ('-W ignore', '-Wignore', '-u -B -W default', '-Bu -Wonce'):
            with self.subTest(flags=flags):
                check = f'python {flags} -m pytest test_requests.py -q'
                self.assertTrue(covers_verification(required, check))
                self.assertTrue(covers_verification(check, required))
                self.assertTrue(covers_verification(required, check + ' 2>&1 | tail -3'))
                self.assertIsNotNone(verification_pipe_filter(
                    required, check + ' 2>&1 | tail -3', '/ws', output_text='1 passed\n', exit_code=0,
                ))
                inline = f'''python {flags} -c 'import pytest; raise SystemExit(pytest.main(["test_requests.py"]))' '''
                self.assertTrue(is_inline_python_verification(inline))
                self.assertTrue(is_verification_command(inline))
                self.assertTrue(covers_verification(required, inline))

    def test_pipe_filter_accepts_timeout_for_passing_and_failing_checks(self):
        for candidate, required in (
            ('python -m pytest tests/config -q -p no:cacheprovider',
             'timeout 900 python -m pytest tests/config -q -p no:cacheprovider'),
            ('python -m pytest tests/config -q -p no:cacheprovider',
             'timeout 900 python -m pytest tests/config -q'),
            ('python tests/runtests.py responses.test_cookie',
             'timeout 300 python tests/runtests.py responses.test_cookie'),
        ):
            tail = 'tail -15' if 'runtests.py' in candidate else 'tail -4'
            for code, output in ((0, '1 passed'), (1, '1 failed')):
                with self.subTest(required=required, code=code):
                    self.assertEqual(verification_pipe_filter(
                        candidate, f'{required} 2>&1 | {tail}', '/ws', output_text=output,
                        exit_code=code, succeeded=code == 0,
                    ), tail)
            self.assertIsNone(verification_pipe_filter(
                candidate, 'PYTHONPATH=other ' + required + ' 2>&1 | tail -4', '/ws', output_text='1 passed',
            ))

    def test_pipe_filter_ignores_pytest_scratch_options_not_other_ini_overrides(self):
        candidate = 'python -m pytest astropy/nddata -q -p no:cacheprovider'
        grep = 'grep -E "passed|failed"'
        for suffix in ('--basetemp=/tmp/ndd', '--basetemp /tmp/ndd', '-o cache_dir=/tmp/cache',
                       '--override-ini=cache_dir=/tmp/cache', '-o addopts=-x', '--override-ini=addopts=-x'):
            with self.subTest(suffix=suffix):
                self.assertEqual(verification_pipe_filter(
                    candidate, f'{candidate} {suffix} 2>&1 | {grep}', '/ws', output_text='1 passed',
                ), None if 'addopts' in suffix else grep)

    def test_legacy_runner_detail_never_reuses_lower_verbosity(self):
        from ascout_policy.verification_matcher import CachedRun, DEFAULT_REGISTRY

        for command in ('python tests/runtests.py responses.test_cookie',
                        'python -m unittest responses.test_cookie', 'python manage.py test responses'):
            verbose = command + ' --verbosity=2'
            for flag in ('-v 2', '-v2', '--verbosity 2', '--verbosity=2') + (('-v',) if 'unittest' in command else ()):
                required = f'{command} {flag}'
                pipe = required + ' 2>&1 | grep passed'
                with self.subTest(required=required):
                    for candidate in (command, command + ' -v 1'):
                        self.assertFalse(covers_verification(candidate, required))
                        self.assertFalse(verification_output_covers(candidate, required))
                        self.assertIsNone(verification_pipe_filter(candidate, pipe, '/ws', output_text='...'))
                        self.assertIsNone(DEFAULT_REGISTRY.match(CachedRun(candidate, '...', 0), pipe, '/ws'))
                    self.assertTrue(covers_verification(verbose, required))
                    self.assertEqual(verification_pipe_filter(verbose, pipe, '/ws', output_text='passed'), 'grep passed')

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

    def test_directory_superset_with_trailing_diagnostics(self):
        broad = 'cd /workspace && python -m pytest astropy/ccddata astropy/nddata -q -p no:cacheprovider'
        narrow = ('cd /workspace && python -m pytest astropy/ccddata astropy/nddata/mixins '
                  '-q -p no:cacheprovider 2>&1 | tail -1')
        compound = narrow + '; echo ===; grep -n "^Bug Fixes" CHANGES.rst | head -2'
        self.assertTrue(match_verification_calls([bash(broad)], [bash(narrow)], workspace='/workspace')['matched'])
        self.assertFalse(match_verification_calls([bash(broad)], [bash(compound)], workspace='/workspace')['matched'])
        self.assertTrue(covers_verification_statement(broad, compound, '/workspace'))
        self.assertFalse(covers_verification_statement(narrow, broad + '; echo ===', '/workspace'))

    def test_statement_scope_safety(self):
        candidate = 'pytest tests/test_merge.py'
        for command in (
            'cd inner && git diff && pytest tests/test_merge.py -k attrs',
            'git stash && pytest tests/test_merge.py -k attrs',
            'git diff && pytest tests/test_other.py -k attrs',
        ):
            self.assertFalse(covers_verification_statement(candidate, command, '/workspace'), command)
        required = 'git diff && pytest tests/test_merge.py -k attrs'
        for suffix in ('-k other', '-m smoke', '-x', '--ignore=tests/test_merge.py'):
            self.assertFalse(covers_verification_statement(f'{candidate} {suffix}', required, '/workspace'), suffix)
        self.assertFalse(covers_verification(candidate, 'pytest tests/test_merge.py -k attrs'))

    def test_statement_scratch_redirects(self):
        check = 'pytest tests/test_merge.py'
        for previous, command in (
            (check, f'{check}>/tmp/check.out; echo "exit=$?"'),
            (check, f'{check} >> "/tmp/a nested/check output" 2>&1; echo done'),
            ('cd tests && pytest test_merge.py',
             'cd tests && pytest test_merge.py > .pytest_cache/check.out; echo done'),
            (check, f'{check} > /workspace/.cache/check.out; echo done'),
        ):
            with self.subTest(command=command):
                self.assertTrue(covers_verification_statement(
                    previous, command, '/workspace', require_non_mutating=True))
        for suffix in ('> report.out', '> /tmp/*.out', '> "$DEST"', '> /tmp/$(pwd)',
                       '> /tmp/../workspace/report.out', '> .git/config',
                       '2>/tmp/check.out', '> /tmp/check.out > report.out',
                       '> /tmp/check.out tests/test_other.py'):
            with self.subTest(suffix=suffix):
                self.assertFalse(covers_verification_statement(
                    check, f'{check} {suffix}; echo done', '/workspace', require_non_mutating=True))

    def test_semantic_environment_changes_do_not_match(self):
        for prefix in ('env -u RUSTFLAGS', 'env --unset=PATH', 'env -i',
                       'env -- -u TMPDIR', 'env -u HOME', 'env -u TMPDIR RUSTFLAGS=-Dwarnings'):
            with self.subTest(prefix=prefix):
                self.assertFalse(covers_verification(COMMAND, f'{prefix} {COMMAND}'))


    def test_predict_emits_zero_ms_predicted_tool_call(self):
        with patch.object(decisions.test_ahead, '_prediction_candidates', return_value=(
            ['tests/test_read.py', 'tests/test_other.py'], 'pytest -v tests/test_read.py')):
            prediction = policy.predict([], ap.ActionWrites(), '/ws', ap.PolicyState())
        zero = prediction.result.proposals[0]
        self.assertEqual(zero.payload['kind'], 'predicted_tool_calls')
        self.assertIn('-v', zero.payload['tool_calls'][0]['arguments']['command'])
        self.assertIn('tests/test_read.py', zero.payload['tool_calls'][0]['arguments']['command'])

    def test_effect_requires_unfiltered_readonly_verification(self):
        for command in ('cd /ws && python -m pytest tests/a.py -q -p no:cacheprovider',
                        'python tests/runtests.py responses.test_cookie', "pytest -k 'a | b > c'"):
            with self.subTest(command=command):
                self.assertIs(decisions.test_ahead_effect(
                    ap.EffectAction('tool_execution', 'bash', {'command': command}),
                ).mode, ap.EffectMode.ALLOW)
        for tool, args, reason in (
            ('bash', {'command': 'pytest tests/a.py 2>&1 | tail -15'}, 'test_ahead_must_run_unfiltered'),
            ('bash', {'command': 'pytest tests/a.py > /tmp/out.log'}, 'test_ahead_must_run_unfiltered'),
            ('bash', {'command': 'pytest tests/a.py >> /tmp/out.log'}, 'test_ahead_must_run_unfiltered'),
            ('bash', {'command': 'pytest tests/a.py 2>&1'}, 'test_ahead_must_run_unfiltered'),
            ('bash', {'command': 'git stash && pytest'}, 'test_ahead_readonly_verification'),
            ('edit', {'path': 'foo.py'}, 'test_ahead_readonly_verification'),
            ('write', {'path': 'foo.py'}, 'test_ahead_readonly_verification'),
            ('bash', {'command': 'cat foo.py'}, 'test_ahead_verification_only'),
            ('bash', {'command': 'cd .. && pytest'}, 'outside_workspace_boundary'),
        ):
            with self.subTest(tool=tool, args=args):
                effect = decisions.test_ahead_effect(ap.EffectAction('tool_execution', tool, args))
                self.assertIs(effect.mode, ap.EffectMode.DENY)
                self.assertEqual(effect.reason.split(':')[0], reason)

    def test_git_mutation_vetoes_other_tools_in_the_same_authority_turn(self):
        stash = result(command='git stash push -u && pytest tests/test_app.py && git stash pop')
        check = result(command='pytest tests/test_app.py')
        for turn in ([stash], [check, stash], [stash, check]):
            with self.subTest(turn=turn):
                self.assertFalse(policy.admit(turn, ap.ActionWrites(), '/ws'))

    def test_candidate_observations_neither_trigger_nor_interrupt_admission(self):
        salvaged_check = ap.ToolRecord._from_raw(dict(bash('pytest'), source_branch_id='scout'))
        self.assertFalse(policy.admit([salvaged_check], ap.ActionWrites(), '/ws'))
        check = result(command='pytest')
        for boundary in ({'role': 'assistant'}, {'kind': 'model_inference'}):
            with self.subTest(boundary=boundary):
                authority = ap.ToolRecord._from_raw(boundary)
                scout = ap.ToolRecord._from_raw(dict(boundary, source_branch_id='scout'))
                self.assertTrue(policy.admit([check, scout, salvaged_check], ap.ActionWrites(), '/ws'))
                self.assertFalse(policy.admit([check, authority, salvaged_check], ap.ActionWrites(), '/ws'))

    def test_predict_narrows_then_broadens_and_caps_until_a_new_edit(self):
        writes = ap.ActionWrites._from_raw({'by_action': [
            {'action_id': action, 'mounts': {'workspace': {'paths': [path]}}}
            for action, path in [('edit-1', 'src/app.py'), ('scratch', '.pytest_cache/state'),
                                 ('stash', 'src/app.py'), ('edit-2', 'src/app.py')]
        ]})
        edit = ap.ToolRecord._from_raw({'name': 'edit', 'action_id': 'edit-1'})
        pre_edit = result(command='pytest tests/test_old.py')
        state = ap.PolicyState()
        self.assertTrue(policy.admit([pre_edit, edit], writes, '/ws', state))
        first = policy.predict([pre_edit, edit], writes, '/ws', state)
        self.assertEqual(first.patch, {'test_ahead_epoch_edit_id': 'edit-1', 'test_ahead_epoch_count': 1})
        proposals = first.result.proposals
        proposal = next(item for item in proposals if item.provenance.label == 'test_ahead')
        self.assertIn('targeted test file', proposal.candidate_guidance)
        self.assertIn('or python tests/runtests.py', proposal.candidate_guidance)
        self.assertNotIn('pytest tests/test_old.py', proposal.candidate_guidance)

        command = 'pytest tests/test_app.py -q'
        turn = ap.ToolRecord._from_raw({'kind': 'model_inference'})
        scratch = ap.ToolRecord._from_raw({'name': 'write', 'action_id': 'scratch'})
        stash = result(command='git stash && pytest tests/test_stash.py && git stash pop', action_id='stash')
        candidate = ap.ToolRecord._from_raw(dict(bash('pytest tests/test_scout.py'), source_branch_id='scout'))
        history = [pre_edit, edit, turn, result(command=command), stash, turn,
                   scratch, result(command=command), candidate]
        state = ap.PolicyState(first.patch)
        self.assertTrue(policy.admit(history, writes, '/ws', state))
        second = policy.predict(history, writes, '/ws', state)
        self.assertEqual(second.patch, {'test_ahead_epoch_edit_id': 'edit-1', 'test_ahead_epoch_count': 2})
        proposals = second.result.proposals
        proposal = next(item for item in proposals if item.provenance.label == 'test_ahead')
        self.assertIn('immediate parent test subpackage or sibling test files', proposal.candidate_guidance)
        self.assertIn('NEVER the top-level package like `astropy` or `tests/`', proposal.candidate_guidance)
        self.assertEqual(proposal.candidate_guidance.count(f'- {command}'), 1)
        for excluded in ('test_old.py', 'test_stash.py', 'test_scout.py'):
            self.assertNotIn(excluded, proposal.candidate_guidance)

        state = ap.PolicyState(second.patch)
        history.extend([turn, result(command='pytest tests/app')])
        self.assertTrue(policy.admit(history, writes, '/ws', state))
        continued = policy.predict(history, writes, '/ws', state)
        self.assertTrue(continued.result.proposals)
        self.assertEqual(continued.patch['test_ahead_epoch_count'], 3)

        history.extend([turn, ap.ToolRecord._from_raw({'name': 'edit', 'action_id': 'edit-2'})])
        self.assertTrue(policy.admit(history, writes, '/ws', state))
        reset = policy.predict(history, writes, '/ws', state)
        self.assertEqual(reset.patch, {'test_ahead_epoch_edit_id': 'edit-2', 'test_ahead_epoch_count': 1})
        self.assertIn('targeted test file', reset.result.proposals[0].candidate_guidance)

    def test_predict_lists_all_distinct_checks(self):
        commands = [f'pytest tests/test_{i}.py' for i in range(8)]
        history = [result(command=cmd) for cmd in [*commands, commands[1]]]
        prediction = policy.predict(history, ap.ActionWrites(), '/ws', ap.PolicyState())
        self.assertEqual(prediction.patch['test_ahead_epoch_edit_id'], 'none')
        guidance = prediction.result.proposals[0].candidate_guidance
        self.assertEqual([line[2:] for line in guidance.splitlines() if line.startswith('- ')],
                         commands[:1] + commands[2:] + [commands[1]])


class TestAheadSalvageTest(unittest.TestCase):
    def disposition(self, calls=(), *, action=result(), observations=(), eligible=False,
                    yielded_ids=(), finished=True, writes=(), freshness=None, authority_status='succeeded',
                    completed_actions=(), yielded=False, reuse_eligible=True, active_tools=None,
                    candidate_status=None, candidate_calls=(), authority_result=None, workspace='/workspace'):
        candidate = ap.CandidateFacts._from_raw({
            'status': candidate_status, 'tool_calls': candidate_calls,
            'full_acceptance_eligible': eligible, 'tool_reuse_eligible': reuse_eligible,
            'yielded_action_ids': yielded_ids, 'yielded': yielded,
            'active_tools': ([bash(COMMAND)] if action is None else []) if active_tools is None else active_tools,
        })
        match = policy.match(
            ap.CandidateFacts._from_raw({
                'tool_calls': calls, 'status': authority_status, 'result': authority_result,
            }),
            ap.AuthoritySuffix._from_raw({
                'action_writes': {'mounts': {'workspace': {'paths': writes}}},
                'completed_actions': completed_actions,
            }),
            candidate, [action] if action is not None else [],
            ap.ActionFreshness._from_raw(freshness), workspace, (), observations,
        )
        return policy.dispose([ap.DisposeCandidate._from_raw({
            'branch_id': 'candidate', 'is_finished': finished,
            'candidate': candidate, 'match': match.to_dict(),
        })]).by_branch['candidate']

    def test_readonly_combinations_keep_running_candidate(self):
        for command in READONLY_COMMANDS:
            with self.subTest(command=command):
                calls = [bash(command)]
                self.assertTrue(policy.is_readonly_action('bash', calls[0]['arguments']))
                self.assertEqual(self.disposition(calls, action=None, finished=False), ap.Yield())
                self.assertEqual(self.disposition(calls), ap.Yield())

    def test_unknown_shell_commands_keep_candidate_until_write_evidence(self):
        pytest = 'pytest tests/test_app.py'
        for command in (
            "python - <<'EOF'\nprint('check')\nEOF", 'git diff && pyflakes app.py',
            'ls doc 2>/dev/null', 'cat > /tmp/repro.py', 'git diff && pytest tests/test_other.py',
        ):
            with self.subTest(command=command):
                calls = [bash(command)]
                self.assertEqual(self.disposition(calls, action=None, finished=False,
                                                  active_tools=[bash(pytest)]), ap.Yield())
                self.assertEqual(self.disposition(calls, action=result(command=pytest)), ap.Yield())
        self.assertEqual(self.disposition([bash('git diff')], action=result(command=pytest),
                                          yielded=True, writes=['app.py']), ap.Discard())

    def test_edit_and_write_only_discard_for_workspace_paths(self):
        for tool in ('edit', 'write'):
            for path, expected in (
                ('app.py', ap.Discard()), ('/workspace/app.py', ap.Discard()),
                ('/tmp/repro.py', ap.Yield()), ('/var/tmp/repro.py', ap.Yield()),
                ('/home/agent/.cache/repro.py', ap.Yield()),
            ):
                with self.subTest(tool=tool, path=path):
                    calls = [{'name': tool, 'arguments': {'path': path}}]
                    self.assertEqual(self.disposition(calls), expected)
                    self.assertEqual(self.disposition(calls, action=None, finished=False), expected)
                    self.assertEqual(self.disposition(calls, action=None, active_tools=[], finished=False),
                                     expected)

    def test_explicit_freshness_conflict_blocks_reuse_without_authority_writes(self):
        authority = ap.CandidateFacts._from_raw({'tool_calls': [bash(COMMAND)], 'status': 'succeeded'})
        suffix = ap.AuthoritySuffix._from_raw({})
        candidate = ap.CandidateFacts._from_raw({'tool_reuse_eligible': True})
        for hazard in ({'statuses': {'source': 'tainted'}}, {'waw_conflicts': ['source']}):
            with self.subTest(hazard=hazard):
                match = policy.match(authority, suffix, candidate, [result()],
                                     ap.ActionFreshness._from_raw({'available': True, **hazard}),
                                     '/workspace', (), ())
                self.assertEqual(match, ap.Match.incompatible({'premise': 'conflict'}))
                self.assertFalse(match.reusable_tools)

    def test_completed_external_writes_leave_the_verification_premise_unmodified(self):
        for path, expected in (
            ('/var/tmp/repro.py', ap.Yield()), ('/home/agent/.cache/repro.py', ap.Yield()),
            ('/workspace/app.py', ap.Discard()),
        ):
            with self.subTest(path=path):
                self.assertEqual(self.disposition([bash('git diff')], writes=[path]), expected)

    def test_write_combinations_wait_for_write_evidence(self):
        for command in WRITING_COMMANDS:
            with self.subTest(command=command):
                calls = [bash(command)]
                self.assertFalse(policy.is_readonly_action('bash', calls[0]['arguments']))
                self.assertEqual(self.disposition(calls, action=None, active_tools=[], finished=False), ap.Yield())
                self.assertEqual(self.disposition(calls, action=None, finished=False), ap.Yield())
                self.assertEqual(self.disposition(calls, writes=['report']), ap.Discard())

    def test_only_unfinished_model_without_tools_survives_readonly_turn(self):
        calls = [bash(READONLY_COMMANDS[0])]
        self.assertEqual(self.disposition(calls, action=None, active_tools=[], finished=False,
                                          candidate_calls=calls), ap.Yield())
        self.assertEqual(self.disposition(calls, action=None, active_tools=[], finished=False,
                                          candidate_status='succeeded', candidate_calls=calls), ap.Discard())
        self.assertEqual(self.disposition(calls, action=None, active_tools=[]), ap.Discard())
        self.assertEqual(self.disposition(calls, action=None, active_tools=[], finished=False,
                                          writes=['src/lib.rs']), ap.Discard())
        self.assertEqual(self.disposition(calls, action=None, active_tools=[bash('touch report')],
                                          finished=False), ap.Discard())
        self.assertEqual(self.disposition(calls, action=result(command='git status'),
                                          finished=False), ap.Discard())
        self.assertEqual(self.disposition(action=None, active_tools=[], finished=False,
                                          authority_status=None), ap.Yield())

    def test_unsettled_write_intent_blocks_text_delivery(self):
        for call, expected in (
            ({'name': 'edit', 'arguments': {'path': 'src/lib.rs'}}, ap.Discard()),
            ({'name': 'write', 'arguments': {'path': 'src/lib.rs'}}, ap.Discard()),
            (bash('touch src/lib.rs'), ap.Yield()),
            (bash(COMMAND + '; git add src/lib.rs'), ap.Yield()),
            (bash(COMMAND + ' >check.log; tail -15 check.log'), ap.Yield()),
            (bash('mkdir -p .cache && ' + COMMAND), ap.Yield()),
        ):
            with self.subTest(call=call):
                self.assertEqual(self.disposition([bash(COMMAND + '; git diff --check'), call],
                                                  reuse_eligible=False), expected)

    def test_yielded_candidate_uses_latest_turn_not_fork_calls(self):
        for calls, expected in (
            ([], ap.Discard),
            ([bash('git status')], ap.Yield),
            ([bash('touch src/lib.rs')], ap.Yield),
            ([bash(COMMAND)], ap.Salvage),
        ):
            with self.subTest(calls=calls):
                later = {'kind': 'model_inference', 'output': {'tool_calls': calls}}
                self.assertIsInstance(self.disposition(
                    [bash(COMMAND)], yielded=True, reuse_eligible=False, completed_actions=[later],
                ), expected)

    def test_text_only_turn_discards_even_while_candidate_is_running(self):
        text = {'content': 'Done'}
        self.assertEqual(self.disposition(authority_status=None, authority_result=text), ap.Discard())
        self.assertEqual(self.disposition(action=None, finished=False, authority_status=None,
                                          authority_result=text), ap.Discard())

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
                disp = self.disposition(calls, action=action, eligible=True, reuse_eligible=False)
                self.assertIsInstance(disp, ap.Salvage)
                self.assertFalse(disp.reuse_tool_result)
                note = disp.results[0].notification
                self.assertIn('Fresh speculative verification on current unmodified workspace', note)
                self.assertIn(COMMAND, note)
                self.assertIn('Exit code: 0', note)
                self.assertIn('10 passed', note)
                self.assertLessEqual(note.count('old warning'), 19)
                self.assertLessEqual(len(note), 1500)

    def test_pytest_summary_for_recorded_compound_shapes(self):
        check = 'pytest tests/test_merge.py'
        action = result(command=check, output='10 passed')
        for command in (
            f'{check} 2>&1 | tail -3; echo "---"; pytest tests/ -q -x 2>&1 | tail -3',
            f'cd /workspace && git diff; echo; {check} -q 2>&1 | tail -1',
            f'cd /workspace && git diff && {check} -q -k "attrs" 2>&1 | tail -2',
            f'{check} > /tmp/pt_full.log 2>&1; echo "exit=$?"; grep -E "passed|failed" /tmp/pt_full.log | head -20',
        ):
            with self.subTest(command=command):
                self.assertTrue(covers_verification_statement(check, command, '/workspace'))
                disp = self.disposition([bash(command)], action=action, eligible=True, reuse_eligible=False)
                self.assertIsInstance(disp, ap.Salvage)
                self.assertFalse(disp.reuse_tool_result)
                self.assertIn(check, disp.results[0].notification)
        for command in (f'{check}; echo "$(touch report)"', f'{check}; touch report',
                        f'{check} > /tmp/../workspace/report.log 2>&1; echo "exit=$?"'):
            self.assertEqual(self.disposition([bash(command)], action=action), ap.Yield())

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

    def test_temporary_cache_prefix_reuses_plain_pytest(self):
        check = 'python -m pytest tests/config -q'
        action = result(command=check)
        for assignment, expected in (
            ('XDG_CACHE_HOME=/tmp/pylint-cache-new', True),
            ('XDG_CACHE_HOME=/workspace/project-cache', False),
            ('XDG_CACHE_HOME=/tmp/../workspace/project-cache', False),
            ('PYTHONPATH=/tmp/project', False),
            ('DJANGO_SETTINGS_MODULE=project.settings', False),
        ):
            with self.subTest(assignment=assignment):
                disp = self.disposition([bash(f'{assignment} {check}')], action=action)
                self.assertEqual(bool(getattr(disp, 'reuse_tool_result', None)), expected)
                if not expected:
                    self.assertFalse(covers_verification(f'{assignment} {check}', check))

    def test_readonly_remainder_runs_on_the_correct_side(self):
        check = 'python -m pytest tests/test_self.py -q'
        for command, remainder, position in (
            (f'ls tests/*.py | head -30 && {check}', 'ls tests/*.py | head -30', 'after'),
            (f'{check} && git diff --stat', 'git diff --stat', 'before'),
        ):
            with self.subTest(command=command):
                # Partial tool reuse must not promote the candidate in place of the compound call.
                calls = [bash(f'cd /repo && {command}')]
                disp = self.disposition(calls, action=result(command=check), eligible=True, workspace='/repo')
                self.assertIsInstance(disp, ap.Salvage)
                reuse, = disp.reuse_tool_result
                self.assertEqual(reuse.arguments, {'command': f'cd /repo && {remainder}'})
                self.assertEqual(reuse.output_position, position)

    def test_remainder_rejects_failed_check_suffix_and_unsafe_commands(self):
        check = 'python -m pytest tests/test_self.py -q'
        for action in (result(command=check, code=1), ap.ToolRecord._from_raw(dict(
                bash(check), action_id='source', status='succeeded',
                result={'exit_code': 0, 'is_error': True}))):
            disp = self.disposition([bash(f'{check} && git diff --stat')], action=action)
            self.assertFalse(getattr(disp, 'reuse_tool_result', None))
        for command in (f'git status && {check} && git diff --stat', f'{check} && touch report',
                        f'git stash && {check}', f'cd other && ls && {check}',
                        f'{check} && echo "exit=$?"', f'ls && {check} | head -1'):
            with self.subTest(command=command):
                disp = self.disposition([bash(command)], action=result(command=check))
                self.assertFalse(getattr(disp, 'reuse_tool_result', None))

    def test_match_still_prefers_promote_and_reuse(self):
        self.assertIsInstance(self.disposition([bash(COMMAND)], eligible=True), ap.Promote)
        disp = self.disposition([bash('env -u TMPDIR ' + COMMAND)])
        self.assertIsInstance(disp, ap.Salvage)
        self.assertEqual(disp.reuse_tool_result[0].target_action_id, 'target')
        self.assertFalse(disp.results)

    def test_failed_check_after_cd_can_be_reused(self):
        command = 'cd /ws && python -m pytest tests/test_self.py -q'
        for code in (1, 4):
            with self.subTest(code=code):
                disposition = self.disposition([bash(command)], action=result(command=command, code=code),
                                               workspace='/ws')
                self.assertIsInstance(disposition, ap.Salvage)
                self.assertEqual(disposition.reuse_tool_result[0].sources[0].action_id, 'source')

    def test_admit_after_compound_verification(self):
        command = 'cd /ws && python -m pytest tests/test_self.py -q'
        for suffix in (' 2>&1 | tail -4; echo "exit=${PIPESTATUS[0]}"',
                       ' > /tmp/x.log 2>&1; echo "exit code: $?"; grep FAILED /tmp/x.log'):
            with self.subTest(suffix=suffix):
                self.assertTrue(policy.admit([result(command=command + suffix)], ap.ActionWrites(), '/ws'))

    def test_pipe_normalizes_pytest_noise_and_interspersed_options(self):
        command = 'cd /ws && python -m pytest tests/test_self.py tests/config/ -p no:cacheprovider -q'
        for check in (
            'cd /ws && python -m pytest -q tests/test_self.py -W ignore tests/config/ -p no:cacheprovider',
            'cd /ws && python -m pytest -q -Wignore --disable-warnings --no-header --color=no tests/test_self.py tests/config',
        ):
            with self.subTest(check=check):
                required = check + ' 2>&1 | grep -E "passed|failed|error" | tail -3'
                self.assertEqual(verification_pipe_filter(command, required, '/ws', output_text='1 passed'),
                                 'grep -E "passed|failed|error" | tail -3')
                for flag in ('-v', '-s', '-rA', '--tb=short', '-k test_one', '-m smoke', '-x', '--maxfail=2'):
                    with self.subTest(flag=flag):
                        self.assertIsNone(verification_pipe_filter(
                            command, f'{check} {flag} 2>&1 | tail -3', '/ws', output_text='1 passed'))

    def test_pipe_replays_status_display_and_waits_while_running(self):
        command = 'cd /ws && python -m pytest tests/test_self.py -q -p no:cacheprovider'
        pipe = 'cd /ws && python -m pytest -W ignore tests/test_self.py -q 2>&1 | tail -4'
        for display, expected in (
            ('echo "exit=${PIPESTATUS[0]}"', 'echo "exit=4"'),
            ('echo "${PIPESTATUS[0]}"', 'echo "4"'),
            ('echo "exit code: $?"', 'echo "exit code: $?"'),
            (r'''printf 'exit=%s\n' "${PIPESTATUS[0]}"''', r'''printf 'exit=%s\n' "4"'''),
        ):
            with self.subTest(display=display):
                required = f'{pipe}; {display}'
                self.assertIsNotNone(verification_pipe_filter(command, required, '/ws', output_text=''))
                self.assertEqual(self.disposition([bash(required)], action=None, finished=False,
                                                  active_tools=[bash(command)], workspace='/ws'), ap.Wait())
                disposition = self.disposition([bash(required)], workspace='/ws',
                                               action=result(command=command, code=4, output='no tests ran'))
                self.assertIsInstance(disposition, ap.Salvage)
                reuse, = disposition.reuse_tool_result
                self.assertEqual((reuse.output_position, reuse.arguments),
                                 ('pipe', {'command': f'tail -4; {expected}'}))
        for display in ('echo "${PIPESTATUS[1]}"', 'echo "$? $(id)"', 'echo "$?" > /tmp/log',
                        'echo "$?"; rm foo', 'printf -v name "%s" "$?"'):
            with self.subTest(unsafe=display):
                self.assertIsNone(verification_pipe_filter(command, f'{pipe}; {display}', '/ws',
                                                           output_text='1 passed'))

    def test_pipe_replays_readonly_prefix_and_waits_while_running(self):
        check = 'python -m pytest astropy/nddata -q'
        for prefix in ('git diff astropy/nddata/mixins/tests/test_ndarithmetic.py', 'echo "=== check ==="',
                       'git status --short; git diff --stat'):
            with self.subTest(prefix=prefix):
                required = f'cd /ws && {prefix} && {check} 2>&1 | tail -2'
                for running in (False, True):
                    with self.subTest(running=running):
                        disp = self.disposition([bash(required)], workspace='/ws', finished=not running,
                                                action=None if running else result(command=check, output='23 passed'),
                                                active_tools=[bash(check)] if running else [])
                        if running:
                            self.assertEqual(disp, ap.Wait())
                        else:
                            reuse, = disp.reuse_tool_result
                            self.assertEqual(reuse.output_position, 'pipe')
                            self.assertEqual(reuse.arguments, {
                                'command': f'( cd /ws && {prefix} ) < /dev/null && ( tail -2 )',
                            })

    def test_pipe_replays_readonly_prefix_and_pipeline_status(self):
        check = 'python -m pytest tests/test_self.py tests/config/ -p no:cacheprovider -W ignore -q'
        required = f'cd /ws && ls tests/lint/ 2>/dev/null; {check} 2>&1 | tail -4; echo "exit=${{PIPESTATUS[0]}}"'
        disp = self.disposition([bash(required)], workspace='/ws', action=result(command=check, output='23 passed'))
        reuse, = disp.reuse_tool_result
        self.assertEqual((reuse.output_position, reuse.arguments), ('pipe', {
            'command': '( cd /ws && ls tests/lint/ 2>/dev/null ) < /dev/null ; ( tail -4; echo "exit=0" )',
        }))

    def test_pipe_replays_readonly_suffix_only_when_eligible(self):
        check = 'python -m pytest astropy/nddata -q'
        pipe = f'{check} 2>&1 | tail -2'
        for sep, code in (('&&', 0), (';', 1)):
            with self.subTest(sep=sep):
                required = f'cd /ws && {pipe} {sep} git status --short'
                disp = self.disposition([bash(required)], workspace='/ws', action=result(command=check, code=code))
                reuse, = disp.reuse_tool_result
                self.assertEqual((reuse.output_position, reuse.arguments), ('pipe', {
                    'command': f'( tail -2 ) {sep} ( cd /ws && git status --short ) < /dev/null',
                }))
        required = f'cd /ws && {pipe} && git status --short'
        self.assertEqual(self.disposition([bash(required)], workspace='/ws', action=None, finished=False,
                                          active_tools=[bash(check)]), ap.Wait())
        failed = self.disposition([bash(required)], workspace='/ws', action=result(command=check, code=1))
        self.assertFalse(getattr(failed, 'reuse_tool_result', None))
        for required in (f'rm foo && {pipe}', f'{pipe}; rm foo', f'git status || {pipe}',
                         f'{pipe} || git status', f'ls > report; {pipe}', f'git status 2>/dev/null && {pipe}',
                         f'{pipe}; git status < report', f'{pipe} && git status; git diff'):
            with self.subTest(unsafe=required):
                disp = self.disposition([bash(required)], action=result(command=check))
                self.assertFalse(getattr(disp, 'reuse_tool_result', None))

    def test_pipe_reuses_nddata_suite_before_unconditional_followup(self):
        workspace = '/var/tmp/ascout-live/work/output/workspace'
        check = 'python -m pytest astropy/nddata/ -q'
        candidate = f'cd {workspace} && {check} -p no:cacheprovider'
        pipe = f'{check} 2>&1 | tail -4'
        followup = ('echo ---; python -m pytest astropy/nddata/tests/test_nddata.py -q -k "one_mask" '
                    '2>&1 | tail -3; echo ---; git diff; git status --short')
        required = f'cd {workspace}; {pipe}; {followup}'
        running = [bash(candidate)]
        self.assertEqual(self.disposition([bash(required)], workspace=workspace, action=None, finished=False,
                                          active_tools=running, candidate_calls=running), ap.Wait())
        for code in (0, 1):
            with self.subTest(code=code):
                disp = self.disposition([bash(required)], workspace=workspace,
                                        action=result(command=candidate, code=code, output='summary'))
                reuse, = disp.reuse_tool_result
                self.assertEqual((reuse.output_position, reuse.arguments), ('pipe', {
                    'command': f'( tail -4 ) ; ( cd {workspace} && {followup} ) < /dev/null',
                }))
        self.assertIsNone(verification_pipe_filter(
            candidate, f'cd {workspace}; {pipe}; git stash -q && {check}; git stash pop -q',
            workspace, output_text='summary',
        ))

    def test_pipe_matches_candidate_with_semicolon_cd_preamble(self):
        check = 'python -m pytest a.py -q'
        self.assertEqual(verification_pipe_filter(
            f'cd /ws; {check}', f'cd /ws && {check} 2>&1 | tail -5', '/ws', output_text='summary',
        ), 'tail -5')

    def test_remainder_reuses_unconditional_followup_only_after_success(self):
        check = 'python -m pytest a.py -q'
        followup = 'python -m pytest b.py -q'
        required = f'cd /ws; {check}; echo ---; {followup}'
        disp = self.disposition([bash(required)], workspace='/ws', action=result(command=check))
        reuse, = disp.reuse_tool_result
        self.assertEqual((reuse.output_position, reuse.arguments), ('before', {
            'command': f'cd /ws && echo ---; {followup}',
        }))
        # Pi cannot prepend a cached tool error to the replayed suffix.
        failed = self.disposition([bash(required)], workspace='/ws', action=result(command=check, code=1))
        self.assertFalse(getattr(failed, 'reuse_tool_result', None))
        chain = f'{check}; echo --- && {followup}'
        self.assertEqual(verification_remainder(check, chain, '/ws', succeeded=True),
                         (f'echo --- && {followup}', 'before'))
        self.assertIsNone(verification_remainder(check, chain, '/ws', succeeded=False))
        self.assertIsNone(verification_remainder(check, f'{check} && {followup}', '/ws', succeeded=False))
        self.assertIsNone(verification_remainder(check, f'ls missing; {check}', '/ws', succeeded=True))
        for succeeded in (True, False):
            self.assertIsNone(verification_remainder(
                check, f'{check} && echo ---; {followup}', '/ws', succeeded=succeeded,
            ))

    def test_verification_suffix_rejects_status_and_redirects(self):
        check = 'python -m pytest a.py -q'
        for suffix in ('pytest b.py >>report', 'pytest b.py <report', 'pytest b.py -k "$?"'):
            with self.subTest(suffix=suffix):
                self.assertIsNone(verification_pipe_filter(
                    check, f'{check} 2>&1 | tail -5; {suffix}', '/ws', output_text='',
                ))
                self.assertIsNone(verification_remainder(check, f'{check}; {suffix}', '/ws', succeeded=True))

    def test_semicolon_cd_preambles_cannot_leave_workspace(self):
        check = 'python -m pytest a.py -q'
        for cd in ('cd /tmp', 'cd /ws/../tmp', 'cd foo; cd ../..'):
            with self.subTest(cd=cd):
                candidate = f'{cd}; {check}'
                piped = f'{check} 2>&1 | tail -5'
                self.assertIsNone(verification_pipe_filter(candidate, f'{cd}; {piped}', '/ws', output_text=''))
                self.assertIsNone(verification_pipe_filter(check, f'{cd}; {piped}', '/ws', output_text=''))
                self.assertIsNone(verification_remainder(check, f'{candidate}; git diff', '/ws', succeeded=True))

    def test_readonly_pipe_reuses_complete_success_or_failure_output(self):
        command = 'pytest tests/test_self.py tests/config -q -p no:warnings'
        for code, pipeline in ((0, 'tail -3'), (1, "grep -E '^FAILED' | sed 's/ - .*//'"),
                               (1, 'tail -3')):
            with self.subTest(code=code, pipeline=pipeline):
                disp = self.disposition([bash(f'timeout 900 {command} 2>&1 | {pipeline}')], eligible=True,
                                        action=result(command=command, code=code, output='FAILED test - reason\n'))
                reuse, = disp.reuse_tool_result
                self.assertEqual(reuse.output_position, 'pipe')
                self.assertEqual(reuse.arguments, {'command': pipeline})

    def test_pipe_matches_trailing_stderr_merge_and_pytest_path_cache_noise(self):
        command = 'cd /workspace && python -m pytest astropy/nddata -q -p no:cacheprovider'
        bare = 'pytest astropy/nddata -q -p no:cacheprovider'
        for candidate, check in ((command + ' 2>&1', command),
                                 ('pytest astropy/nddata/ -q', bare),
                                 ('pytest astropy/nddata/ -q -pno:cacheprovider', bare)):
            with self.subTest(candidate=candidate):
                required = check + ' 2>&1 | tail -1'
                self.assertEqual(verification_pipe_filter(candidate, required, '/workspace',
                                                          output_text='summary'), 'tail -1')
                disp = self.disposition([bash(required)], action=result(command=candidate, output='summary'))
                self.assertEqual(disp.reuse_tool_result[0].output_position, 'pipe')
                running = [bash(candidate)]
                self.assertEqual(self.disposition([bash(required)], action=None, finished=False, eligible=True,
                                                  active_tools=running, candidate_calls=running), ap.Wait())

    def test_pipe_keeps_pytest_options_and_rejects_other_candidate_operators(self):
        command = 'pytest astropy/nddata -q -k test_one'
        for candidate in (command.replace('-q', '-v'), command.replace('test_one', 'test_two'),
                          command + ' 2>&1 2>&1', command + ' > report 2>&1',
                          command + ' 2>&1 | tail -1', command + ' 2>&1; true'):
            with self.subTest(candidate=candidate):
                self.assertIsNone(verification_pipe_filter(candidate, command + ' 2>&1 | tail -1',
                                                           '/workspace', output_text='summary'))
        self.assertIsNone(verification_pipe_filter(command + ' -k name/', command + ' -k name 2>&1 | tail -1',
                                                   '/workspace', output_text='summary'))

    def test_unsafe_or_incomplete_pipe_does_not_reuse(self):
        command = 'pytest tests/test_self.py tests/config -q -p no:warnings'
        for suffix, output in (
            (' | tail -3', 'output'), (' 2>&1 | tee /tmp/x', 'output'),
            (' 2>&1 | tail -3 > /tmp/out', 'output'),
            (" 2>&1 | sed -i 's/a/b/'", 'output'),
            (" 2>&1 | sed 's/a/b/e'", 'output'),
            (' 2>&1 | tail $(id)', 'output'), (' 2>&1 | tail -3', '[truncated]'),
            (' 2>&1 | tail -3', 'Output truncated'), (' 2>&1 | tail -3', '22 lines omitted'),
            (' 2>&1 | grep -r pattern', 'output'), (' 2>&1 | sort -o /tmp/out', 'output'),
            (' 2>&1 | uniq - /tmp/out', 'output'), (' 2>&1 | X=1 head', 'output'),
            (' 2>&1 | head || true', 'output'), (' 2>&1 | tail -3; rm foo', 'output'),
            (' -v 2>&1 | tail -3', 'output'), ('2>&1 | tail -3', 'output'),
        ):
            with self.subTest(suffix=suffix, output=output):
                disp = self.disposition([bash(command + suffix)], action=result(command=command, output=output))
                self.assertFalse(getattr(disp, 'reuse_tool_result', None))

    def test_pipe_rejects_output_flags_and_explicit_truncation(self):
        command = 'pytest tests/test_self.py'
        self.assertIsNone(verification_pipe_filter(command, command + ' 2>&1 | tail -3', '/workspace',
                                                   output_text='output', truncated=True))
        command += ' --junitxml=report.xml'
        self.assertIsNone(verification_pipe_filter(command, command + ' 2>&1 | tail -3', '/workspace',
                                                   output_text='output'))

    def test_running_verification_waits_for_pipe_and_remainder_reuse(self):
        command = 'python -m pytest tests/test_self.py tests/config -q -p no:warnings'
        pipe_call = bash(command + ' 2>&1 | tail -3')
        running = [bash(command)]
        match = policy.match(
            ap.CandidateFacts._from_raw({
                'tool_calls': [pipe_call], 'status': 'succeeded',
            }),
            ap.AuthoritySuffix._from_raw({}),
            ap.CandidateFacts._from_raw({
                'tool_calls': running, 'active_tools': running,
                'tool_reuse_eligible': True,
            }),
            [], ap.ActionFreshness._from_raw(None), '/workspace', (), (),
        )
        self.assertIs(match.details.get('verification_running'), True)
        self.assertEqual(match.details.get('target_action_id'), 'target')
        for call in (pipe_call, bash('ls tests && ' + command), bash(command + ' && touch report')):
            with self.subTest(call=call):
                self.assertEqual(self.disposition([call], action=None, finished=False, eligible=True,
                                                  active_tools=running, candidate_calls=running), ap.Wait())

        self.assertEqual(self.disposition([bash(command + ' && ls tests')], action=None, finished=False,
                                          active_tools=running, candidate_calls=running), ap.Wait())
        for call in (bash('touch report && ' + command),
                     bash('python -m pytest tests/test_other.py -q 2>&1 | tail -3')):
            with self.subTest(call=call):
                self.assertEqual(self.disposition([call], action=None, finished=False,
                                                  active_tools=running, candidate_calls=running), ap.Yield())

        for key, value in (('run_in_background', True), ('workdir', '/other'), ('cwd', '/other'),
                           ('sandbox_permissions', 'require_escalated')):
            with self.subTest(key=key):
                call = bash(command + ' 2>&1 | tail -3')
                call['arguments'][key] = value
                self.assertEqual(self.disposition([call], action=None, finished=False,
                                                  active_tools=running, candidate_calls=running), ap.Yield())

        completed = self.disposition([pipe_call], action=result(command=command, output='1 passed\n'))
        reuse, = completed.reuse_tool_result
        self.assertEqual((reuse.output_position, reuse.arguments), ('pipe', {'command': 'tail -3'}))

    def test_filtered_candidate_cannot_replace_differently_filtered_output(self):
        filtered = COMMAND + ' | tail -5'
        for required in (COMMAND, COMMAND + ' | tail -40'):
            disp = self.disposition([bash(required)], action=result(command=filtered), eligible=True)
            self.assertIsInstance(disp, ap.Salvage)
            self.assertFalse(disp.reuse_tool_result)
            self.assertIn(filtered, disp.results[0].notification)
        self.assertFalse(self.disposition([bash(COMMAND + ' | tail -40')]).reuse_tool_result)
        self.assertTrue(self.disposition([bash(COMMAND)]).reuse_tool_result)
        self.assertTrue(self.disposition([bash(filtered)], action=result(command=filtered)).reuse_tool_result)
        self.assertTrue(verification_output_covers('cd tests && pytest file.py | tail -5',
                                                   'cd tests && pytest file.py::test_fn | tail -5'))
        self.assertFalse(verification_output_covers(filtered, COMMAND + ' 2>&1 | tail -5'))

    def test_dispose_waits_for_running_candidate_only_over_partial_reuse(self):
        def candidate(branch, match, finished):
            return ap.DisposeCandidate._from_raw({'branch_id': branch, 'is_finished': finished,
                                                 'candidate': {'tool_reuse_eligible': True}, 'match': match.to_dict()})
        for partial in (True, False):
            with self.subTest(partial=partial):
                reuse = ap.ToolReuse(sources=(ap.ToolReuseSource('source'),), target_action_id='target')
                ready = candidate('ready', ap.Match.incompatible({'partial_reuse': partial}, reusable_tools=[reuse]), True)
                running = candidate('running', ap.Match.incompatible({
                    'verification_running': True, 'target_action_id': 'target',
                }), False)
                by_branch = policy.dispose([ready, running]).by_branch
                self.assertEqual(by_branch['ready'], ap.Yield() if partial else ap.Salvage(results=[], reuse_tool_result=[ap.ToolReuse(sources=(ap.ToolReuseSource('source'),), target_action_id='target')]))
                self.assertEqual(by_branch['running'], ap.Wait() if partial else ap.Discard())

    def test_dispose_delivers_multisource_reuse_results(self):
        reuse = ap.ToolReuse(
            target_action_id='target',
            sources=(ap.ToolReuseSource('source-a', 'branch'), ap.ToolReuseSource('source-b', 'branch')),
        )
        match = ap.Match.incompatible(
            reusable_tools=[reuse],
            salvageable_results=[ap.DeliveredResult('source-a', 'reused output')],
        )
        candidate = ap.CandidateFacts._from_raw({'tool_reuse_eligible': True})
        disposition = policy.dispose([ap.DisposeCandidate._from_raw({
            'branch_id': 'branch', 'is_finished': True, 'candidate': {'tool_reuse_eligible': True},
            'match': match.to_dict(),
        })]).by_branch['branch']
        self.assertEqual(disposition.results, list(match.salvageable_results))
        self.assertEqual(disposition.reuse_tool_result, [reuse])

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

    def test_whole_running_verification_prefers_promote_when_full_acceptance_is_eligible(self):
        calls = [bash(COMMAND)]
        self.assertEqual(self.disposition(calls, action=None, finished=False, eligible=True), ap.Promote())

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


class TestAheadIntegrationRegression(unittest.TestCase):
    def setUp(self):
        cache = patch.dict(policy._INDEX_CACHE, clear=True)
        cache.start()
        self.addCleanup(cache.stop)

    def test_registry_mounts_verified_custom_runner_from_checkout_cache(self):
        with TemporaryDirectory() as temporary, patch.dict('os.environ', {'XDG_CACHE_HOME': temporary}):
            workspace = str(Path(temporary, 'repo'))
            entry = 'scripts/test_custom.sh'
            runner = Path(workspace, entry)
            runner.parent.mkdir(parents=True)
            runner.write_text('#!/bin/sh\nfor t; do echo "$t PASS"; done\n')
            runner.chmod(0o755)
            for argv in (['init', '-q'], ['add', '.'], ['-c', 'user.name=test', '-c', 'user.email=test@example.test',
                                                       'commit', '-qm', 'test runner']):
                subprocess.run(['git', *argv], cwd=workspace, capture_output=True, check=True)
            cmd = './' + entry
            cases = ProbeCases((cmd, 'a'), (cmd, 'a', 'b'), ((cmd, 'a', '--write'),),
                               lambda result: dict(line.split() for line in result.stdout.splitlines()), lambda _: 0)
            spec = RunnerSpec((cmd,), r'(?P<unit>[a-z]+) (?P<status>PASS|FAIL)')
            candidate = ap.CandidateFacts._from_raw({'tool_reuse_eligible': True})
            source = result(command=cmd + ' a', output='a PASS\n')
            calls = [bash(cmd + ' a b | tail -2')]

            def match():
                return policy._registry_match(candidate, [source], calls, set(), 'unmodified', workspace)

            self.assertIsNone(match())
            profile = RepoProfile.load(workspace)
            self.assertTrue(profile.install_runner_spec(entry, cases, llm_complete=lambda _: json.dumps(spec.to_dict())))
            matched = match()
            reuse, = matched.reusable_tools
            self.assertEqual(reuse.sources[0].action_id, 'source')
            self.assertTrue(matched.details['partial_reuse'])
            replay = subprocess.run(['bash', '-o', 'pipefail', '-c', reuse.arguments['command']], cwd=workspace,
                                    input='a PASS\n', capture_output=True, text=True, check=True)
            self.assertEqual(replay.stdout, 'a PASS\nb PASS\n')
            for suffix in (' > output', ' >output'):
                self.assertIsNone(policy._registry_match(candidate, [source], [bash(cmd + ' a' + suffix)],
                                                         set(), 'unmodified', workspace))
            runner.write_text(runner.read_text() + '# invalidated\n')
            self.assertIsNone(match())

    def test_registry_reuses_pytest_in_pylint_compound_without_unrelated_source(self):
        workspace = '/ws'
        relevant = 'tests/config/test_config.py'
        irrelevant = 'tests/lint/test_pylinter.py'
        sources = [dict(bash(f'python -m pytest -v -p no:cacheprovider {path}'),
                        branch_id='pool', action_id=path, status='succeeded', exit_code=0,
                        output_text=f'rootdir: {workspace}\n{path}::test_verbose PASSED\n1 passed in 0.01s\n')
                   for path in (irrelevant, relevant)]
        candidate = ap.CandidateFacts._from_raw({'tool_reuse_eligible': True, 'session_reusable_tools': sources})
        lint = (f'python -m pylint {relevant} --disable=all --enable=E,W,C,R --score=n '
                '2>&1 | grep -v missing-module-docstring')
        check = f'timeout 600 python -m pytest {relevant} -q -k verbose -p no:cacheprovider 2>&1 | tail -1'
        for command in (check, f'cd /ws && {lint}; echo "--- tests ---"; {check}; echo "--- diff ---"; git diff'):
            with self.subTest(command=command):
                matched = policy.match(ap.CandidateFacts._from_raw({'tool_calls': [bash(command)]}),
                                       ap.AuthoritySuffix._from_raw({}), candidate, [],
                                       ap.ActionFreshness._from_raw({}), workspace, [], [])
                reuse, = matched.reusable_tools
                self.assertEqual(reuse.sources, (ap.ToolReuseSource(relevant, 'pool'),))
                if command != check:
                    self.assertIn(lint, reuse.arguments['command'])
                    self.assertTrue(reuse.arguments['command'].endswith('echo "--- diff ---"; git diff'))

    def test_registry_matches_requests_with_python_warning_switch(self):
        workspace = '/ws'
        source = result(command='python -m pytest -v -p no:cacheprovider test_requests.py', action_id='source',
                        output='rootdir: /ws\ntest_requests.py::test_content_length_with_body PASSED\n1 passed in 0.01s\n')
        candidate = ap.CandidateFacts._from_raw({'tool_reuse_eligible': True})
        tail = '-m pytest test_requests.py -q -k "content_length or basic_building" 2>&1 | tail -5'
        for flags in ('-W ignore', '-Wignore', '-B -u -W ignore'):
            command = f'cd {workspace} && python {flags} {tail}'
            with self.subTest(flags=flags):
                match = policy._registry_match(candidate, [source], [bash(command)], set(), 'unmodified', workspace)
                self.assertIsNotNone(match)
                reuse, = match.reusable_tools
                self.assertEqual(reuse.sources[0].action_id, 'source')
                self.assertTrue(reuse.arguments['command'].endswith('2>&1 | tail -5'))
        for flags in ('-O', '-OO', '-S', '-I', '-E', '-s', '-c pass', '-W error', '--warnings ignore'):
            with self.subTest(flags=flags):
                self.assertIsNone(policy._registry_match(candidate, [source], [bash(f'python {flags} {tail}')],
                                                         set(), 'unmodified', workspace))

    def test_registry_matches_requests_line_continuations(self):
        workspace = '/ws'
        check = 'python -m pytest test_requests.py -q -p no:warnings'
        output = 'rootdir: /ws\ntest_requests.py::test_content_length_with_body PASSED\n1 passed in 0.01s\n'
        source = result(command='python -m pytest test_requests.py -v -p no:cacheprovider',
                        action_id='source', output=output)
        candidate = ap.CandidateFacts._from_raw({'tool_reuse_eligible': True})
        common = 'test_entry_points or test_invalid_url or test_basic_building or test_path_is_not_double_encoded or test_params_are_added_before_fragment'
        for terms, ending, newline in ((common + ' or test_request_ok_set or test_status_raising', 'tail -3', '\n'),
                                       ('content_length or ' + common, 'tail -3', '\r\n'),
                                       ('content_length or ' + common, 'tail -1; echo; git diff', '\n')):
            command = f'cd {workspace} && {check} \\{newline}  -k "{terms}" 2>&1 | {ending}'
            with self.subTest(command=command):
                match = policy._registry_match(candidate, [source], [bash(command)], set(), 'unmodified', workspace)
                self.assertIsNotNone(match)
                reuse, = match.reusable_tools
                self.assertEqual(reuse.sources[0].action_id, 'source')
                self.assertTrue(reuse.arguments['command'].endswith(ending))
                self.assertIs(match.details['partial_reuse'], False)

    def test_registry_replays_pytest_before_opaque_probe_only(self):
        check = 'python -m pytest xarray/tests/test_merge.py -q'
        probe = 'python -c "\nprint(\'probe; still verbatim\')\n"'
        source = result(command=check, action_id='source', output='. [100%]\n1 passed in 0.01s\n')
        candidate = ap.CandidateFacts._from_raw({'tool_reuse_eligible': True})
        pipe = f'{check} 2>&1 | tail -3'
        match = policy._registry_match(candidate, [source], [bash(f'{pipe}; {probe}')], set(), 'unmodified', '/ws')
        self.assertIsNotNone(match)
        reuse, = match.reusable_tools
        self.assertEqual(reuse.sources[0].action_id, 'source')
        self.assertTrue(reuse.arguments['command'].endswith('; ' + probe))
        self.assertIsNone(policy._registry_match(candidate, [source], [bash(f'{probe}; {pipe}')],
                                                 set(), 'unmodified', '/ws'))

    def test_registry_deduplicates_local_sibling_and_session_source_identities(self):
        fast = 'python -m pytest tests/test_cache.py -v'
        other = 'python -m pytest tests/test_other.py -v'
        local = result(command=fast, action_id='same', output=(
            'rootdir: /ws\ntests/test_cache.py::test_cache PASSED\n1 passed in 0.01s\n'))
        local_cached = dict(bash(fast), branch_id='candidate', action_id='same', status='succeeded',
                            exit_code=0, output_text=local.result['content'])
        sibling = dict(bash(other), branch_id='sibling', action_id='same', status='succeeded', exit_code=0,
                       output_text='rootdir: /ws\ntests/test_other.py::test_other PASSED\n1 passed in 0.01s\n')
        candidate = ap.CandidateFacts._from_raw({
            'branch': {'branch_id': 'candidate'}, 'tool_reuse_eligible': True,
            'sibling_reusable_tools': [sibling], 'session_reusable_tools': [local_cached, sibling],
        })
        target = 'python -m pytest tests/test_cache.py tests/test_other.py -q'
        matched = policy._registry_match(candidate, [local], [bash(target)], set(), 'unmodified', '/ws')
        self.assertIsNotNone(matched)
        reuse, = matched.reusable_tools
        self.assertEqual(len(reuse.sources), 2)
        self.assertEqual(reuse.sources, (ap.ToolReuseSource('same'), ap.ToolReuseSource('same', 'sibling')))
        # Apply the same identity normalization as Rust ToolReuse::valid_sources.
        identities = [(source.branch_id or candidate.branch.branch_id, source.action_id) for source in reuse.sources]
        self.assertTrue(all(branch.strip() and action.strip() for branch, action in identities))
        self.assertEqual(len(identities), len(set(identities)))

    def test_prediction_checks_nearby_test_without_building_repository_index(self):
        with TemporaryDirectory() as workspace, patch.object(policy.RepoProfile, 'load') as load, \
                patch.object(policy.RepoTestIndex, 'build') as build:
            folder = Path(workspace, 'foo', 'tests')
            folder.mkdir(parents=True)
            (folder / 'test_bar.py').touch()
            for source in ('foo/bar.py', str(folder / 'test_bar.py')):
                self.assertEqual(policy._prediction_candidates([], [source], workspace),
                                 (['foo/tests/test_bar.py'], ['foo/tests/test_bar.py']))
            load.assert_not_called()
            build.assert_not_called()

    def test_prediction_does_not_cache_missing_workspace(self):
        with TemporaryDirectory() as directory, patch.object(policy.RepoProfile, 'load', side_effect=OSError):
            workspace = str(Path(directory) / 'missing')
            policy._prediction_candidates([], ['module.py'], workspace)
            self.assertNotIn(workspace, policy._INDEX_CACHE)

    def test_prediction_reuses_index_and_updates_changed_files(self):
        with TemporaryDirectory() as workspace, patch.dict(policy._INDEX_CACHE), \
                patch.object(policy.RepoProfile, 'load', side_effect=OSError), \
                patch.object(policy.RepoTestIndex, 'build', wraps=policy.RepoTestIndex.build) as build:
            Path(workspace, 'module.py').touch()
            policy._prediction_candidates([], ['module.py'], workspace)
            Path(workspace, 'test_renamed.py').write_text('import module\n')
            self.assertEqual(policy._prediction_candidates([], ['test_renamed.py'], workspace),
                             (['test_renamed.py'], ['test_renamed.py']))
            build.assert_called_once_with(workspace)

    def test_session_cache_replays_only_the_verification_before_stash(self):
        command = 'python -m pytest tests/test_cache.py -v'
        source = dict(bash(command), branch_id='released', action_id='old', status='succeeded',
                      exit_code=0, output_text='rootdir: /ws\ntests/test_cache.py::test_cache PASSED\n'
                                              '1 passed, 160 warnings in 0.10s\n')
        candidate = ap.CandidateFacts._from_raw({'tool_reuse_eligible': True, 'session_reusable_tools': [source]})
        check = f'{command} -k cache 2>&1 | tail -1'
        suffix = f'git stash -q -- app.py && {check}; git stash pop -q; git diff --stat'
        for script, should_reuse in ((f'{check}; echo "before stash"; {suffix}', True),
                                     (suffix, False), (f'touch app.py; {check}; {suffix}', False),
                                     (f'echo "git stash"; {suffix}', False)):
            with self.subTest(script=script):
                matched = policy.match(ap.CandidateFacts._from_raw({'tool_calls': [bash(f'cd /ws && {script}')]}),
                                       ap.AuthoritySuffix._from_raw({}), candidate, [],
                                       ap.ActionFreshness._from_raw({}), '/ws', [], [])
                self.assertEqual(bool(matched.reusable_tools), should_reuse)
                if should_reuse:
                    reuse, = matched.reusable_tools
                    self.assertEqual(reuse.sources, (ap.ToolReuseSource('old', 'released'),))
                    self.assertTrue(reuse.arguments['command'].endswith(suffix))

    def test_session_cache_matches_and_disposes_without_candidate_results(self):
        for suffix in ('tail -3', 'grep -B2 -A12 passed'):
            with self.subTest(suffix=suffix):
                command = 'python -m pytest tests/test_cache.py -q'
                source = dict(bash(command), branch_id='released', action_id='old',
                              status='succeeded', exit_code=0, output_text='1 passed in 0.10s\n')
                raw = {'tool_reuse_eligible': True, 'session_reusable_tools': [source]}
                matched = policy.match(
                    ap.CandidateFacts._from_raw({'tool_calls': [bash(f'{command} 2>&1 | {suffix}')]}),
                    ap.AuthoritySuffix._from_raw({}), ap.CandidateFacts._from_raw(raw), [],
                    ap.ActionFreshness._from_raw({}), '/ws', [], [])
                disposition = policy.dispose([ap.DisposeCandidate._from_raw({
                    'branch_id': 'current', 'is_finished': True, 'candidate': raw,
                    'match': matched.to_dict(),
                })]).by_branch['current']
                reuse, = disposition.reuse_tool_result
                self.assertEqual(reuse.sources, (ap.ToolReuseSource('old', 'released'),))
                self.assertEqual(reuse.target_action_id, 'target')
                self.assertTrue(reuse.arguments['command'].endswith(suffix))

    def test_session_cache_matches_with_empty_candidate_actions_and_tail_filter(self):
        command = 'pytest tests/test_cache.py -k cache'
        source = dict(bash(command), branch_id='released', action_id='old',
                      status='succeeded', exit_code=0, output_text='1 passed in 0.10s\n')
        candidate = ap.CandidateFacts._from_raw({
            'tool_reuse_eligible': True,
            'session_reusable_tools': [source],
            'completed_tools': (),
        })
        matched = policy.match(
            ap.CandidateFacts._from_raw({'tool_calls': [bash(command + ' 2>&1 | tail -3')]}),
            ap.AuthoritySuffix._from_raw({}), candidate, [], ap.ActionFreshness._from_raw({}), '/ws', [], [],
        )
        self.assertTrue(matched.reusable_tools)
        self.assertFalse(matched.salvageable_results)

    def test_running_prediction_waits_for_pytest_with_keyword_and_pipe(self):
        command = 'python -m pytest -v -p no:cacheprovider xarray/tests/test_merge.py'
        authority = ('cd /ws && python -m pytest xarray/tests/test_merge.py '
                     '-q -k attrs 2>&1 | tail -3 && git diff --stat')
        active = [bash(command)]
        match = policy.match(ap.CandidateFacts._from_raw({'tool_calls': [bash(authority)]}),
                             ap.AuthoritySuffix._from_raw({}),
                             ap.CandidateFacts._from_raw({'tool_reuse_eligible': True, 'active_tools': active}),
                             [], ap.ActionFreshness._from_raw({}), '/ws', [], [])
        self.assertIs(match.details.get('verification_running'), True)
        self.assertEqual(match.details.get('target_action_id'), 'target')

    def test_quiet_sibling_subset_reuses_with_exitfirst_and_tail(self):
        paths = [f'xarray/tests/test_{name}.py' for name in ('dataset', 'variable', 'concat', 'combine', 'dataarray')]
        authority = ap.CandidateFacts._from_raw({'tool_calls': [bash(
            f'python -m pytest {" ".join(paths)} -q -x 2>&1 | tail -3')]})
        sibling = dict(bash(f'python -m pytest {" ".join(paths[2:4])} -q -p no:cacheprovider'),
                       branch_id='sibling', action_id='subset', status='succeeded',
                       exit_code=0, output_text='2 passed in 0.10s\n')
        candidate = ap.CandidateFacts._from_raw({'tool_reuse_eligible': True, 'sibling_reusable_tools': [sibling]})
        match = policy.match(authority, ap.AuthoritySuffix._from_raw({}), candidate, [],
                             ap.ActionFreshness._from_raw({}), '/ws', [], [])
        reuse, = match.reusable_tools
        self.assertEqual(reuse.sources, (ap.ToolReuseSource('subset', 'sibling'),))
        self.assertEqual(reuse.target_action_id, 'target')
        self.assertEqual(reuse.output_position, 'pipe')
        self.assertTrue(reuse.arguments['command'].endswith(' 2>&1 | tail -3'))
        self.assertIn('_pytest_replay(', reuse.arguments['command'].splitlines()[-1])

    def test_astropy_keyword_filter_pipe_reuses_predicted_pytest(self):
        source = result(
            command='python -m pytest -v astropy/nddata/mixins/tests/test_ndarithmetic.py',
            output=('============================= test session starts =============================\n'
                    'rootdir: /ws\n'
                    'collecting ...\n'
                    'astropy/nddata/mixins/tests/test_ndarithmetic.py::test_one_mask_missing PASSED\n'
                    '\n1 passed in 0.12s\n'),
        )
        command = ('python -m pytest astropy/nddata/mixins/tests/test_ndarithmetic.py '
                   '-q -k "one_mask_missing" 2>&1 | tail -3')
        authority = ap.CandidateFacts._from_raw({'tool_calls': [bash(command)], 'status': 'succeeded'})
        candidate = ap.CandidateFacts._from_raw({'tool_reuse_eligible': True})
        match = policy.match(authority, ap.AuthoritySuffix._from_raw({}), candidate, [source],
                             ap.ActionFreshness._from_raw({}), '/ws', [], [])
        self.assertTrue(match.reusable_tools)
        reuse = match.reusable_tools[0]
        self.assertEqual(reuse.target_action_id, 'target')
        self.assertEqual(reuse.output_position, 'pipe')
        self.assertIn('| tail -3', reuse.arguments['command'])

        writes = ap.ActionWrites._from_raw({'by_action': [
            {'action_id': 'edit-1', 'mounts': {'workspace': {'paths': ['src/app.py']}}},
        ]})
        history = [ap.ToolRecord._from_raw({'name': 'edit', 'action_id': 'edit-1'})]
        with patch('test_ahead.RepoProfile.load', side_effect=OSError('cache unavailable')):
            with patch('test_ahead.RepoTestIndex.build') as build:
                index = build.return_value
                index.test_files = frozenset({'tests/test_app.py'})
                index.affected_tests.return_value = [
                    type('Affected', (), {'path': 'tests/test_app.py', 'reason': 'direct_import'})()
                ]
                prediction = policy.predict(history, writes, '/ws', ap.PolicyState())
        zero = next(p for p in prediction.result.proposals if p.payload)
        self.assertEqual(zero.payload['kind'], 'predicted_tool_calls')
        self.assertEqual(zero.payload['tool_calls'][0]['arguments']['command'],
                         'python -m pytest -v -p no:cacheprovider tests/test_app.py')

    def test_prediction_dispatches_next_test_and_parent_package_guidance(self):
        history = [result(command='pytest tests/test_app.py -q')]
        state = ap.PolicyState({'test_ahead_epoch_edit_id': 'none', 'test_ahead_epoch_count': 1,
                                'test_ahead_epoch_targets': ['tests/test_app.py']})
        tests = ['tests/test_app.py', 'tests/test_neighbor.py']
        with patch('test_ahead._prediction_candidates', return_value=(tests, tests)):
            prediction = policy.predict(history, ap.ActionWrites(), '/ws', state)
        target, broader = prediction.result.proposals
        self.assertEqual(target.payload['tool_calls'][0]['arguments']['command'],
                         'python -m pytest -v -p no:cacheprovider tests/test_neighbor.py')
        self.assertIn('immediate parent test subpackage', broader.candidate_guidance)
        self.assertIn('pytest tests/test_app.py -q', broader.candidate_guidance)
        self.assertIn('Do not repeat the standalone checks already dispatched: tests/test_neighbor.py',
                      broader.candidate_guidance)

    def test_predict_dispatches_leaf_and_bounded_subpackage_without_index(self):
        with TemporaryDirectory() as workspace, patch.object(policy.RepoProfile, 'load') as load:
            leaf = 'pkg/sub/mixins/tests/test_a.py'
            for path in (leaf, 'pkg/sub/tests/test_b.py', 'pkg/sub/tests/test_c.py'):
                file = Path(workspace, path)
                file.parent.mkdir(parents=True, exist_ok=True)
                file.touch()
            writes = ap.ActionWrites._from_raw({'by_action': [
                {'action_id': 'edit', 'mounts': {'workspace': {'paths': ['pkg/sub/mixins/a.py']}}},
            ]})
            prediction = policy.predict([], writes, workspace, ap.PolicyState())
            commands = [p.payload['tool_calls'][0]['arguments']['command'] for p in prediction.result.proposals if p.payload]
            self.assertEqual(commands, [f'python -m pytest -v -p no:cacheprovider {leaf}',
                                        'python -m pytest -v -p no:cacheprovider pkg/sub'])
            self.assertEqual(prediction.patch['test_ahead_epoch_targets'], [leaf, 'pkg/sub'])
            load.assert_not_called()

    def test_predict_switches_to_local_python_test_script_without_reading_configs(self):
        for entry in ('tests/runtests.py', 'runtests.py'):
            with self.subTest(entry=entry), TemporaryDirectory() as workspace:
                root = Path(workspace)
                leaf = 'tests/responses/test_cookie.py'
                folder = root / 'tests/responses'
                folder.mkdir(parents=True)
                for file in (root / leaf, folder / 'test_other.py', root / entry):
                    file.touch()
                writes = ap.ActionWrites._from_raw({'by_action': [
                    {'action_id': 'edit', 'mounts': {'workspace': {'paths': [leaf]}}},
                ]})
                with patch.object(policy.RepoProfile, 'load') as load:
                    prediction = policy.predict([], writes, workspace, ap.PolicyState())
                self.assertEqual([p.payload['tool_calls'][0]['arguments']['command']
                                  for p in prediction.result.proposals if p.payload], [
                    f'python {entry} responses.test_cookie -v 2', f'python {entry} responses -v 2',
                ])
                load.assert_not_called()

    def test_predict_dispatches_disjoint_group_in_flat_test_directory(self):
        with TemporaryDirectory() as workspace:
            folder = Path(workspace, 'pkg/tests')
            folder.mkdir(parents=True)
            leaf = 'pkg/tests/test_merge.py'
            ranked = [leaf, 'pkg/tests/test_benchmark.py', *(f'pkg/tests/test_{i}.py' for i in range(45))]
            for path in ranked:
                Path(workspace, path).touch()
            with patch.object(policy, '_prediction_candidates', side_effect=[([leaf], [leaf]), (ranked, ranked)]) as find:
                prediction = policy.predict([], ap.ActionWrites(), workspace, ap.PolicyState())
            self.assertTrue(find.call_args.kwargs['full'])
            commands = [p.payload['tool_calls'][0]['arguments']['command'] for p in prediction.result.proposals if p.payload]
            group = ranked[2:6]
            self.assertEqual(commands, [f'python -m pytest -v -p no:cacheprovider {leaf}',
                                        'python -m pytest -v -p no:cacheprovider ' + ' '.join(group)])
            self.assertEqual(prediction.patch['test_ahead_epoch_targets'], [leaf, *group])

    def test_prediction_ranks_tests_from_authority_pytest_history_first(self):
        with TemporaryDirectory() as workspace, patch.dict(policy._INDEX_CACHE), \
                patch.object(policy.RepoProfile, 'load', side_effect=OSError):
            Path(workspace, 'module.py').touch()
            Path(workspace, 'test_a.py').write_text('import module\n')
            Path(workspace, 'test_b.py').write_text('import module\n')
            history = [result(command='cd . && python -m pytest test_b.py::test_example -q 2>&1 | tail -3')]
            ranked, _ = policy._prediction_candidates(history, ['module.py'], workspace, full=True)
            self.assertEqual(ranked[:2], ['test_b.py', 'test_a.py'])

    def test_prediction_deduplicates_epoch_target_and_stops_extra_inference(self):
        writes = ap.ActionWrites._from_raw({'by_action': [
            {'action_id': 'edit-1', 'mounts': {'workspace': {'paths': ['src/app.py']}}},
        ]})
        history = [ap.ToolRecord._from_raw({'name': 'edit', 'action_id': 'edit-1'})]
        state = ap.PolicyState({'test_ahead_epoch_edit_id': 'edit-1', 'test_ahead_epoch_count': 2,
                                'test_ahead_epoch_targets': ['tests/test_app.py']})
        with patch('test_ahead._prediction_candidates', return_value=(['tests/test_app.py'],
                                                                       ['tests/test_app.py'])):
            prediction = policy.predict(history, writes, '/ws', state)
        self.assertIsInstance(prediction.result, ap.Abstain)
