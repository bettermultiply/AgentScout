"""TomasuLLM run-ahead policy with freshness-checked multi-step reuse."""
from __future__ import annotations

import json
from collections.abc import Mapping, Sequence
from typing import Any

import ascout_policy as ap
from ascout_policy.freshness import FRESH, evaluate_freshness

TOOL_RUNAHEAD = 'tool_runahead'
MODEL_ACTION_DRAFT = 'model_action_draft'
READ_ONLY_TOOLS = frozenset({'read', 'grep', 'glob', 'ls', 'bash'})
BARRIER_WORDS = ('rm ', 'rm\t', 'git push', 'git reset --hard', 'git clean', 'curl ', 'wget ', 'ssh ', 'scp ')
CACHE_SUFFIXES = ('.pyc',)
CACHE_DIRS = frozenset({'.pytest_cache', '__pycache__', '.mypy_cache', '.ruff_cache'})
TOOL_RUNAHEAD_PAYLOAD = ap.ToolOutput(
    text='Command succeeded. Continue with the next read-only inspection steps without rerunning this command.',
)


def _canonical_arguments(arguments: Any) -> str | None:
    if isinstance(arguments, str):
        try:
            arguments = json.loads(arguments)
        except (TypeError, ValueError):
            return None
    if not isinstance(arguments, Mapping):
        return None
    data = dict(arguments)
    if 'command' in data and isinstance(data['command'], str):
        data['command'] = ' '.join(data['command'].split())
    return json.dumps(data, sort_keys=True, separators=(',', ':'), ensure_ascii=False)


def _call_key(name: Any, arguments: Any) -> tuple[str, str] | None:
    canonical = _canonical_arguments(arguments)
    return (name, canonical) if isinstance(name, str) and canonical is not None else None


def _command_barrier(arguments: Mapping[str, Any] | None) -> bool:
    command = arguments.get('command') if isinstance(arguments, Mapping) else None
    if not isinstance(command, str):
        return True
    lowered = command.lower()
    return any(word in lowered for word in BARRIER_WORDS)


def admit_tool_runahead(op: ap.AdmitOp) -> bool:
    if not op.authority:
        return False
    return not _command_barrier(op.arguments)


def _has_cow(runtime: ap.RuntimeView, runtime_backends: Sequence[str]) -> bool:
    caps = runtime.capabilities
    effect_prot = caps.get('effect_protection') or {}
    return (
        effect_prot.get('fs_cow') is True
        or caps.get('branch_environment') is True
        or caps.get('filesystem_fork_cost') is not None
        or caps.get('filesystem_btrfs_incremental_diff') is True
        or 'filesystem' in runtime_backends
        or 'filesystem' in (caps.get('backends') or ())
    )


def _draft(width: int, label: str, *, payload: ap.ToolOutput | None = None) -> ap.PredictBatch:
    return ap.PredictBatch([
        ap.Proposal(
            payload=payload,
            provenance=ap.Provenance(source='rule', label=label, extra={'chain_depth': width}),
        )
    ])


def predict_tool_runahead(
    is_authority: bool,
    runtime: ap.RuntimeView,
    runtime_backends: Sequence[str],
    active_branches: Sequence[ap.CandidateSummary],
    policy_config: Mapping[str, Any],
) -> ap.PredictBatch | ap.Abstain:
    if not is_authority or not _has_cow(runtime, runtime_backends):
        return ap.Abstain('not_authority_or_no_cow')
    depth = max(1, int(policy_config.get('chain_depth', 3)))
    if any((branch.proposal_provenance or {}).get('label') == TOOL_RUNAHEAD for branch in active_branches):
        return ap.Abstain('runahead_in_flight')
    return _draft(depth, TOOL_RUNAHEAD, payload=TOOL_RUNAHEAD_PAYLOAD)


def predict_model_action(
    is_authority: bool,
    runtime: ap.RuntimeView,
    runtime_backends: Sequence[str],
    policy_config: Mapping[str, Any],
) -> ap.PredictBatch | ap.Abstain:
    if not is_authority or not _has_cow(runtime, runtime_backends):
        return ap.Abstain('not_authority_or_no_cow')
    depth = max(1, int(policy_config.get('chain_depth', 3)))
    return _draft(depth, MODEL_ACTION_DRAFT)


