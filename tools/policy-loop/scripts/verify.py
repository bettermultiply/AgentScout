"""Replay historical policy evidence and probe later authority rounds offline."""
from collections import Counter, defaultdict
from concurrent.futures import ThreadPoolExecutor
from dataclasses import replace
from hashlib import sha256
import inspect
import json
from pathlib import Path
import re
import runpy
import subprocess
import sys
import tempfile
from time import perf_counter

import yaml

if __name__ == '__main__':
    sys.path.insert(0, str(Path(__file__).resolve().parent))
from corpus import HERE, ROOT, dump, intent, jsonl, load, settled_metrics

ENV = {'PATH': '/usr/bin:/bin', 'LANG': 'C.UTF-8'}
OFFLINE = ROOT/'src/control_plane/policy/offline.py'
METRICS = ('matched', 'covers_stmt', 'safe_handoff')


def reuse_pair(row):
    if not isinstance(row, dict):
        return None
    sources = row.get('sources') or []
    source = sources[0].get('action_id') if sources and isinstance(sources[0], dict) else row.get('source_action_id')
    target = row.get('target_action_id')
    return (source, target) if source and target else None


def collect(run, p, ap):
    from replay_policy.guards import is_scratch_write

    rules = {}
    disposed = defaultdict(list)
    removed = defaultdict(list)
    for r in jsonl(run/'policy_evidence/records.jsonl'):
        s = r.get('settlement', {})
        if s.get('decision') == 'match':
            rules[s['branch']] = s.get('rule')
        for c in s.get('candidates', []):
            rules[c['branch']] = c.get('rule')
        for row in dict(r.get('status', {}).get('answers', [])).get('final_disposition', []):
            kind = intent(row['intent'])
            if kind in ('Discard', 'Yield', 'Salvage'):
                disposed[row['branch_id']].append((r['at_ms'], r['record_id']))
            if isinstance(row['intent'], dict):
                data = next(iter(row['intent'].values()))
                if isinstance(data, dict):
                    for result in data.get('results', []) or []:
                        removed[row['branch_id']].append((r['at_ms'], result.get('id'), result.get('notification'), False))
                    for reuse in data.get('reuse', []) or []:
                        if isinstance(reuse, dict):
                            pair = reuse_pair(reuse)
                            if pair:
                                removed[row['branch_id']].append((r['at_ms'], pair[0], None, True))
    starts, forks = {}, {}
    tools, rounds, writes, transitions, all_tools = defaultdict(list), defaultdict(list), defaultdict(list), defaultdict(list), {}
    workspace = None
    for e in jsonl(run/'events.jsonl'):
        o = e.get('observation', {})
        branch = e.get('branch_id') or o.get('branch_id')
        aid = e.get('action_id')
        key = branch, aid
        event = e.get('message')
        if event == 'run_metadata':
            workspace = e.get('workspace_path')
        elif o.get('event') == 'branch_created' and branch in rules:
            forks[branch] = (o.get('parent_branch_id'), o.get('speculation_started_at_ms') or o['timestamp_ms'])
        elif o.get('event') == 'authority_changed' and o.get('previous_authority'):
            transitions[o['previous_authority']].append(o['timestamp_ms'])
        elif event == 'action_started' and aid:
            starts[key] = e
        elif event == 'action_finished' and key in starts:
            start = starts[key]
            at = e.get('timestamp_ms')
            began = start.get('timestamp_ms')
            if at is None or began is None:
                continue
            evidence = e.get('evidence') or {}
            result = e.get('result') or {}
            if e.get('action_kind') == 'model_inference':
                calls = evidence.get('tool_calls') or (result.get('tool_calls') if isinstance(result, dict) else None) or []
                rounds[branch].append((began, at, aid, calls))
            elif e.get('action_kind') == 'tool_execution':
                args = start.get('arguments') or {}
                name = start.get('name')
                recorded_writes = evidence.get('action_writes')
                known = isinstance(recorded_writes, dict)
                unsafe = name in ('edit', 'write') and not is_scratch_write(args.get('path') or '', workspace or '')
                if known:
                    paths = recorded_writes.get('paths') or []
                    unsafe |= recorded_writes.get('truncated', False) or any(
                        (not workspace or x.startswith(workspace.rstrip('/') + '/') or not x.startswith('/'))
                        and not is_scratch_write(x, workspace or '') for x in paths)
                else:
                    unsafe |= not p._no_write_intent(name, args)
                if unsafe:
                    writes[branch].append((began, at))
                record = ap.ToolRecord._from_raw(dict(action_id=aid, kind='tool_execution', tool_name=name, arguments=args,
                    status=e.get('status'), result=result, evidence=evidence, timestamp_ms=at, started_at_ms=began))
                tools[branch].append(record)
                all_tools[aid] = (branch, record)
    return rules, disposed, removed, forks, tools, rounds, writes, transitions, all_tools, workspace


