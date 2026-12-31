from collections.abc import Mapping, Sequence
import ast
import os
import posixpath
import re
import shlex
import stat
from collections import Counter
from dataclasses import dataclass, field
from fnmatch import fnmatchcase
from typing import Any

from . import info_match as shell
from .guards import bash_commands, is_scratch_write, is_workspace_write, record_wrote_workspace
from .schema import ActionStatus, ActionWriteRecord, Admit, ForkTrigger, ToolRecord
from .shell_parse import (
    SHELL_TOKEN_RE,
    entry_output,
    iter_shell_tokens,
    parse_trailing_slice,
    shell_token,
    split_trailing_slice_pipe,
    strip_ansi,
)
from ._verification_shell import _readonly_observation, _shell as _replay_shell
from .shell_split import match_or_fork_trigger, split_pipeline_stages, top_level_statements
from .verification_matcher import _unwrap_replay_stage

_PYTHON = r'python(?:[23](?:\.\d+)?)?'
_FRAMEWORKS = {'pytest', 'unittest'}
_VARIABLE = r'\$(?:[A-Za-z_][A-Za-z_0-9]*|\{[A-Za-z_][A-Za-z_0-9]*\})'
_ENV_VALUE = rf'''(?:[\w./:+,@%=-]|{_VARIABLE}|'[^'\n]*'|"(?:[^"\\$`\n]|{_VARIABLE})*")*'''
_PYTHON_SHORT_FLAGS = r'-[Bu]+'
_WARNING_ARG = r'''(?:[\w.:,]+|'[^'\n]+'|"[^"\\$`\n]+")'''
_PYTHON_FLAGS = rf'(?:(?:{_PYTHON_SHORT_FLAGS}|-W[ \t]*{_WARNING_ARG})[ \t]+)*'
_PYTHON_PREFIX = re.compile(rf'(?:[A-Za-z_][A-Za-z_0-9]*={_ENV_VALUE}[ \t]+)*'
                            rf'python(?:3(?:\.\d+)?)?[ \t]+{_PYTHON_FLAGS}')
_CODE = re.compile(r'''-c[ \t]+(?:'(?P<single>[^']*)'|"(?P<double>(?:\\[\s\S]|[^"\\$`])*)")[ \t\n]*''')
_HEREDOC_HEADER = re.compile(r'''-[ \t]*<<[ \t]*(?P<quote>['"]?)(?P<delimiter>[\w.-]+)(?P=quote)[ \t]*''')


def _strip_python_flags(args: Sequence[str]) -> list[str]:
    i = 0
    while i < len(args):
        arg = args[i]
        if arg == '-W' or arg.startswith('-W'):
            spec = args[i + 1] if arg == '-W' and i + 1 < len(args) else arg[2:]
            # Error filters can turn otherwise passing tests into failures.
            if not re.fullmatch(r'(?:ignore|default|always|module|once)(?::[\w .:-]*)?', spec):
                break
            i += 2 if arg == '-W' else 1
        elif re.fullmatch(_PYTHON_SHORT_FLAGS, arg):
            i += 1
        else:
            break
    return list(args[i:])


def _python_source(command):
    command = command.lstrip(' \t\n')
    prefix = _PYTHON_PREFIX.match(command)
    if not prefix:
        return None

    if code := _CODE.fullmatch(command, prefix.end()):
        if code['single'] is not None:
            return code['single']
        # Double quotes preserve backslashes except before these shell specials.
        return re.sub(r'\\(["\\$`\n])', lambda match: match[1].rstrip('\n'), code['double'])

    header, newline, body = command[prefix.end():].partition('\n')
    head = _HEREDOC_HEADER.fullmatch(header)
    if newline and head:
        end = re.search(r'^' + re.escape(head['delimiter']) + r'$', body, re.M)
        if end and not body[end.end():].strip(' \t\n'):
            source = body[:end.start()]
            if head['quote'] or not re.search(r'[$`]|\\\n', source):
                return source
    return None


def _mutating_open(call, mode_index):
    mode = next((keyword.value for keyword in call.keywords if keyword.arg == 'mode'), None)
    if mode is None and len(call.args) > mode_index:
        mode = call.args[mode_index]
    return mode is not None and (not isinstance(mode, ast.Constant)
                                 or isinstance(mode.value, str) and bool(set(mode.value) & {'w', 'a', 'x', '+'}))


def is_inline_python_verification(command: str) -> bool:
    if not isinstance(command, str) or '\0' in command:
        return False
    source = _python_source(command)
    if source is None:
        return False
    try:
        tree = ast.parse(source)
    except (SyntaxError, ValueError, RecursionError):
        return False

    frameworks = set(_FRAMEWORKS)
    found = False
    calls = []
    for node in ast.walk(tree):
        if isinstance(node, ast.Import):
            for alias in node.names:
                if alias.name.split('.')[0] in _FRAMEWORKS:
                    frameworks.add(alias.asname or alias.name.split('.')[0])
                    found = True
        elif isinstance(node, ast.ImportFrom) and node.level == 0 and node.module:
            found |= node.module.split('.')[0] in _FRAMEWORKS
        elif isinstance(node, ast.Call):
            calls.append(node)

    for call in calls:
        match call.func:
            case ast.Name(id='exec' | 'eval'):
                return False
            case ast.Name(id='open'):
                if _mutating_open(call, 1):
                    return False
            case ast.Attribute(attr='write_text' | 'write_bytes' | 'unlink' | 'rmtree'):
                return False
            case ast.Attribute(value=ast.Name(id='subprocess')):
                return False
            case ast.Attribute(value=ast.Name(id='os'), attr='remove' | 'system' | 'popen'):
                return False
            case ast.Attribute(attr='open', value=receiver):
                module_open = isinstance(receiver, ast.Name) and receiver.id in {'io', 'builtins', 'os'}
                if _mutating_open(call, 1 if module_open else 0):
                    return False
            case ast.Attribute(attr='main', value=receiver):
                if not isinstance(receiver, ast.Name) or receiver.id not in frameworks:
                    return False
                found = True
    return found


_HEREDOC = re.compile(
    rf'''(?m)^(?P<head>[^\n]*\b{_PYTHON}[ \t]+{_PYTHON_FLAGS}-)[ \t]*<<[ \t]*'''
    r'''(?P<quote>['"])(?P<delimiter>\w+)(?P=quote)[ \t]*\n(?P<body>[\s\S]*?)^(?P=delimiter)[ \t]*$'''
)
_ENVIRONMENT_NOISE = {'TMPDIR', 'PYTHONDONTWRITEBYTECODE', 'PYXIMPORT_BUILD_DIR',
                      'SPHINX_TEST_TEMPDIR', 'LC_ALL', 'PYTHONPYCACHEPREFIX', 'HOME'}
_TEMP_CACHE_VARIABLES = {'XDG_CACHE_HOME', 'PYTHONPYCACHEPREFIX'}
_COMMAND_CACHE = {}


@dataclass(frozen=True)
class VerificationSpec:
    environment_noise: frozenset = frozenset(_ENVIRONMENT_NOISE)
    pytest_ignored_flags: frozenset = frozenset({'--quiet', '--verbose', '--disable-warnings', '-s', '--no-header'})
    pytest_value_flags: frozenset = frozenset({'--tb', '--basetemp', '--color', '--capture', '-W', '--durations'})
    pytest_semantic_flags: frozenset = frozenset({
        '-p', '-o', '--override-ini', '-k', '-m', '-c', '--rootdir', '--maxfail', '--import-mode',
    })


VERIFICATION_SPEC = VerificationSpec()


@dataclass
class Batch:
    checks: list = field(default_factory=list)
    observations: list = field(default_factory=list)
    has_scratch_setup: bool = False
    masks_exit: bool = False
    short_circuits: bool = False
    masks_short_circuit: bool = False
    checks_first_in_chain: bool = True


def _verification_prefix(words):
    environment = []
    cache_variables = set()
    i = 0
    while i < len(words):
        word = words[i]
        i += 1
        if word == 'env':
            while i < len(words):
                option = words[i]
                if option == '-u' and i + 1 < len(words):
                    variable = words[i + 1]
                    i += 2
                elif option.startswith('--unset='):
                    variable = option.removeprefix('--unset=')
                    i += 1
                else:
                    break
                # Unsetting HOME can change which user config or toolchain is found.
                if variable == 'HOME' or variable not in VERIFICATION_SPEC.environment_noise:
                    return [], ()
        elif word in ('command', '--'):
            continue
        elif re.match(r'^[A-Za-z_][A-Za-z0-9_]*=', word):
            key, _, value = word.partition('=')
            if key in _TEMP_CACHE_VARIABLES:
                if key in cache_variables:
                    return [], ()  # The signature does not encode assignment order.
                cache_variables.add(key)
                if not (re.fullmatch(r'/tmp/[\w./-]+', value) and '..' not in value.split('/')
                        and posixpath.normpath(value).startswith('/tmp/')):
                    environment.append(word)
            elif key not in VERIFICATION_SPEC.environment_noise:
                environment.append(word)
        else:
            return words[i - 1:], environment
    return [], environment


def _unwrap_timeout(words):
    if not words or words[0].rsplit('/', 1)[-1] != 'timeout':
        return words
    duration = r'(?:\d+(?:\.\d*)?|\.\d+)[smhd]?'
    args = iter(words[1:])
    for option in args:
        if option == '--':
            break
        if not option.startswith('-'):
            return list(args) if re.fullmatch(duration, option) else []
        if option in ('-v', '--verbose', '--foreground', '--preserve-status'):
            continue
        match = re.fullmatch(r'(--kill-after|--signal)(?:=(.*))?|(-[ks])(.*)', option)
        if not match:
            return []
        long, long_value, short, short_value = match.groups()
        value = long_value if long else short_value or None
        if value is None:
            value = next(args, '')
        pattern = duration if (long or short) in ('-k', '--kill-after') else r'[A-Za-z0-9]+'
        if not re.fullmatch(pattern, value):
            return []
    return list(args) if re.fullmatch(duration, next(args, '')) else []


def _unwrap_group(command):
    if not isinstance(command, str):
        return command, False
    command = command.strip()
    subshell = False
    while command:
        if command.startswith('(') and not command.startswith('((') and (
            token := shell_token(command, 0)
        ) and token[1] == len(command):
            subshell = True
            command = command[1:-1].strip()
        elif re.match(r'\{\s', command) and command.endswith('}'):
            body = command[1:-1]
            last = None
            for last in SHELL_TOKEN_RE.finditer(body.rstrip(' \t')):
                if last[0] in ('{', '}'):
                    return command, subshell  # An inner brace may close this group instead.
            if not last or last[0] not in (';', '\n') or body[last.end():].strip():
                break
            command = body[:last.start()].strip()
        else:
            break
    return command, subshell


def _temporary_output(path):
    return (bool(re.fullmatch(r'/(?:var/)?tmp/[\w./-]+', path))
            and all(part not in ('', '.', '..') for part in path.split('/')[1:]))


def _outside_workspace(path, workspace):
    # A link below /tmp may still point into the real workspace.
    resolved = os.path.realpath(path)
    if not _temporary_output(resolved):
        return False
    if workspace:
        for root in (posixpath.abspath(workspace), os.path.realpath(workspace)):
            if any(name == root or name.startswith(root.rstrip('/') + '/') for name in (path, resolved)):
                return False
    try:
        metadata = os.stat(resolved)
    except FileNotFoundError:
        return True  # A new output file has no other names.
    except OSError:
        return False
    return stat.S_ISREG(metadata.st_mode) and metadata.st_nlink == 1


