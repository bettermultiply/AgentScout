"""Offline planning of verification reuse, independent of policy/tool state.

The caller must establish identical source, dependencies, environment and runner
configuration for the *inner* invocations (including any stash boundary). Units
must be independent and safe to run as a subset. Supply complete combined output
and the exit status of the inner process, not shell/filter status or annotations.
"""

from collections.abc import Sequence
import ast
from dataclasses import asdict, dataclass, fields, replace
from functools import lru_cache
import inspect
import json
import os
from pathlib import Path, PurePosixPath
import posixpath
import re
import shlex
import sys
from typing import Protocol

from . import verification_replay
from ._verification_shell import (
    _PATH, _Shell, _join_continuations, _legacy_command, _module_argv, _readonly_segment,
    _shell, _split_compound, _temporary_redirect, _unsafe_redirect,
)
from .verification_replay import (
    TestUnit, _ANSI, _digest, _file_id, _merge_units, _report, _report_selection,
    _selector_covers, _parse_runner_report,
)


@dataclass(frozen=True)
class CachedRun:
    command: str
    output_text: str
    exit_code: int
    truncated: bool = False
    is_error: bool | None = None  # Tool status, when available; distinct from process exit status.


@dataclass(frozen=True)
class ReplayPlan:
    command: str  # Shell command reading a single text stream or the ordered ToolReuse JSON envelope on stdin.
    category: str
    units: tuple[TestUnit, ...]  # Attributed candidate outcomes; collection computes the intersection.
    needs_collection: bool  # The replay must collect authority units, even if no test ends up executing.
    used_indices: tuple[int, ...] = ()  # Ordered input positions in the original cache list.
    partial_reuse: bool = False  # No proof that every verification segment is covered.
    direct_copy: bool = False
    output_position: str = 'pipe'


class TestFrameworkAdapter(Protocol):
    def claims(self, command: str, workspace: str) -> bool: ...
    def overlaps(self, source: str, command: str, workspace: str) -> bool: ...
    def prepare(self, command: str, workspace: str) -> str | None: ...

    def match(self, cached: CachedRun | Sequence[CachedRun], command: str, workspace: str) -> ReplayPlan | None: ...


@dataclass(frozen=True)
class AdapterRegistry:
    adapters: tuple[TestFrameworkAdapter, ...]

    def prepare(self, command: str, workspace: str) -> str | None:
        return next((result for a in self.adapters if (result := a.prepare(command, workspace))), None)

    def overlaps(self, source: str, command: str, workspace: str) -> bool:
        source, command = map(_join_continuations, (source, command))
        if _unsafe_redirect(command, workspace):
            return False
        if (compound := _split_compound(command, workspace)) is not None:
            prefix, segments = compound
            prefix = re.sub(r'[;\n]$', ' &&', prefix)
            for segment, _ in segments:
                if not _readonly_segment(segment):
                    break
                if self.overlaps(source, prefix + segment, workspace):
                    return True
            return _GenericAdapter().overlaps(source, command, workspace)
        for adapter in self.adapters:
            if adapter.claims(command, workspace):
                return adapter.overlaps(source, command, workspace)
        return False

    def match(self, cached: CachedRun | Sequence[CachedRun], command: str, workspace: str,
              *, require_unmodified_prefix: bool = False) -> ReplayPlan | None:
        command = _join_continuations(command)
        runs = _sources(cached)
        if not any(_usable(run) for run in runs):
            return None
        if _unsafe_redirect(command, workspace):
            return None
        if (compound := _split_compound(command, workspace)) is not None:
            prefix, segments = compound
            # The original workspace is only proven for the prefix. Never
            # inspect the suffix for donors, and keep its shell separators intact.
            boundary = next((index for index, (segment, _) in enumerate(segments)
                             if not _readonly_segment(segment)), len(segments))
            active = segments[:boundary]
            if not active:
                return _GenericAdapter().match_legacy(runs, command, workspace)
            if require_unmodified_prefix and boundary == len(segments):
                return _GenericAdapter().match_legacy(runs, command, workspace)
            command_prefix = re.sub(r'[;\n]$', ' &&', prefix)
            plans = [self._match_single(runs, command_prefix + segment, workspace) for segment, _ in active]
            matched = [plan for plan in plans if plan and not plan.category.startswith('legacy')]
            if not matched:
                return _GenericAdapter().match_legacy(runs, command, workspace)
            if any(not plan.command.startswith(command_prefix) for plan in matched):
                return _GenericAdapter().match_legacy(runs, command, workspace)
            used = tuple(sorted({i for plan in matched for i in plan.used_indices}))
            multiple = len(matched) > 1
            parts = []
            for index, (segment, separator) in enumerate(segments):
                plan = plans[index] if index < len(plans) else None
                if plan in matched:
                    segment = (plan.command[len(command_prefix):] if command_prefix
                               else segment[:len(segment) - len(segment.lstrip())] + plan.command)
                    if multiple:
                        if plan.used_indices == used:
                            segment = '{ ' + segment + '; } < "$_ascout_input"'
                        else:
                            positions = tuple(used.index(i) for i in plan.used_indices)
                            # Project the ordered wire envelope without copying the replay
                            # module again (shell arguments have a per-argument size limit).
                            project = shlex.join((sys.executable, '-c',
                                'import json,sys\n'
                                'try: rows=json.load(sys.stdin)["sources"]\n'
                                'except (ValueError,KeyError,TypeError): sys.exit(0)\n'
                                f'if isinstance(rows,list) and len(rows)=={len(used)}: '
                                f'print(json.dumps({{"sources":[rows[i] for i in {positions!r}]}}))'))
                            segment = '{ ' + segment + '; } < <(' + project + ' < "$_ascout_input")'
                if multiple and index == boundary - 1:
                    segment += ' )'
                parts.append(segment + separator)
            replay = ''.join(parts)
            if multiple:
                replay = ('( _ascout_input=$(mktemp) || exit $?; '
                          'trap \'rm -f -- "$_ascout_input"\' EXIT; '
                          'cat > "$_ascout_input" || exit $?; ' + replay)
            from .verification import contains_verification
            partial = any(plan.partial_reuse for plan in matched) or any(
                (index >= len(plans) or plans[index] not in matched) and contains_verification(segment)
                for index, (segment, _) in enumerate(segments)
            )
            return ReplayPlan(prefix + replay, 'compound', tuple(unit for plan in matched for unit in plan.units),
                              any(plan.needs_collection for plan in matched), used, partial,
                              output_position=matched[0].output_position if len(matched) == 1 else 'pipe')
        elif require_unmodified_prefix:
            return _GenericAdapter().match_legacy(runs, command, workspace)
        plan = self._match_single(runs, command, workspace)
        if plan is None:
            legacy = _GenericAdapter().match_legacy(runs, command, workspace)
            if legacy is not None:
                return legacy
        return plan

    def _match_single(self, runs, command, workspace):
        for adapter in self.adapters:
            if adapter.claims(command, workspace):
                plan = adapter.match(runs, command, workspace)
                if plan is None and isinstance(adapter, PytestAdapter):
                    return _GenericAdapter().match(runs, command, workspace, legacy_only=True)
                return plan
        return None


