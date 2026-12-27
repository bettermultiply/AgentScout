"""Offline repository profiles and differential checks for trusted test adapters."""

from __future__ import annotations

import configparser
import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import tomllib
from dataclasses import dataclass
from pathlib import Path
from typing import Callable, Mapping, Sequence

from .repo_test_index import RepoTestIndex


_CONFIGS = ('pyproject.toml', 'pytest.ini', 'setup.cfg', 'tox.ini', 'Makefile',
            'Cargo.toml', 'package.json')
_PYTHON_TEST_ENTRIES = ('tests/runtests.py', 'runtests.py')
_ENTRY_PATTERNS = (*_PYTHON_TEST_ENTRIES, 'scripts/test*.sh')
_CACHE_VERSION = 1


@dataclass(frozen=True)
class StaticTestConfig:
    configs: dict[str, dict]
    entry_hashes: dict[str, str]


def _is_repo_file(path: Path) -> bool:
    return path.is_file() and path.resolve() == path


def detect_python_test_entry(repo_root: str | Path) -> str | None:
    """Find a conventional Python test script without indexing or reading configs."""
    root = Path(repo_root).resolve()
    return next((name for name in _PYTHON_TEST_ENTRIES if _is_repo_file(root / name)), None)


def detect_test_config(repo_root: str | Path) -> StaticTestConfig:
    """Read conventional test settings without executing build or test code."""
    root = Path(repo_root).resolve(strict=True)
    configs: dict[str, dict] = {}
    for name in _CONFIGS:
        path = root / name
        if not _is_repo_file(path):
            continue
        try:
            text = path.read_text(encoding='utf-8')
            if name == 'pyproject.toml':
                tools = tomllib.loads(text).get('tool', {})
                configs[name] = {key: tools[key] for key in ('pytest', 'tox') if key in tools}
            elif name == 'Cargo.toml':
                cargo = tomllib.loads(text)
                configs[name] = {'cargo': {'test': cargo.get('test', []),
                                            'autotests': cargo.get('package', {}).get('autotests', True)}}
            elif name == 'package.json':
                scripts = json.loads(text).get('scripts', {})
                configs[name] = {'npm': {key: value for key, value in scripts.items()
                                         if key == 'test' or key.startswith('test:')}}
            elif name == 'Makefile':
                targets = re.findall(r'^([\w.-]+)\s*:(?!=)', text, re.MULTILINE)
                configs[name] = {'make': sorted({target for target in targets
                                                if target in {'test', 'tests', 'check'}
                                                or target.startswith(('test-', 'test_'))})}
            else:
                ini = configparser.ConfigParser(interpolation=None, strict=False)
                ini.read_string(text)
                configs[name] = {section: dict(ini.items(section)) for section in ini.sections()
                                 if section in {'pytest', 'tool:pytest', 'tox'}
                                 or section.startswith('testenv')}
        except (OSError, ValueError, configparser.Error, AttributeError):
            # An incomplete edit of a config must not look like a valid default.
            continue
    entries = {}
    for pattern in _ENTRY_PATTERNS:
        for path in root.glob(pattern):
            if (digest := _entry_digest(path)) is not None:
                entries[path.relative_to(root).as_posix()] = digest
    return StaticTestConfig(configs, entries)


def _entry_digest(path: Path) -> str | None:
    try:
        return hashlib.sha256(path.read_bytes()).hexdigest() if _is_repo_file(path) else None
    except (OSError, RuntimeError):
        return None


@dataclass(frozen=True)
class ProbeCases:
    """Commands for A and A+B, and commands that must be refused.

    observe is a trusted parser of the test runner's execution report. Its keys
    must identify *all actually executed* targets, with stable verdict values.
    combined_exit computes the runner's exit status from those verdicts.
    """

    a: tuple[str, ...]
    a_and_b: tuple[str, ...]
    rejected: tuple[tuple[str, ...], ...]
    observe: Callable[[subprocess.CompletedProcess[str]], Mapping[str, str]]
    combined_exit: Callable[[Mapping[str, str]], int]


_PLAN = '''
import json, runpy, sys
argv, covered = json.loads(sys.stdin.read())
plan = runpy.run_path(sys.argv[1])["plan"]
print(json.dumps(plan(tuple(argv), frozenset(covered))))
'''


