"""TomasuLLM+AScout: Main-agent parity (Promote = 0) upgraded with AScout substrate mechanisms.

Reuses TomasuLLM-Vanilla helpers from sibling `decisions.py` with zero duplication and works
both inside `tomasullm/ascout.yaml` and via `@tomasullm/runahead.py` in composed policies.
"""
from __future__ import annotations

import json
import os
import shlex
import subprocess
from collections.abc import Mapping, Sequence
from pathlib import Path
from typing import Any

import ascout_policy as ap
from ascout_policy.guards import (
    check_cow_workspace_effect,
    is_scratch_write,
    is_workspace_write,
    last_turn_authority_tools,
    paths_overlap,
    record_wrote_workspace,
)
from ascout_policy.readonly_salvage import ReadonlySalvageBatch, truncate_text
from ascout_policy.repo_profile import RepoProfile, detect_python_test_entry
from ascout_policy.repo_test_index import RepoTestIndex
from ascout_policy.shell_parse import (
    entry_output,
    may_expose_environment,
    normalize_shell_command,
    parse_trailing_slice,
    split_trailing_slice_pipe,
)
from ascout_policy.verification import (
    _mutating_git_command,
    contains_verification,
    covers_verification,
    in_flight_verification_compatible,
    is_non_mutating_verification,
    is_verification_call,
    match_verification_calls,
    verification_entry_outcome,
    verification_outcome,
    verification_pipe_filter,
    verification_tail,
)
from ascout_policy.verification_matcher import (
    CachedRun,
    DEFAULT_REGISTRY,
    _join_continuations,
    registry_with_runner_specs,
)

try:
    from . import decisions as _base
except ImportError:
    import decisions as _base

TOOL_RUNAHEAD = _base.TOOL_RUNAHEAD
TOMASULLM_RUNAHEAD = 'tomasullm_runahead'
TOMASULLM_MODEL_RUNAHEAD = 'tomasullm_model_runahead'
MODEL_ACTION_DRAFT = _base.MODEL_ACTION_DRAFT
POST_EDIT_TEST = 'post_edit_test'
NESTED_CHILD_OWNER = _base.NESTED_CHILD_OWNER
PENDING_HIGH_LATENCY_KEY = 'pending_high_latency_runahead'

EDIT_TOOLS = _base.DRAFTED_EDIT_TOOLS
WORKSPACE_TOOLS = _base.WORKSPACE_TOOLS | EDIT_TOOLS
dispatch_weight = _base._dispatch_weight
tool_latency_ema = _base._tool_latency_ema

_OBS_HEADER = 'Reference\nVerified speculative observation'
_INDEX_CACHE: dict[str, RepoTestIndex] = {}


def runahead_effect(effect: ap.EffectAction, workspace: str = '') -> ap.Effect:
    """Allow workspace tools (including edit/write under COW); block network and external effects."""
    return check_cow_workspace_effect(
        effect,
        workspace,
        allowed_tools=WORKSPACE_TOOLS,
        allow_reason='cow_isolated_workspace_tool',
        domain_reason='network_access_barrier',
        non_workspace_reason='non_workspace_tool_barrier',
        network_reason='network_access_barrier',
    )


def _canonical_tool_key(
    tool: str | None,
    arguments: Any,
    workspace: str = '',
    *,
    strip_timeout: bool = True,
) -> tuple[str, str] | None:
    if tool not in WORKSPACE_TOOLS or not isinstance(arguments, Mapping):
        return None
    if runahead_effect(ap.EffectAction(kind='tool_execution', tool=tool, arguments=arguments), workspace).mode is not ap.EffectMode.ALLOW:
        return None
    normalized = dict(arguments)
    if tool == 'bash':
        command = normalized.get('command')
        if not isinstance(command, str) or not command.strip():
            return None
        if strip_timeout:
            normalized.pop('timeout', None)
        normalized['command'] = normalize_shell_command(command, workspace)
    elif isinstance(normalized.get('path'), str):
        normalized['path'] = _base._normalize_workspace_path(normalized['path'], workspace)
    try:
        encoded = json.dumps(normalized, sort_keys=True, separators=(',', ':'), ensure_ascii=False)
    except (TypeError, ValueError):
        return None
    return tool, encoded


def _same_shell_context(source: Mapping[str, Any], target: Mapping[str, Any]) -> bool:
    return (
        not (source.get('run_in_background') or target.get('run_in_background'))
        and all(source.get(key) == target.get(key) for key in ('workdir', 'cwd', 'sandbox_permissions'))
    )


def runahead_select(
    pending_chances: list[ap.PendingChance],
    scheduling: ap.SchedulingView,
    policy_state: ap.PolicyState,
    policy_config: Mapping[str, Any],
) -> list[str] | ap.WithState[list[str]]:
    budget = min(
        int(policy_config['max_select_batch']),
        int(policy_config['max_active_candidates']) - scheduling.active_candidate_count,
    )
    ema = tool_latency_ema(scheduling)

    def priority(chance: ap.PendingChance) -> tuple[float, int, str]:
        w = dispatch_weight(chance.tool_name, chance.arguments)
        return -(w * ema[w]), chance.assumption_depth, chance.chance_id

    ordered = sorted(pending_chances, key=priority)
    selected = [chance.chance_id for chance in ordered[:max(0, budget)]]
    selected_set = set(selected)
    waiting_high_latency = any(
        chance.chance_id not in selected_set and dispatch_weight(chance.tool_name, chance.arguments) >= 30
        for chance in ordered
    )
    if waiting_high_latency != bool(policy_state.get(PENDING_HIGH_LATENCY_KEY)):
        return ap.WithState(selected, {PENDING_HIGH_LATENCY_KEY: waiting_high_latency})
    return selected


