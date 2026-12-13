"""TomasuLLM out-of-order speculative execution policy for AScout.

Reproduces the core strategy of TomasuLLM (arXiv:2609.38201) on AScout's
Policy / Speculative Tree / COW Runtime mechanisms:
  1. Two-stage non-blocking drafting pipeline:
     - Observation Drafter (D_obs) via ``capabilities.model_complete`` at in-flight
       bash boundaries, supporting nested run-ahead chains up to depth K.
     - Action Drafter (D_act) guided by live mid-inference streaming sniffing
       (``in_flight_inference`` / ``in_flight_content`` + ``Admit.recheck``).
  2. Compound shell splitting (``Admit.split_command`` via ``match_or_split``)
     to isolate barrier prefixes from speculatable build/test/search suffixes.
  3. Latency-weighted out-of-order scheduling (``select_weighted`` & ``rebalance``)
     driven by online ``tool_latency`` metrics and tool-class priors.
  4. Four-predicate commit validation (V_act & V_dep & V_record & V_effect) using
     control-plane ``action_freshness``, COW write-delta transfer across published
     workspace + non-published managed mounts (``/tmp``, ``.cache``, ``.config``,
     ``.local/state``), scratch suppression, and intra-branch write causal closure.
  5. Wrapper-canonical prediction consistency (V_pred, Paper Table 3): extracts
     per-tool structural signatures (exit polarity, failed test symbols, error
     source files, search emptiness & matched file sets) to squash diverged
     descendant chains early while preserving single-step real execution salvage.
"""
from __future__ import annotations

import json
import re
from collections.abc import Mapping, Sequence
from dataclasses import dataclass
from posixpath import basename, dirname, normpath, relpath
from typing import Any

import ascout_policy as ap
from ascout_policy.guards import (
    bash_commands,
    check_workspace_effect,
    is_scratch_write,
    shell_words,
    workspace_shell_boundary,
)
from ascout_policy.shell_split import match_or_split

TOOL_RUNAHEAD = 'tool_runahead'
MODEL_ACTION_DRAFT = 'model_action_draft'

# Drafted edits ('edit', 'write') are speculation barriers per TomasuLLM §3.1/§3.3.
SPECULATABLE_TOOLS = frozenset({'read', 'grep', 'glob', 'ls', 'bash'})

DESTRUCTIVE_COMMANDS = frozenset({
    'rm', 'shred', 'unlink', 'rmdir',
    'kill', 'pkill', 'killall',
    'systemctl', 'service', 'reboot', 'shutdown',
    'docker', 'podman', 'kubectl',
    'curl', 'wget', 'ssh', 'scp', 'rsync', 'nc', 'ncat', 'telnet',
})

DESTRUCTIVE_GIT_SUBCOMMANDS = frozenset({
    'push', 'pull', 'fetch', 'clone',
    'reset', 'clean', 'rebase', 'merge', 'cherry-pick', 'commit', 'tag',
})

# Heuristic latency weights (Appendix A.7: long tests/builds=30, checks=5, reads=1)
HIGH_LATENCY_BINARIES = frozenset({
    'pytest', 'py.test', 'tox', 'nox',
    'cargo', 'rustc', 'make', 'cmake', 'ninja', 'bazel',
    'npm', 'pnpm', 'yarn', 'bun', 'jest', 'vitest', 'mocha', 'tsc',
    'go', 'mvn', 'gradle', 'gradlew', 'dotnet', 'ctest',
})
TEST_COMPILE_BINARIES = HIGH_LATENCY_BINARIES | frozenset({
    'mypy', 'pyright', 'ruff', 'flake8', 'eslint', 'gcc', 'g++', 'clang', 'clang++',
})
SEARCH_BINARIES = frozenset({'rg', 'grep', 'egrep', 'fgrep', 'find', 'fd'})
TRIVIAL_SHELL_BINARIES = frozenset({'pwd', 'true', 'false', 'echo', 'whoami', 'date'})

CACHE_SUFFIXES = ('.pyc', '.pyo')
CACHE_DIRS = frozenset({
    '.pytest_cache', '__pycache__', '.mypy_cache', '.ruff_cache', '.hypothesis',
})
# Non-published managed COW mounts established by AScout session.rs (publish: false)
MANAGED_EPHEMERAL_HOME_SUBDIRS = ('.cache', '.config', '.local/state')

# Regexes for Table 3 structural observation canonicalization (V_pred)
_TEST_SYMBOL_RE = re.compile(r'\btest_[A-Za-z0-9_]{2,}\b|::([A-Za-z_][A-Za-z0-9_]{2,})\b')
_SOURCE_FILE_RE = re.compile(
    r'(?<![A-Za-z0-9_.-])([A-Za-z0-9_./-]+\.(?:py|rs|ts|tsx|js|jsx|mjs|go|c|cc|cpp|h|hpp|java|kt|rb|toml|yaml|yml|json))\b'
)
_ERROR_CODE_RE = re.compile(
    r'\b(?:[A-Z][A-Za-z0-9_]*(?:Error|Exception|Panic|Fault)|E\d{4}|TS\d{4,5})\b'
)
_SEARCH_PATH_LINE_RE = re.compile(r'^\s*(?:\./)?([A-Za-z0-9_./-]+\.[A-Za-z0-9_]+)(?:[:\s]|$)', re.M)

_DEFAULT_CANDIDATE_GUIDANCE = (
    'Predict and execute the next inspection, build, check, or test tool calls in the workspace. '
    'Do not use edit or write tools to invent source modifications, do not run destructive git or file '
    'deletion commands, and do not access external networks.'
)


@dataclass(frozen=True, slots=True)
class _SafeAction:
    record: ap.ToolRecord
    effect_kind: str  # 'read' | 'cache' | 'deferrable_write'
    prereqs: frozenset[str]
    transfer_files: tuple[str, ...] = ()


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


