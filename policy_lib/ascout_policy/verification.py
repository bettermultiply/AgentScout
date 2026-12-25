from collections.abc import Mapping
import ast
import posixpath
import re
import shlex
from collections import Counter
from dataclasses import dataclass, field
from fnmatch import fnmatchcase

from . import info_match as shell
from .guards import is_scratch_write
from .schema import ActionStatus, Admit, ForkTrigger
from .shell_parse import SHELL_TOKEN_RE
from .shell_split import match_or_fork_trigger, split_pipeline_stages, top_level_statements

_PYTHON = r'python(?:[23](?:\.\d+)?)?'
_FRAMEWORKS = {'pytest', 'unittest'}
_VARIABLE = r'\$(?:[A-Za-z_][A-Za-z_0-9]*|\{[A-Za-z_][A-Za-z_0-9]*\})'
_ENV_VALUE = rf'''(?:[\w./:+,@%=-]|{_VARIABLE}|'[^'\n]*'|"(?:[^"\\$`\n]|{_VARIABLE})*")*'''
_PYTHON_PREFIX = re.compile(rf'(?:[A-Za-z_][A-Za-z_0-9]*={_ENV_VALUE}[ \t]+)*'
                            r'python(?:3(?:\.\d+)?)?[ \t]+(?:-B[ \t]+)?')
_CODE = re.compile(r'''-c[ \t]+(?:'(?P<single>[^']*)'|"(?P<double>(?:\\[\s\S]|[^"\\$`])*)")[ \t\n]*''')
_HEREDOC_HEADER = re.compile(r'''-[ \t]*<<[ \t]*(?P<quote>['"]?)(?P<delimiter>[\w.-]+)(?P=quote)[ \t]*''')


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
    rf'''(?m)^(?P<head>[^\n]*\b{_PYTHON}[ \t]+(?:-B[ \t]+)?-)[ \t]*<<[ \t]*'''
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


def _command_parts(source):
    parts = []
    start = 0
    for token in shell._shell_tokens(source):
        if token['operator'] in (';', '\n'):
            parts.append((source[start:token.start()].strip(), token['operator']))
            start = token.end()
    parts.append((source[start:].strip(), None))
    return parts


def _log_display(suffix, cwd):
    try:
        if '&&' in suffix:
            suffix = suffix.replace('&&', ';')
        commands = _command_parts(suffix)
        first, separator = commands[0]
        if separator is None:
            return False
        words = shlex.split(first)
        if len(words) == 2 and words[0] == '2>&1':
            first = ''
            words = []
        elif words[-1:] == ['2>&1']:
            words.pop()
            first = shlex.join(words)
        if first:
            [([log], _)] = shell._shell_commands(first)
        else:
            [([log], _)] = shell._shell_commands(commands[0][0].split('2>&1', 1)[0])
        if not re.fullmatch(r'[\w./-]*\.log', log) or log.startswith('-'):
            return False
        log = shell._scope(log, cwd)
        if log.startswith(('/', '../')) and not log.startswith('/tmp/'):
            return False

        remaining = commands[1:]
        if len(remaining) == 1:
            display, separator = remaining[0]
            if separator or not display:
                return False
        elif len(remaining) == 3:
            assignment, display, exiting = remaining
            if assignment[1] is None or display[1] is None or exiting[1] is not None:
                return False
            match = re.fullmatch(r'([A-Za-z_]\w*)=\$\?', assignment[0])
            if not match or not re.fullmatch(r'exit[ \t]+(?:"\$%s"|\$%s)' % (match[1], match[1]), exiting[0]):
                return False
        else:
            return False
        return _displays_log(display[0] if len(remaining) == 3 else display, log, cwd)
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


def _exit_preserving_log_display(command):
    parts = _command_parts(command.strip())
    if len(parts) != 4 or any(separator not in (';', '\n') for _, separator in parts[:3]):
        return False
    first, assignment, _, exiting = [part[0] for part in parts]
    match = re.fullmatch(r'[A-Za-z_]\w*=\$\?', assignment)
    if not match or parts[3][1] is not None:
        return False
    variable = assignment.split('=', 1)[0]
    if not re.fullmatch(rf'exit[ \t]+(?:"\${variable}"|\${variable})', exiting):
        return False
    return '>' in first and _log_display(command[command.index('>') + 1:], '.')


