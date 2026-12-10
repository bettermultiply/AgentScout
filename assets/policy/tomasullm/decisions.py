"""TomasuLLM run-ahead policy with freshness-checked multi-step reuse.

This module contains no model calls.  Prediction returns a constrained draft
for the host's configured fast model; matching and disposal are deterministic
checks over the observations supplied by the control plane.
"""

import json

from ascout_policy.freshness import evaluate_action_freshness, FRESH

TOOL_RUNAHEAD = 'tool_runahead'
MODEL_ACTION_DRAFT = 'model_action_draft'
READ_ONLY_TOOLS = {'read', 'grep', 'glob', 'ls', 'bash'}
BARRIER_WORDS = ('rm ', 'rm\t', 'git push', 'git reset --hard', 'git clean', 'curl ', 'wget ', 'ssh ', 'scp ')
CACHE_SUFFIXES = ('.pyc',)
CACHE_DIRS = {'.pytest_cache', '__pycache__', '.mypy_cache', '.ruff_cache'}
TOOL_RUNAHEAD_PAYLOAD = {
    'content': [{
        'type': 'text',
        'text': 'Command succeeded. Continue with the next read-only inspection steps without rerunning this command.',
    }],
    'isError': False,
}


def _canonical_arguments(arguments):
    if isinstance(arguments, str):
        try:
            arguments = json.loads(arguments)
        except (TypeError, ValueError):
            return None
    if not isinstance(arguments, dict):
        return None
    if 'command' in arguments and isinstance(arguments['command'], str):
        arguments = dict(arguments)
        arguments['command'] = ' '.join(arguments['command'].split())
    return json.dumps(arguments, sort_keys=True, separators=(',', ':'), ensure_ascii=False)


def _call_key(name, arguments):
    canonical = _canonical_arguments(arguments)
    return (name, canonical) if isinstance(name, str) and canonical is not None else None


def _command_barrier(arguments):
    command = arguments.get('command') if isinstance(arguments, dict) else None
    if not isinstance(command, str):
        return True
    lowered = command.lower()
    return any(word in lowered for word in BARRIER_WORDS)


def admit_tool_runahead(data, *, policy_config, capabilities):
    op = data.get('op') or {}
    if not op.get('authority', True):
        return False
    return not _command_barrier(op.get('arguments') or {})


def _has_cow(ctx):
    caps = (ctx.get('runtime') or {}).get('capabilities') or {}
    return ((caps.get('effect_protection') or {}).get('fs_cow') is True
            or caps.get('branch_environment') is True
            or caps.get('filesystem_fork_cost') is not None
            or caps.get('filesystem_btrfs_incremental_diff') is True
            or 'filesystem' in (ctx.get('runtime_backends') or [])
            or 'filesystem' in (caps.get('backends') or []))


def _draft(width, label, *, payload=None):
    proposal = {
        'allow_promote': True,
        'provenance': {'source': 'rule', 'label': label, 'extra': {'chain_depth': width}},
    }
    if payload is not None:
        proposal['payload'] = payload
    return {'generation': 'batch', 'proposals': [proposal]}


def predict_tool_runahead(data, *, policy_config, capabilities):
    ctx = data.get('context') or {}
    if not ctx.get('is_authority') or not _has_cow(ctx):
        return {'abstain': True, 'reason': 'not_authority_or_no_cow'}
    depth = max(1, int(policy_config.get('chain_depth', 3)))
    if any((branch.get('proposal_provenance') or {}).get('label') == TOOL_RUNAHEAD
           for branch in ctx.get('active_branches') or []):
        return {'abstain': True, 'reason': 'runahead_in_flight'}
    return _draft(depth, TOOL_RUNAHEAD, payload=TOOL_RUNAHEAD_PAYLOAD)


def predict_model_action(data, *, policy_config, capabilities):
    ctx = data.get('context') or {}
    if not ctx.get('is_authority') or not _has_cow(ctx):
        return {'abstain': True, 'reason': 'not_authority_or_no_cow'}
    depth = max(1, int(policy_config.get('chain_depth', 3)))
    return _draft(depth, MODEL_ACTION_DRAFT)


def extent_runahead(data, *, policy_config, capabilities):
    progress = data.get('progress') or {}
    ctx = data.get('context') or {}
    phase = progress.get('phase')
    facts = ctx.get('semantic_facts') or {}
    if phase == 'tool_execution':
        next_action = facts.get('next_action') or {}
        name = next_action.get('name')
        if name not in READ_ONLY_TOOLS:
            return 'stop'
        if name == 'bash' and _command_barrier(next_action.get('arguments') or {}):
            return 'stop'
    if phase not in ('model_inference', 'tool_execution'):
        return 'stop'
    completed = progress.get('steps_completed', 0)
    depth = max(1, int(policy_config.get('chain_depth', 3)))
    return 'stop' if completed >= depth else 'continue'