def _log_target(source):
    source = re.sub(r'[ \t]+2>&1[ \t]*$', '', source.strip())
    # A TMPDIR expansion is not a literal path: the policy does not receive
    # the Bash tool's environment and cannot know that it is outside the workspace.
    [([log], separator)] = shell._shell_commands(source)
    return log if not separator and _temporary_output(log) else None


def _log_display(suffix, cwd):
    try:
        (target, separator), *remaining = _parts(suffix)
        if not separator or not (log := _log_target(target)):
            return False
        if len(remaining) == 3:
            return separator != '&' and _preserves_status(remaining) and _displays_log(remaining[1][0], log, cwd)
        if len(remaining) == 2 and separator != '&' and remaining[0][1] in (';', '\n'):
            if re.fullmatch(_STATUS_ECHO, remaining[0][0]):
                remaining = remaining[1:]
        return len(remaining) == 1 and _displays_log(remaining[0][0], log, cwd)
    except (ValueError, IndexError):
        return False


def _displays_log(display, log, cwd):
    stages = list(shell._shell_commands(display))
    if not stages or any(separator != '|' for _, separator in stages[:-1]) or stages[-1][1]:
        return False
    (name, *args), _ = stages[0]
    if name in ('rg', 'grep', 'egrep', 'fgrep'):
        scopes = shell._search(name, args, cwd, None, None).scopes
    elif name in ('cat', 'head', 'tail'):
        if name == 'tail':
            args = [part for arg in args for part in (('-n', arg[1:]) if re.fullmatch(r'-\d+', arg) else (arg,))]
        scopes = {path for path, _, _ in shell._line_ranges(name, args, cwd)}
    else:
        return False
    for (limiter, *options), _ in stages[1:]:
        if limiter not in ('head', 'tail'):
            return False
        shell._line_ranges(limiter, options, cwd, stream=True)
    return scopes == {log}


def _preserves_status(remaining):
    assignment, display, exiting = remaining
    match = re.fullmatch(r'([A-Za-z_]\w*)=\$\?', assignment[0])
    if not match or assignment[1] not in (';', '\n') or display[1] not in (';', '\n') or exiting[1]:
        return False
    return bool(re.fullmatch(r'exit[ \t]+(?:"\$%s"|\$%s)' % (match[1], match[1]), exiting[0]))


def _exit_preserving_log_display(command):
    parts = list(_parts(command.strip()))
    if len(parts) != 4 or parts[0][1] not in (';', '\n') or not _preserves_status(parts[1:]):
        return False
    redirect = next((token.end() for token in shell._shell_tokens(parts[0][0]) if token['operator'] == '>'), None)
    return redirect is not None and _log_display(command.strip()[redirect:], '.')


_SED_PRINT_ADDRESS = r'(?:[0-9]+|\$|/(?:\\[^\n]|[^/\\\[\n])*/)'
_SED_PRINT = re.compile(rf'[ \t]*(?:{_SED_PRINT_ADDRESS}(?:[ \t]*,[ \t]*{_SED_PRINT_ADDRESS})?[ \t]*)?p[ \t]*')


def _is_sed_stream_filter(args):
    quiet = ('-n', '--quiet', '--silent')
    try:
        options, operands = shell._options(args, quiet, ('-e', '--expression'), intermixed=True)
    except (ValueError, IndexError):
        return False
    scripts = [value for flag, value in options if flag not in quiet]
    if scripts and operands:
        return False
    if not scripts:
        if len(operands) != 1:
            return False
        scripts = operands
    return (any(flag in quiet for flag, _ in options)
            and all(_SED_PRINT.fullmatch(script) for script in scripts))


def _verification_words(command, *, allow_setup=True, directories=None, cwd=()):
    if not isinstance(command, str):
        return []
    command = command.strip()
    if '`' in command:
        return []
    parts, start, redirect = [], 0, None
    log_suffix = None
    filter_start = len(command)
    for match in shell._shell_tokens(command):
        operator = match['operator']
        if not operator or operator == '$' or match.start() < start:
            continue
        if operator == '2>&1':
            suffix = command[match.end():].strip()
            if suffix and not suffix.startswith('|'):
                return []
            redirect = match.start()
            continue
        if operator == '>':
            if match.start() > start and command[match.start() - 1].isdigit():
                return []
            log_suffix = command[match.end():]
            redirect = match.start()
            break
        if operator == '|':
            try:
                filters = shell._shell_commands(command[match.end():].strip())
                for index, ((name, *args), separator) in enumerate(filters):
                    if separator != ('|' if index < len(filters) - 1 else None):
                        return []
                    if any(type(arg) is not str for arg in args):
                        return []
                    if name == 'tee':
                        if len(args) != 1 or not _temporary_output(args[0]):
                            return []
                    elif name == 'rg' and args[:1] != ['--no-config']:
                        # Recognize existing rg verification commands without
                        # treating an unchecked config as safe to replay.
                        options, operands = shell._search_options(name, args)
                        patterns = int(not any(flag in ('-e', '--regexp') for flag, _ in options))
                        if (len(operands) < patterns or operands[patterns:] not in ([], ['-'])
                                or any(flag in ('-r', '-R', '--recursive', '--dereference-recursive') for flag, _ in options)):
                            return []
                    elif not _readonly_pipe_stage(name, args):
                        return []
                if not filters:
                    return []
            except (ValueError, IndexError):
                return []
            filter_start = match.end()
            redirect = match.start() if redirect is None else redirect
            break
        if operator == '&' and command.startswith('&&', match.start()) and match.start() >= start:
            end = match.end() + 1
        elif operator == '\n':
            if not command[start:match.start()].strip():
                continue
            end = match.end()
        elif match.start() < start:
            continue
        else:
            return []
        parts.append(command[start:match.start()])
        start = end
    parts.append(command[start:redirect])
    local_dirs = []
    # The filter tokenizer has already rejected shell expansions. A literal
    # end-of-line anchor is allowed in either single or double quotes.
    unchecked = re.sub(r'\$\{PWD\}|\$PWD(?!\w)', lambda match: ' ' * len(match[0]), command[:filter_start])
    if log_suffix is not None and redirect is not None and _log_display(log_suffix, _directory((*cwd, *local_dirs), None)):
        unchecked = unchecked[:redirect + 1] + ' ' * (len(unchecked) - redirect - 1)
    if '$' in unchecked:
        # Allow a simple TMPDIR reference only in a leading temp-directory assignment.
        position = start
        while token := shell._TOKEN.match(command, position):
            raw = token.group()
            if re.fullmatch(r'(?:TMPDIR|SPHINX_TEST_TEMPDIR|PYXIMPORT_BUILD_DIR)="\$(?:\{TMPDIR\}|TMPDIR)(?:/[\w./-]+)?"', raw):
                unchecked = unchecked[:position] + ' ' * len(raw) + unchecked[token.end():]
            elif not (raw.isspace() or raw in ('env', 'command', '--') or re.match(r'[A-Za-z_]\w*=', raw)):
                break
            position = token.end()
        if '$' in unchecked:
            return []
    try:
        *preambles, words = [shlex.split(part, comments=True) for part in parts]
    except ValueError:
        return []
    local_dirs = []
    for source, preamble in zip(parts, preambles):
        if len(preamble) == 2 and preamble[0] == 'cd' and preamble[1] and not preamble[1].startswith('-'):
            local_dirs.append(preamble[1])
        elif not (allow_setup and _scratch_setup(source, (*cwd, *local_dirs))):
            return []
    if log_suffix is not None and (not all(re.fullmatch(r'[\w./-]+', path) for path in local_dirs)
                                   or not _log_display(log_suffix, _directory((*cwd, *local_dirs), None))):
        return []
    if directories is not None:
        directories.extend(local_dirs)
    words, _ = _verification_prefix(words)
    words = _unwrap_timeout(words)
    if words and re.fullmatch(_PYTHON, posixpath.basename(words[0])):
        return [words[0], *_strip_python_flags(words[1:])]
    return words


_NON_RUN_FLAGS = {
    '--help', '-h', '--version', '--collect-only', '--collectonly', '--co', '--dry-run', '--generate-rcfile',
}
_LEGACY_WRITE_FLAGS = {
    '--fix', '--fix-only', '--write', '-U', '--update-snapshots', '--updateSnapshot', '--snapshot-update',
}
_RUNNERS = {
    'pytest', 'py.test', 'runtests', 'runtests.py', 'unittest', 'tox',
    'vitest', 'jest', 'mocha', 'ctest', 'rspec', 'mypy', 'pyright', 'eslint', 'tsc', 'pylint', 'flake8',
}
_CHECK_ONLY_FLAGS = {
    'black': {'--check', '--diff'},
    'isort': {'--check', '--check-only', '--diff', '-c'},
}
_PACKAGE_SCRIPTS = frozenset({'test', 'build', 'check', 'lint', 'typecheck'})
_TARGETS = {
    'cargo': {'test', 'check', 'clippy', 'build'},
    'go': {'test', 'build', 'vet'},
    'npm': _PACKAGE_SCRIPTS,
    'pnpm': _PACKAGE_SCRIPTS,
    'yarn': _PACKAGE_SCRIPTS,
    'make': {'test', 'check', 'build'},
    'mvn': {'test', 'verify'},
    'gradle': {'test', 'check', 'build'},
    'gradlew': {'test', 'check', 'build'},
    'node': {'--test'},
}


def _matches_verification_runner(words, *, skip_flags):
    if not words or skip_flags.intersection(words):
        return False
    runner, *args = words
    name = runner.rsplit('/', 1)[-1]
    if re.fullmatch(_PYTHON, name):
        args = _strip_python_flags(args)
        if args[:1] != ['-m']:
            return bool(args and (args[0].rsplit('/', 1)[-1] in _RUNNERS
                                  or (posixpath.basename(args[0]) == 'manage.py' and args[1:2] == ['test'])
                                  or args[0].split('/')[-2:] == ['bin', 'test']))
        if len(args) < 2:
            return False
        name, *args = args[1:]
        if name in ('py_compile', 'compileall'):
            return bool(args)
        if name not in _RUNNERS and name not in _CHECK_ONLY_FLAGS and name != 'ruff':
            return False
    options = args[:args.index('--')] if '--' in args else args
    if name in _CHECK_ONLY_FLAGS:
        return bool(_CHECK_ONLY_FLAGS[name].intersection(options))
    if name == 'ruff':
        # Stage detection can admit legacy write flags, but Ruff fixes are not checks.
        return args[:1] == ['check'] and not {'--fix', '--fix-only'}.intersection(options)
    if name == 'cargo' and args[:1] == ['fmt']:
        return '--check' in options
    if name in ('npm', 'pnpm', 'yarn') and args[:1] == ['run']:
        args = args[1:]
    return name in _RUNNERS or runner.split('/')[-2:] == ['bin', 'test'] or bool(args and args[0] in _TARGETS.get(name, ()))


def _is_verification_runner(words):
    return _matches_verification_runner(words, skip_flags=_NON_RUN_FLAGS | _LEGACY_WRITE_FLAGS)




def _dotted_name(node):
    if isinstance(node, ast.Name):
        return node.id
    if isinstance(node, ast.Attribute):
        receiver = _dotted_name(node.value)
        return f'{receiver}.{node.attr}' if receiver else None
    return None


