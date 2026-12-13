"""Inspect Bash source for policy decisions. Never rewrite or execute fragments."""
import re
import shlex

from .shell_parse import SHELL_TOKEN_RE, split_shell_commands
from .schema import ArgvPattern, ForkTrigger


_LITERAL_WORD = r'''(?:[\w./:=,+@%-]|'[^'\n]*'|"[^"$`\\\n]*")+'''
_LITERAL_ASSIGNMENT = r'[a-zA-Z_]\w*=[\w./:=,+@%-]+[ \t]+'
_LITERAL_INVOCATION = re.compile(rf'(?:{_LITERAL_ASSIGNMENT})*({_LITERAL_WORD}(?:[ \t]+{_LITERAL_WORD})*)')
# These builtins need no child exec. Limit printf to a string format so it
# cannot assign variables or evaluate array subscripts.
_NO_EXEC = re.compile(
    rf"(?:(?:cd|echo|:|true|false)|printf[ \t]+(?:'%s(?:\\n)?'|%s))"
    rf'(?:[ \t]+{_LITERAL_WORD})*(?:[ \t]*>>?[ \t]*{_LITERAL_WORD})*'
)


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
        # The listener cannot tell which statement produced a matching exec.
        # An opaque program can run the exact same invocation, even if its own
        # argv looks unrelated. A later match can also fire if Bash skips the
        # selected statement. Arm only when every other statement is a literal
        # builtin (including simple output redirections).
        if any(not _NO_EXEC.fullmatch(other) for other_index, (_, other) in enumerate(statements)
               if other_index != index):
            return False
        # Pipelines, expansions and redirects do not identify one literal argv.
        invocation = _LITERAL_INVOCATION.fullmatch(source)
        if not invocation:
            return False
        words = shlex.split(invocation[1])
        if not (name := words[0].rsplit('/', 1)[-1]):
            return False
        return ForkTrigger(patterns=(ArgvPattern(program_basename=name, args=tuple(words[1:])),))
    return False
