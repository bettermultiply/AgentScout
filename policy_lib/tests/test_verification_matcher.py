import runpy
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).parents[1]))

from ascout_policy import verification_matcher
from ascout_policy.verification_matcher import CachedRun, DEFAULT_REGISTRY


WORKSPACE = "/tmp/project"
COMMAND = "pytest tests/test_sample.py"
OUTPUT = "============================== 1 passed in 0.01s ===============================\n"


class CompoundReplayTests(unittest.TestCase):
    def test_replay_loads_embedded_source_from_virtual_policy_loader(self):
        runner = Path(__file__).parents[2] / 'src/control_plane/policy/runner.py'
        sources = runpy.run_path(str(runner))['Sources']
        relative = 'ascout_policy/verification_matcher.py'
        source = Path(verification_matcher.__file__).read_text(encoding='utf-8')
        loader = sources({relative: source})
        path = loader.get_filename(verification_matcher.__name__)
        self.assertEqual(path, '/policy/' + relative)
        verification_matcher._script_source.cache_clear()
        self.addCleanup(verification_matcher._script_source.cache_clear)
        with tempfile.TemporaryDirectory() as workspace, patch.multiple(
                verification_matcher, __file__=path, __loader__=loader):
            plan = DEFAULT_REGISTRY.match(CachedRun(COMMAND, OUTPUT, 0), COMMAND + ' | tail -1', workspace)
            self.assertIsNotNone(plan)
            self.assertEqual(verification_matcher._script_source(), source)
            replay = subprocess.run(['bash', '-o', 'pipefail', '-c', plan.command], input=OUTPUT,
                                    capture_output=True, text=True, cwd=workspace)
            self.assertEqual((replay.returncode, replay.stdout, replay.stderr), (0, OUTPUT, ''))

    def test_replays_each_matched_segment_with_the_original_pipeline_status(self):
        with tempfile.TemporaryDirectory() as directory:
            runner = Path(directory, 'pytest')
            runner.write_text('#!/bin/sh\nprintf "uncached\\n"\n')
            runner.chmod(0o755)
            check = f'{runner} tests/test_sample.py -q'
            missing = f'{runner} tests/test_other.py -q'
            source = CachedRun(check, '1 failed in 0.01s\n', 1)
            command = f'{check} 2>&1 | tail -1 && echo "quoted ; && text"; {missing}; {check} 2>&1 | tail -1'
            plan = DEFAULT_REGISTRY.match(source, command, directory)
            self.assertIsNotNone(plan)
            self.assertEqual(plan.category, 'compound')
            self.assertIn(missing, plan.command)
            for options, status, expected in [
                ([], 0, '1 failed in 0.01s\nquoted ; && text\nuncached\n1 failed in 0.01s\n'),
                (['-o', 'pipefail'], 1, '1 failed in 0.01s\nuncached\n1 failed in 0.01s\n'),
            ]:
                run = subprocess.run(['bash', *options, '-c', plan.command], input=source.output_text,
                                     text=True, capture_output=True, cwd=directory)
                self.assertEqual((run.returncode, run.stdout, run.stderr), (status, expected, ''))

    def test_compound_newlines_quotes_and_tmp_logs(self):
        source = CachedRun('python -m pytest tests/test_sample.py', OUTPUT, 0)
        commands = (
            'cd /tmp/project\npython -m pytest tests/test_sample.py -q 2>&1 | tail -2',
            'python -c "print(\'a\\n b\')" && python -m pytest tests/test_sample.py -q 2>&1 | tail -2',
            'python -m pytest tests/test_sample.py -q 2>&1 > /tmp/pt.log; echo "exit=$?" > /tmp/pt.status; cat /tmp/pt.status; tail -3 /tmp/pt.log',
            'python -m pytest tests/test_sample.py -q 2>&1 | tail -1 > /tmp/broad.txt; cat /tmp/broad.txt',
        )
        for command in commands:
            with self.subTest(command=command):
                self.assertIsNotNone(DEFAULT_REGISTRY.match(source, command, '/tmp/project'))

    def test_compound_workspace_redirect_remains_rejected(self):
        source = CachedRun(COMMAND, OUTPUT, 0)
        for command in ('pytest tests/test_sample.py > report.txt',
                        'pytest tests/test_sample.py > /tmp/project/report.txt'):
            with self.subTest(command=command):
                self.assertIsNone(DEFAULT_REGISTRY.match(source, command, WORKSPACE))

        source = CachedRun(COMMAND, OUTPUT, 0)
        check = f'{COMMAND} 2>&1 | tail -1'
        for suffix in ('git stash && git stash pop', 'git checkout main', 'cd other && git diff',
                       'touch report', 'git diff >> report'):
            with self.subTest(suffix=suffix):
                self.assertIsNone(DEFAULT_REGISTRY.match(source, f'{check}; {suffix}', WORKSPACE))


