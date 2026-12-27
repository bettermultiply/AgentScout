"""Standalone verification replay runtime, embedded in executor commands."""

from collections import Counter
from dataclasses import dataclass, replace
import hashlib
import json
import os
from pathlib import Path
import posixpath
import re
import subprocess
import sys
import tempfile
import time


@dataclass(frozen=True)
class TestUnit:
    nodeid: str
    status: str
    traceback: str = ''
    detail: str = ''

def _digest(text):
    return hashlib.sha256(text.encode()).hexdigest()

def _stdin(sources):
    """Bind input to the planned runs, including order and exit status."""
    raw = sys.stdin.buffer.read().decode('utf-8', errors='replace')
    if len(sources) == 1 and sources[0] and _digest(raw) == sources[0][1]:
        return [raw]
    try:
        rows = json.loads(raw)['sources']
    except (ValueError, KeyError, TypeError):
        return [None] * len(sources)
    if not isinstance(rows, list) or len(rows) != len(sources):
        return [None] * len(sources)
    return [row['text'] if (source and isinstance(row, dict) and
                            type(row.get('exit_code')) is int and row['exit_code'] == source[0] and
                            type(row.get('is_error')) is bool and
                            (source[2] is None or row['is_error'] == source[2]) and
                            isinstance(row.get('text'), str) and _digest(row['text']) == source[1]) else None
            for source, row in zip(sources, rows)]

def _copy_replay(config):
    sources, indices, fallback = config
    inputs = _stdin(sources)
    for index in indices:
        if inputs[index] is not None:
            sys.stdout.write(inputs[index])
            sys.exit(sources[index][0])
    os.execvp(fallback[0], fallback)

_ANSI = re.compile(r'\x1b\[[0-?]*[ -/]*[@-~]')

_SUMMARY = re.compile(r'((?:(?:\d+ [a-z]+|no tests ran)(?:, )?)+) in [\d.]+s')

_UNIT = re.compile(r'^(\S[^\n]*?::[^\n]+?) (PASSED|FAILED|SKIPPED|XFAIL|XPASS)(?: \((.*?)\))?(?:\s*\[\s*\d+%\])?\s*$')

_SECTION = re.compile(r'^=+ (.*?) =+$')

_TRACE = re.compile(r'^_+ (.*?) _+$')

def _report(output, code, selected=None, first=False):
    lines = _ANSI.sub('', output).splitlines()
    last = next((i for i in range(len(lines) - 1, -1, -1) if lines[i].strip()), -1)
    summary = _SUMMARY.fullmatch(lines[last].strip('= ')) if last >= 0 else None
    if not summary or code not in (0, 1, 5):
        return None
    counts = Counter({key: int(value) for value, key in re.findall(r'(\d+) ([a-z]+)', summary[1])})
    if (set(counts) - {'passed', 'failed', 'skipped', 'xfailed', 'xpassed', 'deselected', 'warning', 'warnings'} or
            (code == 1) != bool(counts['failed']) or
            (code == 5) != (not any(counts[key] for key in ('passed', 'failed', 'skipped', 'xfailed', 'xpassed')))):
        return None
    rows, traces, details = [], [], {}
    section = ''
    trace = None
    for line in lines[:last]:
        if m := _SECTION.fullmatch(line):
            section, trace = m[1], None
        elif section == 'FAILURES':
            if m := _TRACE.fullmatch(line):
                trace = [m[1], line]
                traces.append(trace)
            elif trace is not None:
                trace.append(line)
        elif section == 'short test summary info':
            if line.startswith('FAILED '):
                node, _, detail = line[7:].partition(' - ')
                details[node] = detail
        elif m := _UNIT.fullmatch(line):
            rows.append(TestUnit(m[1], m[2], detail=m[3] or ''))
    if selected is not None:
        n = counts['passed'] + counts['failed']
        covered = selected[:n]
        if (len(covered) != n or not details.keys() <= set(covered) or
                (first and details and (len(details) != 1 or covered[-1] not in details)) or
                (len(selected) != n and not (first and details))):
            return counts, None
        rows = [TestUnit(node, 'FAILED' if node in details else 'PASSED') for node in covered]
    statuses = {'PASSED': 'passed', 'FAILED': 'failed', 'SKIPPED': 'skipped', 'XFAIL': 'xfailed', 'XPASS': 'xpassed'}
    observed = Counter(statuses[u.status] for u in rows)
    if any(observed[key] != counts[key] for key in statuses.values()) or len({u.nodeid for u in rows}) != len(rows):
        return counts, None
    failures = [u for u in rows if u.status == 'FAILED']
    if len(traces) != len(failures) or set(details) != {u.nodeid for u in failures}:
        return counts, None
    mapped = {}
    for unit, (heading, *body) in zip(failures, traces):
        components = unit.nodeid.split('::')
        if heading not in (components[-1], '.'.join(components[1:])):
            return counts, None
        mapped[unit.nodeid] = '\n'.join(body).rstrip()
    return counts, tuple(TestUnit(u.nodeid, u.status, mapped.get(u.nodeid, ''), details.get(u.nodeid, u.detail)) for u in rows)

