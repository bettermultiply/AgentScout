"""Offline planning of verification reuse, independent of policy/tool state.

The caller must establish identical source, dependencies, environment and runner
configuration for the *inner* invocations (including any stash boundary). Units
must be independent and safe to run as a subset. Supply complete combined output
and the exit status of the inner process, not shell/filter status or annotations.
"""

from collections import Counter
from collections.abc import Sequence
from dataclasses import dataclass, replace
from functools import lru_cache
import hashlib
import inspect
import json
import os
from pathlib import Path, PurePosixPath
import posixpath
import re
import shlex
import subprocess
import sys
import tempfile
import time
from typing import Protocol


@dataclass(frozen=True)
class CachedRun:
    command: str
    output_text: str
    exit_code: int
    truncated: bool = False
    is_error: bool | None = None  # Tool status, when available; distinct from process exit status.


@dataclass(frozen=True)
class TestUnit:
    nodeid: str
    status: str
    traceback: str = ''
    detail: str = ''


@dataclass(frozen=True)
class ReplayPlan:
    command: str  # Shell command reading a single text stream or the ordered ToolReuse JSON envelope on stdin.
    category: str
    units: tuple[TestUnit, ...]  # Attributed candidate outcomes; collection computes the intersection.
    needs_collection: bool  # The replay must collect authority units, even if no test ends up executing.
    used_indices: tuple[int, ...] = ()  # Ordered input positions in the original cache list.


class TestFrameworkAdapter(Protocol):
    def prepare(self, command: str, workspace: str) -> str | None: ...

    def match(self, cached: CachedRun | Sequence[CachedRun], command: str, workspace: str) -> ReplayPlan | None: ...


@dataclass(frozen=True)
class AdapterRegistry:
    adapters: tuple[TestFrameworkAdapter, ...]

    def prepare(self, command: str, workspace: str) -> str | None:
        return next((result for a in self.adapters if (result := a.prepare(command, workspace))), None)

    def match(self, cached: CachedRun | Sequence[CachedRun], command: str, workspace: str,
              *, before_stash_only: bool = False) -> ReplayPlan | None:
        runs = _sources(cached)
        if not any(_usable(run) for run in runs):
            return None
        if _unsafe_redirect(command, workspace):
            return None
        authority = _stash(command, workspace)
        if authority:
            if before_stash_only:
                return None
            command = authority[0] + authority[2]
        elif (compound := _split_compound(command, workspace)) is not None:
            prefix, segments = compound
            stash_at = next((index for index, (segment, _) in enumerate(segments)
                             if re.match(r'\s*git[ \t]+stash(?:[ \t]+push(?=[ \t]|$)|(?=[ \t]*(?:-|$)))',
                                         segment)), len(segments))
            active = segments[:stash_at]
            after_stash = segments[stash_at + 1:]
            from .verification import is_non_mutating_verification
            if not active:
                return None
            if before_stash_only:
                preamble = prefix + ''.join(segment + sep for segment, sep in active[:-1]) + active[-1][0]
                if stash_at == len(segments) or not is_non_mutating_verification(preamble):
                    return None
            if (not _readonly_segments(active)
                    or (stash_at < len(segments) - 1
                        and not any(is_non_mutating_verification(segment.strip())
                                    for segment, _ in after_stash))):
                return None
            plans = [self.match(cached, prefix + segment, workspace) for segment, _ in active]
            matched = [plan for plan in plans if plan and plan.category != 'legacy exact']
            if not matched:
                return None
            used = tuple(sorted({i for plan in matched for i in plan.used_indices}))
            multiple = len(matched) > 1
            parts = []
            for index, (segment, separator) in enumerate(segments):
                plan = plans[index] if index < len(plans) else None
                if plan in matched:
                    segment = plan.command[len(prefix):]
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
                parts.append(segment + separator)
            replay = ''.join(parts)
            if multiple:
                replay = ('( _ascout_input=$(mktemp) || exit $?; '
                          'trap \'rm -f -- "$_ascout_input"\' EXIT; '
                          'cat > "$_ascout_input" || exit $?; ' + replay + ' )')
            return ReplayPlan(prefix + replay, 'compound', tuple(unit for plan in matched for unit in plan.units),
                              any(plan.needs_collection for plan in matched), used)
        elif before_stash_only:
            return None
        runs = tuple(replace(run, command=stash[0] + stash[2]) if (stash := _stash(run.command, workspace)) else run
                     for run in runs)
        fingerprints = tuple(_fingerprint(run) if _usable(run) else None for run in runs)
        source_arg = runs[0] if isinstance(cached, CachedRun) else runs
        plan = next((result for adapter in self.adapters
                     if (result := adapter.match(source_arg, command, workspace))), None)
        if plan is None:
            # Preserve the established command-level matcher as a conservative
            # compatibility floor. New adapters may add stricter attribution,
            # but they must not reject a reuse the old matcher already proved.
            from .verification import match_verification_calls
            for index, run in reversed(tuple(enumerate(runs))):
                if fingerprints[index] is None:
                    continue
                result = match_verification_calls(
                    [{'name': 'bash', 'arguments': {'command': run.command}}],
                    [{'name': 'bash', 'arguments': {'command': command}}],
                    workspace=workspace,
                )
                if result.get('matched'):
                    shell = _shell(command, workspace)
                    if shell is None and (legacy := _legacy_command(command, workspace)):
                        shell = legacy[1]
                    if shell is None:
                        continue
                    plan = ReplayPlan(_script(shell, '_copy_replay',
                                              ((fingerprints[index],), (0,), shell.argv)),
                                      'legacy exact', (), False, (index,))
                    break
        if plan and authority:
            if not plan.command.startswith(authority[0]):
                return None
            plan = replace(plan, command=_restore_stash(authority, plan.command[len(authority[0]):]))
        return plan


