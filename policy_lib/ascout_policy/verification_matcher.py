"""Offline planning of verification reuse, independent of policy/tool state.

The caller must establish identical source, dependencies, environment and runner
configuration for the *inner* invocations (including any stash boundary). Units
must be independent and safe to run as a subset. Supply complete combined output
and the exit status of the inner process, not shell/filter status or annotations.
"""

from base64 import b64encode
from collections import Counter
from collections.abc import Sequence
from dataclasses import asdict, dataclass, fields, replace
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
import zlib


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
    partial_reuse: bool = False  # No proof that every verification segment is covered.


class TestFrameworkAdapter(Protocol):
    def prepare(self, command: str, workspace: str) -> str | None: ...

    def match(self, cached: CachedRun | Sequence[CachedRun], command: str, workspace: str) -> ReplayPlan | None: ...


@dataclass(frozen=True)
class AdapterRegistry:
    adapters: tuple[TestFrameworkAdapter, ...]

    def prepare(self, command: str, workspace: str) -> str | None:
        return next((result for a in self.adapters if (result := a.prepare(command, workspace))), None)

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
            if not active or (require_unmodified_prefix and boundary == len(segments)):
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
                              any(plan.needs_collection for plan in matched), used, partial)
        elif require_unmodified_prefix:
            return None
        fingerprints = tuple(_fingerprint(run) if _usable(run) else None for run in runs)
        source_arg = runs[0] if isinstance(cached, CachedRun) else runs
        plan = next((result for adapter in self.adapters
                     if (result := adapter.match(source_arg, command, workspace))), None)
        if plan is None and not uses_declarative_report(command, workspace):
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
    # Embed the runner for executors without the package. Compound replay puts
    # several copies in one Bash argument, which Linux caps at 128 KiB.
    packed = b64encode(zlib.compress(_script_source().encode())).decode('ascii')
    code = f'import base64,zlib; exec(zlib.decompress(base64.b64decode({packed!r}))); {function}({config!r})'
    inner = shlex.join((sys.executable, '-c', code))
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
# exponentially backtracks when a long cd prefix precedes an unrecognized segment.
_WORD = r"(?:[\w./:@%+,=~-]|'[^'\n]*'|\"[^\"$`\\\n]*\")+"
_TOKEN = re.compile(rf"2>&1|>>?|&&|;|\||\$\?|{_WORD}")
_READONLY = {'grep', 'tail', 'head', 'sed', 'awk'}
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


def _join_continuations(command):
    if '\\\n' not in command and '\\\r\n' not in command:
        return command
    parts = []
    quote = None
    start = i = 0
    while i < len(command):
        char = command[i]
        if quote == "'":
            if char == quote:
                quote = None
        elif char == '\\':
            end = i + (2 if command[i + 1:i + 2] == '\r' else 1)
            if command[end:end + 1] == '\n':
                parts.append(command[start:i])
                start = i = end + 1
                continue
            i += 1
        elif quote is None and char == '#' and (i == 0 or command[i - 1] in ' \t\r\n;&|()<>'):
            newline = command.find('\n', i)
            if newline < 0:
                break
            i = newline
        elif char == '`' or command.startswith('$(', i) or (quote is None and command.startswith('<<', i)):
            # Nested shells and heredocs are outside the matcher grammar. Do not
            # rewrite their contents while normalizing a preceding simple segment.
            break
        elif char == quote:
            quote = None
        elif quote is None and char in "'\"":
            quote = char
        i += 1
    return ''.join((*parts, command[start:]))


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