def _command_barrier(arguments: Mapping[str, Any] | None, *, skip_trivial: bool = False) -> bool:
    command = arguments.get('command') if isinstance(arguments, Mapping) else None
    if not isinstance(command, str) or not command.strip():
        return True
    if not workspace_shell_boundary(command):
        return True
    guard = check_workspace_effect(ap.EffectAction(kind='tool_execution', tool='bash', arguments={'command': command}))
    if guard.mode is not ap.EffectMode.ALLOW:
        return True

    parsed_any = False
    all_trivial = True
    for words in bash_commands(command):
        if not words:
            continue
        parsed_any = True
        binary = words[0].rsplit('/', 1)[-1]
        operands = words[1:]
        if binary not in TRIVIAL_SHELL_BINARIES:
            all_trivial = False
        if binary in DESTRUCTIVE_COMMANDS:
            return True
        if binary == 'git':
            sub = next((w for w in operands if not w.startswith('-')), '')
            if sub in DESTRUCTIVE_GIT_SUBCOMMANDS:
                return True
            if sub == 'checkout' and ('--' in operands or '-f' in operands or '--force' in operands):
                return True
        if binary in ('pip', 'pip3', 'uv') and any(w in ('install', 'uninstall') for w in operands):
            return True
        if binary == 'cargo' and 'publish' in operands:
            return True
    if not parsed_any:
        return True
    if skip_trivial and all_trivial:
        return True
    return False


def _is_barrier_action(tool: str | None, arguments: Mapping[str, Any] | None) -> bool:
    if tool not in SPECULATABLE_TOOLS:
        return True
    args = arguments if isinstance(arguments, Mapping) else {}
    guard = check_workspace_effect(ap.EffectAction(kind='tool_execution', tool=tool, arguments=args))
    if guard.mode is not ap.EffectMode.ALLOW:
        return True
    if tool == 'bash':
        return _command_barrier(args)
    return False


def _classify_bash_semantic(command: str) -> str:
    """Classify bash command into ('test_compile' | 'search' | 'general') for Table 3 V_pred."""
    for words in bash_commands(command):
        if not words:
            continue
        binary = words[0].rsplit('/', 1)[-1]
        operands = words[1:]
        if binary in TEST_COMPILE_BINARIES:
            return 'test_compile'
        if binary in ('python', 'python3') and any(w in ('-m', 'pytest', 'unittest', 'mypy', 'compileall') for w in operands[:3]):
            return 'test_compile'
        if binary in SEARCH_BINARIES or (binary == 'git' and operands and operands[0] == 'grep'):
            return 'search'
    return 'general'


def _extract_obs_signature(cmd_class: str, text: str, is_error: bool) -> dict[str, Any]:
    """Extract wrapper-canonical structural features (TomasuLLM Table 3) for V_pred comparison."""
    cleaned = (text or '').strip()
    lower = cleaned.lower()
    is_empty = (
        not cleaned
        or lower in ('(no output)', 'no matches', '0 matches', 'none')
        or 'no matches found' in lower
    )
    sig: dict[str, Any] = {
        'cmd_class': cmd_class,
        'is_error': bool(is_error),
        'is_empty': is_empty,
    }
    if cmd_class == 'test_compile':
        tests: set[str] = set()
        for m in _TEST_SYMBOL_RE.finditer(cleaned):
            sym = m.group(1) or m.group(0)
            if sym and len(sym) >= 4:
                tests.add(sym.lower())
        files: set[str] = set()
        for m in _SOURCE_FILE_RE.finditer(cleaned):
            base = basename(m.group(1).strip('./'))
            if base and not base.startswith('conftest.'):
                files.add(base.lower())
        errors: set[str] = {m.group(0) for m in _ERROR_CODE_RE.finditer(cleaned)}
        sig['test_symbols'] = sorted(tests)[:16]
        sig['source_files'] = sorted(files)[:16]
        sig['error_codes'] = sorted(errors)[:12]
    elif cmd_class == 'search':
        matched_files: set[str] = set()
        for m in _SEARCH_PATH_LINE_RE.finditer(cleaned):
            base = basename(m.group(1).strip('./'))
            if base:
                matched_files.add(base.lower())
        if not matched_files:
            for m in _SOURCE_FILE_RE.finditer(cleaned):
                base = basename(m.group(1).strip('./'))
                if base:
                    matched_files.add(base.lower())
        sig['matched_files'] = sorted(matched_files)[:16]
    return sig


def _signatures_consistent(pred_sig: Mapping[str, Any], actual_sig: Mapping[str, Any]) -> bool:
    """Compare predicted vs actual canonical observation signatures (TomasuLLM §3.7 & Table 3)."""
    if bool(pred_sig.get('is_error')) != bool(actual_sig.get('is_error')):
        return False

    cmd_class = str(pred_sig.get('cmd_class') or actual_sig.get('cmd_class') or 'general')
    is_err = bool(actual_sig.get('is_error'))

    if cmd_class == 'search' and not is_err:
        if 'is_empty' in pred_sig and bool(pred_sig['is_empty']) != bool(actual_sig.get('is_empty')):
            return False
        pred_files = set(pred_sig.get('matched_files') or ())
        actual_files = set(actual_sig.get('matched_files') or ())
        if pred_files and actual_files and pred_files.isdisjoint(actual_files):
            return False

    elif cmd_class == 'test_compile' and is_err:
        pred_tests = set(pred_sig.get('test_symbols') or ())
        actual_tests = set(actual_sig.get('test_symbols') or ())
        if pred_tests and actual_tests:
            if pred_tests.isdisjoint(actual_tests):
                return False
        else:
            pred_files = set(pred_sig.get('source_files') or ())
            actual_files = set(actual_sig.get('source_files') or ())
            if pred_files and actual_files and pred_files.isdisjoint(actual_files):
                return False

    return True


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


def _has_inflight_write_producer(authority_active_tools: Sequence[ap.ToolRecord]) -> bool:
    for entry in authority_active_tools:
        if entry.tool_name in ('edit', 'write'):
            return True
        if entry.tool_name == 'bash':
            cmd = entry.arguments.get('command')
            if isinstance(cmd, str) and _command_barrier({'command': cmd}):
                return True
    return False


