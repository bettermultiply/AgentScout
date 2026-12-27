#!/usr/bin/env python3
"""Summarize a recording directory in place. Never execute recorded commands."""

import argparse
from collections import Counter
import json
import os
from pathlib import Path
import re
import shlex

if __package__:
    from .benchmark_verification_matcher import Action, Score, _covers, _parse, _ready_candidates
else:
    from benchmark_verification_matcher import Action, Score, _covers, _parse, _ready_candidates
from ascout_policy.shell_split import split_pipeline_stages
from ascout_policy.verification import _stage_words, has_verification_stage, is_inline_python_verification


DIRECT = {'pytest', 'py.test', 'unittest', 'pylint', 'flake8', 'mypy', 'tox', 'nox', 'ruff', 'eslint',
          'pyright', 'shellcheck', 'tsc', 'jest', 'vitest', 'nosetests', 'rspec', 'phpunit', 'bandit',
          'black', 'isort'}
TASK = re.compile(r'(?:^|[:-])(?:tests?|lint|check|typecheck|verify|fmt)(?:$|[:-])')
SCRIPT = re.compile(r'(?:^|[/_.-])(?:tests?|lint|check|verify|repro(?:duce|ducer)?|smoke)(?:$|[/_.-])')


def check(command):
    if is_inline_python_verification(command):
        return 'inline Python verification', 0
    stages = split_pipeline_stages(command) or [command]
    for i, stage in enumerate(stages):
        w = _stage_words(stage)
        if not w:
            continue
        exe = os.path.basename(w[0])
        if any(x in w for x in ('--help', '--version', '--collect-only', '--co')):
            continue
        if exe in ('uv', 'poetry', 'pipenv') and len(w) > 2 and w[1] == 'run':
            nested = check(shlex.join(w[2:]))
            if nested:
                return nested[0], i
        if exe in DIRECT and (exe not in {'black', 'isort'} or '--check' in w or '--check-only' in w):
            return 'pytest' if exe == 'py.test' else exe, i
        if re.fullmatch(r'python(?:[23](?:\.\d+)?)?', exe) and len(w) > 1:
            if w[1:2] == ['-m'] and len(w) > 2 and w[2] in DIRECT | {'compileall', 'py_compile'}:
                return w[2], i
            if w[1].endswith('.py') and SCRIPT.search(w[1]):
                return 'custom test/check', i
            if w[1] in {'-c', '-'} and ('assert ' in stage or has_verification_stage(stage)):
                return 'inline Python verification', i
        if exe in {'cargo', 'go', 'dotnet', 'swift', 'dart', 'zig'} and len(w) > 1 and w[1] in {
                'test', 'check', 'clippy', 'vet', 'nextest', 'analyze'}:
            return ' '.join((exe, w[1])), i
        if exe in {'make', 'cmake', 'ctest', 'npm', 'pnpm', 'yarn', 'bun', 'gradle', 'gradlew', 'mvn', 'bazel', 'just', 'task'}:
            if exe == 'ctest' or any(TASK.search(x) or x in {'verify', 'checkstyle:check'} for x in w[1:] if not x.startswith('-')):
                return exe, i
        if ((('/' in w[0] or exe.endswith('.sh')) and SCRIPT.search(w[0])) or
                (exe in {'sh', 'bash', 'node', 'ruby'} and len(w) > 1 and SCRIPT.search(w[1]))):
            return 'custom test/check', i
    return None


def scope(command, workspace):
    # Scope analysis can ignore extra presentation flags not supported for replay.
    command = re.sub(r'(?<=\s)(?:-s|-r[a-zA-Z]+|--tb=(?:no|native)|--showlocals)(?=\s|$)', '', command)
    return _parse(command, workspace)


def transition(a, b):
    if not a or not b:
        return 'unknown pytest scope'
    if a.cwd != b.cwd:
        return 'changed cwd'
    if _covers_scope(a, b) and _covers_scope(b, a):
        return 'same selection'
    if _covers_scope(b, a):
        if not b.targets:
            return 'narrow → default suite'
        if len(b.targets) == 1 and '::' not in b.targets[0]:
            if not b.targets[0].endswith('.py'):
                return 'narrow → directory'
            if len(a.targets) == 1 and '::' in a.targets[0]:
                return 'node → file'
        return 'narrow → broader selection'
    if _covers_scope(a, b):
        return 'narrowed'
    if any(_covers(x, y) or _covers(y, x) for x in a.targets or ('.',) for y in b.targets or ('.',)):
        return 'overlap or changed filters'
    return 'unrelated paths'


def _covers_scope(a, b):
    return ((not a.keyword or a.keyword == b.keyword) and (not a.markers or a.markers == b.markers)
            and set(a.ignores) <= set(b.ignores)
            and (not a.targets or bool(b.targets) and all(any(_covers(x, y) for x in a.targets) for y in b.targets)))


