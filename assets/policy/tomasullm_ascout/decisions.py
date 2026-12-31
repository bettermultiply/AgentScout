"""TomasuLLM+AScout: Main-agent parity (Promote = 0) upgraded with AScout substrate mechanisms.

Upgrades TomasuLLM-Vanilla cleanly while preserving 100% main-agent parity:
  1. COW past the §3.1 edit/write barrier (`fs_write: allow`):
     `WORKSPACE_TOOLS` includes `edit` and `write` alongside `read`/`grep`/`glob`/`ls`/`bash`
     (while keeping strict `workspace_shell_boundary` and external network/service barriers),
     transferring COW `DeliveredResult.files` on exact validated `ToolReuse`.
  2. Lossless `V_reuse` powered by AScout's deep verification & eBPF modules:
     - Strips non-semantic `timeout` on completed non-timed-out `bash` commands (rejects TIMED_OUT).
     - Normalizes `cd <workspace> &&`, whitespace, harmless `2>&1`, and trailing `| tail`/`| head`
       filters via `output_position='pipe'` when candidate succeeded without truncation.
     - Reuses `ascout_policy.verification` + `ascout_policy.verification_matcher` (`DEFAULT_REGISTRY` /
       `registry_with_runner_specs`, `match_verification_calls`, `covers_verification`,
       `verification_pipe_filter`) for lossless test coverage reuse across flags/filters.
     - Supports cross-turn `session_reusable_tools` validated against eBPF `action_freshness`,
       `action_reads`, and `unchanged_overlaps` (zero stale reuse; reverted writes never taint).
  3. eBPF `action_writes`-triggered static post-edit test run-ahead (`RepoProfile` / `RepoTestIndex`):
     when Authority modified workspace files in the previous turn, injects a zero-LLM-latency
     post-edit test proposal alongside the raw-prompt LLM drafter in `PredictBatch`.
  4. Depth-4 nested `tool_runahead` + Zero-Remount Adoption (`NESTED_CHILD_OWNER`) + deduplicated
     non-binary read-only/test observation `Salvage` (`ReadonlySalvageBatch` + `truncate_text`).
  5. Active `rebalance` preemption so waiting high-latency `tool_runahead` never starves behind
     lower-priority running drafts when active candidate slots are saturated.
"""
from __future__ import annotations

import json
import os
import re
import shlex
import subprocess
from collections.abc import Mapping, Sequence
from pathlib import Path
from posixpath import normpath
from typing import Any

import ascout_policy as ap
from ascout_policy.guards import (
    bash_commands,
    check_workspace_effect,
    is_scratch_write,
    is_workspace_write,
    last_turn_authority_tools,
    paths_overlap,
    record_wrote_workspace,
    workspace_shell_boundary,
)
from ascout_policy.info_match import is_readonly_action
from ascout_policy.readonly_salvage import ReadonlySalvageBatch, truncate_text
from ascout_policy.repo_profile import RepoProfile, detect_python_test_entry
from ascout_policy.repo_test_index import RepoTestIndex
from ascout_policy.shell_parse import entry_output, iter_shell_tokens, may_expose_environment
from ascout_policy.shell_split import split_pipeline_stages, top_level_statements
from ascout_policy.verification import (
    _mutating_git_command,
    contains_verification,
    covers_verification,
    is_non_mutating_verification,
    is_verification_call,
    match_verification_calls,
    normalize_verification_command,
    verification_entry_outcome,
    verification_outcome,
    verification_output_covers,
    verification_pipe_filter,
    verification_tail,
)
from ascout_policy.verification_matcher import (
    CachedRun,
    DEFAULT_REGISTRY,
    _join_continuations,
    registry_with_runner_specs,
)

TOOL_RUNAHEAD = 'tool_runahead'
MODEL_ACTION_DRAFT = 'model_action_draft'
POST_EDIT_TEST = 'post_edit_test'
NESTED_CHILD_OWNER = 'nested_child_owner'
PENDING_HIGH_LATENCY_KEY = 'pending_high_latency_runahead'