def _candidate_priority_key(
    summary: ap.CandidateSummary,
    enriched: ap.CandidateSummary | None,
) -> tuple[int, int, int, int, str]:
    """Lower tuple = lower priority (preempt first)."""
    info = enriched or summary
    prov = info.proposal_provenance or summary.proposal_provenance or {}
    label = prov.get('label')
    extra = prov.get('extra') if isinstance(prov.get('extra'), Mapping) else {}
    rank = int(extra.get('rank', 1) or 1)
    depth = info.assumption_depth if enriched is not None else summary.assumption_depth
    active_tools = info.active_tools or summary.active_tools
    running_high_latency = any(
        dispatch_weight(t.get('tool_name') or t.get('name'), t.get('arguments') or {}) >= 30
        for t in active_tools
        if isinstance(t, Mapping)
    )
    is_tool_spec = (
        label in (TOOL_RUNAHEAD, TOMASULLM_RUNAHEAD, POST_EDIT_TEST)
        or (info.speculation_kind or summary.speculation_kind) == 'tool_execution'
        or running_high_latency
    )
    tier = (2 if depth <= 1 else 1) if is_tool_spec else 0
    return (tier, -depth, -rank, int(summary.started_at_ms or 0), summary.branch_id)


def runahead_rebalance(
    active: Sequence[ap.CandidateSummary],
    paused: Sequence[ap.CandidateSummary],
    scheduling: ap.SchedulingView,
    policy_state: ap.PolicyState,
    policy_config: Mapping[str, Any],
) -> list[ap.RebalanceAction]:
    """Preempt lower-priority drafts when slots saturate and high-latency tests wait."""
    max_slots = int(policy_config.get('max_active_candidates', 6))
    by_id = {b.branch_id: b for b in scheduling.active_branches}
    actions: list[ap.RebalanceAction] = []

    high_latency_waiting = scheduling.pending_chance_count > 0 and (
        bool(policy_state.get(PENDING_HIGH_LATENCY_KEY))
        or any(dispatch_weight(t.tool_name, t.arguments) >= 30 for t in scheduling.authority_active_tools)
    )
    if high_latency_waiting and len(active) >= max_slots:
        preemptable = [c for c in active if _candidate_priority_key(c, by_id.get(c.branch_id))[0] < 2]
        preemptable.sort(key=lambda c: _candidate_priority_key(c, by_id.get(c.branch_id)))
        needed = min(len(preemptable), max(1, scheduling.pending_chance_count))
        for victim in preemptable[:needed]:
            actions.append(ap.RebalanceAction(victim.branch_id, ap.RebalanceOp.PREEMPT))
        return actions

    free_slots = max_slots - len(active)
    if free_slots > 0 and paused and scheduling.pending_chance_count == 0:
        resumable = sorted(paused, key=lambda c: _candidate_priority_key(c, by_id.get(c.branch_id)), reverse=True)
        for cand in resumable[:free_slots]:
            actions.append(ap.RebalanceAction(cand.branch_id, ap.RebalanceOp.RESUME))
    return actions


def runahead_admit(op: ap.AdmitOp, branch: ap.BranchView, policy_config: Mapping[str, Any]) -> bool:
    if op.name != 'bash' or branch.assumption_depth >= int(policy_config['chain_depth']):
        return False
    if runahead_effect(ap.EffectAction(kind='tool_execution', tool=op.name, arguments=op.arguments)).mode is not ap.EffectMode.ALLOW:
        return False
    return dispatch_weight(op.name, op.arguments) >= 30


def runahead_admit_model_draft(op, branch, in_flight_inference=None, in_flight_content=None, policy_state=None, policy_config=None):
    config = policy_config or {}
    if branch.is_candidate or branch.assumption_depth != 0:
        return False
    if not getattr(op, 'action_id', None):
        return True
    state = dict(policy_state or {})
    grid = dict(state.get('tomasullm_inflight_grid', {}))
    aid = op.action_id
    seen_before = aid in grid
    previous = grid.get(aid, -1)
    recheck_ms = int(config.get('recheck_ms', 400))
    content = in_flight_content
    has_stream = bool(content and (content.text or content.thinking or content.toolcall))
    if not seen_before and not has_stream:
        grid[aid] = -1
        return ap.WithState(ap.Admit.admit_and_recheck(recheck_ms), {'tomasullm_inflight_grid': dict(list(grid.items())[-64:])})
    if not has_stream:
        return ap.Admit.recheck(recheck_ms)
    points = tuple(config.get('in_flight_grid', (200, 600, 1200)))
    approx = getattr(in_flight_inference, 'approx_tokens', 0) if getattr(in_flight_inference, 'action_id', None) == aid else 0
    index = len(points) - 1 if content.toolcall else sum(p <= approx for p in points) - 1
    if index <= previous:
        return ap.Admit.recheck(recheck_ms) if previous < len(points) - 1 else False
    grid[aid] = index
    return ap.WithState(ap.Admit.admit_and_recheck(recheck_ms) if index < len(points) - 1 else True, {'tomasullm_inflight_grid': dict(list(grid.items())[-64:])})


def _cow_env_state_digest(history: ap.History, workspace: str = '') -> str:
    return _base._env_state_digest(history, workspace).replace(
        'ls(path?), bash(command) [edit/write are speculation barriers]',
        'ls(path?), edit(path, edits), write(path, content), bash(command) [COW-isolated]',
    )


def runahead_predict(
    chance: ap.ChanceInfo,
    branch: ap.BranchView,
    history: ap.History,
    runtime: ap.RuntimeView,
    active_branches: Sequence[ap.CandidateSummary],
    capabilities: ap.Capabilities | None,
    policy_config: Mapping[str, Any],
    workspace: str = '',
) -> ap.PredictBatch | ap.WithState[ap.PredictBatch] | ap.Abstain:
    return _base._predict_tool_runahead(
        chance, branch, history, runtime, active_branches, capabilities, policy_config, workspace,
        env_digest=_cow_env_state_digest(history, workspace),
        label=str(policy_config.get('proposal_label') or TOOL_RUNAHEAD),
    )


