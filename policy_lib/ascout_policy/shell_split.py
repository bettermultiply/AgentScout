"""Inspect Bash source for policy decisions. Never rewrite or execute fragments."""
from .shell_parse import shell_token, split_shell_commands
from .schema import ForkTrigger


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
        token = shell_token(statement, position)
        if not token:
            return []
        raw, end = token
        if raw.startswith('(') and statement[start:position].strip():
            return []
        if raw == '|':
            stages.append(statement[start:position].strip())
            start = end
        position = end
    stages.append(statement[start:].strip())
    return stages if all(stages) else []


def match_or_fork_trigger(command, predicate):
    """Select a statement in the original UTF-8 source."""
    if not isinstance(command, str) or '\0' in command:
        return False
    for index, part in enumerate(split_shell_commands(command) or ()):
        if predicate(part.source):
            if not index:
                return True
            if "\n" in part.source:
                return False
            return ForkTrigger(statement_offset=len(command[:part.start].encode('utf-8')))
    return False