def _sources(cached):
    return (cached,) if isinstance(cached, CachedRun) else tuple(cached)


def _usable(run):
    return not run.truncated and type(run.exit_code) is int and 0 <= run.exit_code < 126


def _fingerprint(run):
    return run.exit_code, _digest(run.output_text), run.is_error


@lru_cache(maxsize=1)
def _script_source():
    get_source = getattr(getattr(verification_replay, '__loader__', None), 'get_source', None)
    if get_source is not None:
        try:
            source = get_source(verification_replay.__name__)
            if source is not None:
                return source
        except (ImportError, OSError):
            pass
    path = Path(__file__).with_name('verification_replay.py')
    try:
        return path.read_text(encoding='utf-8')
    except OSError:
        get_source = getattr(globals().get('__loader__'), 'get_source', None)
        if get_source is not None:
            try:
                return get_source('ascout_policy.verification_replay')
            except (ImportError, OSError):
                pass
        return inspect.getsource(verification_replay)


def _script_prefix():
    return f'exec(compile({_script_source()!r}, "<ascout-replay>", "exec")); '


def _script(shell, function, config):
    # The executor does not necessarily have the planner's filesystem.
    code = f'{_script_prefix()}{function}({config!r})'
    inner = shlex.join((sys.executable, '-c', code))
    return shell.prefix + inner + shell.suffix


def _unwrap_replay_stage(stage):
    if '<ascout-replay>' not in stage or not (parsed := _shell(stage, '/')):
        return None
    if parsed.prefix or len(parsed.argv) != 3 or parsed.argv[:2] != (sys.executable, '-c'):
        return None
    code = parsed.argv[2]
    prefix = _script_prefix()
    if not code.startswith(prefix):
        return None
    function, _, argument = code[len(prefix):].partition('(')
    size = {'_copy_replay': 3, '_pytest_replay': 5, '_runner_replay': 10}.get(function)
    if size is None or not argument.endswith(')'):
        return None
    literal = argument[:-1]
    try:
        config = ast.literal_eval(literal)
        # Only recognize the generated call, never execute or accept extra code.
        if type(config) is not tuple or len(config) != size or repr(config) != literal:
            return None
    except (ValueError, SyntaxError, RecursionError):
        return None
    argv = config[2]
    if type(argv) is not tuple or not argv or any(type(word) is not str or '\0' in word for word in argv):
        return None
    if function == '_copy_replay' and len(argv) == 3 and argv[:2] == ('bash', '-c'):
        original = _shell(argv[2], '/')
        if not original or original.prefix or original.suffix:
            return None
        argv = original.argv
    return shlex.join(argv) + parsed.suffix


@dataclass(frozen=True)
class _Pytest(_Shell):
    runner: tuple[str, ...]
    targets: tuple[str, ...]
    ignores: tuple[str, ...]
    keyword: str
    markers: str
    first: bool
    verbosity: int
    options: tuple[str, ...]