def _discover_post_edit_tests(history: ap.History, changed: Sequence[str], workspace: str) -> list[str]:
    """Generic nearby-test + RepoProfile/RepoTestIndex discovery with zero repo-name hardcoding."""
    if not workspace or not changed or not os.path.isdir(workspace):
        return []
    root = Path(workspace).resolve()
    nearby: list[str] = []
    for change in changed:
        rel = _base._normalize_workspace_path(change, workspace)
        path = root / rel
        if path.suffix != '.py' or not path.is_relative_to(root) or '..' in path.parts:
            continue
        if path.name.startswith('test_') or path.name.endswith('_test.py'):
            candidates = (path,)
        else:
            parent = path.parent
            candidates = tuple(
                directory / name
                for directory in (parent, parent / 'tests', parent.parent / 'tests')
                if directory.is_relative_to(root)
                for name in (f'test_{path.stem}.py', f'{path.stem}_test.py')
            )
        for test_path in candidates:
            if test_path.is_file() and test_path.resolve() == test_path:
                nearby.append(test_path.relative_to(root).as_posix())
    if nearby:
        return list(dict.fromkeys(nearby))

    key = str(root)
    index = _INDEX_CACHE.get(key)
    if index is None:
        try:
            index = RepoProfile.load(workspace).index
        except (OSError, ValueError, RuntimeError, subprocess.CalledProcessError):
            try:
                index = RepoTestIndex.build(workspace)
            except (OSError, ValueError, RuntimeError):
                return []
        _INDEX_CACHE[key] = index
    norm_changed = [_base._normalize_workspace_path(c, workspace) for c in changed]
    index.update(changed_paths=norm_changed)
    ranked = index.affected_tests(norm_changed)
    tests = index.test_files
    recent: dict[str, int] = {}
    for entry in reversed(history):
        if entry.source_branch_id is not None:
            continue
        if entry.tool_name in ('read', 'grep', 'edit'):
            paths = [entry.arguments.get('path')]
        elif entry.tool_name == 'bash':
            try:
                lexer = shlex.shlex(str(entry.arguments.get('command') or ''), posix=True, punctuation_chars=True)
                lexer.whitespace_split = True
                words = list(lexer)
            except ValueError:
                continue
            paths = words if any(Path(word).name in ('pytest', 'py.test') for word in words) else []
        else:
            continue
        for raw_path in paths:
            if isinstance(raw_path, str):
                candidate = root / raw_path.partition('::')[0]
                if candidate.is_relative_to(root) and (rel := candidate.relative_to(root).as_posix()) in tests:
                    recent.setdefault(rel, len(recent))
    return [
        item.path for item in sorted(
            ranked,
            key=lambda item: (item.reason != 'changed_test', recent.get(item.path, len(recent))),
        )
    ]


def _static_post_edit_command(
    history: ap.History,
    action_writes: ap.ActionWrites,
    policy_state: ap.PolicyState,
    workspace: str,
) -> tuple[str, str, str] | None:
    """Return (epoch_id, target_test, command) if the last turn modified workspace files."""
    if not workspace or action_writes.truncated:
        return None
    writes_by_action = {w.action_id: w for w in reversed(action_writes.by_action) if w.action_id}
    last_turn = list(last_turn_authority_tools(history))
    if any(entry.tool_name == 'bash' and _mutating_git_command(entry.arguments.get('command')) for entry in last_turn):
        return None

    changed: list[str] = []
    epoch_id = ''
    for entry in last_turn:
        rec = writes_by_action.get(entry.action_id)
        if record_wrote_workspace(rec, workspace):
            if not epoch_id:
                epoch_id = entry.action_id or 'edit'
            for path in rec.published_paths:
                if is_workspace_write(path, workspace) and path not in changed:
                    changed.append(path)
    if not changed and not last_turn and action_writes.published_paths:
        changed = [p for p in action_writes.published_paths if is_workspace_write(p, workspace)]
        epoch_id = 'writes:' + ','.join(changed[:4])
    if not changed:
        return None

    already_ran: list[str] = []
    for entry in reversed(history):
        if entry.source_branch_id is not None or not entry.tool_name:
            continue
        if record_wrote_workspace(writes_by_action.get(entry.action_id), workspace):
            break
        if entry.tool_name == 'bash':
            cmd = str(entry.arguments.get('command') or '')
            if cmd and (is_verification_call('bash', entry.arguments) or contains_verification(cmd)):
                already_ran.append(verification_tail(cmd) or cmd)

    prior_targets = set(policy_state.get('post_edit_epoch_targets') or ()) if (
        policy_state.get('post_edit_epoch_id') == epoch_id
    ) else set()
    ranked = _discover_post_edit_tests(history, changed, workspace)
    if not ranked:
        return None
    entry_script = detect_python_test_entry(workspace)

    def build_command(target: str) -> str | None:
        if 'benchmark' in target.lower():
            return None
        if entry_script:
            p = Path(target)
            if p.is_absolute() or not p.is_relative_to('tests'):
                return None
            parts = p.relative_to('tests').with_suffix('').parts if p != Path('tests') else ()
            if not parts or not all(part.isidentifier() for part in parts):
                return None
            return shlex.join(('python', entry_script, '.'.join(parts), '-v', '2'))
        return 'python -m pytest -v -p no:cacheprovider ' + shlex.join((target,))

    for target in ranked:
        if target in prior_targets:
            continue
        cmd = build_command(target)
        if cmd is not None and not any(covers_verification(prev, cmd, workspace) for prev in already_ran):
            return epoch_id, target, cmd
    return None


