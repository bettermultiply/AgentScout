"""Index recordings in place; neither copying nor updating the original files."""
from collections import Counter, defaultdict
from pathlib import Path
import json
import re
import tempfile

HERE = Path(__file__).resolve().parents[1]
ROOT = HERE.parents[1]
STATE = HERE / '.state'
BENCH = Path('/var/tmp/ascout-bench-home/.local/share/ascout/runs')
EXPERIMENT = Path('/var/tmp/ascout-iter-20261223')
HISTORY = Path.home() / '.local/share/ascout/runs'
OUTCOMES = ('Promote', 'Salvage', 'Yield', 'Discard', 'Reuse')
POOLS = ('replay_full', 'diagnostic_only', 'live_benchmark', 'invalid')


def startup_failed(row):
    return bool(row.get('startup_failure')) or not row['timing']['authority_model_count']


def classify(row, evidence, records, bundles):
    pools = dict.fromkeys(POOLS, False)
    if startup_failed(row):
        pools['invalid'] = True
        return pools, ['startup HTTP ' + row['startup_failure'] if row['startup_failure'] else 'no authority inference']

    status = row['status'].split(':', 1)[0]
    terminal = status in ('succeeded', 'failed', 'task_failed', 'turn_failed') or row['acceptance_exit'] is not None
    pools['live_benchmark'] = bool(terminal and row['instance'] and row['policy'] and row['model']
                                   and row['wall_seconds'] is not None)
    seen = set()
    truncated = 'evidence_overflow' in row['snippets']
    legacy = False
    for record in records:
        status = record['status']
        if status['state'] == 'incomplete':
            truncated = True
            continue
        if status['state'] != 'complete' or record.get('bundle') not in bundles:
            raise ValueError(f"{record['record_id']}: missing or invalid replay bundle")
        scene = status['scene']
        if scene in seen:
            continue
        if not re.fullmatch(r'[a-fA-F0-9]{64}', scene):
            raise ValueError(f'invalid scene ID: {scene}')
        snapshot = (evidence/'blobs'/f'{scene}.json').read_bytes()
        # Empty command maps need no inspection. Parse nonempty ones to check the old wire shape.
        if b'"pending_commands":{}' not in snapshot:
            commands = json.loads(snapshot)['tree']['pending_commands']
            legacy |= any('deadline_at' not in command for command in commands.values())
        seen.add(scene)

    reasons = []
    if len(records) < 10:
        reasons.append('record_count < 10')
    if not seen or not row['spec_model']:
        reasons.append('no replayable bundle/scene or unambiguous speculation model')
    if truncated:
        reasons.append('incomplete settlement evidence')
    if legacy:
        reasons.append('legacy scene: pending command missing deadline_at')
    pools['replay_full'] = not reasons
    pools['diagnostic_only'] = bool(records and bundles and (truncated or legacy))
    pools['invalid'] = not any(pools.values())
    return pools, reasons


def load(path, default=None):
    return json.loads(path.read_text()) if path.is_file() else default


def jsonl(path):
    if path.is_file():
        with path.open() as f:
            for line in f:
                if line.strip():
                    yield json.loads(line)


def intent(value):
    return next(iter(value), None) if isinstance(value, dict) else value


def _failure_reason(event, observation):
    values = [event, observation]
    result = event.get('result')
    if isinstance(result, dict):
        values.append(result)
    for row in values:
        for key in ('reason', 'error', 'errorMessage', 'stopReason'):
            value = row.get(key)
            if value is not None and str(value):
                return str(value)[:500]
    return None


def dump(path, value):
    path.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.NamedTemporaryFile(mode='w', dir=path.parent, delete=False) as f:
        tmp = Path(f.name)
        try:
            json.dump(value, f, ensure_ascii=False, indent=2, sort_keys=True, allow_nan=False)
            f.write('\n')
            f.close()
            tmp.replace(path)
        finally:
            tmp.unlink(missing_ok=True)


def settled_metrics(answers):
    """Count final deliveries, not intermediate offers or repeated match probes."""
    counts = Counter(dict.fromkeys(OUTCOMES, 0))
    batches = []
    for kind, rows in answers:
        if kind != 'final_disposition':
            continue
        batch = 0
        for row in rows:
            value = row['intent']
            op = intent(value)
            if op in OUTCOMES:
                counts[op] += 1
            data = (value.get(op) or {}) if isinstance(value, dict) else {}
            counts['Reuse'] += len(data.get('reuse') or [])
            batch += len(data.get('notification') or '')
            batch += sum(len(r.get('notification') or '') for r in data.get('results') or [])
        batches.append(batch)
    return counts, batches