def probe(run, p):
    ap = p.ap
    rules, disposed, removed, forks, tools, rounds, writes, transitions, all_tools, workspace = collect(run, p, ap)
    has_safe_cover = 'require_non_mutating' in inspect.signature(p.covers_verification_statement).parameters
    counts = Counter(dict.fromkeys((*METRICS, 'missed_window_verifications'), 0))
    hits = {k:[] for k in METRICS}
    for branch, rule in rules.items():
        if rule != 'test_ahead' or branch not in forks or not disposed[branch]:
            continue
        counts['recorded_test_ahead_branches'] += 1
        parent, forked = forks[branch]
        validity = p._candidate_verification(tools[branch], ())
        if not validity or not validity[0] or not workspace or writes[branch]:
            continue
        tool, cmd = validity[:2]  # Newer policies also return shell arguments.
        end = next(((at, ref) for at, ref in sorted(disposed[branch]) if at >= tool.timestamp_ms), None)
        if end is None:
            continue
        counts['completed_verifications'] += 1
        cutoff = min([began for began, finished in writes[parent] if finished >= forked] +
                     [ts for ts in transitions[parent] if ts >= forked], default=float('inf'))
        if any(t <= end[0] and aid == tool.action_id for t,aid,_,_ in removed[branch]):
            counts['already_delivered'] += 1
            continue
        covered = False
        for began, at, model_id, calls in rounds[parent]:
            if not (end[0] < began <= at < cutoff) or not calls:
                continue
            counts['later_rounds_examined'] += 1
            # Eligible for whole-command reuse only at the counterfactual live reuse boundary.
            authority = ap.CandidateFacts._from_raw({'status':'succeeded','tool_calls':calls})
            fresh = ap.ActionFreshness._from_raw({})
            suffix = ap.AuthoritySuffix._from_raw({'completed_actions':[{'kind':'model_inference','result':{'tool_calls':calls}}]})
            # Preserve any recorded prior handoffs of equivalent verification from sibling branches.
            obs = []
            for other, deliveries in removed.items():
                if forks.get(other, (None,))[0] != parent:
                    continue
                for ts, aid, notification, _ in deliveries:
                    src = all_tools.get(aid)
                    if ts < at and notification and src:
                        action = src[1]
                        obs.append(replace(action, source_branch_id=other, notification=notification))
            live = ap.CandidateFacts._from_raw({'yielded':True,'tool_reuse_eligible':True,'branch':{'status':'finished'}})
            held = ap.CandidateFacts._from_raw({'yielded':True,'branch':{'status':'finished'}})
            match = p.match(authority,suffix,live,[tool],fresh,workspace,(),obs)
            handoff = p.match(authority,suffix,held,[tool],fresh,workspace,(),obs)
            targets = [call.get('id') for call in calls if (call.get('name') or call.get('tool_name')) == 'bash'
                       and isinstance(command := (call.get('arguments') or {}).get('command'), str)
                       and (p.covers_verification_statement(cmd, command, workspace, require_non_mutating=True)
                            if has_safe_cover
                            else p.covers_verification_statement(cmd, command, workspace))]
            details = {'branch_id':branch, 'action_id':tool.action_id, 'model_action_id':model_id, 'disposition_record_id':end[1]}
            matches = [x.target_action_id for x in match.reusable_tools or ()]
            covered |= bool(matches or targets)
            for metric, ids in [('matched', matches),
                                ('covers_stmt', targets),
                                ('safe_handoff', [None] if handoff.details and handoff.details.get('fresh_verification') and handoff.salvageable_results else [])]:
                for target in ids:
                    hits[metric].append({**details, 'target_action_id':target})
        counts['missed_window_verifications'] += not covered
    counts.update({metric:len(rows) for metric,rows in hits.items()})
    covered_targets = {x['target_action_id'] for key in ('matched', 'covers_stmt') for x in hits[key]}
    counts['recorded_covered_tool_seconds'] = sum(
        (max(0, all_tools[aid][1].timestamp_ms - all_tools[aid][1].started_at_ms)/1000
         for aid in covered_targets & all_tools.keys() if all_tools[aid][1].started_at_ms is not None), 0.0)
    counts['estimated_time_saved_seconds'] = counts['recorded_covered_tool_seconds']
    counts['covered_targets_with_recorded_duration'] = sum(
        all_tools[aid][1].started_at_ms is not None for aid in covered_targets & all_tools.keys())
    return {'counts':counts, 'hits':hits}