def _sources(cached):
    return (cached,) if isinstance(cached, CachedRun) else tuple(cached)


def _usable(run):
    return not run.truncated and type(run.exit_code) is int and 0 <= run.exit_code < 126


def _digest(text):
    return hashlib.sha256(text.encode()).hexdigest()


def _stdin(sources):
    """Bind input to the planned runs, including order and exit status."""
    raw = sys.stdin.buffer.read().decode('utf-8', errors='replace')
    if len(sources) == 1 and sources[0] and _digest(raw) == sources[0][1]:
        return [raw]
    try:
        rows = json.loads(raw)['sources']
    except (ValueError, KeyError, TypeError):
        return [None] * len(sources)
    if not isinstance(rows, list) or len(rows) != len(sources):
        return [None] * len(sources)
    return [row['text'] if (source and isinstance(row, dict) and
                            type(row.get('exit_code')) is int and row['exit_code'] == source[0] and
                            type(row.get('is_error')) is bool and
                            (source[2] is None or row['is_error'] == source[2]) and
                            isinstance(row.get('text'), str) and _digest(row['text']) == source[1]) else None
            for source, row in zip(sources, rows)]


def _fingerprint(run):
    return run.exit_code, _digest(run.output_text), run.is_error


@lru_cache(maxsize=1)
def _script_source():
    get_source = getattr(globals().get('__loader__'), 'get_source', None)
    if get_source is not None:
        try:
            if source := get_source(__name__):
                return source
        except (ImportError, OSError):
            pass
    if module := sys.modules.get(__name__):
        try:
            return inspect.getsource(module)
        except (OSError, TypeError):
            pass
    return Path(__file__).read_text(encoding='utf-8')


def _script(shell, function, config):
    # The executor need not have the Python package installed.
    source = _script_source()
    inner = shlex.join((sys.executable, '-c', source + f'\n{function}({config!r})'))
    return shell.prefix + inner + shell.suffix


def _copy_replay(config):
    sources, indices, fallback = config
    inputs = _stdin(sources)
    for index in indices:
        if inputs[index] is not None:
            sys.stdout.write(inputs[index])
            sys.exit(sources[index][0])
    os.execvp(fallback[0], fallback)


# A deliberately restricted shell grammar. Keep the exact authority suffix;
# never reconstruct it from shlex (which loses quoting around operators).
# Consume each unquoted character once: nesting two + quantifiers here
# exponentially backtracks when a long cd prefix is followed by a non-stash command.
_WORD = r"(?:[\w./:@%+,=~-]|'[^'\n]*'|\"[^\"$`\\\n]*\")+"
_TOKEN = re.compile(rf"2>&1|>>?|&&|;|\||\$\?|{_WORD}")
_READONLY = {'grep', 'tail', 'head', 'sed'}
_PATH = re.compile(r'[\w./+-]+')


def _words(text):
    tokens = []
    end = 0
    for match in _TOKEN.finditer(text):
        if text[end:match.start()].strip():
            return []
        raw = match[0]
        attached = tokens and match.start() == end
        if raw.startswith('~') or (attached and not (
                raw in {';', '&&'} or tokens[-1][0] in {';', '&&', '>', '>>'}
                or tokens[-1][0] == 'EXIT=' and raw == '$?')):
            return []
        tokens.append((raw, match.start()))
        end = match.end()
    return tokens if not text[end:].strip() else []


def _split_compound(command, workspace):
    # Split only unquoted shell separators. Newlines inside quotes remain part
    # of the command passed to the adapter.
    separators = []
    quote = None
    escaped = False
    index = 0
    while index < len(command):
        char = command[index]
        if escaped:
            escaped = False
        elif char == '\\' and quote != "'":
            escaped = True
        elif quote:
            if char == quote:
                quote = None
        elif char in "'\"":
            quote = char
        elif char == '\0' or char == '\r':
            return None
        elif char == '\n' or char == ';':
            separators.append((index, index + 1))
        elif command.startswith('&&', index):
            separators.append((index, index + 2))
            index += 1
        index += 1
    if quote or not separators:
        return None
    prefix = ''
    first_start = 0
    first = command[:separators[0][0]].strip()
    if first.startswith('cd '):
        cd_match = re.fullmatch(r'cd[ \t]+(.+?)[ \t]*', first)
        if not cd_match or not _shell(f'cd {cd_match.group(1)} && true', workspace):
            return None
        prefix = command[:separators[0][1]]
        first_start = separators[0][1]
        separators = separators[1:]
    if not separators:
        return None
    segments = []
    start = first_start
    for separator_start, separator_end in separators:
        segment = command[start:separator_start].rstrip()
        if not segment:
            return None
        segments.append((segment, command[start + len(segment):separator_end]))
        start = separator_end
    segment = command[start:]
    if not segment.strip():
        return None
    segments.append((segment, ''))
    if _shell(command, workspace) is not None:
        return None
    return prefix, segments


