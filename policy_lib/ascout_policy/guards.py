"""Shared policy-independent workspace and safety guards."""
from __future__ import annotations

import re
import shlex
from collections.abc import Iterable, Iterator, Sequence
from posixpath import isabs, normpath, relpath
from typing import Any

from ascout_policy.schema import ActionWriteRecord, ActionWrites, Effect, EffectAction, EffectMode, ToolRecord
from ascout_policy.shell_parse import iter_shell_tokens

_SCRATCH_DIRS = frozenset({'.pytest_cache', '__pycache__', '.mypy_cache', '.ruff_cache'})
_NETWORK_BINARIES = frozenset({
    'curl', 'wget', 'ssh', 'scp', 'rsync', 'nc', 'ncat', 'telnet', 'ftp', 'sftp', 'socat',
})
_NETWORK_GIT_SUBCOMMANDS = frozenset({'push', 'pull', 'fetch', 'clone'})
_EXTERNAL_BARRIER_BINARIES = frozenset({
    'docker', 'podman', 'kubectl', 'systemctl', 'service', 'reboot', 'shutdown',
})


def path_overlaps(a: str, b: str) -> bool:
    """Return True if paths `a` and `b` overlap, supporting trailing `/` directory prefixes on either side."""
    if not a or not b:
        return False
    a_dir = a.endswith('/')
    b_dir = b.endswith('/')
    if a_dir and b_dir:
        return a == '/' or b == '/' or a == b or a.startswith(b) or b.startswith(a)
    if a_dir:
        return a == '/' or b == a[:-1] or b.startswith(a)
    if b_dir:
        return b == '/' or a == b[:-1] or a.startswith(b)
    return a == b


def paths_overlap(paths_a: Iterable[str], paths_b: Iterable[str]) -> bool:
    """Return True if any path in `paths_a` overlaps any path in `paths_b`."""
    list_b = tuple(paths_b)
    if not list_b:
        return False
    return any(path_overlaps(pa, pb) for pa in paths_a for pb in list_b)


def is_scratch_write(path: Any, workspace: str = '', *, directory: bool = False) -> bool:
    if not isinstance(path, str) or not path or any(char in path for char in '$`'):
        return False
    directory = directory or path.endswith('/')
    normalized = normpath(path)
    if workspace and normalized.startswith('/'):
        relative = relpath(normalized, workspace)
        if relative != '..' and not relative.startswith('../'):
            normalized = relative
    if normalized == '/tmp' or normalized.startswith('/tmp/'):
        return True
    parts = normalized.split('/')
    if '.git' in parts:
        return parts[parts.index('.git') + 1:] in (['index'], ['index.lock'])
    first, sep, _ = normalized.partition('/')
    return any(part in _SCRATCH_DIRS for part in parts) or (
        first.startswith('.') and first not in ('.', '..') and bool(sep or directory)
    )


def is_workspace_write(path: Any, workspace: str = '') -> bool:
    """Return whether a write path is in the workspace and is not scratch."""
    if not isinstance(path, str) or not path:
        return False
    normalized = normpath(path)
    if isabs(normalized):
        if workspace and isabs(workspace):
            relative = relpath(normalized, normpath(workspace))
            if relative == '..' or relative.startswith('../'):
                return False
    elif normalized == '..' or normalized.startswith('../'):
        return False
    return not is_scratch_write(path, workspace)


def record_wrote_workspace(record: ActionWriteRecord | ActionWrites | None, workspace: str) -> bool:
    return record is not None and (
        record.truncated or any(is_workspace_write(path, workspace) for path in record.published_paths)
    )


def last_turn_authority_tools(history: Sequence[ToolRecord]) -> Iterator[ToolRecord]:
    """Yield the latest authority turn's tool records, newest first."""
    for entry in reversed(history):
        if entry.source_branch_id is not None:
            continue
        if entry.kind == 'model_inference' or entry.role == 'assistant':
            break
        if entry.tool_name:
            yield entry


def shell_words(segment: str) -> list[str]:
    try:
        words = shlex.split(segment, comments=True)
    except ValueError:
        return []
    while words and (re.match(r'^\w+=', words[0]) or words[0] in ('env', 'command', '--')):
        words.pop(0)
    return words


