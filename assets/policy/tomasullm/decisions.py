"""TomasuLLM-Vanilla speculative execution policy for AScout (arXiv:2609.38201v2 §3.1, §3.6–§3.7, §5.3, Table 9).

Faithful baseline semantics:
  - Main-agent parity (Table 9): NEVER uses Promote to replace the main agent's own LLM turn.
    The frontier model always decodes its own turn; TomasuLLM only pre-executes tool calls in
    COW overlays and commits validated tool outputs + COW workspace write deltas via
    Salvage/Yield(reuse_tool_result=..., results=...) when V_reuse = V_act & V_dep & V_record & V_effect holds.
  - Strict §3.1 speculation barriers: drafted edits (edit/write) and external network calls
    hit serial barriers (Effect.block); COW isolation permits read/grep/glob/ls and workspace bash
    commands (build/test/search) under workspace_shell_boundary.
  - Dual-path Action Drafter (topK = 2) on outer depth-0 chances (degrading cleanly to 1 when
    capacity is tight), plus multi-step single-path nested run-ahead chains up to depth K = 4 (§5.3)
    with Zero-Remount Adoption:
      * At Authority's Boundary 1 (T1 completes), V_pred(T1) NEVER early-discards B1 (T2) on
        observation polarity mismatch (§3.7): B1 parks once via Yield() until Authority decodes
        its next action, where strict V_reuse decides commit vs Discard.
      * At an inner candidate Boundary 1 (T2 completes inside B1), V_pred(T2) evaluates pass/fail
        polarity against T2's actual outcome inside B1: failure immediately squashes nested B2 (T3),
        while success parks B2 via Yield() inside B1.
      * When B1 commits T2 to Authority and has a surviving nested child B2, B1 settles via
        Yield(reuse_tool_result=[T2], results=...) so AScout's reparent_nested_yielded_children
        adopts B2 (reattached=True) onto Authority's next Chance and retires B1; otherwise B1
        commits via Salvage and cleans up immediately.
  - Strict wrapper canonicalization (V_act): strips redundant leading `cd <workspace> &&` and
    collapses unquoted spaces/tabs while keeping exact command/flag/pipe identity.
"""
from __future__ import annotations

import json
import re
from collections.abc import Mapping, Sequence
from posixpath import normpath
from typing import Any

import ascout_policy as ap
from ascout_policy.guards import (
    bash_commands,
    check_workspace_effect,
    is_scratch_write,
    workspace_shell_boundary,
)

TOOL_RUNAHEAD = 'tool_runahead'
MODEL_ACTION_DRAFT = 'model_action_draft'
NESTED_CHILD_OWNER = 'nested_child_owner'

DRAFTED_EDIT_TOOLS = frozenset({'edit', 'write'})
WORKSPACE_TOOLS = frozenset({'read', 'grep', 'glob', 'ls', 'bash'})
SECONDARY_ACTION_GUIDANCE = (
    'Predict and invoke the distinct second-best non-edit tool call the main agent is likely '
    'to issue next if the single most obvious first choice is not taken (for example, an '
    'alternative targeted test, search, or file inspection step). NEVER issue edit or write '
    'tool calls — only read-only inspection, search, build, or test commands matching '
    'repository conventions (no extra flags, wrappers, or redundant cd prefixes). Keep '
    'reasoning brief and do not run multi-step loops.'
)
HIGH_LATENCY_BINARIES = frozenset({
    'pytest', 'py.test', 'tox', 'nox', 'cargo', 'make', 'cmake', 'ninja', 'bazel',
    'gradle', 'gradlew', 'mvn', 'npm', 'pnpm', 'yarn', 'jest', 'vitest', 'go', 'ctest',
})
CHECK_BINARIES = frozenset({'mypy', 'pyright', 'ruff', 'flake8', 'eslint', 'tsc'})
FAST_BINARIES = frozenset({'rg', 'grep', 'egrep', 'fgrep', 'find', 'cat', 'head', 'tail', 'ls', 'git', 'sed'})
NETWORK_BINARIES = frozenset({
    'curl', 'wget', 'ssh', 'scp', 'rsync', 'nc', 'ncat', 'telnet', 'ftp', 'sftp', 'socat',
})
NETWORK_GIT_SUBCOMMANDS = frozenset({'push', 'pull', 'fetch', 'clone'})
EXTERNAL_BARRIER_BINARIES = frozenset({
    'docker', 'podman', 'kubectl', 'systemctl', 'service', 'reboot', 'shutdown',
})
_QUOTE_OR_SPACE_RE = re.compile(r"""\\.|'[^']*'|"(?:\\.|[^"\\])*"|(?P<ws>[ \t]+)""")
_LEADING_CD_RE = re.compile(
    r"""^\s*cd\s+(?:'([^']+)'|"([^"]+)"|([^\s;&|]+))\s*&&\s*(.+)$""",
    re.DOTALL,
)


