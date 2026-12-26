"""Incremental, offline mapping from repository files to conventional Python tests."""

from __future__ import annotations

import ast
import os
from collections import defaultdict, deque
from dataclasses import dataclass
from pathlib import Path, PurePosixPath
from typing import Callable, Iterable


_IGNORED = frozenset({'__pycache__', 'node_modules', 'venv', 'virtualenv', 'site-packages'})
_Path = str | os.PathLike[str]
_Module = tuple[str, ...]


@dataclass(frozen=True)
class AffectedTest:
    path: str
    reason: str
    depth: int | None  # Import hops; None for a name match.


@dataclass(frozen=True)
class _File:
    modules: tuple[_Module, ...]
    imports: frozenset[_Module]
    is_test: bool


def _python_modules(path: PurePosixPath) -> tuple[_Module, ...]:
    parts = path.with_suffix('').parts
    if parts[-1] == '__init__':
        parts = parts[:-1]
    # A conventional src layout also exposes names without the src prefix.
    names = [parts[i + 1:] for i, part in enumerate(parts[:-1]) if part == 'src']
    return tuple(name for name in (*names, parts)
                 if name and all(part.isidentifier() for part in name))


def _parse_python(path: PurePosixPath, file: Path) -> _File:
    modules = _python_modules(path)
    is_test = path.name.startswith('test_') or path.name.endswith('_test.py') or path.name == 'tests.py'
    package = modules[0] if modules else ()
    if path.name != '__init__.py':
        package = package[:-1]
    imports: set[_Module] = set()
    try:
        tree = ast.parse(file.read_bytes(), filename=str(path))
    except (OSError, SyntaxError, ValueError):
        # An incomplete edit can still declare a module or test, but not edges.
        return _File(modules, frozenset(), is_test)

    # Imports are statements, so there is no need to descend into expressions.
    pending = list(tree.body)
    while pending:
        node = pending.pop()
        pending.extend(child for child in ast.iter_child_nodes(node)
                       if isinstance(child, (ast.stmt, ast.ExceptHandler, ast.match_case)))
        if isinstance(node, ast.Import):
            for alias in node.names:
                name = tuple(alias.name.split('.'))
                imports.update(name[:i] for i in range(1, len(name) + 1))
        elif isinstance(node, ast.ImportFrom):
            if node.level > len(package):
                continue
            base = package[:len(package) + 1 - node.level] if node.level else ()
            if node.module:
                base += tuple(node.module.split('.'))
            imports.update(base[:i] for i in range(1, len(base) + 1))
            imports.update((*base, alias.name) for alias in node.names if alias.name != '*')
    return _File(modules, frozenset(imports), is_test)


# Each parser declares the names a file provides and uses. The graph does not
# inspect ASTs; another language can provide its own (disjoint) module keys.
_PARSERS: dict[str, Callable[[PurePosixPath, Path], _File]] = {'.py': _parse_python}


def _ignored(part: str) -> bool:
    return part.startswith('.') or part in _IGNORED


def _test_name(path: PurePosixPath) -> str:
    stem = path.stem if path.name != '__init__.py' else path.parent.name
    return stem.removeprefix('test_').removesuffix('_test')