def _readonly_segments(segments):
    from .info_match import is_readonly_action
    from .verification import is_non_mutating_verification

    for segment, _ in segments:
        segment = segment.strip()
        safe_segment, _ = _temporary_redirect(segment)
        if is_non_mutating_verification(safe_segment):
            continue
        # A read-only observation may itself feed a stream-only filter.
        from .shell_split import split_pipeline_stages
        tokens = [word for word, _ in _words(safe_segment.strip())]
        stages = split_pipeline_stages(safe_segment) if '|' in tokens else ()
        if len(stages) > 1 and is_readonly_action('bash', {'command': stages[0]}):
            from .verification import _readonly_pipe_stage, _stage_words
            if all((words := _stage_words(stage)) and _readonly_pipe_stage(words[0], words[1:])
                   for stage in stages[1:]):
                continue
        if not tokens:
            stripped = safe_segment.strip()
            if stripped.startswith('echo ') or stripped.startswith('python -c '):
                continue
            return False
        if tokens and ('pytest' in tokens or tokens[0] == 'pytest'):
            continue
        if tokens and tokens[0] in {'cat', 'grep', 'tail', 'head', 'wc', 'cut', 'sort', 'tr'} and all(
                token.startswith('-') or token.startswith('/') or token in {'--'}
                for token in tokens[1:]):
            continue
        if tokens[0] in {'cat', 'tail', 'head'} and all(
                token.startswith('-') or token.startswith('/tmp/') or token.startswith('/var/tmp/')
                for token in tokens[1:]):
            continue
        if (tokens[0] == 'echo' and not any(word == '|' for word in tokens)
                or is_readonly_action('bash', {'command': segment})):
            continue
        return False
    return True


@dataclass(frozen=True)
class _Shell:
    argv: tuple[str, ...]
    cwd: str
    prefix: str
    suffix: str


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


def _shell(command, workspace):
    if any(c in command for c in '\n\r\0') or not posixpath.isabs(workspace):
        return None
    tokens = _words(command)
    raw = [t[0] for t in tokens]
    prefix = ''
    cwd = posixpath.normpath(workspace)
    if len(raw) >= 4 and raw[0] == 'cd' and raw[2] == '&&':
        directory = shlex.split(raw[1])[0]
        if not directory or directory.startswith('-') or '..' in PurePosixPath(directory).parts:
            return None
        cwd = posixpath.normpath(posixpath.join(cwd, directory))
        if not (cwd == workspace.rstrip('/') or cwd.startswith(workspace.rstrip('/') + '/')):
            return None
        prefix = command[:tokens[3][1]]
        raw, tokens = raw[3:], tokens[3:]
    operators = {'2>&1', '>', '>>', '|', '&&', ';', '$?'}
    split = next((i for i, x in enumerate(raw) if x in operators), len(raw))
    argv = tuple(shlex.split(' '.join(raw[:split])))
    rest = raw[split:]
    if rest[:1] in (['>'], ['>>']):
        if len(rest) < 2 or rest[1] in operators:
            return None
        rest = rest[2:]
    if rest[:1] == ['2>&1']:
        rest = rest[1:]
    while rest[:1] == ['|']:
        end = next((i for i in range(1, len(rest)) if rest[i] in operators), len(rest))
        stage = rest[1:end]
        if not stage or stage[0] not in _READONLY:
            return None
        # grep pattern and line-count options only, never file operands.
        args = tuple(shlex.split(' '.join(stage[1:])))
        if stage[0] == 'grep':
            flags = r'-(?:[EFivnqx]|[ABC][0-9]+)'
            if not args or args[-1].startswith('-') or any(not re.fullmatch(flags, x) for x in args[:-1]):
                return None
        elif stage[0] == 'sed':
            from .verification import _readonly_pipe_stage
            if not _readonly_pipe_stage('sed', list(args)):
                return None
        elif not (not args or re.fullmatch(r'-\d+', ' '.join(args)) or re.fullmatch(r'-n \d+', ' '.join(args))):
            return None
        rest = rest[end:]
    if rest and not (rest == ['&&', 'echo', 'EXIT=', '$?'] or rest == ['&&', 'echo', '$?']):
        return None
    suffix = ' ' + command[tokens[split][1]:] if split < len(tokens) else ''
    if not argv:
        return None
    return _Shell(argv, cwd, prefix, suffix)


def _unsafe_redirect(command, workspace):
    for match in re.finditer(r'(?:>{1,2})[ \t]+([^\s;]+)', command):
        path = match.group(1).strip('"\'')
        if path.startswith('/tmp/') or path.startswith('/var/tmp/'):
            if path.startswith(workspace.rstrip('/') + '/'):
                return True
            continue
        return True
    return False


