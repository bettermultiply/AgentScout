"""Interpret Bash execution boundaries without running any shell code."""

import re
from dataclasses import dataclass


_TOKEN = re.compile(r'''[ \t]+|&&|\|\||<<-?|&>>?|[<>]&|>>?|<|[;|\n]|(?<!\S)\#[^\n]*|(?:\\[^\n]|'[^']*'|"(?:\\.|[^"\\])*"|[^\s;&|<>()`'"\\])+''')
_HEREDOC = re.compile(r'''(['"])([A-Za-z_][A-Za-z_0-9]*)\1''')
_RESERVED = {'!', '{', '}', 'if', 'then', 'else', 'elif', 'fi', 'for', 'while', 'until',
             'do', 'done', 'case', 'esac', 'select', 'function', 'time', 'coproc', '[['}


@dataclass
class Command:
    source: str
    lines: list[int]
    before: str | None
    stdout: str = ''
    stderr: str = ''
    exit_code: int | None = None


def _commands(source):
    """Recognize flat lists, keeping pipelines and heredocs intact."""
    commands, stages = [], []
    position = 0
    line = 1
    start = stage_line = before = heredoc = None
    while position < len(source):
        token = _TOKEN.match(source, position)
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
                    commands.append(Command(source[start:end].strip(), stages, before))
                    start, stages, before, heredoc = None, [], raw, None
                    line += source[position:end].count('\n')
                    position = end
                    if end != token.start():
                        continue
        elif not raw.isspace() and not raw.startswith('#'):
            if stage_line is None:
                if raw in _RESERVED:
                    return None
                start = token.start() if start is None else start
                stage_line = line + raw.count('\n')
            if '`' in raw or '$(' in raw:
                return None
            if raw.startswith('<<'):
                delimiter = _HEREDOC.match(source, token.end() + len(source[token.end():]) - len(source[token.end():].lstrip(' \t')))
                if raw != '<<' or heredoc or not delimiter:
                    return None
                heredoc = delimiter[2]
        line += raw.count('\n')
        position = token.end()
    if start is not None:
        if stage_line is None or heredoc:
            return None
        commands.append(Command(source[start:].strip(), [*stages, stage_line], before))
    return commands


def executed_commands(source, details, output):
    """Use the markers to locate executed pipelines and recover their exit statuses."""
    marks, last_exit = details.get('shellMarks'), details.get('exitCode')
    if not isinstance(marks, list) or type(last_exit) is not int or not 0 <= last_exit <= 255:
        return None
    if last_exit:
        suffix = f'\n\nCommand exited with code {last_exit}'
        if not output.endswith(suffix):
            return None
        output = output[:-len(suffix)]
    raw = output.encode('utf-8', errors='replace')
    spans = []
    for mark in marks:
        if (not isinstance(mark, dict) or type(mark.get('line')) is not int
                or type(mark.get('previousExitCode')) is not int or not 0 <= mark['previousExitCode'] <= 255):
            return None
        for stream in ('stdout', 'stderr'):
            ranges = mark.get(stream)
            if not isinstance(ranges, list) or any(
                    not isinstance(span, list) or len(span) != 2 or any(type(n) is not int for n in span)
                    or not 0 <= span[0] < span[1] <= len(raw) for span in ranges):
                return None
            spans.extend(ranges)
    cursor = 0
    for first, last in sorted(spans):
        if first != cursor:
            return None
        cursor = last
    if cursor != len(raw):
        return None
    commands = _commands(source)
    if not commands or not marks or marks[0]['previousExitCode'] != 0:
        return None
    executed, index, status = [], 0, 0
    for command in commands:
        if command.before == '&&' and status != 0 or command.before == '||' and status == 0:
            continue
        end = index + len(command.lines)
        group = marks[index:end]
        if [mark['line'] for mark in group] != command.lines:
            return None
        status = marks[end]['previousExitCode'] if end < len(marks) else last_exit
        try:
            command.stdout, command.stderr = (
                b''.join(raw[first:last] for mark in group for first, last in mark[stream]).decode('utf-8')
                for stream in ('stdout', 'stderr'))
        except UnicodeDecodeError:
            return None
        command.exit_code = status
        executed.append(command)
        index = end
    return executed if index == len(marks) else None


def may_expose_environment(source):
    """Keep obvious environment dumps and credential lookups out of references."""
    return bool(re.search(
        r'(?im)(?:^|[;|&\n])[ \t]*(?:(?:command|builtin)\s+)*(?:[^\s;|&]*/)?'
        r'(?:printenv\b|env\s*(?=$|[;|&])|set\s*(?=$|[;|&])|export\s+-p\b|declare\s+-x\s*(?=$|[;|&]))'
        r'|\b(?:os\.(?:environ|getenv)|process\.env)\b'
        r'|\$(?:\{)?[A-Z_0-9]*(?:TOKEN|PASSWORD|PASSWD|SECRET|API_KEY|CREDENTIAL)[A-Z_0-9]*\b', source))


def null_redirect(command):
    """Separate a trailing literal null redirect from the command and its stream."""
    tokens = list(_TOKEN.finditer(command))
    match = re.search(r'[ \t]+([12]?)>[ \t]*/dev/null$', command)
    if match:
        parts = [token[0] for token in tokens if token.start() >= match.start() and not token[0].isspace()]
        expected = ([match[1]] if match[1] else []) + ['>', '/dev/null']
        if parts == expected:
            return command[:match.start()], int(match[1] or 1)
    return command, None