def runahead_predict_model_action(
    history: ap.History,
    action_writes: ap.ActionWrites,
    runtime: ap.RuntimeView,
    active_branches: Sequence[ap.CandidateSummary],
    policy_state: ap.PolicyState,
    policy_config: Mapping[str, Any],
    workspace: str = '',
    capabilities: ap.Capabilities | None = None,
    user_task: ap.UserTask | None = None,
    chance: ap.ChanceInfo | None = None,
    in_flight_content: ap.InFlightContent | None = None,
    in_flight_inference: ap.InFlightInference | None = None,
) -> ap.PredictBatch | ap.WithState[ap.PredictBatch] | ap.Abstain:
    slots = _base._remaining_slots(runtime, active_branches, policy_config)
    if slots <= 0:
        return ap.Abstain('protected_slot_unavailable')

    static_only = bool(policy_config.get('static_post_edit_only', False))
    static_plan = _static_post_edit_command(history, action_writes, policy_state, workspace)
    if static_plan is not None:
        epoch_id, target, cmd = static_plan
        proposals = [
            ap.Proposal(
                payload={'kind': 'predicted_tool_calls', 'tool_calls': [
                    {'name': 'bash', 'arguments': {'command': cmd}},
                ]},
                provenance=ap.Provenance(source='static_repo_profile', label=POST_EDIT_TEST, extra={'rank': 1}),
            ),
        ]
        if not static_only and slots >= 2 and not policy_config.get('defer_t0_without_static', False):
            proposals.append(ap.Proposal(
                provenance=ap.Provenance(source='draft_model', label=MODEL_ACTION_DRAFT, extra={'rank': 2}),
            ))

        prior = list(policy_state.get('post_edit_epoch_targets') or ()) if (
            policy_state.get('post_edit_epoch_id') == epoch_id
        ) else []
        return ap.WithState(
            ap.PredictBatch(proposals),
            {'post_edit_epoch_id': epoch_id, 'post_edit_epoch_targets': [*prior, target]},
        )

    if static_only:
        return ap.Abstain('no_post_edit_test')
    parts = []
    if in_flight_content is not None:
        for tag, val, cap in (('thinking', in_flight_content.thinking, 6000), ('text', in_flight_content.text, 2000), ('toolcall', in_flight_content.toolcall, 2000)):
            if isinstance(val, str) and val.strip():
                parts.append(f'[{tag}]\n{val[-cap:]}')
    stream = '\n'.join(parts)
    if stream:
        if capabilities is None:
            return ap.Abstain('stream_call_error')
        model = str(policy_config.get('obs_drafter_model', 'deepseek/deepseek-flash'))
        provider, _, model_name = model.partition('/')
        prompt = ('Return ONLY a raw JSON array (no markdown fences, no prose) of up to 2 workspace tool calls '
                  'matching [{"name":"<tool>","arguments":{...},"p":0.85}]. '
                  'Allowed tools: read, grep, glob, ls, bash, edit, write. '
                  'Examples: [{"name":"read","arguments":{"path":"pkg/mod.py"},"p":0.85}] or '
                  '[{"name":"bash","arguments":{"command":"pytest tests/test_mod.py -k foo"},"p":0.8}]. '
                  'Extract ONLY concrete tool calls the main agent is actively preparing in In-flight; '
                  'return [] if none is clear yet.\n'
                  f'Environment:\n{_cow_env_state_digest(history, workspace)}\n'
                  f'History:\n{chr(10).join(str((e.tool_name, str(e.arguments)[:300], (e.output_text or e.content)[:400])) for e in list(history)[-8:])}\n'
                  f'In-flight:\n{stream}')
        try:
            raw = capabilities.model_complete({'provider': provider, 'model': model_name, 'prompt': prompt, 'thinking': 'low', 'max_tokens': int(policy_config.get('stream_max_tokens', 2048))})
        except (AttributeError, KeyError, TypeError, ValueError, OSError, RuntimeError):
            return ap.Abstain('stream_call_error')
        text = raw.get('text') if isinstance(raw, Mapping) else None
        if not isinstance(text, str) or not text.strip():
            return ap.Abstain('stream_empty_text')
        text = text.strip()
        if text.startswith('```'):
            text = text.partition('\n')[2].lstrip()
        start = min((i for i in (text.find('['), text.find('{')) if i >= 0), default=-1)
        if start < 0:
            return ap.Abstain('stream_parse_error')
        try:
            parsed, _ = json.JSONDecoder().raw_decode(text, start)
        except ValueError:
            return ap.Abstain('stream_parse_error')
        items = parsed if isinstance(parsed, list) else [parsed]
        if not items:
            return ap.Abstain('stream_empty_array')
        seen_all = dict((policy_state or {}).get('tomasullm_stream_seen', {}))
        aid = getattr(in_flight_inference, 'action_id', None) or getattr(chance, 'action_id', None) or 'unknown'
        seen = dict.fromkeys(seen_all.get(aid, ()))
        proposals = []
        eligible = confident = False
        min_p = float(policy_config.get('min_stream_p', 0.5))
        for item in items:
            if not isinstance(item, Mapping):
                continue
            name, args = item.get('name') or item.get('tool') or item.get('tool_name'), item.get('arguments', item.get('args'))
            ck = _canonical_tool_key(name, args, workspace)
            if ck is None:
                continue
            eligible = True
            confidence = item.get('p', item.get('confidence'))
            if type(confidence) not in (int, float) or not min_p <= confidence <= 1:
                continue
            confident = True
            key = f'{ck[0]}:{ck[1]}'
            if key in seen:
                continue
            seen[key] = None
            proposals.append(ap.Proposal(payload={'kind': 'predicted_tool_calls', 'tool_calls': [{'name': name, 'arguments': args}]}, provenance=ap.Provenance(source='in_flight_stream', label=MODEL_ACTION_DRAFT, confidence=confidence, extra={'rank': len(proposals) + 1, 'approx_tokens': getattr(in_flight_inference, 'approx_tokens', 0)})))
            if len(proposals) >= min(2, slots):
                break
        if not proposals:
            return ap.Abstain('stream_duplicate' if confident else
                              'stream_low_confidence' if eligible else 'stream_ineligible_tool')
        seen_all[aid] = list(seen)[-64:]
        return ap.WithState(ap.PredictBatch(proposals), {'tomasullm_stream_seen': dict(list(seen_all.items())[-64:])})
    if policy_config.get('defer_t0_without_static', True):
        return ap.Abstain('awaiting_in_flight_stream')

    return _base.predict_model_action(runtime, active_branches, policy_config)