def _estimate_weight(
    tool_name: str | None,
    arguments: Mapping[str, Any] | None,
    tool_latency: Mapping[str, Any] | None,
) -> float:
    if not tool_name:
        return 5.0
    latency_map = tool_latency if isinstance(tool_latency, Mapping) else {}
    cmd = (arguments or {}).get('command') if isinstance(arguments, Mapping) else None

    prior = 1.0
    subkey: str | None = None
    if tool_name == 'bash':
        prior = 5.0
        if isinstance(cmd, str):
            words = shell_words(cmd)
            if words:
                base = words[0].rsplit('/', 1)[-1]
                subkey = f'bash:{base}'
                if base in HIGH_LATENCY_BINARIES or any(
                    w.rsplit('/', 1)[-1] in HIGH_LATENCY_BINARIES
                    for seg in bash_commands(cmd)
                    for w in seg[:2]
                ):
                    prior = 30.0
    elif tool_name == 'model_inference':
        prior = 8.0

    bucket = (latency_map.get(subkey) if subkey else None) or latency_map.get(tool_name)
    if isinstance(bucket, Mapping) and int(bucket.get('count') or 0) > 0:
        p50_ms = float(bucket.get('p50_ms') or bucket.get('last_ms') or 0.0)
        measured = max(1.0, min(60.0, p50_ms / 250.0))
        return 0.5 * prior + 0.5 * measured
    return prior


def select_weighted(
    pending_chances: list[ap.PendingChance],
    scheduling: ap.SchedulingView,
    tool_latency: Mapping[str, Any],
    policy_config: Mapping[str, Any],
) -> list[str]:
    limit = int(policy_config.get('max_active_candidates', 6))
    available = max(0, limit - scheduling.active_candidate_count)
    if available <= 0 or not pending_chances:
        return []

    def sort_key(idx_item: tuple[int, ap.PendingChance]) -> tuple[int, float, int]:
        idx, item = idx_item
        kind_name = item.name or item.action_kind
        weight = _estimate_weight(kind_name, None, tool_latency)
        if item.rule_name == TOOL_RUNAHEAD:
            weight = max(weight, 15.0)
        return (item.assumption_depth, -weight, idx)

    ranked = sorted(enumerate(pending_chances), key=sort_key)
    return [item.chance_id for _, item in ranked[:available]]


def rebalance(
    active: list[ap.CandidateSummary],
    paused: list[ap.CandidateSummary],
    scheduling: ap.SchedulingView,
    tool_latency: Mapping[str, Any],
    policy_config: Mapping[str, Any],
) -> list[ap.RebalanceAction]:
    failed_limit = int(policy_config.get('preempt_failed_tools', 2))
    preempt = [
        branch for branch in (*active, *paused)
        if branch.tool_counts.get('failed', 0) >= failed_limit
    ]
    removed = {branch.branch_id for branch in preempt}
    waiting = scheduling.waiting_chance
    limit = int(policy_config.get('max_active_candidates', 6))
    running = [branch for branch in active if branch.branch_id not in removed]
    excess = max(0, len(running) - limit + int(bool(waiting and limit > 0)))

    def branch_priority(branch: ap.CandidateSummary) -> float:
        prov = branch.proposal_provenance or {}
        extra = prov.get('extra') if isinstance(prov.get('extra'), Mapping) else {}
        base_w = float(extra.get('dispatch_weight') or 5.0)
        for tool in branch.active_tools:
            tname = tool.get('name') or tool.get('tool_name')
            targs = tool.get('arguments') if isinstance(tool.get('arguments'), Mapping) else None
            base_w = max(base_w, _estimate_weight(tname, targs, tool_latency))
        return base_w

    eviction_order = sorted(
        running,
        key=lambda b: (b.yielded, -b.assumption_depth, branch_priority(b), b.started_at_ms, b.branch_id),
    )
    evicted = eviction_order[:excess]
    available = max(0, limit - len(running) + len(evicted) - int(bool(waiting)))
    resumable = sorted(
        (branch for branch in paused if branch.branch_id not in removed),
        key=lambda b: (-int(b.yielded), b.assumption_depth, -branch_priority(b), b.started_at_ms, b.branch_id),
    )
    return (
        [ap.RebalanceAction(branch_id=b.branch_id, action=ap.RebalanceOp.PREEMPT) for b in (*preempt, *evicted)]
        + [ap.RebalanceAction(branch_id=b.branch_id, action=ap.RebalanceOp.RESUME) for b in resumable[:available]]
    )


def admit_tool_runahead(
    op: ap.AdmitOp,
    branch: ap.BranchView,
    policy_config: Mapping[str, Any],
) -> bool | dict[str, Any]:
    max_depth = max(1, int(policy_config.get('chain_depth', 3)))
    if branch.assumption_depth >= max_depth:
        return False

    if not _command_barrier(op.arguments, skip_trivial=True):
        return True

    if policy_config.get('enable_shell_split', True):
        command = op.arguments.get('command')
        if isinstance(command, str) and command.strip() and workspace_shell_boundary(command):
            split_res = match_or_split(
                command,
                lambda stmt: not _command_barrier({'command': stmt}, skip_trivial=True),
            )
            if isinstance(split_res, list) and len(split_res) >= 2:
                return ap.Admit.split_command([
                    ap.SplitSegment(command=seg['command'], op=seg.get('op'))
                    for seg in split_res
                ])
    return False


def admit_model_draft(
    branch: ap.BranchView,
    in_flight_inference: ap.InFlightInference | None,
    in_flight_content: ap.InFlightContent | None,
    policy_config: Mapping[str, Any],
) -> bool | dict[str, Any]:
    if branch.is_candidate or branch.assumption_depth > 0:
        return False

    sniff_delay_ms = max(0, int(policy_config.get('sniff_delay_ms', 250)))
    max_sniff_ms = max(sniff_delay_ms, int(policy_config.get('max_sniff_ms', 600)))
    min_sniff_chars = max(1, int(policy_config.get('min_sniff_chars', 48)))

    if in_flight_inference is None:
        if sniff_delay_ms > 0:
            return ap.Admit.recheck(sniff_delay_ms)
        return True

    if any(t in ('edit', 'write') for t in in_flight_inference.tool_names):
        return False

    content_len = in_flight_inference.output_chars
    if in_flight_content is not None:
        content_len = max(
            content_len,
            len(in_flight_content.thinking) + len(in_flight_content.text) + len(in_flight_content.toolcall),
        )

    has_signal = bool(in_flight_inference.tool_names) or content_len >= min_sniff_chars
    if not has_signal and in_flight_inference.elapsed_ms < max_sniff_ms:
        step_ms = max(100, min(250, max_sniff_ms - in_flight_inference.elapsed_ms))
        return ap.Admit.recheck(step_ms)

    return True