def verify_custom_adapter(adapter_code: str, repo_root: str | Path, probe_cases: ProbeCases,
                          *, timeout: float = 30) -> bool:
    """Check trusted Python defining plan(argv, covered_ids) -> argv/()/None.

    An empty command means skip, None means fall back to the original command.
    Run the planner and each probe separately in disposable checkout copies.
    This protects the working tree from incidental writes, not malicious code:
    subprocesses retain the local user's privileges. Supply trusted code only.
    """
    root = Path(repo_root).resolve(strict=True)
    cases = probe_cases
    if not cases.rejected or timeout <= 0:
        return False

    def ignore(directory, names):
        return [name for name in names if name in {'.git', '__pycache__'}
                or (Path(directory) / name).is_symlink()
                or not ((Path(directory) / name).is_file() or (Path(directory) / name).is_dir())]

    with tempfile.TemporaryDirectory(prefix='ascout-probe-') as temp:
        temp_path = Path(temp).resolve()
        if temp_path.is_relative_to(root):
            return False
        adapter = temp_path / 'adapter.py'
        snapshot = temp_path / 'snapshot'
        n = 0

        def run(argv: Sequence[str], stdin: str = '') -> subprocess.CompletedProcess[str]:
            nonlocal n
            n += 1
            checkout = temp_path / str(n)
            shutil.copytree(snapshot, checkout)
            # Redirect common writable process state away from the user's home.
            home = checkout.parent / f'home-{n}'
            home.mkdir()
            env = {k: v for k, v in os.environ.items() if k in {'PATH', 'LANG', 'SYSTEMROOT'}}
            env.update(HOME=str(home), USERPROFILE=str(home), TMPDIR=str(home),
                       TEMP=str(home), TMP=str(home), PYTHONDONTWRITEBYTECODE='1')
            return subprocess.run(argv, cwd=checkout, env=env, input=stdin, capture_output=True,
                                  text=True, timeout=timeout)

        def plan(argv: tuple[str, ...], covered: Mapping[str, str]) -> list[str] | None:
            result = run((sys.executable, '-I', '-c', _PLAN, str(adapter)),
                         json.dumps((argv, sorted(covered))))
            result.check_returncode()
            command = json.loads(result.stdout)
            if command is not None and (not isinstance(command, list)
                                        or not all(isinstance(part, str) and '\0' not in part for part in command)):
                raise ValueError('invalid adapter command')
            return command

        try:
            adapter.write_text(adapter_code, encoding='utf-8')
            shutil.copytree(root, snapshot, ignore=ignore)
            warmup = run(cases.a)
            covered = dict(cases.observe(warmup))
            if not covered or warmup.returncode < 0 or cases.combined_exit(covered) != warmup.returncode:
                return False
            native_a = run(cases.a)
            if (plan(cases.a, covered) != [] or dict(cases.observe(native_a)) != covered
                    or native_a.returncode != warmup.returncode):
                return False
            native = run(cases.a_and_b)
            full = dict(cases.observe(native))
            if not covered.keys() < full.keys() or native.returncode < 0:
                return False
            extra = plan(cases.a_and_b, covered)
            if not extra:
                return False
            supplement = run(extra)
            ran = dict(cases.observe(supplement))
            if (ran.keys() != full.keys() - covered.keys() or covered | ran != full
                    or supplement.returncode < 0 or cases.combined_exit(ran) != supplement.returncode
                    or cases.combined_exit(covered | ran) != native.returncode):
                return False
            return all(plan(argv, covered) is None for argv in cases.rejected)
        except Exception:
            # Invalid protocols, runner/parser failures and timeouts fail closed.
            return False


def _git(root: Path, *args: str) -> bytes:
    return subprocess.run(['git', '-C', str(root), *args], check=True, capture_output=True).stdout


def _diff_paths(root: Path, *revisions: str) -> set[str]:
    raw = _git(root, 'diff', '--no-ext-diff', '--no-renames', '--name-status', '-z',
               *revisions, '--')
    return {os.fsdecode(path) for path in raw.split(b'\0')[1::2]}