def _normalize_shell_command(command: str, workspace: str = '') -> str:
    stripped = command.strip()
    if workspace:
        ws = normpath(workspace)
        match = _LEADING_CD_RE.match(stripped)
        if match:
            target = match.group(1) or match.group(2) or match.group(3)
            if target in ('.', './', '$PWD', '${PWD}') or (
                target.startswith('/') and '..' not in target.split('/') and normpath(target) == ws
            ):
                stripped = match.group(4).strip()
    if '<<' in stripped:
        return stripped
    return _QUOTE_OR_SPACE_RE.sub(lambda m: ' ' if m.group('ws') else m.group(0), stripped)


def _path_within_workspace(path: Any, workspace: str = '') -> bool:
    if not isinstance(path, str) or not path or '\x00' in path or path.startswith('~'):
        return False
    if '..' in path.split('/'):
        return False
    if path.startswith('/'):
        if not workspace:
            return False
        ws = normpath(workspace)
        norm = normpath(path)
        return norm == ws or norm.startswith(ws.rstrip('/') + '/')
    return True


def _normalize_workspace_path(path: str, workspace: str = '') -> str:
    if workspace and path.startswith('/') and '..' not in path.split('/'):
        ws = normpath(workspace)
        norm = normpath(path)
        prefix = ws.rstrip('/') + '/'
        if norm.startswith(prefix):
            return norm[len(prefix):]
    return path


def _is_network_or_external_bash(command: str) -> str | None:
    for words in bash_commands(command):
        if not words:
            continue
        binary = words[0].rsplit('/', 1)[-1]
        operands = words[1:]
        if binary in NETWORK_BINARIES:
            return 'network_access_barrier'
        if binary == 'git':
            sub = next((w for w in operands if not w.startswith('-')), '')
            if sub in NETWORK_GIT_SUBCOMMANDS:
                return 'network_access_barrier'
        if binary in ('pip', 'pip3', 'uv') and any(w in ('install', 'download') for w in operands):
            return 'network_access_barrier'
        if binary == 'cargo' and 'publish' in operands:
            return 'network_access_barrier'
        if binary in EXTERNAL_BARRIER_BINARIES:
            return 'external_effect_boundary'
    return None


def effect_runahead(effect: ap.EffectAction, workspace: str = '') -> ap.Effect:
    if effect.domain == 'net_access' or effect.domain is not None:
        return ap.Effect.block('network_access_barrier')
    if effect.kind == 'tool_execution' and effect.tool in DRAFTED_EDIT_TOOLS:
        return ap.Effect.block('drafted_edit_barrier')
    if effect.kind != 'tool_execution' or effect.tool not in WORKSPACE_TOOLS:
        return ap.Effect.block('non_workspace_tool_barrier')

    args = effect.arguments
    if effect.tool != 'bash':
        path = args.get('path')
        if path is not None and not _path_within_workspace(path, workspace):
            return ap.Effect.deny('outside_workspace_boundary')
        guard = check_workspace_effect(effect)
        return guard if guard.mode is not ap.EffectMode.ALLOW else ap.Effect.allow('cow_isolated_workspace_tool')

    command = args.get('command')
    if not isinstance(command, str) or not command.strip():
        return ap.Effect.deny('invalid_bash_command')
    if not workspace_shell_boundary(command):
        return ap.Effect.deny('outside_workspace_boundary')
    guard = check_workspace_effect(effect)
    if guard.mode is not ap.EffectMode.ALLOW:
        return guard
    barrier = _is_network_or_external_bash(command)
    if barrier is not None:
        return ap.Effect.block(barrier)
    return ap.Effect.allow('cow_isolated_workspace_tool')