def _merge_units(groups):
    # Conflicting outcomes are not evidence of coverage.
    units, conflicts = {}, set()
    for group in groups:
        for unit in group:
            previous = units.setdefault(unit.nodeid, unit)
            if (previous.status, previous.detail) != (unit.status, unit.detail):
                conflicts.add(unit.nodeid)
    return {node: unit for node, unit in units.items() if node not in conflicts}

def _file_id(cwd, path):
    return posixpath.relpath(posixpath.normpath(posixpath.join(cwd, path)), cwd)

_PYLINT_BITS = dict(F=1, E=2, W=4, R=8, C=16, I=0)

_PYLINT_LINE = re.compile(r'(?P<path>[^:\n]+):\d+:\d+: (?P<kind>[FEWRCI])\d{4}: .+')

def _parse_runner_report(rule, cwd, targets, text, code):
    kind, grammar, separator, preamble, _ = rule
    if kind not in ('rows', 'pylint'):
        if re.search(r'(?i)\[truncated|\[stderr\]|(?:lines?|bytes?) (?:omitted|truncated)', text):
            return None
        report = (_unittest_report(grammar, preamble, text, code) if kind == 'unittest' else
                  _go_report(grammar, text, code) if kind == 'go' else _cargo_report(grammar, text, code))
        if report and all(any(_selector_covers(t, u, separator) for t in targets) for u in report[0]) and all(
                any(_selector_covers(t, u, separator) for u in report[0]) for t in targets):
            return report
        return None
    if kind == 'pylint':
        exit_zero = grammar
        lines = {unit: [] for unit in targets}
        bits = dict.fromkeys(targets, 0)
        header = ''
        for line in _ANSI.sub('', text).splitlines():
            if line.startswith('************* Module '):
                header = line
            elif match := _PYLINT_LINE.fullmatch(line):
                unit = _file_id(cwd, match['path'])
                if unit not in lines:
                    return None
                if header and header not in lines[unit]:
                    lines[unit].append(header)
                lines[unit].append(line)
                bits[unit] |= _PYLINT_BITS[match['kind']]
            elif line.strip() and not (re.fullmatch(r'-+', line) or line.startswith('Your code has been rated at ')):
                return None
        units = {u: TestUnit(u, str(bits[u]), detail='\n'.join(lines[u])) for u in targets}
    else:
        pattern, passing, failing = grammar
        exit_zero = False
        units = {}
        for line in text.splitlines():
            if not (match := re.fullmatch(pattern, line)):
                return None
            unit, status = match['unit'], match['status']
            if unit in units or status not in passing + failing:
                return None
            units[unit] = TestUnit(unit, str(int(status in failing)), detail=line)
        if set(units) != set(targets):
            return None
    return (units, 0) if _unit_code(units.values(), exit_zero) == code else None

def _unit_code(units, exit_zero):
    code = 0
    if not exit_zero:
        for unit in units:
            code |= int(unit.status)
    return code

def _selector_covers(parent, child, separator):
    if parent == child:
        return True
    if separator == '/':
        return parent.endswith('/...') and (child == parent[:-4] or child.startswith(parent[:-3]))
    return bool(separator and child.startswith(parent + separator))

_UNITTEST_SUMMARY = re.compile(r'Ran (\d+) tests? in (\d+(?:\.\d+)?)s')

_UNITTEST_DIVIDER = '=' * 70

_UNITTEST_RULE = '-' * 70

_UNITTEST_STATS = {'FAIL': 'failures', 'ERROR': 'errors', 's': 'skipped',
                   'expected failure': 'expected failures', 'unexpected success': 'unexpected successes'}

