"""Inspect Bash source for policy decisions. Never rewrite or execute fragments."""
import re
import shlex

from .shell_parse import SHELL_TOKEN_RE, split_shell_commands
from .schema import ArgvPattern, ForkTrigger


def top_level_statements(command):
    if not isinstance(command, str) or '\0' in command:
        return None
    return [(part.before, part.source) for part in split_shell_commands(command) or ()] or None


def split_pipeline_stages(statement):
    if not isinstance(statement, str) or '\0' in statement:
        return []
    stages = []
    start = position = 0
    while position < len(statement):
        token = SHELL_TOKEN_RE.match(statement, position)
        if not token:
            return []
        position = token.end()
        if token[0] == '|':
            stages.append(statement[start:token.start()].strip())
            start = position
    stages.append(statement[start:].strip())
    return stages if all(stages) else []


def match_or_fork_trigger(command, predicate):
    """Select the first matching statement. Only literal invocations can be armed."""
    statements = top_level_statements(command) or ()
    for index, (_, source) in enumerate(statements):
        if not predicate(source):
            continue
        if not index:
            return True
        # Pipelines start concurrently. A statement predicate cannot identify
        # which stage to wait for. Expansions and redirects also change argv.
        if not re.fullmatch(r'''(?:[\w./:=,+@% -]|\t|'[^']*'|"[^"$`\\]*")+''', source):
            return False
        words = shlex.split(re.sub(r'^(?:[a-zA-Z_]\w*=[\w./:=,+@%-]+[ \t]+)*', '', source))
        if not words or not (name := words[0].rsplit('/', 1)[-1]):
            return False
        return ForkTrigger(patterns=(ArgvPattern(program_basename=name, args=tuple(words[1:])),))
    return False