def _readonly_segment(segment):
    from .info_match import is_readonly_action
    from .shell_split import split_pipeline_stages
    from .verification import _readonly_pipe_stage, _stage_words, is_non_mutating_verification

    segment = segment.strip()
    safe_segment, _ = _temporary_redirect(segment)
    if is_non_mutating_verification(safe_segment) or is_readonly_action('bash', {'command': segment}):
        return True
    tokens = [word for word, _ in _words(safe_segment)]
    stages = split_pipeline_stages(safe_segment) if '|' in tokens else ()
    if len(stages) > 1 and is_readonly_action('bash', {'command': stages[0]}):
        try:
            return all((words := _stage_words(stage)) and _readonly_pipe_stage(words[0], words[1:])
                       for stage in stages[1:])
        except (ValueError, IndexError):
            return False
    if tokens[:1] == ['echo'] and not any(token in {'>', '>>', '2>&1', '|', '&&', ';'} for token in tokens):
        return True
    return bool(re.fullmatch(r'echo[ \t]+(?:[\w.:-]+\s*)?=?\$\?|echo[ \t]+"[\w .:=/-]*\$\?[\w .:=/-]*"',
                             safe_segment))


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
        elif stage[0] in {'sed', 'awk'}:
            from .verification import _readonly_pipe_stage
            if not _readonly_pipe_stage(stage[0], list(args)):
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
    tokens = iter(_TOKEN.finditer(command))
    for match in tokens:
        if match[0] not in {'>', '>>'}:
            continue
        target = next(tokens, None)
        if target is None or command[match.end():target.start()].strip():
            return True
        path = target[0].strip('"\'')
        if path.startswith(('/tmp/', '/var/tmp/')) and '..' not in PurePosixPath(path).parts:
            if not path.startswith(workspace.rstrip('/') + '/'):
                continue
        return True
    return False


def _temporary_redirect(command):
    match = re.search(r'[ \t]+(?:2>&1[ \t]+)?(?:>{1,2})[ \t]+(?:/tmp|/var/tmp)/[^\s;]+(?:[ \t]+2>&1)?[ \t]*$', command)
    if not match:
        return command, ''
    return command[:match.start()].rstrip(), command[match.start():]


def _module_argv(argv):
    from .verification import _strip_python_flags, _unwrap_timeout

    args = tuple(_unwrap_timeout(argv))
    if args and re.fullmatch(r'python(?:[23](?:\.\d+)?)?', posixpath.basename(args[0])):
        return (args[0], *_strip_python_flags(args[1:]))
    return args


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
        if (compound := _split_compound(_join_continuations(command), workspace)) is not None:
            prefix, segments = compound
            for segment, _ in segments:
                if not _readonly_segment(segment):
                    break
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


def _merge_units(groups):
    # Conflicting outcomes are not evidence of coverage.
    units, conflicts = {}, set()
    for group in groups:
        for unit in group:
            previous = units.setdefault(unit.nodeid, unit)
            if (previous.status, previous.detail) != (unit.status, unit.detail):
                conflicts.add(unit.nodeid)
    return {node: unit for node, unit in units.items() if node not in conflicts}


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
        if uses_declarative_report(command, workspace):
            return None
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
        return json.loads(json.dumps(asdict(self)))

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
        example = cls(('./scripts/test_custom.sh',), r'(?P<unit>[\w.-]+) (?P<status>PASS|FAIL)').to_dict()
        types = {str: 'string', bool: 'boolean', int: 'integer', list: 'array'}
        properties = {name: {'type': types[type(value)]} for name, value in example.items() if value is not None}
        for name, definition in properties.items():
            if definition['type'] == 'array':
                definition['items'] = ({'type': 'array', 'prefixItems': [{'type': 'string'}, {'type': 'integer'}],
                                        'minItems': 2, 'maxItems': 2} if name == 'fixed_verbosity' else {'type': 'string'})
        properties.update(target_flag={'type': ['string', 'null']}, exclude_flag={'type': ['string', 'null']},
                          bare_v_verbosity={'type': ['integer', 'null']})
        properties['report']['enum'] = ['rows', 'unittest', 'go', 'cargo']
        return {'type': 'object', 'required': ['command_prefix', 'unit_pattern'], 'additionalProperties': False,
                'properties': properties}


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
    def __init__(self, spec: RunnerSpec, *, root=None):
        if (not spec.command_prefix or not {'unit', 'status'} <= re.compile(spec.unit_pattern).groupindex.keys()
                or set(spec.passing) & set(spec.failing)):
            raise ValueError('runner needs a command prefix and unambiguous unit/status captures')
        self.spec = spec
        self.root = root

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
        return (*key, *words), targets, spec.target_flag, spec.target_equals, ('rows', spec.unit_pattern, spec.passing, spec.failing), ()

    def _parse_report(self, shell, key, original, args):
        spec = self.spec
        verbosity, flags, rest = _runner_verbosity(spec, args)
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
        return (key, options), (*original, *option_words, *flags), tuple(zip(keys, targets)), verbosity

    def match(self, cached, command, workspace):
        command = _join_continuations(command)
        if _unsafe_redirect(command, workspace):
            return None
        if self.spec.report != 'rows':
            return _report_plan(self, cached, command, workspace)
        return _target_plan(self._parse, cached, command, workspace)


