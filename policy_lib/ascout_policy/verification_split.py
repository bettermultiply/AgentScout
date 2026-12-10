import re

from .shell_parse import SHELL_HEREDOC_RE, SHELL_RESERVED as _RESERVED, SHELL_TOKEN_RE as _TOKEN
from .verification import is_verification_command

_CONTROL_OPEN = {'if': 'fi', 'for': 'done', 'while': 'done', 'until': 'done', 'case': 'esac', '{': '}'}


def _boundaries(source):
    position = 0
    has_command = False
    redirect = heredoc = None
    pending_link = False
    paren_depth = 0
    control_stack = []
    boundaries = []
    at_cmd_start = True

    while position < len(source):
        ch = source[position]
        if ch == '(':
            paren_depth += 1
            has_command = True
            pending_link = False
            at_cmd_start = True
            position += 1
            continue
        if ch == ')':
            if paren_depth == 0:
                return None
            paren_depth -= 1
            has_command = True
            at_cmd_start = False
            position += 1
            continue
        if ch == '`':
            end = position + 1
            while end < len(source):
                if source[end] == '\\':
                    end += 2
                    continue
                if source[end] == '`':
                    break
                end += 1
            else:
                return None
            has_command = True
            pending_link = False
            at_cmd_start = False
            position = end + 1
            continue

        token = _TOKEN.match(source, position)
        if token is None:
            return None
        raw = token[0]
        position = token.end()

        if raw[0] in ' \t':
            continue
        if raw.startswith('#'):
            continue

        if raw in ('\n', ';', '&&', '||'):
            if paren_depth > 0 or control_stack:
                if raw in ('\n', ';', '&&', '||'):
                    at_cmd_start = True
                continue
            if raw == '\n' and not has_command and redirect is None:
                continue
            if not has_command or redirect is not None:
                return None
            end = token.start()
            if heredoc is not None:
                if raw != '\n':
                    return None
                closing = re.compile(r'^' + re.escape(heredoc) + r'(?:\n|\Z)', re.M).search(source, position)
                if closing is None:
                    return None
                end = closing.end() - closing[0].endswith('\n')
                position = closing.end()
            boundaries.append((end, position, raw))
            has_command = False
            heredoc = None
            pending_link = raw in ('&&', '||')
            at_cmd_start = True
            continue

        if raw == '|':
            if redirect is not None or not has_command:
                return None
            pending_link = True
            at_cmd_start = True
            continue

        if raw in ('<<', '<<-', '>', '>>', '<', '>&', '<&', '&>', '&>>'):
            if redirect is not None:
                return None
            redirect = raw
            continue

        if redirect is not None:
            if redirect in ('<<', '<<-'):
                delimiter = SHELL_HEREDOC_RE.match(raw)
                if delimiter is not None:
                    heredoc = delimiter[2]
                else:
                    stripped = raw.strip("'\"")
                    if not stripped or not re.fullmatch(r'[A-Za-z_][A-Za-z_0-9]*', stripped):
                        return None
                    heredoc = stripped
            redirect = None
            has_command = True
            continue

        if at_cmd_start:
            if not control_stack and raw in ('exit', 'exec', 'return'):
                return None
            if raw in _CONTROL_OPEN:
                control_stack.append(_CONTROL_OPEN[raw])
            elif control_stack and raw == control_stack[-1]:
                control_stack.pop()
            elif raw not in _RESERVED:
                at_cmd_start = False

        has_command = True
        pending_link = False

    if paren_depth != 0 or control_stack or redirect is not None or heredoc is not None or pending_link:
        return None
    return boundaries


def split_verification(command, *, validator=None):
    if not isinstance(command, str) or '\0' in command or is_verification_command(command):
        return None
    boundaries = _boundaries(command)
    if not boundaries:
        return None
    for index, (end, after, separator) in enumerate(boundaries):
        if not command[:end].strip():
            continue
        # With && or ||, a following sequential list would run even when the
        # prefix short-circuits. Keep that command in a single shell.
        if separator in ('&&', '||') and any(link in (';', '\n') for _, _, link in boundaries[index + 1:]):
            continue
        tail = command[after:]
        if is_verification_command(tail) and (validator is None or validator(tail)):
            return {'prefix': command[:end], 'separator': separator, 'tail': tail}
    return None