def reuse_sources(mapping, default_branch):
    """Yield branch-scoped tool identities from either recorded wire format."""
    if not isinstance(mapping, dict):
        return
    if isinstance(mapping.get('sources'), list):
        for source in mapping['sources']:
            if isinstance(source, dict) and source.get('action_id'):
                yield source.get('branch_id') or default_branch, source['action_id']
    elif mapping.get('source_action_id'):
        yield default_branch, mapping['source_action_id']


def events(run):
    models, tags, forks = Counter(), {}, {}
    status = startup_failure = workspace = driver = None
    authority = 'authority'
    started = ended = edit = context = None
    usage_count = cost = 0
    context_notification_batches = []
    kinds = {'model_inference': 'model', 'tool_execution': 'tool'}
    starts, completed, promoted_at = {}, {}, {}
    candidates = set()
    reuses, delivered_reuses = defaultdict(set), defaultdict(set)
    task_start_ts = None
    overhead_ms = 0
    success = False
    failure_reason = None
    for e in jsonl(run / 'events.jsonl'):
        o = e.get('observation', {})
        msg = e.get('message')
        branch = e.get('branch_id') or o.get('branch_id')
        ts = o.get('timestamp_ms')
        if ts is None:
            ts = e.get('timestamp_ms')
        if task_start_ts is None:
            task_start_ts = ts
        at = e.get('t_ms')
        if at is None and ts is not None:
            at = ts - task_start_ts
        if o.get('event') == 'authority_changed' and branch:
            authority = branch
            if o.get('previous_authority') and at is not None:
                promoted_at.setdefault(branch, at)
        if o.get('event') == 'branch_created':
            forks[branch] = (o.get('parent_branch_id'), o.get('speculation_started_at_ms'))
        if msg == 'branch_started' and branch != 'authority':
            candidates.add(branch)
        if msg == 'run_metadata':
            workspace, driver = e.get('workspace_path'), e.get('driver')
        if 'sent_reuse_tool_result' in e or e.get('disposition') in ('Salvage', 'Yield'):
            applied = (e['sent_reuse_tool_result'] if 'sent_reuse_tool_result' in e
                       else (e.get('part') or {}).get('reuse_tool_result'))
            for mapping in applied or []:
                if isinstance(mapping, dict) and (target := mapping.get('target_action_id')):
                    reuses[e.get('target_branch_id') or authority, target].update(reuse_sources(mapping, branch))
        if (msg == 'phase_timing' and e.get('phase') == 'policy_evaluation' and branch in (None, authority)
                and e.get('decision') in ('admit.check', 'select', 'match', 'dispose', 'extent', 'effect')
                and e.get('started_at_ms') is not None and e.get('ended_at_ms') is not None):
            overhead_ms += max(0, e['ended_at_ms'] - e['started_at_ms'])
        key = branch, e.get('action_id')
        kind = e.get('action_kind')
        if msg == 'action_finished' and kind == 'tool_execution':
            evidence = e.get('evidence') or {}
            if evidence.get('reused_tool_result') is True:
                origin = evidence.get('reused_tool_origin') or {}
                delivered_reuses[key].update(reuse_sources(origin, origin.get('source_branch_id')))
        if msg == 'action_started' and kind in kinds:
            on_authority = branch == authority
            if on_authority and kind == 'model_inference' and (model := (e.get('arguments') or {}).get('model')):
                models[model] += 1
            starts[key] = (at, e, on_authority)
        if msg == 'action_finished' and key in starts:
            begin, start, on_authority = starts.pop(key)
            kind = start['action_kind']
            completed[key] = (kind, begin, at, on_authority)
            promoted = promoted_at.get(branch)
            waited = on_authority or (None not in (begin, promoted, at) and begin < promoted < at)
            if waited and kind == 'model_inference':
                success |= e.get('status') == 'succeeded'
            if waited and kind == 'tool_execution' and edit is None and at is not None:
                writes = ((e.get('evidence') or {}).get('action_writes') or {}).get('paths') or []
                path = (start.get('arguments') or {}).get('path')
                if start.get('name') in ('edit', 'write') and e.get('status') == 'succeeded' and path:
                    writes = [*writes, path]
                if workspace and any(
                    not Path(p).is_absolute() or Path(p).is_relative_to(workspace) for p in writes
                ):
                    edit = at
        if msg == 'task_started':
            started = 0 if at is None else at
        elif started is None and at is not None:
            started = 0  # Event timestamps are already relative to task start.
        if msg == 'task_completed' or (msg in ('task_failed', 'turn_failed') and branch in (None, authority)):
            status, ended = e.get('status') or msg, at
        if failure_reason is None and (
                (msg in ('turn_failed', 'task_failed', 'materialization_failed') and branch in (None, authority))
                or (msg == 'branch_failed' and branch == authority)
                or o.get('event') == 'run_status'):
            failure_reason = _failure_reason(e, o)
        if msg == 'model_request' and (e.get('authority') or branch == authority) and not e.get('synthetic'):
            if isinstance(e.get('messages'), list):
                context = max(context or 0, len(json.dumps(e['messages'], ensure_ascii=False, separators=(',', ':'))))
            if isinstance(e.get('assets'), list):
                context_notification_batches.append(sum((a.get('context_chars') or 0) for a in e['assets']
                    if a.get('channel') in ('notification', 'native_message')))
        if msg in ('usage', 'policy_model_usage') and not e.get('synthetic'):
            n = ((e.get('usage') or {}).get('cost') or {}).get('total')
            if n is not None:
                cost += n
                usage_count += 1
        if o.get('event') == 'run_status' or msg in ('action_finished', 'task_failed', 'turn_failed', 'error', 'policy_error'):
            data = {k: raw[k] for raw in (e, o) for k in ('error', 'reason', 'status', 'code', 'detail') if k in raw}
            if e.get('status') != 'succeeded' and isinstance(e.get('result'), dict):
                data.update({k: e['result'][k] for k in ('error', 'errorMessage', 'stopReason') if k in e['result']})
            text = json.dumps(data).lower()
            timed_out = 'timeout' in text or 'timed out' in text
            ref = {'branch_id': branch, 'event_id': e.get('action_id') or o.get('sequence')}
            if (kind == 'model_inference' and branch == authority) or o.get('event') == 'run_status':
                if not success and (match := re.search(r'\b(402|503)\b', text)):
                    startup_failure = match[1]
                if timed_out and (branch == authority or 'authority' in text):
                    tags.setdefault('authority_model_timeout', ref)
            if 'admit' in text and timed_out:
                tags.setdefault('admit_timeout', ref)

    actions, saved_ms = defaultdict(list), Counter()
    source_durations, action_identities = {}, defaultdict(list)
    for (branch, aid), (kind, begin, end, on_authority) in completed.items():
        valid = None not in (begin, end) and end >= begin
        if valid and kind == 'tool_execution':
            source_durations[branch, aid] = end - begin
            action_identities[aid].append((branch, aid))
        promoted = promoted_at.get(branch)
        wait_from = begin
        # Split one recorded interval into masked time and authority wait (if any).
        if valid and promoted is not None and begin < promoted:
            saved_ms[kind] += min(end, promoted) - begin
            wait_from = promoted
        if on_authority or (valid and wait_from != begin and end > wait_from):
            actions[kind].append((wait_from, end))
    # Prefer actual delivery evidence (including ResolvePending session reuse).
    # Subtract the remainder once per target, not once per contributing source.
    for target, sources in {**reuses, **delivered_reuses}.items():
        identities = set()
        for branch, aid in sources:
            if branch is not None:
                identities.add((branch, aid))
            elif len(action_identities[aid]) == 1:
                identities.add(action_identities[aid][0])
        source_ms = sum(source_durations.get(source, 0) for source in identities)
        saved_ms['tool_execution'] += max(0, source_ms - source_durations.get(target, 0))

    timing = {}
    for kind, label in kinds.items():
        ranges = [(a, b) for a, b in actions[kind] if a is not None and b is not None and b >= a]
        timing[f'authority_{label}_count'] = len(actions[kind]) + sum(
            on_authority and e['action_kind'] == kind for _, e, on_authority in starts.values())
        timing[f'authority_{label}_seconds'] = sum(b-a for a,b in ranges)/1000
        timing[f'saved_{label}_seconds'] = saved_ms[kind]/1000
        timing[f'before_edit_{label}_seconds'] = sum(max(0, min(b, edit)-a) for a,b in ranges)/1000 if edit is not None else None
        timing[f'after_edit_{label}_seconds'] = sum(max(0, b-max(a, edit)) for a,b in ranges)/1000 if edit is not None else None
    tool_total = timing['authority_tool_seconds'] + timing['saved_tool_seconds']
    timing['tool_masking_rate'] = ((timing['saved_tool_seconds'] + timing['saved_model_seconds'])/tool_total
                                   if tool_total > 0 else None)
    timing['policy_overhead_seconds'] = overhead_ms/1000
    timing['estimated_time_saved_seconds'] = (saved_ms['tool_execution'] + saved_ms['model_inference'] - overhead_ms)/1000
    timing['before_edit_wall_seconds'] = (edit-started)/1000 if started is not None and edit is not None else None
    timing['after_edit_wall_seconds'] = (ended-edit)/1000 if ended is not None and edit is not None else None
    return dict(model=models.most_common(1)[0][0] if models else None, status=status or 'no_terminal_event',
                workspace=workspace, driver=driver, startup_failure=startup_failure, cost=cost if usage_count else None,
                wall_seconds=(ended-started)/1000 if None not in (started, ended) else None, tags=tags, forks=forks,
                candidate_starts=len(candidates), max_context_chars=context, timing=timing,
                context_notification_chars=sum(context_notification_batches) if context_notification_batches else None,
                context_notification_peak_chars=max(context_notification_batches, default=None),
                failure_reason=failure_reason)