def extent_runahead(
    progress: ap.Progress,
    semantic_facts: ap.SemanticFacts,
    policy_config: Mapping[str, Any],
) -> ap.Extent:
    phase = progress.phase
    if phase is ap.Phase.TOOL_EXECUTION:
        name = semantic_facts.next_action_name
        if name not in READ_ONLY_TOOLS:
            return ap.Extent.STOP
        if name == 'bash' and _command_barrier(semantic_facts.arguments):
            return ap.Extent.STOP
    if phase not in (ap.Phase.MODEL_INFERENCE, ap.Phase.TOOL_EXECUTION):
        return ap.Extent.STOP
    depth = max(1, int(policy_config.get('chain_depth', 3)))
    return ap.Extent.STOP if progress.steps_completed >= depth else ap.Extent.CONTINUE


def effect_runahead(effect: ap.EffectAction) -> ap.Effect:
    if effect.kind == 'action_effect_held':
        return ap.Effect.deny('held_effect_not_allowed')
    tool = effect.tool
    args = effect.arguments
    if tool not in READ_ONLY_TOOLS:
        return ap.Effect.deny('tool is outside the read-only run-ahead allowlist')
    if tool == 'read':
        path = args.get('path')
        if isinstance(path, str) and '..' in path.split('/'):
            return ap.Effect.deny('outside_workspace_boundary')
    if tool == 'bash' and _command_barrier(args):
        return ap.Effect.deny('barrier command in read-only run-ahead')
    return ap.Effect.allow('read-only tool in COW environment')


def _observation_usable(entry: ap.ToolRecord) -> bool:
    if entry.status not in (ap.ActionStatus.SUCCEEDED, ap.ActionStatus.FAILED):
        return False
    result = entry.result
    if not isinstance(result, Mapping):
        return False
    if result.get('simulated') is True or result.get('truncated') is True:
        return False
    if 'is_error' not in result or result.get('content', result.get('payload')) is None:
        return False
    code = entry.exit_code
    return not (type(code) is int and bool(result.get('is_error')) != (code != 0))


def _is_cache_path(path: Any) -> bool:
    if not isinstance(path, str):
        return False
    parts = [part for part in path.replace('\\', '/').split('/') if part]
    return any(part in CACHE_DIRS for part in parts) or any(
        part.endswith(suffix) for part in parts for suffix in CACHE_SUFFIXES
    )


def _effect_class(entry: ap.ToolRecord, writes_by_action: Mapping[str, ap.ActionWriteRecord]) -> str:
    evidence = entry.evidence if isinstance(entry.evidence, Mapping) else {}
    net = evidence.get('action_net_accesses')
    if evidence.get('simulated') is True or evidence.get('truncated') is True:
        return 'unsafe'
    if isinstance(net, Mapping) and (net.get('truncated') is not False or net.get('accesses')):
        return 'unsafe'
    paths: list[str] = []
    ev_writes = evidence.get('action_writes')
    if ev_writes is not None:
        if not isinstance(ev_writes, Mapping) or ev_writes.get('truncated') is not False or not isinstance(ev_writes.get('paths'), list):
            return 'unsafe'
        paths.extend(ev_writes['paths'])
    rec_writes = writes_by_action.get(entry.action_id)
    if rec_writes is not None:
        if rec_writes.truncated:
            return 'unsafe'
        paths.extend(rec_writes.paths)
    if any(not _is_cache_path(path) for path in paths):
        return 'write'
    if entry.tool_name in ('edit', 'write'):
        path = entry.arguments.get('path')
        return 'write' if not _is_cache_path(path) else 'cache'
    return 'cache' if paths else 'read'