def _canonical_tool_key(tool: str | None, arguments: Any, workspace: str = '') -> tuple[str, str] | None:
    if tool not in WORKSPACE_TOOLS or not isinstance(arguments, Mapping):
        return None
    if effect_runahead(ap.EffectAction(kind='tool_execution', tool=tool, arguments=arguments), workspace).mode is not ap.EffectMode.ALLOW:
        return None
    normalized = dict(arguments)
    if tool == 'bash':
        command = normalized.get('command')
        if not isinstance(command, str) or not command.strip():
            return None
        normalized['command'] = _normalize_shell_command(command, workspace)
    elif isinstance(normalized.get('path'), str):
        normalized['path'] = _normalize_workspace_path(normalized['path'], workspace)
    try:
        encoded = json.dumps(normalized, sort_keys=True, separators=(',', ':'), ensure_ascii=False)
    except (TypeError, ValueError):
        return None
    return tool, encoded


def _dispatch_weight(tool: str | None, arguments: Mapping[str, Any]) -> int:
    if tool != 'bash':
        return 5 if tool in (None, 'model', 'model_inference') else 1
    command = arguments.get('command')
    if not isinstance(command, str) or not command.strip():
        return 5
    weights: list[int] = []
    for words in bash_commands(command):
        if not words:
            continue
        binary = words[0].rsplit('/', 1)[-1]
        head = [w.rsplit('/', 1)[-1] for w in words[:4]]
        if (
            binary in HIGH_LATENCY_BINARIES
            or words[0].endswith('/test')
            or (binary in ('python', 'python3') and any(w in ('pytest', 'unittest') for w in head))
        ):
            weights.append(30)
        elif binary in CHECK_BINARIES or (binary in ('python', 'python3') and any(w in ('mypy', 'compileall') for w in head)):
            weights.append(3)
        elif binary in FAST_BINARIES:
            weights.append(1)
        else:
            weights.append(5)
    return max(weights, default=5)


def select_weighted(
    pending_chances: list[ap.PendingChance],
    scheduling: ap.SchedulingView,
    policy_config: Mapping[str, Any],
) -> list[str]:
    budget = min(
        policy_config['max_select_batch'],
        policy_config['max_active_candidates'] - scheduling.active_candidate_count,
    )
    if budget <= 0:
        return []

    ema = {1: 250.0, 3: 750.0, 5: 1250.0, 30: 7500.0}
    for entry in scheduling.authority_recent_actions:
        start = entry.started_at_ms
        if entry.kind == 'tool_execution' and start is not None and entry.timestamp_ms >= start:
            weight = _dispatch_weight(entry.tool_name, entry.arguments)
            ema[weight] += 0.25 * (entry.timestamp_ms - start - ema[weight])

    def priority(chance: ap.PendingChance) -> tuple[float, int, str]:
        weight = _dispatch_weight(chance.tool_name, chance.arguments)
        return -(weight * ema[weight]), -chance.assumption_depth, chance.chance_id

    return [chance.chance_id for chance in sorted(pending_chances, key=priority)[:budget]]