class RepoTestIndex:
    """Build once per checkout; report all changed/deleted files to keep it current.

    Paths are repository-relative POSIX strings on output. Queries are static
    approximations: dynamic imports, package configuration and runtime search
    paths are not evaluated. Symlinks and common cache/dependency dirs are ignored.
    """

    def __init__(self, repo_root: _Path):
        self.root = Path(repo_root).resolve(strict=True)
        if not self.root.is_dir():
            raise NotADirectoryError(self.root)
        self._files: dict[str, _File] = {}
        self._providers: dict[_Module, set[str]] = defaultdict(set)
        self._importers: dict[_Module, set[str]] = defaultdict(set)
        self._dependencies: dict[str, set[str]] = {}
        self._dependents: dict[str, set[str]] = defaultdict(set)
        self._tests_by_directory: dict[str, set[str]] = defaultdict(set)
        self._tests_by_name: dict[str, set[str]] = defaultdict(set)

    @classmethod
    def build(cls, repo_root: _Path) -> RepoTestIndex:
        """Build the graph with one walk, without importing repository code."""
        index = cls(repo_root)
        for parent, dirs, files in os.walk(index.root):
            dirs[:] = [d for d in dirs if not _ignored(d)]
            directory = Path(parent)
            for name in files:
                file = directory / name
                parser = _PARSERS.get(file.suffix)
                if parser is not None and not _ignored(name) and not file.is_symlink() and file.is_file():
                    path = PurePosixPath(file.relative_to(index.root).as_posix())
                    index._register(path, parser(path, file))
        for path in index._files:
            index._relink(path)
        return index

    def to_data(self) -> dict:
        """JSON-compatible graph inputs; reverse links are derived on load."""
        return {path: [list(map(list, facts.modules)), [list(m) for m in sorted(facts.imports)], facts.is_test]
                for path, facts in self._files.items()}

    @classmethod
    def from_data(cls, repo_root: _Path, data: dict) -> RepoTestIndex:
        index = cls(repo_root)
        for path, (modules, imports, is_test) in data.items():
            relative = index._path(path)
            if relative is None or relative.as_posix() != path or relative.suffix not in _PARSERS:
                raise ValueError('invalid cached index path')
            index._register(relative, _File(tuple(map(tuple, modules)), frozenset(map(tuple, imports)), is_test))
        for path in index._files:
            index._relink(path)
        return index

    @property
    def test_files(self) -> frozenset[str]:
        return frozenset(test for tests in self._tests_by_directory.values() for test in tests)

    @property
    def tests_by_directory(self) -> dict[str, frozenset[str]]:
        """Snapshot by immediate parent directory; '.' is the repository root."""
        return {parent: frozenset(tests) for parent, tests in self._tests_by_directory.items()}

    def _path(self, value: _Path) -> PurePosixPath | None:
        file = Path(os.path.abspath(self.root / value))
        if file.is_relative_to(self.root):
            path = PurePosixPath(file.relative_to(self.root).as_posix())
            if path.parts and not any(map(_ignored, path.parts)):
                return path
        return None

    def _is_file(self, path: PurePosixPath) -> bool:
        file = self.root / path
        try:
            # Equality also excludes a symlink to a different path inside the repo.
            return file.is_file() and file.resolve() == file
        except (OSError, RuntimeError):
            return False

    @staticmethod
    def _discard(buckets, key, path):
        buckets[key].remove(path)
        if not buckets[key]:
            del buckets[key]

    def _register(self, path: PurePosixPath, facts: _File) -> None:
        key = path.as_posix()
        self._files[key] = facts
        for module in facts.modules:
            self._providers[module].add(key)
        for module in facts.imports:
            self._importers[module].add(key)
        if facts.is_test:
            self._tests_by_directory[path.parent.as_posix()].add(key)
            self._tests_by_name[_test_name(path)].add(key)

    def _unregister(self, path: PurePosixPath, facts: _File) -> None:
        key = path.as_posix()
        del self._files[key]
        for module in facts.modules:
            self._discard(self._providers, module, key)
        for module in facts.imports:
            self._discard(self._importers, module, key)
        if facts.is_test:
            self._discard(self._tests_by_directory, path.parent.as_posix(), key)
            self._discard(self._tests_by_name, _test_name(path), key)

    def _relink(self, path: str) -> None:
        old = self._dependencies.pop(path, set())
        facts = self._files.get(path)
        new = set()
        if facts is not None:
            # Keep alternate providers instead of guessing the runtime sys.path.
            for name in facts.imports:
                new.update(self._providers.get(name, ()))
            new.discard(path)
            self._dependencies[path] = new
        for target in old - new:
            self._discard(self._dependents, target, path)
        for target in new - old:
            self._dependents[target].add(path)

    def update(self, *, changed_paths: Iterable[_Path] = (), deleted_paths: Iterable[_Path] = ()) -> None:
        """Refresh specified paths only. Deletion takes precedence in this batch."""
        deleted = {self._path(path) for path in deleted_paths}
        changed = {self._path(path) for path in changed_paths} | deleted
        relink: set[str] = set()
        changed_modules: set[_Module] = set()
        for path in changed:
            if path is None or (parser := _PARSERS.get(path.suffix)) is None:
                continue
            key = path.as_posix()
            before = self._files.get(key)
            after = parser(path, self.root / path) if path not in deleted and self._is_file(path) else None
            if before == after:
                continue
            if before is not None:
                self._unregister(path, before)
            if after is not None:
                self._register(path, after)
            changed_modules.update(set(before.modules if before else ()) ^ set(after.modules if after else ()))
            relink.add(key)
        for module in changed_modules:
            relink.update(self._importers.get(module, ()))
        for path in relink:
            self._relink(path)

    def affected_tests(self, changed_paths: Iterable[_Path], max_depth: int = 4,
                       limit: int | None = None) -> list[AffectedTest]:
        """Rank changed tests, nearby name matches, and importers."""
        if max_depth < 0 or (limit is not None and limit < 0):
            raise ValueError('max_depth and limit must be nonnegative')
        paths = {p for value in changed_paths if (p := self._path(value)) is not None}
        seeds = {path.as_posix() for path in paths}
        queue = deque((path, 0) for path in seeds)
        seen = set(seeds)
        ranks: dict[str, tuple[int, str]] = {}
        while queue:
            path, depth = queue.popleft()
            facts = self._files.get(path)
            if facts is not None and facts.is_test:
                reason = 'changed_test' if depth == 0 else 'direct_import' if depth == 1 else 'transitive_import'
                ranks[path] = (depth, reason)
            if depth < max_depth:
                dependents = self._dependents.get(path, ())
                if depth == 0 and facts is None and path.endswith('.py'):
                    # Preserve impact for deleted modules without tombstones:
                    # imports still name them even in a freshly built index.
                    dependents = set().union(*(self._importers.get(name, ())
                                               for name in _python_modules(PurePosixPath(path))))
                for importer in dependents:
                    if importer not in seen:
                        seen.add(importer)
                        queue.append((importer, depth + 1))

        names = {path for path in paths if path.suffix in _PARSERS}
        for path in names:
            for test in self._tests_by_name.get(_test_name(path), ()):
                ranks.setdefault(test, (0, 'name_match'))

        def dirs(path):
            return tuple(p for p in path.parent.parts if p not in {'src', 'tests', 'testing'})

        source_dirs = [(dirs(path), _test_name(path) if path in names else None) for path in paths]

        def rank(row):
            test, (depth, reason) = row
            path = PurePosixPath(test)
            test_dirs, name = dirs(path), _test_name(path)
            common = named = suffix = 0
            same_directory = False
            for source, source_name in source_dirs:
                prefix = 0
                for a, b in zip(source, test_dirs):
                    if a != b:
                        break
                    prefix += 1
                common = max(common, prefix)
                if name == source_name:
                    same_directory |= source == test_dirs
                    named = max(named, prefix)
                    length = 0
                    for a, b in zip(reversed(source), reversed(test_dirs)):
                        if a != b:
                            break
                        length += 1
                    suffix = max(suffix, length)
            tier = (0 if reason == 'changed_test' else 1 if same_directory or named else
                    2 if depth == 1 else 3 if depth else 4)
            benchmark_penalty = any(part in {'benchmark', 'benchmarks'} for part in path.parts)
            return benchmark_penalty, tier, depth if tier == 3 else 0, -named, -common, -suffix, test

        result = []
        if limit == 0:
            return result
        for test, (depth, reason) in sorted(ranks.items(), key=rank):
            if self._is_file(PurePosixPath(test)):
                result.append(AffectedTest(test, reason, None if reason == 'name_match' else depth))
                if len(result) == limit:
                    break
        return result