POLICY_PATTERN = r'[A-Za-z0-9][A-Za-z0-9_.-]*(?:/[A-Za-z0-9][A-Za-z0-9_.-]*)?'


def stage(rev, dest, model, policy='coding'):
    if not re.fullmatch(POLICY_PATTERN, policy):
        raise ValueError(f'invalid policy name: {policy!r}')
    group, _, variant = policy.partition('/')
    prefix = f'assets/policy/{group}'
    yaml_name = f'{variant}.yaml' if variant else 'policy.yaml'
    lib = 'policy_lib/ascout_policy'

    def git(*args):
        return subprocess.check_output(['git', '-C', str(ROOT), *args], env=ENV, text=True)

    def source(path):
        if rev != 'WORKTREE':
            return git('show', f'{rev}:{path}')
        file = (ROOT/path).resolve()
        if not file.is_relative_to(ROOT):
            raise ValueError(f'policy source outside worktree: {path}')
        return file.read_text()

    cfg = yaml.safe_load(source(f'{prefix}/{yaml_name}'))
    old_models = set(cfg['requires']['models'])
    if not model:
        raise ValueError('no unambiguous recorded speculation model')

    def adapt(obj):
        if isinstance(obj, dict):
            return {k: adapt(v) for k, v in obj.items()}
        if isinstance(obj, list):
            return [adapt(v) for v in obj]
        return model if isinstance(obj, str) and obj in old_models else obj

    cfg = adapt(cfg)
    files = {}
    staged_files = []
    imported_groups = set()
    for name in cfg['files']:
        if name.startswith('@'):
            ref_group, sep, ref_rel = name[1:].partition('/')
            rel = Path(ref_rel)
            if (not sep or not re.fullmatch(r'[A-Za-z0-9_-]+', ref_group)
                    or not rel.parts or rel.is_absolute() or '..' in rel.parts
                    or ref_group == 'replay_policy'):
                raise ValueError(f'invalid policy file: {name}')
            key = f'{ref_group}/{ref_rel}'
            files[key] = source(f'assets/policy/{key}')
            staged_files.append(key)
            imported_groups.add(ref_group)
            continue
        rel = Path(name)
        if not rel.parts or rel.is_absolute() or '..' in rel.parts or rel.parts[0] == 'replay_policy':
            raise ValueError(f'invalid policy file: {name}')
        files[name] = source(f'{prefix}/{name}')
        staged_files.append(name)
    for ref_group in sorted(imported_groups):
        init_key = f'{ref_group}/__init__.py'
        if init_key not in files:
            files[init_key] = ''
            staged_files.append(init_key)
    cfg['files'] = staged_files
    libraries = ([str(p.relative_to(ROOT)) for p in (ROOT/lib).rglob('*.py')] if rev == 'WORKTREE'
                 else git('ls-tree', '-r', '--name-only', rev, '--', lib).splitlines())
    for path in sorted(libraries):
        if path.endswith('.py'):
            name = 'replay_policy/' + str(Path(path).relative_to(lib))
            files[name] = source(path)
            cfg['files'].append(name)
    if 'replay_policy/__init__.py' not in files:
        raise ValueError(f'{rev}: no policy_lib package')
    # Replay helpers from each revision, but share the binary's wire types with
    # the runner so isinstance checks on its typed arguments work unchanged.
    schema = 'replay_policy/schema.py'
    files['replay_policy/standalone_schema.py'] = files[schema]
    cfg['files'].append('replay_policy/standalone_schema.py')
    files[schema] = '''import sys
try:
    from ascout_policy import schema
except ModuleNotFoundError as exc:
    if exc.name != 'ascout_policy':
        raise
    from . import standalone_schema as schema
sys.modules[__name__] = schema
'''
    for name, text in files.items():
        target = dest/name
        if not target.resolve().is_relative_to(dest):
            raise ValueError(f'unsafe policy source: {name}')
        target.parent.mkdir(parents=True, exist_ok=True)
        (target).write_text(text if name == schema else re.sub(r'\bascout_policy\b', 'replay_policy', text))
    (dest/'policy.yaml').write_text(yaml.safe_dump(cfg, sort_keys=False))
    return dest/'policy.yaml'