def _parse(command, workspace):
    clean, redirect = _temporary_redirect(_join_continuations(command))
    command = clean
    if (shell := _shell(command, workspace)) is None:
        if 'pytest' not in command:
            return None
        legacy = _legacy_command(command, workspace)
        if legacy is None or not legacy[1].suffix:
            return None
        shell = legacy[1]
        first = shell.argv[-1]
        parsed = _shell(first, shell.cwd)
        if parsed is None or parsed.suffix:
            return None
        shell = replace(shell, argv=parsed.argv)
    if redirect:
        shell = replace(shell, suffix=redirect)
    elif '>' in shell.suffix.replace('2>&1', ''):
        return None
    argv = _module_argv(shell.argv)
    if argv and posixpath.basename(argv[0]) == 'pytest':
        runner = argv[:1]
    elif len(argv) >= 3 and re.fullmatch(r'python(?:[23](?:\.\d+)?)?', posixpath.basename(argv[0])) and argv[1:3] == ('-m', 'pytest'):
        runner = argv[:3]
    else:
        return None
    args = iter(argv[len(runner):])
    targets, ignores, options = [], [], []
    # -k and -m are evaluated by native collection, not a shell or substring approximation.
    keyword = markers = ''
    first = False
    verbosity = 0
    for arg in args:
        flag, sep, val = arg.partition('=')
        if flag in {'-k', '-m', '--ignore', '--maxfail'}:
            if not sep:
                val = next(args, '')
            if not val or val.startswith('-'):
                return None
            if flag == '-k':
                keyword = val
            elif flag == '-m':
                markers = val
            elif flag == '--ignore' and _PATH.fullmatch(val) and '..' not in PurePosixPath(val).parts:
                ignores.append(posixpath.normpath(val))
            elif flag == '--maxfail' and val in {'0', '1'}:
                first = val == '1'
            else:
                return None
        elif flag in {'--tb', '--color', '--capture', '-p'}:
            if not sep:
                val = next(args, '')
            allowed = {
                '--tb': {'short', 'long', 'line', 'auto', 'no'},
                '--color': {'no', 'auto', 'yes'},
                '--capture': {'fd', 'sys', 'tee-sys', 'no'},
                '-p': {'no:warnings', 'no:cacheprovider'},
            }
            if not val or val not in allowed[flag]:
                return None
        elif flag == '-W':
            if not sep:
                val = next(args, '')
            if not val or val.startswith('-'):
                return None
        elif flag in {'-r', '--report'}:
            if not sep:
                val = next(args, '')
            if not val or val.startswith('-'):
                return None
        elif arg in {'-x', '--exitfirst'}:
            first = True
        elif arg in {'-s', '--disable-warnings', '--no-header'} or re.fullmatch(r'-r[a-zA-Z]+', arg):
            pass
        elif arg == '--quiet' or re.fullmatch('-q+', arg):
            verbosity -= 1 if arg == '--quiet' else len(arg) - 1
        elif arg == '--verbose' or re.fullmatch('-v+', arg):
            verbosity += 1 if arg == '--verbose' else len(arg) - 1
        elif not arg.startswith('-') and _PATH.fullmatch(arg.partition('::')[0]):
            path, delim, node = arg.partition('::')
            if '..' in PurePosixPath(path).parts:
                return None
            targets.append(posixpath.normpath(path) + delim + node)
        else:
            return None
    return _Pytest(shell.argv, shell.cwd, shell.prefix, shell.suffix, runner, tuple(targets), tuple(ignores), keyword,
                   markers, first, verbosity, tuple(options))


def _covers(parent, child):
    p, _, pn = parent.partition('::')
    c, _, cn = child.partition('::')
    if p == c:
        return not pn or cn == pn or cn.startswith((pn + '::', pn + '['))
    return not pn and not PurePosixPath(p).suffix and PurePosixPath(p) in PurePosixPath(c).parents


def _same(a, b):
    return (a.targets, a.ignores, a.keyword, a.markers, a.first) == (b.targets, b.ignores, b.keyword, b.markers, b.first)


def _subset(a, b):
    # Sufficient command-level proof; native collection verifies actual node IDs.
    return (not b.keyword or a.keyword == b.keyword) and (not b.markers or a.markers == b.markers) and all(
        any(_covers(i, j) for i in a.ignores) or bool(a.targets) and all(
            not (_covers(j, t) or _covers(t, j)) for t in a.targets
        ) for j in b.ignores
    ) and (not b.targets or bool(a.targets) and all(
        any(_covers(t, u) for t in b.targets) for u in a.targets
    ))


def _pytest_overlap(a, b):
    return ((a.cwd, a.runner, a.options) == (b.cwd, b.runner, b.options)
            and (not a.targets or not b.targets or any(
                _covers(t, u) or _covers(u, t) for t in a.targets for u in b.targets)))


class PytestAdapter:
    def claims(self, command, workspace):
        return _parse(_join_continuations(command), workspace) is not None

    """Replay ordinary pytest runs; decline options or streams outside the supported grammar.

    Partial replay collects under the authority command and executes only the
    remaining items. With a nonverbose subset, also collect the candidate to
    recover its IDs and validate the reported counts before skipping any test.
    Reports preserve outcomes and failure details rather than terminal formatting.
    """
    def prepare(self, command: str, workspace: str) -> str | None:
        check = _parse(command, workspace)
        if check is None or check.suffix.strip() not in {'', '2>&1'}:
            return None
        return check.prefix + shlex.join((*check.argv, '-v')) + ' -v' * max(0, -check.verbosity) + check.suffix

    def overlaps(self, source: str, command: str, workspace: str) -> bool:
        a = _parse(source, workspace)
        if a is None or a.suffix.strip() not in {'', '2>&1'}:
            return _GenericAdapter().overlaps(source, command, workspace)
        b = _parse(command, workspace)
        return _GenericAdapter().overlaps(source, command, workspace) or b is not None and '>' not in b.suffix.replace('2>&1', '') and _pytest_overlap(a, b)

    def match(self, cached: CachedRun | Sequence[CachedRun], command: str, workspace: str) -> ReplayPlan | None:
        b = _parse(command, workspace)
        if b is None:
            return None
        runs = _sources(cached)
        config = [None] * len(runs)
        fingerprints = tuple(_fingerprint(run) if _usable(run) else None for run in runs)
        all_units = []
        complete = False
        category = ''
        for index, run in enumerate(runs):
            a = _parse(run.command, workspace) if fingerprints[index] else None
            if not a or a.suffix.strip() not in {'', '2>&1'} or not _pytest_overlap(a, b):
                continue
            if (report := _report(run.output_text, run.exit_code)) is None:
                continue
            counts, units = report
            exact = _same(a, b)
            if exact and a.verbosity == b.verbosity:
                return ReplayPlan(_script(b, '_copy_replay', ((fingerprints[index],), (0,), b.argv)),
                                  'exact', units or (), False, (index,), direct_copy=not (b.prefix or b.suffix or a.prefix or a.suffix)
                                  and _join_continuations(run.command).strip() == command.strip())
            quiet = units is None
            # Without verbose rows, collection recovers node IDs but cannot
            # tell which of those nodes was skipped, xfailed, or xpassed.
            if quiet and any(counts[key] for key in ('skipped', 'xfailed', 'xpassed')):
                continue
            if quiet and (not _subset(a, b) or not (counts['passed'] or counts['failed'])):
                continue
            root = re.search(r'^rootdir: (/[^\n]+?)(?:, configfile:.*)?$', _ANSI.sub('', run.output_text), re.M)
            if not exact and not quiet and (not units or root is None):
                continue
            if not exact and a.targets and b.targets and a.cwd == workspace and all(
                    '/' not in x and x.endswith('.py') for x in (*a.targets, *b.targets)) and not set(a.targets) & set(b.targets):
                continue
            source_category = ('exact' if exact else 'failure partial reuse' if run.exit_code == 1 else
                               '--ignore diff' if a.ignores != b.ignores else '-k downward' if not a.keyword and b.keyword else
                               'dir-minus-file' if any(_covers(t, u) and t != u for t in b.targets for u in a.targets) else 'overlap')
            collect_argv = a.argv if quiet or (len(runs) > 1 and not root) else ()
            config[index] = (root[1] if root else '', collect_argv, exact and len(runs) == 1)
            all_units.extend(units or ())
            complete |= bool(units) and (exact or (not a.first and _subset(b, a)))
            category = 'overlap' if category else source_category
        if not category:
            return None
        needs_collection = any(spec and (not spec[2] or spec[1]) for spec in config)
        used = tuple(i for i, spec in enumerate(config) if spec is not None)
        script = _script(b, '_pytest_replay', (tuple(fingerprints[i] for i in used), [config[i] for i in used],
                                              b.argv, b.verbosity, b.first))
        return ReplayPlan(script, category, tuple(_merge_units((all_units,)).values()), bool(needs_collection), used,
                          partial_reuse=not (complete and len(used) == 1))