def _safe_actions(
    results: Sequence[ap.ToolRecord],
    candidate: ap.CandidateFacts,
    action_reads: ap.ActionReads,
    action_writes: ap.ActionWrites,
    authority_suffix: ap.AuthoritySuffix,
    unchanged_overlaps: ap.UnchangedOverlaps,
) -> list[ap.ToolRecord]:
    consumed = set(candidate.reused_source_actions) | set(candidate.yielded_action_ids)
    actions = [e for e in results if e.kind == 'tool_execution' and e.action_id]
    writes_by_action = {r.action_id: r for r in action_writes.by_action}
    report = evaluate_freshness(
        actions,
        action_reads=action_reads,
        authority_suffix=authority_suffix,
        action_writes=action_writes,
        unchanged_overlaps=unchanged_overlaps,
    )
    statuses = report.statuses if report.available else {e.action_id: FRESH for e in actions}
    return [
        entry for entry in actions
        if entry.action_id not in consumed
        and statuses.get(entry.action_id) == FRESH
        and _observation_usable(entry)
        and _effect_class(entry, writes_by_action) in ('read', 'cache')
    ]


def _available_reuse(
    calls: Sequence[Mapping[str, Any]],
    claimed_targets: Sequence[str],
    safe: Sequence[ap.ToolRecord],
) -> list[dict[str, str]]:
    claimed = set(claimed_targets)
    pairs: list[dict[str, str]] = []
    used: set[str] = set()
    for call in calls:
        target = call.get('id')
        call_key = _call_key(call.get('name'), call.get('arguments'))
        if not isinstance(target, str) or target in claimed or call_key is None:
            continue
        for entry in safe:
            source = entry.action_id
            if source not in used and _call_key(entry.tool_name, entry.arguments) == call_key:
                pairs.append({'source_action_id': source, 'target_action_id': target})
                used.add(source)
                claimed.add(target)
                break
    return pairs


def match_runahead(
    proposal: ap.ProposalView,
    candidate: ap.CandidateFacts,
    authority: ap.CandidateFacts,
    candidate_results: Sequence[ap.ToolRecord],
    action_reads: ap.ActionReads,
    action_writes: ap.ActionWrites,
    authority_suffix: ap.AuthoritySuffix,
    unchanged_overlaps: ap.UnchangedOverlaps,
) -> ap.Match:
    safe = _safe_actions(
        candidate_results, candidate, action_reads, action_writes, authority_suffix, unchanged_overlaps
    )
    if candidate.yielded:
        pairs = _available_reuse(authority.tool_calls, authority.claimed_targets, safe) if candidate.tool_reuse_eligible else []
    elif (proposal.provenance or {}).get('label') == TOOL_RUNAHEAD:
        pairs = []
    else:
        prefix = []
        for call, guess in zip(authority.tool_calls, candidate.tool_calls):
            key = _call_key(call.get('name'), call.get('arguments'))
            if key is None or key != _call_key(guess.get('name'), guess.get('arguments')):
                break
            prefix.append(call)
        pairs = _available_reuse(prefix, authority.claimed_targets, safe) if candidate.tool_reuse_eligible else []
    if pairs:
        return ap.Match(ap.MatchVerdict.COMPATIBLE, details={'tool_reuse': pairs})
    if safe or candidate.active_tools:
        return ap.Match(ap.MatchVerdict.INDETERMINATE, details={'tool_reuse': []})
    return ap.Match(ap.MatchVerdict.INCOMPATIBLE, details={'tool_reuse': []})