def invoke(command, timeout):
    proc = subprocess.run(command, cwd=HERE, env=ENV, capture_output=True, text=True, timeout=timeout)
    try:
        result = json.loads(proc.stdout)
    except ValueError as exc:
        raise RuntimeError(f'{command[0]} exit {proc.returncode}: {proc.stderr.strip() or proc.stdout[-1000:]}') from exc
    return proc.returncode, result


def measured(answers):
    counts, batches = settled_metrics(answers)
    totals = Counter(counts)
    totals['notification_chars'] = sum(batches)
    totals['notification_peak_chars'] = max(batches, default=0)
    for stage, value in answers:
        if stage == 'outcome':
            totals['candidate_starts'] += intent(value) == 'Admit'
            totals['deferred_admits'] += intent(value) == 'AdmitDeferred'
        if stage == 'match' and isinstance(value, dict):
            totals['match_reuse_offers'] += len(value.get('reusable_tools') or [])
            totals['match_handoff_offers'] += len(value.get('salvageable_results') or [])
    return totals


def missing_policy_decision(answer):
    stage, value = answer
    return (stage.startswith('error/') and isinstance(value, str)
            and value.startswith('missing Policy Decision '))


def wrapped_missing_dispose(answer):
    stage, value = answer
    # A dispose replay also reports the missing route as a top-level error.
    return (stage == 'error' and isinstance(value, str)
            and re.fullmatch(r'rule\.dispose \(([^)]+)\): missing Policy Decision \1/dispose', value))


def paired(report):
    metrics = {side: Counter() for side in ('baseline', 'candidate')}
    changes, transitions, warnings = Counter(), Counter(), Counter()
    examples = {}
    added = incomplete = samples = 0
    for row in report['calibrated'] + report['diagnostic']:
        if 'baseline' not in row:
            incomplete += row.get('count', 1)
            examples.setdefault('missing_comparison', {k:row[k] for k in ('record_id','reason') if k in row})
            continue
        left, right = row['baseline'], row['candidate']
        flags = [k for k in ('compare_paths_uncovered', 'rule_missing') if row[k]]
        calibration = row.get('calibration')
        evidence_stage = (calibration or {}).get('stage') == 'evidence'
        errors = [value for name, value in left + right if name == 'error/evidence']
        example = dict(record_id=row.get('record_id'), calibration=calibration, errors=errors)
        if not flags and evidence_stage and left == right and errors and all(
            error == 'incomplete settlement evidence' for error in errors
        ):
            warnings['truncated_evidence'] += 1
            examples.setdefault('truncated_evidence', example)
            continue
        if errors or evidence_stage:
            flags.append('evidence_error')
        baseline_errors = [answer for answer in left if answer[0].startswith('error')]
        baseline_missing = (
            any(stage == 'rule_missing' or missing_policy_decision((stage, value)) for stage, value in left)
            and all(missing_policy_decision(answer) or wrapped_missing_dispose(answer) for answer in baseline_errors)
        )
        candidate_missing = any(answer[0] == 'rule_missing' or missing_policy_decision(answer) for answer in right)
        if candidate_missing and 'rule_missing' not in flags:
            flags.append('rule_missing')
        if (baseline_missing and not candidate_missing and row['candidate_errors'] == 0
                and not row['compare_paths_uncovered'] and 'evidence_error' not in flags):
            warnings['baseline_missing_new_rule'] += 1
            examples.setdefault('baseline_missing_new_rule', example)
            candidate = metrics['candidate']
            candidate['notification_peak_chars'] = max(candidate['notification_peak_chars'],
                                                       measured(right)['notification_peak_chars'])
            continue
        added += max(0, row['candidate_errors'] - (0 if baseline_missing else row['baseline_errors']))
        if flags:
            warnings.update(flags)
            for flag in flags:
                examples.setdefault(flag, example)
            incomplete += 1
            continue
        samples += 1
        if left != right:
            changes[row['decision']] += 1
        old = {d['branch_id']: intent(d['intent']) for d in dict(left).get('final_disposition', [])}
        for d in dict(right).get('final_disposition', []):
            a, b = old.get(d['branch_id']), intent(d['intent'])
            if a is not None and a != b:
                transitions[f'{a} → {b}'] += 1
        for side, answers in [('baseline', left), ('candidate', right)]:
            data = measured(answers)
            peak = max(metrics[side]['notification_peak_chars'], data.pop('notification_peak_chars'))
            metrics[side].update(data)
            metrics[side]['notification_peak_chars'] = peak
    return dict(metrics=metrics, added_errors=added,
                incomplete=max(incomplete, int(not (samples or warnings['truncated_evidence']
                                                    or warnings['baseline_missing_new_rule']))),
                samples=samples, changes=changes, transitions=transitions, warnings=warnings, examples=examples)