def _temporary_redirect(command):
    match = re.search(r'[ \t]+(?:2>&1[ \t]+)?(?:>{1,2})[ \t]+(?:/tmp|/var/tmp)/[^\s;]+(?:[ \t]+2>&1)?[ \t]*$', command)
    if not match:
        return command, ''
    return command[:match.start()].rstrip(), command[match.start():]


def _parse(command, workspace):
    clean, redirect = _temporary_redirect(command)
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
    from .verification import _unwrap_timeout
    argv = tuple(_unwrap_timeout(shell.argv))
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


_ANSI = re.compile(r'\x1b\[[0-?]*[ -/]*[@-~]')
_SUMMARY = re.compile(r'((?:(?:\d+ [a-z]+|no tests ran)(?:, )?)+) in [\d.]+s')
_UNIT = re.compile(r'^(\S[^\n]*?::[^\n]+?) (PASSED|FAILED|SKIPPED|XFAIL|XPASS)(?: \((.*?)\))?(?:\s*\[\s*\d+%\])?\s*$')
_SECTION = re.compile(r'^=+ (.*?) =+$')
_TRACE = re.compile(r'^_+ (.*?) _+$')


def _report(output, code, selected=None, first=False):
    lines = _ANSI.sub('', output).splitlines()
    last = next((i for i in range(len(lines) - 1, -1, -1) if lines[i].strip()), -1)
    summary = _SUMMARY.fullmatch(lines[last].strip('= ')) if last >= 0 else None
    if not summary or code not in (0, 1, 5):
        return None
    counts = Counter({key: int(value) for value, key in re.findall(r'(\d+) ([a-z]+)', summary[1])})
    if (set(counts) - {'passed', 'failed', 'skipped', 'xfailed', 'xpassed', 'deselected', 'warning', 'warnings'} or
            (code == 1) != bool(counts['failed']) or
            (code == 5) != (not any(counts[key] for key in ('passed', 'failed', 'skipped', 'xfailed', 'xpassed')))):
        return None
    rows, traces, details = [], [], {}
    section = ''
    trace = None
    for line in lines[:last]:
        if m := _SECTION.fullmatch(line):
            section, trace = m[1], None
        elif section == 'FAILURES':
            if m := _TRACE.fullmatch(line):
                trace = [m[1], line]
                traces.append(trace)
            elif trace is not None:
                trace.append(line)
        elif section == 'short test summary info':
            if line.startswith('FAILED '):
                node, _, detail = line[7:].partition(' - ')
                details[node] = detail
        elif m := _UNIT.fullmatch(line):
            rows.append(TestUnit(m[1], m[2], detail=m[3] or ''))
    if selected is not None:
        n = counts['passed'] + counts['failed']
        covered = selected[:n]
        if (len(covered) != n or not details.keys() <= set(covered) or
                (first and details and (len(details) != 1 or covered[-1] not in details)) or
                (len(selected) != n and not (first and details))):
            return counts, None
        rows = [TestUnit(node, 'FAILED' if node in details else 'PASSED') for node in covered]
    statuses = {'PASSED': 'passed', 'FAILED': 'failed', 'SKIPPED': 'skipped', 'XFAIL': 'xfailed', 'XPASS': 'xpassed'}
    observed = Counter(statuses[u.status] for u in rows)
    if any(observed[key] != counts[key] for key in statuses.values()) or len({u.nodeid for u in rows}) != len(rows):
        return counts, None
    failures = [u for u in rows if u.status == 'FAILED']
    if len(traces) != len(failures) or set(details) != {u.nodeid for u in failures}:
        return counts, None
    mapped = {}
    for unit, (heading, *body) in zip(failures, traces):
        components = unit.nodeid.split('::')
        if heading not in (components[-1], '.'.join(components[1:])):
            return counts, None
        mapped[unit.nodeid] = '\n'.join(body).rstrip()
    return counts, tuple(TestUnit(u.nodeid, u.status, mapped.get(u.nodeid, ''), details.get(u.nodeid, u.detail)) for u in rows)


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
            return False
        if (compound := _split_compound(command, workspace)) is not None:
            prefix, segments = compound
            if not _readonly_segments(segments):
                return False
            # Compound commands may put verification after setup, status output,
            # or a stash boundary. Match the verification segment in context.
            for segment, _ in segments:
                b = _parse(prefix + segment, workspace)
                if b is not None and '>' not in b.suffix.replace('2>&1', '') and _pytest_overlap(a, b):
                    return True
            return False
        b = _parse(command, workspace)
        return b is not None and '>' not in b.suffix.replace('2>&1', '') and _pytest_overlap(a, b)

    def match(self, cached: CachedRun | Sequence[CachedRun], command: str, workspace: str) -> ReplayPlan | None:
        b = _parse(command, workspace)
        if b is None:
            return None
        runs = _sources(cached)
        config = [None] * len(runs)
        fingerprints = tuple(_fingerprint(run) if _usable(run) else None for run in runs)
        all_units = []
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
                                  'exact', units or (), False, (index,))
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
            category = 'overlap' if category else source_category
        if not category:
            return None
        needs_collection = any(spec and (not spec[2] or spec[1]) for spec in config)
        used = tuple(i for i, spec in enumerate(config) if spec is not None)
        script = _script(b, '_pytest_replay', (tuple(fingerprints[i] for i in used), [config[i] for i in used],
                                              b.argv, b.verbosity, b.first))
        return ReplayPlan(script, category, tuple(_merge_units((all_units,)).values()), bool(needs_collection), used)