def _inline_argv(source):
    try:
        tree = ast.parse(source)
    except SyntaxError:
        return None

    modules, values = set(), {}

    def glob(node):
        if (isinstance(node, ast.Call) and isinstance(node.func, ast.Name)
                and node.func.id in ('sorted', 'list') and len(node.args) == 1 and not node.keywords):
            node = node.args[0]
        match node:
            case ast.Call(func=ast.Attribute(value=ast.Call(func=constructor,
                          args=[ast.Constant(value=str(directory))], keywords=[]), attr='glob'),
                          args=[ast.Constant(value=str(pattern))], keywords=[]):
                namespace = {'Path': 'Path', 'pathlib.Path': 'pathlib'}.get(_dotted_name(constructor))
                if namespace in modules and re.fullmatch(r'[\w./*?+-]+', pattern) and not pattern.startswith('/'):
                    return posixpath.join(directory, pattern)
        return None

    def argv(node):
        match node:
            case ast.Constant(value=str(value)):
                return value
            case ast.Name(id=name):
                return values.get(name)
            case ast.List(elts=items) | ast.Tuple(elts=items):
                words = []
                for item in items:
                    if isinstance(item, ast.Starred):
                        expanded = argv(item.value)
                        if not isinstance(expanded, list):
                            return None
                        words.extend(expanded)
                    else:
                        word = argv(item)
                        if not isinstance(word, str):
                            return None
                        words.append(word)
                return words
            case ast.BinOp(left=left, op=ast.Add(), right=right):
                a, b = argv(left), argv(right)
                if isinstance(a, list) and isinstance(b, list):
                    return a + b
            case ast.ListComp(elt=ast.Call(func=ast.Name(id='str'), args=[ast.Name(id=name)], keywords=[]),
                              generators=[ast.comprehension(target=ast.Name(id=target), iter=source,
                                                           ifs=[], is_async=0)]) if name == target:
                if pattern := glob(source):
                    return [pattern]
            case _:
                if pattern := glob(node):
                    return [pattern]
        return None

    for statement in tree.body[:-1]:
        match statement:
            case ast.Import(names=names) if all(n.name in {'pathlib', 'pytest', 'subprocess', 'sys'} and not n.asname for n in names):
                modules.update(n.name for n in names)
            case ast.ImportFrom(module='pathlib', names=[ast.alias(name='Path', asname=None)], level=0):
                modules.add('Path')
            case ast.Assign(targets=[ast.Name(id=name)], value=value) if name not in (
                    modules | {'str', 'sorted', 'list', 'SystemExit', 'Path', 'pathlib', 'pytest',
                               'subprocess', 'sys', '__builtins__'}):
                if (words := argv(value)) is None:
                    return None
                values[name] = words
            case _:
                return None
    if not tree.body:
        return None
    match tree.body[-1]:
        case ast.Expr(value=call):
            pass
        case ast.Raise(exc=ast.Call(func=ast.Name(id='SystemExit'), args=[call], keywords=[]), cause=None):
            pass
        case _:
            return None
    if (isinstance(call, ast.Call) and not call.keywords and len(call.args) == 1
            and isinstance(call.func, ast.Attribute) and isinstance(call.func.value, ast.Name)
            and call.func.value.id == 'sys' and 'sys' in modules and call.func.attr == 'exit'):
        call = call.args[0]
    match call:
        case ast.Call(func=ast.Attribute(value=ast.Name(id='pytest'), attr='main'), args=[args], keywords=[]) if 'pytest' in modules:
            words = argv(args)
            return ['pytest', *words] if isinstance(words, list) else None
        case ast.Call(func=ast.Attribute(value=ast.Name(id='subprocess'), attr=('run' | 'call' | 'check_call')),
                      args=[args], keywords=keywords) if 'subprocess' in modules:
            if all(k.arg == 'check' and isinstance(k.value, ast.Constant) and k.value.value is True for k in keywords):
                words = argv(args)
                if isinstance(words, list) and words and words[0] in ('pytest', 'py.test'):
                    return words
    return None


def _pytest_target(target):
    path, separator, node = target.partition('::')
    # Do not erase traversal before deciding whether a glob covers this path.
    return target if '..' in path.split('/') else shell._path(path) + separator + node


def _normalize(words, environment=()):
    if not _is_verification_runner(words):
        return None
    name, *args = words
    if re.fullmatch(_PYTHON, posixpath.basename(name)) and (name.startswith('/') or '/' not in name):
        args = _strip_python_flags(args)
        if args[:2] == ['-m', 'pytest'] and name in ('python', 'python3'):
            name, args = 'pytest', args[2:]
        elif args and posixpath.basename(args[0]) == 'runtests.py':
            name = 'python'
    if name == 'py.test':
        name = 'pytest'
    pytest = name == 'pytest' or name.startswith('/') and posixpath.basename(name) in ('pytest', 'py.test')
    verbosity = _legacy_verbosity([name, *args])
    if verbosity is not None:
        level, words = verbosity
        return name, (*words[1:], f'--verbosity={level}'), None, frozenset(environment)
    if not pytest:
        return name, tuple(args), None, frozenset(environment)

    options, targets = [], []
    maxfail = 0
    values = list(reversed(args))
    while values:
        arg = values.pop()
        flag, equal, value = arg.partition('=')
        if flag == '--':
            targets.extend(_pytest_target(word) if pytest else word for word in reversed(values))
            break
        if pytest:
            if not equal and (flag == '--exitfirst' or re.fullmatch(r'-[qvx]+', flag) and 'x' in flag):
                maxfail = 1
                continue
            if re.fullmatch(r'-[qv]+', flag) or flag in VERIFICATION_SPEC.pytest_ignored_flags:
                continue
            if flag in VERIFICATION_SPEC.pytest_value_flags:
                if not equal and (not values or not values.pop()):
                    return None
                continue
            if flag.startswith('-W'):
                continue
            if flag in VERIFICATION_SPEC.pytest_semantic_flags:
                value = value if equal else values.pop() if values else None
                if value is None:
                    return None
                if (flag, value) == ('-p', 'no:cacheprovider') or flag in {'-o', '--override-ini'} and value.startswith('cache_dir='):
                    continue
                if flag == '--maxfail':
                    try:
                        maxfail = max(0, int(value))
                    except ValueError:
                        return None
                    continue
                options.append((flag, value))
                continue
            if flag.startswith(('-k', '-m')) and not flag.startswith('--'):
                options.append((arg[:2], arg[2:].removeprefix('=')))
                continue
        if arg.startswith('-'):
            # An unrecognized option may take a value. Keep the argument order.
            return name, tuple(args), None, frozenset(environment)
        targets.append(_pytest_target(arg) if pytest else arg)
    if maxfail:
        options.append(('--maxfail', str(maxfail)))
    return name, tuple(item for pair in sorted(options) for item in pair), frozenset(targets), frozenset(environment)


def _signature(command, directories=None, *, cwd=()):
    prefix = next((part for part, _ in _parts(command.strip()) if not re.match(r'^cd\s', part)), '')
    try:
        first = shlex.split(prefix, comments=True)
    except ValueError:
        return None
    argv, environment = _verification_prefix(first)
    if argv and re.fullmatch(_PYTHON, argv[0]):
        argv = [argv[0], *_strip_python_flags(argv[1:])]
    if argv and re.fullmatch(_PYTHON, argv[0]) and argv[1:2] == ['-c']:
        if (prefix != command.strip() or len(argv) != 3
                or any(token['operator'] or token[0].startswith('"') and re.search(r'(?<!\\)[$`]', token[0])
                       for token in shell._shell_tokens(prefix))):
            return None
        return _normalize(_inline_argv(argv[-1]) or [], tuple(environment))
    return _normalize(_verification_words(command, allow_setup=False, directories=directories, cwd=cwd),
                      tuple(environment))


def _scratch(path, cwd=()):
    path = re.sub(r'^\$(?:\{PWD\}|PWD)/', '', path)
    if not re.fullmatch(r'[\w./-]+', path) or '..' in path.split('/'):
        return False

    def hidden(path):
        first = path.split('/', 1)[0]
        return first.startswith('.') and first not in {'.', '..', '.git', '.github', '.hg', '.svn'}

    path = shell._path(path)
    if path.startswith('/tmp/'):
        return True
    resolved = shell._scope(path, _directory(cwd, None))
    return hidden(path) and (hidden(resolved) or resolved.startswith('/tmp/'))


def _scratch_setup(command, cwd):
    # A whole quoted "$PWD/..." operand is also relative to the tracked cwd.
    for token in reversed(list(shell._shell_tokens(command))):
        if (re.fullmatch(r'"\$(?:\{PWD\}|PWD)/[\w./-]+"', token[0])
                and (token.start() == 0 or command[token.start() - 1].isspace())
                and (token.end() == len(command) or command[token.end()].isspace())):
            relative = './' + token[0].split('/', 1)[1][:-1]
            command = command[:token.start()] + relative + command[token.end():]
    try:
        parts = shell._shell_commands(command)
        if len(parts) == 1:
            [(words, separator)] = parts
            name, *args = words
            if separator or name not in ('mkdir', 'rm'):
                return False
            recursive, force = {'-r', '-R', '--recursive'}, {'-f', '--force'}
            flags = {'-p', '--parents'} if name == 'mkdir' else recursive | force
            options, paths = shell._options(args, flags, intermixed=True)
            used = {flag for flag, _ in options}
            return (bool(paths) and all(_scratch(path, cwd) for path in paths)
                    and (name == 'mkdir' or bool(used & recursive and used & force)))

        [(git, pipe), (tar, separator)] = parts
        if (pipe != '|' or separator or git[:2] != ['git', 'archive'] or len(git) != 3
                or not re.fullmatch(r'\w[\w./~^+-]*', git[2]) or tar[:1] != ['tar']):
            return False
        extraction = ('-x', '--extract')
        options, operands = shell._options(tar[1:], extraction, ('-f', '--file', '-C', '--directory'))
        files = [value for flag, value in options if flag in ('-f', '--file')]
        targets = [value for flag, value in options if flag in ('-C', '--directory')]
        return (not operands and sum(flag in extraction for flag, _ in options) == 1
                and files in ([], ['-']) and len(targets) == 1 and _scratch(targets[0], cwd))
    except (ValueError, IndexError):
        return False


def _parts(command):
    start = 0
    for token in shell._shell_tokens(command):
        if token.start() < start:
            continue
        operator = token['operator']
        if operator in (';', '\n') or operator == '&' and command.startswith('&&', token.start()):
            yield command[start:token.start()].strip(), operator
            start = token.start() + (2 if operator == '&' else 1)
    yield command[start:].strip(), None


def _command(command):
    if not isinstance(command, str) or not command.strip() or '\0' in command:
        return None
    return shell._cached(_COMMAND_CACHE, command, lambda: _parse_command(command))