def effect_runahead(data, *, policy_config, capabilities):
    effect = data.get('effect') or {}
    if effect.get('kind') == 'action_effect_held':
        return {'decision': 'discard'}
    tool = effect.get('tool') or effect.get('name')
    args = effect.get('arguments') or {}
    if tool not in READ_ONLY_TOOLS:
        return {'mode': 'deny', 'reason': 'tool is outside the read-only run-ahead allowlist'}
    if tool == 'read':
        path = args.get('path')
        if isinstance(path, str) and '..' in path.split('/'):
            return {'mode': 'deny', 'reason': 'outside_workspace_boundary'}
    if tool == 'bash' and _command_barrier(args):
        return {'mode': 'deny', 'reason': 'barrier command in read-only run-ahead'}
    return {'mode': 'allow', 'reason': 'read-only tool in COW environment'}


def _executed_actions(context):
    return [entry for entry in context.get('candidate_results') or []
            if entry.get('action_kind') == 'tool_execution' and entry.get('action_id')]


def _observation_usable(entry):
    result = entry.get('result')
    if entry.get('status') not in ('succeeded', 'failed') or not isinstance(result, dict):
        return False
    if result.get('simulated') is True or result.get('truncated') is True:
        return False
    if 'is_error' not in result or result.get('content', result.get('payload')) is None:
        return False
    code = result.get('exit_code')
    if code is None and isinstance(result.get('details'), dict):
        code = result['details'].get('exitCode')
    return not (type(code) is int and bool(result.get('is_error')) != (code != 0))


def _effect_class(entry, writes_by_action):
    evidence = entry.get('evidence') or {}
    observations = (evidence.get('action_writes'), writes_by_action.get(entry['action_id']))
    net = evidence.get('action_net_accesses')
    if evidence.get('simulated') is True or evidence.get('truncated') is True:
        return 'unsafe'
    if isinstance(net, dict) and (net.get('truncated') is not False or net.get('accesses')):
        return 'unsafe'
    paths = []
    for writes in observations:
        if writes is None:
            continue
        if not isinstance(writes, dict) or writes.get('truncated') is not False or not isinstance(writes.get('paths'), list):
            return 'unsafe'
        paths.extend(writes['paths'])
    if any(not _is_cache_path(path) for path in paths):
        return 'write'
    tool = entry.get('tool_name')
    if tool in ('edit', 'write'):
        path = (entry.get('arguments') or {}).get('path')
        return 'write' if not _is_cache_path(path) else 'cache'
    return 'cache' if paths else 'read'


def _is_cache_path(path):
    if not isinstance(path, str):
        return False
    parts = [part for part in path.replace('\\', '/').split('/') if part]
    return any(part in CACHE_DIRS for part in parts) or any(part.endswith(suffix) for part in parts for suffix in CACHE_SUFFIXES)


def _safe_actions(context, candidate):
    consumed = set(candidate.get('reused_source_actions') or []) | set(candidate.get('yielded_action_ids') or [])
    actions = _executed_actions(context)
    writes = {record['action_id']: record for record in (context.get('action_writes') or {}).get('by_action', [])}
    report = evaluate_action_freshness(actions, context)
    statuses = report.statuses if report.available else {entry['action_id']: FRESH for entry in actions}
    return [entry for entry in actions if entry['action_id'] not in consumed
            and statuses.get(entry['action_id']) == FRESH and _observation_usable(entry)
            and _effect_class(entry, writes) in ('read', 'cache')]


def _available_reuse(authority, safe):
    calls = authority.get('tool_calls') or []
    claimed = set(authority.get('claimed_targets') or [])
    pairs, used = [], set()
    for call in calls:
        target = call.get('id')
        call_key = _call_key(call.get('name'), call.get('arguments'))
        if not isinstance(target, str) or target in claimed or call_key is None:
            continue
        for entry in safe:
            source = entry['action_id']
            if source not in used and _call_key(entry.get('tool_name'), entry.get('arguments')) == call_key:
                pairs.append({'source_action_id': source, 'target_action_id': target})
                used.add(source)
                claimed.add(target)
                break
    return pairs