def _merge_units(groups):
    # Conflicting outcomes are not evidence of coverage.
    units, conflicts = {}, set()
    for group in groups:
        for unit in group:
            previous = units.setdefault(unit.nodeid, unit)
            if (previous.status, previous.detail) != (unit.status, unit.detail):
                conflicts.add(unit.nodeid)
    return {node: unit for node, unit in units.items() if node not in conflicts}


def _stash(command, workspace):
    # Only recognize a complete push/check/pop envelope, never a lone git mutation.
    match = re.fullmatch(
        rf'\s*(cd[ \t]+{_WORD}[ \t]*&&[ \t]*)?'
        r'(git stash(?: push)?(?:[ \t]+(?:-q|--quiet|-u|--include-untracked))*)[ \t]*&&[ \t]*'
        r'(.+?)[ \t]*(;|&&)[ \t]*(git stash pop(?:[ \t]+(?:-q|--quiet|--index))*)[ \t]*', command)
    if match:
        prefix, push, inner, separator, pop = match.groups()
        if not prefix or _shell(prefix + 'true', workspace):
            return prefix or '', push, inner, separator, pop
    return None


def _restore_stash(stash, command):
    prefix, push, _, separator, pop = stash
    return (prefix + "( _ascout_before=$(git rev-parse -q --verify refs/stash); "
            f"{push} || exit $?; "
            "_ascout_after=$(git rev-parse -q --verify refs/stash); "
            f"( {command} ); _ascout_status=$?; _ascout_restore=0; "
            "if [ \"$_ascout_before\" != \"$_ascout_after\" ]; then "
            f"[ \"$(git rev-parse -q --verify refs/stash)\" = \"$_ascout_after\" ] && {pop}; "
            "_ascout_restore=$?; fi; "
            "[ \"$_ascout_restore\" -eq 0 ] || exit \"$_ascout_restore\"; "
            + ('exit "$_ascout_status" )' if separator == '&&' else 'exit 0 )'))


@lru_cache(maxsize=1024)
def _legacy_command(command, workspace):
    # Use the existing shell recognizer rather than maintaining a second set of
    # normalization rules for env/timeout/interpreter flags and generic runners.
    from . import verification as legacy

    batch = legacy._command(command)
    core = _shell(command, workspace)
    if core:
        end = len(command) - len(core.suffix.removeprefix(' '))
        first = command[len(core.prefix):end].rstrip()
        inner = core.prefix + first
        signature = legacy.normalize_verification_command(inner)
        if signature is not None:
            return signature, replace(core, argv=('bash', '-c', first))
    stripped = command.strip()
    checked = stripped
    if (not batch or len(batch.checks) != 1 or batch.observations or batch.has_scratch_setup):
        # Keep validated status annotations outside the runner, where Bash
        # still has the replayed process's $? and PIPESTATUS.
        head, sep, display = stripped.rpartition(';')
        display = display.strip()
        if not sep or not (re.fullmatch(legacy._STATUS_ECHO, display) or
                           re.fullmatch(legacy._STATUS_PRINTF, display) or
                           re.fullmatch(r'echo[ \t]+(?:[\w.:-]+\s*)?=?\$\?|echo[ \t]+"[\w .:=/-]*\$\?[\w .:=/-]*"', display)):
            return None
        if not (batch := legacy._command(head)) or len(batch.checks) != 1 or batch.observations or batch.has_scratch_setup:
            return None
        checked = head
    (signature, directories), = batch.checks
    if not legacy._directories_in_workspace(directories, workspace):
        return None
    parts = iter(legacy._parts(stripped))
    start = 0
    for _ in directories:
        part, _ = next(parts)
        match = re.match(r'\s*' + re.escape(part) + r'\s*(?:&&|\n|;)\s*', stripped[start:])
        if not match:
            return None
        start += match.end()
    rest = stripped[start:]
    checked_rest = checked[start:]
    end = next((tok.start() for tok in legacy.shell._shell_tokens(checked_rest)
                if tok['operator'] in {'2>&1', '>', '|'}), len(checked_rest))
    first = checked_rest[:end].rstrip()
    if not first or legacy._signature(first) != signature:
        return None
    name, args, targets, environment = signature
    normalized = name, args, targets if not environment else (targets, environment)
    cwd = legacy._directory(directories, workspace)
    return normalized, _Shell(('bash', '-c', first), cwd, stripped[:start], rest[len(first):])