_SED_PRINT_ADDRESS = r'(?:[0-9]+|\$|/(?:\\[^\n]|[^/\\\[\n])*/)'
_SED_PRINT = re.compile(rf'[ \t]*(?:{_SED_PRINT_ADDRESS}(?:[ \t]*,[ \t]*{_SED_PRINT_ADDRESS})?[ \t]*)?p[ \t]*')


def _is_sed_stream_filter(args):
    quiet = ('-n', '--quiet', '--silent')
    options, operands = shell._options(args, quiet, ('-e', '--expression'), intermixed=True)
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
                    if name in ('head', 'tail'):
                        shell._line_ranges(name, args, '.', stream=True)
                    elif name in ('grep', 'egrep', 'fgrep', 'rg'):
                        options, operands = shell._search_options(name, args)
                        pattern_count = int(not any(flag in ('-e', '--regexp') for flag, _ in options))
                        if (len(operands) < pattern_count or operands[pattern_count:] not in ([], ['-'])
                                or any(flag in ('-r', '-R', '--recursive', '--dereference-recursive') for flag, _ in options)):
                            return []
                    elif name != 'sed' or not _is_sed_stream_filter(args):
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
    unchecked = re.sub(r'\$\{PWD\}|\$PWD(?!\w)', lambda match: ' ' * len(match[0]), command)
    # A dollar in a single-quoted stream pattern is not an expansion.
    unchecked = unchecked[:filter_start] + shell._UNQUOTED.sub(
        lambda match: match[0].replace('$', ' ') if match[0].startswith("'") else match[0],
        unchecked[filter_start:],
    )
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
    if (len(words) >= 4 and re.fullmatch(r'python(?:[23](?:\.\d+)?)?', words[0].rsplit('/', 1)[-1])
            and words[1] == '-B' and words[2] == '-m'):
        # -B only disables writing Python bytecode caches.
        del words[1]
    return words