def admit_tool_runahead(op: ap.AdmitOp, branch: ap.BranchView, policy_config: Mapping[str, Any]) -> bool:
    if op.name != 'bash':
        return False
    if branch.assumption_depth >= policy_config['chain_depth']:
        return False
    if effect_runahead(ap.EffectAction(kind='tool_execution', tool=op.name, arguments=op.arguments)).mode is not ap.EffectMode.ALLOW:
        return False
    # Only speculate high-latency tools (pytest, bin/test, cargo, make, etc.) up to chain_depth (K=4).
    return _dispatch_weight(op.name, op.arguments) >= 30


def admit_model_draft(branch: ap.BranchView) -> bool:
    return not branch.is_candidate and branch.assumption_depth == 0


def _remaining_slots(
    runtime: ap.RuntimeView,
    active_branches: Sequence[ap.CandidateSummary],
    policy_config: Mapping[str, Any],
) -> int:
    protection = runtime.capabilities.get('effect_protection') or {}
    if protection.get('fs_cow') is not True:
        return 0
    return max(0, int(policy_config['max_live_candidates']) - len(active_branches))


def _env_state_digest(history: ap.History, workspace: str = '') -> str:
    modified_files: list[str] = []
    recent_tools: list[str] = []
    for entry in history:
        if entry.kind != 'tool_execution' or not entry.tool_name:
            continue
        args = entry.arguments
        if entry.tool_name in DRAFTED_EDIT_TOOLS:
            path = args.get('path')
            if isinstance(path, str) and path:
                norm = _normalize_workspace_path(path, workspace)
                if norm in modified_files:
                    modified_files.remove(norm)
                modified_files.append(norm)
        arg_summary = ''
        if entry.tool_name == 'bash' and isinstance(args.get('command'), str):
            arg_summary = _normalize_shell_command(args['command'], workspace)[:120]
        elif isinstance(args.get('path'), str):
            arg_summary = _normalize_workspace_path(args['path'], workspace)[:120]
        elif isinstance(args.get('pattern'), str):
            arg_summary = str(args['pattern'])[:120]
        status = f'exit={entry.exit_code}' if entry.exit_code is not None else (
            'error' if entry.is_error else 'ok'
        )
        recent_tools.append(f'{entry.tool_name}({arg_summary}) [{status}]')
    lines = [
        f'Workspace (cwd): {workspace or "(unknown)"}',
        'Allowed speculative tools: read(path, offset?, limit?), grep(pattern, path?), '
        'glob(pattern, path?), ls(path?), bash(command) [edit/write are speculation barriers]',
        f'Recently modified files: {", ".join(modified_files[-8:]) or "(none)"}',
        f'Recent tool calls: {"; ".join(recent_tools[-6:]) or "(none)"}',
    ]
    return '\n'.join(lines)