def _parse_command(command):
    command, _ = _unwrap_group(command)
    directories = []
    if signature := _signature(command, directories):
        parts = list(_parts(command.strip()))
        preamble = any(separator == '&' for _, separator in parts[:len(directories)])
        return Batch(checks=[(signature, tuple(directories))],
                     masks_exit=_masked_command(command),
                     short_circuits=preamble,
                     masks_short_circuit=preamble and any(sep == ';' for _, sep in parts[:-1]))

    wrappers = {}

    def substitute(match):
        head = match['head']
        python, _ = list(_parts(head))[-1]
        if not re.fullmatch(rf'{_PYTHON}[ \t]+{_PYTHON_FLAGS}-', python):
            raise ValueError('unsupported heredoc command')
        key = f'\0{len(wrappers)}\0'
        wrappers[key] = _normalize(_inline_argv(match['body']) or [])
        return head[:head.rfind(python)] + key

    try:
        command = _HEREDOC.sub(substitute, command)
    except ValueError:
        return None
    batch = Batch()
    cwd = []
    parts = list(_parts(command.strip()))
    if len(parts) > 1 and parts[-2][1] == '&' and not parts[-1][0]:
        return None
    remaining = iter(enumerate(parts))
    for index, (part, separator) in remaining:
        if not part:
            if separator == '&':
                return None
            continue
        first = index == len(cwd)  # Only leading cd preambles precede this check.
        check = wrappers.get(part) or _signature(part, cwd=cwd)
        masked = part in wrappers or _masked_command(part)
        if (check is None and separator in (';', '&', '\n') and parts[index + 1][0]
                and any(token['operator'] == '>' for token in shell._shell_tokens(part))):
            for end in range(min(index + 3, len(parts) - 1), index, -1):
                # Keep the actual separators, particularly the && after a check.
                joined = ''.join(source + {';': '; ', '\n': '\n', '&': ' && '}[sep]
                                 for source, sep in parts[index:end]) + parts[end][0]
                if check := _signature(joined, cwd=cwd):
                    masked = _masked_command(joined)
                    batch.masks_short_circuit |= batch.short_circuits and masked
                    for _ in range(end - index):
                        index, _ = next(remaining)
                    separator = parts[index][1]
                    break
        has_next = any(p for p, _ in parts[index + 1:])
        sequence_continues = separator in (';', '\n') and has_next
        batch.masks_short_circuit |= batch.short_circuits and sequence_continues
        batch.short_circuits |= separator == '&'
        try:
            words = shlex.split(part)
        except ValueError:
            return None
        if (len(words) == 2 and words[0] == 'cd' and separator == '&'
                and not words[1].startswith('-') and re.fullmatch(r'[\w./-]+', words[1])):
            cwd.append(words[1])
        elif check:
            batch.checks_first_in_chain &= first
            batch.checks.append((check, tuple(cwd)))
            batch.masks_exit |= masked or sequence_continues
        elif _scratch_setup(part, cwd):
            batch.has_scratch_setup = True
        elif _literal_echo(part) or _readonly_observation(part):
            observed = ' && '.join([*(f'cd {shlex.quote(path)}' for path in cwd), part])
            batch.observations.append({'name': 'bash', 'arguments': {'command': observed}})
        else:
            return None
    return batch if batch.checks or batch.observations or not cwd else None


def _masked_command(command):
    return (not _exit_preserving_log_display(command)
            and (bool(re.search(rf'\b{_PYTHON}[ \t]+{_PYTHON_FLAGS}-c\s', command))
                 or any(token['operator'] in (';', '|', '>') for token in shell._shell_tokens(command))))


def history_verification_commands(command):
    from .shell_parse import split_shell_commands as _commands

    if is_verification_command(command):
        yield command
        return
    if not isinstance(command, str):
        return
    parts = _commands(command) or []
    cwd = []
    for index, part in enumerate(parts):
        try:
            words = shlex.split(part.source, comments=True)
        except ValueError:
            break
        if len(words) == 2 and words[0] == 'cd' and not words[1].startswith('-'):
            if index + 1 >= len(parts) or parts[index + 1].before != '&&':
                break  # The working directory of the later commands is ambiguous.
            cwd.append(part.source)
            continue
        prefix = ' && '.join([*cwd, part.source])
        if index + 1 < len(parts):
            following = parts[index + 1]
            if following.before in (';', '\n', '&&'):
                combined = prefix + (' && ' if following.before == '&&' else '; ') + following.source
                if _signature(combined):
                    yield combined
                    continue
        if _signature(prefix):
            yield prefix



def verification_exit_code(result):
    code = result.get('exit_code')
    if type(code) is not int and isinstance(result.get('details'), Mapping):
        code = result['details'].get('exitCode')
    return code if type(code) is int else None


def _valid_verification_code(code):
    return type(code) is int and 0 <= code < 126


def verification_outcome(command, result, *, compound=False):
    """Return a verification exit code (highest among observed checks), or None if invalid."""
    if compound:
        return _observed_verification_outcome(command, result)
    overall = verification_exit_code(result)
    if overall is not None and not _valid_verification_code(overall):
        return None
    batch = _command(command)
    if batch is None and has_verification_stage(command):
        # An opaque statement outside the check can also mask the runner's status.
        return _observed_verification_outcome(command, result)
    if not (batch and batch.checks and batch.masks_exit):
        return overall

    # Shell status cannot reveal the outcome of a check inside inline Python.
    if _HEREDOC.search(command) or re.search(rf'\b{_PYTHON}[ \t]+{_PYTHON_FLAGS}-c\s', command):
        return None
    details = result.get('details') or {}
    if not isinstance(details, Mapping):
        details = {}
    if result.get('subcommands_truncated') or details.get('subcommandsTruncated'):
        return None
    records = result.get('subcommands', details.get('subcommands'))
    if not isinstance(records, list) or not records:
        return None

    expected = Counter(signature for signature, _ in batch.checks)
    observed = Counter()
    replay_keys = None
    verdict = 0
    for record in records:
        if not isinstance(record, Mapping) or not isinstance(source := record.get('command'), str):
            return None
        if restored := _unwrap_replay_stage(source):
            if replay_keys is None:
                replay_keys = {_replay_stage_key(stage) for _, stmt in top_level_statements(command) or ()
                               for stage in split_pipeline_stages(stmt)}
            if _debug_stage_key(restored) not in replay_keys:
                continue
            source = restored
        # A DEBUG callback captures the redirected runner separately from its
        # log display. Admission of the full command already checked the log.
        redirect = next((token.start() for token in shell._shell_tokens(source)
                         if token['operator'] == '>'), None)
        signature = _signature(source[:redirect])
        if signature not in expected:
            continue
        observed[signature] += 1
        pipeline = record.get('pipestatus')
        codes = pipeline if isinstance(pipeline, list) and pipeline else [record.get('exit_code')]
        if not all(map(_valid_verification_code, codes)):
            return None
        verdict = max(verdict, codes[0])
    return verdict if observed == expected else None


def is_verification_command(command):
    batch = _command(command)
    return bool(batch and batch.checks) or is_inline_python_verification(command)

_STATIC_RUNNERS = frozenset({'mypy', 'pyright', 'eslint', 'tsc', 'pylint', 'flake8', 'ruff',
                             'black', 'isort', 'py_compile', 'compileall'})


def verification_category(command):
    """Classify a recognized batch as static checks or other verification."""
    batch = _command(command)
    if not batch or not batch.checks:
        return 'verification' if is_inline_python_verification(command) else None
    for (runner, args, _, _), _ in batch.checks:
        name = posixpath.basename(runner)
        if re.fullmatch(_PYTHON, name) and args[:1] == ('-m',):
            name = args[1]
        elif re.fullmatch(_PYTHON, name) and args:
            name = posixpath.basename(args[0])
        if name not in _STATIC_RUNNERS:
            return 'verification'
    return 'static'


def is_non_mutating_verification(command):
    """Recognize checks without explicit setup writes or output files."""
    batch = _command(command)
    return bool(batch and batch.checks and not batch.has_scratch_setup
                and not any(token['operator'] == '>' for token in shell._shell_tokens(command))
                and not any(_stage_words(stage)[:1] == ['tee']
                            for _, stmt in top_level_statements(_unwrap_group(command)[0]) or ()
                            for stage in split_pipeline_stages(stmt)[1:]))


def verification_ran_all_commands(command, succeeded):
    batch = _command(command)
    return bool(batch and batch.checks and (not batch.short_circuits
        or not batch.masks_short_circuit and (succeeded or batch.checks_first_in_chain
                                              and len(batch.checks) == 1 and not batch.observations)))


def verification_directories(command):
    batch = _command(command)
    return [directories for _, directories in batch.checks] if batch else []


def normalize_verification_command(command, *, directories=None):
    batch = _command(command)
    if not batch or len(batch.checks) != 1 or any(
        not _literal_echo(observation['arguments']['command']) for observation in batch.observations
    ):
        return None
    (name, args, targets, environment), paths = batch.checks[0]
    if directories is not None:
        directories.extend(paths)
    return name, args, targets if not environment else (targets, environment)


def _batch(calls):
    batch = Batch()
    for call in calls or []:
        try:
            name, args = shell._call(call)
        except ValueError:
            return None
        if name == 'bash' and (parts := _command(args.get('command'))):
            batch.checks.extend(parts.checks)
            batch.observations.extend(parts.observations)
        elif shell.is_readonly_action(name, args):
            batch.observations.append(call)
        else:
            return None
    return batch


def _directory(paths, workspace):
    cwd = workspace or '.'
    for path in paths:
        path = re.sub(r'^\$(?:\{PWD\}|PWD)(?=/|$)', '.', path)
        cwd = posixpath.normpath(posixpath.join(cwd, path))
    return cwd


def _target_covers(candidate_target, required_target):
    if not candidate_target:
        return True
    required_path, _, required_node = required_target.partition('::')
    if '::' not in candidate_target and any(char in candidate_target for char in '*?['):
        pattern, path = candidate_target.split('/'), required_path.split('/')
        if '..' in pattern or '..' in path:
            return False
        return candidate_target == required_target or (
            not any(char in required_path for char in '*?[') and len(pattern) == len(path)
            and all((not part.startswith('.') or glob.startswith('.')) and fnmatchcase(part, glob)
                    for glob, part in zip(pattern, path)))
    if candidate_target == required_target:
        return True
    if '::' in required_target:
        if '::' in candidate_target:
            candidate_path, candidate_node = candidate_target.split('::', 1)
            return candidate_path == required_path and required_node.startswith(candidate_node + '::')
        return required_path == candidate_target or required_path.startswith(candidate_target + '/')
    if '::' in candidate_target:
        return False
    return required_target.startswith(candidate_target.rstrip('/') + '/')


def _covers(candidate, required, workspace, *, reference_only=False):
    (name, args, targets, env), dirs = candidate
    (required_name, required_args, required_targets, required_env), required_dirs = required
    if name != required_name or env != required_env:
        return False
    cwd, required_cwd = (_directory(paths, workspace) for paths in (dirs, required_dirs))
    if name == 'python' and args and required_args and args[0].endswith('.py') and required_args[0].endswith('.py'):
        script = posixpath.normpath(posixpath.join(cwd, args[0]))
        required_script = posixpath.normpath(posixpath.join(required_cwd, required_args[0]))
        if script != required_script:
            absolute, relative = sorted((script, required_script), key=lambda path: not path.startswith('/'))
            if (workspace or dirs and required_dirs or not absolute.startswith('/') or relative.startswith('/')
                    or '/' not in relative or not absolute.endswith('/' + relative)):
                return False
        args, required_args = args[1:], required_args[1:]
    elif cwd != required_cwd:
        if workspace or dirs and required_dirs or not (cwd.startswith('/') or required_cwd.startswith('/')):
            return False
    if targets is not None and required_targets is not None:
        candidate_options = list(zip(args[::2], args[1::2]))
        required_options = list(zip(required_args[::2], required_args[1::2]))
        candidate_limit = next((int(value) for flag, value in candidate_options if flag == '--maxfail'), 0)
        required_limit = next((int(value) for flag, value in required_options if flag == '--maxfail'), 0)
        if candidate_limit and (not required_limit or candidate_limit < required_limit):
            return False
        args = [pair for pair in candidate_options if pair[0] != '--maxfail']
        required_args = [pair for pair in required_options if pair[0] != '--maxfail']
        # An unfiltered run can inform a keyword-selected run, but its output
        # and exit code cannot substitute for the selected invocation.
        if reference_only and not candidate_limit and not any(flag == '-k' for flag, _ in args):
            required_args = [pair for pair in required_args if pair[0] != '-k']
    if args != required_args:
        return False
    if targets is None or required_targets is None:
        return targets == required_targets
    return not targets or (bool(required_targets) and all(
        any(_target_covers(got, wanted) for got in targets) for wanted in required_targets))


