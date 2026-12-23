from collections.abc import Mapping
import re
from dataclasses import dataclass


SHELL_TOKEN_RE = re.compile(
    r"""[ \t]+|&&|\|\||<<-?|&>>?|[<>]&|>>?|<|[;|\n]|(?<!\S)\#[^\n]*|(?:\\[^\n]|'[^']*'|"(?:\\.|[^"\\])*"|[^\s;&|<>()`'"\\])+"""
)
SHELL_HEREDOC_RE = re.compile(r"""(['"])([A-Za-z_][A-Za-z_0-9]*)\1""")
SHELL_OPERATOR_RE = re.compile(
    r"""\\.|'[^']*'|"(?:\\.|[^"\\])*"|(?<!\S)#.*|(?P<operator>(?<!\S)2>&1|[;&|<>()\n`$])"""
)
_SHELL_WORD_PART = re.compile(r"""\\.|'[^']*'|"(?:\\.|[^"\\])*"|(?P<substitution>`|\$\()""")
_DOUBLE_QUOTED_SUBSTITUTION = re.compile(r"\\.|(?P<substitution>`|\$\()")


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


def _has_command_substitution(word):
    for part in _SHELL_WORD_PART.finditer(word):
        if part['substitution']:
            return True
        if part[0].startswith('"'):
            if any(inner['substitution'] for inner in _DOUBLE_QUOTED_SUBSTITUTION.finditer(part[0][1:-1])):
                return True
    return False


def iter_shell_tokens(command):
    return SHELL_OPERATOR_RE.finditer(command)


def split_shell_commands(source):
    commands, stages = [], []
    position = 0
    line = 1
    start = stage_line = before = heredoc = None
    while position < len(source):
        token = SHELL_TOKEN_RE.match(source, position)
        if not token:
            return None
        raw = token[0]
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
                    end = token.start()
                    if heredoc:
                        closing = re.compile(r'^' + re.escape(heredoc) + r'\n?$', re.M).search(source, token.end())
                        if not closing:
                            return None
                        end = closing.end()
                        raw = '\n'
                    commands.append(Command(source[start:end].strip(), stages, before, start))
                    start, stages, before, heredoc = None, [], raw, None
                    line += source[position:end].count('\n')
                    position = end
                    if end != token.start():
                        continue
        elif not raw.isspace() and not raw.startswith('#'):
            if stage_line is None:
                if raw in SHELL_RESERVED:
                    return None
                start = token.start() if start is None else start
                stage_line = line + raw.count('\n')
            if ('`' in raw or '$(' in raw) and _has_command_substitution(raw):
                return None
            if raw.startswith('<<'):
                delimiter = SHELL_HEREDOC_RE.match(
                    source,
                    token.end() + len(source[token.end():]) - len(source[token.end():].lstrip(' \t')),
                )
                if raw != '<<' or heredoc or not delimiter:
                    return None
                heredoc = delimiter[2]
        line += raw.count('\n')
        position = token.end()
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