def _runner_verbosity(spec, args):
    level, kept, flags = spec.default_verbosity, [], []
    fixed = dict(spec.fixed_verbosity)
    args = iter(args)
    for arg in args:
        flag, sep, value = arg.partition('=')
        if flag in fixed and not sep:
            level = fixed[flag]
        elif flag in spec.verbosity_flags:
            if spec.numeric_verbosity:
                if not sep:
                    value = next(args, '')
                    if value:
                        flags.append(arg)
                        arg = value
                if not re.fullmatch(r'[0-3]', value):
                    return None, (), ()
                level = int(value)
            elif sep or flag != '-v' or spec.bare_v_verbosity is None:
                return None, (), ()
            else:
                level = spec.bare_v_verbosity
        elif (short := re.fullmatch(r'-v([0-3])', arg)) and spec.numeric_verbosity and '-v' in spec.verbosity_flags:
            level = int(short[1])
        else:
            kept.append(arg)
            continue
        flags.append(arg)
    return level, tuple(flags), tuple(kept)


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


def _selector_covers(parent, child, separator):
    if parent == child:
        return True
    if separator == '/':
        return parent.endswith('/...') and (child == parent[:-4] or child.startswith(parent[:-3]))
    return bool(separator and child.startswith(parent + separator))


_UNITTEST_SUMMARY = re.compile(r'Ran (\d+) tests? in (\d+(?:\.\d+)?)s')
_UNITTEST_DIVIDER = '=' * 70
_UNITTEST_RULE = '-' * 70
_UNITTEST_STATS = {'FAIL': 'failures', 'ERROR': 'errors', 's': 'skipped',
                   'expected failure': 'expected failures', 'unexpected success': 'unexpected successes'}


def _unittest_footer(units):
    counts = Counter(unit.status for unit in units)
    stats = ', '.join(f'{label}={counts[status]}' for status, label in _UNITTEST_STATS.items() if counts[status])
    failed = any(counts[status] for status in ('FAIL', 'ERROR', 'unexpected success'))
    return ('FAILED' if failed else 'OK') + (f' ({stats})' if stats else ''), int(failed)


def _unittest_report(pattern, preamble, text, code):
    # CPython keeps the first line of a test's docstring in both the verbose
    # row and its failure section. Capture it as part of the row, not as a test.
    units, headers, blocks = {}, {}, {}
    pending = ''
    lines = text.splitlines()
    i = 0
    while i < len(lines):
        line = lines[i]
        if line in (_UNITTEST_DIVIDER, _UNITTEST_RULE):
            break
        i += 1
        if not line.strip() or (preamble and re.fullmatch(preamble, line)):
            continue
        row = f'{pending}\n{line}' if pending else line
        match = re.fullmatch(pattern, row, re.S)
        if not match:
            if not pending and re.fullmatch(r'[\w.]+ \([\w.]+\)', line):
                pending = line
                continue
            return None
        pending = ''
        name, where, status = match['unit'], match['where'], match['status']
        node = where if where.rsplit('.', 1)[-1] == name else f'{where}.{name}'
        if node in units:
            return None
        headers[node] = f'{name} ({where})'
        units[node] = TestUnit(node, 's' if status.startswith('skipped ') else status, detail=row)
    if pending or not units:
        return None
    while i < len(lines) and lines[i] == _UNITTEST_DIVIDER:
        start = i
        i += 1
        if i >= len(lines) or not (header := re.fullmatch(r'(FAIL|ERROR|UNEXPECTED SUCCESS): (.+)', lines[i])):
            return None
        kind, title = header.groups()
        node = next((key for key, value in headers.items() if value == title), None)
        if node not in units or units[node].status != (kind if kind != 'UNEXPECTED SUCCESS' else 'unexpected success') or node in blocks:
            return None
        i += 1
        if kind != 'UNEXPECTED SUCCESS':
            if i < len(lines) and lines[i] != _UNITTEST_RULE:
                if lines[i] != units[node].detail.split('\n', 1)[-1].rsplit(' ... ', 1)[0]:
                    return None
                i += 1
            if i >= len(lines) or lines[i] != _UNITTEST_RULE:
                return None
            i += 1
            while i < len(lines) and lines[i] != _UNITTEST_DIVIDER and not (
                    lines[i] == _UNITTEST_RULE and i + 1 < len(lines) and _UNITTEST_SUMMARY.fullmatch(lines[i + 1])):
                i += 1
        blocks[node] = '\n'.join(lines[start:i]).rstrip()
    if i + 1 >= len(lines) or lines[i] != _UNITTEST_RULE or not (summary := _UNITTEST_SUMMARY.fullmatch(lines[i + 1])):
        return None
    if int(summary[1]) != len(units) or any(u.status in ('FAIL', 'ERROR') and node not in blocks for node, u in units.items()):
        return None
    tail = [line for line in lines[i + 2:] if line.strip() and not (preamble and re.fullmatch(preamble, line))]
    footer, expected = _unittest_footer(units.values())
    if tail != [footer] or code != expected:
        return None
    return {node: replace(unit, traceback=blocks.get(node, '')) for node, unit in units.items()}, float(summary[2])


