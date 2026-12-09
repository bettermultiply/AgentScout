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
    state = data.get('state') or {}
    if state.get('is_candidate'):
        return False
    operation = state.get('next_action') or data.get('op') or {}
    return not _command_barrier(operation.get('arguments') or {})


def _has_cow(data):
    caps = (data.get('capability_context') or {}).get('runtime_capabilities') or {}
    process = data.get('process_context') or {}
    return (caps.get('branch_environment') is True
            or caps.get('filesystem_fork_cost') is not None
            or caps.get('filesystem_btrfs_incremental_diff') is True
            or 'filesystem' in (process.get('runtime_backends') or []))


def _draft(width, label):
    return {'generation': 'batch', 'proposals': [{
        'allow_promote': True,
        'provenance': {'source': 'rule', 'label': label, 'extra': {'chain_depth': width}},
    }]}


def predict_tool_runahead(data, *, policy_config, capabilities):
    process = data.get('process_context') or {}
    if not process.get('is_authority') or not _has_cow(data):
        return {'abstain': True, 'reason': 'not_authority_or_no_cow'}
    depth = max(1, int(policy_config.get('chain_depth', 3)))
    if any((branch.get('proposal_provenance') or {}).get('label') == TOOL_RUNAHEAD
           for branch in process.get('active_branches') or []):
        return {'abstain': True, 'reason': 'runahead_in_flight'}
    return _draft(depth, TOOL_RUNAHEAD)


def predict_model_action(data, *, policy_config, capabilities):
    process = data.get('process_context') or {}
    if not process.get('is_authority') or not _has_cow(data):
        return {'abstain': True, 'reason': 'not_authority_or_no_cow'}
    depth = max(1, int(policy_config.get('chain_depth', 3)))
    return _draft(depth, MODEL_ACTION_DRAFT)


def extent_runahead(data, *, policy_config, capabilities):
    state = data.get('process_state') or {}
    phase = state.get('phase')
    facts = state.get('semantic_facts') or {}
    if phase == 'tool_execution':
        name = (facts.get('next_action') or {}).get('name')
        if name not in READ_ONLY_TOOLS:
            return 'stop'
    if phase not in ('model_inference', 'tool_execution'):
        return 'stop'
    completed = (state.get('resource_counters') or {}).get('steps_completed', 0)
    depth = max(1, int(policy_config.get('chain_depth', 3)))
    return 'stop' if completed >= depth else 'continue'


def effect_runahead(data, *, policy_config, capabilities):
    effect = data.get('effect') or {}
    tool = effect.get('tool') or effect.get('name')
    if tool not in READ_ONLY_TOOLS:
        return {'mode': 'deny', 'reason': 'tool is outside the read-only run-ahead allowlist'}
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
        return {'verdict': 'indeterminate' if safe or candidate.get('active_tools') else 'incompatible'}
    else:
        calls = authority.get('tool_calls') or []
        predicted = candidate.get('tool_calls') or []
        prefix = []
        for call, guess in zip(calls, predicted):
            key = _call_key(call.get('name'), call.get('arguments'))
            if key is None or key != _call_key(guess.get('name'), guess.get('arguments')):
                break
            prefix.append(call)
        pairs = []
        if candidate.get('tool_reuse_eligible'):
            for call in prefix:
                pair = _available_reuse({'tool_calls': [call]}, safe)
                if not pair or any(p['source_action_id'] == pair[0]['source_action_id'] for p in pairs):
                    break
                pairs.extend(pair)
    return {'verdict': 'compatible' if pairs else 'incompatible', 'details': {'tool_reuse': pairs}}


def _dispose_one(entry, context, *, policy_config):
    context = dict(context)
    context.update({key: entry[key] for key in ('candidate_results', 'action_writes', 'action_reads', 'unchanged_overlaps') if key in entry})
    candidate = entry.get('candidate') or {}
    resolution = entry['resolution']
    safe = _safe_actions(context, candidate)
    promotable = candidate.get('allow_promote', True)
    eligible = candidate.get('tool_reuse_eligible')
    proposal = entry.get('proposal') or {}
    runahead = (proposal.get('provenance') or {}).get('label') == TOOL_RUNAHEAD
    discarded = {'intent': 'Discard'}
    terminal = resolution in ('cancelled', 'error', 'failed', 'preempted', 'extent_reached')
    if not terminal and eligible:
        safe_ids = {item['action_id'] for item in safe}
        pairs = [pair for pair in (((entry.get('match') or {}).get('details') or {}).get('tool_reuse') or [])
                 if pair['source_action_id'] in safe_ids]
    else:
        pairs = []
    if pairs:
        consumed = {pair['source_action_id'] for pair in pairs}
        remaining = any(entry['action_id'] not in consumed for entry in safe)
        intent = 'Yield' if not promotable and (remaining or candidate.get('active_tools')) else 'Salvage'
        result = {'intent': intent, 'reuse_tool_result': pairs, 'results': [
            {'id': pair['source_action_id'], 'files': [], 'notification': 'Fresh validated tool observation reused without re-execution.'}
            for pair in pairs]}
        return [result] if intent == 'Yield' or resolution == 'accepted' else [result, discarded]
    if not terminal and (runahead if promotable else eligible) and (safe or candidate.get('active_tools')):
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
    limit = int((data.get('context') or {}).get('scheduling', {}).get('max_active_candidates',
                policy_config.get('max_active_candidates', 6)))
    excess = max(0, len(active) - limit)
    yielding = sorted((item for item in active if not item.get('allow_promote', True)),
                      key=lambda item: (item.get('started_at_ms', 0), item.get('branch_id', '')))
    return [{'branch_id': item['branch_id'], 'action': 'preempt'} for item in yielding[:excess]]