def snippets(records, ev):
    tags = dict(ev['tags'])
    deferred = {}
    for r in records:
        s, status = r.get('settlement', {}), r.get('status', r)
        req = s.get('request', {})
        answer = dict(status.get('answers', []))
        ref = {'record_id': r.get('record_id'), 'branch_id': req.get('branch_id') or s.get('branch')}
        cmd = req.get('arguments', {}).get('command')
        if isinstance(cmd, str) and re.search(r'\bpytest\b', cmd) and re.search(r'&&|\|\||[;\n]', cmd):
            tags.setdefault('compound_pytest', ref)
        outcome = answer.get('outcome')
        if intent(outcome) == 'AdmitDeferred':
            deferred[(req.get('branch_id'), r.get('at_ms'))] = outcome['AdmitDeferred']['rule_name']
            tags.setdefault('deferred_fork_admit', ref)
        for row in answer.get('final_disposition', []):
            branch = row['branch_id']
            rule = next((c.get('rule') for c in s.get('candidates', []) if c['branch'] == branch), None)
            op = intent(row['intent'])
            rep = {**ref, 'branch_id': branch}
            if op == 'Discard' and rule == 'test_ahead':
                tags.setdefault('test_ahead_discard', rep)
            if op == 'Yield' and rule in ('model_explore', 'readonly_handoff'):
                tags.setdefault('readonly_yield', rep)
            # Confirm a recorded deferred fork rather than infer from generic admission.
            if op == 'Promote' and rule and deferred.get(ev['forks'].get(branch)) == rule:
                tags.setdefault('deferred_fork_promote', rep)
        reason = str(status.get('reason', '')).lower()
        if re.search(r'limit|overflow|queue full|capacity reached|too (large|many)|exceed|budget', reason):
            tags.setdefault('evidence_overflow', ref)
        for name, value in answer.items():
            text = str(value).lower()
            if name.startswith('error') and s.get('boundary') == 'admit' and re.search(r'timeout|timed out|deadline exceeded', text):
                tags.setdefault('admit_timeout', ref)
            if s.get('rule') == 'model_explore' and re.search(r'diminishing_returns|stagnant_steps|repeated_actions', text):
                tags.setdefault('explore_diminishing_returns', ref)
    return tags