def growth(base, candidate):
    if base == 0:
        return 0 if candidate == 0 else None
    return (candidate-base)/base


def verdict(report, limits):
    base, cand = (report['metrics'][side] for side in ('baseline','candidate'))
    changes = {key: growth(base.get(key, 0), cand.get(key, 0)) for key in ('notification_chars', 'candidate_starts')}
    advisory_limits = limits['advisory']
    advisories = []
    for key, cap in [('notification_chars', 'max_notification_growth'), ('candidate_starts', 'max_candidate_growth')]:
        if changes[key] is None or changes[key] > advisory_limits[cap]:
            advisories.append(key)
    if cand.get('notification_peak_chars', 0) > advisory_limits['max_notification_batch_chars']:
        advisories.append('notification_peak_chars')
    violations = []
    if report['added_errors'] > limits['max_added_errors']:
        violations.append('added_errors')
    if report['incomplete'] > limits['max_incomplete']:
        violations.append('incomplete')
        return 2, changes, violations, advisories
    return int(bool(violations)), changes, violations, advisories


def run_one(row, policies, binary, baseline_cache=None):
    evidence = row['evidence_dir']
    result = dict(run_id=row['run_id'], instance=row['instance'], model=row['model'], spec_model=row['spec_model'],
                  checks={}, counterfactual={}, errors=[])
    try:
        rc, rep = invoke([str(binary), 'policy', 'compare', evidence, '--baseline', str(policies['baseline']),
                          '--candidate', str(policies['candidate']), '--decision', 'all', '--json'], 600)
        if rc:
            raise RuntimeError(f'policy compare returned {rc}: {rep}')
        result['comparison'] = paired(rep)
    except (RuntimeError, OSError, ValueError, KeyError, subprocess.TimeoutExpired) as exc:
        result['errors'].append(f'compare: {exc}')
    for side, policy in policies.items():
        if side == 'baseline' and baseline_cache is not None:
            try:
                cached = load(baseline_cache)
            except (OSError, ValueError):
                cached = None
            result['baseline_cache_hit'] = cached is not None
            if cached is not None:
                result['checks'][side] = cached['checks']
                result['counterfactual'][side] = cached['counterfactual']
                continue
        try:
            rc, rep = invoke([str(binary), 'policy', 'check', str(policy), '--evidence', evidence, '--json'], 600)
            if rep.get('mode') != 'check' or type(rep.get('passed')) is not bool or rc != int(not rep['passed']):
                raise RuntimeError(f'policy check returned {rc}: {rep}')
            checks = rep['checks']['safety'] + rep['checks']['equivalence']
            if not checks:
                raise RuntimeError('policy check had no samples')
            result['checks'][side] = [r.get('case') or (r['sample'], r.get('variant')) for r in checks if r.get('passed') is False]
        except (RuntimeError, OSError, ValueError, KeyError, subprocess.TimeoutExpired) as exc:
            result['errors'].append(f'{side} check: {exc}')
        try:
            run = Path(row['run_dir'])
            mounts = [Path(__file__).resolve(), Path(__file__).with_name('corpus.py').resolve(), OFFLINE,
                      policy.parent, run/'events.jsonl', Path(evidence)/'records.jsonl']
            command = ['bwrap', '--unshare-all', '--die-with-parent', '--cap-drop', 'ALL', '--new-session',
                       '--setenv', 'HOME', '/tmp', '--ro-bind', '/usr', '/usr', '--ro-bind-try', '/lib', '/lib',
                       '--ro-bind-try', '/lib64', '/lib64']
            for path in mounts:
                command.extend(('--ro-bind', str(path), str(path)))
            rc, rep = invoke([*command, '--remount-ro', '/', '--', sys.executable, '-I', '-B',
                              __file__, str(policy.parent), str(run)], 180)
            if rc:
                raise RuntimeError(f'counterfactual returned {rc}: {rep}')
            result['counterfactual'][side] = rep
        except (RuntimeError, OSError, ValueError, subprocess.TimeoutExpired) as exc:
            result['errors'].append(f'{side} counterfactual: {exc}')
    if (baseline_cache is not None and not result['baseline_cache_hit']
            and 'baseline' in result['checks'] and 'baseline' in result['counterfactual']):
        dump(baseline_cache, dict(checks=result['checks']['baseline'], counterfactual=result['counterfactual']['baseline']))
    return result


