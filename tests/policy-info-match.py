import json
import runpy
import sys
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
CODING_POLICY = ROOT / 'assets/policy/coding'
sys.path.insert(0, str(ROOT / 'policy_lib'))
from ascout_policy.info_match import (directional_overlap, extract_info_set, filter_novel_readonly,
                                      is_readonly_action, match_cumulative_info, match_tool_calls)


def bash(command, **args):
    return {'name': 'bash', 'arguments': {'command': command, **args}}


def read(path, **args):
    return {'name': 'read', 'arguments': {'path': path, **args}}


def observed(action, content, **fields):
    return {'tool_name': action['name'], 'arguments': action['arguments'], 'content': content, **fields}


class VerificationSplitTests(unittest.TestCase):
    def test_split_preserves_shell_source(self):
        from ascout_policy.verification_split import split_verification

        suffix = 'PYTEST_DISABLE_PLUGIN_AUTOLOAD=1 python -m pytest -q tests/test_self.py'
        for prefix, separator in (
            ("python - <<'PY'\nprint('&&; not a separator')\nPath('a').write_text('changed')\nPY", '\n'),
            ("sed -i 's/1/2/;s/3/4/' a.py\nsed -i \"s/1/2/\" b.py", '\n'),
            (r'FOO=bar echo escaped\;separator > file', ';'),
            ('false ', '&&'),
        ):
            with self.subTest(prefix=prefix):
                self.assertEqual(split_verification(prefix + separator + suffix),
                                 dict(prefix=prefix, separator=separator, verification=suffix))

    def test_unsupported_shell_runs_as_one_command(self):
        from ascout_policy.verification_split import split_verification

        for prefix in ('cd src', 'pushd src', 'popd', 'export FOO=bar', 'unset FOO', 'FOO=bar',
                       'set -e', 'shopt -s expand_aliases', "trap 'echo done' EXIT", 'alias sed=false',
                       'source setup.sh', '. setup.sh', 'exec sed -i x a', 'exit 0', 'return',
                       'f() { touch x; }', '(touch x)', 'if true; then touch x; fi', 'touch x &',
                       'echo "$?"', 'echo `pwd`', 'echo $(pwd)', 'echo "unterminated',
                       "python - <<'PY'\nprint(1)", 'BASH_XTRACEFD=3 echo hi', 'touch >'):
            with self.subTest(prefix=prefix):
                self.assertIsNone(split_verification(prefix + '\npython -m pytest -q'))
        self.assertIsNone(split_verification('python -m pytest -q'))
        self.assertIsNone(split_verification('touch x && ./pytest; cat .pytest.log'))


