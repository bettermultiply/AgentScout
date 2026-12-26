#!/usr/bin/env python3
"""Score recorded verification pairs without executing tests or calling models.

Observed pairs are structural opportunities, not proof of identical snapshots.
Predictions are scored separately because a prediction is not a completed run.
"""

import argparse
from collections import Counter
from dataclasses import dataclass
from functools import lru_cache
import json
from pathlib import Path
import sys

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / 'policy_lib'))
from ascout_policy.verification import has_verification_stage, match_verification_calls
from ascout_policy.verification_matcher import CachedRun, DEFAULT_REGISTRY, _covers, _parse, _report, _same, _subset


@dataclass
class Action:
    command: str
    workspace: str
    start: int
    end: int
    branch: str
    result: dict

    def cache(self):
        result = self.result
        details = result.get('details') or {}
        fragments = result.get('content') or []
        code = result.get('exit_code', details.get('exitCode'))
        if code is None or not fragments or any(not isinstance(c.get('text'), str) for c in fragments):
            return None
        return CachedRun(self.command, '\n'.join(c['text'] for c in fragments), code,
                         bool(details.get('truncated') or details.get('truncation') or result.get('truncated')))

    @property
    def duration(self):
        return max(0, self.end - self.start) / 1000


def load(path):
    return json.loads(path.read_text(encoding='utf-8'))


@lru_cache(maxsize=None)
def actions(path):
    """Join adapter requests, execution starts, and completions by branch and action ID."""
    pending = {}
    result = []
    for line in path.open(encoding='utf-8'):
        row = json.loads(line)
        if row.get('action_kind') != 'tool_execution':
            continue
        key = (row.get('branch_id'), row.get('action_id'))
        message = row.get('message')
        if message in ('before_action_request', 'action_started') and row.get('name') == 'bash':
            if command := (row.get('arguments') or {}).get('command'):
                if has_verification_stage(command):
                    prior = pending.get(key)
                    workspace = row.get('workspace') or (prior[1] if prior else None)
                    pending[key] = command, workspace, row.get('timestamp_ms', 0), message == 'action_started'
        elif message == 'action_finished' and key in pending:
            command, workspace, start, started = pending.pop(key)
            if started and workspace and isinstance(row.get('result'), dict):
                result.append(Action(command, workspace, start, row.get('timestamp_ms', start), key[0], row['result']))
    return result


@lru_cache(maxsize=None)
def baseline(candidate, authority, workspace):
    def call(command):
        return {'name': 'bash', 'arguments': {'command': command}}
    return match_verification_calls([call(candidate)], [call(authority)], workspace=workspace)['matched']


@lru_cache(maxsize=8192)
def structure(candidate, authority, workspace):
    """Return nonverbose and hypothetical -v opportunities, not proven hits.

    Shared paths can contain disjoint -k/-m selections. Only actual collection
    and output can prove reused items; no fabricated verbose output is used.
    """
    a, b = _parse(candidate, workspace), _parse(authority, workspace)
    if not a or not b or a.suffix.strip() not in {'', '2>&1'}:
        return False, False
    if (a.cwd, a.runner, a.options) != (b.cwd, b.runner, b.options):
        return False, False
    if _same(a, b):
        return True, True
    overlap = any(
        not any(_covers(ignored, child) for ignored in (*a.ignores, *b.ignores))
        for left in a.targets or ('.',) for right in b.targets or ('.',)
        for parent, child in ((left, right), (right, left))
        if _covers(parent, child)
    )
    return overlap and _subset(a, b), overlap


