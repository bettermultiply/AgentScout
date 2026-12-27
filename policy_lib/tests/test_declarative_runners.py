import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest

from ascout_policy.verification_matcher import CachedRun, DEFAULT_REGISTRY


def detail(label, name='test_one'):
    return f'{name} ({label}.Case) ... ok'


def unittest_output(*rows):
    return '\n'.join((*rows, '-' * 70, f'Ran {len(rows)} tests in 0.001s', '', 'OK', ''))


class DeclarativeRunnerTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)

    def match(self, runs, command):
        return DEFAULT_REGISTRY.match(runs, command, str(self.root))

    def replay(self, sources, command, *, path=None, wire=None):
        plan = self.match(sources, command)
        self.assertIsNotNone(plan, command)
        if wire is None:
            wire = json.dumps({'sources': [dict(text=sources[i].output_text, exit_code=sources[i].exit_code,
                                                is_error=bool(sources[i].exit_code)) for i in plan.used_indices]})
        return plan, subprocess.run(['bash', '-o', 'pipefail', '-c', plan.command], cwd=self.root,
                                    input=wire, capture_output=True, text=True,
                                    env=dict(os.environ, PATH=f'{path or self.root}:{os.environ["PATH"]}'))

    def executable(self, name, source):
        path = self.root / name
        path.write_text(source)
        path.chmod(0o755)

    def test_python_entry_points_use_hierarchical_donors_and_verbosity(self):
        for prefix, verbose, quiet in (
            ('python3 -m unittest', '-v', '-q'),
            ('python3 tests/runtests.py', '-v 2', '-v 1'),
            ('python3 runtests.py', '--verbosity=2', '-v1'),
            ('python3 manage.py test', '-v 2', '--verbosity 1'),
        ):
            with self.subTest(prefix=prefix):
                donor = CachedRun(f'{prefix} responses {verbose}', unittest_output(
                    detail('responses.test_cookie'), detail('responses.test_other')), 0)
                command = f'{prefix.replace("python3", "python3 -W ignore -B -u")} responses.test_cookie {verbose}'
                _, result = self.replay([donor], f'timeout 10 {command} 2>&1 | grep test_one')
                self.assertEqual((result.returncode, result.stdout), (0, detail('responses.test_cookie') + '\n'))
                _, result = self.replay([donor], f'{prefix} responses.test_cookie {quiet} 2>&1 | head -1')
                self.assertEqual(result.returncode, 0)
                self.assertTrue(result.stdout.startswith('-' if quiet == '-q' else '.'))
                _, result = self.replay([donor], f'{prefix} responses.test_cookie')
                self.assertIn('.\n', result.stderr)
                low = CachedRun(f'{prefix} responses {quiet}', donor.output_text, 0)
                self.assertIsNone(self.match([low], command))
                self.assertIsNone(self.match([CachedRun(donor.command, 'OK\n', 0)], donor.command))

    def test_unittest_real_multiline_report_replays_failure_and_all_statuses(self):
        (self.root / 'sample.py').write_text('''import unittest
class Case(unittest.TestCase):
    def test_1_ok(self): pass
    def test_2_fail(self):
        """Failed docstring.
        More prose."""
        self.fail('boom')
    def test_3_error(self): raise RuntimeError('crash')
    @unittest.skip('not needed')
    def test_4_skip(self): pass
    @unittest.expectedFailure
    def test_5_expected(self): self.fail()
    @unittest.expectedFailure
    def test_6_unexpected(self): pass
''')
        verbose = 'python3 -m unittest sample -v'
        original = subprocess.run(['bash', '-c', verbose + ' 2>&1'], cwd=self.root, capture_output=True, text=True)
        donor = CachedRun(verbose, original.stdout, original.returncode)
        _, result = self.replay([donor], 'python3 -m unittest sample 2>&1 | sed -n \'1,40p\'')
        self.assertEqual(result.returncode, 1)
        self.assertTrue(result.stdout.startswith('.FEsxu\n'))
        for item in ('Failed docstring.', 'AssertionError: boom', 'RuntimeError: crash', 'Ran 6 tests',
                     'FAILED (failures=1, errors=1, skipped=1, expected failures=1, unexpected successes=1)'):
            self.assertIn(item, result.stdout)
        _, high = self.replay([donor], verbose + ' 2>&1 | grep skipped')
        self.assertIn("... skipped 'not needed'", high.stdout)
        self.assertIsNone(self.match([CachedRun(verbose, original.stdout, 0)], verbose))

    def test_accepts_django_verbose_setup_and_teardown_from_live_run(self):
        setup = ("Testing against Django installed in '/workspace/django' with up to 8 processes\n"
                 "Importing application responses\n"
                 "Creating test database for alias 'default'...\n"
                 "Cloning test database for alias 'default'...\n"
                 "System check identified no issues (0 silenced).\n")
        row = ('test_create_cookie_after_deleting_cookie (responses.test_cookie.SetCookieTests)\n'
               'Setting a cookie after deletion clears the expiry date. ... ok')
        output = setup + unittest_output(row) + "Destroying test database for alias 'default'...\n"
        donor = CachedRun('python3 tests/runtests.py responses -v 2', output, 0)
        prefix = f'cd {self.root} && python3 tests/runtests.py responses.test_cookie'
        _, high = self.replay([donor], prefix + " -v 2 2>&1 | grep 'expiry date'")
        _, low = self.replay([donor], prefix + ' -v 1 2>&1 | head -1')
        self.assertEqual((high.returncode, high.stdout), (0, 'Setting a cookie after deletion clears the expiry date. ... ok\n'))
        self.assertEqual((low.returncode, low.stdout), (0, '.\n'))

    def test_multisource_django_style_difference_runs_only_missing_selector(self):
        (self.root / 'tests').mkdir()
        for entry in ('tests/runtests.py', 'runtests.py', 'manage.py'):
            with self.subTest(entry=entry):
                marker = self.root / 'args'
                Path(self.root, entry).write_text(f'''import sys
from pathlib import Path
Path({str(marker)!r}).write_text(repr(sys.argv[1:]))
print({unittest_output(detail('messages_tests'))!r}, end='', file=sys.stderr)
''')
                prefix = f'python3 {entry}' + (' test' if entry == 'manage.py' else '')
                sources = [CachedRun(f'{prefix} {name} -v 2', unittest_output(detail(name)), 0)
                           for name in ('responses', 'sessions_tests')]
                plan, full = self.replay(sources, prefix + ' responses sessions_tests -v 2 2>&1 | tail -5')
                self.assertFalse(plan.partial_reuse)
                self.assertEqual(plan.used_indices, (0, 1))
                self.assertEqual(full.returncode, 0)
                self.assertFalse(marker.exists())
                plan, partial = self.replay(sources, 'timeout 5 ' + prefix + ' responses sessions_tests messages_tests -v 1 2>&1')
                self.assertTrue(plan.partial_reuse)
                self.assertEqual(partial.returncode, 0, partial.stdout)
                self.assertEqual(marker.read_text(), repr(['test'] * (entry == 'manage.py') + ['-v', '1', '-v', '2', 'messages_tests']))
                self.assertRegex(partial.stdout, r'^\.\.\.\n-+\nRan 3 tests')
                marker.unlink()

    def test_go_recursive_selection_and_difference(self):
        (self.root / 'go.mod').write_text('module example.test/proj\n')
        self.executable('go', '#!/bin/sh\nprintf "%s\\n" "$*" > args\nprintf "ok\\texample.test/proj/c\\t0.002s\\n"\n')
        a, b, c = (f'ok\texample.test/proj/{name}\t0.002s\n' for name in 'abc')
        sources = [CachedRun('go test ./...', a + b, 0), CachedRun('go test ./c', c, 0)]
        _, single = self.replay(sources, "go test ./a | grep /a")
        self.assertEqual(single.stdout, a)
        _, full = self.replay(sources, 'go test ./a ./c')
        self.assertEqual(full.stdout, a + c)
        self.assertFalse((self.root / 'args').exists())
        _, partial = self.replay(sources[:1], 'go test ./a ./b ./c')
        self.assertEqual(partial.stdout, a + b + c)
        self.assertEqual((self.root / 'args').read_text(), 'test ./c\n')
        self.assertIsNone(self.match(sources, 'go test -run Only ./a'))
        self.assertIsNone(self.match([CachedRun('go test ./a', b, 0)], 'go test ./a'))

    def test_cargo_named_suites_do_not_confuse_function_filters_and_targets(self):
        def output(name):
            return (f'     Running tests/{name}.rs (target/debug/deps/{name}-abcdef0123)\n\n'
                    'running 1 test\ntest sample ... ok\n\n'
                    'test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s\n')
        import shlex
        self.executable('cargo', '#!/bin/sh\nprintf "%s\\n" "$*" > args\nprintf %s ' + shlex.quote(output('c')) + '\n')
        prefix = 'cargo test --no-fail-fast'
        sources = [CachedRun(prefix + f' --test {name}', output(name), 0) for name in 'ab']
        _, result = self.replay(sources, prefix + ' --test=a --test b 2>&1 | grep Running')
        self.assertEqual(result.returncode, 0)
        self.assertIn('tests/a.rs', result.stdout)
        self.assertIn('tests/b.rs', result.stdout)
        self.assertFalse((self.root / 'args').exists())
        _, result = self.replay(sources, prefix + ' --test a --test b --test c')
        self.assertEqual(result.returncode, 0)
        self.assertEqual(result.stdout.count('test sample ... ok'), 3)
        self.assertEqual((self.root / 'args').read_text(), 'test --no-fail-fast --test c\n')
        self.assertIsNone(self.match(sources, prefix + ' --test a sample'))
        self.assertIsNone(self.match(sources, 'cargo test --test a --test b'))
        self.assertIsNone(self.match([CachedRun(prefix + ' --test a', output('b'), 0)], prefix + ' --test a'))

    def test_rejects_ambiguous_incomplete_filtered_and_unsafe_candidates(self):
        prefix = 'python3 -m unittest'
        good = CachedRun(prefix + ' alpha -v', unittest_output(detail('alpha')), 0)
        for bad in (CachedRun(good.command + ' | tail -5', good.output_text, 0),
                    CachedRun(good.command, good.output_text, 0, truncated=True),
                    CachedRun(good.command, good.output_text.replace('Ran 1', 'Ran 2'), 0),
                    CachedRun(good.command, good.output_text.replace('alpha.Case', 'alphabet.Case'), 0),
                    CachedRun(good.command, good.output_text + 'unexpected output\n', 0)):
            self.assertIsNone(self.match([bad], good.command))
        for command in (prefix + ' alpha alpha.Case -v', prefix + ' alpha -f', prefix + ' alpha -k x',
                        good.command + ' > results', good.command + ' 2>&1 | sed "w /tmp/should-not-write"',
                        prefix + ' alphabet -v'):
            self.assertIsNone(self.match([good], command), command)
        conflict = CachedRun(good.command, unittest_output(detail('alpha', 'test_other')), 0)
        self.assertIsNone(self.match([good, conflict], good.command))
        other = CachedRun(prefix + ' beta -v', unittest_output(detail('beta')), 0)
        self.assertIsNone(self.match([good, other], prefix + ' all_tests -v'))


if __name__ == '__main__':
    unittest.main()
