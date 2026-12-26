#!/usr/bin/env python3
"""Offline timings and authority pytest hit rates; never runs recorded commands.

Use --state for another worktree's policy-loop state directory, --run-root for
locally mirrored run directories, and --checkout INSTANCE=PATH for a matching
historical checkout. Rates exclude records without checkout/file evidence.
"""

import argparse
import json
import posixpath
import re
import statistics
import sys
from collections import Counter
from pathlib import Path, PurePosixPath
from time import perf_counter

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / 'policy_lib'))

from ascout_policy.repo_test_index import RepoTestIndex
from ascout_policy.verification import normalize_verification_command


ANSI = re.compile(r'\x1b\[[0-?]*[ -/]*[@-~]')
PYTEST_RESULT = re.compile(r'^\s*(?:[=]+\s*)?\d+ (?:passed|failed|skipped|xfailed|xpassed)\b', re.M)
PYTEST_FILE = re.compile(
    r'^(?:(?:FAILED|PASSED|SKIPPED|XFAIL|XPASS)\s+([^\s]+\.py)::|'
    r'([^\s]+\.py)(?:::[^\s]+\s+(?:PASSED|FAILED|SKIPPED|XFAIL|XPASS)\b|\s+[.FsxX]+(?:\s|$)))', re.M)


def relative(path, workspace, cwd=None):
    path = PurePosixPath(posixpath.normpath((cwd or workspace) / path))
    if not path.is_relative_to(workspace) or '..' in path.parts:
        return None
    return path.relative_to(workspace).as_posix()


def pytest_files(command, result, workspace):
    directories = []
    signature = normalize_verification_command(command, directories=directories)
    if not signature or PurePosixPath(signature[0]).name not in {'pytest', 'py.test'}:
        return set()
    cwd = workspace
    for directory in directories:
        cwd /= directory
    text = ANSI.sub('', '\n'.join(part.get('text', '') for part in result.get('content', [])
                                 if isinstance(part.get('text'), str)))
    targets = signature[2]
    if isinstance(targets, tuple):  # Explicit environment in the command.
        targets = targets[0]
    files = {a or b for a, b in PYTEST_FILE.findall(text)}
    if isinstance(targets, frozenset) and PYTEST_RESULT.search(text):
        # A nonempty run with exactly one explicit file selector identifies the
        # file even when quiet output omits its path. Never expand directories.
        selected = {target.split('::', 1)[0] for target in targets}
        if len(selected) == 1 and (target := next(iter(selected))).endswith('.py'):
            if not any(char in target for char in '*?[]'):
                files.add(target)
    return {path for file in files if (path := relative(file, workspace, cwd)) is not None}


def samples(events):
    workspace = None
    authority = 'authority'
    pending = {}
    edited = {}
    with events.open(encoding='utf-8') as stream:
        for number, line in enumerate(stream):
            try:
                event = json.loads(line)
            except json.JSONDecodeError:
                continue
            message = event.get('message')
            observation = event.get('observation') or {}
            branch = event.get('branch_id') or observation.get('branch_id')
            if message == 'run_metadata' and event.get('workspace_path'):
                workspace = PurePosixPath(event['workspace_path'])
            if observation.get('event') == 'authority_changed' and branch:
                authority = branch
                # Do not attribute edits on the old authority to the new one.
                edited.clear()
                pending.clear()
            if workspace is None or branch != authority:
                continue
            key = (branch, event.get('action_id'))
            if message == 'action_started' and event.get('action_kind') == 'tool_execution':
                args = event.get('arguments') or {}
                command = args.get('command') if event.get('name') == 'bash' else None
                edit_path = args.get('path') if event.get('name') in {'edit', 'write'} else None
                pending[key] = (edit_path, command, dict(edited) if command and 'pytest' in command else {})
            elif message == 'action_finished' and key in pending:
                edit_path, command, preceding = pending.pop(key)
                if preceding and (observed := pytest_files(command, event.get('result') or {}, workspace)):
                    yield set(preceding), observed
                    for path, version in preceding.items():
                        if edited.get(path) == version:
                            del edited[path]
                    # A verification tool's own cache/temp writes are not edits.
                    continue
                if event.get('status') != 'succeeded' or command and 'pytest' in command:
                    continue
                writes = ((event.get('evidence') or {}).get('action_writes') or {}).get('paths') or []
                for raw in (*writes, edit_path):
                    path = relative(raw, workspace) if raw else None
                    if not path or not path.endswith('.py'):
                        continue
                    file = PurePosixPath(path)
                    if (file.name == 'tests.py' or file.name.startswith('test_') or file.name.endswith('_test.py')
                            or any(part.startswith('.') for part in file.parts)):
                        continue
                    edited[path] = number


