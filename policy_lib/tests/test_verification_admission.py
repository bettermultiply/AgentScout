from pathlib import Path
from tempfile import TemporaryDirectory
import unittest
from types import SimpleNamespace
from unittest.mock import patch

import ascout_policy as ap

from assets.policy.coding import specagent, verification
from assets.policy.verification import decisions
from ascout_policy import Admit, ForkTrigger, MatchVerdict, PolicyState, ToolRecord
from ascout_policy.info_match import is_readonly_action
from ascout_policy.verification import (
    admit_verification, is_verification_command, verification_category, verification_entry_outcome,
    verification_outcome, verification_ran_all_commands,
)


class VerificationAdmissionTest(unittest.TestCase):
    def test_pass_proposal_omits_verbose_output_and_guides_continuation(self):
        command = 'pytest tests/test_a.py'
        guidance = 'Continue directly to the next step.'
        with patch.object(verification, 'predict_outcomes_by_model', return_value={'pass'}):
            batch = verification.predict(SimpleNamespace(arguments={'command': command}), None, {
                'predictor_model': 'mock', 'on_pass': {'guidance': guidance},
            }, None)
        proposal, = batch.proposals
        self.assertEqual(proposal.payload, ap.ToolOutput(
            'Command exited with status 0 (all tests passed; verbose output omitted).'))
        self.assertEqual(proposal.provenance, ap.Provenance(
            source='fast_model', label='verification_pass', extra={'authority_command': command}))
        self.assertEqual(proposal.candidate_guidance, guidance)

    def test_pass_stops_overlapping_bash_reruns_but_allows_next_stage(self):
        results = ap.ResultFacts._from_raw({})
        with TemporaryDirectory() as workspace:
            tests = Path(workspace) / 'tests'
            tests.mkdir()
            for name in ('test_a.py', 'test_b.py'):
                (tests / name).touch()
            for source, command, expected in (
                ('pytest tests', 'python -m pytest tests/test_a.py', ap.Extent.STOP),
                ('pytest tests | tail -4', 'pytest tests/test_a.py > /tmp/test.log', ap.Extent.STOP),
                ('cargo test --lib 2>&1 | tail -5', 'cargo test --lib > /tmp/test.log', ap.Extent.STOP),
                ('git stash && pytest tests/test_a.py; git stash pop', 'pytest tests/test_a.py', ap.Extent.STOP),
                ('bin/test --no-colors tests', 'python bin/test tests/test_a.py --no-colors', ap.Extent.STOP),
                ('python bin/test tests/test_a.py --no-colors', 'bin/test --no-colors tests/test_b.py', ap.Extent.CONTINUE),
                ('pytest tests/test_a.py', 'pytest tests/test_b.py', ap.Extent.CONTINUE),
                ('pytest tests/test_a.py', 'git status', ap.Extent.CONTINUE),
            ):
                with self.subTest(source=source, command=command):
                    semantic = ap.SemanticFacts._from_raw({
                        'workspace': workspace,
                        'proposal_provenance': {'label': 'verification_pass', 'authority_command': source},
                        'next_action': {'name': 'bash', 'arguments': {'command': command}},
                    })
                    self.assertIs(verification.extent(ap.Progress(0, ap.Phase.TOOL_EXECUTION), results, semantic), expected)

    def test_diagnostic_stdout_is_not_speculated(self):
        for command in (
            'pytest -s tests/a.py', 'python -u -m pytest -qs tests/a.py',
            'pytest --capture=no tests/a.py', 'timeout 60 pytest tests/a.py --capture no | tail -5',
            'pytest /tmp/repro/dump_private.py', 'python -m pytest /tmp/repro/dump_private.py::test_dump',
            "cat > /tmp/repro/dump_private.py <<'EOF'\nprint('diagnostic')\nEOF\n"
            'python -m pytest -s /tmp/repro/dump_private.py',
            'pytest tests/a.py; cat report.txt', 'pytest tests/a.py && git diff --stat',
            'pytest tests/a.py > /tmp/pytest.log; cat /tmp/pytest.log',
            'pytest tests/a.py; echo "diagnostic result"',
            'pytest tests/a.py; cat report.txt; pytest tests/b.py',
            'touch ready; pytest tests/a.py; git diff',
        ):
            with self.subTest(command=command):
                self.assert_admission(command, False)
        self.assert_admission('pytest tests/a.py --capture=sys --basetemp /tmp/test-scratch | tail -5', True)
        prefix = 'git stash && '
        self.assert_admission(prefix + 'pytest tests/a.py && git stash pop', Admit.deferred(ForkTrigger(len(prefix))))

    def test_failed_check_after_cd_preambles_counts_as_run(self):
        check = 'python -m pytest tests/test_self.py -q'
        self.assertTrue(verification_ran_all_commands(f'cd /ws && {check}', False))
        self.assertTrue(verification_ran_all_commands(f'cd /ws && cd tests && {check}', False))
        self.assertFalse(verification_ran_all_commands(f'make && {check}', False))
        self.assertFalse(verification_ran_all_commands(f'cd /ws && ls tests && {check}', False))

    def test_verification_pipelines(self):
        root = '/home/ascout/workspace/AgentScout'
        cases = (
            (root, [('cargo check --bin ascout-control-plane 2>&1', 'tail -40')]),
            (root + '/webui', [('npm run build 2>&1', 'tail -15')]),
            (root + '/webui', [('npm run typecheck 2>&1', 'tail -30')]),
            (root, [('cargo check --bins 2>&1', 'tail -20'), ('cargo fmt --check 2>&1', 'tail -20')]),
        )
        for directory, pipelines in cases:
            command = ' && '.join([f'cd {directory}', *(' | '.join(stages) for stages in pipelines)])
            with self.subTest(command=command):
                self.assert_admission(command, True)
                self.assertTrue(is_verification_command(command))
                records = [dict(command=stages[0], pipeline_commands=list(stages), pipestatus=[0, 0])
                           for stages in pipelines]
                failed = [*records[:-1], dict(records[-1], pipestatus=[1, 0])]
                for observed, code in ((records, 0), (failed, 1), (records[:-1], None)):
                    outcome = dict(exit_code=0, subcommands=observed)
                    with self.subTest(code=code):
                        self.assertEqual(verification_outcome(command, outcome), code)
                        self.assertEqual(verification_outcome(command, outcome, compound=True), code)
                        self.assert_match(command, outcome, compatible=code == 0)

    def test_readonly_preamble_admits_compound_verification_immediately(self):
        for check in (
            'python -m pytest tests -q 2>&1 | tail -4; echo "exit=${PIPESTATUS[0]}"',
            'python -m pytest tests -q > /tmp/nddata.log 2>&1; echo "exit code: $?"; grep failed /tmp/nddata.log',
        ):
            for prefix in ('cd /ws && ', 'cd /ws && cd tests && ', 'ls tests; ', 'cd /ws; ',
                           'cd /ws && ls tests && '):
                with self.subTest(prefix=prefix, check=check):
                    self.assert_admission(prefix + check, True)
            for prefix in ('echo x > a && ', 'mkdir -p tests && ', 'printf x >/dev/null; ',
                           '(cd /ws) && ', 'git stash && ', 'ls tests 2>/dev/null; '):
                with self.subTest(prefix=prefix, check=check):
                    self.assert_admission(prefix + check, Admit.deferred(ForkTrigger(len(prefix))))

    def test_sphinx_preamble_with_grep_pipeline(self):
        path = 'sphinx/ext/autodoc/__init__.py'
        grep = f'grep -nE " +$" {path}'
        runner = 'python -m pytest tests/test_ext_autodoc.py -q'
        command = (f'cd /ws && sed -n 725,745p {path} && echo "---" && {grep} | head -5; '
                   f'echo "=== test ==="; echo "running" && {runner}')
        self.assertTrue(is_readonly_action('bash', {'command': grep}))
        self.assertIs(admit_verification(command), True)
        self.assert_admission(command, True)
        self.assertEqual(verification_outcome(command, {'exit_code': 0, 'subcommands': [
            {'command': grep, 'pipeline_commands': [grep, 'head -5'], 'pipestatus': [1, 0]},
            {'command': runner, 'pipestatus': [0]},
        ]}, compound=True), 0)

    def test_pylint_preamble_with_ls_pipeline(self):
        self.assert_admission("cd /ws && ls tests/*.py | tr '\\n' ' '; echo; "
                              'python -m pytest tests/test_self.py -q', True)

    def test_double_quoted_expansions_are_not_readonly_preambles(self):
        for expansion in ('$VAR', '${VAR}', '$(id)', '$?', '`id`'):
            for preamble in (f'echo "{expansion}"', f'ls tests | tr "{expansion}" x'):
                with self.subTest(preamble=preamble):
                    self.assertFalse(is_readonly_action('bash', {'command': preamble}))
                    prefix = preamble + '; '
                    expected = (False if expansion in ('$(id)', '`id`')
                                else Admit.deferred(ForkTrigger(len(prefix))))
                    self.assert_admission(prefix + 'pytest', expected)

    def test_trailing_search_miss_does_not_hide_observed_pytest_pass(self):
        runner = 'python -m pytest tests -q'
        log_runner = runner + ' > /tmp/nddata.log 2>&1'
        display = 'echo "exit code: $?"'
        for stages, codes, expected in (
            ([(log_runner,), (display,), ('grep -aciE "failed" /tmp/nddata.log',)], [(0,), (0,), (1,)], 0),
            ([(runner,), ("sed -n '1,40p' CHANGES.rst", 'grep foo')], [(0,), (0, 1)], 0),
            ([(runner,), ('rg foo CHANGES.rst',)], [(0,), (1,)], 0),
            ([(runner,), ('python -c "assert False"',)], [(0,), (1,)], None),
            ([(runner,), ('git diff --exit-code',)], [(0,), (1,)], None),
            ([(runner,), ('grep foo CHANGES.rst',)], [(0,), (2,)], None),
            ([(runner,), ('git diff --exit-code',), ('grep foo CHANGES.rst',)], [(0,), (1,), (1,)], None),
            ([(runner,), ('grep foo CHANGES.rst',)], [(0,), (0,)], None),
        ):
            command = (' && ' if len(stages[-1]) > 1 else '; ').join(' | '.join(stage) for stage in stages)
            records = [dict(command=stage[0], pipeline_commands=list(stage), pipestatus=list(status),
                            exit_code=status[-1]) for stage, status in zip(stages, codes)]
            outcome = dict(exit_code=2 if codes[-1][-1] == 2 else 1, subcommands=records)
            with self.subTest(command=command, codes=codes):
                self.assert_match(command, outcome, compatible=expected == 0)
                self.assertEqual(verification_outcome(command, outcome, compound=True), expected)

    def test_python_interpreter_flags_admit_verification(self):
        for flags in ('-W ignore', '-Wignore', '-u -B -W default', '-Bu -W ignore::DeprecationWarning'):
            with self.subTest(flags=flags):
                command = f'python {flags} -m pytest test_requests.py -q 2>&1 | tail -3'
                self.assertIs(admit_verification(command), True)
                self.assertTrue(is_verification_command(command))
                self.assert_admission(command, True)
                self.assertIs(admit_verification(f'python {flags} tests/runtests.py'), True)
        for flags in ('-W', '-W -u', '-X dev'):
            with self.subTest(flags=flags):
                self.assertFalse(is_verification_command(f'python {flags} -m pytest test_requests.py'))
        self.assertFalse(is_verification_command('python -W'))

    def test_readonly_python_linters_and_formatter_modes(self):
        checks = (
            'pylint pkg', 'flake8 pkg', 'ruff check foo.py', 'black --check foo.py',
            'black --diff foo.py', 'isort --check-only foo.py', 'isort --check foo.py',
            'isort --diff foo.py', 'isort -c foo.py',
        )
        non_checks = (
            'pylint --generate-rcfile', 'black foo.py', 'black -- foo.py --check',
            'isort foo.py', 'isort -- foo.py -c', 'ruff format foo.py',
            'ruff check --fix foo.py', 'ruff check --fix-only foo.py',
        )
        for expected, commands in ((True, checks), (False, non_checks)):
            for args in commands:
                for prefix in ('', 'python -m '):
                    command = prefix + args
                    with self.subTest(command=command):
                        self.assertIs(admit_verification(command), expected)
                        self.assertIs(is_verification_command(command), expected)
                        self.assert_admission(command, expected)

    def test_trailing_uninstalled_mypy_does_not_hide_passing_checks(self):
        stages = [
            ('python -m pytest tests/test_self.py tests/config -q 2>&1', 'tail -2'),
            ('python -m pylint pylint 2>&1', 'tail -3'),
            ('python -W ignore -m mypy pylint 2>&1', 'tail -3'),
        ]
        command = 'cd /ws && ' + '; '.join(' | '.join(stage) for stage in stages)
        records = [dict(command=stage[0], pipeline_commands=list(stage), pipestatus=[code, 0], exit_code=0)
                   for stage, code in zip(stages, (0, 0, 1))]
        for output, code in (('python: No module named mypy', 0), ('pylint/foo.py:1: error: bad type', 1),
                             ('python: No module named mypy_extensions', 1),
                             ('pylint/foo.py:1: error: No module named mypy', 1)):
            with self.subTest(output=output):
                outcome = dict(exit_code=0, subcommands=records, content=output)
                self.assertEqual(verification_outcome(command, outcome, compound=True), code)
                self.assert_match(command, outcome, compatible=code == 0)
        for standalone, outcome in (
            ('python -m mypy pylint', dict(exit_code=1, content='No module named mypy')),
            (' | '.join(stages[-1]), dict(exit_code=0, subcommands=records[-1:], content='No module named mypy')),
        ):
            with self.subTest(standalone=standalone):
                self.assertEqual(verification_outcome(standalone, outcome, compound=True), 1)
                self.assert_match(standalone, outcome, compatible=False)

        reordered = 'cd /ws && ' + '; '.join(' | '.join(stage) for stage in stages[::-1])
        outcome = dict(exit_code=0, subcommands=records[::-1], content='No module named mypy')
        self.assertEqual(verification_outcome(reordered, outcome, compound=True), 1)
        self.assert_match(reordered, outcome, compatible=False)

    def test_trailing_uninstalled_flakeqa_does_not_hide_django_pass(self):
        runner = 'python tests/runtests.py queries 2>&1'
        echo = 'echo "--- flake ---"'
        for module, exit_code, output, expected in (
            ('flakeqa', 1, 'python: No module named flakeqa', 0),
            ('flakeqa.cli', 1, 'python: No module named \x1b[31m"flakeqa"\x1b[0m', 0),
            ('flakeqa.cli', 1, "python: Error while finding module specification for 'flakeqa.cli' "
                               "(ModuleNotFoundError: No module named 'flakeqa')", 0),
            ('flakeqa', 1, 'flakeqa reported a lint error', None),
            ('flakeqa', 2, 'python: No module named flakeqa', None),
            ('unittest', 1, 'python: No module named unittest', 1),
        ):
            diagnostic = f'python -m {module} django'
            command = f'cd /ws && {runner} | tail -3; {echo}; {diagnostic}'
            outcome = dict(exit_code=exit_code, output_text=output, subcommands=[
                dict(command=runner, pipeline_commands=[runner, 'tail -3'], pipestatus=[0, 0]),
                dict(command=echo, pipestatus=[0]),
                dict(command=diagnostic, pipestatus=[exit_code], exit_code=exit_code),
            ])
            with self.subTest(module=module, output=output, exit_code=exit_code):
                self.assertEqual(verification_outcome(command, outcome, compound=True), expected)
                self.assert_match(command, outcome, compatible=expected == 0)

    def test_mutating_prefix_still_defers(self):
        for prefix in ('echo x > a && ', 'mkdir -p .scratch && '):
            with self.subTest(prefix=prefix):
                self.assert_admission(prefix + 'pytest', Admit.deferred(ForkTrigger(len(prefix))))
                self.assert_admission(prefix + 'pytest 2>&1 | tail -30', Admit.deferred(ForkTrigger(len(prefix))))
                self.assert_admission(prefix + 'pytest 2>&1 |\n tail -30', False)

    def test_deferred_offsets_in_original_source(self):
        for prefix, target in (
            ('mkdir -p .test-tmp/tmp\n', 'TMPDIR="$PWD/.test-tmp/tmp" python -m pytest -q'),
            ('printf "中文" >/dev/null; ', 'pytest -q'),
            ('echo x > a && ', "python -m pytest -W 'ignore:Deprecated call to `pkg_resources:DeprecationWarning'"),
            ("python - <<'PY'\nprint('inspection')\nPY\n", 'pytest -q'),
        ):
            with self.subTest(prefix=prefix):
                self.assert_admission(prefix + target, Admit.deferred(ForkTrigger(len(prefix.encode('utf-8')))))
        for command in ('cache_dir=$(mktemp -d) && pytest -q',
                        'cache_dir="$(mktemp -d)" && pytest -q'):
            self.assert_admission(command, False)

    def test_subshell_prefix_is_opaque_to_verification(self):
        from ascout_policy.shell_split import split_pipeline_stages, top_level_statements

        for prefix in ('(cd webui && npm run build) && ', '(echo "中文)"; (true | true)) && ',
                       '(true;# ) && pytest\n true) && '):
            command = prefix + 'cargo test'
            self.assertEqual(top_level_statements(command), [(None, prefix[:-4]), ('&&', 'cargo test')])
            self.assert_admission(command, Admit.deferred(ForkTrigger(len(prefix.encode('utf-8')))))
        self.assertEqual(split_pipeline_stages('(true | pytest) | tail -1'), ['(true | pytest)', 'tail -1'])
        self.assert_admission('(true | pytest)', False)
        for command in ('(cd /tmp && pytest', 'true) && pytest', '$(true) && pytest',
                        '(echo "$(true)") && pytest', '(echo $(true)) && pytest'):
            self.assertIsNone(top_level_statements(command))
            self.assert_admission(command, False)

    def test_static_checks_with_banner_and_tee(self):
        for runner in ('pylint foo.py', 'flake8 foo.py', 'mypy foo.py', 'python -m py_compile foo.py'):
            for pipeline in ((runner,), (runner, 'tee /tmp/check.log')):
                command = 'echo "=== static check ==="; ' + ' | '.join(pipeline)
                with self.subTest(command=command):
                    self.assertTrue(is_verification_command(command))
                    self.assertEqual(verification_category(command), 'static')
                    self.assert_admission(command, True)
                    for code in (0, 1):
                        self.assert_wrapper_outcome(command, 0 if len(pipeline) > 1 else code, code, [
                            dict(command=runner, pipeline_commands=list(pipeline),
                                 pipestatus=[code] + [0] * (len(pipeline) - 1)),
                        ])

    def test_temporary_log_wrappers_keep_verification_status(self):
        for path in ('/tmp/check.log', '/var/tmp/check'):
            stage = f'pytest tests/a.py > {path} 2>&1'
            tail = f'tail -n 20 {path}'
            for suffix in (f'; {tail}', f'\n{tail}', f'; echo "exit code: $?"; {tail}',
                           f'; rc=$?; {tail}; exit "$rc"'):
                command = stage + suffix
                with self.subTest(command=command):
                    self.assertTrue(is_verification_command(command))
                    self.assert_admission(command, True)
                    for code in (0, 1):
                        overall = code if 'exit "$rc"' in suffix else 0
                        self.assert_wrapper_outcome(command, overall, code, [dict(command=stage, pipestatus=[code])])

    def test_groups_keep_the_verification_exit_status(self):
        for command in ('(cd subdir && pytest tests/a.py)', '{ pylint foo.py; }',
                        '{\n  pylint foo.py\n}', '{ (pytest tests/a.py); }'):
            with self.subTest(command=command):
                self.assertTrue(is_verification_command(command))
                self.assert_admission(command, True)
                for code in (0, 1):
                    self.assert_wrapper_outcome(command, code, code)
        for command in ('((pytest))', '{ pytest; } > report.log', '(pytest) > report.log',
                        '{ pytest \\; }'):
            self.assertFalse(is_verification_command(command), command)
            self.assert_admission(command, False)
        masked = '(pytest tests/a.py | tail -20)'
        self.assert_admission(masked, False)
        self.assertIsNone(verification_outcome(masked, {'exit_code': 0}, compound=True))

    def test_workspace_log_wrapper_is_not_admitted(self):
        for path in ('report.log', './report.log', '/workspace/report.log', '/tmp/../workspace/report.log',
                     '"$TMPDIR/report.log"'):
            for command in (f'pylint foo.py > {path} 2>&1; tail {path}', f'pylint foo.py | tee {path}'):
                with self.subTest(command=command):
                    self.assertFalse(is_verification_command(command))
                    self.assertIsNone(verification_category(command))
                    self.assert_admission(command, False)
        self.assert_admission('pylint foo.py > /tmp/check.log; tail /tmp/check.log > report.log', False)
        for command in ('pylint foo.py > /tmp/workspace/check.log; tail /tmp/workspace/check.log',
                        'pylint foo.py | tee /tmp/workspace/check.log'):
            op = SimpleNamespace(arguments={'command': command})
            self.assertFalse(verification.admit(op, workspace='/tmp/workspace'))

        with TemporaryDirectory(dir='/tmp') as directory:
            workspace = Path(directory) / 'workspace'
            workspace.mkdir()
            link = Path(directory) / 'report.log'
            link.symlink_to(workspace / 'report.log')
            for command in (f'pytest > {link}; tail {link}', f'pytest | tee {link}'):
                op = SimpleNamespace(arguments={'command': command})
                self.assertFalse(verification.admit(op, workspace=str(workspace)))

    def assert_wrapper_outcome(self, command, overall, code, records=None):
        outcome = {'exit_code': overall}
        if records is not None:
            outcome['subcommands'] = records
        entry = ToolRecord._from_raw({'name': 'bash', 'arguments': {'command': command},
                                      'status': 'failed' if overall else 'succeeded', 'result': outcome})
        self.assertEqual(verification_outcome(command, outcome), code)
        self.assertEqual(verification_outcome(command, outcome, compound=True), code)
        self.assertEqual(verification_entry_outcome(entry, compound=True), code)
        self.assert_match(command, outcome, compatible=code == 0)

    def test_cargo_fmt_without_check_is_not_verification(self):
        self.assert_admission('cargo fmt', False)
        self.assert_admission('cd /repo && cargo fmt 2>&1 | tail -20', False)

    def assert_admission(self, command, expected):
        op = SimpleNamespace(arguments={'command': command})
        for admit in (verification.admit, decisions.admit, specagent.verify_command):
            with self.subTest(policy=admit.__module__):
                self.assertEqual(admit(op), expected)

    def assert_match(self, command, outcome, *, compatible):
        label = 'verification_pass'
        args = dict(
            proposal=SimpleNamespace(label=label, provenance={'label': label}),
            candidate=None,
            authority=SimpleNamespace(arguments={'command': command}),
            authority_outcome=outcome,
            candidate_results=(),
            history=(),
            authority_observations=(),
            action_freshness=None,
            workspace='/home/ascout/workspace/AgentScout',
            policy_config={},
        )
        expected = MatchVerdict.COMPATIBLE if compatible else MatchVerdict.INCOMPATIBLE
        for match in (verification.match, decisions.match, specagent.specagent_match):
            with self.subTest(policy=match.__module__):
                context = ({'evidence': None} if match is specagent.specagent_match else
                           {'policy_state': PolicyState()} if match is verification.match else {})
                result = match(**args, **context)
                self.assertIs(result.verdict, expected)