class _GenericAdapter:
    def claims(self, command, workspace):
        return True

    def overlaps(self, source, command, workspace):
        from . import verification as legacy

        if (self._matches(source, command, workspace) and legacy.verification_output_covers(source, command)
                and legacy.covers_verification(command, source, workspace)):
            return True
        if (legacy.verification_remainder(source, command, workspace, succeeded=True)
                or legacy.verification_pipe_filter(source, command, workspace, output_text='',
                                                   truncated=False, succeeded=True)):
            return True
        return False

    def prepare(self, command, workspace):
        return None

    @staticmethod
    def _matches(source, command, workspace):
        from .verification import match_verification_calls

        return match_verification_calls(
            [{'name': 'bash', 'arguments': {'command': source}}],
            [{'name': 'bash', 'arguments': {'command': command}}], workspace=workspace,
        )['matched']

    def match_legacy(self, runs, command, workspace):
        from . import verification as legacy

        for i, run in reversed(tuple(enumerate(runs))):
            if not _usable(run) or legacy._OUTPUT_TRUNCATION.search(run.output_text):
                continue
            succeeded = run.exit_code == 0 and run.is_error is not True
            if split := legacy.verification_remainder(run.command, command, workspace, succeeded=succeeded):
                rest, position = split
                return ReplayPlan(rest, 'legacy remainder', (), False, (i,),
                                  legacy.contains_verification(rest), output_position=position)
            if filters := legacy.verification_pipe_filter(run.command, command, workspace,
                    output_text=run.output_text, exit_code=run.exit_code, succeeded=succeeded):
                return ReplayPlan(filters, 'legacy filter', (), False, (i,), legacy.contains_verification(filters))
        return None

    def match(self, cached, command, workspace, *, legacy_only=False):
        from . import verification as legacy

        normalized = _legacy_command(command, workspace)
        for i, run in reversed(tuple(enumerate(_sources(cached)))):
            if not _usable(run) or legacy._OUTPUT_TRUNCATION.search(run.output_text):
                continue
            previous = _legacy_command(run.command, workspace)
            matched = self._matches(run.command, command, workspace) and legacy.verification_output_covers(run.command, command)
            if normalized and previous:
                sig, shell = normalized
                old_sig, old = previous
                matched |= (old_sig, old.cwd) == (sig, shell.cwd) and old.suffix.strip() in {'', '2>&1'}
            if not matched or not normalized or not previous:
                continue
            _, shell = normalized
            _, old = previous
            if old.suffix.strip() not in {'', '2>&1'} and run.command.strip() != command.strip():
                continue
            direct = not (shell.prefix or shell.suffix or old.prefix or old.suffix) and run.command.strip() == command.strip()
            structured = not legacy_only and _shell(command, workspace) is not None
            category = 'exact' if structured else 'legacy exact'
            if shell.suffix.strip() not in {'', '2>&1'} and not (
                structured and legacy.verification_pipe_filter(run.command, command, workspace,
                    output_text=run.output_text, exit_code=run.exit_code, succeeded=run.exit_code == 0)
            ):
                if run.command.strip() != command.strip() or not legacy.is_non_mutating_verification(command):
                    continue
                category = 'legacy exact'
                shell = _Shell(('bash', '-c', command), workspace, '', '')
            return ReplayPlan(_script(shell, '_copy_replay', ((_fingerprint(run),), (0,), shell.argv)),
                              category, (), False, (i,), direct_copy=direct)
        return None