_NON_RUN_FLAGS = {'--help', '-h', '--version', '--collect-only', '--collectonly', '--co', '--dry-run'}
_LEGACY_WRITE_FLAGS = {'--fix', '--write', '-U', '--update-snapshots', '--updateSnapshot', '--snapshot-update'}
_RUNNERS = {
    'pytest', 'py.test', 'runtests', 'runtests.py', 'unittest', 'tox',
    'vitest', 'jest', 'mocha', 'ctest', 'rspec', 'mypy', 'pyright', 'eslint', 'tsc',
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
        if args[:1] == ['-B']:
            args = args[1:]
        if args[:1] == ['-m']:
            args = args[1:]
            if len(args) > 1 and args[0] in ('py_compile', 'compileall'):
                return True
            return bool(args and args[0] in _RUNNERS)
        return bool(args and (args[0].rsplit('/', 1)[-1] in _RUNNERS or args[0].split('/')[-2:] == ['bin', 'test']))
    if name == 'cargo' and args[:1] == ['fmt']:
        return '--check' in args[:args.index('--') if '--' in args else len(args)]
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
    if re.fullmatch(_PYTHON, name) or re.fullmatch(_PYTHON, posixpath.basename(name)) and name.startswith('/'):
        if args[:2] == ['-m', 'pytest'] and name in ('python', 'python3'):
            name, args = 'pytest', args[2:]
        elif args and posixpath.basename(args[0]) == 'runtests.py':
            name = 'python'
    if name == 'py.test':
        name = 'pytest'
    pytest = name == 'pytest' or name.startswith('/') and posixpath.basename(name) in ('pytest', 'py.test')
    django = name == 'python' and args and posixpath.basename(args[0]) == 'runtests.py' or name in ('runtests.py', 'runtests')
    if not pytest and not django:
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
        elif flag in {'--verbosity', '-v', '--parallel'}:
            if not equal and flag == '--parallel':
                if values and (values[-1].isdigit() or values[-1] == 'auto'):
                    values.pop()
            elif not equal and (not values or not values.pop()):
                return None
            continue
        if arg.startswith('-'):
            # An unrecognized option may take a value. Keep the argument order.
            return name, tuple(args), None, frozenset(environment)
        targets.append(_pytest_target(arg) if pytest else arg)
    if django:
        return name, tuple(targets), None, frozenset(environment)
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
    if argv and re.fullmatch(_PYTHON, argv[0]) and argv[1:3] == ['-B', '-c']:
        del argv[1]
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
    directories = []
    if signature := _signature(command, directories):
        parts = list(_parts(command.strip()))
        preamble = any(separator == '&' for _, separator in parts[:len(directories)])
        return Batch(checks=[(signature, tuple(directories))],
                     masks_exit=_masked_command(command),
                     short_circuits=preamble, checks_first_in_chain=not preamble,
                     masks_short_circuit=preamble and any(sep == ';' for _, sep in parts[:-1]))

    wrappers = {}

    def substitute(match):
        head = match['head']
        python, _ = list(_parts(head))[-1]
        if not re.fullmatch(rf'{_PYTHON}[ \t]+(?:-B[ \t]+)?-', python):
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
        first = index == 0
        check = wrappers.get(part) or _signature(part, cwd=cwd)
        masked = part in wrappers or _masked_command(part)
        if (check is None and separator in (';', '&', '\n') and parts[index + 1][0]
                and any(token['operator'] == '>' for token in shell._shell_tokens(part))):
            display, _ = parts[index + 1]
            joined = f"{part} {'&&' if separator == '&' else ';'} {display}"
            consumed = 1
            if separator in (';', '\n') and index + 3 < len(parts):
                candidate = parts[index:index + 4]
                if all(item[1] in (';', '\n') for item in candidate[:3]):
                    preserving = '\n'.join(item[0] for item in candidate)
                    if _exit_preserving_log_display(preserving):
                        joined = preserving
                        consumed = 3
            if check := _signature(joined, cwd=cwd):
                masked = separator != '&' and consumed == 1
                batch.masks_short_circuit |= batch.short_circuits and masked
                for _ in range(consumed):
                    index, _ = next(remaining)
                separator = parts[index][1]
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
        else:
            observed = ' && '.join([*(f'cd {shlex.quote(path)}' for path in cwd), part])
            args = {'command': observed}
            if not shell.is_readonly_action('bash', args):
                return None
            batch.observations.append({'name': 'bash', 'arguments': args})
    return batch if batch.checks or batch.observations or not cwd else None


def _masked_command(command):
    return (not _exit_preserving_log_display(command)
            and (bool(re.search(rf'\b{_PYTHON}\s+(?:-B\s+)?-c\s', command))
                 or any(token['operator'] in (';', '|') for token in shell._shell_tokens(command))))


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
    if not (batch and batch.checks and batch.masks_exit):
        return overall

    # Shell status cannot reveal the outcome of a check inside inline Python.
    if _HEREDOC.search(command) or re.search(rf'\b{_PYTHON}\s+(?:-B\s+)?-c\s', command):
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
    verdict = 0
    for record in records:
        if not isinstance(record, Mapping) or not isinstance(source := record.get('command'), str):
            return None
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



def is_non_mutating_verification(command):
    """Recognize checks without explicit setup writes or output files."""
    batch = _command(command)
    return bool(batch and batch.checks and not batch.has_scratch_setup
                and not any(token['operator'] == '>' for token in shell._shell_tokens(command)))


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
    if not batch or len(batch.checks) != 1 or batch.observations:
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


def admit_verification(command) -> bool | dict:
    """Admit a whole verification batch or defer to a later verification statement."""
    batch = _command(command)
    if batch and batch.checks and not batch.has_scratch_setup:
        # Whole-command recognition can include inline checks invisible to the
        # Bash observer. Only bypass the trigger when it can see every check.
        statements = top_level_statements(command) or ()
        if sum(verification_stage_index(stmt) is not None for _, stmt in statements) == len(batch.checks):
            return True
    trigger = match_or_fork_trigger(command, lambda stmt: verification_stage_index(stmt) is not None)
    return Admit.deferred(trigger) if isinstance(trigger, ForkTrigger) else trigger


def tool_succeeded(entry) -> bool:
    res = entry.result if isinstance(entry.result, Mapping) else {}
    return entry.status is ActionStatus.SUCCEEDED and entry.is_error is not True and res.get('is_error') is not True


def is_verification_call(tool_name, arguments) -> bool:
    return tool_name == 'bash' and isinstance(arguments, Mapping) and is_verification_command(arguments.get('command'))


def is_verification_entry(entry) -> bool:
    return is_verification_call(entry.tool_name, entry.arguments)


def verification_entry_outcome(entry) -> int | None:
    if entry.status not in (ActionStatus.SUCCEEDED, ActionStatus.FAILED) or not is_verification_entry(entry):
        return None
    result = entry.result if isinstance(entry.result, Mapping) and entry.result else {'exit_code': entry.exit_code}
    return verification_outcome(entry.arguments.get('command'), result)


def is_workspace_mutation(entry, workspace: str | None = None) -> bool:
    """Conservatively classify completed tools when no write record is used."""
    tool, args = entry.tool_name, entry.arguments
    if tool == 'bash' and entry.status in (ActionStatus.SUCCEEDED, ActionStatus.FAILED):
        return not shell.is_readonly_action(tool, args) and not is_verification_command(args.get('command'))
    path = args.get('path')
    return tool in ('edit', 'write') and tool_succeeded(entry) and isinstance(path, str) and not is_scratch_write(
        path, workspace or '')


def workspace_verification(command: str | None, workspace: str | None = None) -> bool:
    checks = verification_directories(command)
    root = posixpath.normpath(workspace) if workspace else None
    for directories in checks:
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
    return bool(checks)


def verification_output_covers(candidate: str, required: str) -> bool:
    """Do not replace output with a differently filtered candidate stream."""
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


def _readonly_pipe_stage(name, args):
    if any(type(arg) is not str or arg.startswith(('$PWD/', '${PWD}/', '~')) for arg in args):
        return False
    if name in ('head', 'tail'):
        shell._line_ranges(name, args, '.', stream=True)
        return True
    if name in ('grep', 'rg'):
        if name == 'rg':
            # A ripgrep config can specify an external preprocessor.
            if args[:1] != ['--no-config']:
                return False
            args = args[1:]
        options, operands = shell._search_options(name, args)
        if any(flag in ('-r', '-R', '--recursive', '--dereference-recursive') for flag, _ in options):
            return False
        patterns = int(not any(flag in ('-e', '--regexp') for flag, _ in options))
        return len(operands) >= patterns and operands[patterns:] in ([], ['-'])
    if name == 'sed':
        return _is_sed_stream_filter(args) or (len(args) == 1 and _SED_SUBSTITUTION.fullmatch(args[0]))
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
    if re.fullmatch(_PYTHON, posixpath.basename(name)) and args[:2] == ['-m', 'pytest']:
        prefix, args = words[:3], args[2:]
    elif posixpath.basename(name) in ('pytest', 'py.test'):
        prefix = words[:1]
    else:
        return words

    # Keep option spelling, values and order. Stop on unknown options because
    # their operands may look like paths or even like the cache-provider flag.
    value_flags = VERIFICATION_SPEC.pytest_value_flags | VERIFICATION_SPEC.pytest_semantic_flags
    argv = list(prefix)
    positional = False
    i = 0
    while i < len(args):
        arg = args[i]
        i += 1
        flag, equal, value = arg.partition('=')
        if positional or not arg.startswith('-'):
            path, node_sep, node = arg.partition('::')
            argv.append((path.rstrip('/') or path) + node_sep + node)
        elif arg == '--':
            positional = True
            argv.append(arg)
        elif flag in value_flags:
            if not equal and i == len(args):
                return words
            value = value if equal else args[i]
            if flag == '-p' and value == 'cacheprovider':
                return words
            if arg != '-p' or value != 'no:cacheprovider':
                argv.extend([arg] if equal else [arg, value])
            i += not equal
        elif arg == '-pno:cacheprovider':
            continue
        elif (re.fullmatch(r'-[qvxs]+', arg) or flag in VERIFICATION_SPEC.pytest_ignored_flags
              or arg == '--exitfirst' or arg.startswith(('-k', '-m', '-W'))):
            argv.append(arg)
        else:
            return words
    return argv


def _unfiltered_check(command, workspace):
    statements = top_level_statements(command) or ()
    if not statements or any(before != '&&' for before, _ in statements[1:]):
        return None
    *preambles, check = [source for _, source in statements]
    if not re.fullmatch(r'[ \t]*&&[ \t]*'.join(map(re.escape, [*preambles, check])), command.strip(' \t')):
        return None
    directories = []
    for preamble in preambles:
        if not (cd := re.fullmatch(r'cd[ \t]+([\w./][\w./-]*)', preamble)):
            return None
        directories.append(cd[1])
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
    if (separator is None and all(type(word) is str and not word.startswith(('~', '$')) for word in words)
            and not any(word.partition('=')[0] in outputs for word in words)):
        return _directory(directories, workspace), _pytest_output_argv(words)


def verification_pipe_filter(candidate, required, workspace, *, output_text=None, truncated=False):
    """Return an stdin-only filter for one complete, unfiltered check result."""
    if (truncated or not isinstance(output_text, str) or _OUTPUT_TRUNCATION.search(output_text)
            or not isinstance(candidate, str) or not isinstance(required, str)
            or any(char in candidate or char in required for char in '\0\r\n')):
        return None
    merge = next((t for t in shell._shell_tokens(required) if t['operator'] == '2>&1'), None)
    if merge is None or not (pipe := re.fullmatch(r'[ \t]*\|[ \t]*(.+)', required[merge.end():])):
        return None
    source = _unfiltered_check(candidate, workspace)
    if source is None or source != _unfiltered_check(required[:merge.start()], workspace):
        return None
    filter_cmd = pipe[1].strip(' \t')
    try:
        stages = shell._shell_commands(filter_cmd)
        if all(separator == ('|' if i < len(stages) - 1 else None) and _readonly_pipe_stage(name, args)
               for i, ((name, *args), separator) in enumerate(stages)):
            return filter_cmd
    except (IndexError, ValueError):
        pass
    return None


def verification_remainder(candidate, required, workspace, *, succeeded):
    """Split an && chain around one check without changing output order."""
    statements = top_level_statements(required) or ()
    if len(statements) < 2 or any(before != '&&' for before, _ in statements[1:]):
        return None
    parts = [statement for _, statement in statements]
    if not re.fullmatch(r'[ \t]*&&[ \t]*'.join(map(re.escape, parts)), required.strip(' \t')):
        return None  # Do not drop shell syntax omitted by the statement parser.
    cd = []
    while parts and re.fullmatch(r'cd[ \t]+[\w./][\w./-]*', parts[0]):
        cd.append(parts.pop(0))
    source = _command(candidate)
    if (len(parts) < 2 or not source or len(source.checks) != 1 or source.observations
            or source.has_scratch_setup or any(t['operator'] in ('>', '<') for t in shell._shell_tokens(candidate))):
        return None

    for index in (0, len(parts) - 1):
        if index == 0 and not succeeded:
            continue  # A failed cached check must not execute an && suffix.
        check = ' && '.join([*cd, parts[index]])
        if (is_non_mutating_verification(check) and covers_verification(candidate, check, workspace)
                and covers_verification(check, candidate, workspace)
                and verification_output_covers(candidate, check) and verification_output_covers(check, candidate)):
            rest = parts[1:] if index == 0 else parts[:-1]
            if all(shell.is_readonly_action('bash', {'command': statement}) for statement in rest):
                return ' && '.join([*cd, *rest]), 'before' if index == 0 else 'after'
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
            stage = _unwrap_timeout(words)
            if stage and stage[1:3] == ['-B', '-m']:
                stage = [stage[0], *stage[2:]]
            if _is_verification_runner(stage):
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


def _observed_verification_outcome(command, outcome):
    statements = top_level_statements(command)
    overall = verification_exit_code(outcome)
    if not _valid_verification_code(overall):
        return None
    details = outcome.get('details')
    details = details if isinstance(details, Mapping) else {}
    if outcome.get('subcommands_truncated') or details.get('subcommandsTruncated'):
        return None
    if not statements:
        if _exit_preserving_log_display(command or ''):
            return verification_outcome(command, outcome)
        return None

    expected = []
    for _, statement in statements:
        stages = split_pipeline_stages(statement)
        targets = list(_verification_stage_indices(stages))
        if targets:
            expected.append((tuple(map(_debug_stage_key, stages)), targets))
    if not expected:
        return None
    if len(statements) == len(expected) == len(expected[0][0]) == 1:
        return overall

    records = outcome.get('subcommands', details.get('subcommands'))
    if not isinstance(records, list):
        return None
    # DEBUG only reports executed commands, so skipped statements have no record.
    # Match the observed command and all of its pipeline stages in execution order.
    next_check = 0
    verdict = 0
    expected_commands = {stages for stages, _ in expected}
    for record in records:
        if not isinstance(record, Mapping) or not isinstance(source := record.get('command'), str):
            return None
        stages = record.get('pipeline_commands', [source])
        if not isinstance(stages, list) or not all(isinstance(stage, str) for stage in stages):
            return None
        stages = tuple(map(_debug_stage_key, stages))
        if stages not in expected_commands:
            continue
        if next_check == len(expected) or stages != expected[next_check][0]:
            return None
        codes = record.get('pipestatus')
        if not isinstance(codes, list) or len(codes) != len(stages) or not all(map(_valid_verification_code, codes)):
            return None
        verdict = max(verdict, *(codes[i] for i in expected[next_check][1]))
        next_check += 1
    if next_check != len(expected) or (verdict == 0 and overall != 0):
        return None
    return verdict