def _build_stream_sniff_guidance(
    in_flight_inference: ap.InFlightInference | None,
    in_flight_content: ap.InFlightContent | None,
    max_hint_chars: int,
) -> tuple[str | None, bool]:
    """Build targeted Action Drafter guidance from Authority's live in-flight reasoning/tool stream."""
    if in_flight_inference is None and in_flight_content is None:
        return None, False

    parts: list[str] = []
    if in_flight_inference is not None and in_flight_inference.tool_names:
        spec_tools = [t for t in in_flight_inference.tool_names if t in SPECULATABLE_TOOLS]
        if spec_tools:
            parts.append(f'Main agent is preparing tool call(s): {", ".join(spec_tools)}.')

    if in_flight_content is not None:
        if in_flight_content.toolcall.strip():
            parts.append(f'Partial toolcall stream: {in_flight_content.toolcall.strip()[:240]}')
        thought = (in_flight_content.thinking or in_flight_content.text or '').strip()
        if thought:
            compact = ' '.join(thought.split())[:max_hint_chars]
            parts.append(f'Main agent live reasoning prefix: "{compact}"')

    if not parts:
        return None, False

    hint_block = ' '.join(parts)
    guidance = (
        f'{_DEFAULT_CANDIDATE_GUIDANCE}\n'
        f'[Live Authority Stream Hint] {hint_block}\n'
        'Align your first predicted tool call closely with this live direction, then continue the chain.'
    )
    return guidance, True


def _format_history_context(history: ap.History, limit: int = 8) -> str:
    lines: list[str] = []
    for entry in list(history)[-limit:]:
        label = entry.tool_name or entry.role or entry.kind or 'step'
        if entry.tool_name:
            cmd_or_path = entry.arguments.get('command') or entry.arguments.get('path') or dict(entry.arguments)
            status = entry.status.value if isinstance(entry.status, ap.ActionStatus) else (entry.status or 'done')
            out = (entry.output_text or '')[:180].replace('\n', ' ')
            lines.append(f'[{label} ({status})] {str(cmd_or_path)[:160]} -> {out}')
        else:
            snippet = (entry.output_text or entry.content or '')[:220].replace('\n', ' ')
            if snippet:
                lines.append(f'[{label}] {snippet}')
    return '\n'.join(lines)


def _draft_observation(
    command: str,
    cmd_class: str,
    history: ap.History,
    capabilities: ap.Capabilities | None,
    model_spec: str,
) -> tuple[ap.ToolOutput, dict[str, Any], str]:
    """Observation Drafter (D_obs): predict structured observation & canonical Table 3 signature."""
    provider, _, model = model_spec.partition('/')
    if capabilities is not None and provider and model:
        context_tail = _format_history_context(history)
        class_instruction = (
            'Line 2: TARGETS: <comma-separated predicted failing test names / error file names, or NONE>\n'
            if cmd_class == 'test_compile'
            else (
                'Line 2: TARGETS: <comma-separated likely matched file names, or EMPTY>\n'
                if cmd_class == 'search'
                else 'Line 2: TARGETS: NONE\n'
            )
        )
        prompt = (
            'You are the Observation Drafter for an out-of-order coding agent runtime.\n'
            'Predict the model-visible terminal output of the in-flight bash command so the Action Drafter '
            'can plan the next step without waiting.\n'
            'Format strictly:\n'
            'Line 1: STATUS: PASS  (if exit code 0 is most likely) or STATUS: FAIL  (if non-zero exit is likely)\n'
            f'{class_instruction}'
            'Lines 3+: Concise predicted stdout/stderr observation (at most 12 lines).\n\n'
            f'Recent trajectory:\n{context_tail or "(initial step)"}\n\n'
            f'In-flight command ({cmd_class}):\n{command}\n'
        )
        try:
            response = capabilities.model_complete({
                'provider': provider,
                'model': model,
                'prompt': prompt,
                'max_tokens': 256,
            })
            raw = str((response or {}).get('text') or '').strip()
            if raw:
                lines = raw.splitlines()
                header = lines[0].strip().upper() if lines else ''
                idx = 1
                predicted_error = 'FAIL' in header if header.startswith('STATUS:') else False
                if not header.startswith('STATUS:'):
                    idx = 0

                targets_line = ''
                if idx < len(lines) and lines[idx].strip().upper().startswith('TARGETS:'):
                    targets_line = lines[idx].split(':', 1)[1].strip()
                    idx += 1

                body = '\n'.join(lines[idx:]).strip()
                combined_for_sig = f'{targets_line}\n{body}'.strip()
                sig_text = '' if (targets_line.upper() == 'EMPTY' and not body) else combined_for_sig

                sig = _extract_obs_signature(cmd_class, sig_text, predicted_error)
                if targets_line.upper() == 'EMPTY':
                    sig['is_empty'] = True

                display_text = body or (
                    f'Predicted failure targets: {targets_line}'
                    if predicted_error and targets_line and targets_line.upper() != 'NONE'
                    else (
                        'Command exited with non-zero status. Inspect relevant files without rerunning the exact command.'
                        if predicted_error
                        else (
                            '(no output)'
                            if targets_line.upper() == 'EMPTY'
                            else 'Command succeeded (exit code 0). Proceed with the next step without rerunning this command.'
                        )
                    )
                )
                return ap.ToolOutput(text=display_text, is_error=predicted_error), sig, 'model_obs_drafter'
        except (AttributeError, KeyError, OSError, PermissionError, RuntimeError, TypeError, ValueError):
            pass

    fallback_text = (
        f'Command `{command[:120]}` succeeded (exit code 0). '
        'Continue with the next inspection or verification steps without rerunning this command.'
    )
    fallback_sig = {'cmd_class': cmd_class, 'is_error': False}
    return ap.ToolOutput(text=fallback_text, is_error=False), fallback_sig, 'heuristic_fallback'