def _go_report(pattern, text, code):
    units, pending = {}, []
    for line in text.splitlines():
        if match := re.fullmatch(pattern, line):
            node, status = match['unit'], match['status']
            if node in units or (pending and status != 'FAIL'):
                return None
            units[node] = TestUnit(node, str(int(status == 'FAIL')), detail='\n'.join((*pending, line)))
            pending.clear()
        elif line == 'FAIL' and units and not pending:
            continue  # Global failure is rendered once, after the merged package rows.
        elif line.startswith(('--- FAIL:', 'FAIL', ' ', '\t')) or pending:
            pending.append(line)
        else:
            return None
    return (units, 0) if units and not pending and _unit_code(units.values(), False) == code else None


def _cargo_report(pattern, text, code):
    # Cargo's --test selectors name integration-test *executables*, not the
    # libtest function filter. Each executable supplies its own counted report.
    units, lines = {}, text.splitlines()
    i = 0
    while i < len(lines):
        line = lines[i]
        i += 1
        if not line or re.fullmatch(r'\s+(?:Finished .+|Compiling .+)', line):
            continue
        if units and re.fullmatch(r"error: (?:test failed, to rerun pass `--test [\w-]+`|\d+ targets? failed)", line):
            continue
        if units and re.fullmatch(r'    `--test [\w-]+`', line):
            continue
        header = re.fullmatch(r'\s+Running .+ \(.*/(?P<name>[\w-]+)-[\da-f]+\)', line)
        if not header or header['name'] in units:
            return None
        start = i - 1
        while i < len(lines) and not lines[i]:
            i += 1
        if i >= len(lines) or not (count := re.fullmatch(r'running (\d+) tests?', lines[i])):
            return None
        i += 1
        statuses = []
        while i < len(lines) and (row := re.fullmatch(r'test ' + pattern, lines[i])):
            statuses.append(row['status'])
            i += 1
        while i < len(lines) and not lines[i]:
            i += 1
        if len(statuses) != int(count[1]):
            return None
        failed = statuses.count('FAILED')
        if failed and i < len(lines) and lines[i] == 'failures:':
            i += 1
            while i < len(lines) and not lines[i].startswith(('test result:', 'error:')) and not re.match(r'\s+Running ', lines[i]):
                i += 1
        if i >= len(lines):
            return None
        summary = re.fullmatch(r'test result: (ok|FAILED)\. (\d+) passed; (\d+) failed; (\d+) ignored; '
                               r'0 measured; 0 filtered out; finished in [\d.]+s', lines[i])
        passed = statuses.count('ok')
        if not summary or summary[1] != ('FAILED' if failed else 'ok') or tuple(map(int, summary.groups()[1:])) != (
                passed, failed, len(statuses) - passed - failed):
            return None
        units[header['name']] = TestUnit(header['name'], str(int(bool(failed))), detail='\n'.join(lines[start:i + 1]))
        i += 1
    expected = 101 if _unit_code(units.values(), False) else 0
    return (units, 0) if units and code == expected else None


def _structured_report(rule, targets, output, code):
    kind, pattern, separator, preamble, _ = rule
    if re.search(r'(?i)\[truncated|\[stderr\]|(?:lines?|bytes?) (?:omitted|truncated)', output):
        return None
    if kind == 'unittest':
        report = _unittest_report(pattern, preamble, output, code)
    elif kind == 'go':
        report = _go_report(pattern, output, code)
    else:
        report = _cargo_report(pattern, output, code)
    if report is None:
        return None
    units, elapsed = report
    if any(not any(_selector_covers(t, node, separator) for t in targets) for node in units):
        return None
    if any(not any(_selector_covers(t, node, separator) for node in units) for t in targets):
        return None
    return units, elapsed