@dataclass(frozen=True)
class RunnerSpec:
    """A file/target-local CLI with one terminal line per target.

    Input is positional, or repeated TARGET_FLAG VALUE / TARGET_FLAG=VALUE.
    Rebuild with separate arguments unless ``target_equals`` is set.
    Exclusions are literal comma-separated IDs. The line regex must capture
    named groups ``unit`` and ``status``; exit is 1 iff any status is failing.
    The caller vouches for independent units and a complete combined stream.
    """
    command_prefix: tuple[str, ...]
    unit_pattern: str
    target_flag: str | None = None
    exclude_flag: str | None = None
    value_flags: tuple[str, ...] = ()
    switch_flags: tuple[str, ...] = ()
    passing: tuple[str, ...] = ('PASS',)
    failing: tuple[str, ...] = ('FAIL',)
    target_equals: bool = False
    python: bool = False
    report: str = 'rows'
    target_separator: str = ''
    target_pattern: str = ''
    verbosity_flags: tuple[str, ...] = ()
    default_verbosity: int = 1
    bare_v_verbosity: int | None = None
    numeric_verbosity: bool = True
    fixed_verbosity: tuple[tuple[str, int], ...] = ()
    report_preamble: str = ''
    report_stderr: bool = False
    partition_flag: str = ''

    def to_dict(self):
        defaults = asdict(RunnerSpec((), ''))
        return json.loads(json.dumps({k: v for k, v in asdict(self).items()
                                     if k in ('command_prefix', 'unit_pattern') or v != defaults[k]}))

    @classmethod
    def from_dict(cls, data):
        if type(data) is not dict or not {'command_prefix', 'unit_pattern'} <= data.keys() or data.keys() - {f.name for f in fields(cls)}:
            raise ValueError('invalid RunnerSpec fields')
        values = {}
        for name, value in data.items():
            if name == 'fixed_verbosity':
                if type(value) is not list or len(value) > 8 or any(
                    type(pair) is not list or len(pair) != 2 or type(pair[0]) is not str or
                    type(pair[1]) is not int or not 0 <= pair[1] <= 3 for pair in value):
                    raise ValueError(name)
                values[name] = tuple(map(tuple, value))
            elif name in ('command_prefix', 'value_flags', 'switch_flags', 'passing', 'failing', 'verbosity_flags'):
                if type(value) is not list or len(value) > 8 or any(type(x) is not str or not x or len(x) > 120 for x in value):
                    raise ValueError(name)
                values[name] = tuple(value)
            elif name in ('python', 'target_equals', 'numeric_verbosity', 'report_stderr'):
                if type(value) is not bool:
                    raise ValueError(name)
                values[name] = value
            elif name in ('default_verbosity', 'bare_v_verbosity'):
                if not (name == 'bare_v_verbosity' and value is None) and (type(value) is not int or not 0 <= value <= 3):
                    raise ValueError(name)
                values[name] = value
            elif name in ('target_flag', 'exclude_flag') and value is None:
                values[name] = None
            elif type(value) is str and len(value) <= 1600 and not any(ord(ch) < 32 for ch in value):
                values[name] = value
            else:
                raise ValueError(name)
        spec = cls(**values)
        _validate_serialized_spec(spec)
        try:
            if not {'unit', 'status'} <= re.compile(spec.unit_pattern).groupindex.keys():
                raise ValueError('missing row captures')
        except re.error as exc:
            raise ValueError('invalid row pattern') from exc
        return spec

    @classmethod
    def json_schema(cls):
        prefix = {'type': 'array', 'minItems': 1, 'maxItems': 8,
                  'items': {'type': 'string', 'maxLength': 120, 'pattern': r'^[\w./-]+$'}}
        statuses = {'type': 'array', 'maxItems': 8,
                    'items': {'type': 'string', 'pattern': r'^[A-Za-z0-9_-]{1,32}$'}}
        rows = {'command_prefix': prefix, 'unit_pattern': {'type': 'string', 'maxLength': 1600},
                'passing': statuses, 'failing': statuses}
        trusted = {key: {'const': value} for key, value in _DJANGO_SPEC.to_dict().items()
                   if key != 'command_prefix'}
        trusted['command_prefix'] = prefix
        return {'oneOf': [
            {'type': 'object', 'properties': props, 'required': required, 'additionalProperties': False}
            for props, required in ((rows, ['command_prefix', 'unit_pattern']), (trusted, list(trusted)))
        ]}


def _target_args(args, values, switches, target_flag=None, exclusions=(), *, unique=False):
    options, targets, excluded = [], [], []
    args = iter(args)
    for arg in args:
        flag, sep, val = arg.partition('=')
        if flag in values or flag == target_flag or flag in exclusions:
            if not sep:
                val = next(args, '')
            if not val or val.startswith('-'):
                return None
            if flag == target_flag:
                targets.append(val)
            elif flag in exclusions:
                excluded = [(key, item) for key, item in excluded if key != flag]
                excluded.extend((flag, item.strip()) for item in val.split(','))
            else:
                options.append((flag, val))
        elif arg in switches:
            options.append((arg, None))
        elif target_flag is None and not arg.startswith('-'):
            targets.append(arg)
        else:
            return None
    if not isinstance(target_flag, str) and any(unit.startswith('-') or not unit for unit in targets):
        return None
    if unique and len(targets) != len(set(targets)):
        return None
    return tuple(options), tuple(dict.fromkeys(targets)), tuple(excluded)