def predict_tool_runahead(
    chance: ap.ChanceInfo,
    branch: ap.BranchView,
    history: ap.History,
    runtime: ap.RuntimeView,
    active_branches: Sequence[ap.CandidateSummary],
    capabilities: ap.Capabilities | None,
    policy_config: Mapping[str, Any],
    workspace: str = '',
) -> ap.PredictBatch | ap.WithState[ap.PredictBatch] | ap.Abstain:
    slots = _remaining_slots(runtime, active_branches, policy_config)
    if capabilities is None or slots <= 0:
        return ap.Abstain('drafter_or_protected_slot_unavailable')
    recent = [
        f'{entry.tool_name or entry.role or entry.kind}: {(entry.output_text or entry.content)[:300]}'
        for entry in history
    ]
    env_digest = _env_state_digest(history, workspace)
    provider, model = policy_config['obs_drafter_model'].split('/', 1)
    prompt = (
        'Predict the next model-visible tool observation. Return only a JSON object with '
        '"text" (concise predicted tool output) and "is_error" (boolean pass/fail status). Do not draft an action.\n'
        f'Environment state digest:\n{env_digest}\n'
        f'Recent history:\n{chr(10).join(recent)}\n'
        f'In-flight {chance.tool_name}: {json.dumps(dict(chance.arguments), ensure_ascii=False)[:4096]}'
    )
    try:
        response = capabilities.model_complete({
            'provider': provider,
            'model': model,
            'prompt': prompt,
            'max_tokens': 1024,
        })
        text = response['text']
        if isinstance(text, str):
            text = text.strip()
            if text.startswith('```') and text.endswith('```'):
                text = text.partition('\n')[2][:-3]
        draft = json.loads(text)
    except (KeyError, OSError, RuntimeError, TypeError, ValueError):
        return ap.Abstain('observation_draft_unavailable')
    if not isinstance(draft, dict) or type(draft.get('is_error')) is not bool or not isinstance(draft.get('text'), str):
        return ap.Abstain('invalid_observation_draft')
    payload = ap.ToolOutput(text=draft['text'], is_error=draft['is_error'])
    is_outer = not branch.is_candidate and branch.assumption_depth == 0
    proposals = [
        ap.Proposal(
            payload=payload,
            provenance=ap.Provenance(source='draft_model', label=TOOL_RUNAHEAD, extra={'rank': 1}),
        ),
    ]
    if is_outer and slots >= 2:
        proposals.append(ap.Proposal(
            payload=payload,
            provenance=ap.Provenance(source='draft_model', label=TOOL_RUNAHEAD, extra={'rank': 2}),
            candidate_guidance=SECONDARY_ACTION_GUIDANCE,
        ))
    batch = ap.PredictBatch(proposals)
    if branch.is_candidate and branch.branch_id:
        return ap.WithState(batch, {NESTED_CHILD_OWNER: branch.branch_id})
    return batch


def predict_model_action(
    runtime: ap.RuntimeView,
    active_branches: Sequence[ap.CandidateSummary],
    policy_config: Mapping[str, Any],
) -> ap.PredictBatch | ap.Abstain:
    slots = _remaining_slots(runtime, active_branches, policy_config)
    if slots <= 0:
        return ap.Abstain('protected_slot_unavailable')
    proposals = [
        ap.Proposal(
            provenance=ap.Provenance(source='draft_model', label=MODEL_ACTION_DRAFT, extra={'rank': 1}),
        ),
    ]
    if slots >= 2:
        proposals.append(ap.Proposal(
            provenance=ap.Provenance(source='draft_model', label=MODEL_ACTION_DRAFT, extra={'rank': 2}),
            candidate_guidance=SECONDARY_ACTION_GUIDANCE,
        ))
    return ap.PredictBatch(proposals)


def extent_runahead(
    progress: ap.Progress,
    semantic_facts: ap.SemanticFacts,
    result_facts: ap.ResultFacts,
) -> ap.Extent:
    # Stop after the first completed tool so each chain link pre-executes one candidate tool call
    # for exact V_reuse settlement while nested tool_runahead extends deeper steps (T2 -> T3 -> T4).
    if result_facts.completed_tools:
        return ap.Extent.STOP
    if progress.phase is ap.Phase.MODEL_INFERENCE:
        return ap.Extent.CONTINUE
    if progress.phase is ap.Phase.TOOL_EXECUTION and semantic_facts.next_action_name in WORKSPACE_TOOLS:
        return ap.Extent.CONTINUE
    return ap.Extent.STOP


def _observation_polarity(result: Any) -> bool | None:
    if not isinstance(result, Mapping):
        return None
    if result.get('source_truncated') or result.get('simulated'):
        return None
    details = result.get('details')
    if isinstance(details, Mapping) and details.get('source_truncated'):
        return None
    if 'is_error' in result:
        error = result['is_error']
    elif 'isError' in result:
        error = result['isError']
    elif type(result.get('exit_code')) is int:
        error = result['exit_code'] != 0
    else:
        return None
    return error if type(error) is bool else None


def _is_tool_runahead(proposal: ap.ProposalView, candidate: ap.CandidateFacts) -> bool:
    if proposal.rule_name == TOOL_RUNAHEAD or proposal.label == TOOL_RUNAHEAD:
        return True
    if proposal.rule_name == MODEL_ACTION_DRAFT or proposal.label == MODEL_ACTION_DRAFT:
        return False
    if candidate.speculation_kind == 'tool_execution':
        return True
    if candidate.speculation_kind == 'model_inference':
        return False
    return isinstance(proposal.payload, Mapping) and 'content' in proposal.payload