def analyze(root):
    totals, distribution, conversions = Counter(), Counter(), Counter()
    samples, score = {}, Score()
    for path in sorted(root.rglob('events.jsonl')):
        totals['recordings'] += 1
        requests, started = {}, {}
        history, authority = [], []
        current_authority, run_workspace = 'authority', None
        for line in path.open(encoding='utf-8', errors='replace'):
            # Skip bulky model/action payloads unrelated to completed shell executions.
            relevant = ('"tool_execution"' in line or '"run_metadata"' in line or '"authority_changed"' in line)
            if not relevant:
                continue
            try:
                row = json.loads(line)
            except json.JSONDecodeError:
                totals['malformed_event_lines'] += 1
                continue
            if row.get('message') == 'run_metadata':
                run_workspace = row.get('workspace_path')
            observation = row.get('observation') or {}
            if observation.get('event') == 'authority_changed':
                current_authority = row.get('branch_id') or observation.get('branch_id') or current_authority
            if row.get('action_kind') != 'tool_execution':
                continue
            key = row.get('branch_id'), row.get('action_id')
            message = row.get('message')
            if message == 'before_action_request' and row.get('name') == 'bash':
                requests[key] = row.get('workspace')
            elif message == 'action_started' and row.get('name') == 'bash':
                command = (row.get('arguments') or {}).get('command')
                on_authority = key[0] == current_authority
                workspace = row.get('workspace') or requests.pop(key, None) or (run_workspace if on_authority else None)
                if isinstance(command, str):
                    started[key] = command, workspace, row.get('timestamp_ms', 0), on_authority
            elif message == 'action_finished' and key in started:
                command, workspace, start, on_authority = started.pop(key)
                result = row.get('result') or {}
                if row.get('status') not in {'succeeded', 'failed'} or not isinstance(result, dict):
                    continue
                totals['completed_bash'] += 1
                details = result.get('details') or {}
                stages = details.get('subcommands') or [{'command': command, 'exit_code': result.get('exit_code', details.get('exitCode'))}]
                found = False
                for stage in stages:
                    text = stage.get('command')
                    code = stage.get('exit_code')
                    if not isinstance(text, str) or not isinstance(code, int) or not (detected := check(text)):
                        continue
                    kind, index = detected
                    status = stage.get('pipestatus') or ()
                    code = status[index] if index < len(status) else code
                    if code in (126, 127):
                        continue
                    found = True
                    distribution[kind] += 1
                    safe = re.match(r'[\w ./:-]+', text.strip().split(' 2>&1', 1)[0])
                    if safe and kind != 'inline Python verification':
                        samples.setdefault(kind, safe[0].strip()[:100])
                    if on_authority:
                        authority.append((start, workspace, kind, code, scope(text, workspace or '/workspace') if kind == 'pytest' else None))
                if found:
                    totals['verification_actions'] += 1
                    if workspace:
                        history.append(Action(command, workspace, start, row.get('timestamp_ms', start),
                                              'authority' if on_authority else 'speculation', result))
                    else:
                        totals['verification_actions_missing_workspace'] += 1
        totals['recordings_with_authority_verification'] += bool(authority)
        totals['recordings_with_authority_pytest'] += any(a[2] == 'pytest' for a in authority)
        authority.sort(key=lambda a: a[0])
        eligible = larger = False
        for a, b in zip(authority, authority[1:]):
            if a[2:4] != ('pytest', 0):
                continue
            eligible = True
            label = ('switched framework/check' if b[2] != 'pytest' else
                     'changed workspace' if a[1] != b[1] else transition(a[4], b[4]))
            conversions[label] += 1
            larger |= label.startswith(('narrow →', 'node →'))
        totals['recordings_with_adjacent_after_pass'] += eligible
        totals['recordings_with_expansion'] += larger
        for target, candidates in _ready_candidates(history):
            if target.branch == 'authority':
                score.add_authority(target, candidates)
        # Keep the legacy pair breakdown for transition diagnostics only.
        for target in history:
            if target.branch != 'authority':
                continue
            for previous in history:
                if previous is not target and previous.end <= target.start and previous.workspace == target.workspace:
                    score.add((str(path.parent), target.start), previous.command, target, previous.cache())
    results = score.report()
    results.pop('new_examples')
    return {'totals': totals, 'verification': dict(distribution.most_common()),
            'examples': {k: samples[k] for k, _ in distribution.most_common(15) if k in samples},
            'after_pass': conversions, 'matcher': results}


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('root', type=Path)
    print(json.dumps(analyze(parser.parse_args().root), ensure_ascii=False, separators=(',', ':')))
