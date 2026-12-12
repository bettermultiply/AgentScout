import re

from .shell_parse import SHELL_HEREDOC_RE, SHELL_RESERVED as _RESERVED, SHELL_TOKEN_RE as _TOKEN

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
            at_cmd_start = True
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


def _statement_spans(command):
    if not isinstance(command, str) or '\0' in command or not command.strip():
        return None
    boundaries = _boundaries(command)
    if boundaries is None:
        return None
    spans = []
    start = 0
    incoming_op = None
    for end, after, op in boundaries:
        raw = command[start:end]
        if raw.strip():
            spans.append((incoming_op, start, end, raw.strip()))
            incoming_op = op
        start = after
    tail = command[start:]
    if tail.strip():
        spans.append((incoming_op, start, len(command), tail.strip()))
    return spans or None


def top_level_statements(command):
    """Split a shell command into top-level (op, statement) pairs, or None if unsafe/malformed."""
    spans = _statement_spans(command)
    return [(op, cmd) for op, _, _, cmd in spans] if spans else None


def _coalesce_spans(command, spans, predicate):
    if len(spans) < 2:
        return None
    flags = [bool(predicate(cmd)) for _, _, _, cmd in spans]
    if not any(flags):
        return None
    segments = []
    index = 0
    while index < len(spans):
        op, seg_start, seg_end, cmd = spans[index]
        if flags[index]:
            segments.append({'op': op, 'command': cmd})
            index += 1
            continue
        group_op = op
        group_start = seg_start
        group_end = seg_end
        index += 1
        while index < len(spans) and not flags[index]:
            next_op, _, next_end, _ = spans[index]
            if group_op == '&&' and next_op != '&&':
                break
            if group_op == '||' and next_op != '||':
                break
            group_end = next_end
            index += 1
        segments.append({'op': group_op, 'command': command[group_start:group_end].strip()})
    return segments if len(segments) >= 2 else None


def split_by_predicate(command, predicate):
    """Split a compound shell command isolating statements matching predicate and coalescing non-targets."""
    spans = _statement_spans(command)
    return _coalesce_spans(command, spans, predicate) if spans else None


def match_or_split(command, predicate):
    """Single-pass check: True for a single matching statement, segments list for splittable compound, else False."""
    spans = _statement_spans(command)
    if not spans:
        return False
    if len(spans) == 1:
        return bool(predicate(spans[0][3]))
    return _coalesce_spans(command, spans, predicate) or False


def split_pipeline_stages(statement):
    """Split a single top-level shell statement into pipeline stages on top-level '|'."""
    if not isinstance(statement, str) or '\0' in statement:
        return []
    stages = []
    start = 0
    position = 0
    paren_depth = 0
    while position < len(statement):
        ch = statement[position]
        if ch == '(':
            paren_depth += 1
            position += 1
            continue
        if ch == ')':
            if paren_depth > 0:
                paren_depth -= 1
            position += 1
            continue
        if ch == '`':
            end = position + 1
            while end < len(statement):
                if statement[end] == '\\':
                    end += 2
                    continue
                if statement[end] == '`':
                    break
                end += 1
            position = end + 1
            continue
        token = _TOKEN.match(statement, position)
        if token is None:
            position += 1
            continue
        raw = token[0]
        if raw == '|' and paren_depth == 0:
            stage = statement[start:token.start()].strip()
            if stage:
                stages.append(stage)
            start = token.end()
        position = token.end()
    tail = statement[start:].strip()
    if tail:
        stages.append(tail)
    return stages


_WRAPPER_EXECUTABLES = frozenset({'env', 'timeout', 'nice', 'nohup', 'stdbuf', 'time', 'command', 'exec'})
_SUBCOMMAND_RUNNERS = frozenset({'cargo', 'go', 'npm', 'pnpm', 'yarn', 'bun', 'uv', 'poetry', 'pipenv', 'conda', 'git', 'dotnet', 'mvn', 'gradle'})


def _argv_pattern_for_stage(stage: str):
    import shlex
    from .schema import ArgvPattern

    try:
        tokens = shlex.split(stage)
    except ValueError:
        return None
    idx = 0
    # Skip leading VAR=val assignments and transparent wrapper commands.
    while idx < len(tokens):
        tok = tokens[idx]
        if '=' in tok and not tok.startswith('=') and tok.split('=', 1)[0].replace('_', '').isalnum():
            idx += 1
            continue
        base = tok.rsplit('/', 1)[-1]
        if base in _WRAPPER_EXECUTABLES:
            idx += 1
            # Skip wrapper flags and timeout duration argument.
            if base == 'timeout':
                while idx < len(tokens) and tokens[idx].startswith('-'):
                    flag = tokens[idx]
                    idx += 1
                    if flag in ('-k', '-s', '--kill-after', '--signal') and idx < len(tokens):
                        idx += 1
                if idx < len(tokens):
                    idx += 1  # duration
            elif base == 'env':
                while idx < len(tokens) and (tokens[idx].startswith('-') or ('=' in tokens[idx] and not tokens[idx].startswith('='))):
                    flag = tokens[idx]
                    idx += 1
                    if flag in ('-u', '-C', '--unset', '--chdir') and idx < len(tokens):
                        idx += 1
            else:
                while idx < len(tokens) and tokens[idx].startswith('-'):
                    idx += 1
            continue
        break
    if idx >= len(tokens):
        return None
    prog = tokens[idx].rsplit('/', 1)[-1]
    if not prog:
        return None
    rest = tokens[idx + 1:]
    # Python `-m <module>` runner (e.g. `python3 -m pytest`, `python -u -m unittest`).
    if prog.startswith('python') and all(c.isdigit() or c == '.' for c in prog[len('python'):]):
        j = 0
        while j < len(rest) and rest[j].startswith('-') and rest[j] != '-m':
            j += 1
        if j + 1 < len(rest) and rest[j] == '-m':
            return ArgvPattern(program_basename='python3', args_prefix=('-m', rest[j + 1]))
        if j < len(rest) and not rest[j].startswith('-'):
            return ArgvPattern(program_basename='python3', args_prefix=(rest[j],))
        return None
    if prog in _SUBCOMMAND_RUNNERS:
        j = 0
        while j < len(rest) and (rest[j].startswith('-') or rest[j].startswith('+')):
            j += 1
        if j < len(rest):
            return ArgvPattern(program_basename=prog, args_prefix=(rest[j],))
        return ArgvPattern(program_basename=prog, args_prefix=())
    return ArgvPattern(program_basename=prog, args_prefix=())


def extract_fork_trigger(statement: str):
    """Build a ForkTrigger for a target shell statement (including pipelines)."""
    from .schema import ForkTrigger

    stages = split_pipeline_stages(statement)
    patterns = []
    for stage in stages:
        pat = _argv_pattern_for_stage(stage)
        if pat is not None:
            patterns.append(pat)
            break
    if not patterns:
        return None
    return ForkTrigger(patterns=tuple(patterns))


def match_or_fork_trigger(command, predicate):
    """Return True for immediate t0 fork, ForkTrigger for mid-action lazy fork, or False."""
    spans = _statement_spans(command)
    if not spans:
        return False
    if len(spans) == 1:
        return bool(predicate(spans[0][3]))
    flags = [bool(predicate(cmd)) for _, _, _, cmd in spans]
    if not any(flags):
        return False
    if flags[0]:
        return True
    first_idx = flags.index(True)
    trigger = extract_fork_trigger(spans[first_idx][3])
    return trigger if trigger is not None else False