def _pylint_files(cwd, targets, excluded, recursive):
    by_name = {item for flag, item in excluded if flag == '--ignore'} or {'CVS'}
    try:
        patterns = [re.compile(item) for flag, item in excluded if flag == '--ignore-paths']
    except re.error:
        return None

    def ignored(path):
        name = posixpath.basename(path)
        return name in by_name or name.startswith('.#') or any(p.match(path) for p in patterns)

    files = []
    # A default-configuration directory walk is only valid for literal local paths.
    for target in targets:
        path = _file_id(cwd, target)
        if (not _PATH.fullmatch(target) or '..' in PurePosixPath(target).parts or
                path.startswith(('../', '-')) or path == '..' or posixpath.isabs(target) and patterns):
            return None
        root = Path(cwd, path)
        if ignored(path):
            continue
        if root.is_file() and root.suffix in {'.py', '.pyi'}:
            files.append(path)
        elif root.is_dir():
            package = (root / '__init__.py').is_file()
            for directory, dirs, names in os.walk(root):
                initializer = '__init__.py' in names or '__init__.pyi' in names
                if recursive and not package and initializer:
                    # Recursive discovery switches to package expansion here.
                    # Decline mixed layout rather than guess at that boundary.
                    return None
                if package and not initializer:
                    dirs.clear()
                    continue
                dirs[:] = sorted(d for d in dirs if d not in by_name and (not recursive or package or
                                 not ignored(_file_id(cwd, posixpath.join(directory, d)))))
                for name in sorted(names):
                    item = _file_id(cwd, posixpath.join(directory, name))
                    if name.endswith(('.py', '.pyi')) and not ignored(item):
                        files.append(item)
        else:
            return None
    return tuple(dict.fromkeys(files))


class DeclarativeRunnerAdapter:
    def __init__(self, spec: RunnerSpec, *, root=None):
        if (not spec.command_prefix or not {'unit', 'status'} <= re.compile(spec.unit_pattern).groupindex.keys()
                or set(spec.passing) & set(spec.failing)):
            raise ValueError('runner needs a command prefix and unambiguous unit/status captures')
        self.spec = spec
        self.root = root

    def claims(self, command, workspace):
        return self.accepts(command, workspace)

    def overlaps(self, source, command, workspace):
        return _runner_overlap(self._parse, source, command, workspace)

    def accepts(self, command, workspace, *, source=False):
        shell = _shell(_join_continuations(command), workspace)
        return bool(shell and not _unsafe_redirect(command, workspace)
                    and (not source or shell.suffix.strip() in {'', '2>&1'}) and self._parse(shell))

    def prepare(self, command, workspace):
        return None

    def _prefix(self, shell):
        from .verification import _unwrap_timeout

        inner = tuple(_unwrap_timeout(shell.argv))
        argv = _module_argv(shell.argv) if self.spec.python else inner
        if not argv:
            return None
        prefix = self.spec.command_prefix
        if self.spec.python:
            if not re.fullmatch(r'python(?:3(?:\.\d+)?)?', posixpath.basename(argv[0])):
                return None
            prefix = (argv[0], *prefix)
        n = len(prefix)
        args = argv[n:]
        if argv[:n] == prefix and (not self.spec.target_flag or self.spec.report == 'rows'
                                   or any(a.partition('=')[0] == self.spec.target_flag for a in args)):
            return prefix, shell.argv[:len(shell.argv) - len(argv) + n], args
        return None

    def _parse(self, shell):
        spec = self.spec
        if self.root is not None and shell.cwd != self.root:
            return None
        if (prefix := self._prefix(shell)) is None:
            return None
        key, original, args = prefix
        if spec.report != 'rows':
            return self._parse_report(shell, key, original, args)
        parsed = _target_args(args, spec.value_flags, spec.switch_flags, spec.target_flag,
                              (spec.exclude_flag,) if spec.exclude_flag else ())
        if parsed is None:
            return None
        options, targets, excluded = parsed
        if self.root is not None and (not targets or any(not re.fullmatch(r'[\w.][\w./:-]*', t)
                                                or '..' in PurePosixPath(t).parts for t in targets)):
            return None
        targets = tuple(unit for unit in targets if all(unit != item for _, item in excluded))
        words = tuple(word for flag, val in options for word in ((flag,) if val is None else (flag, val)))
        return ((key, options), (*original, *words), tuple(zip(targets, targets)), spec.target_flag,
                spec.target_equals, 1, ('rows', (spec.unit_pattern, spec.passing, spec.failing), '', '', False))

    def _parse_report(self, shell, key, original, args):
        spec = self.spec
        from .verification import _parse_verbosity
        verbosity, flags, rest = _parse_verbosity(args, flags=spec.verbosity_flags, fixed=dict(spec.fixed_verbosity),
                                                  bare_v=spec.bare_v_verbosity, numeric=spec.numeric_verbosity,
                                                  default=spec.default_verbosity)
        if verbosity is None or (parsed := _target_args(rest, spec.value_flags, spec.switch_flags,
                                                         spec.target_flag, unique=True)) is None:
            return None
        options, targets, _ = parsed
        if not targets or any(not re.fullmatch(spec.target_pattern, t) for t in targets):
            return None
        # Deduplication or overlapping selectors can change test counts and order.
        option_words = tuple(word for flag, val in options for word in ((flag,) if val is None else (flag, val)))
        if spec.partition_flag and len(targets) > 1 and (spec.partition_flag, None) not in options:
            return None
        keys = targets
        if spec.report == 'go':
            keys = _go_selectors(shell.cwd, targets)
        if not keys or any(a != b and _selector_covers(a, b, spec.target_separator)
                           for a in keys for b in keys):
            return None
        if spec.report == 'unittest' and verbosity < 2:
            flags += ('-v', '2') if spec.numeric_verbosity else ('-v',)
        return ((key, options), (*original, *option_words, *flags), tuple(zip(keys, targets)), spec.target_flag,
                spec.target_equals, verbosity,
                (spec.report, spec.unit_pattern, spec.target_separator, spec.report_preamble, spec.report_stderr))

    def match(self, cached, command, workspace):
        return _runner_plan(self._parse, cached, command, workspace)