class _GenericAdapter:
    def prepare(self, command, workspace):
        return None

    def match(self, cached, command, workspace):
        result = _legacy_command(command, workspace)
        if result is None:
            return None
        signature, authority = result
        # PytestAdapter gets first refusal when it can attribute ordinary pytest
        # output.  If its grammar does not cover a legacy wrapper, retain the
        # generic exact replay path used by the old matcher.
        from .verification import _OUTPUT_TRUNCATION

        runs = _sources(cached)
        sources = [None] * len(runs)
        indices = []
        parsed = _parse(command, workspace)
        for index, run in enumerate(runs):
            if parsed and _parse(run.command, workspace):
                # A supported pytest invocation needs an attributable report,
                # not a generic copy of an incomplete or inconsistent stream.
                continue
            if not _usable(run) or _OUTPUT_TRUNCATION.search(run.output_text) or (previous := _legacy_command(run.command, workspace)) is None:
                continue
            old_signature, shell = previous
            if (old_signature, shell.cwd) != (signature, authority.cwd) or shell.suffix.strip() not in {'', '2>&1'}:
                continue
            sources[index] = _fingerprint(run)
            indices.append(index)
        if indices:
            # Repeated executions can differ only in timing or presentation.
            # The newest usable source is sufficient for exact replay.
            index = indices[-1]
            return ReplayPlan(_script(authority, '_copy_replay', ((sources[index],), (0,), authority.argv)),
                              'exact', (), False, (index,))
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


def _target_args(args, values, switches, target_flag=None, exclusions=()):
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
    return tuple(options), tuple(dict.fromkeys(targets)), tuple(excluded)


def _file_id(cwd, path):
    return posixpath.relpath(posixpath.normpath(posixpath.join(cwd, path)), cwd)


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


_PYLINT_BITS = dict(F=1, E=2, W=4, R=8, C=16, I=0)
_PYLINT_LINE = re.compile(r'(?P<path>[^:\n]+):\d+:\d+: (?P<kind>[FEWRCI])\d{4}: .+')


def _unit_report(rule, cwd, targets, text, code):
    kind, *data = rule
    if kind == 'pylint':
        exit_zero, = data
        lines = {unit: [] for unit in targets}
        bits = dict.fromkeys(targets, 0)
        header = ''
        for line in _ANSI.sub('', text).splitlines():
            if line.startswith('************* Module '):
                header = line
            elif match := _PYLINT_LINE.fullmatch(line):
                unit = _file_id(cwd, match['path'])
                if unit not in lines:
                    return None
                if header and header not in lines[unit]:
                    lines[unit].append(header)
                lines[unit].append(line)
                bits[unit] |= _PYLINT_BITS[match['kind']]
            elif line.strip() and not (re.fullmatch(r'-+', line) or line.startswith('Your code has been rated at ')):
                return None
        units = {u: TestUnit(u, str(bits[u]), detail='\n'.join(lines[u])) for u in targets}
    else:
        pattern, passing, failing = data
        exit_zero = False
        units = {}
        for line in text.splitlines():
            if not (match := re.fullmatch(pattern, line)):
                return None
            unit, status = match['unit'], match['status']
            if unit in units or status not in passing + failing:
                return None
            units[unit] = TestUnit(unit, str(int(status in failing)), detail=line)
        if set(units) != set(targets):
            return None
    return units if _unit_code(units.values(), exit_zero) == code else None


def _unit_code(units, exit_zero):
    code = 0
    if not exit_zero:
        for unit in units:
            code |= int(unit.status)
    return code


def _target_replay(config):
    sources, candidates, argv, base, target_flag, target_equals, required, rule = config
    cwd = os.getcwd()
    groups = []
    for source, targets, output in zip(sources, candidates, _stdin(sources)):
        if targets and output is not None:
            units = _unit_report(rule, cwd, targets, output, source[0])
            if units is not None:
                groups.append(units.values())
    reused = _merge_units(groups)
    remaining = tuple(unit for unit in required if unit not in reused)
    if len(remaining) == len(required):
        os.execvp(argv[0], argv)
    if remaining:
        args = (remaining if not target_flag else
                tuple(f'{target_flag}={unit}' for unit in remaining) if target_equals else
                tuple(word for unit in remaining for word in (target_flag, unit)))
        process = subprocess.run((*base, *args), stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                                 stderr=subprocess.STDOUT, text=True, errors='replace')
        if posixpath.basename(base[0]) == 'timeout' and process.returncode >= 124:
            sys.stdout.write(process.stdout)
            sys.exit(process.returncode)
        fresh = _unit_report(rule, cwd, remaining, process.stdout, process.returncode)
        if fresh is None:
            # A CLI/collection error cannot be safely partitioned. Do not hide
            # it or repeat the remainder, but retain known reused failures.
            sys.stdout.write(process.stdout)
            reused_code = _unit_code((reused[u] for u in required if u in reused), rule == ('pylint', True))
            sys.exit(max(1, process.returncode) | reused_code)
        reused.update(fresh)
    ordered = [reused[unit] for unit in required]
    for unit in ordered:
        if unit.detail:
            print(unit.detail)
    sys.exit(_unit_code(ordered, rule == ('pylint', True)))