def run_sources(state, mirrors):
    corpus = state / 'corpus.json'
    rows = {}
    if corpus.is_file():
        rows.update((row['run_id'], row) for row in json.loads(corpus.read_text())['runs'])
    for metrics in sorted((state / 'live').rglob('metrics.json')):
        try:
            row = json.loads(metrics.read_text())
        except (OSError, ValueError):
            continue
        if run_id := row.get('run_id'):
            rows[run_id] = {**row, **rows.get(run_id, {}), 'live': metrics.parent}
    for run_id, row in rows.items():
        candidates = [*mirrors, state / 'live']
        paths = [root / run_id / 'events.jsonl' for root in candidates]
        if row.get('live'):
            paths.append(row['live'] / 'events.jsonl')
        if row.get('run_dir'):
            paths.append(Path(row['run_dir']) / 'events.jsonl')
        yield row.get('instance') or '(unknown)', next((p for p in paths if p.is_file()), None)


def measure(root, path, repeats):
    cold = []
    for _ in range(repeats):
        start = perf_counter()
        index = RepoTestIndex.build(root)
        cold.append((perf_counter() - start) * 1000)
    path = path or next(iter(sorted(index.test_files)), None)
    print(f'{root}: cold build median {statistics.median(cold):.2f} ms, {len(index.test_files)} tests')
    if path is None:
        print('  update: N/A (pass --update-path for a Python source file)')
        return
    file = (index.root / path).resolve()
    if not file.is_relative_to(index.root) or not file.is_file() or file.suffix != '.py':
        raise ValueError(f'not a Python file in {root}: {path}')
    elapsed = []
    for _ in range(repeats):
        # Drop then restore one indexed file, exercising AST and edge insertion
        # without writing or changing the user's checkout.
        index.update(deleted_paths=[path])
        start = perf_counter()
        index.update(changed_paths=[path])
        elapsed.append((perf_counter() - start) * 1000)
    print(f'  single-file reindex median {statistics.median(elapsed):.3f} ms ({path}, n={repeats})')


def evaluate(state, mirrors, checkouts, max_depth):
    coverage, missing, hits = Counter(), Counter(), Counter()
    indices = {}
    for instance, events in run_sources(state, mirrors):
        coverage['runs'] += 1
        if events is None:
            continue
        coverage['readable_events'] += 1
        for changed, expected in samples(events):
            coverage['observed_pairs'] += 1
            # Runner workspaces are commonly reused at the same remote path;
            # only explicitly mapped historical checkouts can be scored safely.
            root = checkouts.get(instance)
            if root is None:
                missing[instance] += 1
                continue
            if any(not (root / p).is_file() for p in changed | expected):
                coverage['checkout_path_mismatch'] += 1
                continue
            if root not in indices:
                indices[root] = RepoTestIndex.build(root)
            coverage['scored'] += 1
            ranked = indices[root].affected_tests(changed, max_depth=max_depth)
            for k in (1, 3, 5, None):
                hits[k] += any(test.path in expected for test in ranked[:k])
    print(f'{state}: {coverage["runs"]} runs, {coverage["readable_events"]} readable event logs, '
          f'{coverage["observed_pairs"]} edit → observed pytest file pairs')
    if missing:
        print('  excluded without matching checkout: ' + ', '.join(f'{name}={n}' for name, n in sorted(missing.items())))
    print(f'  scored {coverage["scored"]}; checkout path mismatches {coverage["checkout_path_mismatch"]}')
    for label, k in (('Top-1', 1), ('Top-3', 3), ('Top-5', 5), ('All candidates', None)):
        n = coverage['scored']
        print(f'  {label}: ' + (f'{hits[k] / n:.1%} ({hits[k]}/{n})' if n else 'N/A (no scorable pairs)'))


def main():
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument('--repo', action='append', type=Path, help='checkout to time; repeatable (default: this repo)')
    cli.add_argument('--update-path', help='relative Python file for the incremental timing')
    cli.add_argument('--state', type=Path, default=ROOT / 'tools/policy-loop/.state')
    cli.add_argument('--run-root', action='append', default=[], type=Path, help='local mirror containing run-id directories')
    cli.add_argument('--checkout', action='append', default=[], metavar='INSTANCE=PATH')
    cli.add_argument('--repeats', type=int, default=5)
    cli.add_argument('--max-depth', type=int, default=4)
    args = cli.parse_args()
    if args.repeats < 1 or args.max_depth < 0:
        cli.error('--repeats must be positive and --max-depth nonnegative')
    checkouts = {}
    for mapping in args.checkout:
        instance, sep, path = mapping.partition('=')
        if not instance or not sep or not path or not Path(path).is_dir():
            cli.error(f'expected INSTANCE=PATH pointing to an existing checkout: {mapping}')
        checkouts[instance] = Path(path).resolve()
    for root in args.repo or [ROOT]:
        measure(root, args.update_path, args.repeats)
    evaluate(args.state, args.run_root, checkouts, args.max_depth)


if __name__ == '__main__':
    main()