class Score:
    def __init__(self):
        self.counts = Counter(dict.fromkeys(('pairs', 'authority', 'authority_with_candidates', 'literal', 'before', 'before_on_recorded_output',
                                             'after', 'missing_candidate_output', 'unmeasurable_collection_plans',
                                             'structure_without_v', 'structure_with_v', 'structure_without_v_only_new',
                                             'structure_with_v_only_new', 'multi_source', 'old_authority', 'new_single_authority', 'new_multi_authority',
                                             'real_output_authority', 'hypothetical_v_authority'), 0))
        self.categories = Counter()
        self.examples = []
        self.saved = {'literal': {}, 'before': {}, 'after': {}}

    def add_authority(self, target, candidates):
        self.counts['authority'] += 1
        if not candidates:
            return
        self.counts['authority_with_candidates'] += 1
        old = any(baseline(candidate.command, target.command, target.workspace) for candidate in candidates)
        single = any(DEFAULT_REGISTRY.match(candidate.cache(), target.command, target.workspace) is not None
                     for candidate in candidates if candidate.cache() is not None)
        hypothetical = any(structure(candidate.command, target.command, target.workspace)[1] for candidate in candidates)
        if old:
            self.counts['old_authority'] += 1
        if single:
            self.counts['new_single_authority'] += 1
            self.counts['real_output_authority'] += 1
        if hypothetical:
            self.counts['hypothetical_v_authority'] += 1
        if len(candidates) > 1:
            self.counts['multi_source'] += 1
            cached = tuple(candidate.cache() for candidate in candidates if candidate.cache() is not None)
            if cached and DEFAULT_REGISTRY.match(cached, target.command, target.workspace) is not None:
                self.counts['new_multi_authority'] += 1
        for candidate in candidates:
            self.add((target.branch, target.start, candidate.start), candidate.command, target, candidate.cache())
        return

    def add(self, key, command, target, cached):
        self.counts['pairs'] += 1
        literal = command == target.command
        old = baseline(command, target.command, target.workspace)
        for strategy, hit in zip(('structure_without_v', 'structure_with_v'),
                                 structure(command, target.command, target.workspace)):
            self.counts[strategy] += int(hit)
            self.counts[strategy + '_only_new'] += int(hit and not old)
        for strategy, hit in [('literal', literal), ('before', old)]:
            if hit:
                self.counts[strategy] += 1
                self.saved[strategy][key] = target.duration
        if cached is None:
            self.counts['missing_candidate_output'] += 1
            return
        if old:
            self.counts['before_on_recorded_output'] += 1
        plan = DEFAULT_REGISTRY.match(cached, target.command, target.workspace)
        if plan is None:
            return
        fraction = 1.0
        if plan.needs_collection and not plan.units:
            self.counts['unmeasurable_collection_plans'] += 1
            return
        if plan.needs_collection:
            # An admitted replay plan can resolve to zero reused units. Only
            # count a measured historical hit if both recordings identify units.
            other = target.cache()
            parsed = _report(other.output_text, other.exit_code) if other and not other.truncated else None
            if not parsed or not parsed[1]:
                self.counts['unmeasurable_collection_plans'] += 1
                return
            shared = {(u.nodeid, u.status) for u in plan.units} & {(u.nodeid, u.status) for u in parsed[1]}
            fraction = len(shared) / len(parsed[1])
            if not fraction:
                return
        self.counts['after'] += 1
        self.categories[plan.category] += 1
        self.saved['after'][key] = max(self.saved['after'].get(key, 0), target.duration * fraction)
        if not old and len(self.examples) < 5:
            self.examples.append({'run': key[0], 'candidate': command, 'authority': target.command,
                                  'category': plan.category, 'reused_unit_fraction': fraction})

    def report(self):
        n = self.counts['authority'] or self.counts['pairs']
        with_candidates = self.counts['authority_with_candidates']
        rates = {k: self.counts[k] / n if n else None for k in
                 ('literal', 'before', 'after', 'structure_without_v', 'structure_with_v')}
        rates['with_candidates'] = with_candidates / n if n else None
        rates['authority_matchers'] = {k: {'all': self.counts[k] / n if n else None,
                                           'with_candidates': self.counts[k] / with_candidates if with_candidates else None}
                                      for k in ('old_authority', 'new_single_authority', 'new_multi_authority',
                                                'real_output_authority', 'hypothetical_v_authority')}
        return {'counts': dict(self.counts), 'hit_rates': rates,
                'authority_rates': {k: {'all': self.counts[k] / n if n else None,
                                        'with_candidates': self.counts[k] / with_candidates if with_candidates else None}
                                   for k in ('literal', 'before', 'after', 'structure_without_v', 'structure_with_v')},
                'after_categories': {k: {'hits': self.categories[k], 'share_of_pairs': self.categories[k] / n if n else None}
                                     for k in ('exact', '-k downward', '--ignore diff', 'dir-minus-file', 'failure partial reuse', 'overlap')},
                'optimistic_unique_target_seconds': {k: round(sum(v.values()), 3) for k, v in self.saved.items()},
                'new_examples': self.examples}