EDIT_TOOLS = frozenset({'edit', 'write'})
WORKSPACE_TOOLS = frozenset({'read', 'grep', 'glob', 'ls', 'edit', 'write', 'bash'})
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
_TRAILING_STDERR_MERGE_RE = re.compile(r'\s+2>&1\s*$')
_TRAILING_SLICE_PIPE_RE = re.compile(
    r'^(?P<base>.+?)\s*(?:2>&1\s*)?\|\s*(?P<filter>(?:tail|head)(?:\s+(?:-n\s*\+?\d+|-\d+|-c\s*\+?\d+|-q|--quiet))?)\s*$',
    re.DOTALL,
)
_SIMPLE_SLICE_PIPE_RE = re.compile(
    r'^(?P<base>.+?)(?P<merge>\s+2>&1)?\s*\|\s*(?P<filter>(?P<kind>tail|head)(?:\s+(?:-n\s*(?P<n1>\d+)|-(?P<n2>\d+)))?)\s*$',
    re.DOTALL,
)
_OBS_HEADER = 'Reference\nVerified speculative observation'
_INDEX_CACHE: dict[str, RepoTestIndex] = {}


def _normalize_shell_command(command: str, workspace: str = '', *, strip_stderr_merge: bool = True) -> str:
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
    normalized = _QUOTE_OR_SPACE_RE.sub(lambda m: ' ' if m.group('ws') else m.group(0), stripped).strip()
    if strip_stderr_merge:
        normalized = _TRAILING_STDERR_MERGE_RE.sub('', normalized).strip()
    return normalized


def _split_trailing_slice_pipe(command: str, workspace: str = '') -> tuple[str, str] | None:
    """Split `<base> [2>&1] | tail/head ...` when `<base>` is an unfiltered command."""
    normalized = _normalize_shell_command(command, workspace, strip_stderr_merge=False)
    if '\n' in normalized or '<<' in normalized:
        return None
    m = _TRAILING_SLICE_PIPE_RE.match(normalized)
    if not m:
        return None
    raw_base = m.group('base').strip()
    if any(tok['operator'] in ('|', '>', '>>', '&>', '&>>', ';', '&', '\n') for tok in iter_shell_tokens(raw_base)):
        return None
    base = _normalize_shell_command(raw_base, workspace, strip_stderr_merge=True)
    pipe_filter = m.group('filter').strip()
    if not base or not pipe_filter:
        return None
    return base, pipe_filter


def _parse_trailing_slice(command: str, workspace: str = '') -> tuple[str, bool, str, int, str] | None:
    """Parse `<unfiltered_base> [2>&1] | (tail|head) (-N|-n N)` for lossless narrowing comparison."""
    normalized = _normalize_shell_command(command, workspace, strip_stderr_merge=False)
    if '\n' in normalized or '<<' in normalized:
        return None
    m = _SIMPLE_SLICE_PIPE_RE.match(normalized)
    if not m:
        return None
    raw_base = m.group('base').strip()
    if any(tok['operator'] in ('|', '>', '>>', '&>', '&>>', ';', '&', '\n') for tok in iter_shell_tokens(raw_base)):
        return None
    limit = int(m.group('n1') or m.group('n2') or 10)
    if limit <= 0:
        return None
    base = _normalize_shell_command(raw_base, workspace, strip_stderr_merge=True)
    if not base:
        return None
    return base, bool(m.group('merge')), m.group('kind'), limit, m.group('filter').strip()


def _single_verification_statement(command: str, workspace: str = '') -> str | None:
    """Return the single non-`cd` statement when `command` is a single non-mutating verification check."""
    if not isinstance(command, str) or not command.strip() or not is_non_mutating_verification(command):
        return None
    stmts = top_level_statements(command)
    if not stmts:
        return None
    ws = normpath(workspace) if workspace else ''
    idx = 0
    while idx + 1 < len(stmts):
        sep, stmt = stmts[idx]
        next_sep, _ = stmts[idx + 1]
        if sep not in (None, '&&') or next_sep != '&&':
            return None
        try:
            words = shlex.split(stmt, comments=True)
        except ValueError:
            return None
        if len(words) != 2 or words[0] != 'cd' or words[1].startswith('-'):
            return None
        if ws and words[1].startswith('/'):
            target_dir = normpath(words[1])
            if target_dir != ws and not target_dir.startswith(ws.rstrip('/') + '/'):
                return None
        idx += 1
    if stmts[idx][0] not in (None, '&&'):
        return None
    stmt = stmts[idx][1]
    if any(tok['operator'] in ('>', '>>', '&>', '&>>') for tok in iter_shell_tokens(stmt)):
        return None
    return stmt