def test_non_verbose_exact_run_is_reusable():
    plan = DEFAULT_REGISTRY.match(CachedRun(COMMAND, OUTPUT, 0), COMMAND, WORKSPACE)
    assert plan is not None
    assert plan.category == "exact"


def test_extra_unrelated_source_does_not_reduce_exact_match():
    source = CachedRun(COMMAND, OUTPUT, 0)
    single = DEFAULT_REGISTRY.match(source, COMMAND, WORKSPACE)
    combined = DEFAULT_REGISTRY.match((CachedRun("unrelated-check", "bad", 2), source), COMMAND, WORKSPACE)
    assert single is not None
    assert combined is not None
    assert combined.category == single.category == "exact"


def test_truncated_source_is_filtered_before_matching():
    source = CachedRun(COMMAND, OUTPUT, 0)
    plan = DEFAULT_REGISTRY.match((CachedRun(COMMAND, OUTPUT, 0, truncated=True), source), COMMAND, WORKSPACE)
    assert plan is not None
    assert plan.category == "exact"


def test_multi_source_keeps_latest_when_output_timing_differs():
    first = CachedRun(COMMAND, OUTPUT.replace("0.01s", "0.02s"), 0)
    second = CachedRun(COMMAND, OUTPUT, 0)
    assert DEFAULT_REGISTRY.match((first, second), COMMAND, WORKSPACE) is not None


def test_harmless_pytest_options_are_ignored_for_matching():
    source = CachedRun(
        "pytest tests/test_sample.py -q -p no:warnings --capture=sys --tb=short -W ignore -ra",
        OUTPUT,
        0,
    )
    authority = "pytest tests/test_sample.py -q -p no:cacheprovider -s --capture=fd --tb=long --disable-warnings"
    assert DEFAULT_REGISTRY.match(source, authority, WORKSPACE) is not None


def test_multi_source_combines_disjoint_test_files():
    def output(name):
        return (
            "rootdir: /tmp/project\n"
            f"tests/{name}.py::test_{name} PASSED\n"
            "============================== 1 passed in 0.01s ===============================\n"
        )

    source_a = CachedRun("pytest tests/a.py -v", output("a"), 0)
    source_b = CachedRun("pytest tests/b.py -v", output("b"), 0)
    plan = DEFAULT_REGISTRY.match(
        (source_a, source_b), "pytest tests/a.py tests/b.py -v", WORKSPACE
    )
    assert plan is not None
    assert len(plan.units) == 2


def test_unknown_pytest_option_remains_rejected():
    source = CachedRun("pytest tests/test_sample.py --do-not-reuse", OUTPUT, 0)
    assert DEFAULT_REGISTRY.match(source, COMMAND, WORKSPACE) is None


class VerificationMatcherTest(unittest.TestCase):
    def test_multi_source_combines_disjoint_test_files(self):
        def output(name):
            return (
                "rootdir: /tmp/project\n"
                f"tests/{name}.py::test_{name} PASSED\n"
                "============================== 1 passed in 0.01s ===============================\n"
            )

        source_a = CachedRun("pytest tests/a.py -v", output("a"), 0)
        source_b = CachedRun("pytest tests/b.py -v", output("b"), 0)
        plan = DEFAULT_REGISTRY.match(
            (source_a, source_b), "pytest tests/a.py tests/b.py -v", WORKSPACE
        )
        self.assertIsNotNone(plan)
        self.assertEqual(len(plan.units), 2)