def _report_selection(groups, required, separator):
    selected = {}
    for target, _ in required:
        relevant = [(i, {key: unit for key, unit in units.items() if _selector_covers(target, key, separator)})
                    for i, selectors, units, _ in groups
                    if any(_selector_covers(s, target, separator) for s in selectors)]
        relevant = [(i, units) for i, units in relevant if units]
        if relevant and all(units == relevant[0][1] for _, units in relevant):
            selected[target] = relevant[-1]
    return selected


def _render_report(rule, verbosity, units, elapsed):
    kind, _, _, _, stderr = rule
    if kind != 'unittest':
        if kind == 'cargo':
            # Cargo's Running banners come from stderr; libtest rows use stdout.
            for unit in units:
                header, _, body = unit.detail.partition('\n')
                print(header, file=sys.stderr, flush=True)
                print(body, flush=True)
        else:
            for unit in units:
                print(unit.detail)
        code = _unit_code(units, False)
        if kind == 'go' and code:
            print('FAIL')
        if kind == 'cargo' and code:
            failures = [u.nodeid for u in units if u.status == '1']
            if len(failures) == 1:
                print(f'error: test failed, to rerun pass `--test {failures[0]}`', file=sys.stderr)
            else:
                print(f'error: {len(failures)} targets failed', file=sys.stderr)
                for name in failures:
                    print(f'    `--test {name}`', file=sys.stderr)
            return 101
        return code
    out = sys.stderr if stderr else sys.stdout
    if verbosity >= 2:
        for unit in units:
            print(unit.detail, file=out)
    elif verbosity == 1:
        print(''.join({'ok': '.', 'FAIL': 'F', 'ERROR': 'E', 's': 's', 'expected failure': 'x',
                       'unexpected success': 'u'}[u.status] for u in units), file=out)
    for status in ('ERROR', 'FAIL', 'unexpected success'):
        for unit in units:
            if unit.status == status and unit.traceback:
                print(unit.traceback, end='\n\n', file=out)
    footer, code = _unittest_footer(units)
    count = len(units)
    print(f'{_UNITTEST_RULE}\nRan {count} test{"" if count == 1 else "s"} in {elapsed:.3f}s\n\n{footer}', file=out)
    return code


def _report_replay(config):
    sources, candidates, argv, base, flag, required, allowed, verbosity, rule = config
    groups = []
    for i, (source, targets, output) in enumerate(zip(sources, candidates, _stdin(sources))):
        if output is not None and (report := _structured_report(rule, targets, output, source[0])):
            groups.append((i, targets, *report))
    selected = _report_selection(groups, tuple(item for item in required if item[0] in allowed), rule[2])
    if not selected:
        os.execvp(argv[0], argv)
    remaining = tuple((key, arg) for key, arg in required if key not in selected)
    spent = {i: elapsed for i, _, _, elapsed in groups}
    elapsed = sum(spent[i] for i in {i for i, _ in selected.values()})
    if remaining:
        args = tuple(word for _, arg in remaining for word in ((flag, arg) if flag else (arg,)))
        process = subprocess.run((*base, *args), stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                                 stderr=subprocess.STDOUT, text=True, errors='replace')
        fresh = _structured_report(rule, tuple(key for key, _ in remaining), process.stdout, process.returncode)
        if fresh is None:
            # Keep opaque collection/runner errors visible and never claim a
            # synthesized complete report when the remainder wasn't attributable.
            code = _render_report(rule, verbosity, tuple(u for _, rows in selected.values() for u in rows.values()), elapsed)
            (sys.stderr if rule[4] else sys.stdout).write(process.stdout)
            sys.exit((process.returncode if process.returncode >= 0 else 128 - process.returncode) or code)
        units, duration = fresh
        elapsed += duration
        for key, _ in remaining:
            selected[key] = None, {node: unit for node, unit in units.items() if _selector_covers(key, node, rule[2])}
    ordered = tuple(u for key, _ in required for u in selected[key][1].values())
    sys.exit(_render_report(rule, verbosity, ordered, elapsed))