def _is_broader_suite_blocking_narrow_test(in_cmd: str, auth_cmd: str) -> bool:
    """Return True if `in_cmd` is a broad full-repo/directory sweep while `auth_cmd` asks for a narrow test."""
    in_norm = normalize_verification_command(in_cmd)
    auth_norm = normalize_verification_command(auth_cmd)
    if in_norm is None or auth_norm is None:
        return False
    in_name, in_args, in_targets_raw = in_norm
    auth_name, auth_args, auth_targets_raw = auth_norm
    if in_name != auth_name:
        return False
    in_targets = in_targets_raw[0] if isinstance(in_targets_raw, tuple) else in_targets_raw
    auth_targets = auth_targets_raw[0] if isinstance(auth_targets_raw, tuple) else auth_targets_raw

    def has_filter(args: Sequence[str]) -> bool:
        return any(a in ('-k', '-m') or a.startswith(('-k', '-m')) for a in args)

    in_filtered = has_filter(in_args)
    auth_filtered = has_filter(auth_args)

    if in_targets is not None and auth_targets is not None:
        def is_broad_dir(target: str) -> bool:
            return '::' not in target and not target.endswith('.py')

        if not in_targets and not in_filtered and (bool(auth_targets) or auth_filtered):
            return True
        if in_targets and all(is_broad_dir(t) for t in in_targets) and not in_filtered:
            auth_is_narrow_file = any(not is_broad_dir(t) for t in auth_targets)
            if (auth_is_narrow_file or auth_filtered) and (in_targets != auth_targets or auth_filtered):
                return True
        return False

    def positional_targets(name: str, args: Sequence[str]) -> tuple[str, ...]:
        start = 1 if name == 'python' and args and args[0].endswith('.py') else 0
        if name in ('cargo', 'go', 'make', 'npm', 'pnpm', 'yarn', 'mvn', 'gradle', 'gradlew') and args:
            start = 1
        return tuple(a for a in args[start:] if a and not a.startswith('-'))

    in_pos = positional_targets(in_name, in_args)
    auth_pos = positional_targets(auth_name, auth_args)
    return not in_pos and not in_filtered and (bool(auth_pos) or auth_filtered)


def _in_flight_output_compatible(in_cmd: str, auth_cmd: str, workspace: str = '') -> bool:
    """Return True iff in-flight `in_cmd` can satisfy `auth_cmd` upon completion without stalling."""
    in_stmt = _single_verification_statement(in_cmd, workspace)
    auth_stmt = _single_verification_statement(auth_cmd, workspace)
    if in_stmt is None or auth_stmt is None:
        return False
    if _is_broader_suite_blocking_narrow_test(in_cmd, auth_cmd):
        return False
    in_stages = split_pipeline_stages(in_stmt)
    auth_stages = split_pipeline_stages(auth_stmt)
    if not in_stages or not auth_stages:
        return False
    if len(in_stages) == 1:
        if len(auth_stages) == 1:
            return True
        return (
            _split_trailing_slice_pipe(auth_cmd, workspace) is not None
            or verification_pipe_filter(in_cmd, auth_cmd, workspace, output_text='', truncated=False, succeeded=True) is not None
        )
    if len(auth_stages) == 1:
        return False
    if verification_output_covers(in_cmd, auth_cmd):
        return True
    in_slice = _parse_trailing_slice(in_cmd, workspace)
    auth_slice = _parse_trailing_slice(auth_cmd, workspace)
    if in_slice is not None and auth_slice is not None:
        in_base, in_merge, in_kind, in_limit, _ = in_slice
        auth_base, auth_merge, auth_kind, auth_limit, _ = auth_slice
        return (
            in_base == auth_base
            and in_merge == auth_merge
            and in_kind == auth_kind
            and in_limit >= auth_limit
        )
    return False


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
    """Allow workspace tools (including edit/write under COW); block network and external effects."""
    if effect.domain is not None:
        return ap.Effect.block('network_access_barrier')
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
    if workspace:
        for words in bash_commands(command):
            if len(words) >= 2 and words[0] == 'cd' and words[1].startswith('/') and not _path_within_workspace(words[1], workspace):
                return ap.Effect.deny('outside_workspace_boundary')
    guard = check_workspace_effect(effect)
    if guard.mode is not ap.EffectMode.ALLOW:
        return guard
    barrier = _is_network_or_external_bash(command)
    if barrier is not None:
        return ap.Effect.block(barrier)
    return ap.Effect.allow('cow_isolated_workspace_tool')