def _unittest_footer(units):
    counts = Counter(unit.status for unit in units)
    stats = ', '.join(f'{label}={counts[status]}' for status, label in _UNITTEST_STATS.items() if counts[status])
    failed = any(counts[status] for status in ('FAIL', 'ERROR', 'unexpected success'))
    return ('FAILED' if failed else 'OK') + (f' ({stats})' if stats else ''), int(failed)

def _unittest_report(pattern, preamble, text, code):
    # CPython keeps the first line of a test's docstring in both the verbose
    # row and its failure section. Capture it as part of the row, not as a test.
    units, headers, blocks = {}, {}, {}
    pending = ''
    lines = text.splitlines()
    i = 0
    while i < len(lines):
        line = lines[i]
        if line in (_UNITTEST_DIVIDER, _UNITTEST_RULE):
            break
        i += 1
        if not line.strip() or (preamble and re.fullmatch(preamble, line)):
            continue
        row = f'{pending}\n{line}' if pending else line
        match = re.fullmatch(pattern, row, re.S)
        if not match:
            if not pending and re.fullmatch(r'[\w.]+ \([\w.]+\)', line):
                pending = line
                continue
            return None
        pending = ''
        name, where, status = match['unit'], match['where'], match['status']
        node = where if where.rsplit('.', 1)[-1] == name else f'{where}.{name}'
        if node in units:
            return None
        headers[node] = f'{name} ({where})'
        units[node] = TestUnit(node, 's' if status.startswith('skipped ') else status, detail=row)
    if pending or not units:
        return None
    while i < len(lines) and lines[i] == _UNITTEST_DIVIDER:
        start = i
        i += 1
        if i >= len(lines) or not (header := re.fullmatch(r'(FAIL|ERROR|UNEXPECTED SUCCESS): (.+)', lines[i])):
            return None
        kind, title = header.groups()
        node = next((key for key, value in headers.items() if value == title), None)
        if node not in units or units[node].status != (kind if kind != 'UNEXPECTED SUCCESS' else 'unexpected success') or node in blocks:
            return None
        i += 1
        if kind != 'UNEXPECTED SUCCESS':
            if i < len(lines) and lines[i] != _UNITTEST_RULE:
                if lines[i] != units[node].detail.split('\n', 1)[-1].rsplit(' ... ', 1)[0]:
                    return None
                i += 1
            if i >= len(lines) or lines[i] != _UNITTEST_RULE:
                return None
            i += 1
            while i < len(lines) and lines[i] != _UNITTEST_DIVIDER and not (
                    lines[i] == _UNITTEST_RULE and i + 1 < len(lines) and _UNITTEST_SUMMARY.fullmatch(lines[i + 1])):
                i += 1
        blocks[node] = '\n'.join(lines[start:i]).rstrip()
    if i + 1 >= len(lines) or lines[i] != _UNITTEST_RULE or not (summary := _UNITTEST_SUMMARY.fullmatch(lines[i + 1])):
        return None
    if int(summary[1]) != len(units) or any(u.status in ('FAIL', 'ERROR') and node not in blocks for node, u in units.items()):
        return None
    tail = [line for line in lines[i + 2:] if line.strip() and not (preamble and re.fullmatch(preamble, line))]
    footer, expected = _unittest_footer(units.values())
    if tail != [footer] or code != expected:
        return None
    return {node: replace(unit, traceback=blocks.get(node, '')) for node, unit in units.items()}, float(summary[2])

def _go_report(pattern, text, code):
    units, pending = {}, []
    for line in text.splitlines():
        if match := re.fullmatch(pattern, line):
            node, status = match['unit'], match['status']
            if node in units or (pending and status != 'FAIL'):
                return None
            units[node] = TestUnit(node, str(int(status == 'FAIL')), detail='\n'.join((*pending, line)))
            pending.clear()
        elif line == 'FAIL' and units and not pending:
            continue  # Global failure is rendered once, after the merged package rows.
        elif line.startswith(('--- FAIL:', 'FAIL', ' ', '\t')) or pending:
            pending.append(line)
        else:
            return None
    return (units, 0) if units and not pending and _unit_code(units.values(), False) == code else None