def runahead_extent(
    progress: ap.Progress,
    semantic_facts: ap.SemanticFacts,
    result_facts: ap.ResultFacts,
) -> ap.Extent:
    return _base._extent_for(progress, semantic_facts, result_facts, WORKSPACE_TOOLS)


def _is_tool_runahead(proposal: ap.ProposalView, candidate: ap.CandidateFacts) -> bool:
    if proposal.rule_name in (TOOL_RUNAHEAD, TOMASULLM_RUNAHEAD) or proposal.label in (TOOL_RUNAHEAD, TOMASULLM_RUNAHEAD):
        return True
    if proposal.rule_name in (MODEL_ACTION_DRAFT, TOMASULLM_MODEL_RUNAHEAD) or proposal.label in (MODEL_ACTION_DRAFT, POST_EDIT_TEST, TOMASULLM_MODEL_RUNAHEAD):
        return False
    return _base._is_tool_runahead(proposal, candidate)


def _workspace_write_paths(paths: Sequence[str], workspace: str, *, files_only: bool = False) -> tuple[str, ...]:
    """Filter eBPF write paths to deduplicated workspace writes (dropping /tmp, scratch, and dir entries for files)."""
    out: list[str] = []
    seen: set[str] = set()
    for path in paths:
        if not isinstance(path, str) or not path or '\x00' in path:
            continue
        if files_only and path.endswith('/'):
            continue
        if workspace:
            if not is_workspace_write(path, workspace):
                continue
        elif is_scratch_write(path, workspace):
            continue
        if path not in seen:
            seen.add(path)
            out.append(path)
    return tuple(out)


def _valid_reuse_sources(
    reuse: ap.ToolReuse,
    own_branch_id: str,
    reused_source_actions: Sequence[str] = (),
) -> bool:
    """Mirror Rust ToolReuse::valid_sources and reject self-branch or already-reused own actions."""
    if not reuse.sources:
        return False
    reused_own = set(reused_source_actions)
    seen: set[tuple[str, str]] = set()
    for src in reuse.sources:
        aid = src.action_id
        if not isinstance(aid, str) or not aid.strip():
            return False
        bid = src.branch_id
        if bid is not None and not bid.strip():
            return False
        if own_branch_id and bid == own_branch_id:
            return False
        resolved_branch = bid if bid is not None else own_branch_id
        if (resolved_branch, aid) in seen:
            return False
        seen.add((resolved_branch, aid))
        if bid is None and aid in reused_own:
            return False
    return True


def _effective_authority_writes(
    authority_suffix: ap.AuthoritySuffix,
    unchanged_overlaps: ap.UnchangedOverlaps,
    workspace: str,
) -> tuple[str, ...]:
    writes = authority_suffix.action_writes
    if writes is None:
        return ()
    unchanged = set(unchanged_overlaps.files) | set(unchanged_overlaps.dirs)
    return tuple(p for p in _workspace_write_paths(writes.paths, workspace) if p not in unchanged)


def _pooled_reads_clean(entry: ap.ToolRecord, effective_writes: Sequence[str]) -> bool:
    reads = entry.action_reads
    if isinstance(reads, Mapping):
        if reads.get('truncated'):
            return False
        if effective_writes:
            read_paths = tuple(reads.get('paths') or ())
            read_dirs = tuple(reads.get('dir_listings') or reads.get('dirs') or ())
            if not read_paths and not read_dirs:
                return False
            if paths_overlap(read_paths, effective_writes):
                return False
            for d in read_dirs:
                prefix = d if d.endswith('/') else d + '/'
                if paths_overlap((prefix,), effective_writes):
                    return False
    elif effective_writes:
        return False
    return True


def _verification_registry(workspace: str):
    if workspace and os.path.isdir(workspace):
        try:
            return registry_with_runner_specs(RepoProfile.cached_runner_specs(workspace), workspace)
        except (OSError, ValueError, RuntimeError):
            pass
    return DEFAULT_REGISTRY, ()


def _match_single_source_exact_or_pipe(
    source: ap.ToolRecord,
    branch_id: str | None,
    target_id: str,
    target_name: str | None,
    target_args: Mapping[str, Any],
    pub_writes: tuple[str, ...],
    workspace: str,
) -> ap.ToolReuse | None:
    if source.tool_name != target_name:
        return None
    target_key = _canonical_tool_key(target_name, target_args, workspace)
    source_key = _canonical_tool_key(source.tool_name, source.arguments, workspace)
    ref = ap.ToolReuseSource(action_id=source.action_id, branch_id=branch_id)
    if target_key is not None and source_key is not None and source_key == target_key:
        return ap.ToolReuse(sources=(ref,), target_action_id=target_id)

    # Lossless pipe-tail reuse (zero published writes, non-truncated bash command).
    if target_name == 'bash' and not pub_writes and _same_shell_context(source.arguments, target_args):
        src_cmd = str(source.arguments.get('command') or '')
        tgt_cmd = str(target_args.get('command') or '')
        split = split_trailing_slice_pipe(tgt_cmd, workspace)
        if split is not None:
            tgt_base, pipe_filter = split
            if normalize_shell_command(src_cmd, workspace) == tgt_base:
                return ap.ToolReuse(
                    sources=(ref,), target_action_id=target_id,
                    arguments={'command': pipe_filter}, output_position='pipe',
                )
        src_slice = parse_trailing_slice(src_cmd, workspace)
        tgt_slice = parse_trailing_slice(tgt_cmd, workspace)
        if src_slice is not None and tgt_slice is not None:
            src_base, src_merge, src_kind, src_limit, _ = src_slice
            tgt_base, tgt_merge, tgt_kind, tgt_limit, tgt_filter = tgt_slice
            if src_base == tgt_base and src_merge == tgt_merge and src_kind == tgt_kind and src_limit >= tgt_limit:
                return ap.ToolReuse(
                    sources=(ref,), target_action_id=target_id,
                    arguments={'command': tgt_filter}, output_position='pipe',
                )
    return None


