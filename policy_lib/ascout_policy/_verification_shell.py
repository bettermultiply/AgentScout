"""Shell parsing and normalization shared by the verification adapters."""

from dataclasses import dataclass, replace
from functools import lru_cache
from pathlib import PurePosixPath
import posixpath
import re
import shlex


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
        if path == '/dev/null' and command[match.start() - 1:match.start()] == '2':
            continue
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