class RepoProfile:
    """Checkout-local state stored outside Git, with one writer per profile."""

    def __init__(self, index: RepoTestIndex, static: StaticTestConfig, cache_file: Path,
                 head: str, dirty: set[str], adapters: dict[str, dict], uncovered: list[dict],
                 fallback_generator: Callable[[RepoProfile, str], str | None] | None):
        self.index = index
        self.static = static
        self.cache_file = cache_file
        self._head = head
        self._dirty = dirty
        self._adapters = adapters
        self._uncovered = uncovered
        self._fallback_generator = fallback_generator

    @classmethod
    def load(cls, repo_root: str | Path, *, cache_dir: str | Path | None = None,
             fallback_generator: Callable[[RepoProfile, str], str | None] | None = None) -> RepoProfile:
        """Load or create a profile for a Git checkout with a committed HEAD."""
        root = Path(repo_root).resolve(strict=True)
        top = Path(os.fsdecode(_git(root, 'rev-parse', '--show-toplevel').removesuffix(b'\n')))
        if top.resolve() != root:
            raise ValueError('repo_root must be the Git checkout root')
        head = _git(root, 'rev-parse', '--verify', 'HEAD').decode().strip()
        default = Path(os.environ.get('XDG_CACHE_HOME') or Path.home() / '.cache') / 'ascout' / 'repos'
        directory = Path(cache_dir if cache_dir is not None else default).expanduser().resolve()
        if directory.is_relative_to(root):
            raise ValueError('repository profile cache must be outside the checkout')
        fingerprint = hashlib.sha256(os.fsencode(root)).hexdigest()
        cache_file = directory / f'{fingerprint}.json'
        # Include ignored untracked files: the index walks these as well.
        dirty = _diff_paths(root, head) | {os.fsdecode(path) for path in
                                          _git(root, 'ls-files', '--others', '-z').split(b'\0') if path}
        static = detect_test_config(root)
        data: dict = {}
        if not cache_file.is_symlink():
            try:
                raw = json.loads(cache_file.read_text(encoding='utf-8'))
                if (raw.get('version') == _CACHE_VERSION and isinstance(raw.get('adapters'), dict)
                        and isinstance(raw.get('uncovered'), list)):
                    data = raw
            except (FileNotFoundError, ValueError, AttributeError):
                pass
        try:
            cached_head = data['head']
            if not re.fullmatch(r'[0-9a-f]{40}|[0-9a-f]{64}', cached_head):
                raise ValueError('invalid cached HEAD')
            changed = set(data['dirty']) | dirty
            if cached_head != head:
                changed |= _diff_paths(root, f'{cached_head}..{head}')
            facts = data['index']
            # Git reports nested repositories as opaque directory entries, not
            # individual files. Refresh conservatively when one has changed.
            if any(path.endswith('/') or (root / path).is_dir() for path in changed):
                raise ValueError('opaque Git directory change')
            if changed and any(str(parent) in changed for path in facts for parent in Path(path).parents):
                raise ValueError('removed Git directory entry')
            index = RepoTestIndex.from_data(root, facts)
            deleted = {path for path in changed if not (root / path).is_file()}
            index.update(changed_paths=changed - deleted, deleted_paths=deleted)
        except (KeyError, TypeError, AttributeError, ValueError, subprocess.CalledProcessError):
            index = RepoTestIndex.build(root)
        adapters = {entry: record for entry, record in data.get('adapters', {}).items()
                    if entry in static.entry_hashes and isinstance(record, dict)
                    and record.get('sha256') == static.entry_hashes[entry]
                    and isinstance(record.get('code'), str)}
        profile = cls(index, static, cache_file, head, dirty, adapters,
                      data.get('uncovered', []), fallback_generator)
        profile._save()
        return profile

    def _save(self) -> None:
        data = {'version': _CACHE_VERSION, 'head': self._head, 'dirty': sorted(self._dirty),
                'index': self.index.to_data(), 'configs': self.static.configs,
                'entry_hashes': self.static.entry_hashes, 'adapters': self._adapters,
                'uncovered': self._uncovered}
        self.cache_file.parent.mkdir(parents=True, exist_ok=True)
        temporary = None
        try:
            with tempfile.NamedTemporaryFile(mode='w', encoding='utf-8', dir=self.cache_file.parent,
                                             delete=False) as stream:
                temporary = Path(stream.name)
                json.dump(data, stream, default=str)
            os.replace(temporary, self.cache_file)
        finally:
            if temporary is not None:
                temporary.unlink(missing_ok=True)

    def adapter_code(self, entry: str) -> str | None:
        """Return a previously verified adapter only while its entry is unchanged."""
        record = self._adapters.get(entry)
        if record is None:
            return None
        if _entry_digest(self.index.root / entry) == record['sha256']:
            return record['code']
        del self._adapters[entry]
        self._save()
        return None

    def install_adapter(self, entry: str, probe_cases: ProbeCases, *, adapter_code: str | None = None,
                        timeout: float = 30) -> bool:
        """Optionally generate a candidate, then verify before writing or activating."""
        self.static = detect_test_config(self.index.root)
        digest = self.static.entry_hashes.get(entry)
        if digest is None:
            return False
        if adapter_code is None and self._fallback_generator is not None:
            adapter_code = self._fallback_generator(self, entry)
        if not adapter_code or not verify_custom_adapter(adapter_code, self.index.root, probe_cases,
                                                         timeout=timeout):
            return False
        self.static = detect_test_config(self.index.root)
        if digest != self.static.entry_hashes.get(entry):
            return False
        self._adapters[entry] = {'sha256': digest, 'code': adapter_code}
        self._save()
        return True

    @property
    def uncovered(self) -> tuple[tuple[tuple[str, ...], tuple[str, ...]], ...]:
        return tuple((tuple(row['argv']), tuple(row['flags'])) for row in self._uncovered)

    def record_uncovered(self, argv: Sequence[str], *, flags: Sequence[str] = ()) -> None:
        record = {'argv': list(argv), 'flags': sorted(set(flags))}
        if record not in self._uncovered:
            self._uncovered.append(record)
            self._save()