def select_rows(rows, filters, matrix, *, quick=False, include_diagnostic=False):
    eligible = [r for r in rows if (r['replay_full'] or (include_diagnostic and r['diagnostic_only'])) and all(
        any(v in r['snippets'] for v in values) if k == 'tag' else r[k] in values for k, values in filters.items())]
    if quick:
        latest = {}
        for row in sorted(eligible, key=lambda r: (r['recorded_at_ms'], r['run_id'])):
            if row['instance'] in matrix:
                latest[row['instance']] = row
        eligible = list(latest.values())
    return sorted(eligible, key=lambda r: -r['record_count'])


def resolve_revisions(args):
    return {side: (rev if rev == 'WORKTREE' else subprocess.check_output(
        ['git', '-C', str(ROOT), 'rev-parse', '--verify', '--end-of-options', rev+'^{commit}'],
        text=True, env=ENV).strip()) for side, rev in (
            ('baseline', args.base_rev), ('candidate', args.candidate_rev))}


def verify(args, state, standards, *, revisions=None, stage_policy=stage, cache_dir=None):
    started = perf_counter()
    report = dict(runs=[], metrics={k: Counter() for k in ('baseline','candidate')}, added_errors=0, incomplete=0,
                  candidate_starts_measure='immediate admissions at recorded decision points')
    try:
        if args.jobs < 1:
            raise ValueError('--jobs must be positive')
        binary = args.ascout_bin.resolve(strict=True)
        revs = revisions if revisions is not None else resolve_revisions(args)
        report.update(revisions=revs, binary=str(binary))
        corpus = load(state/'corpus.json')
        if corpus is None or corpus.get('version') != 2:
            raise ValueError('run ingest before verify to refresh the corpus index')
        policy = getattr(args, 'policy', None) or 'coding'
        if not re.fullmatch(POLICY_PATTERN, policy):
            raise ValueError(f'invalid policy name: {policy!r}')
        filters = {k: getattr(args,k) for k in ('instance','model','spec_model','tag','run_id') if getattr(args,k)}
        report.update(filters=filters, quick=args.quick, include_diagnostic=args.include_diagnostic,
                      policy=policy)
        rows = select_rows(corpus['runs'], filters, standards['matrix'], quick=args.quick,
                           include_diagnostic=args.include_diagnostic)
        if not rows:
            raise ValueError('no eligible recordings matched')
        if args.include_diagnostic:
            report['index_errors'] = corpus['overview']['errors']

        fingerprint = binary.stat()
        cache_seed = (str(binary), fingerprint.st_mtime_ns, fingerprint.st_size, revs['baseline'], policy,
                      *(sha256(path.read_bytes()).hexdigest() for path in (
                          Path(__file__), Path(__file__).with_name('corpus.py'), OFFLINE)))

        def replay(row):
            if row['spec_model'] not in families:
                return dict(run_id=row['run_id'], errors=['no unambiguous recorded speculation model'])
            cache = None
            if revs['baseline'] != 'WORKTREE':
                key = (*cache_seed, row['spec_model'], row['run_id'], row['record_count'], row['evidence_dir'])
                cache = (cache_dir or state/'cache/verify')/(sha256(json.dumps(key).encode()).hexdigest()+'.json')
            return run_one(row, families[row['spec_model']], binary, cache)

        def stage_revision(rev, dest, model):
            return stage(rev, dest, model) if policy == 'coding' else stage(rev, dest, model, policy)

        with tempfile.TemporaryDirectory(prefix='policy-replay-') as temp:
            families = {model: {side: stage_policy(rev, Path(temp)/f'{i}-{side}', model, side)
                                if revisions is not None else stage_revision(rev, Path(temp)/f'{i}-{side}', model)
                                for side, rev in revs.items()}
                        for i, model in enumerate(sorted({r['spec_model'] for r in rows if r['spec_model']}))}
            with ThreadPoolExecutor(max_workers=args.jobs) as pool:
                report['runs'] = list(pool.map(replay, rows))
    except (RuntimeError, OSError, ValueError, KeyError, TypeError, AttributeError, subprocess.SubprocessError, yaml.YAMLError) as exc:
        report['error'] = str(exc)
        report['incomplete'] += 1
    count = len(report['runs'])
    cache = Counter(r.get('baseline_cache_hit') for r in report['runs'])
    report.update(run_count=count, samples=0, baseline_cache_hits=cache[True], baseline_cache_misses=cache[False],
                  counterfactual={k: Counter() for k in report['metrics']},
                  counterfactual_lost=Counter(), transitions=Counter(), changes=Counter(), warnings=Counter())
    for result in report['runs']:
        report['incomplete'] += len(result['errors'])
        if pair := result.get('comparison'):
            for k in ('added_errors', 'incomplete', 'samples'):
                report[k] += pair[k]
            for k in ('transitions', 'changes', 'warnings'):
                report[k].update(pair[k])
            for side, metrics in pair['metrics'].items():
                total = report['metrics'][side]
                peak = max(total['notification_peak_chars'], metrics['notification_peak_chars'])
                total.update(metrics)
                total['notification_peak_chars'] = peak
        checks = result.get('checks', {})
        if 'baseline' in checks and 'candidate' in checks:
            cases = {side: Counter(tuple(case) if isinstance(case, list) else case for case in failed)
                     for side, failed in checks.items()}
            report['added_errors'] += sum((cases['candidate'] - cases['baseline']).values())
        cf = result.get('counterfactual', {})
        for side, probe_report in cf.items():
            report['counterfactual'][side].update(probe_report['counts'])
        if len(cf) == 2:
            for key in METRICS:
                hits = [{tuple(sorted(x.items())) for x in cf[side]['hits'][key]} for side in ('baseline','candidate')]
                report['counterfactual_lost'][key] += len(hits[0] - hits[1])
    for total in report['metrics'].values():
        n = total['candidate_starts']
        for k in ('Promote', 'Salvage', 'Reuse', 'Yield', 'Discard'):
            total[f'{k}_rate'] = total[k] / n if n else None
    if not report['samples'] and not report['incomplete']:
        report['incomplete'] = 1
        report['error'] = 'no comparable policy samples'
    code, report['growth'], report['violations'], report['advisories'] = verdict(report, standards['offline'])
    return code, dict(report, exit_code=code, duration_seconds=perf_counter()-started)


if __name__ == '__main__':
    # The child is already on a read-only mount; deny networking and process launch before imports.
    policy_dir, run_dir = map(Path, sys.argv[1:])
    runpy.run_path(str(OFFLINE))
    sys.path.insert(0, str(policy_dir))
    import test_ahead
    print(json.dumps(probe(run_dir, test_ahead)))