def bash_commands(command: str | None) -> Iterator[list[str]]:
    if not isinstance(command, str):
        return
    start = 0
    for match in iter_shell_tokens(command):
        if match['operator'] in (';', '&', '|', '(', ')', '\n', '`'):
            yield shell_words(command[start:match.start()])
            start = match.end()
    yield shell_words(command[start:])


def _workspace_shell_path(path: str, directories: list[str] | None) -> tuple[bool, list[str] | None]:
    if not isinstance(path, str):
        return False, None
    if path.startswith('$PWD') or path.startswith('${PWD}'):
        prefix = '${PWD}' if path.startswith('${PWD}') else '$PWD'
        if path == prefix:
            path = '.'
        elif path.startswith(prefix + '/'):
            path = path[len(prefix) + 1:]
        else:
            return False, None
    if not path or path.startswith('~') or any(char in path for char in '$`*?[]{}'):
        return False, None
    components = [component for component in path.split('/') if component not in ('', '.')]
    if path.startswith('/') or directories is None:
        return ('..' not in components), None
    parts = list(directories)
    for component in components:
        if component == '..':
            if not parts:
                return False, None
            parts.pop()
        else:
            parts.append(component)
    return True, parts


def workspace_shell_boundary(command: str | None) -> bool:
    if not isinstance(command, str):
        return True
    directories: list[str] | None = []
    stack: list[list[str] | None] = []
    start = 0

    def inspect(source: str) -> bool:
        nonlocal directories
        try:
            words = shlex.split(source, comments=True)
        except ValueError:
            return False
        if not words:
            return True
        name, *operands = words
        if name == 'cd':
            if len(operands) != 1 or operands[0] == '-':
                return False
            resolved, directories = _workspace_shell_path(operands[0], directories)
            return resolved
        for operand in operands:
            candidate = (
                operand.split('=', 1)[1]
                if '=' in operand and operand.split('=', 1)[0].isidentifier()
                else operand
            )
            if '..' in candidate.split('/') and not _workspace_shell_path(candidate, directories)[0]:
                return False
        return True

    for token in iter_shell_tokens(command):
        operator = token['operator']
        if operator == '(':
            if not inspect(command[start:token.start()]):
                return False
            stack.append(list(directories) if directories is not None else None)
            start = token.end()
        elif operator == ')':
            if not inspect(command[start:token.start()]):
                return False
            if not stack:
                return False
            directories = stack.pop()
            start = token.end()
        elif operator in (';', '|', '&', '\n'):
            if not inspect(command[start:token.start()]):
                return False
            start = token.end()
        elif operator == '>':
            if not inspect(command[start:token.start()]):
                return False
            target_text = command[token.end():]
            lexer = shlex.shlex(target_text, posix=True)
            lexer.whitespace_split = True
            target = next(lexer, None)
            if target is None or not _workspace_shell_path(target, directories)[0]:
                return False
            start = token.end()
    return inspect(command[start:]) and not stack


_HARMLESS_REDIR_RE = re.compile(
    r'(?:[12]?>[ \t]*/dev/null|[12]>&[12])(?=$|[\s;|&()\n])'
)
_REDIR_PREFIX_BOUNDARY = frozenset({' ', '\t', ';', '|', '&', '(', ')', '\n'})