def _dispose_one(
    entry: ap.DisposeCandidate,
    authority_outcome: Any,
    authority_suffix: ap.AuthoritySuffix,
    reads: ap.ActionReads,
    writes: ap.ActionWrites,
    overlaps: ap.UnchangedOverlaps,
    policy_config: Mapping[str, Any],
) -> ap.Disposition:
    cand = entry.candidate
    safe = _safe_actions(entry.candidate_results, cand, reads, writes, authority_suffix, overlaps)
    promotable = not cand.yielded
    eligible = cand.tool_reuse_eligible
    if entry.resolution == 'extent_reached':
        if safe and (authority_outcome is None or not promotable):
            return ap.Wait()
        return ap.Discard()
    terminal = entry.resolution in ('cancelled', 'error', 'failed', 'preempted')
    if not terminal and eligible:
        safe_ids = {item.action_id for item in safe}
        raw_pairs = ((entry.match.details if entry.match else None) or {}).get('tool_reuse') or []
        pairs = [
            ap.ToolReuse(source_action_id=p['source_action_id'], target_action_id=p['target_action_id'])
            for p in raw_pairs
            if p.get('source_action_id') in safe_ids
        ]
    else:
        pairs = []
    if pairs:
        consumed = {p.source_action_id for p in pairs}
        remaining = any(item.action_id not in consumed for item in safe)
        delivered = [
            ap.DeliveredResult(
                id=p.source_action_id,
                notification='Fresh validated tool observation reused without re-execution.',
                files=(),
            )
            for p in pairs
        ]
        if not promotable and (remaining or cand.active_tools):
            return ap.Yield(results=delivered, reuse_tool_result=pairs)
        return ap.Salvage(results=delivered, reuse_tool_result=pairs)
    if not terminal and entry.resolution != 'accepted' and (promotable or eligible) and (safe or cand.active_tools):
        return ap.Yield()
    if policy_config.get('partial_acceptance') and safe:
        return ap.Salvage(results=[
            ap.DeliveredResult(id=item.action_id, notification='Fresh read-only exploration result.', files=())
            for item in safe
        ])
    return ap.Discard()


def dispose_runahead(
    candidates: list[ap.DisposeCandidate],
    authority_outcome: Any,
    authority_suffix: ap.AuthoritySuffix,
    action_reads: ap.PerBranch[ap.ActionReads],
    action_writes: ap.PerBranch[ap.ActionWrites],
    unchanged_overlaps: ap.PerBranch[ap.UnchangedOverlaps],
    policy_config: Mapping[str, Any],
) -> ap.Dispose:
    by_branch: dict[str, ap.Disposition] = {}
    salvage_winner: str | None = None
    for entry in candidates:
        disp = _dispose_one(
            entry,
            authority_outcome,
            authority_suffix,
            action_reads[entry.branch_id],
            action_writes[entry.branch_id],
            unchanged_overlaps[entry.branch_id],
            policy_config,
        )
        if isinstance(disp, ap.Salvage):
            if salvage_winner is None:
                salvage_winner = entry.branch_id
                by_branch[entry.branch_id] = disp
            else:
                # Avoid duplicate target_action_id conflicts across siblings
                by_branch[entry.branch_id] = ap.Discard()
        else:
            by_branch[entry.branch_id] = disp
    return ap.Dispose(by_branch)


def rebalance(
    active: Sequence[ap.CandidateSummary],
    paused: Sequence[ap.CandidateSummary],
    scheduling: ap.SchedulingView,
    policy_config: Mapping[str, Any],
) -> list[ap.RebalanceAction]:
    failed_limit = int(policy_config.get('preempt_failed_tools', 2))
    preempt = [
        branch for branch in (*active, *paused)
        if branch.tool_counts.get('failed', 0) >= failed_limit
    ]
    removed = {branch.branch_id for branch in preempt}
    waiting = scheduling.waiting_chance
    limit = int(scheduling.max_active_candidates or policy_config.get('max_active_candidates', 6))
    running = [branch for branch in active if branch.branch_id not in removed]
    excess = max(0, len(running) - limit + int(bool(waiting and limit > 0)))
    eviction_order = sorted(
        running,
        key=lambda branch: (not branch.yielded, branch.started_at_ms, branch.branch_id),
    )
    evicted = eviction_order[:excess]
    available = max(0, limit - len(running) + len(evicted) - int(bool(waiting)))
    resumable = sorted(
        (branch for branch in paused if branch.branch_id not in removed),
        key=lambda branch: (branch.started_at_ms, branch.branch_id),
    )
    return (
        [ap.RebalanceAction(branch_id=b.branch_id, action=ap.RebalanceOp.PREEMPT) for b in (*preempt, *evicted)]
        + [ap.RebalanceAction(branch_id=b.branch_id, action=ap.RebalanceOp.RESUME) for b in resumable[:available]]
    )