def match_runahead(data, *, policy_config, capabilities):
    context = data['context']
    candidate = context.get('candidate') or {}
    authority = context.get('authority') or {}
    safe = _safe_actions(context, candidate)
    if not candidate.get('allow_promote', True):
        pairs = _available_reuse(authority, safe) if candidate.get('tool_reuse_eligible') else []
    elif (data['proposal'].get('provenance') or {}).get('label') == TOOL_RUNAHEAD:
        # Indeterminate + empty Yield keeps even a stopped source alive
        # when releasing the original tool Chance.
        pairs = []
    else:
        calls = authority.get('tool_calls') or []
        predicted = candidate.get('tool_calls') or []
        prefix = []
        for call, guess in zip(calls, predicted):
            key = _call_key(call.get('name'), call.get('arguments'))
            if key is None or key != _call_key(guess.get('name'), guess.get('arguments')):
                break
            prefix.append(call)
        pairs = (_available_reuse(
            {'tool_calls': prefix, 'claimed_targets': authority.get('claimed_targets') or []}, safe)
            if candidate.get('tool_reuse_eligible') else [])
    if pairs:
        return {'verdict': 'compatible', 'details': {'tool_reuse': pairs}}
    if safe or candidate.get('active_tools'):
        return {'verdict': 'indeterminate', 'details': {'tool_reuse': []}}
    return {'verdict': 'incompatible', 'details': {'tool_reuse': []}}


def _dispose_one(entry, context, *, policy_config):
    context = dict(context)
    context.update({key: entry[key] for key in ('candidate_results', 'action_writes', 'action_reads', 'unchanged_overlaps') if key in entry})
    candidate = entry.get('candidate') or {}
    resolution = entry['resolution']
    safe = _safe_actions(context, candidate)
    promotable = candidate.get('allow_promote', True)
    eligible = candidate.get('tool_reuse_eligible')
    discarded = {'intent': 'Discard'}
    if resolution == 'extent_reached':
        if safe and (context.get('authority_outcome') is None or not promotable):
            return []
        return [discarded]
    terminal = resolution in ('cancelled', 'error', 'failed', 'preempted')
    if not terminal and eligible:
        safe_ids = {item['action_id'] for item in safe}
        pairs = [pair for pair in (((entry.get('match') or {}).get('details') or {}).get('tool_reuse') or [])
                 if pair['source_action_id'] in safe_ids]
    else:
        pairs = []
    if pairs:
        consumed = {pair['source_action_id'] for pair in pairs}
        remaining = any(item['action_id'] not in consumed for item in safe)
        intent = 'Yield' if not promotable and (remaining or candidate.get('active_tools')) else 'Salvage'
        result = {'intent': intent, 'reuse_tool_result': pairs, 'results': [
            {'id': pair['source_action_id'], 'files': [], 'notification': 'Fresh validated tool observation reused without re-execution.'}
            for pair in pairs]}
        return [result] if intent == 'Yield' or resolution == 'accepted' else [result, discarded]
    if not terminal and resolution != 'accepted' and (promotable or eligible) and (safe or candidate.get('active_tools')):
        return [{'intent': 'Yield', 'results': []}]
    if policy_config.get('partial_acceptance') and safe:
        result = {'intent': 'Salvage', 'results': [
            {'id': item['action_id'], 'files': [], 'notification': 'Fresh read-only exploration result.'}
            for item in safe]}
        return [result] if resolution == 'accepted' else [result, discarded]
    return [discarded]


def dispose_runahead(data, *, policy_config, capabilities):
    context = data.get('context') or {}
    entries = data['candidates']
    from ascout_policy.coding_verification import _finalize_cohort_dispositions
    raw = {entry['branch_id']: _dispose_one(entry, context, policy_config=policy_config) for entry in entries}
    return _finalize_cohort_dispositions(entries, raw)


def rebalance(data, *, policy_config, capabilities):
    active, paused = data.get('active', []), data.get('paused', [])
    scheduling = (data.get('context') or {}).get('scheduling') or {}
    failed_limit = int(policy_config.get('preempt_failed_tools', 2))
    preempt = [branch for branch in active + paused
               if (branch.get('tool_counts') or {}).get('failed', 0) >= failed_limit]
    removed = {branch['branch_id'] for branch in preempt}
    waiting = scheduling.get('waiting_chance')
    limit = int(scheduling.get('max_active_candidates', policy_config.get('max_active_candidates', 6)))
    running = [branch for branch in active if branch['branch_id'] not in removed]
    excess = max(0, len(running) - limit + int(bool(waiting and limit > 0)))
    eviction_order = sorted(
        running,
        key=lambda branch: (bool(branch.get('allow_promote', True)), branch.get('started_at_ms', 0), branch.get('branch_id', '')),
    )
    evicted = eviction_order[:excess]
    available = max(0, limit - len(running) + len(evicted) - int(bool(waiting)))
    resumable = sorted(
        (branch for branch in paused if branch['branch_id'] not in removed),
        key=lambda branch: (branch.get('started_at_ms', 0), branch.get('branch_id', '')),
    )
    return ([{'branch_id': branch['branch_id'], 'action': 'preempt'} for branch in preempt + evicted]
            + [{'branch_id': branch['branch_id'], 'action': 'resume'} for branch in resumable[:available]])
