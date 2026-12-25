import unittest
from types import SimpleNamespace

from assets.policy.coding import specagent, verification
from assets.policy.verification import decisions
from ascout_policy import Admit, ForkTrigger, MatchVerdict, PolicyState
from ascout_policy.verification import is_verification_command, verification_outcome


class VerificationAdmissionTest(unittest.TestCase):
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
                        'cache_dir="$(mktemp -d)" && pytest -q', '(cd repo && pytest -q)'):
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
