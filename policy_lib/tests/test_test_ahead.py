import importlib.util
from pathlib import Path
import unittest

import ascout_policy as ap
from ascout_policy.verification import (
    covers_verification, covers_verification_statement, is_verification_command,
    match_verification_calls, verification_output_covers, verification_pipe_filter,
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
                self.assertEqual(self.disposition([bash(COMMAND + '; git diff --check'), call]), expected)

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
                disp = self.disposition([bash(command)], action=action, eligible=True)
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
        self.assertNotIn('Fresh speculative verification', disp.results[0].notification)

    def test_readonly_pipe_reuses_complete_success_or_failure_output(self):
        command = 'pytest tests/test_self.py tests/config -q -p no:warnings'
        for code, pipeline in ((0, 'tail -3'), (1, "grep -E '^FAILED' | sed 's/ - .*//'"),
                               (1, 'tail -3')):
            with self.subTest(code=code, pipeline=pipeline):
                disp = self.disposition([bash(f'{command} 2>&1 | {pipeline}')], eligible=True,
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
            (' 2>&1 | head || true', 'output'), (' 2>&1 | tail -3; pwd', 'output'),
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
        for call in (pipe_call, bash('ls tests && ' + command)):
            with self.subTest(call=call):
                self.assertEqual(self.disposition([call], action=None, finished=False, eligible=True,
                                                  active_tools=running, candidate_calls=running), ap.Wait())

        for call in (bash(command + ' && ls tests'),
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
