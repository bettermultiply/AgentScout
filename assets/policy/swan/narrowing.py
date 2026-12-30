from __future__ import annotations

import re
import shlex
from collections.abc import Mapping
from posixpath import join
from typing import Any

from ascout_policy.guards import workspace_shell_boundary
from ascout_policy.shell_parse import iter_shell_tokens


def _range(v: Any):
    return tuple(v) if isinstance(v, (list, tuple)) and len(v) >= 2 else None


def _pytest_contains(target: str, scope: str) -> bool:
    return target == scope or bool(scope and (
        target.startswith(scope.rstrip('/') + '::')
        or (scope.endswith('::') and target.startswith(scope))
        or target.startswith(scope.rstrip('/') + '/')
    ))


def contains(tool: str, n: Mapping[str, Any], w: Mapping[str, Any]) -> bool:
    if tool == 'bash' and n.get('kind') in ('pytest', 'read') and n.get('kind') == w.get('kind'):
        return n.get('cwd') == w.get('cwd') and contains(n['kind'], n, w)
    if tool == 'pytest':
        return _pytest_contains(str(n.get('target', '')), str(w.get('target', '')))
    if tool == 'read':
        if n.get('path') != w.get('path'):
            return False
        nr, wr = _range(n.get('line_range')), _range(w.get('line_range'))
        return wr is None or (nr is not None and wr[0] <= nr[0] and nr[1] <= wr[1])
    if tool == 'web':
        if n.get('url') != w.get('url'):
            return False
        nw, ww = _range(n.get('window')), _range(w.get('window'))
        return ww is None or (nw is not None and ww[0] <= nw[0] and nw[1] <= ww[1])
    if tool == 'sql':
        return (n.get('relation') == w.get('relation') and n.get('order') == w.get('order')
                and set(w.get('predicates') or ()) <= set(n.get('predicates') or ()))
    return n == w


def affordable(cost: Any, spec_cost: Any) -> bool:
    return isinstance(cost, (int, float)) and isinstance(spec_cost, (int, float)) and cost <= min(300, max(10, 4 * spec_cost))


def choose_rung(rungs: list[Mapping[str, Any]], spec_cost: Any, confidence: float = 1.0) -> Mapping[str, Any] | None:
    eligible = [r for r in rungs if affordable(r.get('cost'), spec_cost)]
    return (eligible[-1] if confidence >= .9 else eligible[0]) if eligible else None


def narrow(tool: str, requested: Mapping[str, Any], source: Mapping[str, Any]) -> Any | None:
    region = source.get('region') or {}
    if source.get('source_truncated') or not contains(tool, requested, region):
        return None
    result = source.get('result')
    if tool == 'bash' and requested.get('kind') in ('pytest', 'read'):
        tool = requested['kind']
    if tool == 'pytest' and isinstance(result, Mapping):
        wanted = str(requested.get('target', ''))
        tests = [t for t in result.get('tests', ()) if not wanted or _pytest_contains(str(t.get('test_id', '')), wanted)]
        return {**result, 'tests': sorted(tests, key=lambda t: t.get('test_id', ''))} if tests else None
    if tool == 'read' and isinstance(result, str) and _range(requested.get('line_range')):
        lo, hi = requested['line_range']
        source_range = _range(region.get('line_range'))
        start = source_range[0] if source_range else 1
        return ''.join(result.splitlines(True)[lo-start:hi-start+1])
    if tool == 'web' and isinstance(result, str) and _range(requested.get('window')):
        lo, hi = requested['window']
        return result[lo:hi]
    if tool == 'sql' and isinstance(result, Mapping):
        predicates = set(requested.get('predicates') or ())
        if predicates and result.get('rows'):
            return {**result, 'rows': [r for r in result['rows'] if set(r.get('_predicates', ())) >= predicates]}
        return result
    return result if requested == region else None


def _bash_region(command: Any, workspace: str) -> Mapping[str, Any]:
    fallback = {'command': command}
    if not isinstance(command, str) or not command.strip():
        return fallback
    command = command.strip()
    if any(c in command for c in '$`\n*?{}') or not workspace_shell_boundary(command):
        return fallback
    operators = [token for token in iter_shell_tokens(command) if token['operator']]
    cwd = workspace
    try:
        if operators:
            if (len(operators) != 2 or any(op['operator'] != '&' for op in operators)
                    or operators[0].end() != operators[1].start()):
                return fallback
            prefix = shlex.split(command[:operators[0].start()])
            if len(prefix) != 2 or prefix[0] != 'cd' or prefix[1].startswith(('-', '~')) or '[' in prefix[1]:
                return fallback
            if workspace:
                cwd = join(workspace, prefix[1])
            command = command[operators[1].end():]
        words = shlex.split(command, comments=True)
    except ValueError:
        return fallback
    if not words:
        return fallback
    if words[:3] == ['python', '-m', 'pytest']:
        words = words[2:]
    name, *args = words
    if name == 'pytest':
        target = args[-1] if args and not args[-1].startswith('-') else ''
        region = {'kind': 'pytest', 'target': target}
        if workspace:
            region['cwd'] = cwd
        return region
    if not args or args[-1].startswith(('-', '~')) or '[' in args[-1]:
        return fallback
    path = join(cwd, args[-1]) if workspace else args[-1]
    line_range = None
    if name == 'sed' and len(args) == 3 and args[0] == '-n':
        span = re.fullmatch(r'([1-9][0-9]*),([1-9][0-9]*)p', args[1])
        if not span or int(span[1]) > int(span[2]):
            return fallback
        line_range = (int(span[1]), int(span[2]))
    elif name == 'head' and len(args) == 3 and args[0] == '-n' and re.fullmatch(r'[1-9][0-9]*', args[1]):
        line_range = (1, int(args[1]))
    elif name != 'cat' or len(args) != 1:
        return fallback
    return {'kind': 'read', 'path': path, 'line_range': line_range}


def command_region(tool: str, args: Mapping[str, Any], *, workspace: str = '') -> Mapping[str, Any]:
    a = dict(args)
    if tool == 'bash':
        return _bash_region(a.get('command'), workspace)
    if tool == 'pytest':
        c = str(a.get('command', '')).split()
        return {'target': c[-1] if c else ''}
    if tool == 'read' and workspace and isinstance(a.get('path'), str):
        prefix = workspace.rstrip('/') + '/'
        if a['path'].startswith(prefix):
            a['path'] = a['path'][len(prefix):]
    if tool == 'read' and 'line_range' not in a and ('offset' in a or 'limit' in a):
        start = int(a.get('offset', 1))
        limit = int(a.get('limit', 10**9))
        a['line_range'] = (start, start + limit - 1)
    return a


def output_for(tool: str, requested: Mapping[str, Any], entries: Any, edited_at: int = 0):
    for e in entries or ():
        if (e.started_at_ms or e.timestamp_ms) < edited_at:
            continue
        raw = e.result if isinstance(e.result, Mapping) else {}
        value = narrow(tool, requested, {
            'region': raw.get('region', command_region(tool, e.arguments)),
            'result': raw.get('result', e.output_text or e.result),
            'source_truncated': e.source_truncated,
        })
        if value is not None:
            return e.action_id, value
    return None