def _public_check(check):
    (name, args, targets, environment), directories = check
    return [name, list(args),
            None if targets is None else sorted(targets),
            sorted(environment), list(directories)]


def _cover_checks(candidate_checks, required_checks, workspace=None):
    covered_checks, remaining_checks = [], []
    for check in required_checks:
        if any(_covers(got, check, workspace) for got in candidate_checks):
            covered_checks.append(check)
            continue
        required_signature, required_dirs = check
        required_name, required_args, required_targets, required_env = required_signature
        partial_covered = set()
        if required_name == 'pytest' and required_targets:
            base_required = ((required_name, required_args, frozenset(), required_env), required_dirs)
            for got in candidate_checks:
                candidate_signature, candidate_dirs = got
                candidate_name, candidate_args, candidate_targets, candidate_env = candidate_signature
                if not candidate_targets:
                    continue
                base_candidate = ((candidate_name, candidate_args, frozenset(), candidate_env), candidate_dirs)
                if not _covers(base_candidate, base_required, workspace):
                    continue
                partial_covered.update(
                    wanted for wanted in required_targets
                    if any(_target_covers(got_target, wanted) for got_target in candidate_targets))
        if partial_covered:
            remaining_targets = frozenset(required_targets - partial_covered)
            covered_checks.append(((required_name, required_args, frozenset(partial_covered), required_env), required_dirs))
            if remaining_targets:
                remaining_checks.append(((required_name, required_args, remaining_targets, required_env), required_dirs))
        else:
            remaining_checks.append(check)
    return covered_checks, remaining_checks


def match_verification_calls(candidate_calls, authority_calls, *, workspace=None):
    candidate, authority = _batch(candidate_calls), _batch(authority_calls)
    if candidate is None or authority is None:
        return {'matched': False, 'details': {'unsupported_batch': True}}
    covered_checks, remaining_checks = _cover_checks(candidate.checks, authority.checks, workspace)
    missing_checks = len(remaining_checks)
    observed = shell.extract_info_set(candidate.observations, workspace=workspace)
    missing_observations = [call for call in authority.observations if not shell._match_info(
        observed, shell.extract_info_set([call], workspace=workspace))['matched']]
    return {'matched': bool(authority.checks and not missing_checks and not missing_observations),
            'details': {'covered': [_public_check(check) for check in covered_checks],
                        'remaining': [_public_check(check) for check in remaining_checks],
                        'missing_verifications': missing_checks, 'missing_readonly': missing_observations}}


def _stage_words(stage):
    try:
        words = shlex.split(stage, comments=True)
    except ValueError:
        return []
    words, _ = _verification_prefix(words)
    return _unwrap_timeout(words)


def _verification_stage_indices(stages):
    for index, stage in enumerate(stages):
        if _matches_verification_runner(_stage_words(stage), skip_flags=_NON_RUN_FLAGS):
            yield index


def verification_stage_index(command):
    """Return the 0-based pipeline stage index of the first verification runner, or None."""
    return next(_verification_stage_indices(split_pipeline_stages(command)), None)


def has_verification_stage(command: Any) -> bool:
    return is_verification_command(command) or any(
        verification_stage_index(stmt) is not None for _, stmt in top_level_statements(command) or ()
    )


_CD_PREAMBLE = re.compile(r'cd[ \t]+([\w./][\w./-]*)')


def _literal_echo(statement):
    if not re.match(r'echo(?:[ \t]|$)', statement):
        return False
    try:
        [(_, separator)] = shell._shell_commands(statement)
        return separator is None
    except ValueError:
        return False


def _verification_outputs_are_temporary(statements, workspace):
    checking = False
    try:
        for _, statement in statements:
            stages = split_pipeline_stages(statement)
            checking |= next(_verification_stage_indices(stages), None) is not None
            if not checking:
                continue
            for stage in stages:
                words = _stage_words(stage)
                if words and posixpath.basename(words[0]) == 'tee':
                    [((_, target), separator)] = shell._shell_commands(stage)
                    if separator or not _temporary_output(target) or not _outside_workspace(target, workspace):
                        return False
                for token in SHELL_TOKEN_RE.finditer(stage):
                    if token[0] not in ('>', '>>', '&>', '&>>'):
                        continue
                    target = _log_target(stage[token.end():]) if token[0] == '>' else None
                    if not target or not _outside_workspace(target, workspace):
                        return False
    except ValueError:
        return False
    return True


def _is_readonly_preamble(stmt: str) -> bool:
    if _CD_PREAMBLE.fullmatch(stmt) or _literal_echo(stmt):
        return True
    if _mutating_git_command(stmt) or any(
        token['operator'] not in (None, '|') or token[0].startswith('#') for token in shell._shell_tokens(stmt)
    ):
        return False
    if _readonly_pipe_remainder(stmt):
        return True
    stages = split_pipeline_stages(stmt)
    if len(stages) < 2 or not _readonly_pipe_remainder(stages[0]):
        return False
    try:
        for stage in stages[1:]:
            # The info parser rejects expansions that shlex would pass through as literals.
            [((name, *args), separator)] = shell._shell_commands(stage)
            if separator is not None or not _readonly_pipe_stage(name, args):
                return False
    except ValueError:
        return False
    return True


def _scratch_verification_path(path):
    path = posixpath.normpath(path.partition('::')[0])
    return path in ('/tmp', '/var/tmp') or path.startswith(('/tmp/', '/var/tmp/'))


def _verification_stage_has_diagnostic_output(stage):
    end = next((token.start() for token in shell._shell_tokens(stage)
                if token['operator'] in ('>', '>>', '&>', '&>>', '2>&1', '<')), len(stage))
    words = _stage_words(stage[:end])
    if not words:
        return False
    name, *args = words
    name = posixpath.basename(name)
    if re.fullmatch(_PYTHON, name):
        args = _strip_python_flags(args)
        if args[:2] == ['-m', 'pytest']:
            name, args = 'pytest', args[2:]
        elif args and _scratch_verification_path(args[0]):
            return True
    if name not in ('pytest', 'py.test'):
        return any(_scratch_verification_path(arg) for arg in words)

    value_flags = VERIFICATION_SPEC.pytest_value_flags | VERIFICATION_SPEC.pytest_semantic_flags
    options = iter(args)
    for arg in options:
        flag, equal, value = arg.partition('=')
        if arg == '--':
            return any(_scratch_verification_path(path) for path in options)
        if flag in value_flags and not equal:
            value = next(options, '')
        if (re.fullmatch(r'-[qvxs]*s[qvxs]*', flag) or (flag, value) == ('--capture', 'no')
                or _scratch_verification_path(arg)):
            return True
    return False


def _verification_has_diagnostic_output(statements):
    # Keep status annotations and displays of the check's own temporary log,
    # but not independent observations whose contents would be lost on promotion.
    trailing = []
    check = None
    stashed = False
    for _, statement in (*statements, (None, '')):
        stages = split_pipeline_stages(statement)
        indices = list(_verification_stage_indices(stages))
        if not indices and statement:
            if check is None:
                stashed |= bool(re.fullmatch(r'git stash(?: push)?(?: -q)?', statement))
            else:
                trailing.append(statement)
            continue
        if trailing:
            suffix = '; ' + '; '.join(trailing)
            redirect = next((token.end() for token in shell._shell_tokens(check)
                             if token['operator'] == '>'), None)
            displays_log = (redirect is not None
                            and not any(re.match(r'cat(?:[ \t]|$)', display) for display in trailing)
                            and _log_display(check[redirect:] + suffix, '.'))
            if not displays_log:
                for display in trailing:
                    if stashed and re.fullmatch(r'git stash pop(?: -q)?', display):
                        stashed = False
                    elif not (_CD_PREAMBLE.fullmatch(display)
                              or re.fullmatch(_STATUS_ECHO, display) or re.fullmatch(_STATUS_PRINTF, display)):
                        return True
            trailing.clear()
        check = statement
        if any(_verification_stage_has_diagnostic_output(stages[index]) for index in indices):
            return True
    return False


def admit_verification(command, *, workspace=None) -> bool | dict:
    """Admit a whole verification batch or defer to a later verification statement."""
    inner, subshell = _unwrap_group(command)
    statements = top_level_statements(inner) or ()
    # The stage-only fallback must not bypass output-file validation. Leave
    # unrelated preambles on the existing deferred-admission path.
    if (not _verification_outputs_are_temporary(statements, workspace)
            or _verification_has_diagnostic_output(statements)):
        return False
    batch = _command(command)
    # Trimming a shell group is for analysis only; never use it for source offsets.
    if isinstance(command, str) and inner != command.strip():
        # Bash does not observe commands inside a subshell. Its overall status
        # can stand in only for one check whose status is not masked.
        return (bool(batch and batch.checks and not batch.has_scratch_setup and statements)
                and (not subshell or len(batch.checks) == 1 and not batch.masks_exit))
    if batch and batch.checks and not batch.has_scratch_setup:
        # Whole-command recognition can include inline checks invisible to the
        # Bash observer. Only bypass the trigger when it can see every check.
        if sum(verification_stage_index(stmt) is not None for _, stmt in statements) == len(batch.checks):
            return True
    for before, stmt in statements:
        if before not in (None, '&&', ';'):
            break
        if verification_stage_index(stmt) is not None:
            return True
        if not _is_readonly_preamble(stmt):
            break
    trigger = match_or_fork_trigger(command, lambda stmt: verification_stage_index(stmt) is not None)
    return Admit.deferred(trigger) if isinstance(trigger, ForkTrigger) else trigger


def tool_succeeded(entry) -> bool:
    res = entry.result if isinstance(entry.result, Mapping) else {}
    return entry.status is ActionStatus.SUCCEEDED and entry.is_error is not True and res.get('is_error') is not True


def is_verification_call(tool_name, arguments) -> bool:
    return tool_name == 'bash' and isinstance(arguments, Mapping) and is_verification_command(arguments.get('command'))


def is_verification_entry(entry) -> bool:
    return is_verification_call(entry.tool_name, entry.arguments)


def verification_entry_outcome(entry: ToolRecord, *, compound: bool = False) -> int | None:
    if entry.tool_name != 'bash' or entry.status not in (ActionStatus.SUCCEEDED, ActionStatus.FAILED):
        return None
    command = entry.arguments.get('command')
    result = entry.result if isinstance(entry.result, Mapping) and entry.result else {'exit_code': entry.exit_code}
    if compound and (code := verification_outcome(command, result, compound=True)) is not None:
        return code
    return verification_outcome(command, result) if is_verification_command(command) else None


_MUTATING_GIT = frozenset({
    'stash', 'checkout', 'reset', 'clean', 'apply', 'commit', 'restore', 'merge', 'rebase',
    'cherry-pick', 'am', 'mv', 'rm',
})
_GIT_OPTIONS_WITH_VALUE = frozenset({'-C', '-c', '--git-dir', '--work-tree', '--namespace', '--config-env'})


