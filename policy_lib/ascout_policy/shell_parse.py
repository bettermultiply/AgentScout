from collections.abc import Mapping
from posixpath import normpath
import re
from dataclasses import dataclass


SHELL_TOKEN_RE = re.compile(
    r"""[ \t]+|&&|\|\||<<-?|&>>?|[<>]&|>>?|<|\$\(|[();|\n]|\#[^\n]*|(?:\\[^\n]|'[^']*'|"(?:\\.|[^"\\])*"|\$(?!\()|[^\s;&|<>()$`'"\\])+"""
)
SHELL_HEREDOC_RE = re.compile(r"""(['"])([A-Za-z_][A-Za-z_0-9]*)\1""")
SHELL_OPERATOR_RE = re.compile(
    r"""\\.|'[^']*'|"(?:\\.|[^"\\])*"|(?<!\S)#.*|(?P<operator>(?<!\S)2>&1|[;&|<>()\n`$])"""
)
_SHELL_WORD_PART = re.compile(r"""\\.|'[^']*'|"(?:\\.|[^"\\])*"|(?P<substitution>`|\$\()""")
_DOUBLE_QUOTED_SUBSTITUTION = re.compile(r"\\.|(?P<substitution>`|\$\()")
_ANSI_ESCAPE = re.compile(r'\x1b\[[0-9;]*[A-Za-z]')


SHELL_RESERVED = {
    '!', '{', '}', 'if', 'then', 'else', 'elif', 'fi', 'for', 'while', 'until',
    'do', 'done', 'case', 'esac', 'select', 'function', 'time', 'coproc', '[[',
}


@dataclass
class Command:
    source: str
    lines: list[int]
    before: str | None
    start: int


def strip_ansi(text: str) -> str:
    return _ANSI_ESCAPE.sub('', text)


def _has_command_substitution(word):
    for part in _SHELL_WORD_PART.finditer(word):
        if part['substitution']:
            return True
        if part[0].startswith('"'):
            if any(inner['substitution'] for inner in _DOUBLE_QUOTED_SUBSTITUTION.finditer(part[0][1:-1])):
                return True
    return False


def shell_token(source, position):
    """Return one token, treating a balanced subshell as opaque to its caller."""
    token = SHELL_TOKEN_RE.match(source, position)
    if not token:
        return None
    raw, end = token[0], token.end()
    if raw in ('$(', ')') or (('`' in raw or '$(' in raw) and _has_command_substitution(raw)):
        return None
    if raw != '(':
        return raw, end

    depth = 1
    while depth:
        token = SHELL_TOKEN_RE.match(source, end)
        if not token:
            return None
        raw, end = token[0], token.end()
        if raw == '(':
            depth += 1
        elif raw == ')':
            depth -= 1
        elif (raw == '$(' or raw.startswith('<<')
              or (('`' in raw or '$(' in raw) and _has_command_substitution(raw))):
            # Cannot count parentheses in a substitution or a heredoc body.
            return None
    return source[position:end], end


def iter_shell_tokens(command):
    return SHELL_OPERATOR_RE.finditer(command)


def split_shell_commands(source):
    commands, stages = [], []
    position = 0
    line = 1
    start = stage_line = before = heredoc = None
    while position < len(source):
        token = shell_token(source, position)
        if not token:
            return None
        raw, end_token = token
        if raw in ('&&', '||', ';', '\n', '|'):
            if stage_line is None:
                if raw != '\n':
                    return None
            else:
                stages.append(stage_line)
                stage_line = None
                if raw != '|':
                    if heredoc and raw != '\n':
                        return None
                    end = position
                    if heredoc:
                        closing = re.compile(r'^' + re.escape(heredoc) + r'\n?$', re.M).search(source, end_token)
                        if not closing:
                            return None
                        end = closing.end()
                        raw = '\n'
                    commands.append(Command(source[start:end].strip(), stages, before, start))
                    start, stages, before, heredoc = None, [], raw, None
                    line += source[position:end].count('\n')
                    if end != position:
                        position = end
                        continue
        elif not raw.isspace() and not raw.startswith('#'):
            if raw.startswith('(') and stage_line is not None:
                return None
            if stage_line is None:
                if raw in SHELL_RESERVED:
                    return None
                start = position if start is None else start
                stage_line = line + raw.count('\n')
            if raw.startswith('<<'):
                delimiter = SHELL_HEREDOC_RE.match(
                    source,
                    end_token + len(source[end_token:]) - len(source[end_token:].lstrip(' \t')),
                )
                if raw != '<<' or heredoc or not delimiter:
                    return None
                heredoc = delimiter[2]
        line += raw.count('\n')
        position = end_token
    if start is not None:
        if stage_line is None or heredoc:
            return None
        commands.append(Command(source[start:].strip(), [*stages, stage_line], before, start))
    return commands


def entry_output(entry):
    if hasattr(entry, 'output_text'):
        return entry.output_text
    if entry.get('output_text') is not None:
        return entry['output_text']
    result = entry.get('result') or entry
    content = result.get('content')
    if isinstance(content, str):
        return content
    if isinstance(content, list):
        return '\n'.join(
            part.get('text', '')
            for part in content
            if isinstance(part, Mapping) and part.get('type') == 'text'
        )
    return str(result.get('content') or result.get('payload') or '')