class DeclarativeRunnerAdapter:
    def __init__(self, spec: RunnerSpec):
        if (not spec.command_prefix or not {'unit', 'status'} <= re.compile(spec.unit_pattern).groupindex.keys()
                or set(spec.passing) & set(spec.failing)):
            raise ValueError('runner needs a command prefix and unambiguous unit/status captures')
        self.spec = spec

    def prepare(self, command, workspace):
        return None

    def _parse(self, shell):
        spec = self.spec
        n = len(spec.command_prefix)
        if shell.argv[:n] != spec.command_prefix:
            return None
        parsed = _target_args(shell.argv[n:], spec.value_flags, spec.switch_flags, spec.target_flag,
                              (spec.exclude_flag,) if spec.exclude_flag else ())
        if parsed is None:
            return None
        options, targets, excluded = parsed
        targets = tuple(unit for unit in targets if all(unit != item for _, item in excluded))
        base = (*spec.command_prefix, *(word for flag, val in options for word in ((flag,) if val is None else (flag, val))))
        return base, targets, spec.target_flag, spec.target_equals, ('rows', spec.unit_pattern, spec.passing, spec.failing), ()

    def match(self, cached, command, workspace):
        return _target_plan(self._parse, cached, command, workspace)


class PylintAdapter:
    """Partition text diagnostics for file-local Pylint configurations.

    With the default evaluation and --fail-under=10 (the default), diagnostic
    status bits can be combined. Other score thresholds are not composable.
    Output contains diagnostics, not a synthesized global score. The caller must
    use default discovery settings and disable checkers whose behavior depends
    on the partition, such as duplicate-code.
    """
    def prepare(self, command, workspace):
        return None

    def _parse(self, shell):
        from .verification import _unwrap_timeout
        argv = tuple(_unwrap_timeout(shell.argv))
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
        return base, files, None, False, ('pylint', exit_zero), exclude_args

    def match(self, cached, command, workspace):
        return _target_plan(self._parse, cached, command, workspace)


def _target_plan(parse, cached, command, workspace):
    if (shell := _shell(command, workspace)) is None or (required := parse(shell)) is None:
        return None
    base, targets, flag, equals, rule, selection = required
    required_set = set(targets)
    runs = _sources(cached)
    sources, candidates, groups = [None] * len(runs), [None] * len(runs), []
    for index, run in enumerate(runs):
        if (not _usable(run) or (previous := _shell(run.command, workspace)) is None or previous.cwd != shell.cwd
                or previous.suffix.strip() not in {'', '2>&1'} or (candidate := parse(previous)) is None):
            continue
        got_base, got_targets, got_flag, got_equals, got_rule, _ = candidate
        if (got_base, got_flag, got_equals, got_rule) != (base, flag, equals, rule) or required_set.isdisjoint(got_targets):
            continue
        if (units := _unit_report(rule, shell.cwd, got_targets, run.output_text, run.exit_code)) is None:
            continue
        sources[index], candidates[index] = _fingerprint(run), got_targets
        groups.append(units.values())
    union = _merge_units(groups)
    covered = tuple(union[unit] for unit in targets if unit in union)
    if not covered:
        return None
    # Normalize only for matching: the actual remainder must retain the
    # authority command's timeout wrapper and its options.
    from .verification import _unwrap_timeout
    wrapper = shell.argv[:len(shell.argv) - len(_unwrap_timeout(shell.argv))] if rule[0] == 'pylint' else ()
    used = tuple(i for i, source in enumerate(sources) if source is not None)
    config = ([sources[i] for i in used], [candidates[i] for i in used], shell.argv,
              (*wrapper, *base, *selection), flag, equals, targets, rule)
    return ReplayPlan(_script(shell, '_target_replay', config), 'overlap', covered, False, used)


DEFAULT_REGISTRY = AdapterRegistry((PytestAdapter(), PylintAdapter(), _GenericAdapter()))


# Loaded in the original pytest process. By waiting until collection is done,
# this only changes which selected tests execute, not how pytest selects them.
_PLUGIN = '''
import json, os
from pathlib import Path

def pytest_collection_finish(session):
    if session.testsfailed:
        return
    path = Path(os.environ['ASCOUT_PYTEST_SELECTION'])
    by_root = json.loads(path.read_text())
    selected = [item.nodeid for item in session.items]
    if len(set(selected)) != len(selected):
        return
    limit = session.config.option.maxfail
    first = limit == 1
    root = str(session.config.rootpath)
    if by_root is None:
        if limit in (None, 0, 1):
            path.write_text(json.dumps({'selected': selected, 'first': first, 'root': root}))
        return
    if limit not in (None, 0, 1):
        return
    path.write_text(json.dumps({'selected': selected, 'first': first, 'root': root}))
    outcomes = by_root.get(root, {})
    remaining = []
    for item in session.items:
        if item.nodeid not in outcomes:
            remaining.append(item)
        elif first and outcomes[item.nodeid] == 'FAILED':
            break
    session.items[:] = remaining
'''