def _mutating_git_command(command: str | None) -> bool:
    for words in bash_commands(command):
        if not words or posixpath.basename(words[0]) != 'git':
            continue
        operands = iter(words[1:])
        for word in operands:
            if word in _GIT_OPTIONS_WITH_VALUE:
                next(operands, None)
            elif not word.startswith('-'):
                if word in _MUTATING_GIT:
                    return True
                break
    return False


def is_workspace_shell_mutation(command: str | None) -> bool:
    return _mutating_git_command(command) or (
        not shell.is_readonly_action('bash', {'command': command})
        and not is_verification_command(command)
    )


def is_workspace_mutation(
    entry, workspace: str | None = None, *, record: ActionWriteRecord | None = None,
) -> bool:
    """Use recorded writes and explicit Git mutations; otherwise classify the tool call."""
    tool, args = entry.tool_name, entry.arguments
    if tool == 'bash':
        command = args.get('command')
        if record is None and entry.status in (ActionStatus.SUCCEEDED, ActionStatus.FAILED):
            return is_workspace_shell_mutation(command)
        if _mutating_git_command(command):
            return True
    if record is not None:
        return record_wrote_workspace(record, workspace or '')
    return tool in ('edit', 'write') and is_workspace_write(args.get('path'), workspace or '')


def _directories_in_workspace(directories, workspace):
    root = posixpath.normpath(workspace) if workspace else None
    cwd: list[str] = []
    for path in directories:
        for variable in ('$PWD', '${PWD}'):
            if path == variable or path.startswith(variable + '/'):
                path = '.' + path[len(variable):]
                break
        if path.startswith('~') or any(char in path for char in '$*?[]{}'):
            return False
        if path.startswith('/'):
            if root is None or not (path == root or path.startswith(root.rstrip('/') + '/')):
                return False
            cwd = []
            path = path[len(root):].lstrip('/')
        for component in path.split('/'):
            if component == '..':
                if not cwd:
                    return False
                cwd.pop()
            elif component and component != '.':
                cwd.append(component)
    return True


def workspace_verification(command: str | None, workspace: str | None = None) -> bool:
    checks = verification_directories(command)
    return bool(checks) and all(_directories_in_workspace(dirs, workspace) for dirs in checks)


def _legacy_verbosity(words):
    if not words:
        return None
    name = posixpath.basename(words[0])
    start = 1
    if re.fullmatch(_PYTHON, name):
        args = _strip_python_flags(words[1:])
        start = len(words) - len(args)
        if not args:
            return None
        if args[:2] == ['-m', 'unittest']:
            name, start = 'unittest', start + 2
        elif posixpath.basename(args[0]) == 'manage.py' and args[1:2] == ['test']:
            name, start = 'manage.py', start + 2
        else:
            name, start = posixpath.basename(args[0]), start + 1
    if name not in {'runtests', 'runtests.py', 'manage.py', 'unittest'}:
        return None
    unittest = name == 'unittest'
    level, _, remaining = _parse_verbosity(
        words[start:], flags=('-v', '--verbosity'), bare_v=2 if unittest else None,
        fixed={'-q': 0, '--quiet': 0, '--verbose': 2} if unittest else {}, maximum=9,
    )
    return (level, (*words[:start], *remaining)) if level is not None else None


def _parse_verbosity(args, *, flags, fixed, bare_v=None, numeric=True, default=1, maximum=3):
    level, kept, consumed = default, [], []
    args = iter(args)
    arg = next(args, None)
    while arg is not None:
        if arg == '--':
            kept.extend((arg, *args))
            break
        flag, sep, value = arg.partition('=')
        following = next(args, None)
        if arg in fixed:
            level = fixed[arg]
        elif flag in flags:
            if flag == '-v' and not sep and bare_v is not None and (
                    not numeric or following is None or not following.isdecimal()):
                level = bare_v
            else:
                if not numeric:
                    return None, (), ()
                if not sep:
                    value, following = following or '', next(args, None)
                    consumed.append(arg)
                    arg = value
                if len(value) != 1 or value not in '0123456789' or int(value) > maximum:
                    return None, (), ()
                level = int(value)
        elif numeric and '-v' in flags and (short := re.fullmatch(r'-v([0-9])', arg)):
            level = int(short[1])
            if level > maximum:
                return None, (), ()
        else:
            kept.append(arg)
            arg = following
            continue
        consumed.append(arg)
        arg = following
    return level, tuple(consumed), tuple(kept)


def _detail_covers(candidate, required):
    required_detail = _legacy_verbosity(_verification_words(required, allow_setup=False))
    if required_detail is None:
        return True
    candidate_detail = _legacy_verbosity(_verification_words(candidate, allow_setup=False))
    return candidate_detail is not None and candidate_detail[0] >= required_detail[0]


def verification_output_covers(candidate: str, required: str) -> bool:
    """Do not replace output with a differently filtered candidate stream."""
    if not _detail_covers(candidate, required):
        return False
    if candidate == required:
        return True

    def filters(command):
        return [token for token in shell._shell_tokens(command) if token['operator'] in ('|', '>')]

    candidate_filters = filters(candidate)
    required_filters = filters(required)
    if not candidate_filters:
        return not required_filters
    if not required_filters or any(token['operator'] == '>' for token in (*candidate_filters, *required_filters)):
        return False
    for command in (candidate, required):
        batch = _command(command)
        if not batch or len(batch.checks) != 1 or batch.observations or batch.has_scratch_setup:
            return False

    def pipeline_key(command, pipe):
        merge_stderr = any(token['operator'] == '2>&1' and token.start() < pipe
                           for token in shell._shell_tokens(command))
        return merge_stderr, _debug_stage_key(command[pipe:])

    return pipeline_key(candidate, candidate_filters[0].start()) == pipeline_key(required, required_filters[0].start())


def covers_verification(previous: str, command: str, workspace: str | None = None) -> bool:
    if not _detail_covers(previous, command):
        return False
    if previous == command:
        return True
    candidate, required = _command(previous), _command(command)
    if not (candidate and required and candidate.checks and required.checks):
        return False
    _, remaining = _cover_checks(candidate.checks, required.checks, workspace)
    return not remaining


_OUTPUT_TRUNCATION = re.compile(
    r'\[truncated|output (?:was )?truncated|(?:lines?|bytes?) (?:omitted|truncated)|'
    r'(?m:^\[stderr\]$)|\[(?:timed out|still running|stopped:|killed by signal:)', re.I,
)
_SED_SUBSTITUTION = re.compile(r's/((?:\\[^\r\n]|[^/\\\r\n])*)/((?:\\[^\r\n]|[^/\\\r\n])*)/[gp0-9]*')


_AWK_PRINT_ARITHMETIC = re.compile(
    r'[ \t]*\{[ \t]*print[ \t]+(?:length\([ \t]*\$[0-9]+[ \t]*\)|\$[0-9]+|[0-9]+)'
    r'(?:[ \t]*[+*-][ \t]*[0-9]+)*[ \t]*;?[ \t]*\}[ \t]*'
)


def _readonly_pipe_stage(name, args):
    if any(type(arg) is not str or arg.startswith(('$PWD/', '${PWD}/', '~')) for arg in args):
        return False
    if name in ('head', 'tail'):
        shell._line_ranges(name, args, '.', stream=True)
        return True
    if name in ('grep', 'egrep', 'fgrep', 'rg'):
        if name == 'rg':
            # A ripgrep config can specify an external preprocessor.
            if args[:1] != ['--no-config']:
                return False
            args = args[1:]
        elif args[:1] == ['-v']:
            # Stream inversion does not change which files are read.
            args = args[1:]
        options, operands = shell._search_options(name, args)
        if any(flag in ('-r', '-R', '--recursive', '--dereference-recursive') for flag, _ in options):
            return False
        patterns = int(not any(flag in ('-e', '--regexp') for flag, _ in options))
        return len(operands) >= patterns and operands[patterns:] in ([], ['-'])
    if name == 'sed':
        return _is_sed_stream_filter(args) or (len(args) == 1 and _SED_SUBSTITUTION.fullmatch(args[0]))
    if name == 'awk':
        # No flags, input paths, or general program syntax. In particular GNU
        # awk can load code without using system(), getline, or redirections.
        return len(args) == 1 and bool(_AWK_PRINT_ARITHMETIC.fullmatch(args[0]))
    if name == 'tr':
        _, operands = shell._options(args, ('-c', '-C', '-d', '-s', '-t'), intermixed=True)
        return 1 <= len(operands) <= 2
    # Allow only options that operate on stdin; no path operands or output flags.
    flags, values = {
        'wc': (('-c', '-l', '-m', '-w', '-L'), ()),
        'cut': (('-s',), ('-b', '-c', '-f', '-d')),
        'sort': (('-b', '-d', '-f', '-h', '-i', '-n', '-r', '-s', '-u', '-V'), ('-k', '-t')),
        'uniq': (('-c', '-d', '-i', '-u'), ('-f', '-s', '-w')),
    }.get(name, (None, ()))
    if flags is None:
        return False
    _, operands = shell._options(args, flags, values, intermixed=True)
    return not operands


def _pytest_output_argv(words):
    name, *args = words
    if re.fullmatch(_PYTHON, posixpath.basename(name)):
        args = _strip_python_flags(args)
        if args[:2] != ['-m', 'pytest']:
            return words
        prefix, args = [name, '-m', 'pytest'], args[2:]
    elif posixpath.basename(name) in ('pytest', 'py.test'):
        prefix = words[:1]
    else:
        return words

    # Compare options separately from targets, preserving order within each.
    # Unknown options may consume a target-looking argument: keep their argv exact.
    value_flags = VERIFICATION_SPEC.pytest_value_flags | VERIFICATION_SPEC.pytest_semantic_flags
    options, targets = [], []
    positional = False
    i = 0
    while i < len(args):
        arg = args[i]
        i += 1
        flag, equal, value = arg.partition('=')
        if positional or not arg.startswith('-'):
            path, node_sep, node = arg.partition('::')
            targets.append((path.rstrip('/') or path) + node_sep + node)
        elif arg == '--':
            positional = True
            targets.append(arg)
        elif flag in value_flags:
            if not equal and i == len(args):
                return words
            value = value if equal else args[i]
            if flag == '-p' and value == 'cacheprovider':
                return words
            cache_override = flag in ('-o', '--override-ini') and value.startswith('cache_dir=')
            if (flag not in ('-W', '--color', '--basetemp') and (flag, value) != ('-p', 'no:cacheprovider')
                    and not cache_override):
                options.extend([arg] if equal else [arg, value])
            i += not equal
        elif arg in ('-pno:cacheprovider', '--disable-warnings', '--no-header') or arg.startswith('-W'):
            continue
        elif (re.fullmatch(r'-(?:[qvxs]+|r[\w]+)', arg) or flag in VERIFICATION_SPEC.pytest_ignored_flags
              or arg == '--exitfirst' or arg.startswith(('-k', '-m'))):
            options.append(arg)
        else:
            return words
    return tuple(prefix), tuple(options), tuple(targets)