def predict_tool_runahead(
    chance: ap.ChanceInfo,
    branch: ap.BranchView,
    history: ap.History,
    runtime: ap.RuntimeView,
    runtime_backends: Sequence[str],
    active_branches: Sequence[ap.CandidateSummary],
    authority_active_tools: Sequence[ap.ToolRecord],
    capabilities: ap.Capabilities | None,
    policy_config: Mapping[str, Any],
) -> ap.PredictBatch | ap.Abstain:
    if not _has_cow(runtime, runtime_backends):
        return ap.Abstain('no_cow_backend')
    max_depth = max(1, int(policy_config.get('chain_depth', 3)))
    if branch.assumption_depth >= max_depth:
        return ap.Abstain('chain_depth_exhausted')
    if branch.assumption_depth == 0 and _has_inflight_write_producer(authority_active_tools):
        return ap.Abstain('in_flight_write_producer')

    for cand in active_branches:
        prov = cand.proposal_provenance or {}
        extra = prov.get('extra') if isinstance(prov.get('extra'), Mapping) else {}
        if (
            not cand.yielded
            and prov.get('label') == TOOL_RUNAHEAD
            and extra.get('parent_operation_id') == chance.operation_id
        ):
            return ap.Abstain('operation_runahead_in_flight')

    command = str(chance.arguments.get('command') or '')
    if _command_barrier({'command': command}, skip_trivial=True):
        return ap.Abstain('barrier_command')

    cmd_class = _classify_bash_semantic(command)
    obs_model = str(policy_config.get('obs_drafter_model') or 'deepseek/deepseek-flash')
    payload, pred_sig, obs_source = _draft_observation(command, cmd_class, history, capabilities, obs_model)
    remaining_steps = max(1, max_depth - branch.assumption_depth)
    weight = _estimate_weight('bash', chance.arguments, None)

    return ap.PredictBatch([
        ap.Proposal(
            payload=payload,
            provenance=ap.Provenance(
                source='draft_model' if obs_source == 'model_obs_drafter' else 'rule',
                label=TOOL_RUNAHEAD,
                extra={
                    'chain_depth': max_depth,
                    'remaining_steps': remaining_steps,
                    'predicted_error': bool(pred_sig.get('is_error', False)),
                    'pred_signature': pred_sig,
                    'obs_source': obs_source,
                    'dispatch_weight': weight,
                    'parent_operation_id': chance.operation_id,
                },
            ),
        )
    ])


def predict_model_action(
    branch: ap.BranchView,
    runtime: ap.RuntimeView,
    runtime_backends: Sequence[str],
    authority_active_tools: Sequence[ap.ToolRecord],
    in_flight_inference: ap.InFlightInference | None,
    in_flight_content: ap.InFlightContent | None,
    policy_config: Mapping[str, Any],
) -> ap.PredictBatch | ap.Abstain:
    if branch.is_candidate or not _has_cow(runtime, runtime_backends):
        return ap.Abstain('not_authority_or_no_cow')
    if _has_inflight_write_producer(authority_active_tools):
        return ap.Abstain('in_flight_write_producer')
    if in_flight_inference is not None and any(t in ('edit', 'write') for t in in_flight_inference.tool_names):
        return ap.Abstain('authority_streaming_edit_barrier')

    depth = max(1, int(policy_config.get('chain_depth', 3)))
    max_hint_chars = max(80, int(policy_config.get('max_hint_chars', 600)))
    guidance, sniffed = _build_stream_sniff_guidance(in_flight_inference, in_flight_content, max_hint_chars)

    return ap.PredictBatch([
        ap.Proposal(
            candidate_guidance=guidance,
            provenance=ap.Provenance(
                source='draft_model',
                label=MODEL_ACTION_DRAFT,
                extra={
                    'chain_depth': depth,
                    'remaining_steps': depth,
                    'dispatch_weight': 14.0 if sniffed else 10.0,
                    'stream_sniffed': sniffed,
                },
            ),
        )
    ])


def extent_runahead(
    progress: ap.Progress,
    branch: ap.BranchView,
    semantic_facts: ap.SemanticFacts,
    policy_config: Mapping[str, Any],
) -> ap.Extent:
    phase = progress.phase
    if phase is ap.Phase.TOOL_EXECUTION:
        if _is_barrier_action(semantic_facts.next_action_name, semantic_facts.arguments):
            return ap.Extent.STOP
    if phase not in (ap.Phase.MODEL_INFERENCE, ap.Phase.TOOL_EXECUTION):
        return ap.Extent.STOP

    max_depth = max(1, int(policy_config.get('chain_depth', 3)))
    prov = semantic_facts.proposal_provenance or {}
    extra = prov.get('extra') if isinstance(prov.get('extra'), Mapping) else {}
    step_budget = int(extra.get('remaining_steps') or max(1, max_depth - max(0, branch.assumption_depth - 1)))
    return ap.Extent.STOP if progress.steps_completed >= step_budget else ap.Extent.CONTINUE


def effect_runahead(effect: ap.EffectAction) -> ap.Effect:
    if effect.kind == 'action_effect_held':
        return ap.Effect.deny('held_effect_not_allowed')
    if effect.domain is not None:
        return ap.Effect.deny('external_network_not_allowed')
    if _is_barrier_action(effect.tool, effect.arguments):
        return ap.Effect.deny('speculation_barrier_action')
    return ap.Effect.allow('speculatable_tool_in_cow_overlay')


def _observation_usable(entry: ap.ToolRecord) -> bool:
    if entry.status not in (ap.ActionStatus.SUCCEEDED, ap.ActionStatus.FAILED):
        return False
    result = entry.result
    if not isinstance(result, Mapping):
        return False
    if result.get('simulated') is True or result.get('truncated') is True:
        return False
    has_error_key = 'is_error' in result or 'isError' in result
    if not has_error_key or result.get('content', result.get('payload')) is None:
        return False
    is_err = bool(result.get('is_error', result.get('isError', False)))
    code = entry.exit_code
    return not (type(code) is int and is_err != (code != 0))


def _is_ephemeral_mount_path(path: str) -> bool:
    """Paths in non-published COW mounts managed by AScout session.rs (/tmp, ~/.cache, ~/.config, ~/.local/state)."""
    norm = normpath(path)
    if norm == '/tmp' or norm.startswith('/tmp/'):
        return True
    if norm.startswith('/'):
        for sub in MANAGED_EPHEMERAL_HOME_SUBDIRS:
            marker = f'/{sub}/'
            if marker in norm or norm.endswith(f'/{sub}'):
                return True
    return False


def _is_cache_path(path: Any, workspace: str = '') -> bool:
    if not isinstance(path, str) or not path:
        return False
    if _is_ephemeral_mount_path(path) or is_scratch_write(path, workspace):
        return True
    parts = [part for part in path.replace('\\', '/').split('/') if part]
    return any(part in CACHE_DIRS for part in parts) or any(
        part.endswith(suffix) for part in parts for suffix in CACHE_SUFFIXES
    )