def _match_verification_reuse(
    sources: Sequence[tuple[ap.ToolRecord, str | None]],
    target_id: str,
    target_args: Mapping[str, Any],
    workspace: str,
) -> ap.ToolReuse | None:
    tgt_cmd = target_args.get('command')
    if not isinstance(tgt_cmd, str) or not tgt_cmd.strip():
        return None
    registry, installed = _verification_registry(workspace)

    def installed_cmd(cmd: Any, *, source: bool = False) -> bool:
        return isinstance(cmd, str) and any(adapter.accepts(cmd, workspace, source=source) for adapter in installed)

    cached_runs: list[CachedRun] = []
    cached_refs: list[ap.ToolReuseSource] = []
    eligible_records: list[tuple[ap.ToolRecord, ap.ToolReuseSource, str]] = []
    for item, branch_id in sources:
        if item.tool_name != 'bash' or not _same_shell_context(item.arguments, target_args):
            continue
        src_cmd = str(item.arguments.get('command') or '')
        if not src_cmd:
            continue
        if is_verification_call('bash', item.arguments) and is_non_mutating_verification(src_cmd):
            code = verification_entry_outcome(item)
        elif installed_cmd(src_cmd, source=True):
            res_map = item.result if isinstance(item.result, Mapping) and item.result else {'exit_code': item.exit_code}
            code = verification_outcome(src_cmd, res_map)
        else:
            continue
        if code is None:
            continue
        res = item.result if isinstance(item.result, Mapping) else {}
        is_err = res.get('is_error', item.is_error)
        if type(is_err) is bool and is_err != (code != 0):
            continue
        if any(isinstance(f, Mapping) and f.get('truncated') for f in (res, res.get('details'), res.get('payload'))):
            continue
        output = entry_output(res) if 'content' in res else entry_output(item)
        if code:
            output = output.removesuffix(f'\n\nCommand exited with code {code}')
        ref = ap.ToolReuseSource(action_id=item.action_id, branch_id=branch_id)
        cached_runs.append(CachedRun(src_cmd, output, code))
        cached_refs.append(ref)
        eligible_records.append((item, ref, src_cmd))

    if not cached_runs:
        return None

    joined_tgt = _join_continuations(tgt_cmd)
    plan = registry.match(
        cached_runs,
        joined_tgt,
        workspace,
        require_unmodified_prefix=(not is_non_mutating_verification(joined_tgt) and not installed_cmd(joined_tgt)),
    )
    if plan is not None and plan.used_indices:
        refs = tuple(cached_refs[i] for i in plan.used_indices)
        if plan.direct_copy and len(refs) == 1:
            return ap.ToolReuse(sources=refs, target_action_id=target_id)
        return ap.ToolReuse(
            sources=refs, target_action_id=target_id,
            arguments={'command': plan.command}, output_position=plan.output_position,
        )

    if is_non_mutating_verification(joined_tgt):
        tgt_call = {'name': 'bash', 'arguments': {k: v for k, v in target_args.items() if k != 'timeout'}}
        for item, ref, src_cmd in eligible_records:
            src_call = {'name': 'bash', 'arguments': {k: v for k, v in item.arguments.items() if k != 'timeout'}}
            if match_verification_calls([src_call], [tgt_call], workspace=workspace).get('matched'):
                pipe_cmd = verification_pipe_filter(src_cmd, joined_tgt, workspace)
                if pipe_cmd is not None:
                    return ap.ToolReuse(
                        sources=(ref,), target_action_id=target_id,
                        arguments={'command': pipe_cmd}, output_position='pipe',
                    )
                if covers_verification(src_cmd, joined_tgt, workspace):
                    return ap.ToolReuse(sources=(ref,), target_action_id=target_id)
    return None


def _build_observation_salvage(
    source: ap.ToolRecord,
    candidate: ap.CandidateFacts,
    authority_calls: Sequence[Mapping[str, Any]],
    authority_observations: Sequence[ap.ToolRecord],
    workspace: str,
) -> ap.DeliveredResult | None:
    """Build a concise zero-write observation DeliveredResult for high-value read/test work."""
    aid = source.action_id
    tool = source.tool_name
    args = source.arguments
    if not aid or aid in candidate.yielded_action_ids or aid in candidate.reused_source_actions:
        return None
    if tool in ('read', 'grep'):
        target_label = str(args.get('path') or args.get('pattern') or '')
    elif tool == 'bash':
        cmd = str(args.get('command') or '')
        if not cmd or may_expose_environment(cmd):
            return None
        if not (dispatch_weight('bash', args) >= 30 or is_non_mutating_verification(cmd)):
            return None
        target_label = normalize_shell_command(cmd, workspace)
    else:
        return None

    if any(
        (call.get('name') or call.get('tool_name')) in EDIT_TOOLS
        and is_workspace_write((call.get('arguments') or {}).get('path'), workspace)
        for call in authority_calls
    ):
        return None

    output = (entry_output(source) or source.output_text or '').strip()
    if not output:
        return None

    header_line = f'{_OBS_HEADER} ({tool} {truncate_text(target_label, 240)})'
    limit = 1600 if not source.is_error else 3200
    body = truncate_text(output, max(200, limit - len(header_line) - 16))
    status_line = f'exit={source.exit_code}' if source.exit_code is not None else ('error' if source.is_error else 'ok')
    notification = f'{header_line} [{status_line}]\n{body}'
    if any((obs.notification or '') == notification for obs in authority_observations):
        return None
    return ap.DeliveredResult(id=aid, notification=notification, files=())