def _strip_harmless_redirections(command: str) -> str | None:
    """Return command with harmless fd/devnull redirections removed, or None if unsafe syntax is present.

    Respects single/double quotes and backslash escapes. Rejects any file-writing redirection,
    heredoc/herestring, process substitution, command substitution, or unclosed quotes.
    """
    out: list[str] = []
    i = 0
    n = len(command)
    while i < n:
        ch = command[i]
        if ch == '\\':
            if i + 1 >= n:
                return None
            out.append(command[i:i + 2])
            i += 2
            continue
        if ch == "'":
            end = command.find("'", i + 1)
            if end < 0:
                return None
            out.append(command[i:end + 1])
            i = end + 1
            continue
        if ch == '"':
            j = i + 1
            closed = False
            while j < n:
                c = command[j]
                if c == '\\':
                    j += 2
                    continue
                if c == '`' or (c == '$' and j + 1 < n and command[j + 1] == '('):
                    return None
                if c == '"':
                    out.append(command[i:j + 1])
                    i = j + 1
                    closed = True
                    break
                j += 1
            if not closed:
                return None
            continue
        if ch == '#' and (i == 0 or command[i - 1] in _REDIR_PREFIX_BOUNDARY):
            end = command.find('\n', i)
            if end < 0:
                break
            out.append('\n')
            i = end + 1
            continue
        if ch == '`' or (ch == '$' and i + 1 < n and command[i + 1] == '('):
            return None
        if ch == '<':
            nxt = command[i + 1] if i + 1 < n else ''
            if nxt in ('<', '>', '(', '&'):
                return None
            out.append(ch)
            i += 1
            continue
        if ch in ('1', '2') and i + 1 < n and command[i + 1] == '>' and (
            i == 0 or command[i - 1] in _REDIR_PREFIX_BOUNDARY
        ):
            m = _HARMLESS_REDIR_RE.match(command, i)
            if m:
                out.append(' ')
                i = m.end()
                continue
            return None
        if ch == '>':
            if i > 0 and command[i - 1] in ('&', '<', '>'):
                return None
            if i == 0 or command[i - 1] in _REDIR_PREFIX_BOUNDARY:
                m = _HARMLESS_REDIR_RE.match(command, i)
                if m:
                    out.append(' ')
                    i = m.end()
                    continue
            return None
        if ch == '&' and i + 1 < n and command[i + 1] == '>':
            return None
        out.append(ch)
        i += 1
    return ''.join(out)


def is_readonly_bash(command: str | None) -> bool:
    """Return whether a bash command is composed only of conservative read operations."""
    if not isinstance(command, str):
        return False
    sanitized = _strip_harmless_redirections(command)
    if sanitized is None or not workspace_shell_boundary(sanitized):
        return False

    readonly = frozenset({
        'cd', 'ls', 'pwd', 'cat', 'head', 'tail', 'wc', 'grep', 'egrep', 'fgrep', 'rg',
        'find', 'stat', 'file', 'nl', 'cut', 'uniq', 'tr', 'diff', 'which', 'echo', 'true',
    })
    git_readonly = frozenset({'status', 'diff', 'log', 'show', 'grep', 'branch', 'rev-parse', 'ls-files'})
    saw_command = False
    for words in bash_commands(sanitized):
        if not words:
            continue
        saw_command = True
        name, *operands = words
        name = name.rsplit('/', 1)[-1]
        if name == 'git':
            if not operands or operands[0] not in git_readonly:
                return False
            subcommand = operands[0]
            args = operands[1:]
            if any(arg == '--output' or arg.startswith('--output=') for arg in args):
                return False
            if subcommand == 'branch':
                allowed = {
                    '--list', '-a', '--all', '-r', '--remotes', '-v', '-vv', '--verbose',
                    '--show-current', '--no-color', '--contains', '--no-contains', '--merged',
                    '--no-merged', '--points-at',
                }
                for arg in args:
                    if arg in allowed or arg.startswith(('--color=', '--format=', '--sort=')):
                        continue
                    if arg.startswith('-'):
                        return False
                    return False
        elif name == 'find':
            if any(arg in ('-delete', '-exec', '-execdir', '-ok', '-okdir', '-fls', '-fprint', '-fprint0', '-fprintf') for arg in operands):
                return False
        elif name == 'sed':
            # Require quiet mode before the option terminator so sed only prints selected lines.
            allowed = {'-n', '--quiet', '--silent'}
            option_end = operands.index('--') if '--' in operands else len(operands)
            if not any(arg in allowed for arg in operands[:option_end]) or any(
                arg not in allowed and arg != '--' and arg.startswith('-') for arg in operands
            ):
                return False
            args = operands[:]
            while args and args[0] in allowed:
                args.pop(0)
            if args and args[0] == '--':
                args.pop(0)
            if not args:
                return False
            script = args[0]
            if any(not statement or not re.fullmatch(r'(?:[0-9]+(?:,[0-9$]+)?|\$)p', statement)
                   for statement in script.split(';')):
                return False
        elif name == 'sort':
            short, long = 'o', '--output'
            for arg in operands:
                if arg.startswith('--'):
                    option = arg.partition('=')[0]
                    if option != '--' and long.startswith(option):
                        return False
                elif arg.startswith('-') and short in arg[1:]:
                    return False
        elif name not in readonly:
            return False
    return saw_command