def _inside_workspace(path: str, workspace: str) -> bool:
    if not path:
        return False
    norm = normpath(path)
    if not workspace:
        return '..' not in norm.split('/')
    ws = normpath(workspace)
    if norm.startswith('/'):
        rel = relpath(norm, ws)
        return rel != '..' and not rel.startswith('../')
    return norm != '..' and not norm.startswith('../')


def _inside_managed_mounts(path: str, workspace: str) -> bool:
    """True if path resides in either the published workspace mount or an AScout-managed ephemeral COW mount."""
    if not path:
        return False
    return _inside_workspace(path, workspace) or _is_ephemeral_mount_path(path)


def _paths_conflict(paths_a: set[str], paths_b: set[str]) -> bool:
    if not paths_a or not paths_b:
        return False
    for pa in paths_a:
        if pa.endswith('/'):
            bare = pa[:-1]
            if pa == '/' or any(pb == bare or pb.startswith(pa) or (pb.endswith('/') and bare.startswith(pb[:-1])) for pb in paths_b):
                return True
        else:
            if pa in paths_b or any(pb == '/' or (pb.endswith('/') and (pa == pb[:-1] or pa.startswith(pb))) for pb in paths_b):
                return True
    return False


def _dirs_conflict_with_writes(read_dirs: set[str], write_paths: set[str]) -> bool:
    if not read_dirs or not write_paths:
        return False
    for wp in write_paths:
        trimmed = wp.rstrip('/')
        if trimmed and trimmed != '/':
            parent = dirname(trimmed)
            if parent in read_dirs:
                return True
    return False


def _classify_effect_and_writes(
    entry: ap.ToolRecord,
    writes_by_action: Mapping[str, ap.ActionWriteRecord],
    effective_auth_writes: set[str],
    auth_writes_truncated: bool,
    workspace: str,
    conflicted_action_ids: set[str],
) -> tuple[str, set[str]]:
    """Classify action effect into ('unsafe' | 'read' | 'cache' | 'deferrable_write', non_cache_writes)."""
    if entry.tool_name in ('edit', 'write'):
        return 'unsafe', set()
    if entry.action_id in conflicted_action_ids:
        return 'unsafe', set()

    evidence = entry.evidence if isinstance(entry.evidence, Mapping) else {}
    if evidence.get('simulated') is True or evidence.get('truncated') is True:
        return 'unsafe', set()
    net = evidence.get('action_net_accesses')
    if isinstance(net, Mapping) and (net.get('truncated') is not False or net.get('accesses')):
        return 'unsafe', set()

    paths: list[str] = []
    published_candidates: list[str] = []
    has_write_tracking = False
    has_mount_metadata = False

    rec_writes = writes_by_action.get(entry.action_id)
    if rec_writes is not None:
        if rec_writes.truncated:
            return 'unsafe', set()
        has_write_tracking = True
        paths.extend(rec_writes.paths)
        if rec_writes.mounts:
            has_mount_metadata = True
            published_candidates.extend(rec_writes.published_paths)
        else:
            published_candidates.extend(rec_writes.paths)

    ev_writes = evidence.get('action_writes')
    if ev_writes is not None:
        if not isinstance(ev_writes, Mapping) or ev_writes.get('truncated') is not False:
            return 'unsafe', set()
        ev_mounts = ev_writes.get('mounts')
        ev_paths = ev_writes.get('paths')
        if isinstance(ev_mounts, Mapping):
            has_write_tracking = True
            for bucket in ev_mounts.values():
                if not isinstance(bucket, Mapping) or not isinstance(bucket.get('paths'), list):
                    return 'unsafe', set()
                bpaths = [p for p in bucket['paths'] if isinstance(p, str)]
                paths.extend(bpaths)
                if not has_mount_metadata and bucket.get('publish') is not False:
                    published_candidates.extend(bpaths)
        elif isinstance(ev_paths, list):
            has_write_tracking = True
            epaths = [p for p in ev_paths if isinstance(p, str)]
            paths.extend(epaths)
            if not has_mount_metadata:
                published_candidates.extend(epaths)
        else:
            return 'unsafe', set()

    if not paths:
        return 'read', set()

    non_cache = {p for p in published_candidates if not _is_cache_path(p, workspace)}
    if not non_cache:
        return 'cache', set()

    if rec_writes is None or not has_write_tracking or entry.status is not ap.ActionStatus.SUCCEEDED:
        return 'unsafe', non_cache

    if not has_mount_metadata and any(not _inside_managed_mounts(p, workspace) for p in paths):
        return 'unsafe', non_cache
    if any(not _inside_workspace(p, workspace) for p in non_cache):
        return 'unsafe', non_cache

    if auth_writes_truncated or _paths_conflict(non_cache, effective_auth_writes):
        return 'unsafe', non_cache

    return 'deferrable_write', non_cache