def _split_verification_statements(command, workspace):
    statements = top_level_statements(command) or ()
    if not statements or statements[0][0] is not None or any(
        sep not in ('&&', ';') for sep, _ in statements[1:]
    ):
        return None
    if not re.fullmatch(re.escape(statements[0][1]) + ''.join(
        rf'[ \t]*{sep}[ \t]*{re.escape(stmt)}' for sep, stmt in statements[1:]
    ), command.strip(' \t')):
        return None  # Do not drop shell syntax omitted by the statement parser.
    cd, directories = [], []
    while len(cd) + 1 < len(statements) and (preamble := _CD_PREAMBLE.fullmatch(statements[len(cd)][1])):
        cd.append(preamble[0])
        directories.append(preamble[1])
    if _directories_in_workspace(directories, workspace):
        return cd, directories, statements[len(cd):]
    return None


def _join_verification_statements(cd, statements):
    first, *rest = statements
    return ' && '.join([*cd, first[1]]) + ''.join(
        ('; ' if sep == ';' else ' && ') + stmt for sep, stmt in rest
    )


def _unfiltered_check(command, workspace):
    split = _split_verification_statements(command, workspace)
    if split is None or len(split[2]) != 1:
        return None
    _, directories, [(_, check)] = split
    tokens = list(shell._shell_tokens(check))
    if tokens and tokens[-1]['operator'] == '2>&1' and tokens[-1].end() == len(check):
        check = check[:tokens.pop().start()].rstrip(' \t')
    if (any(token['operator'] or token[0].startswith('#') for token in tokens)
            or not is_non_mutating_verification(check)):
        return None
    # Exact argv retains output-affecting flags that coverage intentionally ignores.
    try:
        [(words, separator)] = shell._shell_commands(check)
    except ValueError:
        return None
    outputs = {'--junitxml', '--junit-xml', '--result-log', '--log-file', '--html', '--json-report',
               '--json-report-file', '--cov-report', '--output-file'}
    if (separator is not None or any(type(word) is not str or word.startswith(('~', '$')) for word in words)
            or any(word.partition('=')[0] in outputs for word in words)):
        return None
    # Keep environment prefixes intact; only unwrap a leading timeout.
    words = _unwrap_timeout(words)
    if verbosity := _legacy_verbosity(words):
        return _directory(directories, workspace), verbosity
    return (_directory(directories, workspace), _pytest_output_argv(words)) if words else None


_STATUS_VALUE = r'\$(?:\?|\{PIPESTATUS\[0\]\})'
_STATUS_ECHO = rf'echo[ \t]+(?:{_STATUS_VALUE}|"[\w .:=/-]*{_STATUS_VALUE}[\w .:=/-]*")'
_STATUS_PRINTF = rf'''printf[ \t]+(['"])(?:[\w .:=/]|%[sd%]|\\[nt])+\1[ \t]+(?:{_STATUS_VALUE}|"{_STATUS_VALUE}")'''


def _pipe_filter(source, check, status, workspace, exit_code):
    merge = next((t for t in shell._shell_tokens(check) if t['operator'] == '2>&1'), None)
    if merge is None or not (pipe := re.fullmatch(r'[ \t]*\|[ \t]*(.+)', check[merge.end():])):
        return None
    if source != _unfiltered_check(check[:merge.start()], workspace):
        return None
    if status:
        if exit_code is not None and not _valid_verification_code(exit_code):
            return None
        # $? is the status of the replayed filter, not the cached check.
        status = '; ' + status.replace('${PIPESTATUS[0]}', str(exit_code if exit_code is not None else 0))
    if _readonly_filter_pipeline(pipe[1]):
        return pipe[1] + status
    return None


def _readonly_filter_pipeline(command):
    try:
        stages = shell._shell_commands(command)
        return bool(stages) and all(
            separator == ('|' if i < len(stages) - 1 else None) and _readonly_pipe_stage(name, args)
            for i, ((name, *args), separator) in enumerate(stages)
        )
    except (IndexError, ValueError):
        return False


def _readonly_pipe_remainder(statement):
    if redirect := re.fullmatch(r'(ls(?:[ \t]+.*?)?)[ \t]+2>[ \t]*/dev/null', statement):
        statement = redirect[1]
        if any(t['operator'] for t in shell._shell_tokens(statement)):
            return False
    if any(t['operator'] not in (None, '|') or t[0].startswith('#') for t in shell._shell_tokens(statement)):
        return False
    return (_readonly_observation(statement)
            or (not re.search(_STATUS_VALUE, statement) and _readonly_statement(statement)))


def _reusable_suffix_statement(statement):
    return _readonly_pipe_remainder(statement) or (
        not re.search(_STATUS_VALUE, statement) and not _mutating_git_command(statement)
        and not any(t['operator'] in ('>', '>>', '<') or t[0].startswith('#')
                    for t in shell._shell_tokens(statement))
        and is_non_mutating_verification(statement)
    )


def verification_pipe_filter(
    candidate, required, workspace, *, output_text=None, truncated=False, exit_code: int | None = None,
    succeeded=True,
):
    """Replay one complete, unfiltered check with optional surrounding statements."""
    if (truncated or not isinstance(output_text, str) or _OUTPUT_TRUNCATION.search(output_text)
            or not isinstance(candidate, str) or not isinstance(required, str)
            or any(char in candidate or char in required for char in '\0\r\n')):
        return None
    source = _unfiltered_check(candidate, workspace)
    split = _split_verification_statements(required, workspace)
    if source is None or split is None:
        return None
    cd, _, statements = split

    for i in dict.fromkeys((0, len(statements) - 1, len(statements) - 2)):
        if i < 0:
            continue
        before, check = statements[i]
        prefix, suffix = statements[:i], statements[i + 1:]
        status = ''
        if len(suffix) == 1 and suffix[0][0] == ';':
            display = suffix[0][1]
            if re.fullmatch(_STATUS_ECHO, display) or re.fullmatch(_STATUS_PRINTF, display):
                status, suffix = display, ()
        if prefix and suffix:
            continue
        filter_cmd = _pipe_filter(source, ' && '.join([*cd, check]), status, workspace, exit_code)
        if filter_cmd is None:
            continue
        if prefix:
            if all(_readonly_pipe_remainder(stmt) for _, stmt in prefix):
                prefix_cmd = _join_verification_statements(cd, prefix)
                return f'( {prefix_cmd} ) < /dev/null {before} ( {filter_cmd} )'
        elif suffix:
            sep = suffix[0][0]
            # Grouping must not move an unconditional statement behind an && gate.
            if sep == '&&' and (not succeeded or exit_code not in (None, 0)
                                or any(sep == ';' for sep, _ in suffix)):
                continue
            if all(_reusable_suffix_statement(stmt) for _, stmt in suffix):
                suffix_cmd = _join_verification_statements(cd, suffix)
                return f'( {filter_cmd} ) {sep} ( {suffix_cmd} ) < /dev/null'
        else:
            return filter_cmd
    return None


def verification_remainder(candidate, required, workspace, *, succeeded):
    """Split a shell chain around one check without changing output order."""
    split = _split_verification_statements(required, workspace)
    if split is None or len(split[2]) < 2:
        return None
    cd, _, parts = split
    source = _command(candidate)
    if (not source or len(source.checks) != 1 or source.observations or source.has_scratch_setup
            or not _directories_in_workspace(source.checks[0][1], workspace)
            or any(t['operator'] in ('>', '>>', '<') for t in shell._shell_tokens(candidate))):
        return None

    for index in (0, len(parts) - 1):
        if index == 0 and not succeeded:
            continue  # Pi cannot prepend a cached tool error to the replayed suffix.
        before, stmt = parts[index]
        if index == 0:
            rest = parts[1:]
            if rest[0][0] == '&&' and any(sep == ';' for sep, _ in rest):
                continue
        else:
            if before != '&&':
                continue  # Prefix replay drops the cached result if the prefix fails.
            rest = parts[:-1]
        check = ' && '.join([*cd, stmt])
        if (is_non_mutating_verification(check) and covers_verification(candidate, check, workspace)
                and covers_verification(check, candidate, workspace)
                and verification_output_covers(candidate, check) and verification_output_covers(check, candidate)
                and (all(_reusable_suffix_statement(stmt) for _, stmt in rest) if index == 0
                     else all(shell.is_readonly_action('bash', {'command': stmt}) for _, stmt in rest))):
            return _join_verification_statements(cd, rest), 'before' if index == 0 else 'after'
    return None


def _without_scratch_redirect(statement, cwd, workspace):
    previous = None
    for token in SHELL_TOKEN_RE.finditer(statement):
        if token[0] not in ('>', '>>'):
            previous = token
            continue
        if previous and previous.end() == token.start() and previous[0].isdigit():
            break  # An attached file descriptor is not default stdout.
        suffix = re.sub(r'[ \t]+2>&1$', '', statement[token.end():]).strip()
        try:
            [([target], separator)] = shell._shell_commands(suffix)
        except ValueError:
            break
        if (separator or isinstance(target, shell._Glob) or target.startswith('~')
                or any(ord(char) < 32 for char in target)
                or any(part in ('..', '.git', '.github', '.hg', '.svn') for part in target.split('/'))):
            break
        path = posixpath.join(_directory(cwd, workspace), target)
        if target and is_scratch_write(path, workspace or ''):
            return statement[:token.start()]
        break
    return statement


def _readonly_statement(statement):
    # The shell parser rejects expansions. For this status display only, the
    # previous exit code is an integer and cannot alter the command or write.
    if re.match(r'echo[ \t]', statement):
        def literal(token):
            raw = token[0]
            if raw == '"exit=$?"':
                return 'exit=0'
            # The info parser rejects quoted assignments, even in echo operands.
            if raw[0] in "'\"" and raw[-1] == raw[0] and re.fullmatch(r'[\w=.-]+', raw[1:-1]):
                return raw[1:-1]
            return raw

        statement = SHELL_TOKEN_RE.sub(literal, statement)
    return shell.extract_info_set([{'name': 'bash', 'arguments': {'command': statement}}]).pure_readonly


def covers_verification_statement(
    previous: str, command: str, workspace: str | None = None, *, require_non_mutating=False,
) -> bool:
    """Find a covered check for a reference note, never for whole-tool reuse."""
    statements = top_level_statements(command) or ()
    if len(statements) < 2 or any(before == '||' for before, _ in statements):
        return False
    candidate = _command(previous)
    if not candidate:
        return False

    def covered(check):
        return (not _cover_checks(candidate.checks, [check], workspace)[1]
                or any(_covers(got, check, workspace, reference_only=True) for got in candidate.checks))

    if (not require_non_mutating or is_non_mutating_verification(command)) and (required := _command(command)):
        return any(map(covered, required.checks))

    cwd = []
    matched = False
    for index, (_, statement) in enumerate(statements):
        if cd := re.fullmatch(r'cd[ \t]+([\w./-]+)', statement):
            if (index != len(cwd) or cd[1].startswith('-') or index + 1 == len(statements)
                    or statements[index + 1][0] != '&&'):
                return matched and not require_non_mutating
            cwd.append(cd[1])
            continue
        check = _signature(statement, cwd=cwd)
        if check is None and (stripped := _without_scratch_redirect(statement, cwd, workspace)) != statement:
            check = _signature(stripped, cwd=cwd)
        if check:
            matched |= covered((check, tuple(cwd)))
        elif not _readonly_statement(statement):
            # An unknown statement can change cwd or workspace state. Only
            # report coverage already found before it, and don't hand it off.
            return matched and not require_non_mutating
    return matched


def contains_verification(source: str) -> bool:
    from .guards import bash_commands
    from .shell_parse import iter_shell_tokens, split_shell_commands

    if is_verification_command(source):
        return True
    commands = split_shell_commands(source)
    if commands is None:
        return True
    for command in commands:
        redirect = next(
            (token.start() for token in iter_shell_tokens(command.source) if token['operator'] in ('>', '>>', '2>&1')),
            len(command.source),
        )
        for words in bash_commands(command.source[:redirect]):
            if _is_verification_runner(_unwrap_timeout(words)):
                return True
    return False