def _canonical_tool_key(
    tool: str | None,
    arguments: Any,
    workspace: str = '',
    *,
    strip_timeout: bool = True,
) -> tuple[str, str] | None:
    if tool not in WORKSPACE_TOOLS or not isinstance(arguments, Mapping):
        return None
    if effect_runahead(ap.EffectAction(kind='tool_execution', tool=tool, arguments=arguments), workspace).mode is not ap.EffectMode.ALLOW:
        return None
    normalized = dict(arguments)
    if tool == 'bash':
        command = normalized.get('command')
        if not isinstance(command, str) or not command.strip():
            return None
        if strip_timeout:
            normalized.pop('timeout', None)
        normalized['command'] = _normalize_shell_command(command, workspace)
    elif isinstance(normalized.get('path'), str):
        normalized['path'] = _normalize_workspace_path(normalized['path'], workspace)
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
    policy_state: ap.PolicyState,
    policy_config: Mapping[str, Any],
) -> list[str] | ap.WithState[list[str]]:
    budget = min(
        int(policy_config['max_select_batch']),
        int(policy_config['max_active_candidates']) - scheduling.active_candidate_count,
    )
    ema = {1: 250.0, 3: 750.0, 5: 1250.0, 30: 7500.0}
    for entry in scheduling.authority_recent_actions:
        start = entry.started_at_ms
        if entry.kind == 'tool_execution' and start is not None and entry.timestamp_ms >= start:
            weight = _dispatch_weight(entry.tool_name, entry.arguments)
            ema[weight] += 0.25 * (entry.timestamp_ms - start - ema[weight])

    def priority(chance: ap.PendingChance) -> tuple[float, int, str]:
        weight = _dispatch_weight(chance.tool_name, chance.arguments)
        return -(weight * ema[weight]), chance.assumption_depth, chance.chance_id

    ordered = sorted(pending_chances, key=priority)
    selected = [chance.chance_id for chance in ordered[:max(0, budget)]]
    selected_set = set(selected)
    waiting_high_latency = any(
        chance.chance_id not in selected_set and _dispatch_weight(chance.tool_name, chance.arguments) >= 30
        for chance in ordered
    )
    if waiting_high_latency != bool(policy_state.get(PENDING_HIGH_LATENCY_KEY)):
        return ap.WithState(selected, {PENDING_HIGH_LATENCY_KEY: waiting_high_latency})
    return selected


def _candidate_priority_key(
    summary: ap.CandidateSummary,
    enriched: ap.CandidateSummary | None,
) -> tuple[int, int, int, int, str]:
    """Lower tuple = lower priority (preempt first).

    Tier 2: outer tool_runahead / post_edit_test / actively running high-latency tool.
    Tier 1: nested tool_runahead (depth >= 2).
    Tier 0: lower-priority model_action_draft (rank 2 before rank 1).
    """
    info = enriched or summary
    prov = info.proposal_provenance or summary.proposal_provenance or {}
    label = prov.get('label')
    extra = prov.get('extra') if isinstance(prov.get('extra'), Mapping) else {}
    rank = int(extra.get('rank', 1) or 1)
    depth = info.assumption_depth if enriched is not None else summary.assumption_depth
    active_tools = info.active_tools or summary.active_tools
    running_high_latency = any(
        _dispatch_weight(t.get('tool_name') or t.get('name'), t.get('arguments') or {}) >= 30
        for t in active_tools
        if isinstance(t, Mapping)
    )
    is_tool_spec = (
        label in (TOOL_RUNAHEAD, POST_EDIT_TEST)
        or (info.speculation_kind or summary.speculation_kind) == 'tool_execution'
        or running_high_latency
    )
    if is_tool_spec:
        tier = 2 if depth <= 1 else 1
    else:
        tier = 0
    return (tier, -depth, -rank, int(summary.started_at_ms or 0), summary.branch_id)