class InfoMatchTests(unittest.TestCase):
    def compare(self, candidate, authority, kind, coverage):
        result = match_tool_calls(candidate, authority)
        self.assertEqual(result['kind'], kind, result)
        self.assertEqual(result['coverage'], coverage)
        self.assertEqual(result['matched'], kind in ('exact', 'info_equivalent'))
        self.assertEqual(result['score'], 0.95 if kind == 'info_equivalent' else round(coverage, 3))

    def test_single_readonly_action_and_cumulative_coverage(self):
        for action in (read('f'), bash('cat f'), bash('git status')):
            self.assertTrue(is_readonly_action(action['name'], action['arguments']))
        for action in (bash('cd src'), bash('cat f > x'), bash('cat f; touch x'),
                       {'name': 'edit', 'arguments': {'path': 'f'}}, read(None)):
            self.assertFalse(is_readonly_action(action['name'], action['arguments']))
        completed = [read('f', limit=2), bash('cat f > x'), read('f', offset=3, limit=2), None]
        result = match_cumulative_info(completed, [read('f', limit=5)])
        self.assertEqual((result['kind'], result['coverage']), ('partial_info', 0.8))
        self.assertEqual(match_cumulative_info(completed, [read('f', limit=4)])['kind'], 'info_equivalent')
        self.assertEqual(match_cumulative_info(completed, [bash('cat f > x')])['coverage'], 0)

    def test_exact_normalization(self):
        self.compare([read('${PWD}/./a//b'), bash(' LC_ALL=C PYTHONDONTWRITEBYTECODE=1 cat f ', timeout=5)],
                     [{'function': {'name': 'bash', 'arguments': '{"command":"cat f"}'}}, read('a/b')], 'exact', 1)
        self.compare([read('~/a//b')], [read('~/a/./b')], 'exact', 1)
        self.compare([read('~/a')], [read('a')], 'mismatch', 0)
        self.compare([bash('cargo test'), read('f')], [read('f'), bash('cargo test')], 'mismatch', 0)
        self.compare([bash('cargo test')], [bash('cargo test')], 'exact', 1)
        self.compare([], [], 'mismatch', 0)
        self.compare([None], [None], 'mismatch', 0)

    def test_ranges_and_partial_coverage(self):
        calls = [bash("sed -n -e '2,4p;8p' -e '9,10p' f; head -n 2 ./f; tail -n +11 f"),
                 bash('nl x; cat y z; head -6 w; head v')]
        self.assertEqual(extract_info_set(calls).file_ranges, {
            'f': ((1, 4), (8, None)), 'x': ((1, None),), 'y': ((1, None),),
            'z': ((1, None),), 'w': ((1, 6),), 'v': ((1, 10),),
        })
        self.compare([read('./f', offset=1, limit=10)], [bash("sed -n '2,4p' f")], 'info_equivalent', 1)
        self.compare(calls, [read('f', limit=10)], 'partial_info', 0.7)
        self.compare(calls, [read('f')], 'mismatch', 0)
        self.compare(calls, [read('f', offset=8)], 'info_equivalent', 1)
        self.compare([bash('cd src && head -4 $PWD/f')], [read('src/f', limit=4)], 'info_equivalent', 1)

    def test_searches(self):
        self.compare([bash("rg -nHi -g '*.py' 'one|two|three' .")],
                     [bash("rg -i --glob '*.py' 'two|one' src")], 'info_equivalent', 1)
        self.compare([bash("grep -rEn -e one -e two .")], [bash("egrep -n 'two|one' src/f")], 'info_equivalent', 1)
        self.compare([bash("git grep -nE 'one|two' -- src")],
                     [bash('git grep -E -e two -- src/a')], 'info_equivalent', 1)
        self.compare([bash("rg 'one\\|two' src")], [bash('rg one src')], 'mismatch', 0)
        self.compare([bash("fgrep 'one|two' src/f")], [bash('fgrep one src/f')], 'mismatch', 0)
        self.compare([bash('rg one src')], [bash('rg -i one src')], 'mismatch', 0)
        self.compare([bash('LC_ALL=C grep -ri one src')], [bash('grep -ri one src')], 'mismatch', 0)
        self.compare([read('src/a'), read('src/b')], [bash('rg one src/a src/b')], 'info_equivalent', 1)
        self.compare([read('src/a', limit=10)], [bash('rg one src/a src/b')], 'mismatch', 0)

    def test_directional_overlap_does_not_equate_searches_or_partial_reads(self):
        candidate = [bash('grep -rn "delete_cookie" src/sub'), read('src/sub/a', limit=2)]
        search = [bash(r"rg -n 'delete_cookie\(' src")]
        self.compare(candidate, search, 'mismatch', 0)
        self.assertFalse(match_cumulative_info(candidate, search)['matched'])
        self.assertEqual(directional_overlap(candidate, search), 1.0)
        self.assertEqual(directional_overlap(candidate, search + [read('src/sub/a', limit=4)]), 0.75)
        self.assertEqual(directional_overlap(candidate, [read('src/sub/a')]), 1.0)
        self.assertEqual(directional_overlap(candidate, [read('src/sub/a', offset=3)]), 0.0)
        self.assertEqual(directional_overlap(candidate, [bash('rg delete_cookie other')]), 0.0)
        self.assertEqual(directional_overlap(candidate, [bash('rg cookie src')]), 0.0)
        self.assertEqual(directional_overlap([bash("git grep -n 'def classproperty'")],
                                             [bash("rg 'classmethod|classproperty' src")]), 1.0)

    def test_git_status_full_covers_short_only_with_matching_context(self):
        full = [bash('cd src && LC_ALL=C git status -- file')]
        short = [bash('cd src && LC_ALL=C git status -s -- file')]
        self.compare(full, short, 'info_equivalent', 1)
        self.compare(short, full, 'mismatch', 0)
        self.assertEqual(directional_overlap([bash('git status')], [bash('git status --short')]), 1.0)
        for command in ('LC_ALL=C git status -s -- file', 'cd src && git status -s -- file',
                        'cd src && LC_ALL=C git status -s -- other',
                        'cd src && LC_ALL=C git status --porcelain -- file',
                        'cd src && LC_ALL=C git status -s --untracked-files=no -- file'):
            self.compare(full, [bash(command)], 'mismatch', 0)

    def test_observations(self):
        self.compare([bash('git status -s; git diff --stat -- ./f; git log --oneline -3; ls -R src; find ./src -print')],
                     [bash('git status --short && git diff --stat -- f && git log --oneline -3'),
                      bash('ls src/lib; find src')], 'info_equivalent', 1)
        self.compare([bash('ls src')], [bash('ls src/lib')], 'mismatch', 0)
        self.compare([bash('git diff --cached')], [bash('git diff')], 'mismatch', 0)
        self.compare([bash('ls src | head -5')], [bash('ls src')], 'mismatch', 0)
        self.compare([bash('cat f | head -5')], [read('f', limit=5)], 'mismatch', 0)
        self.compare([bash("rg --files --glob '*.py' ./src")],
                     [bash("rg --files -g '*.py' src")], 'info_equivalent', 1)
        self.assertTrue(extract_info_set([bash('ls src | tail -15')]).pure_readonly)

    def test_workspace_alignment(self):
        absolute = '/tmp/run/workspace/pkg/sub/module.py'
        authority = [bash("sed -n '2,5p' pkg/sub/module.py"), bash('rg token pkg/sub')]
        candidate = [bash("cd /tmp/run/workspace && sed -n '2,5p' pkg/sub/module.py && rg token pkg/sub")]
        self.compare(candidate, authority, 'info_equivalent', 1)
        self.compare(authority, candidate, 'info_equivalent', 1)
        self.compare([read(absolute)], [read('pkg/sub/module.py')], 'info_equivalent', 1)
        self.assertTrue(match_cumulative_info(candidate, authority)['matched'])
        entry = observed(read(absolute), 'value')
        self.assertEqual(filter_novel_readonly([entry], [observed(read('pkg/sub/module.py'), 'value')],
                                              workspace='/tmp/run/workspace'), [])
        self.compare([read(absolute), read('/etc/hosts'), read('~/pkg/sub/module.py')],
                     [read('pkg/sub/module.py'), read('hosts')], 'partial_info', 0.5)
        self.compare([read('/one/pkg/a'), read('/two/pkg/b')],
                     [read('pkg/a'), read('pkg/b')], 'mismatch', 0)
        self.compare([read('/etc/hosts')], [read('etc/hosts')], 'mismatch', 0)

    def test_readonly_separators_and_environment_observations(self):
        self.compare([bash("sed -n '1,2p' a && echo '---' && printf '%s' '|' && pwd && true && cat b")],
                     [read('a', limit=2), read('b')], 'info_equivalent', 1)
        self.assertFalse(is_readonly_action('bash', {'command': 'echo harmless && true'}))
        self.compare([bash('python --version; python3 --version; git remote -v; git branch -a; git tag -l --contains HEAD')],
                     [bash('git branch --all; git remote -v; python3 --version; python --version; git tag --list --contains HEAD')],
                     'info_equivalent', 1)
        for command in ('git branch new', 'git branch -D old', 'git tag new', 'git tag -d old',
                        'git remote remove origin', 'printf -v PWD /etc && cat f', 'echo $(cat f)', 'echo hi > x'):
            self.assertFalse(extract_info_set([bash(command)]).pure_readonly, command)

    def test_python_version_flags_are_equivalent(self):
        for name in ('python', 'python3', 'python3.11'):
            with self.subTest(name=name):
                self.compare([bash(f'{name} -V')], [bash(f'{name} --version')], 'info_equivalent', 1)

    def test_literal_brace_path_operands(self):
        for compact, expanded in (
            ('doc/usage/{extensions/autodoc,domains/python}.rst',
             'doc/usage/extensions/autodoc.rst doc/usage/domains/python.rst'),
            ('{src/first,tests/second}.py', 'src/first.py tests/second.py'),
            ('src/file{1,2}.py', 'src/file1.py src/file2.py'),
        ):
            for command in ('rg token', 'rg --files', 'ls'):
                with self.subTest(command=command, path=compact):
                    self.compare([bash(f'{command} {compact}')], [bash(f'{command} {expanded}')],
                                 'info_equivalent', 1)
        quoted = extract_info_set([bash("rg token 'src/{first,second}.py'")])
        self.assertEqual(next(iter(quoted.searches)).scopes, {'src/{first,second}.py'})

    def test_compound_readonly_rejects_execution_and_writes(self):
        for stage in (
            "python -c 'print(1)'", 'python -V -c pass', 'python --version script.py',
            'ls > output', 'ls >> output', "sed -ni '1p' f", 'rg --pre helper token src',
            'find src -delete', 'echo $(touch x)', 'echo "$(touch x)"', 'echo `touch x`',
            'echo "`touch x`"', 'rg token src/{a,$(touch x)}', 'rg token {src/file,--pre} helper',
            'rg token {-p,src/file}', 'rg {src/one,src/two} f', '{src/one,src/two} f',
            'rg -g {src/one,src/two} token f',
        ):
            with self.subTest(stage=stage):
                self.assertFalse(is_readonly_action('bash', {'command': f'ls; {stage}'}))

    def test_search_options_globs_and_limiters(self):
        self.compare([bash('rg -n -A31 -B2 --context=3 --no-heading --color=never token src')],
                     [bash('rg --after-context 1 --before-context 2 token src')], 'info_equivalent', 1)
        self.compare([bash('rg -lSw -tpy -m4 token tests/test_sample*.py')],
                     [bash('rg --files-with-matches --smart-case --word-regexp --type py --max-count=4 token tests/test_sample*.py')],
                     'info_equivalent', 1)
        self.compare([bash('rg -w token src')], [bash('rg token src')], 'mismatch', 0)
        self.compare([bash('rg -m1 token src')], [bash('rg token src')], 'mismatch', 0)
        self.compare([bash('grep -rn --include=*.py token src')],
                     [bash("grep -r --include='*.py' token src")], 'info_equivalent', 1)
        self.assertTrue(extract_info_set([bash('ls tests/test_sample*.py')]).pure_readonly)
        self.compare([bash('rg token src/{first,second}.py')],
                     [bash('rg token src/first.py src/second.py')], 'info_equivalent', 1)
        for command in ('rg token src', 'grep -r token src', 'ls src', 'git log --oneline'):
            limited = bash(command + ' | head -80 | tail -2')
            self.assertTrue(is_readonly_action('bash', limited['arguments']))
            self.compare([limited], [bash(command)], 'mismatch', 0)
            self.assertFalse(match_cumulative_info([limited], [bash(command)])['matched'])
            self.assertEqual(directional_overlap([limited], [bash(command)]), 1.0)
        for command in ('rg pat* src', 'rg token src/{1..4}', 'rg token src/{a,$VAR}', 'rg token src/$DIR*.py',
                        'grep token --include=$(touch x)', 'rg token src | tail -f', 'ls src/* >> log'):
            self.assertFalse(extract_info_set([bash(command)]).pure_readonly, command)

    def test_filter_novel_readonly(self):
        candidate = [observed(read('same'), 'same'), observed(read('extra', limit=3), 'extra')]
        self.assertEqual(filter_novel_readonly(candidate, [read('same')]), candidate)
        self.assertEqual(filter_novel_readonly(candidate, [observed(read('same'), 'same')]), [candidate[1]])
        changed = observed(read('same'), 'changed')
        self.assertEqual(filter_novel_readonly([changed], [candidate[0]]), [])
        self.assertEqual(filter_novel_readonly([changed, changed]), [changed])
        compound = observed(bash("sed -n '1p' same; cat extra | sed -n '1,60p'; grep absent same"),
                            'same\nextra\nCommand exited with code 1', status='failed')
        self.assertEqual(filter_novel_readonly([compound], [candidate[0]]), [compound])

    def test_interval_difference_crops_output(self):
        for start, end, covered_start, covered_end, first, last in (
                (735, 805, 741, 805, 735, 740), (1, 200, 1, 125, 126, 200)):
            for action in (read('f', offset=start, limit=end - start + 1),):
                entry = {'tool_name': action['name'], 'arguments': action['arguments'],
                         'result': {'content': '\n'.join(map(str, range(start, end + 1)))}}
                authority = [observed(read('f', offset=covered_start, limit=covered_end - covered_start + 1),
                                      '\n'.join(map(str, range(covered_start, covered_end + 1))))]
                result, = filter_novel_readonly([entry], authority)
                self.assertEqual(result['cropped_ranges'], [(first, last)])
                self.assertEqual(result['cropped_output'].splitlines(), list(map(str, range(first, last + 1))))
                self.assertEqual(filter_novel_readonly([entry], [observed(action, entry['result']['content'])]), [])

    def test_search_hit_difference(self):
        command = bash('rg -n needle src')
        entry = {'tool_name': 'bash', 'arguments': command['arguments'],
                 'result': {'content': 'src/f:1:needle\nsrc/f:5:needle\nsrc/g:9:needle'}}
        authority = [observed(read('src/f', limit=1), 'needle'),
                     observed(command, 'src/f:5:other value')]
        result, = filter_novel_readonly([entry], authority)
        self.assertEqual(result, entry)
        self.assertEqual(filter_novel_readonly([entry], [entry]), [])

    def test_conflict_suppresses_structured_reads_for_the_file(self):
        authority = [observed(read('src/f', offset=2), 'authority')]
        conflict = observed(read('src/f', offset=2), 'candidate')
        other_range = observed(read('./src/f', offset=4), 'not an overlapping line')
        opaque = observed(bash('cat src/g src/f'), 'independent\nconflicting file')
        independent = observed(read('src/g'), 'independent')
        self.assertEqual(filter_novel_readonly([other_range, opaque, conflict, independent], authority),
                         [opaque, independent])

    def test_compound_read_is_deduplicated_as_one_command(self):
        entry = observed(bash("sed -n '1,2p' a.py; sed -n '1,2p' b.py"), 'same\nsame\nnew b line\n')
        authority = [observed(read('a.py', limit=2), 'same')]
        self.assertEqual(filter_novel_readonly([entry], authority), [entry])
        self.assertEqual(filter_novel_readonly([entry], [entry]), [])

    def test_reference_and_failed_read_do_not_establish_conflict(self):
        candidate = observed(read('f'), 'authority')
        reference = observed(read('f'), 'reference', source_branch_id='sibling',
                             notification='Additional message for reference: read f\nreference')
        failed = observed(bash('rg -n reference .'), 'f:1:reference', status='failed')
        self.assertEqual(filter_novel_readonly([candidate], [reference, failed]), [candidate])
        self.assertEqual(filter_novel_readonly([observed(read('f'), 'reference')], [reference]), [])

    def test_authority_output_deduplicates_search_hits(self):
        command = bash('rg -n needle src')
        candidate = {'tool_name': 'bash', 'arguments': command['arguments'],
                     'result': {'content': 'src/f:1:needle\nsrc/f:5:needle'}}
        authority = [{'tool_name': 'bash', 'arguments': command['arguments'],
                      'content': 'src/f:1:needle'}]
        self.assertEqual(filter_novel_readonly([candidate], authority), [candidate])

    def test_absolute_workspace_read_deduplication(self):
        workspace = '/var/tmp/scout/workspace'
        authority = [observed(bash('cat src/f.py'), 'a\nb')]
        for command in (f"cd {workspace} && sed -n '1,2p' src/f.py",
                        f"sed -n '1,2p' {workspace}/src/f.py",
                        f"cd {workspace}/src && sed -n '1,2p' f.py"):
            with self.subTest(command=command):
                entry = dict(tool_name='bash', arguments={'command': command}, result={'content': 'a\nb'})
                self.assertEqual(filter_novel_readonly([entry], authority, workspace=workspace), [entry])
        outside = dict(tool_name='bash', arguments={'command': 'cat /other/workspace/src/f.py'},
                       result={'content': 'outside workspace'})
        self.assertEqual(filter_novel_readonly([outside], authority, workspace=workspace), [outside])

    def test_timeout_and_log_display_verification_signatures(self):
        from ascout_policy.info_match import is_verification_command, normalize_verification_command

        plain = 'pytest tests/test_example.py'
        signature = normalize_verification_command(plain)
        for command in (f'TMPDIR="$PWD/.pytest-tmp" timeout 300 python -m {plain}',
                        f'timeout -k 5 100s {plain}', f'timeout --signal=TERM 60 {plain}',
                        f'timeout -v --foreground --preserve-status -s TERM --kill-after=5 -- 1m {plain}',
                        f'{plain} > .pytest.log 2>&1; tail -100 .pytest.log',
                        f'{plain} > /tmp/pytest.log 2>&1; head -20 /tmp/pytest.log',
                        f'{plain} > .pytest.log 2>&1 && cat .pytest.log', f'{plain} 2>&1 | tail -20'):
            with self.subTest(command=command):
                self.assertTrue(is_verification_command(command))
                self.assertEqual(normalize_verification_command(command), signature)
        for command in (f'timeout --unknown 60 {plain}', f'timeout {plain}',
                        f'{plain} > src/f.py 2>&1; cat src/f.py',
                        f'{plain} > ../outside.log 2>&1; cat ../outside.log',
                        f'{plain} > .pytest.log 2>&1; cat other.log',
                        f'{plain} > .pytest.log 2>&1; cat .pytest.log; touch src/f.py',
                        f'{plain} | tail -20 && touch src/f.py',
                        f'{plain} > .pytest.log; cat .pytest.log > src/f.py'):
            with self.subTest(command=command):
                self.assertFalse(is_verification_command(command))

    def test_log_filter_tails_preserve_recognition_not_status(self):
        from ascout_policy.verification import is_verification_command, verification_masks_exit

        redirect = 'pytest tests > .test-tmp/r.log 2>&1'
        display = "rg 'FAILED|passed' .test-tmp/r.log | tail -25"
        for separator in ('; ', '\n', ' && '):
            command = redirect + separator + display
            self.assertTrue(is_verification_command(command))
            self.assertTrue(verification_masks_exit(command))
        preserving = f'{redirect}; rc=$?; {display}; exit "$rc"'
        self.assertTrue(is_verification_command(preserving))
        self.assertFalse(verification_masks_exit(preserving))
        self.assertFalse(is_verification_command(redirect + '; ' + display.replace('r.log', 'other.log')))

    def test_verification_equivalence(self):
        from ascout_policy.info_match import match_verification_calls, normalize_verification_command

        wrapped = 'cd /tmp/work && TMPDIR=/tmp PYTHONDONTWRITEBYTECODE=1 python3 -m pytest --basetemp=/tmp/x -q tests/a.py -k smoke'
        plain = 'pytest tests/a.py -k smoke'
        self.assertEqual(normalize_verification_command(wrapped), normalize_verification_command(plain))
        def matches(candidate, required):
            return match_verification_calls([bash(candidate)], [bash(required)])['matched']
        self.assertTrue(matches(wrapped, plain))
        self.assertTrue(matches('pytest tests/a.py tests/b.py -k smoke', plain))
        self.assertFalse(matches('pytest --basetemp /tmp/x tests/b.py -k smoke', plain))
        self.assertFalse(matches('pytest tests/a.py', plain))
        self.assertFalse(matches('mkdir -p temp && ' + plain, plain))
        self.assertFalse(match_verification_calls([bash(plain)], [bash(plain), bash('git diff --check')])['matched'])

    def test_pytest_glob_covers_concrete_targets_at_the_same_depth(self):
        from ascout_policy.verification import match_verification_calls

        pattern = 'tests/test_ext_autodoc*.py'
        target = 'tests/test_ext_autodoc_private_members.py'
        for candidate, required, expected in (
            (pattern, target, True),
            (pattern, target + '::test_foo', True),
            ('tests/test_?.py', 'tests/test_a.py', True),
            (pattern, 'tests/sub/test_ext_autodoc_a.py', False),
            (target, pattern, False),
            (pattern, 'tests/sub/../test_ext_autodoc_a.py', False),
            ('tests/sub/../test_ext_autodoc*.py', target, False),
            (pattern, 'tests/test_ext_autodoc_?.py', False),
            ('tests/*.py', 'tests/.hidden.py', False),
        ):
            with self.subTest(candidate=candidate, required=required):
                match = match_verification_calls([bash('pytest -q ' + candidate)], [bash('pytest ' + required)])
                self.assertEqual(match['matched'], expected)

    def test_verification_batch_covers_checks_and_observations(self):
        from ascout_policy.verification import match_verification_calls

        pytest = 'pytest tests/test_example.py -k smoke'
        wrapped = ('mkdir -p .pytest-tmp && rm -rf .pytest-tmp/old\n'
                   'LC_ALL=C PYXIMPORT_BUILD_DIR=/tmp/build python -B -m pytest -vv --tb=short '
                   '--disable-warnings -W ignore -p no:cacheprovider -o cache_dir=.pytest-tmp/cache '
                   '--basetemp=.pytest-tmp --color=no --capture=sys tests/test_example.py -k smoke')
        compile_check = 'cargo check -p example'
        primary = [bash(f'{pytest}; git diff --check\n{compile_check}')]
        checks = [bash(wrapped), bash(compile_check)]
        missing = match_verification_calls(checks, primary)
        self.assertEqual(missing['details']['missing_verifications'], 0)
        self.assertEqual(missing['details']['missing_readonly'], [bash('git diff --check')])
        self.assertFalse(missing['matched'])
        for cmd in ('git diff --check; touch src.py', 'git diff --check; rm -rf .git'):
            self.assertFalse(match_verification_calls(checks + [bash(cmd)], primary)['matched'])
        self.assertTrue(match_verification_calls(checks + [bash('git diff --check')], primary)['matched'])
        self.assertTrue(match_verification_calls(
            [bash('python3 tests/runtests.py --verbosity 2 --parallel auto suite')],
            [bash('python tests/runtests.py suite')])['matched'])

    def test_inline_verification_requires_a_static_side_effect_free_script(self):
        from ascout_policy.verification import is_verification_command, match_verification_calls

        command = 'pytest tests/test_ext_autodoc*.py'
        script = ('from pathlib import Path\nimport pytest\n'
                  'args = [str(path) for path in sorted(Path("tests").glob("test_ext_autodoc*.py"))]\n'
                  'raise SystemExit(pytest.main(["-q", *args]))')
        heredoc = "python - <<'PY'\n" + script + '\nPY'
        self.assertTrue(match_verification_calls([bash(heredoc)], [bash(command)])['matched'])
        self.assertTrue(match_verification_calls(
            [bash('python -c \'import subprocess; subprocess.check_call(["pytest", "tests/test_a.py"])\'')],
            [bash('pytest tests/test_a.py')])['matched'])
        for extra in ('Path("src.py").write_text("new")', 'exec("something")', 'other.main([])',
                      'subprocess.run(["touch", "src.py"])'):
            rejected = heredoc.replace('args =', extra + '\nargs =')
            self.assertFalse(is_verification_command(rejected), extra)
        self.assertFalse(is_verification_command(heredoc + '\nrm -rf src'))

    def test_inline_python_verification_recognizes_frameworks_without_file_writes(self):
        from ascout_policy.verification import is_inline_python_verification, is_verification_command

        run_pytest = 'raise SystemExit(pytest.main(["tests/test_a.py"]))'
        pytest = f'import pytest\n{run_pytest}'
        for command in (
            'TMPDIR="$PWD" SPHINX_TEST_TEMPDIR="$PWD/.sphinx-test-tmp" python - <<\'PY\'\n' + pytest + '\nPY',
            'python -c "import pytest; raise SystemExit(pytest.main([\'tests/test_a.py\']))"',
            'python3 -B - <<PY\nfrom unittest import TestCase\nPY',
            'python3 -B - <<"PY"\nunittest.main()\nPY',
            'python -c \'import pytest; open("tests/test_a.py", "r")\'',
        ):
            with self.subTest(command=command):
                self.assertTrue(is_inline_python_verification(command))
                self.assertTrue(is_verification_command(command))

        for statement in (
            'Path("tests/test_x.py").write_text("new")', 'Path("f").write_bytes(b"new")',
            'open("f", "w")', 'open("f", mode="a")', 'Path("f").open("r+")',
            'Path("f").open(mode="x")', 'os.remove("f")', 'os.unlink("f")',
            'shutil.rmtree("tests")', 'Path("f").unlink()',
        ):
            with self.subTest(statement=statement):
                command = f"python - <<'PY'\nfrom pathlib import Path\nimport pytest\n{statement}\n{run_pytest}\nPY"
                self.assertFalse(is_inline_python_verification(command))
                self.assertFalse(is_verification_command(command))

        for command in (
            'python -c \'print("import pytest") # import pytest\'',
            "python - <<'PY'\nfrom pathlib import Path\nprint(Path('src').exists())\nPY",
            'python -c "import pytest; def"',
            'python -c "import unittest"; touch src.py',
            "python - <<'PY'\nimport unittest\nPY\ntouch src.py\nPY",
            "python - <<'PY'\nimport unittest\nPY ",
        ):
            with self.subTest(command=command):
                self.assertFalse(is_inline_python_verification(command))
                self.assertFalse(is_verification_command(command))

    def test_workspace_temp_environment_verification(self):
        from ascout_policy.info_match import is_verification_command

        runner = 'PYTHONDONTWRITEBYTECODE=1 python -m pytest tests/test_ext_autodoc.py'
        for tempdir in ('$PWD/.sphinx-work-tmp/sphinx', '${TMPDIR}/sphinx'):
            command = f'TMPDIR="$PWD/.sphinx-work-tmp" SPHINX_TEST_TEMPDIR="{tempdir}" {runner}'
            self.assertTrue(is_verification_command(command), command)
        self.assertFalse(is_verification_command('SPHINX_TEST_TEMPDIR="$(pwd)" ' + runner))
        self.assertFalse(is_verification_command('pytest "$TMPDIR/tests"'))
        self.assertFalse(is_readonly_action('bash', {'command': 'SPHINX_TEST_TEMPDIR=./.tmp cat f'}))

    def test_stage_3b_wrapped_verification_and_capability_checks(self):
        from ascout_policy.info_match import is_verification_command, match_verification_calls

        plain = 'HOME="$PWD" TMPDIR="$PWD" python tests/runtests.py suite'
        wrapped = 'cd /workspace/project/tests && python runtests.py suite 2>&1 | tail -15'
        for command in (plain, wrapped):
            self.assertTrue(is_verification_command(command))
        for candidate, authority in ((plain, wrapped), (wrapped, plain)):
            self.assertTrue(match_verification_calls([bash(candidate)], [bash(authority)])['matched'])
        for command in ('pytest >log | tail', 'pytest | tail -15 log', 'pytest | head | tail',
                        'HOME="$OTHER" pytest', 'HOME="$(pwd)" pytest'):
            self.assertFalse(is_verification_command(command), command)
        checks = "sed -n '1,3p' src.py; type apply_patch; command -v python; which pip"
        self.assertTrue(is_readonly_action('bash', {'command': checks}))
        self.assertTrue(is_readonly_action('bash', {'command': 'type apply_patch; command -v python'}))
        self.assertGreater(directional_overlap([bash("sed -n '1,3p' src.py")], [bash(checks)]), 0)

    def test_yield_deduplicates_and_uses_neutral_headers(self):
        policy = runpy.run_path(str(CODING_POLICY / 'decisions.py'))
        outcome = {'tool_calls': [read('base')]}
        entries = [dict(action_id='read', tool_name='read', arguments={'path': 'novel'},
                        status='succeeded', result={'content': 'workspace report'}),
                   dict(action_id='test', tool_name='bash', arguments={'command': 'pytest'},
                        status='failed', result={'content': 'verification report'})]
        candidate = {'speculation_kind': 'model_inference', 'allow_promote': False,
                     'active_tools': [entries[1]], 'yielded_action_ids': []}
        proposal = {'model_options': {'thinking': 'low'}}
        data = {'proposal': proposal, 'outcome': outcome, 'match_context': {
            'candidate': candidate, 'candidate_results': entries}}
        for intent, resolution in (('Salvage', 'preempted'), ('Yield', 'rejected')):
            result = policy['match_proposal'](data, policy_config={}, capabilities={})
            context = {'match': result, 'authority_outcome': outcome, 'candidate': candidate,
                       'candidate_results': entries}
            plan = policy['dispose']({'resolution': resolution, 'context': context},
                                     policy_config={}, capabilities={})
            self.assertEqual(plan['actions'][0]['intent'], intent)
            self.assertEqual({entry['id'] for entry in plan['actions'][0]['results']}, {'read'})
            for entry in plan['actions'][0]['results']:
                self.assertNotIn('read-only', entry['notification'].splitlines()[0])
        candidate['yielded_action_ids'] = ['read']
        plan = policy['dispose']({'resolution': 'rejected', 'context': {
            'authority_outcome': outcome, 'candidate': candidate, 'candidate_results': entries}},
            policy_config={}, capabilities={})
        self.assertEqual(plan['actions'], [{'intent': 'Yield', 'results': []}])

    def test_observable_degradation(self):
        from ascout_policy.degradation import should_stop_degraded

        def completed(action, **kwargs):
            return {**action, 'status': 'succeeded', **kwargs}
        whole = completed(read('src/a.py', limit=10))
        first = completed(read('src/a.py', limit=3))
        second = completed(read('src/a.py', offset=4, limit=3))
        self.assertEqual(should_stop_degraded([whole, first, second]), (True, 'stagnant_progress'))
        self.assertEqual(should_stop_degraded([first, second]), (False, None))
        self.assertEqual(should_stop_degraded([first, second], read('./src/a.py', limit=3)), (True, 'repeated_action'))
        self.assertEqual(should_stop_degraded([whole, whole]), (True, 'repeated_action'))
        self.assertEqual(should_stop_degraded([completed(read('a'), status='failed'),
                                               completed(read('b'), is_error=True)]), (True, 'consecutive_errors'))

    def test_filter_drops_observations_and_keeps_novel_reads_and_searches(self):
        observations = [{'tool_name': 'bash', 'arguments': {'command': command}}
                        for command in ('git status', 'ls', 'git log', 'python --version')]
        novel = [observed(read('extra'), 'output'), observed(bash('rg token src'), 'src/a:1:token')]
        for authority in ([read('same')], [bash('cargo test')]):
            with self.subTest(authority=authority):
                self.assertEqual(filter_novel_readonly(observations + novel, authority), novel)

    def test_unsupported_commands_invalidate_entire_batch(self):
        commands = [
            'cat f > x', 'cat f >> x', 'cat < f', 'cat f 2>&1', 'cat f &', 'cat f || ls',
            'cat f | tee x', 'cat f; touch x', 'cat f\npytest', 'find . -delete', 'find . -exec touch x ;',
            'find . -fprint x', 'sed -ni 2p f', "sed -n '1p' f -i --", "sed -n '1w x' f", "sed -n '1e touch x' f",
            'git diff --output=x', 'git diff --ext-diff', 'git log --output=x', 'git push',
            'rg --pre=script one .', 'grep -f f .', 'cat $(touch x)', 'cat "$VAR"', 'cat "`touch x`"',
            'cat *.py', 'bash -c ls', 'PATH=/tmp cat f', './cat f', 'cat -', 'python -m unittest',
            'npm run build', "'LC_ALL=C' cat f", "rg 'one' f |", 'cat f &&',
        ]
        for command in commands:
            with self.subTest(command=command):
                batch = [read('f'), bash(command)]
                self.assertFalse(extract_info_set(batch).pure_readonly)
                self.compare(batch, [read('./f')], 'mismatch', 0)
        for name in ('write', 'edit', 'unknown'):
            self.assertFalse(extract_info_set([read('f'), {'name': name, 'arguments': {'path': 'f'}}]).pure_readonly)


class CodingPolicyTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.decisions = runpy.run_path(str(CODING_POLICY / 'decisions.py'))

    @staticmethod
    def action(id, name, args, output='', status='succeeded'):
        return {'action_id': id, 'tool_name': name, 'arguments': args, 'status': status,
                'result': {'content': output, **({'is_error': status == 'failed'} if name == 'bash' else {})}}

    def test_compound_sphinx_reads_do_not_count_as_mutations(self):
        for command in (
            "rg -n 'class PropertyDocumenter|def get_class_members|def import_object|class ClassLevelDocumenter' sphinx/ext/autodoc; "
            "rg -n 'def (isclassmethod|isproperty|safe_getattr)' sphinx/util/inspect.py; python -V; ls",
            "git status --short; python --version; rg -n 'class PropertyDocumenter|isproperty|def get_object_members' sphinx/ext/autodoc",
            "rg -n 'class PyProperty|abstractmethod|classmethod' sphinx/domains/python.py; "
            "sed -n '635,680p' sphinx/ext/autosummary/__init__.py; "
            "sed -n '1,110p' tests/test_ext_autodoc_autoproperty.py; "
            "cat tests/roots/test-autodoc/target/properties.py; sed -n '1,80p' CHANGES; "
            "rg -n 'def getdoc|def getmro' sphinx/util/inspect.py; sed -n '1144,1195p' sphinx/ext/autodoc/__init__.py; "
            "rg -n 'autoproperty|py:property' doc/usage/{extensions/autodoc,domains/python}.rst",
        ):
            with self.subTest(command=command):
                args = {'command': command}
                self.assertTrue(is_readonly_action('bash', args), extract_info_set([bash(command)]).reason)
                for status in ('succeeded', 'failed'):
                    entry = self.action('read', 'bash', args, status=status)
                    self.assertFalse(self.decisions['_mutation'](entry, None))

    def test_effect_tracks_workspace_directory_stack(self):
        effect = self.decisions['effect']
        def bash_effect(command):
            return effect({'effect_descriptor': {'tool': 'bash', 'arguments': {'command': command}}},
                          policy_config={}, capabilities={})

        allowed = '( cd .test-tmp/baseline || exit; TMPDIR="$PWD/.." python ../run-tests.py --basetemp "$PWD/../baseline-pytest" ... > ../baseline.log 2>&1 )'
        self.assertEqual(bash_effect(allowed), {'mode': 'allow'})
        self.assertEqual(bash_effect('cd a && cat ../file > ../result'), {'mode': 'allow'})
        self.assertEqual(bash_effect('cd /tmp/ws && ./pytest > .pytest.log 2>&1 && cat .pytest.log'),
                         {'mode': 'allow'})
        self.assertEqual(bash_effect('cd /var/tmp/ws && ./pytest > /dev/null 2>&1'), {'mode': 'allow'})
        self.assertEqual(bash_effect('pytest > /tmp/report.log'), {'mode': 'allow'})
        for command in ('cd .. && cat ../file', 'cd ../outside && ls', 'cd /tmp/ws/../secret && ls',
                        'cd sub && cat ../../secret', 'pytest > ../report.log',
                        'cd /tmp/ws && cat ../secret > out.log'):
            with self.subTest(command=command):
                self.assertEqual(bash_effect(command), {'mode': 'deny', 'reason': 'outside_workspace_boundary'})
        self.assertEqual(bash_effect('cd "$TARGET" && cat ../file'),
                         {'mode': 'deny', 'reason': 'outside_workspace_boundary'})

    def test_precheck_prediction_requires_local_fake_capability_to_provide_command(self):
        class Fake:
            def __init__(self, reply):
                self.reply = reply
                self.calls = []

            def model_complete(self, request):
                self.calls.append(request)
                if self.reply is None:
                    raise PermissionError('fixture model unavailable')
                return {'text': self.reply}

        def predict(history, fake, *, early_modify=True, **process):
            return self.decisions['predict']({'history': history, 'chance_context': {'kind': 'model_inference'},
                                              'process_context': process},
                                             policy_config={'speculate_early_modify': early_modify}, capabilities=fake)

        edit = self.action('edit', 'edit', {'path': 'src.py'})
        baseline = self.action('baseline', 'bash', {'command': 'pytest tests'}, '1 passed')
        fake = Fake('"pytest tests/test_a.py -k smoke"')
        result = predict([edit], fake)['proposals'][0]
        self.assertEqual(result['payload']['tool_calls'][0], bash('pytest tests/test_a.py -k smoke'))
        self.assertIs(result['provenance']['extra']['code_modified_by_fast_model'], False)
        self.assertEqual(len(fake.calls), 1)
        self.assertIn('src.py', fake.calls[0]['prompt'])
        command = "printf '%s' '" + 'x' * 900 + "' > src.py"
        output = 'a' * 1000 + 'output end'
        shell_edit = self.action('shell-edit', 'bash', {'command': command, 'timeout': 7}, output)
        reads = [self.action(str(i), 'bash', {'command': 'cat src.py'}, 'readonly') for i in range(14)]
        fake = Fake('{"simple_remaining":true}')
        intent = {'role': 'assistant', 'content': [{'type': 'text', 'text': 'Adjust a second file.'}]}
        self.assertTrue(predict([dict(edit), baseline, shell_edit, intent, *reads, edit], fake, early_modify=False)['abstain'])
        self.assertNotIn('timeout_ms', fake.calls[0])
        instructions, context = fake.calls[0]['prompt'].rsplit('\n', 1)
        self.assertNotIn('simple_remaining', instructions)
        self.assertEqual(json.loads(context)['events'], [
            {'kind': 'mutation', 'tool': 'bash', 'status': 'succeeded', 'arguments': shell_edit['arguments'], 'output': output},
            {'kind': 'assistant_text', 'text': 'Adjust a second file.'},
            {'kind': 'mutation', 'tool': 'edit', 'status': 'succeeded', 'arguments': edit['arguments'], 'output': ''},
        ])
        result = predict([edit], Fake('"pytest tests"'), is_authority=True, runtime_backends=['filesystem'])
        self.assertNotIn('model', result['proposals'][-1])
        self.assertEqual(result['proposals'][-1]['provenance']['label'], 'baseline_verification')
        self.assertEqual(result['proposals'][0]['payload']['tool_calls'], [bash('pytest tests')])
        many_edits = [self.action(str(i), 'write', {'path': f'src{i}.py'}) for i in range(6)]
        for history in ([edit], many_edits, [baseline, edit]):
            fake = Fake('{"simple_remaining":true}')
            self.assertEqual(predict(history, fake)['generation'], 'batch')
            self.assertEqual(len(fake.calls), 1)
            self.assertEqual(predict(history, Fake('null'))['reason'], 'verification_not_ready')
        for no_prediction in (None, 'null', 'pytest tests', '"ls"'):
            self.assertEqual(predict([baseline, edit], Fake(no_prediction))['reason'], 'verification_not_ready')
        for available in (True, False):
            result = self.decisions['predict']({
                'history': [edit], 'chance_context': {'kind': 'bash', 'arguments': {'command': 'pytest tests'}},
                'process_context': {'is_authority': available, 'runtime_backends': ['filesystem']}},
                policy_config={}, capabilities=Fake(None))
            self.assertEqual(any(p.get('environment_base') == 'initial' for p in result.get('proposals', [])), available)
        self.assertEqual(predict([edit], Fake(None))['reason'], 'verification_not_ready')
        fake = Fake('"pytest"')
        self.assertTrue(predict([edit], fake, authority_active_tools=[baseline])['abstain'])
        self.assertEqual(fake.calls, [])

    def test_precheck_extent_and_missed_results(self):
        command = 'pytest tests'
        proposal = {'provenance': {'label': 'active_post_edit_test'}, 'payload': {'tool_calls': [bash(command)]}}
        passed = {**self.action('test', 'bash', {'command': command}, '1 passed'), 'started_at_ms': 10}
        failed = {**passed, 'status': 'failed', 'result': {
            'content': 'DIAGNOSTIC HEAD\n' + 'x' * 16000 + '\nFAILED tests/test_a.py\n1 failed\nDIAGNOSTIC TAIL'}}
        invocation = {**failed, 'result': {'content': 'pytest: command not found', 'exit_code': 127}}
        false_pass = {**passed, 'result': {'content': '1 failed'}}

        def extent(entry, steps):
            return self.decisions['extent']({'process_state': {'steps_completed': steps, 'phase': 'model_inference',
                'semantic_facts': {'prediction_kind': 'predicted_tool_calls', 'proposal_provenance': {'label': 'active_post_edit_test'}},
                'result_facts': {'completed_tools': [entry]}}}, policy_config={}, capabilities={})

        self.assertEqual(extent(passed, 1), 'stop')
        self.assertEqual(extent(passed, 2), 'stop')
        for entry in (failed, invocation, false_pass):
            self.assertEqual(extent(entry, 1), 'stop')

        def dispose(entry, history=None, yielded=None):
            return self.decisions['dispose']({'resolution': 'rejected', 'context': {
                'candidate_proposal': proposal, 'candidate_results': [entry],
                'authority_outcome': {'tool_calls': [bash('git diff')]}, 'authority_history': history or [],
                'candidate': {'speculation_kind': 'model_inference', 'yielded_action_ids': yielded or []},
            }}, policy_config={}, capabilities={})['actions']

        discard = [{'intent': 'Discard'}]
        self.assertEqual(dispose(passed), discard)
        self.assertEqual(dispose(invocation), discard)
        self.assertEqual(dispose(failed, [{'tool_name': 'edit', 'status': 'succeeded',
                                          'arguments': {'path': 'src.py'}, 'timestamp_ms': 20}]), discard)
        self.assertEqual(dispose(failed, yielded=['test']), discard)
        self.assertEqual(dispose(failed), discard)

    def test_mutation_uses_conservative_bash_classification(self):
        action = self.action
        for command in ('cat src.py', 'git diff', 'pytest tests > test.log; tail test.log'):
            self.assertFalse(self.decisions['_mutation'](action('bash', 'bash', {'command': command}), None))
        for path in ('./.test-tmp/file', '/tmp/sphinx/file'):
            for tool_name in ('edit', 'write'):
                self.assertFalse(self.decisions['_mutation'](action('scratch', tool_name, {'path': path}), None))
        for command in ('ls > output 2>/dev/null', 'mkdir -p .scratch', 'python -c "print(1)"',
                        'cat > .scratch/../src.py', 'rm /tmp/a src.py', 'cat > .scratch.txt'):
            for status in ('succeeded', 'failed'):
                self.assertTrue(self.decisions['_mutation'](action('bash', 'bash', {'command': command}, status=status), None))

    def test_baseline_spec_is_independent_of_verification_command(self):
        plain = 'pytest tests/test_a.py'
        noisy = f'TMPDIR="$PWD/.test-tmp" {plain} --basetemp=.test-tmp/pytest'
        logged = f'{noisy} > .test-tmp/r.log 2>&1; tail .test-tmp/r.log'
        preserving = logged.replace('; tail', '; rc=$?; tail') + '; exit "$rc"'

        class Fake:
            def model_complete(self, request):
                self.prompt = request['prompt']
                return {'text': json.dumps(logged)}

        edit = self.action('edit', 'edit', {'path': 'src.py'})
        history = self.action('baseline', 'bash', {'command': preserving})
        process = {'is_authority': True, 'runtime_backends': ['filesystem']}
        result = self.decisions['predict'](
            {'history': [edit], 'chance_context': {'kind': 'bash', 'arguments': {'command': logged}},
             'process_context': process}, policy_config={}, capabilities={})
        expected = result['proposals'][-1]
        self.assertEqual(expected['provenance']['extra']['max_steps'], 4)
        self.assertNotIn(plain, expected['candidate_guidance'])
        data = {'history': [history, edit], 'chance_context': {'kind': 'model_inference'}, 'process_context': process}
        result = self.decisions['predict_from_history'](data, policy_config={}, capabilities={})
        self.assertEqual(result['proposals'][0]['payload']['tool_calls'], [bash(preserving)])
        self.assertEqual(result['proposals'][-1], expected)
        fake = Fake()
        result = self.decisions['predict'](data, policy_config={}, capabilities=fake)
        self.assertEqual(json.loads(fake.prompt.rsplit('\n', 1)[-1])['known_check'], preserving)
        self.assertIn('Prefer covering the relevant modified or affected test files or modules', fake.prompt)
        self.assertNotIn('without log-file redirects', fake.prompt)
        self.assertEqual(result['proposals'][0]['payload']['tool_calls'], [bash(logged)])
        self.assertEqual(result['proposals'][-1], expected)
        history['arguments']['command'] = logged
        self.assertEqual(self.decisions['predict_from_history'](data, policy_config={}, capabilities={})
                         ['proposals'][0]['payload']['tool_calls'], [bash(logged)])

    def test_baseline_extent_waits_for_completed_verification(self):
        def extent(code, command='pytest tests', steps=1):
            entry = self.action('baseline', 'bash', {'command': command})
            entry['result']['exit_code'] = code
            entry['status'] = 'failed' if code else 'succeeded'
            return self.decisions['extent']({'process_state': {'steps_completed': steps,
                'phase': 'model_inference', 'semantic_facts': {'proposal_provenance': {'label': 'baseline_verification', 'extra': {'max_steps': 4}}},
                'result_facts': {'completed_tools': [entry]}}}, policy_config={}, capabilities={})

        self.assertEqual(extent(2), 'continue')
        self.assertEqual(extent(0, 'pytest tests | tail -60'), 'continue')
        self.assertEqual(extent(0), 'stop')
        self.assertEqual(extent(1), 'stop')
        self.assertEqual(extent(2, steps=4), 'stop')

    def test_dispose_uses_own_bash_observations_as_history(self):
        def shell(id, command, started, finished):
            entry = self.action(id, 'bash', {'command': command}, '1 passed')
            entry['result']['exit_code'] = 0
            return {**entry, 'started_at_ms': started, 'timestamp_ms': finished}

        edit = shell('apply', 'git apply fix.patch', 19, 20)
        old = shell('old-check', 'pytest tests', 10, 15)
        verification = shell('candidate-check', 'pytest tests', 21, 25)
        stale = {**verification, 'action_id': 'stale', 'started_at_ms': 18}
        reference = {**verification, 'source_branch_id': 'sibling'}
        own_read = {**self.action('old-read', 'read', {'path': 'f'}, 'old text'),
                    'started_at_ms': 12, 'timestamp_ms': 13}
        candidate_read = self.action('candidate-read', 'read', {'path': 'f'}, 'new text')
        candidate = {'speculation_kind': 'model_inference'}
        context = {'candidate': candidate, 'workspace': '/ws', 'authority_history': [],
                   'authority_outcome': {'tool_calls': []},
                   'authority_observations': [edit, own_read, old, reference],
                   'candidate_results': [verification, stale, candidate_read]}

        def result_ids(dispose_context):
            disposition = self.decisions['dispose']({'resolution': 'rejected', 'context': dispose_context},
                                                    policy_config={}, capabilities={})
            return [result['id'] for result in disposition['actions'][0]['results']]

        self.assertCountEqual(result_ids(context), ['candidate-check', 'candidate-read'])
        legacy = {key: value for key, value in context.items() if key != 'authority_observations'}
        legacy['authority_history'] = [own_read, old, edit]
        self.assertCountEqual(result_ids(legacy), ['candidate-check', 'candidate-read'])
        context['authority_observations'].insert(0, {**verification, 'action_id': 'own-check'})
        self.assertEqual(result_ids(context), ['candidate-read'])

    def test_readonly_conflicts_use_full_current_authority_observations(self):
        action = self.action
        candidate = action('candidate', 'read', {'path': 'f'}, 'candidate text')
        old = {**action('old', 'read', {'path': 'f'}, 'old authority text'), 'started_at_ms': 10}
        edit = {**action('edit', 'write', {'path': 'f'}), 'timestamp_ms': 20}
        current = {**old, 'action_id': 'current', 'started_at_ms': 30}
        context = {'candidate': {'speculation_kind': 'model_inference'}, 'candidate_results': [candidate],
                   'authority_history': [old, edit], 'authority_observations': [old]}

        def results():
            return self.decisions['dispose']({'resolution': 'rejected', 'context': {
                **context, 'authority_outcome': {'tool_calls': []}}}, policy_config={},
                capabilities={})['actions'][0]['results']

        self.assertEqual([result['id'] for result in results()], ['candidate'])
        context['authority_observations'].append(current)
        self.assertEqual(results(), [])
        context.pop('authority_observations')
        context['authority_history'].append(current)
        self.assertEqual([result['id'] for result in results()], ['candidate'])
        context['candidate_results'].insert(0, edit)
        self.assertEqual(results(), [])

    def test_explore_candidate_guidance_is_optional_and_stage_specific(self):
        data = {'chance_context': {'kind': 'model_inference'}}
        config = {'candidate_model': 'fast/model'}
        for predict in ('predict', 'predict_from_history'):
            decision = self.decisions[predict]
            original = decision(data, policy_config=config, capabilities={})
            self.assertEqual(original['generation'], 'batch')
            self.assertNotIn('candidate_guidance', original['proposals'][0])
            guided = {**config, 'explore_candidate_guidance': 'Inspect unread files.'}
            self.assertEqual(decision(data, policy_config=guided, capabilities={}),
                             {**original, 'proposals': [{**original['proposals'][0], 'candidate_guidance': 'Inspect unread files.'}]})
            verify = {'chance_context': {'kind': 'bash', 'arguments': {'command': 'pytest tests'}}}
            self.assertEqual(decision(verify, policy_config=guided, capabilities={}),
                             decision(verify, policy_config=config, capabilities={}))

    def test_reference_batch_limit_counts_truncated_notifications(self):
        entries = [self.action(str(i), 'read', {'path': f'src/{i}.py'}, 'x' * 15000) for i in range(3)]
        safe_results = self.decisions['_safe_results']
        uncapped = safe_results(entries, {'max_batch_chars': 0}, set())
        lengths = [len(r['notification']) for r in uncapped]
        self.assertTrue(all(0 < length <= 12000 for length in lengths))
        first_two = sum(lengths[:2])
        for limit, count in ((None, 3), (0, 3), (1, 1), (first_two - 1, 1), (first_two, 2)):
            self.assertEqual(safe_results(entries, {'max_batch_chars': limit}, set()), uncapped[:count])
        self.assertEqual(safe_results(entries, {}, set()),
                         safe_results(entries, {'max_batch_chars': 24000}, set()))

    def test_large_readonly_notifications_keep_head_and_tail(self):
        def notice(size, config):
            entry = self.action('read', 'read', {'path': 'src/a.py'}, 'HEAD\n' + 'x' * size + '\nTAIL')
            return self.decisions['_safe_results']([entry], config, set())[0]['notification']

        full = notice(15000, {'max_notification_chars': None})
        for config, limit in (({}, 12000), ({'max_notification_chars': 100}, 100)):
            result = notice(15000, config)
            self.assertLessEqual(len(result), limit)
            head, _, rest = result.partition('\n... [truncated ')
            omitted, marker, tail = rest.partition(' chars] ...\n')
            self.assertTrue(marker)
            self.assertEqual(int(omitted), len(full) - len(head) - len(tail))
            self.assertTrue(full.startswith(head))
            self.assertTrue(full.endswith(tail))
            self.assertTrue(tail.endswith('\nTAIL'))
        self.assertEqual(notice(9500, {}), notice(9500, {'max_notification_chars': None}))
        self.assertLessEqual(len(notice(15000, {'max_notification_chars': 8})), 8)

    def test_failed_or_delivered_verification_covers_unchanged_files(self):
        action = self.action
        baseline = action('baseline', 'bash', {'command': 'pytest tests'}, '1 passed')
        edit = {**action('edit', 'edit', {'path': 'src.py'}), 'timestamp_ms': 50}
        failed = action('failed', 'bash', {'command': 'pytest tests'}, 'AssertionError: expected value\n1 failed', 'failed')
        notice = {'role': 'custom', 'custom_type': 'notification', 'content':
                  'Accepted result: Additional message for reference: bash pytest tests\n1 failed'}
        debug = action('rg', 'bash', {'command': 'rg broken src.py'})

        def predict(history, chance=None, process=None, delivered=()):
            return self.decisions['predict']({'history': history, 'chance_context': chance or {'kind': 'model_inference'},
                                              'process_context': process or {}, 'policy_state': {'delivered_results': delivered}}, policy_config={}, capabilities={})

        delivered = {**failed, 'exit_code': 1, 'started_at_ms': 60, 'timestamp_ms': 70}
        self.assertEqual(predict([baseline, edit, notice, debug])['reason'], 'verification_not_ready')
        self.assertEqual(predict([baseline, edit, notice, debug], delivered=[delivered]).get('generation'), 'batch')
        self.assertEqual(predict([baseline, {**edit, 'timestamp_ms': 80}, debug], delivered=[delivered])['reason'],
                         'verification_not_ready')
        for verification in (failed,):
            history = [baseline, edit, verification, debug]
            self.assertEqual(predict(history).get('generation'), 'batch')
            self.assertEqual(predict(history + [edit])['reason'], 'verification_not_ready')
            self.assertEqual(predict(history + [edit], {'kind': 'bash', 'arguments': failed['arguments']})
                             ['proposals'][0]['provenance']['extra']['phase'], 'post_edit')
            context = {'candidate': {'speculation_kind': 'model_inference'}, 'candidate_results': [failed],
                       'authority_history': history}
            data = {'proposal': {'provenance': {'label': 'active_post_edit_test'}},
                    'outcome': {'tool_calls': [read('src.py')]}, 'match_context': context}
            self.assertEqual(self.decisions['match_proposal'](data, policy_config={}, capabilities={})['verdict'], 'incompatible')
            context['authority_history'] = history + [edit]
            self.assertEqual(self.decisions['match_proposal'](data, policy_config={}, capabilities={})['verdict'], 'incompatible')
        for invalid in ({**failed, 'result': {'exit_code': 127, 'content': 'pytest: command not found'}},
                        {**failed, 'started_at_ms': 40, 'timestamp_ms': 60},
                        {**notice, 'role': 'assistant'}):
            self.assertEqual(predict([baseline, edit, invalid, debug])['reason'], 'verification_not_ready')
            self.assertEqual(predict([baseline, edit, invalid, edit])['reason'], 'verification_not_ready')
        live = {'proposal_provenance': {'label': 'active_post_edit_test'}}
        self.assertTrue(predict([baseline, edit], process={'active_branches': [live]})['abstain'])

    def test_compound_verification_supplies_history_but_keeps_possible_mutation(self):
        check = 'pytest tests > result.log; rg FAILED result.log | tail -25'
        history = self.decisions['_history_verifications']
        cwd = '/workspace'
        for prefix in ('patch -p1 < fix.diff; ', 'patch -p1 < fix.diff && ',
                       "python - <<'PY'\nprint('setup')\nPY\n"):
            entry = self.action('compound', 'bash', {'command': prefix + check})
            self.assertEqual([item['arguments']['command'] for item in history(entry, cwd)], [check])
            self.assertEqual(self.decisions['_detect_stage']([entry], {'kind': 'model_inference'}, 2, cwd),
                             ('modify_ready', check, True))
            for code in (2, 3, 4, 5, 127):
                self.assertEqual(list(history({**entry, 'result': {'exit_code': code}}, cwd)), [])
        outside = self.action('outside', 'bash', {'command': 'echo setup; cd /tmp && pytest'})
        self.assertEqual(list(history(outside, cwd)), [])

    def test_model_candidate_suppresses_pre_mutation_verification(self):
        def check(id, command, output, status='succeeded', started=60):
            return {**self.action(id, 'bash', {'command': command}, output, status),
                    'started_at_ms': started, 'timestamp_ms': 70}

        edit = {**self.action('edit', 'edit', {'path': 'src.py'}), 'timestamp_ms': 50}
        passed = check('pass', 'pytest tests', '4 passed')
        failed = check('fail', 'pytest tests/unit', 'AssertionError: wrong value\n1 failed', 'failed')
        repeated = check('repeat', 'python3 -m pytest tests/unit', 'AssertionError: wrong value\n2 failed', 'failed')
        stale = check('stale', 'pytest tests/stale', '1 passed', started=40)
        comparison = check('baseline', 'cd .task-tmp/baseline && pytest', '1 passed')
        invocation = check('invocation', 'pytest tests/bad', 'pytest: command not found', 'failed')
        branch = {'speculation_kind': 'model_inference'}
        context = {'candidate': branch, 'candidate_proposal': {'model_options': {'model': 'fixture/fast'}},
                   'authority_history': [edit], 'authority_outcome': {'tool_calls': []},
                   'candidate_results': [stale, comparison, invocation, passed, failed, repeated, edit,
                                         check('after', 'pytest tests/after', 'AssertionError: wrong value\n1 failed', 'failed')]}

        def dispose(resolution):
            return self.decisions['dispose']({'resolution': resolution, 'context': context},
                                            policy_config={}, capabilities={})['actions']

        self.assertEqual(dispose('rejected'), [{'intent': 'Yield', 'results': []}])
        self.assertEqual(dispose('preempted'), [{'intent': 'Discard'}])

    def test_verify_extent_allows_only_missing_post_edit_verification(self):
        state = {'steps_completed': 1, 'phase': 'tool_execution', 'semantic_facts': {
            'speculation_kind': 'tool_execution', 'next_action': bash('pytest')}}
        mutation = {'tool_name': 'edit', 'arguments': {'path': 'src.py'}, 'status': 'succeeded'}
        passed = {'tool_name': 'bash', 'arguments': {'command': 'pytest'}, 'status': 'succeeded',
                  'result': {'exit_code': 0, 'content': 'ImportError'}}
        for entries, expected in (([], 'stop'), ([mutation], 'continue'),
                                  ([mutation, passed], 'stop'), ([passed, mutation], 'continue')):
            state['result_facts'] = {'completed_tools': entries}
            self.assertEqual(self.decisions['extent']({'process_state': state}, policy_config={}, capabilities={}), expected)
        state['semantic_facts']['allow_promote'] = False
        self.assertEqual(self.decisions['extent']({'process_state': state}, policy_config={}, capabilities={}), 'continue')
        state['phase'] = 'model_inference'
        self.assertEqual(self.decisions['extent']({'process_state': state}, policy_config={}, capabilities={}), 'stop')

    def test_fast_write_salvages_only_results_from_before_edits(self):
        def action(id, name, args, output='', status='succeeded'):
            return {'action_id': id, 'tool_name': name, 'arguments': args, 'status': status,
                    'result': {'content': output}}

        read_action = action('read', 'read', {'path': 'other.py'}, 'useful diagnostic')
        first = {**action('write', 'write', {'path': 'src.py', 'content': 'before = 1'}), 'timestamp_ms': 10}
        latest = action('edit', 'edit', {'path': './src.py', 'edits': [{'oldText': 'before', 'newText': 'after'}]})
        passed = action('pass', 'bash', {'command': 'pytest'}, '3 passed')
        bad_invocation = action('bad', 'bash', {'command': 'pytest'}, 'ImportError')
        failed_edit = action('failed-edit', 'edit', {'path': 'src.py'}, status='failed')
        outside_test = action('outside-test', 'bash', {'command': 'cd /tmp && pytest'}, '3 passed')
        outside_edit = action('outside-edit', 'write', {'path': '/tmp/app.py', 'content': 'x'})
        base = {'workspace': '/workspace', 'candidate_proposal': {'model_options': {'model': 'local/fast'}},
                'candidate': {'speculation_kind': 'model_inference'}}

        def dispose(resolution, entries, candidate=None):
            context = {**base, 'candidate_results': [read_action, *entries]}
            if candidate:
                context['candidate'] = {**base['candidate'], **candidate}
            return self.decisions['dispose']({'resolution': resolution, 'context': context}, policy_config={}, capabilities={})['actions']

        bash_edit = action('bash-edit', 'bash', {'command': "printf '%s' new > other.py"})
        for entries in ([first], [first, passed, latest], [first, bad_invocation],
                        [first, bash_edit, passed],
                        [first, failed_edit, passed], [first, outside_test],
                        [first, {**passed, 'started_at_ms': 9, 'timestamp_ms': 11}]):
            with self.subTest(entries=entries):
                self.assertEqual([r['id'] for r in dispose('accepted', entries)[0]['results']], ['read'])
        outside_results = dispose('accepted', [outside_edit, passed])[0]['results']
        self.assertEqual([r['id'] for r in outside_results], ['read'])
        self.assertTrue(all(r['files'] == [] for r in outside_results))
        for resolution in ('accepted', 'extent_reached'):
            actions = dispose(resolution, [first, latest, passed], {'allow_promote': resolution == 'accepted'})
            self.assertEqual([item['intent'] for item in actions], ['Salvage'] + (['Discard'] if resolution != 'accepted' else []))
            readonly, = actions[0]['results']
            self.assertEqual((readonly['id'], readonly['files']), ('read', []))
        self.assertEqual(dispose('rejected', [first, latest, passed])[0]['results'][0]['id'], 'read')

    def test_modified_fixture_assertions_are_only_reference_output(self):
        command = "python -m pytest tests/test_fixture.py -q 2>&1 | grep -E '^E ' | head -40"
        edit = {'path': 'package.py', 'edits': [{'oldText': 'old\n', 'newText': 'new\n'}]}
        entries = [{'tool_name': 'edit', 'arguments': edit, 'action_id': 'source-edit',
                    'status': 'failed', 'content': 'No exact replacement was found.'},
                   observed(bash("cat > tests/roots/fixture.py <<'EOF'\nfixture\nEOF"), '',
                            action_id='fixture-edit', status='succeeded'),
                   observed(bash("cat >> tests/test_fixture.py <<'EOF'\nassert expected\nEOF"), '',
                            action_id='test-edit', status='succeeded'),
                   observed(bash(command), 'E       AssertionError\nE         At index 3 diff: available != expected',
                            action_id='experiment', status='succeeded', exit_code=0,
                            subcommands=[{'command': command.split(' | ', 1)[0], 'pipestatus': [1, 0, 0]}]),
                   observed(bash('pytest tests/test_fixture.py -k missing'), 'no tests ran in 0.01s',
                            action_id='empty', status='failed', exit_code=5)]
        props = {'candidate': {'allow_promote': False, 'speculation_kind': 'model_inference',
                               'pairing': {'branch_id': 'candidate-7'}}, 'candidate_results': entries}
        match = self.decisions['match_proposal']({'proposal': {}, 'outcome': {}, 'match_context': props},
                                                 policy_config={}, capabilities={})
        self.assertEqual(match['verdict'], 'indeterminate')
        report, = self.decisions['dispose']({'resolution': 'rejected', 'context': {
            'candidate': props['candidate'], 'candidate_results': entries}},
            policy_config={}, capabilities={})['actions'][0]['results']
        self.assertEqual((report['id'], report['files']), ('experiment', []))
        import json
        expected = f"Reference\nCommand:\nedit\n{json.dumps(edit, indent=2)}\nOutput:\n{entries[0]['content']}\n\n"
        expected += '\n\n'.join(f"Command:\n{entry['arguments']['command']}\nOutput:\n{entry['content']}"
                                for entry in entries[1:4])
        self.assertEqual(report['notification'], expected)
        legacy = 'Additional message for reference: bash pytest tests/test_fixture.py [source: candidate-7, action: legacy]'
        verification = self.decisions['_history_verifications']
        notice = {'role': 'custom', 'custom_type': 'notification'}
        self.assertEqual(list(verification({**notice, 'content': legacy}, None)), [])
        self.assertEqual(list(verification({**notice, 'content': expected + '\n' + legacy}, None)), [])
        delivered = {**entries[3], 'source_branch_id': 'candidate-7', 'notification': expected}
        for branch_id, yielded in [('candidate-7', ['experiment']), ('candidate-8', [])]:
            context = {**props, 'authority_observations': [delivered],
                       'candidate': {**props['candidate'], 'pairing': {'branch_id': branch_id},
                                     'yielded_action_ids': yielded}}
            again = self.decisions['dispose']({'resolution': 'rejected', 'context': context},
                                              policy_config={}, capabilities={})
            self.assertFalse(again['actions'][0].get('results'))

    def test_verification_coverage_uses_the_latest_check_before_the_edit(self):
        def action(action_id, command, started):
            return observed(bash(command), '', action_id=action_id, status='succeeded',
                            started_at_ms=started, timestamp_ms=started + 1, exit_code=0)

        broad = action('broad', 'pytest tests', 10)
        focused = action('focused', 'pytest tests/test_a.py::test_one', 12)
        django = action('django', 'python tests/runtests.py auth', 14)
        edit = observed({'name': 'edit', 'arguments': {'path': 'src.py'}}, '',
                        action_id='edit', status='succeeded', timestamp_ms=20)
        for policy in ('coding', 'coding-specagent'):
            unverified = runpy.run_path(str(ROOT / 'assets/policy' / policy / 'decisions.py'))['_authority_has_unverified_edits']
            with self.subTest(policy=policy):
                self.assertFalse(unverified([broad, focused, edit, {**focused, 'started_at_ms': 21}], '/workspace'))
                self.assertTrue(unverified([broad, edit, {**focused, 'started_at_ms': 21}], '/workspace'))
                self.assertTrue(unverified([broad, focused, django, edit, {**broad, 'started_at_ms': 21}], '/workspace'))
                self.assertFalse(unverified([broad, focused, django, edit, {**django, 'started_at_ms': 21}], '/workspace'))
                self.assertTrue(unverified([edit, {**django, 'started_at_ms': 19}], '/workspace'))

    def test_both_policies_bet_on_the_same_outcomes_for_all_edits(self):
        check = {'kind': 'tool_execution', 'name': 'bash', 'arguments': {'command': 'pytest tests'}}
        for policy in ('coding', 'coding-specagent'):
            predict = runpy.run_path(str(ROOT / 'assets/policy' / policy / 'decisions.py'))['predict']
            for path in ('src.py', 'tests/test_src.py', '/tmp/scratch.py', None):
                history = [self.action('edit', 'write', {'path': path})] if path else []
                for adaptive in (True, False):
                    with self.subTest(policy=policy, path=path, adaptive=adaptive):
                        result = predict({'chance_context': check, 'history': history}, capabilities={},
                                         policy_config={'adaptive_dual_tool_speculation': adaptive})
                        outcomes = [p['payload']['isError'] for p in result['proposals']]
                        self.assertEqual(outcomes, [False, True] if adaptive and path in ('src.py', 'tests/test_src.py') else [False])

    def test_both_policies_use_verification_exit_codes_for_experiments(self):
        edit = observed({'name': 'write', 'arguments': {'path': 'tests/fixture.py'}}, '',
                        action_id='edit', status='succeeded', timestamp_ms=20)
        for policy in ('coding', 'coding-specagent'):
            decisions = runpy.run_path(str(ROOT / 'assets/policy' / policy / 'decisions.py'))
            for command in ('pytest tests', 'python -m unittest discover', 'python tests/runtests.py auth',
                            'bin/test sympy/core/tests', 'python -B bin/test sympy/core/tests'):
                for code in (0, 1, 2, 5, 127, None):
                    with self.subTest(policy=policy, command=command, code=code):
                        check = observed(bash(command), 'test runner output', action_id='check',
                                         status='failed' if code else 'succeeded', started_at_ms=21,
                                         timestamp_ms=30, result={'details': {'exitCode': code}})
                        report, _ = decisions['_fixture_experiment']([edit, check], {}, [], '/workspace')
                        self.assertEqual(report and report['id'], 'check' if code == 1 else None)
                        if code == 1:
                            self.assertIn(f'Command:\n{command}\n', report['notification'])
                            self.assertIsNone(decisions['_fixture_experiment']([check], {}, [], '/workspace')[0])

    def test_admit_readonly_handoff_uses_runtime_tool_summaries(self):
        admit = runpy.run_path(str(ROOT / 'assets/policy/coding-specagent/decisions.py'))['admit_readonly_handoff']
        model = {'kind': 'model_inference', 'name': 'model', 'status': 'succeeded', 'is_error': False}
        summary = {'kind': 'tool_execution', 'name': 'bash', 'tool_name': 'bash',
                   'status': 'succeeded', 'is_error': False, 'arguments': {'command': 'cat value.txt'}}
        state = {'is_candidate': False, 'steps_completed': 1, 'recent_actions': [model, summary],
                 'tool_counts': {'bash': {'succeeded': 1, 'failed': 0}}}

        def allowed(**overrides):
            return admit({'state': {**state, **overrides}}, policy_config={}, capabilities={})

        self.assertTrue(allowed())
        self.assertTrue(allowed(recent_actions=[model, {k: v for k, v in summary.items() if k != 'tool_name'}]))
        self.assertFalse(allowed(recent_actions=[model]))
        self.assertFalse(allowed(recent_actions=[model, {**summary, 'arguments': {'command': 'cat value.txt > copy'}}]))
        self.assertFalse(allowed(tool_counts={**state['tool_counts'], 'write': {'succeeded': 1, 'failed': 0}}))
        self.assertFalse(allowed(steps_completed=0))
        self.assertFalse(allowed(is_candidate=True))

    def test_readonly_handoff_only_promotes_at_a_readonly_boundary(self):
        decisions = runpy.run_path(str(ROOT / 'assets/policy/coding-specagent/decisions.py'))
        results = [observed(read('src.py'), 'source', action_kind='tool_execution', status='succeeded')]
        for status, expected_verdict, expected_intent in (
            ('finished', 'incompatible', 'Discard'),
            ({'blocked': 'extent_reached'}, 'compatible', 'Promote'),
            ({'blocked': 'effect_gate'}, 'compatible', 'Promote'),
        ):
            with self.subTest(status=status):
                match = decisions['match_readonly_handoff']({'match_context': {
                    'candidate': {'branch': {'status': status}},
                    'candidate_results': results,
                }}, policy_config={}, capabilities={})
                self.assertEqual(match['verdict'], expected_verdict)

                # Mirror the controller's match-to-dispose resolution for promotable candidates.
                resolution = 'accepted' if match['verdict'] == 'compatible' else 'rejected'
                disposition = decisions['dispose_readonly_handoff']({'resolution': resolution},
                                                                    policy_config={}, capabilities={})
                self.assertEqual([action['intent'] for action in disposition['actions']], [expected_intent])

    def test_verification_batch_reuse_requires_a_literal_command_and_stable_authority(self):
        reuse = self.decisions['_batch_tool_reuse']
        candidate = {'tool_reuse_eligible': True}
        authority = {'completed_tools_since_fork': [{'tool_name': 'read'}]}

        def pair(command, base=authority, capabilities=None, code=1):
            call = bash(command)
            actions = [observed(call, '', action_id='check', status='failed',
                                result={'exit_code': code, 'is_error': True})]
            calls = [{**call, 'id': 'target'}, {**read('file'), 'id': 'read'}]
            return reuse(calls, actions, candidate, base, '/workspace', capabilities or {})[0]

        for command in ('pytest tests/test_a.py', 'python tests/runtests.py auth', 'bin/test sympy/core/tests'):
            self.assertEqual(pair(command)['scopes'], ['workspace', 'tmp'])
        for command in ('python tests/runtests.py auth > test.log', 'python tests/runtests.py $TARGET',
                        'cd tests && python runtests.py auth', 'python tests/runtests.py auth; touch file',
                        'pytest tests/*.py', 'python tests/runtests.py auth | head'):
            self.assertIsNone(pair(command), command)
        command = 'python tests/runtests.py auth'
        self.assertIsNone(pair(command, {'completed_tools_since_fork': [{'tool_name': 'write'}]}))
        self.assertIsNone(pair(command, {**authority, 'active_tools': [{'tool_name': 'write'}]}))
        self.assertIsNone(pair(command, capabilities={'filesystem_passthrough': True}))
        self.assertIsNone(pair(command, code=2))

    def test_post_edit_verification_waits_for_and_reuses_one_call_in_a_readonly_batch(self):
        predicted = bash('python -m pytest -q --disable-warnings tests/test_ext_autodoc*.py')
        target = {**bash('python -m pytest tests/test_ext_autodoc_private_members.py::test_foo --disable-warnings -q'), 'id': 'requested'}
        diff = {**bash('git diff --check'), 'id': 'diff'}
        edit = {'name': 'edit', 'arguments': {'path': 'src.py'}, 'id': 'edit'}
        write = {'name': 'write', 'arguments': {'path': 'src.py', 'content': ''}, 'id': 'write'}
        shell_write = {**bash('touch src.py'), 'id': 'touch'}
        authority = {'completed_tools_since_fork': []}

        def match(calls, code=None, *, source=predicted, base=authority, capabilities=None, proactive=True):
            proposal = {'provenance': {'label': 'active_post_edit_test'} if proactive else {},
                        'payload': {'tool_calls': [source], 'content': [source]}}
            action = observed(source, '', action_id='check', started_at_ms=10,
                              status='running' if code is None else 'failed' if code else 'succeeded',
                              result={'exit_code': code, 'is_error': bool(code)})
            return self.decisions['match_proposal']({
                'proposal': proposal, 'outcome': {'tool_calls': calls}, 'match_context': {
                    'candidate': {'speculation_kind': 'model_inference', 'tool_reuse_eligible': True,
                                  'full_acceptance_eligible': True, 'active_tools': [action] if code is None else []},
                    'candidate_results': [action] if code is not None else [],
                    'authority': base, 'workspace': '/workspace',
                },
            }, policy_config={}, capabilities=capabilities or {})

        for proactive in (True, False):
            with self.subTest(proactive=proactive):
                self.assertTrue(match([diff, target], proactive=proactive)['details']['wait_for_tool'])
                for code in (0, 1):
                    matched = match([diff, target], code, proactive=proactive)
                    self.assertEqual(matched['verdict'], 'compatible')
                    self.assertEqual(self.decisions['dispose']({'resolution': 'accepted', 'context': {'match': matched}},
                                      policy_config={}, capabilities={}), {'actions': [{'intent': 'Salvage',
                        'scopes': ['workspace', 'tmp'], 'reuse_tool_result': [
                            {'source_action_id': 'check', 'target_action_id': 'requested'}]}]})
                for other in (edit, write, shell_write):
                    for calls in ([other, target], [target, other]):
                        for code in (None, 0):
                            self.assertEqual(match(calls, code, proactive=proactive)['verdict'], 'incompatible')

        for code in (None, 0):
            self.assertEqual(match([diff, target], code, capabilities={'filesystem_passthrough': True})['verdict'], 'incompatible')
            self.assertEqual(match([diff, target], code, base={'completed_tools_since_fork': [{'tool_name': 'edit'}]})['verdict'], 'incompatible')
            unsafe = bash('pytest --basetemp tests/* tests/test_ext_autodoc*.py')
            self.assertEqual(match([diff, target], code, source=unsafe)['verdict'], 'incompatible')
        self.assertEqual(match([diff, target], 2)['verdict'], 'incompatible')

    def assert_thinking_off(self, config):
        result = self.decisions['predict']({'chance_context': {'kind': 'model_inference'}},
                                           policy_config=config, capabilities={})
        self.assertEqual(result['proposals'][0]['thinking'], 'off')
        self.assertIsInstance(result['proposals'][0]['thinking'], str)

    def test_yaml_candidate_thinking_is_a_string(self):
        try:
            import yaml
        except ImportError:
            self.skipTest('PyYAML is unavailable')
        policy = yaml.safe_load((CODING_POLICY / 'policy.yaml').read_text(encoding='utf-8'))
        rules = {rule['name']: rule['predict'] for rule in policy['rules']}
        for predict in rules.values():
            self.assertEqual(predict['defaults']['model'], 'deepseek/deepseek-flash')
            self.assertEqual(predict['defaults']['thinking'], 'low')
            self.assertNotIn('speculate_early_modify', predict['policy_config'])
        verify = rules['bash_verification']
        self.assertEqual(verify['defaults']['candidate_guidance'],
                         'The command failed. Do not rerun it. '
                         'Inspect the source code you think may have caused the test failure.')
        verification = self.decisions['predict']({
            'chance_context': {'kind': 'bash', 'arguments': {'command': 'pytest tests'}},
            'process_context': {'is_authority': True, 'runtime_backends': ['filesystem']},
        }, policy_config=verify['policy_config'], capabilities={})
        passed, baseline = verification['proposals']
        for key in ('model', 'thinking', 'candidate_guidance'):
            self.assertIn(key, passed)
            self.assertIsNone(passed[key])
        self.assertNotIn('model', baseline)
        self.assertNotIn('thinking', baseline)
        self.assertIn('baseline tests', baseline['candidate_guidance'])

    def test_predict_abstains_when_candidate_count_is_non_positive(self):
        for candidate_count in (0, -1):
            with self.subTest(candidate_count=candidate_count):
                result = self.decisions['predict'](
                    {'chance_context': {'kind': 'model_inference'}},
                    policy_config={'candidate_count': candidate_count}, capabilities={})
                self.assertEqual(result, {'abstain': True, 'reason': 'candidate_count_disabled'})

    def test_predict_normalizes_yaml_boolean_false(self):
        self.assert_thinking_off({'candidate_model': 'fixture/fake', 'candidate_thinking': False})

    def extent(self, speculation_kind, next_action, *, prediction_kind=None, model_inferences=0,
               is_error=False, phase=None):
        state = {
            'steps_completed': 1,
            'phase': phase or next_action.get('kind'),
            'semantic_facts': {'speculation_kind': speculation_kind, 'prediction_kind': prediction_kind,
                               'next_action': next_action},
            'resource_counters': {'model_inferences': model_inferences},
            'result_facts': {'last_action': {'is_error': is_error}},
        }
        return self.decisions['extent']({'process_state': state}, policy_config={}, capabilities={})

    def test_tool_execution_extent_stops_at_the_next_recognized_verification(self):
        for name, args, expected in (
            ('bash', {'command': 'mkdir -p .pytest-work'}, 'continue'),
            ('bash', {'command': 'pytest tests'}, 'stop'),
            ('write', {'path': 'result.txt', 'content': 'result'}, 'continue'),
            ('bash', {'command': 'git diff'}, 'continue'),
            ('read', {'path': 'result.txt'}, 'continue'),
        ):
            with self.subTest(name=name, args=args):
                action = {'kind': 'tool_execution', 'name': name, 'arguments': args}
                self.assertEqual(self.extent('tool_execution', action, model_inferences=1), expected)
        inference = {'kind': 'model_inference'}
        self.assertEqual(self.extent('tool_execution', inference), 'continue')
        self.assertEqual(self.extent('tool_execution', inference, model_inferences=1), 'continue')

    def test_predicted_tool_calls_extent_runs_verification_then_parks(self):
        verification = {'kind': 'tool_execution', 'name': 'bash', 'arguments': {'command': 'pytest tests'}}
        for action, phase, expected in (
            (verification, None, 'continue'),
            ({'kind': 'model_inference'}, None, 'stop'),
            ({}, 'model_inference', 'stop'),
        ):
            with self.subTest(action=action, phase=phase):
                self.assertEqual(self.extent('model_inference', action, prediction_kind='predicted_tool_calls',
                                             phase=phase), expected)
        self.assertEqual(self.extent('model_inference', {'kind': 'model_inference'},
                                     prediction_kind=None), 'continue')

    def test_verification_matching_uses_only_structured_outcome(self):
        def verdict(kind, outcome, command='pytest tests'):
            data = {
                'evidence': {'outcome': outcome},
                'proposal': {'provenance': {'label': kind}},
                'match_context': {'candidate': {'speculation_kind': 'tool_execution'},
                                  'authority': {'arguments': {'command': command}}},
            }
            return self.decisions['match_proposal'](data, policy_config={}, capabilities={})['verdict']

        for fields, expected in (
                ({'exit_code': 0, 'status': 'failed', 'is_error': True}, 'verification_pass'),
                ({'details': {'exitCode': 1}, 'status': 'succeeded', 'is_error': False}, 'expected_test_failure'),
                ({'status': 'succeeded', 'is_error': False}, None),
                ({'status': 'failed'}, None),
                ({'is_error': True}, None),
                ({'status': 'succeeded'}, None),
                ({}, None),
                *(({'exit_code': code, 'is_error': True}, None) for code in (-1, 2, 3, 4, 5, 101, 124, 126, 127))):
            for kind in ('verification_pass', 'expected_test_failure'):
                with self.subTest(fields=fields, kind=kind):
                    outcome = {**fields, 'content': 'ImportError\nno tests ran\nCommand exited with code 127'}
                    self.assertEqual(verdict(kind, outcome), 'compatible' if kind == expected else 'incompatible')
                    self.assertEqual(verdict(kind, outcome, 'pytest > out.log; tail out.log'), 'incompatible')


if __name__ == '__main__':
    unittest.main()