def _go_selectors(cwd, targets):
    if not any(t == '.' or t.startswith('./') or t.endswith('/...') for t in targets):
        return targets
    # Local recursive selectors are meaningful only within the current module;
    # recursive import selectors can also expand dependency packages.
    try:
        module = re.search(r'(?m)^module\s+([\w./~+-]+)[ \t]*$', Path(cwd, 'go.mod').read_text())
    except (OSError, UnicodeError):
        return None
    if not module or any(t.endswith('/...') and not t.startswith('./') for t in targets):
        return None
    return tuple(module[1] if t in ('.', './') else posixpath.join(module[1], t[2:])
                 if t.startswith('./') else t for t in targets)


class PylintAdapter:
    """Partition text diagnostics for file-local Pylint configurations.

    With the default evaluation and --fail-under=10 (the default), diagnostic
    status bits can be combined. Other score thresholds are not composable.
    Output contains diagnostics, not a synthesized global score. The caller must
    use default discovery settings and disable checkers whose behavior depends
    on the partition, such as duplicate-code.
    """

    def claims(self, command, workspace):
        shell = _shell(_join_continuations(command), workspace)
        return bool(shell and self._parse(shell))

    def overlaps(self, source, command, workspace):
        return _runner_overlap(self._parse, source, command, workspace)

    def prepare(self, command, workspace):
        return None

    def _parse(self, shell):
        argv = _module_argv(shell.argv)
        if not argv:
            return None
        if posixpath.basename(argv[0]) == 'pylint':
            runner = argv[:1]
        elif re.fullmatch(r'python(?:[23](?:\.\d+)?)?', posixpath.basename(argv[0])) and argv[1:3] == ('-m', 'pylint'):
            runner = argv[:3]
        else:
            return None
        parsed = _target_args(argv[len(runner):], {
            '--ignore-patterns', '--recursive', '--jobs', '-j', '--disable', '-d', '--enable', '-e', '--reports', '-r',
            '--score', '-s', '--persistent', '--output-format', '-f', '--fail-under', '--rcfile', '--py-version',
            '--confidence', '--source-roots', '--max-line-length',
        }, {'--exit-zero', '--errors-only', '-E'}, exclusions=('--ignore', '--ignore-paths'))
        if parsed is None:
            return None
        options, targets, excluded = parsed
        flags = dict(options)
        exit_zero = '--exit-zero' in flags
        if (not exit_zero and flags.get('--fail-under', '10') not in {'10', '10.0'} or '--ignore-patterns' in flags or
                any(flags.get(f, 'text') != 'text' for f in ('--output-format', '-f')) or
                any(flags.get(f, 'n') != 'n' for f in ('--reports', '-r'))):
            return None
        # An explicit rcfile can redefine discovery or the scoring expression.
        if '--rcfile' in flags:
            return None
        files = _pylint_files(shell.cwd, targets, excluded, flags.get('--recursive') == 'y')
        if files is None:
            return None
        base = (*runner, *(word for flag, val in options for word in ((flag,) if val is None else (flag, val))))
        # Exclusions were applied to the file set; retain them in the remainder
        # invocation. They are selection options, not checker configuration.
        exclude_args = tuple(f'{flag}=' + ','.join(item for key, item in excluded if key == flag)
                             for flag in dict.fromkeys(key for key, _ in excluded))
        from .verification import _unwrap_timeout
        original = tuple(_unwrap_timeout(shell.argv))
        wrapper = shell.argv[:len(shell.argv) - len(original)]
        if runner[1:3] == ('-m', 'pylint'):
            flag_count = len(original) - len(argv)
            base = (base[0], *original[1:1 + flag_count], *base[1:])
        return ((runner, options), (*wrapper, *base, *exclude_args), tuple(zip(files, files)),
                None, False, 1, ('pylint', exit_zero, '', '', False))

    def match(self, cached, command, workspace):
        return _runner_plan(self._parse, cached, command, workspace)


def _runner_plan(parse, cached, command, workspace):
    command = _join_continuations(command)
    if (_unsafe_redirect(command, workspace) or (shell := _shell(command, workspace)) is None
            or (authority := parse(shell)) is None):
        return None
    signature, base, required, flag, equals, verbosity, rule = authority
    runs = _sources(cached)
    groups = []
    for i, run in enumerate(runs):
        if (not _usable(run) or (old := _shell(_join_continuations(run.command), workspace)) is None
                or old.cwd != shell.cwd or old.suffix.strip() not in {'', '2>&1'}
                or (candidate := parse(old)) is None):
            continue
        key, _, selectors, _, _, detail, _ = candidate
        if key != signature or detail < verbosity:
            continue
        targets = tuple(key for key, _ in selectors)
        if rule[0] == 'unittest' and detail < 2:
            continue
        if report := _parse_runner_report(rule, shell.cwd, targets, run.output_text, run.exit_code):
            groups.append((i, targets, *report))
    selected = _report_selection(groups, required, rule[2])
    if not selected:
        return None
    used = tuple(sorted({i for i, _ in selected.values()}))
    config = (tuple(_fingerprint(runs[i]) for i in used), tuple(t for i, t, _, _ in groups if i in used),
              shell.argv, base, flag, equals, required, tuple(selected), verbosity, rule)
    units = tuple(unit for _, rows in selected.values() for unit in rows.values())
    partial = len(selected) != len(required)
    direct = (not partial and len(used) == 1 and not (shell.prefix or shell.suffix)
              and _join_continuations(runs[used[0]].command).strip() == command.strip())
    if direct:
        config = (_fingerprint(runs[used[0]]),), (0,), shell.argv
    return ReplayPlan(_script(shell, '_copy_replay' if direct else '_runner_replay', config),
                      'exact' if direct or rule[0] not in ('rows', 'pylint') and not partial else 'overlap',
                      units, False, used, partial_reuse=partial, direct_copy=direct)