def ingest(bench, experiment, history, state):
    metadata, errors = {}, []
    paths = set()
    for f in sorted({*experiment.glob('*/metrics.json'), *experiment.glob('*/*/metrics.json')}):
        try:
            m = load(f)
            if (exit_file := f.parent / 'acceptance_exit').is_file():
                exit_value = exit_file.read_text().strip()
                m['acceptance_exit'] = None if exit_value == 'null' else int(exit_value)
            if m.get('run_id'):
                metadata[m['run_id']] = (f, m)
                if m.get('run_dir') and Path(m['run_dir']).is_dir():
                    paths.add(Path(m['run_dir']).resolve())
        except (OSError, ValueError, TypeError) as exc:
            errors.append(f'{f}: {exc}')
    paths.update(r.resolve() for r in bench.glob('*') if (r/'run.lock').is_file() or (r/'policy_evidence').is_dir())
    history_paths = {r.resolve() for r in history.glob('*') if (r/'run.lock').is_file() or (r/'policy_evidence').is_dir()}
    paths.update(r for r in history_paths if r.name in metadata or (r/'policy_evidence').is_dir())
    rows = []
    for run in sorted(paths):
        source, m = metadata.get(run.name, (None, {}))
        evidence = run/'policy_evidence'
        try:
            records = list(jsonl(evidence/'records.jsonl'))
            ev = events(run)
            bundles = (load(evidence/'policy_bundle.json', {}) or {}).get('bundles', {})
            policy = load(run/'policy.json', {}) or {}
            policy_name = policy.get('name') or m.get('policy')
            spec_models = sorted({model for b in bundles.values() for model in
                                  (b.get('policy_model_grant') or b.get('requires') or {}).get('models', [])})
            if not spec_models:
                draft = policy.get('parameters', {}).get('test_ahead/predict', {}).get('draft') or {}
                spec_models = [draft['model']] if draft.get('model') else []
            instance = m.get('instance')
            acceptance = m.get('acceptance_exit')
            # The named legacy Sphinx experiment predates metrics.json.
            if not instance and ev['workspace'] and Path(ev['workspace']).parent.name == 'run1-sphinx-8593-coding-baseline':
                instance = 'sphinx-doc__sphinx-8593'
                log = Path(ev['workspace']).parent/'acceptance.log'
                if log.is_file() and (match := re.search(r'^Official test process exit: (\d+)\s*$', log.read_text(), re.M)):
                    acceptance = int(match[1])
            bundle_ids = sorted(set(bundles) | {r['bundle'] for r in records if 'bundle' in r})
            counts, batches = settled_metrics(a for r in records for a in r.get('status', {}).get('answers', []))
            candidates = m.get('candidate_branches', ev['candidate_starts'])
            row = dict(run_id=run.name, run_dir=str(run), evidence_dir=str(evidence), record_count=len(records),
                recorded_at_ms=max((r.get('at_ms') or 0 for r in records), default=0),
                model=m.get('model') or ev['model'], spec_model=spec_models[0] if len(spec_models) == 1 else None,
                spec_models=spec_models, policy=policy_name,
                policy_version=m.get('policy_version') or (policy_name or 'unknown') +
                    ('@' + '+'.join(b[:8] for b in bundle_ids) if bundle_ids else ''),
                repo=instance.split('__')[0] if instance else None, instance=instance,
                environment=m.get('environment'), driver=ev['driver'], thinking=m.get('thinking'),
                status=m.get('status') or ev['status'], acceptance_exit=acceptance, startup_failure=ev['startup_failure'],
                failure_reason=ev['failure_reason'], wall_seconds=m.get('wall_seconds', ev['wall_seconds']), cost=m.get('cost', ev['cost']),
                metadata_source=str(source) if source else None, snippets=snippets(records, ev),
                timing=ev['timing'], max_context_chars=ev['max_context_chars'],
                candidate_starts=candidates, outcomes=counts,
                outcome_rates={k: v / candidates if candidates else None for k, v in counts.items()},
                notification_chars=sum(batches), notification_peak_chars=max(batches, default=0),
                context_notification_chars=ev['context_notification_chars'],
                context_notification_peak_chars=ev['context_notification_peak_chars'])
            pools, reasons = classify(row, evidence, records, bundles)
            rows.append(dict(row, **pools, replay_exclusions=reasons))
        except (OSError, ValueError, TypeError, KeyError, AttributeError) as exc:
            errors.append(f'{run}: {exc}')
            rows.append(dict(run_id=run.name, run_dir=str(run), failure_reason=None,
                             **{k: k == 'invalid' for k in POOLS},
                             replay_exclusions=[str(exc)]))
    missing = sorted(set(metadata) - {row['run_id'] for row in rows})
    errors.extend(f'{run_id}: recorded metrics but no local run directory' for run_id in missing)
    overview = dict(indexed=len(rows), **{k: sum(r[k] for r in rows) for k in POOLS},
                    with_evidence=sum((Path(r['run_dir'])/'policy_evidence/records.jsonl').is_file() for r in rows),
                    history_overview_only=len(history_paths - paths), errors=errors)
    dump(state/'corpus.json', dict(version=2, runs=rows, overview=overview))
    return overview