def _cargo_report(pattern, text, code):
    # Cargo's --test selectors name integration-test *executables*, not the
    # libtest function filter. Each executable supplies its own counted report.
    units, lines = {}, text.splitlines()
    i = 0
    while i < len(lines):
        line = lines[i]
        i += 1
        if not line or re.fullmatch(r'\s+(?:Finished .+|Compiling .+)', line):
            continue
        if units and re.fullmatch(r"error: (?:test failed, to rerun pass `--test [\w-]+`|\d+ targets? failed)", line):
            continue
        if units and re.fullmatch(r'    `--test [\w-]+`', line):
            continue
        header = re.fullmatch(r'\s+Running .+ \(.*/(?P<name>[\w-]+)-[\da-f]+\)', line)
        if not header or header['name'] in units:
            return None
        start = i - 1
        while i < len(lines) and not lines[i]:
            i += 1
        if i >= len(lines) or not (count := re.fullmatch(r'running (\d+) tests?', lines[i])):
            return None
        i += 1
        statuses = []
        while i < len(lines) and (row := re.fullmatch(r'test ' + pattern, lines[i])):
            statuses.append(row['status'])
            i += 1
        while i < len(lines) and not lines[i]:
            i += 1
        if len(statuses) != int(count[1]):
            return None
        failed = statuses.count('FAILED')
        if failed and i < len(lines) and lines[i] == 'failures:':
            i += 1
            while i < len(lines) and not lines[i].startswith(('test result:', 'error:')) and not re.match(r'\s+Running ', lines[i]):
                i += 1
        if i >= len(lines):
            return None
        summary = re.fullmatch(r'test result: (ok|FAILED)\. (\d+) passed; (\d+) failed; (\d+) ignored; '
                               r'0 measured; 0 filtered out; finished in [\d.]+s', lines[i])
        passed = statuses.count('ok')
        if not summary or summary[1] != ('FAILED' if failed else 'ok') or tuple(map(int, summary.groups()[1:])) != (
                passed, failed, len(statuses) - passed - failed):
            return None
        units[header['name']] = TestUnit(header['name'], str(int(bool(failed))), detail='\n'.join(lines[start:i + 1]))
        i += 1
    expected = 101 if _unit_code(units.values(), False) else 0
    return (units, 0) if units and code == expected else None

def _report_selection(groups, required, separator):
    selected = {}
    for target, _ in required:
        relevant = [(i, {key: unit for key, unit in units.items() if _selector_covers(target, key, separator)})
                    for i, selectors, units, _ in groups
                    if any(_selector_covers(s, target, separator) for s in selectors)]
        relevant = [(i, units) for i, units in relevant if units]
        if relevant and all(units == relevant[0][1] for _, units in relevant):
            selected[target] = relevant[-1]
    return selected

def _render_runner_report(rule, verbosity, units, elapsed):
    kind, grammar, _, _, stderr = rule
    if kind != 'unittest':
        if kind == 'cargo':
            # Cargo's Running banners come from stderr; libtest rows use stdout.
            for unit in units:
                header, _, body = unit.detail.partition('\n')
                print(header, file=sys.stderr, flush=True)
                print(body, flush=True)
        else:
            for unit in units:
                if unit.detail:
                    print(unit.detail)
        code = _unit_code(units, kind == 'pylint' and grammar)
        if kind == 'go' and code:
            print('FAIL')
        if kind == 'cargo' and code:
            failures = [u.nodeid for u in units if u.status == '1']
            if len(failures) == 1:
                print(f'error: test failed, to rerun pass `--test {failures[0]}`', file=sys.stderr)
            else:
                print(f'error: {len(failures)} targets failed', file=sys.stderr)
                for name in failures:
                    print(f'    `--test {name}`', file=sys.stderr)
            return 101
        return code
    out = sys.stderr if stderr else sys.stdout
    if verbosity >= 2:
        for unit in units:
            print(unit.detail, file=out)
    elif verbosity == 1:
        print(''.join({'ok': '.', 'FAIL': 'F', 'ERROR': 'E', 's': 's', 'expected failure': 'x',
                       'unexpected success': 'u'}[u.status] for u in units), file=out)
    for status in ('ERROR', 'FAIL', 'unexpected success'):
        for unit in units:
            if unit.status == status and unit.traceback:
                print(unit.traceback, end='\n\n', file=out)
    footer, code = _unittest_footer(units)
    count = len(units)
    print(f'{_UNITTEST_RULE}\nRan {count} test{"" if count == 1 else "s"} in {elapsed:.3f}s\n\n{footer}', file=out)
    return code