def _runner_overlap(parse, source, command, workspace):
    old, new = (_shell(_join_continuations(text), workspace) for text in (source, command))
    if not old or not new or old.cwd != new.cwd or old.suffix.strip() not in {'', '2>&1'}:
        return False
    a, b = parse(old), parse(new)
    return bool(a and b and a[0] == b[0] and a[5] >= b[5] and any(
        _selector_covers(x, y, b[6][2]) for x, _ in a[2] for y, _ in b[2]))


_DOTTED_TARGET = r'[A-Za-z_]\w*(?:\.[A-Za-z_]\w*)*'
_UNITTEST_ROW = (r'(?P<unit>[\w.]+) \((?P<where>[\w.]+)\)(?:\n[^\n]+)? \.\.\. '
                 r'(?P<status>ok|FAIL|ERROR|skipped [^\n]+|expected failure|unexpected success)')
_DJANGO_INFRA = (r"(?:Testing against Django installed in .+|Found \d+ test\(s\)\.|"
                 r"Skipping setup of unused database\(s\): .+|"
                 r"Importing application [\w.]+|"
                 r"(?:Creating|Cloning|Destroying) test database for alias .+\.\.\.|"
                 r"System check identified no issues \(0 silenced\)\.|Operations to perform:|"
                 r"  (?:Synchronize unmigrated apps|Apply all migrations): .+|"
                 r"Synchronizing apps without migrations:|Running migrations:|"
                 r"  (?:Creating tables\.\.\.|Running deferred SQL\.\.\.|No migrations to apply\.|Applying [\w.]+\.\.\. OK)|"
                 r"    Creating table \w+)")
_GO_ROW = r'(?P<status>ok|FAIL|\?)\s+(?P<unit>[\w./~+-]+)(?:\s+(?:[\d.]+s|\(cached\)|\[no test files\]|\[build failed\]))?'
_CARGO_ROW = r'(?P<unit>[\w:-]+) \.\.\. (?P<status>ok|FAILED|ignored(?:, .+)?)'

_UNITTEST_SPEC = RunnerSpec(('-m', 'unittest'), _UNITTEST_ROW, python=True, report='unittest',
                            target_separator='.', target_pattern=_DOTTED_TARGET,
                            bare_v_verbosity=2, numeric_verbosity=False, verbosity_flags=('-v',),
                            fixed_verbosity=(('--verbose', 2), ('-q', 0), ('--quiet', 0)), report_stderr=True)
_DJANGO_SPEC = replace(_UNITTEST_SPEC, numeric_verbosity=True, bare_v_verbosity=None,
                       verbosity_flags=('-v', '--verbosity'), fixed_verbosity=(), report_preamble=_DJANGO_INFRA)
_DECLARATIVE = tuple(DeclarativeRunnerAdapter(spec) for spec in (
    _UNITTEST_SPEC, *(replace(_DJANGO_SPEC, command_prefix=prefix) for prefix in (
        ('tests/runtests.py',), ('runtests.py',), ('manage.py', 'test'))),
    RunnerSpec(('go', 'test'), _GO_ROW, report='go', target_separator='/',
               target_pattern=r'(?:\./?|\./\.\.\.|(?:\./)?[\w~+-]+(?:[./][\w~+-]+)*(?:/\.\.\.)?)'),
    RunnerSpec(('cargo', 'test'), _CARGO_ROW, report='cargo', target_pattern=r'[\w-]+',
               target_flag='--test', switch_flags=('--no-fail-fast',), partition_flag='--no-fail-fast'),
))


def _validate_serialized_spec(spec):
    # Model-provided regexes are not general regex programs. Reuse trusted
    # report grammars, or accept a bounded grammar for one-row reports.
    if (not spec.command_prefix or any(not re.fullmatch(r'[\w./-]+', x) for x in spec.command_prefix)
            or set(spec.passing) & set(spec.failing)):
        raise ValueError('invalid prefix or statuses')
    if any(spec == adapter.spec for adapter in _DECLARATIVE):
        return
    if spec.report == 'unittest':
        if replace(spec, command_prefix=_DJANGO_SPEC.command_prefix) != _DJANGO_SPEC:
            raise ValueError('unsupported unittest grammar or options')
        return
    if spec != RunnerSpec(spec.command_prefix, spec.unit_pattern, passing=spec.passing, failing=spec.failing,
                          python=spec.python):
        raise ValueError('custom row reports accept only literal positional targets')
    unit = r'\(\?P<unit>\[(?:\\w|[a-zA-Z0-9._:/-]){1,30}\]\+\)'
    status = r'\(\?P<status>[A-Za-z0-9_-]+(?:\|[A-Za-z0-9_-]+)*\)'
    literal = r'[ A-Za-z0-9_:=-]{1,40}'
    if (not re.fullmatch(rf'(?:{unit}{literal}{status}|{status}{literal}{unit})', spec.unit_pattern)
            or any(not re.fullmatch(r'[A-Za-z0-9_-]{1,32}', s) for s in (*spec.passing, *spec.failing))):
        raise ValueError('unsafe row pattern or status')


def runner_spec_template(entry):
    if entry in ('tests/runtests.py', 'runtests.py'):
        return replace(_DJANGO_SPEC, command_prefix=(entry,))
    prefix = (entry,) if entry == 'bin/test' else ('./' + entry,)
    return RunnerSpec(prefix, r'(?P<unit>[\w.-]+) (?P<status>PASS|FAIL)', python=entry == 'bin/test')


def registry_with_runner_specs(specs, workspace):
    adapters = tuple(DeclarativeRunnerAdapter(spec, root=workspace) for spec in specs)
    return AdapterRegistry((*DEFAULT_REGISTRY.adapters[:-1], *adapters, DEFAULT_REGISTRY.adapters[-1])), adapters


DEFAULT_REGISTRY = AdapterRegistry((PytestAdapter(), PylintAdapter(), *_DECLARATIVE, _GenericAdapter()))