def rebalance_runahead(
    active: Sequence[ap.CandidateSummary],
    paused: Sequence[ap.CandidateSummary],
    scheduling: ap.SchedulingView,
    policy_state: ap.PolicyState,
    policy_config: Mapping[str, Any],
) -> list[ap.RebalanceAction]:
    """Preempt lowest-priority running candidates when slots saturate and high-latency tests wait."""
    max_slots = int(policy_config.get('max_active_candidates', 6))
    by_id = {b.branch_id: b for b in scheduling.active_branches}
    actions: list[ap.RebalanceAction] = []

    high_latency_waiting = scheduling.pending_chance_count > 0 and (
        bool(policy_state.get(PENDING_HIGH_LATENCY_KEY))
        or any(_dispatch_weight(t.tool_name, t.arguments) >= 30 for t in scheduling.authority_active_tools)
    )
    if high_latency_waiting and len(active) >= max_slots:
        preemptable = [
            c for c in active
            if _candidate_priority_key(c, by_id.get(c.branch_id))[0] < 2
        ]
        preemptable.sort(key=lambda c: _candidate_priority_key(c, by_id.get(c.branch_id)))
        needed = min(len(preemptable), max(1, scheduling.pending_chance_count))
        for victim in preemptable[:needed]:
            actions.append(ap.RebalanceAction(victim.branch_id, ap.RebalanceOp.PREEMPT))
        return actions

    free_slots = max_slots - len(active)
    if free_slots > 0 and paused and scheduling.pending_chance_count == 0:
        resumable = sorted(
            paused,
            key=lambda c: _candidate_priority_key(c, by_id.get(c.branch_id)),
            reverse=True,
        )
        for cand in resumable[:free_slots]:
            actions.append(ap.RebalanceAction(cand.branch_id, ap.RebalanceOp.RESUME))
    return actions


def admit_tool_runahead(op: ap.AdmitOp, branch: ap.BranchView, policy_config: Mapping[str, Any]) -> bool:
    if op.name != 'bash':
        return False
    if branch.assumption_depth >= int(policy_config['chain_depth']):
        return False
    if effect_runahead(ap.EffectAction(kind='tool_execution', tool=op.name, arguments=op.arguments)).mode is not ap.EffectMode.ALLOW:
        return False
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
        if entry.tool_name in EDIT_TOOLS:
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
        'Allowed speculative tools: read, grep, glob, ls, edit, write, bash (COW-isolated workspace)',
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
        ))
    batch = ap.PredictBatch(proposals)
    if branch.is_candidate and branch.branch_id:
        return ap.WithState(batch, {NESTED_CHILD_OWNER: branch.branch_id})
    return batch


def _discover_post_edit_tests(history: ap.History, changed: Sequence[str], workspace: str) -> list[str]:
    """Generic nearby-test + RepoProfile/RepoTestIndex discovery with zero repo-name hardcoding."""
    if not workspace or not changed or not os.path.isdir(workspace):
        return []
    root = Path(workspace).resolve()
    nearby: list[str] = []
    for change in changed:
        rel = _normalize_workspace_path(change, workspace)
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
    index.update(changed_paths=[_normalize_workspace_path(c, workspace) for c in changed])
    ranked = index.affected_tests([_normalize_workspace_path(c, workspace) for c in changed])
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
        if cmd is None:
            continue
        if any(covers_verification(prev, cmd, workspace) for prev in already_ran):
            continue
        return epoch_id, target, cmd
    return None


def predict_model_action(
    history: ap.History,
    action_writes: ap.ActionWrites,
    runtime: ap.RuntimeView,
    active_branches: Sequence[ap.CandidateSummary],
    policy_state: ap.PolicyState,
    policy_config: Mapping[str, Any],
    workspace: str = '',
) -> ap.PredictBatch | ap.WithState[ap.PredictBatch] | ap.Abstain:
    slots = _remaining_slots(runtime, active_branches, policy_config)
    if slots <= 0:
        return ap.Abstain('protected_slot_unavailable')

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
        if slots >= 2:
            # Pair zero-latency static post-edit test with raw-prompt LLM drafter (zero candidate_guidance).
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

    proposals = [
        ap.Proposal(
            provenance=ap.Provenance(source='draft_model', label=MODEL_ACTION_DRAFT, extra={'rank': 1}),
        ),
    ]
    if slots >= 2:
        proposals.append(ap.Proposal(
            provenance=ap.Provenance(source='draft_model', label=MODEL_ACTION_DRAFT, extra={'rank': 2}),
        ))
    return ap.PredictBatch(proposals)


