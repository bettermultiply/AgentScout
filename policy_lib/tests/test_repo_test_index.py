import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

from ascout_policy.repo_test_index import AffectedTest, RepoTestIndex


class RepoTestIndexTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)

    def write(self, name, code=''):
        path = self.root / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(code)
        return path

    def test_build_relative_imports_reexports_and_rank(self):
        source = self.write('src/pkg/api/auth.py', 'class Token: pass')
        self.write('src/pkg/api/__init__.py')
        self.write('src/pkg/__init__.py', 'from .api.auth import Token')
        self.write('src/pkg/wrapper.py', 'from . import Token')
        self.write('tests/test_public.py', 'from pkg import Token')
        self.write('tests/test_wrapper.py', 'import pkg.wrapper as wrapper')
        direct_test = 'tests/test_auth_direct.py'
        self.write(direct_test, 'def load():\n    try:\n        pass\n    except Exception:\n        from pkg.api import auth\n')
        self.write('src/pkg/api/tests/test_relative.py', 'from ..auth import Token')
        self.write('tests/pkg/api/test_auth.py')
        self.write('other/test_auth.py')
        self.write('tests/helper.py')
        self.write('.venv/test_example.py')
        self.write('unrelated/auth.py')

        index = RepoTestIndex.build(self.root)
        ranked = [
            AffectedTest('tests/pkg/api/test_auth.py', 'name_match', None),
            AffectedTest('src/pkg/api/tests/test_relative.py', 'direct_import', 1),
            AffectedTest(direct_test, 'direct_import', 1),
            AffectedTest('tests/test_public.py', 'transitive_import', 2),
            AffectedTest('tests/test_wrapper.py', 'transitive_import', 2),
            AffectedTest('other/test_auth.py', 'name_match', None),
        ]
        self.assertEqual(index.affected_tests([source]), ranked)
        self.assertEqual(index.affected_tests([source], max_depth=1), ranked[:3] + ranked[-1:])
        self.assertEqual(index.affected_tests([source, direct_test], limit=3),
                         [AffectedTest(direct_test, 'changed_test', 0), *ranked[:2]])
        self.assertEqual(index.test_files, {test.path for test in ranked})
        self.assertEqual(index.tests_by_directory['tests'], {direct_test, 'tests/test_wrapper.py', 'tests/test_public.py'})
        self.assertEqual(index.affected_tests(['src/pkg/api/__init__.py'], max_depth=1), ranked[1:3])
        self.assertEqual(index.affected_tests([source], limit=0), [])
        self.assertEqual(index.affected_tests([self.root.parent / 'auth.py']), [])

    def test_local_name_and_shared_directories_outrank_cross_package_imports(self):
        source = self.write('astropy/nddata/mixins/ndarithmetic.py')
        importer = 'from astropy.nddata.mixins import ndarithmetic\n'
        expected = [
            'astropy/nddata/mixins/tests/test_ndarithmetic.py',
            'astropy/nddata/tests/test_api.py',
            'astropy/convolution/tests/test_convolve_nddata.py',
            'other/tests/test_ndarithmetic.py',
        ]
        for path in reversed(expected[:-1]):
            self.write(path, importer)
        self.write(expected[-1])
        index = RepoTestIndex.build(self.root)
        self.assertEqual([test.path for test in index.affected_tests([source])], expected)

    def test_update_matches_full_rebuild_at_each_step(self):
        source = self.write('pkg/api.py')
        self.write('pkg/other.py')
        helper = self.write('tests/helper.py', 'import pkg.api\nfrom . import test_use')
        test = self.write('tests/test_use.py', 'from .helper import x')
        index = RepoTestIndex.build(self.root)
        self.assertEqual(index.affected_tests([source]), [AffectedTest('tests/test_use.py', 'transitive_import', 2)])

        def check(changed=(), deleted=()):
            # Assert the incremental path doesn't walk, even for new providers.
            with patch('ascout_policy.repo_test_index.os.walk', side_effect=AssertionError('repository rescan')):
                index.update(changed_paths=changed, deleted_paths=deleted)
            fresh = RepoTestIndex.build(self.root)
            self.assertEqual(vars(index), vars(fresh))
            for seed in (source, helper, test, 'pkg/other.py', 'pkg/new.py', 'pkg/__init__.py'):
                self.assertEqual(index.affected_tests([seed]), fresh.affected_tests([seed]))

        self.write('tests/helper.py', 'import pkg.other\nfrom pkg.new import x')
        original = Path.read_bytes
        reads = []

        def record_read(path):
            reads.append(path)
            return original(path)

        with patch.object(Path, 'read_bytes', record_read):
            index.update(changed_paths=[helper])
        self.assertEqual(reads, [helper])
        check()
        self.assertEqual(index.affected_tests([source]), [])
        new_source = self.write('pkg/new.py')
        init = self.write('pkg/__init__.py', 'from . import new')
        new_test = self.write('tests/test_added.py', 'from pkg import new')
        check([new_source, init, new_test])
        self.assertIn('tests/test_added.py', index.test_files)
        self.assertEqual(index.affected_tests([new_source])[0], AffectedTest('tests/test_added.py', 'direct_import', 1))
        test.unlink()
        check(deleted=[test])
        new_source.unlink()
        check(deleted=[new_source])
        self.assertEqual(index.affected_tests([new_source]), [AffectedTest('tests/test_added.py', 'direct_import', 1)])
        self.write('tests/test_added.py', 'from pkg import (')
        check([new_test])
        self.assertEqual(index.affected_tests([new_source]), [])
        self.assertEqual(index.affected_tests([new_test]), [AffectedTest('tests/test_added.py', 'changed_test', 0)])

    def test_benchmark_directories_rank_after_regular_tests(self):
        source = self.write('src/pkg/baseline.py')
        regular = 'tests/test_baseline.py'
        benchmarks = [f'tests/{directory}/test_baseline_benchmarks.py'
                      for directory in ('benchmark', 'benchmarks')]
        self.write(regular)
        for path in benchmarks:
            self.write(path, 'from pkg import baseline')
        index = RepoTestIndex.build(self.root)
        self.assertEqual([item.path for item in index.affected_tests([source])], [regular, *benchmarks])

    def test_never_returns_missing_files_or_symlinks(self):
        source = self.write('pkg/api.py')
        direct = self.write('tests/test_direct.py', 'import pkg.api')
        named = self.write('tests/test_api.py')
        link = self.root / 'tests/test_link.py'
        link.symlink_to(named)
        index = RepoTestIndex.build(self.root)
        direct.unlink()  # Even if the caller has not delivered the deletion yet.
        self.assertEqual(index.affected_tests([source], limit=1), [AffectedTest('tests/test_api.py', 'name_match', None)])
        index.update(changed_paths=[link])
        self.assertNotIn('tests/test_link.py', index.test_files)
        named.unlink()
        self.assertFalse(index.affected_tests([source, direct, named]))