def _match_tool_reuse(
    mode: str,
    candidate: ap.CandidateFacts,
    authority: ap.CandidateFacts,
    candidate_results: Sequence[ap.ToolRecord],
    action_reads: ap.ActionReads,
    action_writes: ap.ActionWrites,
    action_freshness: ap.ActionFreshness,
    unchanged_overlaps: ap.UnchangedOverlaps,
    authority_suffix: ap.AuthoritySuffix,
    authority_observations: Sequence[ap.ToolRecord],
    workspace: str,
) -> ap.Match:
    """Lossless V_reuse validation with COW write transfer, verification coverage, session reuse, and observation salvage."""
    is_nested = authority.branch.is_candidate or candidate.branch.assumption_depth >= 2
    details: dict[str, Any] = {'mode': mode, 'is_nested': is_nested, 'wait_for_tool': False}
    parent_writes = authority_suffix.action_writes
    if (
        (mode == MODEL_ACTION_DRAFT and candidate.yielded)
        or not candidate.tool_reuse_eligible
        or authority_suffix.truncated
        or any(entry.get('kind') == 'tool_execution' for entry in authority_suffix.active_actions)
        or (parent_writes is not None and parent_writes.truncated)
        or action_reads.truncated
        or action_writes.truncated
    ):
        return ap.Match.incompatible(details)

    calls = authority.tool_calls
    if not calls:
        return ap.Match.incompatible(details)
    claimed = set(authority.claimed_targets) | set(candidate.claimed_targets)
    effective_writes = _effective_authority_writes(authority_suffix, unchanged_overlaps, workspace)

    tools = [entry for entry in candidate_results if entry.kind == 'tool_execution']
    own_source: ap.ToolRecord | None = None
    own_pub_writes: tuple[str, ...] = ()
    own_clean_readonly = False
    if len(tools) == 1 and not candidate.active_tools:
        cand_tool = tools[0]
        aid = cand_tool.action_id
        write_rec = next((entry for entry in action_writes.by_action if entry.action_id == aid), None)
        raw_pub = write_rec.published_paths if write_rec is not None else action_writes.published_paths
        raw_unpub = write_rec.unpublished_paths if write_rec is not None else action_writes.unpublished_paths
        pub_writes = _workspace_write_paths(raw_pub, workspace, files_only=True)
        unpub_writes = _workspace_write_paths(raw_unpub, workspace)
        v_effect = (
            (write_rec is None or not write_rec.truncated)
            and not unpub_writes
            and (not pub_writes or (write_rec is not None and cand_tool.status is ap.ActionStatus.SUCCEEDED))
        )
        if _base._own_tool_valid_dep_and_record(cand_tool, candidate, action_reads, action_freshness) and v_effect:
            own_source = cand_tool
            own_pub_writes = pub_writes
            own_clean_readonly = not pub_writes and cand_tool.tool_name not in EDIT_TOOLS

    # Never include the candidate's own branch in pooled sources (own actions use branch_id=None).
    own_branch_id = candidate.branch.branch_id
    pooled_sources: list[tuple[ap.ToolRecord, str]] = []
    if not effective_writes:
        seen_pooled: set[tuple[str, str]] = set()
        for raw in (*(candidate.sibling_reusable_tools or ()), *(candidate.session_reusable_tools or ())):
            bid = raw.get('branch_id')
            if not isinstance(bid, str) or not bid.strip() or (own_branch_id and bid == own_branch_id):
                continue
            rec = ap.ToolRecord._from_raw(raw)
            if not rec.action_id or (bid, rec.action_id) in seen_pooled:
                continue
            if rec.source_truncated or rec.status not in (ap.ActionStatus.SUCCEEDED, ap.ActionStatus.FAILED):
                continue
            evidence = rec.evidence if isinstance(rec.evidence, Mapping) else {}
            if any(evidence.get(flag) for flag in ('simulated', 'source_truncated', 'reused_tool_result')) or not _base._net_clean(evidence):
                continue
            if not _pooled_reads_clean(rec, effective_writes):
                continue
            seen_pooled.add((bid, rec.action_id))
            pooled_sources.append((rec, bid))

    reusable_list: list[ap.ToolReuse] = []
    salvage_list: list[ap.DeliveredResult] = []
    used_own_for_reuse = False

    for call in calls:
        target = call.get('id')
        if not isinstance(target, str) or not target or target in claimed:
            continue
        target_name = call.get('name') or call.get('tool_name')
        target_args = call.get('arguments') if isinstance(call.get('arguments'), Mapping) else {}

        matched_reuse: ap.ToolReuse | None = None
        if own_source is not None and not used_own_for_reuse:
            matched_reuse = _match_single_source_exact_or_pipe(
                own_source, None, target, target_name, target_args, own_pub_writes, workspace,
            )
            if matched_reuse is not None:
                used_own_for_reuse = True
                if own_pub_writes:
                    salvage_list.append(ap.DeliveredResult(
                        id=own_source.action_id,
                        notification='Exact-matched COW workspace write transferred.',
                        files=own_pub_writes,
                    ))

        if matched_reuse is None and target_name == 'bash':
            verif_sources: list[tuple[ap.ToolRecord, str | None]] = []
            if own_source is not None and own_clean_readonly and not used_own_for_reuse:
                verif_sources.append((own_source, None))
            verif_sources.extend(pooled_sources)
            if verif_sources:
                matched_reuse = _match_verification_reuse(verif_sources, target, target_args, workspace)
                if matched_reuse is not None and any(s.branch_id is None for s in matched_reuse.sources):
                    used_own_for_reuse = True

        if matched_reuse is None and pooled_sources:
            for rec, bid in pooled_sources:
                matched_reuse = _match_single_source_exact_or_pipe(
                    rec, bid, target, target_name, target_args, (), workspace,
                )
                if matched_reuse is not None:
                    break

        if matched_reuse is not None and _valid_reuse_sources(matched_reuse, own_branch_id, candidate.reused_source_actions):
            reusable_list.append(matched_reuse)
            claimed.add(target)

    if reusable_list:
        return ap.Match.incompatible(details, reusable_tools=reusable_list, salvageable_results=salvage_list)

    # Check if an in-flight tool inside this candidate matches an unclaimed Authority call -> Wait().
    if not tools:
        in_flight = _base._in_flight_call(candidate)
        if in_flight is not None and not effective_writes:
            in_name = in_flight.get('name')
            in_args = in_flight.get('arguments') if isinstance(in_flight.get('arguments'), Mapping) else {}
            in_key = _canonical_tool_key(in_name, in_args, workspace)
            for call in calls:
                target = call.get('id')
                if not isinstance(target, str) or not target or target in claimed:
                    continue
                t_name = call.get('name') or call.get('tool_name')
                t_args = call.get('arguments') if isinstance(call.get('arguments'), Mapping) else {}
                t_key = _canonical_tool_key(t_name, t_args, workspace)
                if in_key is not None and t_key is not None and in_key == t_key:
                    details['wait_for_tool'] = True
                    break
                if (
                    in_name == 'bash' and t_name == 'bash'
                    and _same_shell_context(in_args, t_args)
                    and covers_verification(str(in_args.get('command') or ''), str(t_args.get('command') or ''), workspace)
                    and in_flight_verification_compatible(str(in_args.get('command') or ''), str(t_args.get('command') or ''), workspace)
                ):
                    details['wait_for_tool'] = True
                    break
        return ap.Match.incompatible(details)

    # Non-binary observation Salvage (fresh, zero-write read/test that didn't match current call).
    # Allowed for outer run-ahead and nested model_action_draft (depth 2 -> depth 1 candidate parent);
    # nested bash-chain tool_runahead continues to park via Yield instead.
    if own_source is not None and own_clean_readonly and (not is_nested or mode == MODEL_ACTION_DRAFT):
        matched_claimed = any(
            call.get('id') in claimed
            and _match_single_source_exact_or_pipe(
                own_source, None, str(call.get('id') or ''),
                call.get('name') or call.get('tool_name'),
                call.get('arguments') if isinstance(call.get('arguments'), Mapping) else {},
                (), workspace,
            ) is not None
            for call in calls
        )
        if not matched_claimed:
            obs = _build_observation_salvage(own_source, candidate, calls, authority_observations, workspace)
            if obs is not None:
                details['observation_salvage'] = True
                return ap.Match.incompatible(details, salvageable_results=[obs])

    return ap.Match.incompatible(details)


