from dataclasses import replace
import json
import re
import shlex
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

from ascout_policy.repo_profile import (ProbeCases, RepoProfile, detect_test_config, generate_runner_spec,
                                        verify_custom_adapter, verify_runner_spec)
from ascout_policy.verification_matcher import (CachedRun, DeclarativeRunnerAdapter, RunnerSpec, _DJANGO_SPEC)
from ascout_policy.repo_test_index import RepoTestIndex


RUNNER = '''
import sys
from pathlib import Path
marker = Path('probe-marker')
if marker.exists():
    sys.exit(3)
marker.touch()
args = sys.argv[1:]
if not args or any(arg not in {"a", "b"} for arg in args):
    sys.exit(2)
for arg in args:
    print(f"{arg} {'pass' if arg == 'a' else 'fail'}")
sys.exit(int("b" in args))
'''

ADAPTER = '''
def plan(argv, covered_ids):
    targets = argv[2:]
    if len(argv) < 3 or argv[1] != 'tests/runtests.py' or any(t not in {'a', 'b'} for t in targets):
        return None
    remaining = [t for t in targets if t not in covered_ids]
    return [*argv[:2], *remaining] if remaining else []
'''
ENTRY = 'tests/runtests.py'


def observe(result):
    rows = [line.split() for line in result.stdout.splitlines()]
    observed = dict(rows)
    if len(rows) != len(observed):
        raise ValueError('duplicate execution')
    return observed


COMMAND = (sys.executable, ENTRY)
CASES = ProbeCases((*COMMAND, 'a'), (*COMMAND, 'a', 'b'),
                   ((*COMMAND, 'a', '--unknown'), (*COMMAND, '../invalid')),
                   observe, lambda results: int('fail' in results.values()))


class RepoProfileTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name) / 'repo'
        self.root.mkdir()
        self.cache = self.root.parent / 'cache'
        self.git('init', '-q')
        self.git('config', 'user.name', 'Profile test')
        self.git('config', 'user.email', 'profile@example.test')
        self.put(ENTRY, RUNNER)
        self.put('pkg.py', '')
        self.put('gone.py', '')
        self.put('test_pkg.py', 'import pkg\n')
        self.put('.gitignore', 'ignored.py\n')
        self.commit()

    def git(self, *args):
        return subprocess.check_output(['git', '-C', str(self.root), *args])

    def put(self, path, text):
        target = self.root / path
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_text(text, encoding='utf-8')

    def commit(self):
        self.git('add', '-A')
        self.git('commit', '-qm', 'snapshot')

    def load(self, **kwargs):
        return RepoProfile.load(self.root, cache_dir=self.cache, **kwargs)

    def test_static_detection(self):
        self.put('pyproject.toml', '[tool.pytest.ini_options]\ntestpaths = ["tests"]\n')
        self.put('pytest.ini', '[pytest]\naddopts = -q\n')
        self.put('setup.cfg', '[tool:pytest]\npython_files = spec_*.py\n')
        self.put('tox.ini', '[tox]\nenvlist = py\n[testenv]\ncommands = pytest\n')
        self.put('Makefile', 'test-unit: dep\ncheck:\nX:=x\n')
        self.put('Cargo.toml', '[package]\nname = "thing"\nautotests = false\n')
        self.put('package.json', '{"scripts":{"test":"vitest","start":"node ."}}')
        self.put('runtests.py', '')
        self.put('scripts/test-unit.sh', 'exit 0\n')
        result = detect_test_config(self.root)
        self.assertEqual(result.configs['pyproject.toml']['pytest']['ini_options']['testpaths'], ['tests'])
        self.assertEqual(result.configs['pytest.ini']['pytest']['addopts'], '-q')
        self.assertEqual(result.configs['setup.cfg']['tool:pytest']['python_files'], 'spec_*.py')
        self.assertEqual(result.configs['tox.ini']['testenv']['commands'], 'pytest')
        self.assertEqual(result.configs['Makefile']['make'], ['check', 'test-unit'])
        self.assertFalse(result.configs['Cargo.toml']['cargo']['autotests'])
        self.assertEqual(result.configs['package.json']['npm'], {'test': 'vitest'})
        self.assertEqual(set(result.entry_hashes), {ENTRY, 'runtests.py', 'scripts/test-unit.sh'})
        self.assertTrue(all(len(digest) == 64 for digest in result.entry_hashes.values()))

    def test_incremental_load_across_commits_and_dirty_reverts(self):
        self.put('test_pkg.py', 'import gone\n')
        self.put('test_disappears.py', 'import pkg\n')
        before = self.load()
        self.assertTrue(before.cache_file.is_file())
        self.assertFalse(before.cache_file.is_relative_to(self.root))
        self.git('restore', 'test_pkg.py')
        (self.root / 'test_disappears.py').unlink()
        self.git('mv', 'gone.py', 'new.py')
        self.put('test_new.py', 'import new\n')
        self.commit()
        self.put('ignored.py', 'import pkg\n')
        self.put('test_ignored.py', 'import ignored\n')
        self.put('test_pkg.py', 'import new\n')
        self.git('add', 'test_pkg.py')
        self.put('test_pkg.py', 'import new, ignored\n')
        (self.root / 'test_new.py').unlink()
        with patch.object(RepoTestIndex, 'build', side_effect=AssertionError('full rescan')):
            after = self.load()
        rebuilt = RepoTestIndex.build(self.root)
        self.assertEqual(after.index.to_data(), rebuilt.to_data())
        for changed in ('pkg.py', 'gone.py', 'new.py', 'ignored.py'):
            self.assertEqual(after.index.affected_tests([changed]), rebuilt.affected_tests([changed]))
        with self.assertRaises(ValueError):
            RepoProfile.load(self.root, cache_dir=self.root / '.cache')

    def test_gate_and_entry_invalidation(self):
        profile = self.load()
        self.assertTrue(profile.install_adapter(ENTRY, CASES, adapter_code=ADAPTER))
        self.assertEqual(self.load().adapter_code(ENTRY), ADAPTER)
        self.assertFalse((self.root / 'probe-marker').exists())
        self.put(ENTRY, RUNNER + '\n# changed\n')
        self.assertIsNone(profile.adapter_code(ENTRY))
        self.assertIsNone(self.load().adapter_code(ENTRY))
        self.assertNotIn(ENTRY, json.loads(profile.cache_file.read_text())['adapters'])
        self.assertTrue(profile.install_adapter(ENTRY, CASES, adapter_code=ADAPTER))
        self.put(ENTRY, RUNNER + '\n# changed again\n')
        self.assertIsNone(self.load().adapter_code(ENTRY))

    def test_each_gate_rejects_incorrect_adapter_without_writing(self):
        profile = self.load()
        prior = profile.cache_file.read_bytes()
        for bad in (
            ADAPTER.replace('if remaining else []', 'if remaining else argv'),
            ADAPTER.replace('[*argv[:2], *remaining]', 'argv'),
            ADAPTER.replace('return None', 'return []'),
            ADAPTER.replace('return None', 'raise ValueError("bad argument")'),
        ):
            with self.subTest(adapter=bad):
                self.assertFalse(profile.install_adapter(ENTRY, CASES, adapter_code=bad))
                self.assertIsNone(profile.adapter_code(ENTRY))
                self.assertEqual(profile.cache_file.read_bytes(), prior)
        wrong_exit = ProbeCases(CASES.a, CASES.a_and_b, CASES.rejected, observe, lambda _: 0)
        self.assertFalse(verify_custom_adapter(ADAPTER, self.root, wrong_exit))

    def test_generated_unittest_matches_phase_a_on_real_reports(self):
        self.put(ENTRY, '''import argparse, sys, unittest
parser = argparse.ArgumentParser()
parser.add_argument('-v', type=int, default=1)
parser.add_argument('labels', nargs='+')
args = parser.parse_args()
suite = unittest.defaultTestLoader.loadTestsFromNames(args.labels)
sys.exit(not unittest.TextTestRunner(verbosity=args.v).run(suite).wasSuccessful())
''')
        for name, body in [('alpha', 'pass'), ('beta', 'self.fail("expected probe failure")')]:
            self.put(f'tests/{name}.py', f'import unittest\nclass Case(unittest.TestCase):\n    def test_one(self): {body}\n')
        profile = self.load()
        builtin = replace(_DJANGO_SPEC, command_prefix=(ENTRY,))
        command = ('python3', ENTRY, '-v', '2')

        def report(result):
            return dict(re.findall(r'^test_one \((\w+\.Case\.test_one)\) \.\.\. (ok|FAIL)$',
                                   result.stdout + result.stderr, re.M))

        cases = ProbeCases((*command, 'alpha'), (*command, 'alpha', 'beta'),
                           ((*command, 'alpha', '--danger'), (*command, 'alpha', '>', 'created')),
                           report, lambda verdicts: int('FAIL' in verdicts.values()))
        requests = []

        def fake(prompt):
            requests.append(prompt)
            return '```json\n' + json.dumps(builtin.to_dict()) + '\n```'

        self.assertTrue(profile.install_runner_spec(ENTRY, cases, llm_complete=fake))
        self.assertEqual(len(requests), 1)
        self.assertIn('argparse', requests[0])
        self.assertIn('additionalProperties', requests[0])
        generated, = self.load().verified_runner_specs()
        adapters = [DeclarativeRunnerAdapter(spec) for spec in (builtin, generated)]

        def donor(label, level):
            argv = ('python3', ENTRY, label, '-v', str(level))
            run = subprocess.run(argv, cwd=self.root, capture_output=True, text=True)
            return CachedRun(shlex.join(argv), run.stdout + run.stderr, run.returncode)

        alpha, beta, quiet = donor('alpha', 2), donor('beta', 2), donor('alpha', 1)
        for sources, labels, level, code, count, partial in [
            ([alpha], ('alpha',), 2, 0, 1, False),
            ([alpha, beta], ('alpha', 'beta'), 2, 1, 2, False),
            ([alpha], ('alpha', 'beta'), 2, 1, 2, True),
            ([alpha, beta], ('alpha', 'beta'), 1, 1, 2, False),
        ]:
            results = []
            for adapter in adapters:
                authority = shlex.join(('python3', ENTRY, *labels, '-v', str(level))) + ' 2>&1'
                plan = adapter.match(sources, authority, str(self.root))
                self.assertIsNotNone(plan)
                self.assertEqual(plan.partial_reuse, partial)
                wire = {'sources': [dict(text=sources[i].output_text, exit_code=sources[i].exit_code,
                                         is_error=bool(sources[i].exit_code)) for i in plan.used_indices]}
                run = subprocess.run(['bash', '-c', plan.command], cwd=self.root, capture_output=True, text=True,
                                     input=json.dumps(wire))
                self.assertEqual(run.returncode, code)
                self.assertRegex(run.stdout, rf'Ran {count} tests? in')
                if level == 1:
                    self.assertTrue(run.stdout.startswith('.F\n'))
                results.append((plan.used_indices, run.returncode, re.sub(r' in [\d.]+s', ' in <time>', run.stdout)))
            self.assertEqual(results[0], results[1])
        for adapter in adapters:
            self.assertIsNone(adapter.match(quiet, shlex.join(cases.a), str(self.root)))
        self.put(ENTRY, '# changed after verification\n')
        self.assertEqual(profile.verified_runner_specs(), [])
        self.assertEqual(self.load().verified_runner_specs(), [])

    def test_custom_spec_gate_rejects_bad_specs_and_failed_probes_without_writing(self):
        entry = 'scripts/test_custom.sh'
        script = '#!/bin/sh\nfor t; do\n if [ "$t" = b ]; then echo "b fail"; failed=1; else echo "$t pass"; fi\ndone\nexit "${failed:-0}"\n'
        self.put(entry, script)
        (self.root / entry).chmod(0o755)
        argv = './' + entry
        cases = ProbeCases((argv, 'a'), (argv, 'a', 'b'), ((argv, '--write', 'a'), (argv, 'a', '>', 'out')),
                           observe, lambda result: int('fail' in result.values()))
        profile = self.load()
        good = RunnerSpec((argv,), r'(?P<unit>[a-z]+) (?P<status>pass|fail)', passing=('pass',), failing=('fail',))
        self.assertEqual(RunnerSpec.from_dict(good.to_dict()), good)
        self.assertTrue(verify_runner_spec(good, self.root, cases))
        before = profile.cache_file.read_bytes()
        for bad in (replace(good, unit_pattern=r'(?P<unit>[a-z]+): (?P<status>pass|fail)'),
                    replace(good, switch_flags=('--write',)), replace(good, unit_pattern='(a+)+$')):
            self.assertFalse(verify_runner_spec(bad, self.root, cases))
            self.assertFalse(profile.install_runner_spec(entry, cases, llm_complete=lambda _: json.dumps(bad.to_dict())))
        for invalid in ('garbage', '{"command_prefix":[],"unit_pattern":"x","unit_pattern":"y"}',
                        json.dumps({**good.to_dict(), 'run': 'anything'})):
            self.assertIsNone(generate_runner_spec(profile, entry, lambda _: invalid))
        self.assertFalse(profile.install_runner_spec(entry, replace(cases, rejected=(cases.a,)), spec=good))
        self.assertFalse(profile.install_runner_spec(entry, replace(cases, rejected=()), spec=good))
        self.assertFalse(profile.install_runner_spec(entry, cases, spec=good, timeout=0.001))
        self.assertEqual(profile.cache_file.read_bytes(), before)
        self.assertTrue(profile.install_runner_spec(entry, cases, llm_complete=lambda _: json.dumps(good.to_dict())))
        self.assertEqual(self.load().verified_runner_specs(), [good])

    def test_uncovered_commands_and_explicit_fallback(self):
        profile = self.load()
        argv = (*COMMAND, 'a', '--unknown')
        profile.record_uncovered(argv, flags=['--unknown', '--unknown'])
        profile.record_uncovered(argv, flags=['--unknown'])
        self.assertEqual(self.load().uncovered, ((argv, ('--unknown',)),))
        self.assertFalse(profile.install_adapter(ENTRY, CASES))
        calls = []

        def fallback(current, entry):
            calls.append((current.uncovered, entry))
            return ADAPTER

        with_fallback = self.load(fallback_generator=fallback)
        self.assertEqual(calls, [])
        self.assertTrue(with_fallback.install_adapter(ENTRY, CASES))
        self.assertEqual(calls, [(profile.uncovered, ENTRY)])
        self.assertEqual(self.load().adapter_code(ENTRY), ADAPTER)
