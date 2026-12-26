import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

from ascout_policy.repo_profile import ProbeCases, RepoProfile, detect_test_config, verify_custom_adapter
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