def _report_plan(adapter, cached, command, workspace):
    if (shell := _shell(command, workspace)) is None or (authority := adapter._parse(shell)) is None:
        return None
    signature, base, required, verbosity = authority
    spec = adapter.spec
    rule = spec.report, spec.unit_pattern, spec.target_separator, spec.report_preamble, spec.report_stderr
    runs = _sources(cached)
    groups = []
    for i, run in enumerate(runs):
        if (not _usable(run) or (old := _shell(run.command, workspace)) is None or old.cwd != shell.cwd
                or old.suffix.strip() not in {'', '2>&1'} or (candidate := adapter._parse(old)) is None):
            continue
        old_signature, _, selectors, detail = candidate
        if old_signature != signature or detail < verbosity or (spec.report == 'unittest' and detail < 2):
            continue
        targets = tuple(key for key, _ in selectors)
        if report := _structured_report(rule, targets, run.output_text, run.exit_code):
            groups.append((i, targets, *report))
    selected = _report_selection(groups, required, spec.target_separator)
    if not selected:
        return None
    # A quiet Python remainder would omit the IDs needed to attribute results.
    # Render it at the requested level only after parsing the complete report.
    if spec.report == 'unittest' and verbosity < 2:
        base += ('-v', '2') if spec.numeric_verbosity else ('-v',)
    indices = tuple(sorted({i for i, _ in selected.values()}))
    config = (tuple(_fingerprint(runs[i]) for i in indices), tuple(t for i, t, _, _ in groups if i in indices),
              shell.argv, base, spec.target_flag, required, tuple(selected), verbosity, rule)
    units = tuple(unit for _, rows in selected.values() for unit in rows.values())
    partial = len(selected) != len(required)
    return ReplayPlan(_script(shell, '_report_replay', config), 'overlap' if partial else 'exact',
                      units, False, indices, partial_reuse=partial)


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
    wrapper = ()
    if rule[0] in ('rows', 'pylint'):
        original = tuple(_unwrap_timeout(shell.argv))
        wrapper = shell.argv[:len(shell.argv) - len(original)]
        if rule[0] == 'pylint' and base[1:3] == ('-m', 'pylint'):
            flag_count = len(original) - len(_module_argv(shell.argv))
            base = (base[0], *original[1:1 + flag_count], *base[1:])
    used = tuple(i for i, source in enumerate(sources) if source is not None)
    config = ([sources[i] for i in used], [candidates[i] for i in used], shell.argv,
              (*wrapper, *base, *selection), flag, equals, targets, rule)
    return ReplayPlan(_script(shell, '_target_replay', config), 'overlap', covered, False, used,
                      partial_reuse=len(covered) != len(targets))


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


def uses_declarative_report(command, workspace):
    if (shell := _shell(_join_continuations(command), workspace)) is None:
        return False
    return any(adapter._prefix(shell) is not None for adapter in _DECLARATIVE)


def declarative_report_overlaps(previous, command, workspace):
    donor, authority = (_shell(_join_continuations(text), workspace) for text in (previous, command))
    if not donor or not authority or donor.cwd != authority.cwd or donor.suffix.strip() not in {'', '2>&1'}:
        return False
    for adapter in _DECLARATIVE:
        old, requested = adapter._parse(donor), adapter._parse(authority)
        if not old or not requested:
            continue
        detail = max(requested[3], 2) if adapter.spec.report == 'unittest' else requested[3]
        return old[0] == requested[0] and old[3] >= detail and any(
            _selector_covers(a, b, adapter.spec.target_separator) for a, _ in old[2] for b, _ in requested[2])
    return False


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
    if spec != RunnerSpec(spec.command_prefix, spec.unit_pattern, passing=spec.passing, failing=spec.failing):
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
    return RunnerSpec(('./' + entry,), r'(?P<unit>[\w.-]+) (?P<status>PASS|FAIL)')


def registry_with_runner_specs(specs, workspace):
    adapters = tuple(DeclarativeRunnerAdapter(spec, root=workspace) for spec in specs)
    return AdapterRegistry((*DEFAULT_REGISTRY.adapters[:-1], *adapters, DEFAULT_REGISTRY.adapters[-1])), adapters


DEFAULT_REGISTRY = AdapterRegistry((PytestAdapter(), PylintAdapter(), *_DECLARATIVE, _GenericAdapter()))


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