def _safe_actions(
    results: Sequence[ap.ToolRecord],
    candidate: ap.CandidateFacts,
    action_reads: ap.ActionReads,
    action_writes: ap.ActionWrites,
    action_freshness: ap.ActionFreshness,
    authority_suffix: ap.AuthoritySuffix,
    unchanged_overlaps: ap.UnchangedOverlaps,
    workspace: str,
    conflicted_action_ids: set[str] | None = None,
) -> list[_SafeAction]:
    consumed = set(candidate.reused_source_actions) | set(candidate.yielded_action_ids)
    actions = [e for e in results if e.kind == 'tool_execution' and e.action_id]
    if not actions:
        return []

    writes_by_action = {r.action_id: r for r in action_writes.by_action}
    reads_by_action = {r.action_id: r for r in action_reads.by_action}

    auth_writes = authority_suffix.action_writes
    auth_write_paths = set(auth_writes.paths) if auth_writes is not None else set()
    unchanged_files = set(unchanged_overlaps.files) if unchanged_overlaps is not None else set()
    effective_auth_writes = auth_write_paths - unchanged_files
    auth_writes_truncated = bool(authority_suffix.truncated or (auth_writes is not None and auth_writes.truncated))
    conflicts = conflicted_action_ids or set()

    poisoned_writes: set[str] = set()
    poisoned_truncated = False
    unconsumed_writers: dict[str, str] = {}
    safe_out: list[_SafeAction] = []

    for entry in actions:
        aid = entry.action_id
        effect_kind, non_cache_writes = _classify_effect_and_writes(
            entry,
            writes_by_action,
            effective_auth_writes,
            auth_writes_truncated,
            workspace,
            conflicts,
        )
        rec_write = writes_by_action.get(aid)
        rec_read = reads_by_action.get(aid)

        if aid in consumed:
            for wp in non_cache_writes:
                unconsumed_writers.pop(wp, None)
            continue

        read_paths = set(rec_read.paths) if rec_read is not None else set()
        read_dirs = set(rec_read.dir_listings) if rec_read is not None else set()
        reads_poisoned = (
            poisoned_truncated
            or _paths_conflict(read_paths, poisoned_writes)
            or _dirs_conflict_with_writes(read_dirs, poisoned_writes)
        )

        is_fresh = not action_freshness.available or action_freshness.is_fresh(aid)
        is_valid = (
            is_fresh
            and not reads_poisoned
            and _observation_usable(entry)
            and effect_kind in ('read', 'cache', 'deferrable_write')
        )

        if not is_valid:
            if rec_write is not None and rec_write.truncated:
                poisoned_truncated = True
            else:
                poisoned_writes.update(non_cache_writes)
            continue

        prereqs: set[str] = set()
        if unconsumed_writers:
            writer_paths = set(unconsumed_writers.keys())
            for wp, writer_aid in unconsumed_writers.items():
                if (
                    _paths_conflict(read_paths, {wp})
                    or _dirs_conflict_with_writes(read_dirs, {wp})
                    or _paths_conflict(non_cache_writes, {wp})
                ):
                    prereqs.add(writer_aid)
            if (rec_read is None or rec_read.truncated) and writer_paths:
                prereqs.update(unconsumed_writers.values())

        safe_out.append(
            _SafeAction(
                record=entry,
                effect_kind=effect_kind,
                prereqs=frozenset(prereqs),
                transfer_files=tuple(sorted(non_cache_writes)) if effect_kind == 'deferrable_write' else (),
            )
        )
        if effect_kind == 'deferrable_write':
            for wp in non_cache_writes:
                unconsumed_writers[wp] = aid

    return safe_out


def _available_reuse(
    calls: Sequence[Mapping[str, Any]],
    claimed_targets: Sequence[str],
    safe: Sequence[_SafeAction],
) -> list[dict[str, Any]]:
    claimed = set(claimed_targets)
    pairs: list[dict[str, Any]] = []
    used_sources: set[str] = set()
    for call in calls:
        target = call.get('id')
        call_key = _call_key(call.get('name'), call.get('arguments'))
        if not isinstance(target, str) or target in claimed or call_key is None:
            continue
        for item in safe:
            source = item.record.action_id
            if (
                source not in used_sources
                and item.prereqs.issubset(used_sources)
                and _call_key(item.record.tool_name, item.record.arguments) == call_key
            ):
                pairs.append({
                    'source_action_id': source,
                    'target_action_id': target,
                    'transfer_files': item.effect_kind == 'deferrable_write',
                })
                used_sources.add(source)
                claimed.add(target)
                break
    return pairs


def _outcome_is_error(outcome: Mapping[str, Any]) -> bool:
    if 'is_error' in outcome:
        return bool(outcome['is_error'])
    if 'isError' in outcome:
        return bool(outcome['isError'])
    code = outcome.get('exit_code')
    if code is None and isinstance(outcome.get('details'), Mapping):
        code = outcome['details'].get('exitCode')
    if type(code) is int:
        return code != 0
    return False


def _outcome_text(outcome: Mapping[str, Any]) -> str:
    if isinstance(outcome.get('output_text'), str):
        return outcome['output_text']
    content = outcome.get('content', outcome.get('payload'))
    if isinstance(content, str):
        return content
    if isinstance(content, list):
        return '\n'.join(
            str(part.get('text', ''))
            for part in content
            if isinstance(part, Mapping) and part.get('type') == 'text'
        )
    return ''


def _evaluate_v_pred(proposal: ap.ProposalView, outcome: Any, command: str = '') -> bool | None:
    """TomasuLLM §3.7 & Table 3 V_pred: wrapper-canonical structural consistency check."""
    prov = proposal.provenance or {}
    if prov.get('label') != TOOL_RUNAHEAD:
        return True
    if not isinstance(outcome, Mapping):
        return None
    if 'is_error' not in outcome and 'isError' not in outcome and 'content' not in outcome and 'payload' not in outcome:
        return None

    extra = prov.get('extra') if isinstance(prov.get('extra'), Mapping) else {}
    actual_err = _outcome_is_error(outcome)
    actual_txt = _outcome_text(outcome)

    raw_pred_sig = extra.get('pred_signature')
    if isinstance(raw_pred_sig, Mapping):
        cmd_class = str(raw_pred_sig.get('cmd_class') or _classify_bash_semantic(command))
        actual_sig = _extract_obs_signature(cmd_class, actual_txt, actual_err)
        return _signatures_consistent(raw_pred_sig, actual_sig)

    if 'predicted_error' in extra:
        pred_err = bool(extra['predicted_error'])
    elif isinstance(proposal.payload, Mapping):
        pred_err = bool(proposal.payload.get('isError', proposal.payload.get('is_error', False)))
    else:
        pred_err = False
    return pred_err == actual_err


def match_runahead(
    proposal: ap.ProposalView,
    candidate: ap.CandidateFacts,
    authority: ap.CandidateFacts,
    authority_outcome: Any,
    evidence: Any,
    candidate_results: Sequence[ap.ToolRecord],
    action_reads: ap.ActionReads,
    action_writes: ap.ActionWrites,
    action_freshness: ap.ActionFreshness,
    authority_suffix: ap.AuthoritySuffix,
    unchanged_overlaps: ap.UnchangedOverlaps,
    workspace: str,
) -> ap.Match:
    outcome = (evidence or {}).get('outcome', authority_outcome) if isinstance(evidence, Mapping) else authority_outcome
    auth_cmd = str(authority.arguments.get('command') or '')
    v_pred = _evaluate_v_pred(proposal, outcome, auth_cmd)
    safe = _safe_actions(
        candidate_results,
        candidate,
        action_reads,
        action_writes,
        action_freshness,
        authority_suffix,
        unchanged_overlaps,
        workspace,
    )

    label = proposal.label
    if not candidate.tool_reuse_eligible:
        pairs: list[dict[str, Any]] = []
    elif candidate.yielded or label == TOOL_RUNAHEAD:
        pairs = _available_reuse(authority.tool_calls, authority.claimed_targets, safe)
    else:
        prefix = []
        for call, guess in zip(authority.tool_calls, candidate.tool_calls):
            key = _call_key(call.get('name'), call.get('arguments'))
            if key is None or key != _call_key(guess.get('name'), guess.get('arguments')):
                break
            prefix.append(call)
        pairs = _available_reuse(prefix, authority.claimed_targets, safe)

    details = {'tool_reuse': pairs, 'v_pred': v_pred}
    if pairs:
        return ap.Match.compatible(details)
    if v_pred is False:
        return ap.Match.incompatible(details)
    if safe or candidate.active_tools:
        return ap.Match.indeterminate(details)
    return ap.Match.incompatible(details)