def _net_clean(evidence: Any) -> bool:
    if not isinstance(evidence, Mapping):
        return True
    net = evidence.get('action_net_accesses')
    if net is None:
        return True
    return isinstance(net, Mapping) and net.get('truncated') is False and not net.get('accesses')


def _in_flight_call(candidate: ap.CandidateFacts) -> Mapping[str, Any] | None:
    # Inspect candidate.active_tools ONLY (never fall back to candidate.tool_calls).
    if len(candidate.active_tools) == 1:
        active = candidate.active_tools[0]
        return {'name': active.get('tool_name') or active.get('name'), 'arguments': active.get('arguments')}
    return None


def _park_tool_runahead(
    proposal: ap.ProposalView,
    candidate: ap.CandidateFacts,
    authority: ap.CandidateFacts,
    authority_outcome: Any,
    candidate_results: Sequence[ap.ToolRecord],
    action_reads: ap.ActionReads,
    action_writes: ap.ActionWrites,
    action_freshness: ap.ActionFreshness,
    authority_suffix: ap.AuthoritySuffix,
) -> ap.Match:
    """Boundary 1 of tool_runahead (parent tool completed; parent has not decoded next model turn).

    TomasuLLM §3.7 semantics:
      - Outer B1 (parent is authority): V_pred(T1) NEVER early-discards B1 (T2) on observation
        polarity mismatch; if B1 is clean and fresh, park once via Yield() until Authority's
        next model_inference emits a_next for strict V_reuse.
      - Nested B2 (parent is candidate B1): evaluate V_pred(T2) pass/fail polarity against T2's
        actual outcome inside B1. If V_pred(T2) fails, squash B2 immediately via Discard(); if
        it holds and B2 is fresh, park B2 via Yield() inside B1 for Zero-Remount Adoption.
    """
    is_nested = authority.branch.is_candidate or candidate.branch.assumption_depth >= 2
    actual_err = _observation_polarity(authority_outcome)
    pred_err = _observation_polarity(proposal.payload)
    v_pred_polarity = actual_err is not None and pred_err is not None and actual_err == pred_err
    details: dict[str, Any] = {
        'mode': TOOL_RUNAHEAD,
        'is_nested': is_nested,
        'v_pred_polarity': v_pred_polarity,
        'park_for_next_turn': False,
    }
    parent_writes = authority_suffix.action_writes
    if (
        (is_nested and not v_pred_polarity)
        or candidate.yielded
        or candidate.reattached
        or authority_suffix.truncated
        or any(entry.get('kind') == 'tool_execution' for entry in authority_suffix.active_actions)
        or (parent_writes is not None and parent_writes.truncated)
        or action_reads.truncated
        or action_writes.truncated
    ):
        return ap.Match.incompatible(details)

    tools = [entry for entry in candidate_results if entry.kind == 'tool_execution']
    if tools:
        if not action_freshness.available:
            return ap.Match.incompatible(details)
        reads_by_id = {entry.action_id: entry for entry in action_reads.by_action}
        writes_by_id = {entry.action_id: entry for entry in action_writes.by_action}
        for entry in tools:
            aid = entry.action_id
            evidence = entry.evidence if isinstance(entry.evidence, Mapping) else {}
            if (
                not aid
                or entry.source_truncated
                or any(evidence.get(flag) for flag in ('simulated', 'source_truncated'))
                or not _net_clean(evidence)
                or not action_freshness.is_fresh(aid)
                or action_freshness.has_waw_conflict(aid)
            ):
                return ap.Match.incompatible(details)
            read_rec = reads_by_id.get(aid)
            write_rec = writes_by_id.get(aid)
            if (read_rec is not None and read_rec.truncated) or (write_rec is not None and write_rec.truncated):
                return ap.Match.incompatible(details)

    if tools or candidate.active_tools or candidate.branch.status is ap.BranchStatusKind.RUNNING:
        details['park_for_next_turn'] = True
    return ap.Match.incompatible(details)