def runahead_match(
    proposal: ap.ProposalView,
    candidate: ap.CandidateFacts,
    authority: ap.CandidateFacts,
    authority_outcome: Any,
    candidate_results: Sequence[ap.ToolRecord],
    action_reads: ap.ActionReads,
    action_writes: ap.ActionWrites,
    action_freshness: ap.ActionFreshness,
    unchanged_overlaps: ap.UnchangedOverlaps,
    authority_suffix: ap.AuthoritySuffix,
    authority_observations: Sequence[ap.ToolRecord],
    history: ap.History,
    policy_config: Mapping[str, Any],
    workspace: str,
) -> ap.Match:
    _ = (history, policy_config)  # history requests authority_observations from control plane.
    is_tool_runahead = _is_tool_runahead(proposal, candidate)
    if (
        is_tool_runahead
        and not candidate.yielded
        and not candidate.reattached
        and not candidate.tool_reuse_eligible
    ):
        return _base._park_tool_runahead(
            proposal, candidate, authority, authority_outcome, candidate_results,
            action_reads, action_writes, action_freshness, authority_suffix,
            mode=proposal.rule_name or TOOL_RUNAHEAD, require_terminal_status=True,
        )
    return _match_tool_reuse(
        (proposal.rule_name or TOOL_RUNAHEAD) if is_tool_runahead else MODEL_ACTION_DRAFT,
        candidate, authority, candidate_results, action_reads, action_writes,
        action_freshness, unchanged_overlaps, authority_suffix, authority_observations, workspace,
    )


def runahead_dispose(
    candidates: list[ap.DisposeCandidate],
    parent_branch_id: str = '',
    workspace: str = '',
    policy_config: Mapping[str, Any] | None = None,
) -> ap.Dispose | ap.WithState[ap.Dispose]:
    """100% main-agent parity (never Promote): commit ToolReuse / COW writes, Yield nested chains, or deduplicated observation Salvage."""
    actions: dict[str, ap.Disposition] = {}
    claimed_targets: set[str] = set()
    batch = ReadonlySalvageBatch(workspace, int((policy_config or {}).get('max_batch_chars', 8000)))
    saw_nested = False
    kept_nested = False

    for entry in candidates:
        details = entry.match.details or {}
        is_nested = bool(details.get('is_nested'))
        saw_nested = saw_nested or is_nested
        conflicted_ids = {aid for aid, writers in entry.action_writer_conflicts.items() if writers}
        already_claimed = claimed_targets | set(entry.candidate.claimed_targets)
        salvage_by_id = {result.id: result for result in entry.match.salvageable_results}
        reuses: list[ap.ToolReuse] = []
        delivered: list[ap.DeliveredResult] = []
        if entry.candidate.tool_reuse_eligible:
            for reuse in entry.match.reusable_tools:
                target = reuse.target_action_id
                if target in already_claimed:
                    continue
                if not _valid_reuse_sources(reuse, entry.branch_id, entry.candidate.reused_source_actions):
                    continue
                if any(source.branch_id is None and source.action_id in conflicted_ids for source in reuse.sources):
                    continue
                claimed_targets.add(target)
                already_claimed.add(target)
                reuses.append(reuse)
                for source in reuse.sources:
                    if source.branch_id is None:
                        result = salvage_by_id.get(source.action_id)
                        if result is not None:
                            delivered.append(result)

        disp, nested_kept = _base._settle_reuse_or_park(entry, details, reuses, delivered, conflicted_ids)
        if disp is not None:
            actions[entry.branch_id] = disp
            kept_nested = kept_nested or nested_kept
        elif (
            details.get('observation_salvage')
            and not entry.match.reusable_tools
            and not conflicted_ids
            and entry.match.salvageable_results
        ):
            kept = batch.select(
                entry,
                [r for r in entry.match.salvageable_results if r.files == () and r.id not in conflicted_ids],
            )
            actions[entry.branch_id] = ap.Salvage(results=kept) if kept else ap.Discard()
        else:
            actions[entry.branch_id] = ap.Discard()

    result = ap.Dispose(actions)
    if saw_nested and parent_branch_id:
        return ap.WithState(result, {NESTED_CHILD_OWNER: parent_branch_id if kept_nested else None})
    return result