def _render(units, verbosity, deselected, elapsed, *, first=False, warnings=(), warning_count=0):
    statuses = {'PASSED': ('passed', '.'), 'FAILED': ('failed', 'F'), 'SKIPPED': ('skipped', 's'),
                'XFAIL': ('xfailed', 'x'), 'XPASS': ('xpassed', 'X')}
    if verbosity > 0:
        for i, unit in enumerate(units, 1):
            reason = f' ({unit.detail})' if unit.detail and unit.status not in ('PASSED', 'FAILED') else ''
            print(f'{unit.nodeid} {unit.status}{reason} [{i * 100 // len(units):3d}%]')
    elif units and verbosity >= -1:
        print(''.join(statuses[u.status][1] for u in units) + ' [100%]')
    failed = [u for u in units if u.status == 'FAILED']
    if failed:
        print('=================================== FAILURES ===================================')
        for u in failed:
            print(u.traceback)
        print('=========================== short test summary info ============================')
        for u in failed:
            print('FAILED ' + u.nodeid + (' - ' + u.detail if u.detail else ''))
    if warnings:
        print('\n'.join(warnings))
    if failed and first:
        print('!!!!!!!!!!!!!!!!!!!!!!!!!! stopping after 1 failures !!!!!!!!!!!!!!!!!!!!!!!!!!!')
    counts = Counter(statuses[u.status][0] for u in units)
    counts.update({'deselected': deselected, 'warning' if warning_count == 1 else 'warnings': warning_count})
    labels = ('failed', 'passed', 'skipped', 'xfailed', 'xpassed', 'deselected', 'warning', 'warnings')
    summary = ', '.join(f'{counts[label]} {label}' for label in labels if counts[label]) or 'no tests ran'
    if verbosity >= -1 or failed:
        print(f'{summary} in {elapsed:.2f}s')
    return 1 if failed else 0 if units else 5


def _warnings(output):
    lines = []
    for line in _ANSI.sub('', output).splitlines():
        section = _SECTION.fullmatch(line)
        if section and section[1] == 'warnings summary':
            lines.append(line)
        elif lines:
            if section or line.startswith('!!!') or _SUMMARY.fullmatch(line.strip('= ')):
                break
            lines.append(line)
    return lines


def _pytest_replay(config):
    start = time.monotonic()
    sources, specs, argv, verbosity, first = config
    outputs = _stdin(sources)
    with tempfile.TemporaryDirectory() as temp:
        plugin = '_ascout_pytest_selection'
        Path(temp, plugin + '.py').write_text(_PLUGIN, encoding='utf-8')
        state = Path(temp, 'selection.json')
        env = dict(os.environ, ASCOUT_PYTEST_SELECTION=str(state))
        env['PYTHONPATH'] = os.pathsep.join(filter(None, (temp, env.get('PYTHONPATH'))))
        groups = {}
        for source, spec, output in zip(sources, specs, outputs):
            if not spec or output is None:
                continue
            root, candidate_argv, exact = spec
            code = source[0]
            counts, units = _report(output, code)
            if exact and units is not None:
                sys.exit(_render(units, verbosity, counts['deselected'], time.monotonic() - start, first=first,
                                 warnings=_warnings(output), warning_count=counts['warning'] + counts['warnings']))
            if candidate_argv:
                state.write_text('null', encoding='utf-8')
                collect = subprocess.run((*candidate_argv, '--collect-only', '-p', plugin), stdin=subprocess.DEVNULL,
                                         stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, env=env)
                selection = json.loads(state.read_text(encoding='utf-8'))
                if not collect.returncode and isinstance(selection, dict) and (not root or root == selection['root']):
                    root = selection['root']
                    if units is None:
                        units = _report(output, code, selection['selected'], selection['first'])[1]
                else:
                    units = None
            if units:
                groups.setdefault(root, []).append(units)
        by_root = {root: _merge_units(group) for root, group in groups.items()}
        if not any(by_root.values()):
            sys.exit(subprocess.run(argv, stdin=subprocess.DEVNULL).returncode)
        state.write_text(json.dumps({root: {node: u.status for node, u in units.items()}
                                     for root, units in by_root.items()}), encoding='utf-8')
        process = subprocess.run((*argv, '-p', plugin, '-v', *('-v',) * max(0, -verbosity)),
                                 stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                                 stderr=subprocess.STDOUT, text=True, errors='replace', env=env)
        selection = json.loads(state.read_text(encoding='utf-8'))
    report = _report(process.stdout, process.returncode)
    if not isinstance(selection, dict) or report is None or report[1] is None:
        # Never rerun a remainder after executing it. Preserve native diagnostics
        # and error status if it did not produce an attributable result.
        print(process.stdout, end='')
        sys.exit(process.returncode)
    counts, fresh = report
    first = selection['first']
    outcomes = by_root.get(selection['root'], {})
    outcomes.update((u.nodeid, u) for u in fresh)
    combined = []
    for node in selection['selected']:
        if node not in outcomes:
            break
        unit = outcomes[node]
        combined.append(unit)
        if first and unit.status == 'FAILED':
            break
    # A source's aggregate warning count cannot be attributed to a subset of its tests.
    sys.exit(_render(combined, verbosity, counts['deselected'], time.monotonic() - start, first=first,
                     warnings=_warnings(process.stdout), warning_count=counts['warning'] + counts['warnings']))