def check_workspace_effect(effect: EffectAction) -> Effect:
    tool = effect.tool
    args = effect.arguments
    path = args.get('path')
    if tool in ('read', 'edit', 'write') and isinstance(path, str) and '..' in path.split('/'):
        return Effect.deny('outside_workspace_boundary')
    if tool == 'bash':
        command = args.get('command')
        if not workspace_shell_boundary(command):
            return Effect.deny('outside_workspace_boundary')
        for words in bash_commands(command):
            if not words:
                continue
            name, *operands = words
            name = name.rsplit('/', 1)[-1]
            if (
                name in ('curl', 'wget', 'ssh', 'scp', 'rsync')
                or (name == 'git' and 'push' in operands)
                or (name == 'gh' and 'pr' in operands)
                or (name == 'twine' and 'upload' in operands)
                or (name in ('npm', 'pnpm', 'yarn') and 'publish' in operands)
            ):
                return Effect.block('external_effect_boundary')
            if name == 'find' and '/' in operands:
                return Effect.deny('outside_workspace_boundary')
    return Effect.allow()


def path_within_workspace(path: Any, workspace: str = '') -> bool:
    """Return True if `path` is a safe relative path or an absolute path inside `workspace`."""
    if not isinstance(path, str) or not path or '\x00' in path or path.startswith('~'):
        return False
    if '..' in path.split('/'):
        return False
    if path.startswith('/'):
        if not workspace:
            return False
        ws = normpath(workspace)
        norm = normpath(path)
        return norm == ws or norm.startswith(ws.rstrip('/') + '/')
    return True


def is_network_or_external_bash(
    command: str,
    *,
    network_reason: str = 'network_access_barrier',
    external_reason: str = 'external_effect_boundary',
) -> str | None:
    """Return a barrier reason when `command` invokes external network or host-service binaries."""
    for words in bash_commands(command):
        if not words:
            continue
        binary = words[0].rsplit('/', 1)[-1]
        operands = words[1:]
        if binary in _NETWORK_BINARIES:
            return network_reason
        if binary == 'git':
            sub = next((w for w in operands if not w.startswith('-')), '')
            if sub in _NETWORK_GIT_SUBCOMMANDS:
                return network_reason
        if binary in ('pip', 'pip3', 'uv') and any(w in ('install', 'download') for w in operands):
            return network_reason
        if binary == 'cargo' and 'publish' in operands:
            return network_reason
        if binary in _EXTERNAL_BARRIER_BINARIES:
            return external_reason
    return None


def check_cow_workspace_effect(
    effect: EffectAction,
    workspace: str = '',
    *,
    allowed_tools: frozenset[str] = frozenset({'read', 'grep', 'glob', 'ls', 'edit', 'write', 'bash'}),
    allow_reason: str = 'cow_workspace_tool',
    domain_reason: str = 'external_effect_boundary',
    non_workspace_reason: str = 'external_effect_boundary',
    network_reason: str = 'network_access_barrier',
) -> Effect:
    """Allow COW-isolated workspace tools while denying workspace escapes and blocking external effects."""
    if effect.domain is not None:
        return Effect.block(domain_reason)
    if effect.kind != 'tool_execution' or effect.tool not in allowed_tools:
        return Effect.block(non_workspace_reason)

    args = effect.arguments
    if effect.tool != 'bash':
        path = args.get('path')
        if path is not None and not path_within_workspace(path, workspace):
            return Effect.deny('outside_workspace_boundary')
        guard = check_workspace_effect(effect)
        return guard if guard.mode is not EffectMode.ALLOW else Effect.allow(allow_reason)

    command = args.get('command')
    if not isinstance(command, str) or not command.strip():
        return Effect.deny('invalid_bash_command')
    if not workspace_shell_boundary(command):
        return Effect.deny('outside_workspace_boundary')
    if workspace:
        for words in bash_commands(command):
            if len(words) >= 2 and words[0] == 'cd' and words[1].startswith('/') and not path_within_workspace(words[1], workspace):
                return Effect.deny('outside_workspace_boundary')
    guard = check_workspace_effect(effect)
    if guard.mode is not EffectMode.ALLOW:
        return guard
    barrier = is_network_or_external_bash(command, network_reason=network_reason)
    if barrier is not None:
        return Effect.block(barrier)
    return Effect.allow(allow_reason)