def _match_tool_reuse(
    mode: str,
    candidate: ap.CandidateFacts,
    authority: ap.CandidateFacts,
    candidate_results: Sequence[ap.ToolRecord],
    action_reads: ap.ActionReads,
    action_writes: ap.ActionWrites,
    action_freshness: ap.ActionFreshness,
    authority_suffix: ap.AuthoritySuffix,
    workspace: str,
) -> ap.Match:
    """Strict V_reuse = V_act & V_dep & V_record & V_effect validation for exact tool commit.

    Allows adopted nested branches (candidate.reattached == True) while enforcing full
    action_freshness (which incorporates unclosed_ancestor_writes) and single-turn settlement.
    """
    details: dict[str, Any] = {'mode': mode, 'wait_for_tool': False}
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
    call = calls[0]
    target = call.get('id')
    target_key = _canonical_tool_key(call.get('name'), call.get('arguments'), workspace)
    if target_key is None or not isinstance(target, str) or not target or target in authority.claimed_targets:
        return ap.Match.incompatible(details)

    tools = [entry for entry in candidate_results if entry.kind == 'tool_execution']
    if not tools:
        in_flight = _in_flight_call(candidate)
        if in_flight is not None and (parent_writes is None or not parent_writes.paths):
            in_flight_key = _canonical_tool_key(in_flight.get('name'), in_flight.get('arguments'), workspace)
            if in_flight_key is not None and in_flight_key == target_key:
                details['wait_for_tool'] = True
        return ap.Match.incompatible(details)

    if len(tools) != 1 or candidate.active_tools:
        return ap.Match.incompatible(details)

    source = tools[0]
    aid = source.action_id
    source_key = _canonical_tool_key(source.tool_name, source.arguments, workspace)
    if source_key is None or source_key != target_key:
        return ap.Match.incompatible(details)

    reads = next((entry for entry in action_reads.by_action if entry.action_id == aid), None)
    v_dep = (
        action_freshness.available
        and action_freshness.is_fresh(aid)
        and not action_freshness.raw_deps_for(aid)
        and not action_freshness.waw_deps_for(aid)
        and not action_freshness.has_waw_conflict(aid)
        and (reads is None or not reads.truncated)
    )
    evidence = source.evidence if isinstance(source.evidence, Mapping) else {}
    v_record = (
        bool(aid)
        and not source.source_truncated
        and source.result is not None
        and source.status in (ap.ActionStatus.SUCCEEDED, ap.ActionStatus.FAILED)
        and not any(evidence.get(flag) for flag in ('simulated', 'source_truncated', 'reused_tool_result'))
        and aid not in candidate.reused_source_actions
        and aid not in candidate.yielded_action_ids
    )
    if not (v_dep and v_record and _net_clean(evidence)):
        return ap.Match.incompatible(details)

    write_rec = next((entry for entry in action_writes.by_action if entry.action_id == aid), None)
    if write_rec is not None and write_rec.truncated:
        return ap.Match.incompatible(details)
    raw_pub = write_rec.published_paths if write_rec is not None else action_writes.published_paths
    raw_unpub = write_rec.unpublished_paths if write_rec is not None else action_writes.unpublished_paths
    pub_writes = tuple(p for p in raw_pub if not is_scratch_write(p, workspace))
    unpub_writes = tuple(p for p in raw_unpub if not is_scratch_write(p, workspace))
    if unpub_writes:
        return ap.Match.incompatible(details)

    salvageable: list[ap.DeliveredResult] = []
    if pub_writes:
        if write_rec is None or source.status is not ap.ActionStatus.SUCCEEDED:
            return ap.Match.incompatible(details)
        salvageable.append(ap.DeliveredResult(
            id=aid,
            notification='Exact-matched COW workspace write transferred.',
            files=pub_writes,
        ))

    return ap.Match.incompatible(
        details,
        reusable_tools=[
            ap.ToolReuse(sources=(ap.ToolReuseSource(action_id=aid),), target_action_id=target),
        ],
        salvageable_results=salvageable,
    )