def may_expose_environment(source):
    return bool(re.search(
        r'(?im)(?:^|[;|&\n])[ \t]*(?:(?:command|builtin)\s+)*(?:[^\s;|&]*/)?'
        r'(?:printenv\b|env\s*(?=$|[;|&])|set\s*(?=$|[;|&])|export\s+-p\b|declare\s+-x\s*(?=$|[;|&]))'
        r'|\b(?:os\.(?:environ|getenv)|process\.env)\b'
        r'|\$(?:\{)?[A-Z_0-9]*(?:TOKEN|PASSWORD|PASSWD|SECRET|API_KEY|CREDENTIAL)[A-Z_0-9]*\b',
        source,
    ))


def split_literal_and(source):
    if not isinstance(source, str):
        return None
    parts = [part.strip(' \t') for part in source.split('&&')]
    if len(parts) < 2 or not all(is_literal_readonly(part) for part in parts):
        return None
    return parts


def is_literal_readonly(source):
    if not isinstance(source, str) or not re.fullmatch(r'[A-Za-z0-9_./+,: =\t-]+', source):
        return False
    words = source.split()
    if not words:
        return False
    name, *args = words
    if name in ('true', 'false', 'pwd'):
        return not args
    if name == 'echo':
        return True
    if name not in ('cat', 'head', 'tail', 'wc'):
        return False
    while name in ('head', 'tail') and len(args) >= 2 and args[0] in ('-n', '-c') and args[1].isdigit():
        args = args[2:]
    return bool(args) and all(
        re.fullmatch(r'(?:[A-Za-z0-9_][A-Za-z0-9_./+-]*|\./[A-Za-z0-9_][A-Za-z0-9_./+-]*)', arg)
        and '..' not in arg.split('/')
        for arg in args
    )


_QUOTE_OR_SPACE_RE = re.compile(r"""\\.|'[^']*'|"(?:\\.|[^"\\])*"|(?P<ws>[ \t]+)""")
_LEADING_CD_RE = re.compile(
    r"""^\s*cd\s+(?:'([^']+)'|"([^"]+)"|([^\s;&|]+))\s*&&\s*(.+)$""",
    re.DOTALL,
)
_TRAILING_STDERR_MERGE_RE = re.compile(r'\s+2>&1\s*$')
_TRAILING_SLICE_PIPE_RE = re.compile(
    r'^(?P<base>.+?)\s*(?:2>&1\s*)?\|\s*(?P<filter>(?:tail|head)(?:\s+(?:-n\s*\+?\d+|-\d+|-c\s*\+?\d+|-q|--quiet))?)\s*$',
    re.DOTALL,
)
_SIMPLE_SLICE_PIPE_RE = re.compile(
    r'^(?P<base>.+?)(?P<merge>\s+2>&1)?\s*\|\s*(?P<filter>(?P<kind>tail|head)(?:\s+(?:-n\s*(?P<n1>\d+)|-(?P<n2>\d+)))?)\s*$',
    re.DOTALL,
)


def normalize_shell_command(command: str, workspace: str = '', *, strip_stderr_merge: bool = True) -> str:
    """Normalize redundant `cd <workspace> &&`, unquoted whitespace, and optional trailing `2>&1`."""
    stripped = command.strip()
    if workspace:
        ws = normpath(workspace)
        match = _LEADING_CD_RE.match(stripped)
        if match:
            target = match.group(1) or match.group(2) or match.group(3)
            if target in ('.', './', '$PWD', '${PWD}') or (
                target.startswith('/') and '..' not in target.split('/') and normpath(target) == ws
            ):
                stripped = match.group(4).strip()
    if '<<' in stripped:
        return stripped
    normalized = _QUOTE_OR_SPACE_RE.sub(lambda m: ' ' if m.group('ws') else m.group(0), stripped).strip()
    if strip_stderr_merge:
        normalized = _TRAILING_STDERR_MERGE_RE.sub('', normalized).strip()
    return normalized


def split_trailing_slice_pipe(command: str, workspace: str = '') -> tuple[str, str] | None:
    """Split `<base> [2>&1] | tail/head ...` when `<base>` is an unfiltered command."""
    normalized = normalize_shell_command(command, workspace, strip_stderr_merge=False)
    if '\n' in normalized or '<<' in normalized:
        return None
    m = _TRAILING_SLICE_PIPE_RE.match(normalized)
    if not m:
        return None
    raw_base = m.group('base').strip()
    if any(tok['operator'] in ('|', '>', '>>', '&>', '&>>', ';', '&', '\n') for tok in iter_shell_tokens(raw_base)):
        return None
    base = normalize_shell_command(raw_base, workspace, strip_stderr_merge=True)
    pipe_filter = m.group('filter').strip()
    return (base, pipe_filter) if base and pipe_filter else None


def parse_trailing_slice(command: str, workspace: str = '') -> tuple[str, bool, str, int, str] | None:
    """Parse `<unfiltered_base> [2>&1] | (tail|head) (-N|-n N)` for lossless narrowing comparison."""
    normalized = normalize_shell_command(command, workspace, strip_stderr_merge=False)
    if '\n' in normalized or '<<' in normalized:
        return None
    m = _SIMPLE_SLICE_PIPE_RE.match(normalized)
    if not m:
        return None
    raw_base = m.group('base').strip()
    if any(tok['operator'] in ('|', '>', '>>', '&>', '&>>', ';', '&', '\n') for tok in iter_shell_tokens(raw_base)):
        return None
    limit = int(m.group('n1') or m.group('n2') or 10)
    base = normalize_shell_command(raw_base, workspace, strip_stderr_merge=True)
    if limit <= 0 or not base:
        return None
    return base, bool(m.group('merge')), m.group('kind'), limit, m.group('filter').strip()