def extent_runahead(
    progress: ap.Progress,
    semantic_facts: ap.SemanticFacts,
    result_facts: ap.ResultFacts,
) -> ap.Extent:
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
    if proposal.rule_name == MODEL_ACTION_DRAFT or proposal.label in (MODEL_ACTION_DRAFT, POST_EDIT_TEST):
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
    if len(candidate.active_tools) == 1:
        active = candidate.active_tools[0]
        return {'name': active.get('tool_name') or active.get('name'), 'arguments': active.get('arguments')}
    return None


def _workspace_write_paths(paths: Sequence[str], workspace: str, *, files_only: bool = False) -> tuple[str, ...]:
    """Filter eBPF write paths to deduplicated workspace writes (dropping /tmp, ~/.pyxbld, and dir entries for files)."""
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
    return tuple(
        p for p in _workspace_write_paths(writes.paths, workspace)
        if p not in unchanged
    )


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
        split = _split_trailing_slice_pipe(tgt_cmd, workspace)
        if split is not None:
            tgt_base, pipe_filter = split
            src_norm = _normalize_shell_command(src_cmd, workspace)
            if src_norm == tgt_base:
                return ap.ToolReuse(
                    sources=(ref,),
                    target_action_id=target_id,
                    arguments={'command': pipe_filter},
                    output_position='pipe',
                )
        src_slice = _parse_trailing_slice(src_cmd, workspace)
        tgt_slice = _parse_trailing_slice(tgt_cmd, workspace)
        if src_slice is not None and tgt_slice is not None:
            src_base, src_merge, src_kind, src_limit, _ = src_slice
            tgt_base, tgt_merge, tgt_kind, tgt_limit, tgt_filter = tgt_slice
            if src_base == tgt_base and src_merge == tgt_merge and src_kind == tgt_kind and src_limit >= tgt_limit:
                return ap.ToolReuse(
                    sources=(ref,),
                    target_action_id=target_id,
                    arguments={'command': tgt_filter},
                    output_position='pipe',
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
            sources=refs,
            target_action_id=target_id,
            arguments={'command': plan.command},
            output_position=plan.output_position,
        )

    # Fallback to static verification call coverage + pipe filter when adapter registry returns None.
    if is_non_mutating_verification(joined_tgt):
        tgt_call = {'name': 'bash', 'arguments': {k: v for k, v in target_args.items() if k != 'timeout'}}
        for item, ref, src_cmd in eligible_records:
            src_call = {'name': 'bash', 'arguments': {k: v for k, v in item.arguments.items() if k != 'timeout'}}
            if match_verification_calls([src_call], [tgt_call], workspace=workspace).get('matched'):
                pipe_cmd = verification_pipe_filter(src_cmd, joined_tgt, workspace)
                if pipe_cmd is not None:
                    return ap.ToolReuse(
                        sources=(ref,),
                        target_action_id=target_id,
                        arguments={'command': pipe_cmd},
                        output_position='pipe',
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
        if not (_dispatch_weight('bash', args) >= 30 or is_non_mutating_verification(cmd)):
            return None
        target_label = _normalize_shell_command(cmd, workspace)
    else:
        return None

    # Never salvage if Authority is concurrently writing workspace files in this turn.
    if any(
        (call.get('name') or call.get('tool_name')) in EDIT_TOOLS
        and is_workspace_write((call.get('arguments') or {}).get('path'), workspace)
        for call in authority_calls
    ):
        return None

    output = (entry_output(source) or source.output_text or '').strip()
    if not output:
        return None

    # Deduplicate against already-delivered observations from this workspace epoch.
    header_line = f'{_OBS_HEADER} ({tool} {truncate_text(target_label, 240)})'
    limit = 1600 if not source.is_error else 3200
    body = truncate_text(output, max(200, limit - len(header_line) - 16))
    status_line = f'exit={source.exit_code}' if source.exit_code is not None else ('error' if source.is_error else 'ok')
    notification = f'{header_line} [{status_line}]\n{body}'
    if any((obs.notification or '') == notification for obs in authority_observations):
        return None
    return ap.DeliveredResult(id=aid, notification=notification, files=())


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
    """Boundary 1 of tool_runahead (parent tool completed; parent has not decoded next model turn)."""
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
                or entry.status not in (ap.ActionStatus.SUCCEEDED, ap.ActionStatus.FAILED)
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
        reads = next((entry for entry in action_reads.by_action if entry.action_id == aid), None)
        v_dep = (
            action_freshness.available
            and action_freshness.is_fresh(aid)
            and not action_freshness.raw_deps_for(aid)
            and not action_freshness.waw_deps_for(aid)
            and not action_freshness.has_waw_conflict(aid)
            and (reads is None or not reads.truncated)
        )
        evidence = cand_tool.evidence if isinstance(cand_tool.evidence, Mapping) else {}
        v_record = (
            bool(aid)
            and not cand_tool.source_truncated
            and cand_tool.result is not None
            and cand_tool.status in (ap.ActionStatus.SUCCEEDED, ap.ActionStatus.FAILED)
            and not any(evidence.get(flag) for flag in ('simulated', 'source_truncated', 'reused_tool_result'))
            and aid not in candidate.reused_source_actions
            and aid not in candidate.yielded_action_ids
            and _net_clean(evidence)
        )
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
        if v_dep and v_record and v_effect:
            own_source = cand_tool
            own_pub_writes = pub_writes
            own_clean_readonly = not pub_writes and cand_tool.tool_name not in EDIT_TOOLS

    # Build eligible cross-turn pooled sources (session_reusable_tools + sibling_reusable_tools).
    # Never include the candidate's own branch here: own actions go exclusively through `own_source`
    # (`branch_id=None`), avoiding duplicate self-sources or reviving already-reused own actions.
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
            if any(evidence.get(flag) for flag in ('simulated', 'source_truncated', 'reused_tool_result')) or not _net_clean(evidence):
                continue
            if not _pooled_reads_clean(rec, effective_writes):
                continue
            seen_pooled.add((bid, rec.action_id))
            pooled_sources.append((rec, bid))

    # Try matching each unclaimed Authority tool call.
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
        return ap.Match.incompatible(
            details,
            reusable_tools=reusable_list,
            salvageable_results=salvage_list,
        )

    # Check if an in-flight tool inside this candidate matches an unclaimed Authority call -> Wait().
    if not tools:
        in_flight = _in_flight_call(candidate)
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
                    and _in_flight_output_compatible(str(in_args.get('command') or ''), str(t_args.get('command') or ''), workspace)
                ):
                    details['wait_for_tool'] = True
                    break
        return ap.Match.incompatible(details)

    # Non-binary observation Salvage (outer, fresh, zero-write read/test that didn't match current call).
    if own_source is not None and own_clean_readonly and not is_nested:
        # Never turn a tool call that matched an already-claimed target into redundant observation salvage.
        matched_claimed = any(
            call.get('id') in claimed
            and _match_single_source_exact_or_pipe(
                own_source,
                None,
                str(call.get('id') or ''),
                call.get('name') or call.get('tool_name'),
                call.get('arguments') if isinstance(call.get('arguments'), Mapping) else {},
                (),
                workspace,
            ) is not None
            for call in calls
        )
        if not matched_claimed:
            obs = _build_observation_salvage(own_source, candidate, calls, authority_observations, workspace)
            if obs is not None:
                details['observation_salvage'] = True
                return ap.Match.incompatible(details, salvageable_results=[obs])

    return ap.Match.incompatible(details)


def match_runahead(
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
        unchanged_overlaps,
        authority_suffix,
        authority_observations,
        workspace,
    )


def dispose_runahead(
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

        if reuses:
            has_nested_child = (
                bool(entry.branch_id)
                and entry.candidate.branch.policy_state.get(NESTED_CHILD_OWNER) == entry.branch_id
            )
            if has_nested_child:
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