def _writes(result, workspace):
    evidence = result.get('evidence') or {}
    record = evidence.get('action_writes') or result.get('action_writes') or {}
    paths = record.get('paths') or []
    root = workspace.rstrip('/') + '/'
    return bool(record.get('truncated')) or any(path == workspace or path.startswith(root) for path in paths)


def _ready_candidates(history):
    """Yield authority checks paired with completed candidate checks in the current edit cycle."""
    candidates = []
    for action in sorted(history, key=lambda item: item.start):
        if action.branch == 'authority' and action.cache() is not None:
            yield action, tuple(candidates)
            if _writes(action.result, action.workspace):
                candidates.clear()
        elif action.branch != 'authority' and action.cache() is not None:
            candidates.append(action)
            if _writes(action.result, action.workspace):
                candidates.clear()


def observed(rows, recordings):
    score = Score()
    missing = []
    for row in rows:
        run = row.get('run_id')
        if not run:
            missing.append(None)
            continue
        path = Path(row.get('run_dir') or '.') / 'events.jsonl'
        if not path.is_file():
            path = recordings / run / 'events.jsonl'
        if not path.is_file():
            missing.append(run)
            continue
        history = actions(path)
        for target, candidates in _ready_candidates(history):
            if target.branch == 'authority':
                score.add_authority(target, candidates)
        # Retain the pair score for prediction reports and compatibility.
        if not any(target.branch == 'authority' for target in history):
            continue
        for target in history:
            if target.branch != 'authority':
                continue
            for previous in history:
                if previous.end <= target.start and previous.workspace == target.workspace:
                    score.add((run, target.start), previous.command, target, previous.cache())
    return {'indexed': len(rows), 'readable': len(rows) - len(missing), 'missing_run_ids': missing, **score.report()}


def predictions(root, provider):
    score = Score()
    files = sorted(root.glob(f'{provider}_run-*.json'))
    for path in files:
        data = load(path)
        for a in data['actions']:
            if not a.get('workspace') or not a.get('command') or not has_verification_stage(a['command']):
                continue
            target = Action(a['command'], a['workspace'], a['start_ms'], a['end_ms'], 'authority', a['result'])
            for proposal in data['proposals']:
                if proposal['epoch'] != a['epoch'] or proposal['event_idx'] >= a['event_idx']:
                    continue
                command = proposal.get('command')
                if command and has_verification_stage(command):
                    # v4 recorded proposals but did not execute them. Do not
                    # fabricate candidate results from the authority's output.
                    score.add((a['run_id'], a['action_id']), command, target, None)
    return {'readable': len(files), **score.report()}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--state', type=Path, default=ROOT / 'tools/policy-loop/.state')
    parser.add_argument('--probe', type=Path, default=Path('/tmp/asc-cycle6/model_probe_v4'))
    parser.add_argument('--recordings', type=Path, default=Path('/tmp/asc-cycle6'),
                        help='fallback directory containing <run_id>/events.jsonl')
    args = parser.parse_args()
    corpus = args.state / 'corpus.json'
    rows = load(corpus)['runs'] if corpus.is_file() else []
    live = [load(entry / 'metrics.json') if (entry / 'metrics.json').is_file() else {}
            for entry in sorted((args.state / 'live').glob('policy-loop-*')) if entry.is_dir()]
    probe_runs = [{'run_id': path.stem.removeprefix('offline_')} for path in sorted(args.probe.glob('offline_run-*.json'))]
    print(json.dumps({'state': str(args.state), 'corpus': observed(rows, args.recordings),
                      'live': observed(live, args.recordings),
                      'v4_observed': observed(probe_runs, args.recordings),
                      'v4_predictions': {provider: predictions(args.probe, provider) for provider in ('offline', 'deepseek', 'zai-coding-cn', 'audit')}}, indent=2))


if __name__ == '__main__':
    main()