def match_runahead(
    proposal: ap.ProposalView,
    candidate: ap.CandidateFacts,
    authority: ap.CandidateFacts,
    authority_outcome: Any,
    candidate_results: Sequence[ap.ToolRecord],
    action_reads: ap.ActionReads,
    action_writes: ap.ActionWrites,
    action_freshness: ap.ActionFreshness,
    authority_suffix: ap.AuthoritySuffix,
    workspace: str,
) -> ap.Match:
    is_tool_runahead = _is_tool_runahead(proposal, candidate)
    if (
        is_tool_runahead
        and not candidate.yielded
        and not candidate.reattached
        and not candidate.tool_reuse_eligible
    ):
        return _park_tool_runahead(
            proposal,
            candidate,
            authority,
            authority_outcome,
            candidate_results,
            action_reads,
            action_writes,
            action_freshness,
            authority_suffix,
        )
    return _match_tool_reuse(
        TOOL_RUNAHEAD if is_tool_runahead else MODEL_ACTION_DRAFT,
        candidate,
        authority,
        candidate_results,
        action_reads,
        action_writes,
        action_freshness,
        authority_suffix,
        workspace,
    )


def dispose_runahead(
    candidates: list[ap.DisposeCandidate],
    parent_branch_id: str = '',
) -> ap.Dispose | ap.WithState[ap.Dispose]:
    # Main-agent parity (TomasuLLM Table 9): never Promote to replace the main agent's LLM turn.
    actions: dict[str, ap.Disposition] = {}
    claimed_targets: set[str] = set()
    saw_nested = False
    kept_nested = False
    for entry in candidates:
        details = entry.match.details or {}
        is_nested = bool(details.get('is_nested'))
        saw_nested = saw_nested or is_nested
        conflicted_ids = {
            aid for aid, writers in entry.action_writer_conflicts.items() if writers
        }
        salvage_by_id = {result.id: result for result in entry.match.salvageable_results}
        reuses: list[ap.ToolReuse] = []
        delivered: list[ap.DeliveredResult] = []
        for reuse in entry.match.reusable_tools:
            target = reuse.target_action_id
            if target in claimed_targets:
                continue
            if any(source.action_id in conflicted_ids for source in reuse.sources):
                continue
            claimed_targets.add(target)
            reuses.append(reuse)
            for source in reuse.sources:
                result = salvage_by_id.get(source.action_id)
                if result is not None:
                    delivered.append(result)
        if reuses:
            has_nested_child = (
                bool(entry.branch_id)
                and entry.candidate.branch.policy_state.get(NESTED_CHILD_OWNER) == entry.branch_id
            )
            if has_nested_child:
                # Yield(reuse) commits this tool while keeping the branch alive until Authority's
                # next Chance adopts its nested child(ren) via reparent_nested_yielded_children.
                actions[entry.branch_id] = ap.Yield(results=delivered, reuse_tool_result=reuses)
            else:
                actions[entry.branch_id] = ap.Salvage(results=delivered, reuse_tool_result=reuses)
        elif details.get('wait_for_tool') and not entry.is_finished:
            actions[entry.branch_id] = ap.Wait()
        elif (
            details.get('park_for_next_turn')
            and not entry.yielded
            and not conflicted_ids
            and (not entry.is_finished or bool(entry.candidate_results))
        ):
            actions[entry.branch_id] = ap.Yield()
            if is_nested:
                kept_nested = True
        else:
            actions[entry.branch_id] = ap.Discard()

    result = ap.Dispose(actions)
    if saw_nested and parent_branch_id:
        return ap.WithState(result, {NESTED_CHILD_OWNER: parent_branch_id if kept_nested else None})
    return result
