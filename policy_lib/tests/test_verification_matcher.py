import json
import runpy
import shlex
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
    def test_pylint_matches_safe_python_flags_and_rejects_semantic_flags(self):
        with tempfile.TemporaryDirectory() as workspace:
            Path(workspace, 'sample.py').touch()
            source = CachedRun('python -m pylint --reports=n --score=n sample.py', '', 0)
            for flags in ('-B -u -W ignore', '-Wignore'):
                command = f'python {flags} -m pylint --reports=n --score=n sample.py'
                plan = DEFAULT_REGISTRY.match(source, command, workspace)
                self.assertIsNotNone(plan)
                self.assertEqual(plan.category, 'overlap')
            for flags in ('-O', '-S', '-Werror', '--warnings ignore'):
                command = f'python {flags} -m pylint --reports=n --score=n sample.py'
                self.assertIsNone(DEFAULT_REGISTRY.match(source, command, workspace))

    def test_continuation_normalization_preserves_quoted_literal_and_escaped_backslash(self):
        join = verification_matcher._join_continuations
        self.assertEqual(join('pyte\\\nst "test_\\\r\nsample.py"'), 'pytest "test_sample.py"')
        for command in ("printf '%s' 'a\\\nb'", 'printf x \\\\\npytest', '# comment \\\npytest'):
            self.assertEqual(join(command), command)

    def test_awk_stream_filter_before_astropy_suite(self):
        source = CachedRun('python -m pytest astropy/nddata -q -p no:cacheprovider', OUTPUT, 0)
        observation = "git diff -U0 | grep '^+' | grep -v '^+++' | awk '{ print length($0)-1 }' | sort -n | tail -1"
        with tempfile.TemporaryDirectory() as directory:
            tail = f'&& echo "=== final test run ===" && {source.command} 2>&1 | grep -E "passed|failed|error" | tail -1'
            target = f'cd {directory} && {observation} {tail}'
            plan = DEFAULT_REGISTRY.match(source, target, directory)
            self.assertIsNotNone(plan)
            self.assertEqual(plan.used_indices, (0,))
            self.assertFalse(plan.partial_reuse)
            self.assertIn(observation, plan.command)
            for awk in ("awk '{ system(\"true\") }'", "awk '{ print $0 > \"output\" }'", 'awk -f filters.awk',
                        "awk '@include \"custom\"'", "awk '{ getline }'", "awk '{ print | \"true\" }'"):
                with self.subTest(awk=awk):
                    unsafe = target.replace("awk '{ print length($0)-1 }'", awk)
                    self.assertIsNone(DEFAULT_REGISTRY.match(source, unsafe, directory))

    def test_pytest_replay_keeps_stream_only_sed_failure_filter(self):
        with tempfile.TemporaryDirectory() as directory:
            source = CachedRun(f'{COMMAND} -q', 'FAILED tests/test_sample.py::test_x - mismatch\n1 failed in 0.01s\n', 1)
            log = f'/tmp/ascout-filter-{Path(directory).name}.txt'
            self.addCleanup(Path(log).unlink, missing_ok=True)
            commands = (f'{source.command} 2>&1 | grep -E "^FAILED" | sed \'s/ - .*//\'',
                        f'{source.command} > {log} 2>&1; grep -E "^FAILED" {log} | sed \'s/ - .*//\'')
            for command in commands:
                with self.subTest(command=command):
                    plan = DEFAULT_REGISTRY.match(source, command, directory)
                    self.assertIsNotNone(plan)
                    self.assertNotEqual(plan.category, 'legacy exact')
                    replay = subprocess.run(['bash', '-c', plan.command], cwd=directory, input=source.output_text,
                                            capture_output=True, text=True, timeout=10)
                    self.assertEqual((replay.returncode, replay.stdout, replay.stderr),
                                     (0, 'FAILED tests/test_sample.py::test_x\n', ''))
                    for unsafe in ("sed -i 's/x/y/'", 'sed -f script.sed', "sed 's/x/y/w /tmp/out'", "sed 's/x/y/e'"):
                        unsafe_command = command.replace("sed 's/ - .*//'", unsafe)
                        if ';' in command:
                            plan = DEFAULT_REGISTRY.match(source, unsafe_command, directory)
                            # The later command is not replayed or classified as a stream filter.
                            self.assertTrue(plan.command.endswith(unsafe_command[unsafe_command.index(';'):]))
                        else:
                            self.assertIsNone(DEFAULT_REGISTRY.match(source, unsafe_command, directory))

    def test_compound_projects_each_segments_compact_sources(self):
        with tempfile.TemporaryDirectory() as directory:
            first = CachedRun('pytest tests/test_a.py -q', '1 passed in 0.01s\n', 0)
            second = CachedRun('pytest tests/test_b.py -q', '2 passed in 0.02s\n', 0)
            unrelated = CachedRun('pytest tests/test_c.py -q', '3 passed in 0.03s\n', 0)
            plan = DEFAULT_REGISTRY.match((unrelated, first, second),
                                          f'{second.command}; echo ---; {first.command}', directory)
            self.assertEqual(plan.used_indices, (1, 2))
            stdin = json.dumps({'sources': [{'text': run.output_text, 'exit_code': 0, 'is_error': False}
                                            for run in (first, second)]})
            replay = subprocess.run(['bash', '-c', plan.command], cwd=directory, input=stdin,
                                    capture_output=True, text=True, timeout=10)
            self.assertEqual((replay.returncode, replay.stdout, replay.stderr),
                             (0, second.output_text + '---\n' + first.output_text, ''))

    def test_timeout_wrapped_pytest_reuses_subset_and_preserves_remainder_deadline(self):
        with tempfile.TemporaryDirectory() as directory:
            tests = Path(directory, 'tests')
            tests.mkdir()
            (tests / 'test_cached.py').write_text('def test_cached(): raise AssertionError("should not run")\n')
            (tests / 'test_other.py').write_text('def test_other(): pass\n')
            pytest = f'{shlex.quote(sys.executable)} -m pytest -p no:cacheprovider'
            output = (f'rootdir: {directory}\ntests/test_cached.py::test_cached PASSED [100%]\n'
                      '1 passed in 0.10s\n')
            source = CachedRun(f'{pytest} tests/test_cached.py -v', output, 0)
            adapter = verification_matcher.PytestAdapter()
            for prefix in ('timeout 600', 'timeout -k 10 300', 'timeout --foreground 600'):
                with self.subTest(prefix=prefix):
                    command = f'{prefix} {pytest} tests -q 2>&1 | tail -1'
                    plan = adapter.match(source, command, directory)
                    self.assertEqual(plan.category, 'dir-minus-file')
                    run = subprocess.run(['bash', '-o', 'pipefail', '-c', plan.command], cwd=directory,
                                         input=output, capture_output=True, text=True, timeout=10)
                    self.assertEqual(run.returncode, 0, (run.stdout, run.stderr))
                    self.assertIn('2 passed', run.stdout)
            (tests / 'test_other.py').write_text('import time\ndef test_other(): time.sleep(20)\n')
            plan = adapter.match(source, f'timeout --foreground 2 {pytest} tests -q', directory)
            run = subprocess.run(['bash', '-c', plan.command], cwd=directory, input=output,
                                 capture_output=True, text=True, timeout=10)
            self.assertEqual(run.returncode, 124, (run.stdout, run.stderr))
            self.assertIsNone(adapter.match(source, f'timeout --unknown 2 {pytest} tests -q', directory))

    def test_timeout_wrapped_pylint_uses_inner_runner_for_matching(self):
        with tempfile.TemporaryDirectory() as directory:
            Path(directory, 'app.py').touch()
            adapter = verification_matcher.PylintAdapter()
            output = '\n------------------------------------\nYour code has been rated at 10.00/10\n'
            plan = adapter.match(CachedRun('pylint app.py', output, 0),
                                 'timeout --foreground 600 pylint app.py', directory)
            self.assertIsNotNone(plan)
            self.assertEqual([unit.nodeid for unit in plan.units], ['app.py'])

    def test_verbose_pytest_replays_mixed_outcomes_from_warning_heavy_runs(self):
        with tempfile.TemporaryDirectory() as directory:
            tests = Path(directory, 'tests')
            tests.mkdir()
            (tests / 'test_sample.py').write_text(
                'import pytest\n'
                'def test_cached_pass(): raise AssertionError("should not run")\n'
                'def test_cached_skip(): raise AssertionError("should not run")\n'
                'def test_cached_xfail(): raise AssertionError("should not run")\n'
                'def test_cached_xpass(): raise AssertionError("should not run")\n')
            (tests / 'test_other.py').write_text('def test_other(): raise AssertionError("should not run")\n')
            runner = f'{shlex.quote(sys.executable)} -m pytest -p no:cacheprovider'
            check = f'{runner} tests/test_sample.py'
            output = (f'rootdir: {directory}, configfile: pytest.ini\n'
                      'tests/test_sample.py::test_cached_pass PASSED [ 25%]\n'
                      'tests/test_sample.py::test_cached_skip SKIPPED (optional) [ 50%]\n'
                      'tests/test_sample.py::test_cached_xfail XFAIL (known bug) [ 75%]\n'
                      'tests/test_sample.py::test_cached_xpass XPASS (known bug) [100%]\n'
                      '================ warnings summary ================\n'
                      'tests/test_sample.py: 160 warnings\n'
                      '1 passed, 1 skipped, 1 xfailed, 1 xpassed, 160 warnings in 0.31s\n')
            source = CachedRun(check + ' -v', output, 0)
            other = CachedRun(f'{runner} tests/test_other.py -v',
                              f'rootdir: {directory}\ntests/test_other.py::test_other PASSED\n1 passed in 0.01s\n', 0)
            for command, passes, sources in ((check + ' -q', 1, (source,)), (check + ' -k cached', 1, (source,)),
                                             (f'{runner} tests --ignore tests/test_other.py', 1, (source,)),
                                             (f'{runner} tests', 2, (source, other)),
                                             (f'{check} -k cached 2>&1 | tail -1; echo done', 1, (source,))):
                with self.subTest(command=command):
                    plan = DEFAULT_REGISTRY.match(sources, command, directory)
                    self.assertIsNotNone(plan)
                    self.assertEqual({unit.status for unit in plan.units}, {'PASSED', 'SKIPPED', 'XFAIL', 'XPASS'})
                    stdin = output if len(sources) == 1 else json.dumps({'sources': [
                        {'text': run.output_text, 'exit_code': run.exit_code, 'is_error': False} for run in sources]})
                    run = subprocess.run(['bash', '-o', 'pipefail', '-c', plan.command], cwd=directory,
                                         input=stdin, capture_output=True, text=True)
                    self.assertEqual(run.returncode, 0, (run.stdout, run.stderr))
                    self.assertIn(f'{passes} passed, 1 skipped, 1 xfailed, 1 xpassed', run.stdout)
                    if command == check + ' -q':
                        self.assertIn('160 warnings in', run.stdout)
                    if command.endswith('echo done'):
                        self.assertTrue(run.stdout.endswith('done\n'))

    def test_replay_loads_embedded_source_from_virtual_policy_loader(self):
        runner = Path(__file__).parents[2] / 'src/control_plane/policy/runner.py'
        sources = runpy.run_path(str(runner))['Sources']
        relative = 'ascout_policy/verification_replay.py'
        source = Path(verification_matcher.verification_replay.__file__).read_text(encoding='utf-8')
        loader = sources({relative: source})
        path = loader.get_filename(verification_matcher.verification_replay.__name__)
        self.assertEqual(path, '/policy/' + relative)
        verification_matcher._script_source.cache_clear()
        self.addCleanup(verification_matcher._script_source.cache_clear)
        with tempfile.TemporaryDirectory() as workspace, patch.object(
                verification_matcher, '__file__', path), patch.object(
                verification_matcher.verification_replay, '__loader__', loader):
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
        self.assertIsNone(DEFAULT_REGISTRY.match(source, f'{check}; git diff >> report', WORKSPACE))

    def test_compound_reuses_only_before_first_unknown_segment(self):
        target = 'python -m pytest xarray/tests/test_merge.py -q 2>&1 | tail -3'
        source = CachedRun(target.split(' 2>&1')[0], OUTPUT, 0)
        probe = f'{shlex.quote(sys.executable)} -c "\nimport sys\nprint(\'probe ran\')\nsys.exit(3)\n"'
        with tempfile.TemporaryDirectory() as workspace:
            command = f'{target}; {probe}'
            plan = DEFAULT_REGISTRY.match(source, command, workspace, require_unmodified_prefix=True)
            self.assertIsNotNone(plan)
            self.assertTrue(plan.command.endswith('; ' + probe))
            replay = subprocess.run(['bash', '-c', plan.command], cwd=workspace, input=source.output_text,
                                    capture_output=True, text=True, timeout=10)
            self.assertEqual(replay.returncode, 3)
            self.assertEqual(replay.stdout, OUTPUT + 'probe ran\n')
            failed = CachedRun(source.command, '1 failed in 0.01s\n', 1)
            guarded = DEFAULT_REGISTRY.match(failed, f'{target} && {probe}', workspace)
            self.assertIsNotNone(guarded)
            replay = subprocess.run(['bash', '-o', 'pipefail', '-c', guarded.command], cwd=workspace,
                                    input=failed.output_text, capture_output=True, text=True, timeout=10)
            self.assertEqual((replay.returncode, replay.stdout), (1, failed.output_text))
            for opaque in (probe, 'git stash push -q', 'touch report', 'echo "$(touch report)"'):
                with self.subTest(opaque=opaque):
                    self.assertIsNone(DEFAULT_REGISTRY.match(source, f'{opaque}; {target}', workspace))
                    self.assertIsNone(DEFAULT_REGISTRY.match(source, f'{opaque} && {target}', workspace))
            self.assertIsNone(DEFAULT_REGISTRY.match(source, f'git stash -q && {target}; git stash pop -q', workspace))
            after = f'{probe}; {target}'
            plan = DEFAULT_REGISTRY.match(source, f'{target}; {after}', workspace)
            self.assertIsNotNone(plan)
            self.assertTrue(plan.partial_reuse)
            self.assertTrue(plan.command.endswith('; ' + after))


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