def _dispose_one(
    entry: ap.DisposeCandidate,
    authority_outcome: Any,
    authority_suffix: ap.AuthoritySuffix,
    reads: ap.ActionReads,
    writes: ap.ActionWrites,
    freshness: ap.ActionFreshness,
    overlaps: ap.UnchangedOverlaps,
    workspace: str,
    claimed_targets: set[str],
    writer_claimed: bool,
    policy_config: Mapping[str, Any],
) -> tuple[ap.Disposition, set[str], bool]:
    cand = entry.candidate
    conflicted_ids = {
        aid for aid, writers in entry.action_writer_conflicts.items() if writers
    }
    safe = _safe_actions(
        entry.candidate_results,
        cand,
        reads,
        writes,
        freshness,
        authority_suffix,
        overlaps,
        workspace,
        conflicted_action_ids=conflicted_ids,
    )
    safe_by_id = {item.record.action_id: item for item in safe}

    match_details = (entry.match.details if entry.match else None) or {}
    v_pred = match_details.get('v_pred')
    if v_pred is None:
        v_pred = _evaluate_v_pred(entry.proposal, authority_outcome)

    promotable = not cand.yielded
    eligible = cand.tool_reuse_eligible

    if entry.resolution == 'extent_reached':
        if v_pred is False:
            return ap.Discard(), set(), False
        if safe and (authority_outcome is None or not promotable):
            return ap.Wait(), set(), False
        return ap.Discard(), set(), False

    terminal = entry.resolution in ('cancelled', 'error', 'failed', 'preempted')
    pairs: list[ap.ToolReuse] = []
    delivered: list[ap.DeliveredResult] = []
    new_targets: set[str] = set()
    transfers_files = False

    if not terminal and eligible:
        raw_pairs = match_details.get('tool_reuse') or []
        accepted_sources: set[str] = set()
        for raw in raw_pairs:
            src_id = raw.get('source_action_id')
            tgt_id = raw.get('target_action_id')
            if not isinstance(src_id, str) or not isinstance(tgt_id, str):
                continue
            if tgt_id in claimed_targets or tgt_id in new_targets:
                continue
            safe_item = safe_by_id.get(src_id)
            if safe_item is None or not safe_item.prereqs.issubset(accepted_sources):
                continue
            needs_file_transfer = safe_item.effect_kind == 'deferrable_write'
            if needs_file_transfer and writer_claimed:
                continue
            pairs.append(ap.ToolReuse(source_action_id=src_id, target_action_id=tgt_id))
            delivered.append(
                ap.DeliveredResult(
                    id=src_id,
                    notification=(
                        'Validated COW tool observation and workspace write delta reused.'
                        if needs_file_transfer
                        else 'Fresh validated tool observation reused without re-execution.'
                    ),
                    files=safe_item.transfer_files if needs_file_transfer else (),
                )
            )
            accepted_sources.add(src_id)
            new_targets.add(tgt_id)
            if needs_file_transfer:
                transfers_files = True

    if pairs:
        consumed = {p.source_action_id for p in pairs}
        remaining = any(item.record.action_id not in consumed for item in safe)
        if v_pred is not False and not promotable and (remaining or cand.active_tools):
            return ap.Yield(results=delivered, reuse_tool_result=pairs), new_targets, transfers_files
        return ap.Salvage(results=delivered, reuse_tool_result=pairs), new_targets, transfers_files

    if v_pred is False:
        return ap.Discard(), set(), False

    if not terminal and entry.resolution != 'accepted' and (promotable or eligible) and (safe or cand.active_tools):
        return ap.Yield(), set(), False

    if policy_config.get('partial_acceptance') and safe:
        read_only_safe = [item for item in safe if item.effect_kind in ('read', 'cache')]
        if read_only_safe:
            return (
                ap.Salvage(results=[
                    ap.DeliveredResult(id=item.record.action_id, notification='Fresh read-only exploration result.', files=())
                    for item in read_only_safe
                ]),
                set(),
                False,
            )
    return ap.Discard(), set(), False


def dispose_runahead(
    candidates: list[ap.DisposeCandidate],
    authority_outcome: Any,
    authority_suffix: ap.AuthoritySuffix,
    action_reads: ap.PerBranch[ap.ActionReads],
    action_writes: ap.PerBranch[ap.ActionWrites],
    action_freshness: ap.PerBranch[ap.ActionFreshness],
    unchanged_overlaps: ap.PerBranch[ap.UnchangedOverlaps],
    workspace: str,
    policy_config: Mapping[str, Any],
) -> ap.Dispose:
    by_branch: dict[str, ap.Disposition] = {}
    salvage_winner: str | None = None
    claimed_targets: set[str] = set()
    writer_claimed = False

    for entry in candidates:
        disp, new_targets, transfers_files = _dispose_one(
            entry,
            authority_outcome,
            authority_suffix,
            action_reads[entry.branch_id],
            action_writes[entry.branch_id],
            action_freshness[entry.branch_id],
            unchanged_overlaps[entry.branch_id],
            workspace,
            claimed_targets,
            writer_claimed,
            policy_config,
        )
        if isinstance(disp, ap.Salvage):
            if salvage_winner is None:
                salvage_winner = entry.branch_id
                claimed_targets.update(new_targets)
                writer_claimed = writer_claimed or transfers_files
                by_branch[entry.branch_id] = disp
            else:
                by_branch[entry.branch_id] = ap.Discard()
        else:
            claimed_targets.update(new_targets)
            writer_claimed = writer_claimed or transfers_files
            by_branch[entry.branch_id] = disp
    return ap.Dispose(by_branch)