def verification_tail(command: str | None) -> str | None:
    """Return the verification statement (or command itself) for single or compound Bash commands."""
    if not isinstance(command, str) or not command.strip():
        return None
    if is_verification_command(command):
        return command
    stmts = top_level_statements(command)
    if not stmts or len(stmts) <= 1:
        return None
    for _, stmt in stmts:
        if verification_stage_index(stmt) is not None:
            return stmt
    return None


def _debug_stage_key(stage):
    """Ignore printer whitespace without changing shell word or FD boundaries."""
    tokens = []
    position = end = 0
    while position < len(stage):
        token = SHELL_TOKEN_RE.match(stage, position)
        if not token:
            return (stage.strip(),)
        position = token.end()
        word = token[0]
        if not word.strip(' \t'):
            continue
        if (word.startswith(('<', '>')) and tokens and token.start() == end
                and re.fullmatch(r'[0-9]+', tokens[-1])):
            tokens[-1] += word
        else:
            tokens.append(word)
        end = position
    return tuple(tokens)


def _replay_stage_key(stage):
    # The matcher stores literal argv, not the original shell quoting. Keep
    # the suffix (including FD boundaries) in the comparison.
    if (parsed := _replay_shell(stage, '/')) and not parsed.prefix:
        return _debug_stage_key(shlex.join(parsed.argv) + parsed.suffix)
    return None


def _is_missing_python_module(record, output_text) -> bool:
    stages = record.get('pipeline_commands', [record['command']])
    if not stages:
        return False
    exit_code = record.get('exit_code')
    codes = record.get('pipestatus')
    if codes is None:
        codes = [exit_code]
    if (not isinstance(codes, list) or len(codes) != len(stages)
            or not all(map(_valid_verification_code, codes))
            or codes[0] != 1 or any(codes[1:])
            or exit_code is not None and (not _valid_verification_code(exit_code) or exit_code not in (1, codes[-1]))):
        return False
    words = _stage_words(stages[0])
    if not words or not re.fullmatch(_PYTHON, posixpath.basename(words[0])):
        return False
    args = _strip_python_flags(words[1:])
    if len(args) < 2 or args[0] != '-m' or args[1] in ('pytest', 'py.test', 'unittest'):
        return False
    root = re.escape(args[1].split('.')[0])
    # Match the interpreter diagnostic, not a file/line diagnostic from the check itself.
    return bool(root and re.search(
        rf'''^(?:\S*{_PYTHON}: )?(?:Error while finding module specification for .* \(ModuleNotFoundError: )?'''
        rf'''No module named (?:'{root}'|"{root}"|{root})\)?[ \t]*\r?$''', output_text, re.M,
    ))


def _only_ignorable_misses(records, output_text):
    found = False
    for record in records:
        stages = record.get('pipeline_commands', [record['command']])
        if _is_missing_python_module(record, output_text):
            found |= len(stages) == 1 or record.get('exit_code') == 1
            continue
        pipeline = record.get('pipestatus')
        statuses = []
        if 'exit_code' in record:
            statuses.append(record['exit_code'])
        if pipeline is not None:
            if (not isinstance(pipeline, list) or not pipeline or len(pipeline) != len(stages)
                    or any(not _valid_verification_code(code) or code != 0 for code in pipeline[:-1])):
                return False
            statuses.append(pipeline[-1])
        if not statuses or not all(map(_valid_verification_code, statuses)):
            return False
        if not any(statuses):
            continue
        if any(code != 1 for code in statuses) or not stages or _stage_words(stages[-1])[:1] not in (['grep'], ['rg']):
            return False
        found = True
    return found


def _observed_verification_outcome(command, outcome):
    inner, subshell = _unwrap_group(command)
    statements = top_level_statements(inner)
    overall = verification_exit_code(outcome)
    if not _valid_verification_code(overall):
        return None
    details = outcome.get('details')
    details = details if isinstance(details, Mapping) else {}
    if outcome.get('subcommands_truncated') or details.get('subcommandsTruncated'):
        return None
    if isinstance(command, str) and inner != command.strip():
        batch = _command(command)
        if not batch or not batch.checks:
            return None
        if not batch.masks_exit and len(batch.checks) == 1:
            return overall
        if subshell:
            return None  # The observer has no runner-level status for a subshell.
    records = outcome.get('subcommands', details.get('subcommands'))
    if (not statements or not isinstance(records, list)) and _exit_preserving_log_display(inner or ''):
        return overall if is_verification_command(inner) else None
    if not statements:
        return None

    expected = []
    expected_commands = {}
    for _, statement in statements:
        stages = split_pipeline_stages(statement)
        targets = list(_verification_stage_indices(stages))
        if targets:
            keys = tuple(map(_debug_stage_key, stages))
            expected.append((keys, targets))
            expected_commands[keys] = stages
    if not expected:
        return None
    if len(statements) == len(expected) == len(expected[0][0]) == 1:
        return overall

    if not isinstance(records, list):
        return None
    # DEBUG only reports executed commands, so skipped statements have no record.
    # Match the observed command and all of its pipeline stages in execution order.
    next_check = 0
    verdict = 0
    passed_primary = False
    output_text = entry_output(outcome)
    output_text = strip_ansi(output_text) if isinstance(output_text, str) else ''
    for record in records:
        if not isinstance(record, Mapping) or not isinstance(source := record.get('command'), str):
            return None
        stages = record.get('pipeline_commands', [source])
        if not isinstance(stages, list) or not all(isinstance(stage, str) for stage in stages):
            return None
        restored = tuple(map(_unwrap_replay_stage, stages))
        keys = tuple(_debug_stage_key(replay or stage) for replay, stage in zip(restored, stages))
        if any(restored):
            matches = {original for original, sources in expected_commands.items() if len(original) == len(keys)
                       and all(key == (_replay_stage_key(sources[i]) if restored[i] else original[i])
                               for i, key in enumerate(keys))}
        else:
            matches = (keys,) if keys in expected_commands else ()
        if not matches:
            continue
        if next_check == len(expected) or expected[next_check][0] not in matches:
            return None
        codes = record.get('pipestatus')
        if not isinstance(codes, list) or len(codes) != len(stages) or not all(map(_valid_verification_code, codes)):
            return None
        code = max(codes[i] for i in expected[next_check][1])
        if code == 0:
            passed_primary = True
        if not (code == 1 and passed_primary and _is_missing_python_module(record, output_text)):
            verdict = max(verdict, code)
        next_check += 1
    if next_check != len(expected):
        return None
    if verdict == 0 and overall != 0 and (
        overall != 1 or not passed_primary or not _only_ignorable_misses(records, output_text)
    ):
        return None
    return verdict


def _single_verification_statement(command: str, workspace: str = '') -> str | None:
    if not isinstance(command, str) or not command.strip() or not is_non_mutating_verification(command):
        return None
    stmts = top_level_statements(command)
    if not stmts:
        return None
    ws = posixpath.normpath(workspace) if workspace else ''
    idx = 0
    while idx + 1 < len(stmts):
        sep, stmt = stmts[idx]
        next_sep, _ = stmts[idx + 1]
        if sep not in (None, '&&') or next_sep != '&&':
            return None
        try:
            words = shlex.split(stmt, comments=True)
        except ValueError:
            return None
        if len(words) != 2 or words[0] != 'cd' or words[1].startswith('-'):
            return None
        if ws and words[1].startswith('/'):
            target_dir = posixpath.normpath(words[1])
            if target_dir != ws and not target_dir.startswith(ws.rstrip('/') + '/'):
                return None
        idx += 1
    if stmts[idx][0] not in (None, '&&'):
        return None
    stmt = stmts[idx][1]
    if any(tok['operator'] in ('>', '>>', '&>', '&>>') for tok in iter_shell_tokens(stmt)):
        return None
    return stmt


def _is_broader_suite_blocking_narrow_test(in_cmd: str, auth_cmd: str) -> bool:
    in_norm = normalize_verification_command(in_cmd)
    auth_norm = normalize_verification_command(auth_cmd)
    if in_norm is None or auth_norm is None:
        return False
    in_name, in_args, in_targets_raw = in_norm
    auth_name, auth_args, auth_targets_raw = auth_norm
    if in_name != auth_name:
        return False
    in_targets = in_targets_raw[0] if isinstance(in_targets_raw, tuple) else in_targets_raw
    auth_targets = auth_targets_raw[0] if isinstance(auth_targets_raw, tuple) else auth_targets_raw

    def has_filter(args: Sequence[str]) -> bool:
        return any(a in ('-k', '-m') or a.startswith(('-k', '-m')) for a in args)

    in_filtered = has_filter(in_args)
    auth_filtered = has_filter(auth_args)

    if in_targets is not None and auth_targets is not None:
        def is_broad_dir(target: str) -> bool:
            return '::' not in target and not target.endswith('.py')

        if not in_targets and not in_filtered and (bool(auth_targets) or auth_filtered):
            return True
        if in_targets and all(is_broad_dir(t) for t in in_targets) and not in_filtered:
            auth_is_narrow_file = any(not is_broad_dir(t) for t in auth_targets)
            if (auth_is_narrow_file or auth_filtered) and (in_targets != auth_targets or auth_filtered):
                return True
        return False

    def positional_targets(name: str, args: Sequence[str]) -> tuple[str, ...]:
        start = 1 if name == 'python' and args and args[0].endswith('.py') else 0
        if name in ('cargo', 'go', 'make', 'npm', 'pnpm', 'yarn', 'mvn', 'gradle', 'gradlew') and args:
            start = 1
        return tuple(a for a in args[start:] if a and not a.startswith('-'))

    return not positional_targets(in_name, in_args) and not in_filtered and (
        bool(positional_targets(auth_name, auth_args)) or auth_filtered
    )


def in_flight_verification_compatible(in_cmd: str, auth_cmd: str, workspace: str = '') -> bool:
    """Return True iff an in-flight verification `in_cmd` can satisfy `auth_cmd` upon completion without stalling."""
    in_stmt = _single_verification_statement(in_cmd, workspace)
    auth_stmt = _single_verification_statement(auth_cmd, workspace)
    if in_stmt is None or auth_stmt is None or _is_broader_suite_blocking_narrow_test(in_cmd, auth_cmd):
        return False
    in_stages = split_pipeline_stages(in_stmt)
    auth_stages = split_pipeline_stages(auth_stmt)
    if not in_stages or not auth_stages:
        return False
    if len(in_stages) == 1:
        if len(auth_stages) == 1:
            return True
        return (
            split_trailing_slice_pipe(auth_cmd, workspace) is not None
            or verification_pipe_filter(in_cmd, auth_cmd, workspace, output_text='', truncated=False, succeeded=True) is not None
        )
    if len(auth_stages) == 1:
        return False
    if verification_output_covers(in_cmd, auth_cmd):
        return True
    in_slice = parse_trailing_slice(in_cmd, workspace)
    auth_slice = parse_trailing_slice(auth_cmd, workspace)
    if in_slice is not None and auth_slice is not None:
        in_base, in_merge, in_kind, in_limit, _ = in_slice
        auth_base, auth_merge, auth_kind, auth_limit, _ = auth_slice
        return in_base == auth_base and in_merge == auth_merge and in_kind == auth_kind and in_limit >= auth_limit
    return False