_PLUGIN = '''
import json, os
from pathlib import Path

def pytest_collection_finish(session):
    if session.testsfailed:
        return
    path = Path(os.environ['ASCOUT_PYTEST_SELECTION'])
    by_root = json.loads(path.read_text())
    selected = [item.nodeid for item in session.items]
    if len(set(selected)) != len(selected):
        return
    limit = session.config.option.maxfail
    first = limit == 1
    root = str(session.config.rootpath)
    if by_root is None:
        if limit in (None, 0, 1):
            path.write_text(json.dumps({'selected': selected, 'first': first, 'root': root}))
        return
    if limit not in (None, 0, 1):
        return
    path.write_text(json.dumps({'selected': selected, 'first': first, 'root': root}))
    outcomes = by_root.get(root, {})
    remaining = []
    for item in session.items:
        if item.nodeid not in outcomes:
            remaining.append(item)
        elif first and outcomes[item.nodeid] == 'FAILED':
            break
    session.items[:] = remaining
'''

def _render(units, verbosity, deselected, elapsed, *, first=False, warnings=(), warning_count=0):
    statuses = {'PASSED': ('passed', '.'), 'FAILED': ('failed', 'F'), 'SKIPPED': ('skipped', 's'),
                'XFAIL': ('xfailed', 'x'), 'XPASS': ('xpassed', 'X')}
    if verbosity > 0:
        for i, unit in enumerate(units, 1):
            reason = f' ({unit.detail})' if unit.detail and unit.status not in ('PASSED', 'FAILED') else ''
            print(f'{unit.nodeid} {unit.status}{reason} [{i * 100 // len(units):3d}%]')
    elif units and verbosity >= -1:
        print(''.join(statuses[u.status][1] for u in units) + ' [100%]')
    failed = [u for u in units if u.status == 'FAILED']
    if failed:
        print('=================================== FAILURES ===================================')
        for u in failed:
            print(u.traceback)
        print('=========================== short test summary info ============================')
        for u in failed:
            print('FAILED ' + u.nodeid + (' - ' + u.detail if u.detail else ''))
    if warnings:
        print('\n'.join(warnings))
    if failed and first:
        print('!!!!!!!!!!!!!!!!!!!!!!!!!! stopping after 1 failures !!!!!!!!!!!!!!!!!!!!!!!!!!!')
    counts = Counter(statuses[u.status][0] for u in units)
    counts.update({'deselected': deselected, 'warning' if warning_count == 1 else 'warnings': warning_count})
    labels = ('failed', 'passed', 'skipped', 'xfailed', 'xpassed', 'deselected', 'warning', 'warnings')
    summary = ', '.join(f'{counts[label]} {label}' for label in labels if counts[label]) or 'no tests ran'
    if verbosity >= -1 or failed:
        print(f'{summary} in {elapsed:.2f}s')
    return 1 if failed else 0 if units else 5

def _warnings(output):
    lines = []
    for line in _ANSI.sub('', output).splitlines():
        section = _SECTION.fullmatch(line)
        if section and section[1] == 'warnings summary':
            lines.append(line)
        elif lines:
            if section or line.startswith('!!!') or _SUMMARY.fullmatch(line.strip('= ')):
                break
            lines.append(line)
    return lines

