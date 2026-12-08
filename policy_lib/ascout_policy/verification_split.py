"""Find a verification suffix in a deliberately small subset of Bash lists."""

import re

from .shell_parse import SHELL_RESERVED as _RESERVED, SHELL_TOKEN_RE as _TOKEN
from .verification import is_verification_command

# Match complete literal words, including quoted and escaped arguments. Reject
# expansion, shell metacharacters, and non-Bash whitespace outside quotes.
_WORD = re.compile(r'''(?:\\[^\n\x00]|'[^'\x00]*'|"(?:\\[^\n\x00]|[^"\\$`!\x00])*"|[a-zA-Z0-9_./,:=@%+^-])+''')
_ASSIGNMENT = re.compile(r'[A-Za-z_][A-Za-z_0-9]*=')
_HEREDOC = re.compile(r'''(['"])([A-Za-z_][A-Za-z_0-9]*)\1''')
_COMMAND = re.compile(r'(?:python(?:[23](?:\.\d+)?)?|sed|perl|awk|echo|true|false|touch|mkdir|cp|mv|rm|cat|tee|chmod|truncate)')
_SHELL_VARIABLE = re.compile(r'(?:BASH\w*|ENV|SHELLOPTS|POSIXLY_CORRECT|FUNCNEST|GLOBIGNORE|GLOBSORT|IFS|OPTIND|OPTERR|PS[0-4]|LINENO|RANDOM|SRANDOM|SECONDS|EPOCHSECONDS|EPOCHREALTIME|TIMEFORMAT|LANG|LC_\w*)=')


def _boundaries(source):
    """Yield separators only after the entire source parses as simple commands."""
    position = 0
    name = redirect = heredoc = None
    pending_and = assignments = False
    commands = []
    while position < len(source):
        token = _TOKEN.match(source, position)
        if token is None:
            return None
        raw = token[0]
        position = token.end()
        if raw[0] in ' \t':
            continue
        if raw.startswith('#'):
            return None
        if raw in ('\n', ';', '&&'):
            if raw == '\n' and name is None and redirect is None and not assignments:
                # Blank lines and newlines continuing an AND list.
                continue
            if name is None or redirect is not None:
                return None
            end = token.start()
            if heredoc is not None:
                if raw != '\n':
                    return None
                closing = re.compile(r'^' + heredoc + r'(?:\n|\Z)', re.M).search(source, position)
                if closing is None:
                    return None
                end = closing.end() - closing[0].endswith('\n')
                position = closing.end()
            commands.append((name, end, position, raw))
            name = heredoc = None
            assignments = False
            pending_and = raw == '&&'
            continue
        if raw in ('<<', '>', '>>'):
            # Recognize only redirects following a command name. Adjacent fd
            # numbers are ambiguous here and are outside the supported subset.
            if name is None or redirect is not None or (token.start() and source[token.start() - 1].isdigit()):
                return None
            redirect = raw
            continue
        if not _WORD.fullmatch(raw):
            return None
        if redirect is not None:
            if redirect == '<<':
                delimiter = _HEREDOC.fullmatch(raw)
                if heredoc is not None or delimiter is None:
                    return None
                heredoc = delimiter[2]
            redirect = None
        elif name is None:
            if _ASSIGNMENT.match(raw):
                if _SHELL_VARIABLE.match(raw):
                    return None
                assignments = True
            else:
                if raw in _RESERVED:
                    return None
                name = raw
                pending_and = False
    if redirect is not None or heredoc is not None or pending_and or (assignments and name is None):
        return None
    if name is not None:
        commands.append((name, len(source), len(source), None))
    return commands


def split_verification(command):
    """Return an exact prefix and independent verification suffix, or None."""
    if not isinstance(command, str) or '\0' in command or is_verification_command(command):
        return None
    commands = _boundaries(command)
    if not commands or len(commands) < 2:
        return None
    for index, (name, end, after, separator) in enumerate(commands[:-1]):
        if not _COMMAND.fullmatch(name):
            break
        # With &&, a following sequential list would run even when the prefix
        # fails. Keep that command in the original shell.
        if separator == '&&' and any(link in (';', '\n') for _, _, _, link in commands[index + 1:-1]):
            continue
        verification = command[after:]
        if is_verification_command(verification):
            return {'prefix': command[:end], 'separator': separator, 'verification': verification}
    return None