def _pytest_replay(config):
    start = time.monotonic()
    sources, specs, argv, verbosity, first = config
    outputs = _stdin(sources)
    with tempfile.TemporaryDirectory() as temp:
        plugin = '_ascout_pytest_selection'
        Path(temp, plugin + '.py').write_text(_PLUGIN, encoding='utf-8')
        state = Path(temp, 'selection.json')
        env = dict(os.environ, ASCOUT_PYTEST_SELECTION=str(state))
        env['PYTHONPATH'] = os.pathsep.join(filter(None, (temp, env.get('PYTHONPATH'))))
        groups = {}
        for source, spec, output in zip(sources, specs, outputs):
            if not spec or output is None:
                continue
            root, candidate_argv, exact = spec
            code = source[0]
            counts, units = _report(output, code)
            if exact and units is not None:
                sys.exit(_render(units, verbosity, counts['deselected'], time.monotonic() - start, first=first,
                                 warnings=_warnings(output), warning_count=counts['warning'] + counts['warnings']))
            if candidate_argv:
                state.write_text('null', encoding='utf-8')
                collect = subprocess.run((*candidate_argv, '--collect-only', '-p', plugin), stdin=subprocess.DEVNULL,
                                         stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, env=env)
                selection = json.loads(state.read_text(encoding='utf-8'))
                if not collect.returncode and isinstance(selection, dict) and (not root or root == selection['root']):
                    root = selection['root']
                    if units is None:
                        units = _report(output, code, selection['selected'], selection['first'])[1]
                else:
                    units = None
            if units:
                groups.setdefault(root, []).append(units)
        by_root = {root: _merge_units(group) for root, group in groups.items()}
        if not any(by_root.values()):
            sys.exit(subprocess.run(argv, stdin=subprocess.DEVNULL).returncode)
        state.write_text(json.dumps({root: {node: u.status for node, u in units.items()}
                                     for root, units in by_root.items()}), encoding='utf-8')
        process = subprocess.run((*argv, '-p', plugin, '-v', *('-v',) * max(0, -verbosity)),
                                 stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                                 stderr=subprocess.STDOUT, text=True, errors='replace', env=env)
        selection = json.loads(state.read_text(encoding='utf-8'))
    report = _report(process.stdout, process.returncode)
    if not isinstance(selection, dict) or report is None or report[1] is None:
        # Never rerun a remainder after executing it. Preserve native diagnostics
        # and error status if it did not produce an attributable result.
        print(process.stdout, end='')
        sys.exit(process.returncode)
    counts, fresh = report
    first = selection['first']
    outcomes = by_root.get(selection['root'], {})
    outcomes.update((u.nodeid, u) for u in fresh)
    combined = []
    for node in selection['selected']:
        if node not in outcomes:
            break
        unit = outcomes[node]
        combined.append(unit)
        if first and unit.status == 'FAILED':
            break
    # A source's aggregate warning count cannot be attributed to a subset of its tests.
    sys.exit(_render(combined, verbosity, counts['deselected'], time.monotonic() - start, first=first,
                     warnings=_warnings(process.stdout), warning_count=counts['warning'] + counts['warnings']))


def _runner_replay(config):
    sources, candidates, argv, base, flag, equals, required, allowed, verbosity, rule = config
    cwd = os.getcwd()
    groups = []
    for i, (source, targets, output) in enumerate(zip(sources, candidates, _stdin(sources))):
        if output is not None and (report := _parse_runner_report(rule, cwd, targets, output, source[0])):
            groups.append((i, targets, *report))
    selected = _report_selection(groups, [item for item in required if item[0] in allowed], rule[2])
    if not selected:
        os.execvp(argv[0], argv)
    remaining = [(key, arg) for key, arg in required if key not in selected]
    used = {i for i, _ in selected.values()}
    elapsed = sum(duration for i, _, _, duration in groups if i in used)
    if remaining:
        args = [word for _, arg in remaining for word in
                ((arg,) if not flag else (f'{flag}={arg}',) if equals else (flag, arg))]
        process = subprocess.run((*base, *args), stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                                 stderr=subprocess.STDOUT, text=True, errors='replace')
        if posixpath.basename(base[0]) == 'timeout' and process.returncode >= 124:
            sys.stdout.write(process.stdout)
            sys.exit(process.returncode)
        fresh = _parse_runner_report(rule, cwd, [key for key, _ in remaining], process.stdout, process.returncode)
        if fresh is None:
            reused = tuple(u for _, rows in selected.values() for u in rows.values())
            (sys.stderr if rule[4] else sys.stdout).write(process.stdout)
            code = process.returncode if process.returncode >= 0 else 128 - process.returncode
            if rule[0] in ('rows', 'pylint'):
                sys.exit(max(1, code) | _unit_code(reused, rule[0] == 'pylint' and rule[1]))
            sys.exit(code or _render_runner_report(rule, verbosity, reused, elapsed))
        units, duration = fresh
        elapsed += duration
        for key, _ in remaining:
            selected[key] = None, {node: u for node, u in units.items() if _selector_covers(key, node, rule[2])}
    ordered = tuple(u for key, _ in required for u in selected[key][1].values())
    sys.exit(_render_runner_report(rule, verbosity, ordered, elapsed))
