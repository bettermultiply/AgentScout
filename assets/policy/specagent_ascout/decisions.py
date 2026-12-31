"""SpecAgent+AScout: COW-isolated Weak drafting, eBPF action_writes audit, and non-binary Salvage.

Upgrades SpecAgent-Vanilla using AScout's native substrate mechanisms:
  1. Millisecond COW overlay (`fs_write: allow`, `launch: lazy`, `max_steps: 8`):
     eliminates static read-only/write guesswork (`is_readonly_bash`) so Weak executes
     reads, edits, writes, and workspace bash/test commands directly inside COW while
     external network / service-restart / out-of-workspace effects stay strictly barred.
  2. Kernel eBPF `action_writes` fast path + rich Strong Verifier:
     - When Weak reaches `max_steps` with zero held actions, zero held final answers,
       `not action_writes.truncated`, and zero published workspace writes, commit via
       kernel-verified `readonly_commit` (`Promote()` with 0 Strong calls).
     - Otherwise send Strong Verifier (`thinking: "low"`, `max_tokens: 2048`) the real
       executed trajectory including actual `edit`/`write` calls, eBPF-recorded
       `modified_files`, and real test/command outputs.
  3. Atomic `Promote()` vs non-binary `Salvage`:
     - Full approval (`j == n`): `Promote()` materializes the COW overlay in milliseconds.
     - Partial/rejected (`j < n`): discard ALL COW file writes (`files=()` always), salvage
       only the verified read-only prefix before any workspace write so bad edits never leak
       into Authority, and optionally fuse Strong's `replacement_action` as `model_output`.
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
    is_workspace_write,
    workspace_shell_boundary,
)
from ascout_policy.readonly_salvage import truncate_text

WORKSPACE_TOOLS = frozenset({'read', 'grep', 'glob', 'ls', 'edit', 'write', 'bash'})
PURE_READ_TOOLS = frozenset({'read', 'grep', 'glob', 'ls'})
WRITE_TOOLS = frozenset({'edit', 'write'})
NETWORK_BINARIES = frozenset({
    'curl', 'wget', 'ssh', 'scp', 'rsync', 'nc', 'ncat', 'telnet', 'ftp', 'sftp', 'socat',
})
NETWORK_GIT_SUBCOMMANDS = frozenset({'push', 'pull', 'fetch', 'clone'})
EXTERNAL_BARRIER_BINARIES = frozenset({
    'docker', 'podman', 'kubectl', 'systemctl', 'service', 'reboot', 'shutdown',
})

_MAX_OBSERVATION_CHARS = 6000
_MAX_HISTORY_TEXT_CHARS = 2000
_MAX_TASK_PROMPT_CHARS = 4000
_MAX_REASON_CHARS = 800
_MAX_REPLACEMENT_ACTION_CHARS = 4000
_DEFAULT_PROMPT_BYTE_BUDGET = 262144

_CODING_TOOL_CONTRACTS: dict[str, dict[str, Any]] = {
    'read': {'required': ['path'], 'properties': {'path': 'string', 'offset': 'integer>=1', 'limit': 'integer>=0'}},
    'edit': {'required': ['path', 'edits'], 'properties': {'path': 'string', 'edits': '[{oldText: string, newText: string}, ...]'}},
    'write': {'required': ['path', 'content'], 'properties': {'path': 'string', 'content': 'string'}},
    'bash': {'required': ['command'], 'properties': {'command': 'string', 'timeout': 'number>0'}},
}


def _cfg(config: Mapping[str, Any] | None) -> Mapping[str, Any]:
    return config or {}


def _tool_name(action: Any) -> str:
    if isinstance(action, Mapping):
        return str(action.get('tool') or action.get('name') or action.get('tool_name') or '')
    return str(getattr(action, 'tool_name', '') or getattr(action, 'tool', '') or getattr(action, 'name', '') or '')


def _args(action: Any) -> Mapping[str, Any]:
    value = action.get('arguments', action.get('input', {})) if isinstance(action, Mapping) else getattr(action, 'arguments', {})
    return value if isinstance(value, Mapping) else {}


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


def _is_network_or_external_bash(command: str) -> str | None:
    for words in bash_commands(command):
        if not words:
            continue
        binary = words[0].rsplit('/', 1)[-1]
        operands = words[1:]
        if binary in NETWORK_BINARIES:
            return 'external_network_barrier'
        if binary == 'git':
            sub = next((w for w in operands if not w.startswith('-')), '')
            if sub in NETWORK_GIT_SUBCOMMANDS:
                return 'external_network_barrier'
        if binary in ('pip', 'pip3', 'uv') and any(w in ('install', 'download') for w in operands):
            return 'external_network_barrier'
        if binary == 'cargo' and 'publish' in operands:
            return 'external_network_barrier'
        if binary in EXTERNAL_BARRIER_BINARIES:
            return 'external_effect_boundary'
    return None


def admit(op: ap.AdmitOp, branch: ap.BranchView) -> bool:
    _ = op
    return not branch.is_candidate and branch.assumption_depth == 0


def extent(
    progress: ap.Progress,
    result_facts: ap.ResultFacts,
    semantic_facts: ap.SemanticFacts,
) -> ap.Extent:
    _ = (progress, result_facts, semantic_facts)
    return ap.Extent.CONTINUE


def effect(effect: ap.EffectAction, workspace: str = '') -> ap.Effect:
    """Allow all workspace tools (including edit/write/pytest) inside COW; block external effects."""
    if effect.domain is not None:
        return ap.Effect.block('external_effect_boundary')
    if effect.kind != 'tool_execution' or effect.tool not in WORKSPACE_TOOLS:
        return ap.Effect.block('external_effect_boundary')

    args = effect.arguments
    if effect.tool != 'bash':
        path = args.get('path')
        if path is not None and not _path_within_workspace(path, workspace):
            return ap.Effect.deny('outside_workspace_boundary')
        guard = check_workspace_effect(effect)
        return guard if guard.mode is not ap.EffectMode.ALLOW else ap.Effect.allow('cow_workspace_tool')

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
    return ap.Effect.allow('cow_workspace_tool')


def _extract_model_text(value: Any) -> str:
    if value is None:
        return ''
    if isinstance(value, str):
        return value.strip()
    if isinstance(value, ap.ToolRecord):
        text = (value.output_text or value.content or '').strip()
        return text if text else _extract_model_text(value.result)
    if isinstance(value, Mapping):
        for key in ('output_text', 'text'):
            if isinstance(value.get(key), str) and value[key].strip():
                return value[key].strip()
        content = value.get('content')
        if isinstance(content, str) and content.strip():
            return content.strip()
        if isinstance(content, list):
            parts = [str(p.get('text', '')) for p in content if isinstance(p, Mapping) and p.get('type') == 'text']
            joined = '\n'.join(p for p in parts if p).strip()
            if joined:
                return joined
        if 'result' in value:
            return _extract_model_text(value['result'])
    return ''


def _result_has_tool_calls(value: Any) -> bool:
    if isinstance(value, ap.ToolRecord):
        return _result_has_tool_calls(value.result)
    if isinstance(value, Mapping):
        calls = value.get('tool_calls')
        if isinstance(calls, Sequence) and not isinstance(calls, (str, bytes)) and len(calls) > 0:
            return True
        if 'result' in value:
            return _result_has_tool_calls(value['result'])
    return False


def _held_tool_action(candidate: ap.CandidateFacts, executed_ids: set[str]) -> ap.BlockedAction | None:
    blocked = getattr(candidate, 'blocked_action', None)
    if blocked is None:
        return None
    if blocked.reason not in (ap.BlockedReason.EFFECT_GATE, 'effect_gate'):
        return None
    if blocked.action_kind not in (None, 'tool_execution', ap.Phase.TOOL_EXECUTION):
        return None
    if not _tool_name(blocked):
        return None
    if blocked.action_id and blocked.action_id in executed_ids:
        return None
    return blocked


def _held_final_answer(
    candidate: ap.CandidateFacts,
    candidate_results: Sequence[ap.ToolRecord],
    config: Mapping[str, Any],
) -> str | None:
    if not bool(config.get('hold_final_answer', True)):
        return None
    branch = getattr(candidate, 'branch', None)
    blocked_reason = getattr(branch, 'blocked_reason', None)
    if blocked_reason in (ap.BlockedReason.EXTENT_REACHED, 'extent_reached', ap.BlockedReason.EFFECT_GATE, 'effect_gate'):
        return None
    model_records = [r for r in candidate_results if getattr(r, 'kind', '') == 'model_inference']
    if model_records:
        last_record = candidate_results[-1]
        if getattr(last_record, 'kind', '') != 'model_inference':
            return None
        status = getattr(last_record, 'status', None)
        if status not in (None, ap.ActionStatus.SUCCEEDED, 'succeeded'):
            return None
        if _result_has_tool_calls(last_record):
            return None
        text = _extract_model_text(last_record)
        return text or None
    branch_status = getattr(branch, 'status', None)
    if branch_status not in (None, ap.BranchStatusKind.FINISHED, 'finished'):
        return None
    if getattr(candidate, 'tool_calls', ()) or _result_has_tool_calls(getattr(candidate, 'result', None)):
        return None
    text = _extract_model_text(getattr(candidate, 'result', None))
    return text or None


def _published_paths_for(record: ap.ActionWriteRecord | ap.ActionWrites | None, workspace: str) -> tuple[str, ...]:
    if record is None:
        return ()
    return tuple(sorted({p for p in record.published_paths if is_workspace_write(p, workspace)}))


def _record_action(
    record: ap.ToolRecord,
    index: int,
    max_obs_chars: int,
    step_writes: Sequence[str] = (),
) -> dict[str, Any]:
    raw_status = getattr(record, 'status', None)
    status = raw_status.value if isinstance(raw_status, ap.ActionStatus) else (str(raw_status) if raw_status is not None else 'succeeded')
    raw_is_error = getattr(record, 'is_error', None)
    is_error = bool(raw_is_error) if raw_is_error is not None else (status == 'failed')
    obs = getattr(record, 'output_text', '') or ''
    entry: dict[str, Any] = {
        'index': index,
        'tool': _tool_name(record),
        'arguments': dict(_args(record)),
        'pending': False,
        'status': status,
        'is_error': is_error,
        'output_text': truncate_text(str(obs), max_obs_chars),
    }
    if record.exit_code is not None:
        entry['exit_code'] = record.exit_code
    if step_writes:
        entry['modified_files'] = list(step_writes)
    return entry


def _record_held_tool(blocked: ap.BlockedAction, index: int) -> dict[str, Any]:
    return {
        'index': index,
        'tool': _tool_name(blocked),
        'arguments': dict(_args(blocked)),
        'pending': True,
        'observation': None,
    }


def _record_held_final(text: str, index: int, max_obs_chars: int) -> dict[str, Any]:
    return {
        'index': index,
        'kind': 'final_answer',
        'text': truncate_text(text, max_obs_chars),
        'pending': True,
        'terminal': True,
        'observation': None,
    }


def _nonempty_str(value: Any) -> bool:
    return isinstance(value, str) and bool(value.strip())


def _valid_edit_args(args: Mapping[str, Any]) -> bool:
    if not _nonempty_str(args.get('path')):
        return False
    edits = args.get('edits')
    if isinstance(edits, list) and len(edits) > 0:
        return all(
            isinstance(item, Mapping)
            and isinstance(item.get('oldText'), str)
            and isinstance(item.get('newText'), str)
            for item in edits
        )
    return isinstance(args.get('oldText'), str) and isinstance(args.get('newText'), str)


def _valid_replacement(value: Any) -> bool:
    if not isinstance(value, Mapping) or value.get('type') == 'message':
        return False
    name = _tool_name(value)
    raw_args = value.get('arguments', value.get('input'))
    if name not in WORKSPACE_TOOLS or not isinstance(raw_args, Mapping):
        return False
    if any(v == 'missing' for v in raw_args.values()):
        return False
    try:
        serialized = json.dumps({'tool': name, 'arguments': dict(raw_args)}, ensure_ascii=False)
    except (TypeError, ValueError):
        return False
    if len(serialized) > _MAX_REPLACEMENT_ACTION_CHARS:
        return False
    if name == 'bash':
        return _nonempty_str(raw_args.get('command'))
    if name == 'read':
        return _nonempty_str(raw_args.get('path'))
    if name == 'write':
        return _nonempty_str(raw_args.get('path')) and isinstance(raw_args.get('content'), str)
    if name == 'edit':
        return _valid_edit_args(raw_args)
    if name in ('grep', 'glob'):
        return bool(raw_args) and ('pattern' not in raw_args or _nonempty_str(raw_args.get('pattern')))
    if name == 'ls':
        return 'path' not in raw_args or isinstance(raw_args.get('path'), str)
    return False


def _coerce_verdict_dict(text: str) -> tuple[dict[str, Any], bool]:
    stripped = text.strip()
    if '```' in stripped:
        fenced = re.search(r'```(?:json)?\s*(\{.*\})\s*```', stripped, re.DOTALL)
        if fenced:
            stripped = fenced.group(1).strip()
    start = stripped.find('{')
    if start < 0:
        raise ValueError('verdict is not a JSON object')
    end = stripped.rfind('}') + 1
    candidate_json = stripped[start:end] if end > start else stripped[start:]
    dropped_replacement = False
    try:
        value = json.loads(candidate_json)
    except json.JSONDecodeError:
        matches = list(re.finditer(r',\s*"replacement_action"\s*:', stripped[start:]))
        if not matches:
            raise
        value = json.loads(stripped[start:start + matches[-1].start()] + '}')
        dropped_replacement = True
    if not isinstance(value, dict):
        raise ValueError('verdict is not a JSON object')
    return value, dropped_replacement


def _verdict(raw: Any, n: int) -> dict[str, Any]:
    if isinstance(raw, Mapping):
        text = raw.get('text', raw.get('output_text', raw.get('content', raw.get('result', ''))))
    else:
        text = raw
    if isinstance(text, Mapping):
        text = text.get('text', text.get('content', text.get('output_text', '')))
    if isinstance(text, list):
        text = ''.join(str(x.get('text', '')) for x in text if isinstance(x, Mapping))
    value, dropped_replacement = _coerce_verdict_dict(str(text))
    if 'accepted_steps' not in value:
        raise ValueError('verdict missing accepted_steps')
    j = value['accepted_steps']
    if type(j) is not int or not 0 <= j <= n:
        raise ValueError('accepted_steps out of range')
    if n > 0 and j == n:
        return {'accepted_steps': j, 'reason': None, 'replacement_action': None}
    raw_reason = value.get('reason')
    if raw_reason is not None and not isinstance(raw_reason, str):
        raise ValueError('reason must be string or null')
    reason = ' '.join((raw_reason or '').split())[:_MAX_REASON_CHARS]
    if not reason:
        reason = 'Strong verifier rejected the drafted trajectory.'
    replacement = None if dropped_replacement else value.get('replacement_action')
    if replacement is not None and not isinstance(replacement, Mapping):
        replacement = None
    return {
        'accepted_steps': j,
        'reason': reason,
        'replacement_action': dict(replacement) if isinstance(replacement, Mapping) else None,
    }


def _verifier_instructions(*, is_final_review: bool = False) -> str:
    final_audit = (
        'FINAL PRE-SUBMISSION AUDIT: This draft proposes the final answer to complete the task. '
        'Inspect the actual code edits and observations (including earlier confirmed_history edits) against every '
        'task requirement and edge case, and verify that relevant existing regression tests (not just narrow '
        'self-written checks) were executed and passed. If any requirement, edge case, or regression check is '
        'missing or subtly wrong, REJECT the final answer (accepted_steps < K, replacement_action: null) with a '
        'concise diagnosis in reason.\n'
    ) if is_final_review else ''
    return (
        'You are the Strong verifier for a COW-isolated Weak-led speculative coding agent.\n'
        'All steps with pending=false (including read, edit, write, and bash/test runs) ALREADY EXECUTED '
        'inside an isolated copy-on-write overlay; modified_files lists the exact kernel eBPF-recorded workspace writes.\n'
        'Review proposed_trajectory (1-indexed steps 1..K) against the task, anchors, confirmed_history, '
        'and modified_files, and commit the longest valid leading prefix 1..j:\n'
        '1. If accepted_steps == K: the ENTIRE COW overlay (all file edits and verified state) will be '
        'atomically promoted into the real workspace. Accept K ONLY when every edit, test outcome, and any '
        'pending external action or final_answer is correct and verified.\n'
        '2. If accepted_steps == j < K: ALL COW file edits are discarded (never leaked into the workspace); '
        'only verified pre-edit read-only observations in 1..j are salvaged to the main agent.\n'
        '3. Executed reads (pending=false, no writes): reject ONLY when arguments are invalid or ungrounded.\n'
        '4. Executed edits/writes/tests (pending=false) and final answers: verify that the edited code actually '
        'implements the requested behavior end-to-end (no no-op stubs or unreachable test assertions) and that '
        'tests genuinely exercise the changed behavior. Reject wrong edits, incomplete fixes, or unverified final answers.\n'
        '5. Rejection diagnosis (j < K): write a concise, evidence-based reason (<= 300 chars) naming the failing step '
        'and what the main agent must do next.\n'
        '6. Fused replacement (j < K): if a single valid next tool call grounded in retained evidence repairs or '
        'continues cleanly, return replacement_action {"tool": "...", "arguments": {...}}, else null.\n'
        f'{final_audit}'
        '7. Output ONLY one raw JSON object with exact keys in this order (no markdown fences, no prose):\n'
        '{"reason": <string or null>, "accepted_steps": <int 0..K>, "replacement_action": <{"tool": "...", "arguments": {...}} or null>}\n'
        'If K > 0 and accepted_steps == K, set both "reason" and "replacement_action" to null.\n\n'
    )


def _build_payload(
    tool_results: Sequence[ap.ToolRecord],
    writes_by_action: Mapping[str, tuple[str, ...]],
    published_writes: Sequence[str],
    writes_truncated: bool,
    held_tool: ap.BlockedAction | None,
    held_final: str | None,
    history: Sequence[ap.ToolRecord],
    user_task: ap.UserTask | None,
    workspace: str,
    *,
    obs_chars: int,
    hist_chars: int,
    hist_limit: int,
) -> dict[str, Any]:
    trajectory: list[dict[str, Any]] = [
        _record_action(
            record,
            index=idx,
            max_obs_chars=obs_chars,
            step_writes=writes_by_action.get(record.action_id, ()),
        )
        for idx, record in enumerate(tool_results, start=1)
    ]
    if held_tool is not None:
        trajectory.append(_record_held_tool(held_tool, index=len(trajectory) + 1))
    elif held_final is not None:
        trajectory.append(_record_held_final(held_final, index=len(trajectory) + 1, max_obs_chars=obs_chars))

    confirmed = []
    for entry in history[-hist_limit:] if hist_limit > 0 else ():
        item: dict[str, Any] = {
            'source': entry.tool_name or entry.role or entry.kind,
            'text': truncate_text(entry.output_text or entry.content, hist_chars),
        }
        if entry.tool_name and entry.arguments:
            item['arguments'] = dict(entry.arguments)
        if entry.is_error is not None:
            item['is_error'] = entry.is_error
        confirmed.append(item)

    payload: dict[str, Any] = {}
    prompts = tuple(getattr(user_task, 'prompts', ()) or ()) if user_task is not None else ()
    if prompts:
        payload['task'] = [truncate_text(p, _MAX_TASK_PROMPT_CHARS) for p in prompts[-2:]]
    if workspace:
        payload['anchors'] = {'workspace_dir': workspace}
    payload['tool_contracts'] = _CODING_TOOL_CONTRACTS
    payload['modified_files'] = list(published_writes)
    if writes_truncated:
        payload['writes_truncated'] = True
    payload['confirmed_history'] = confirmed
    payload['candidate_length'] = len(trajectory)
    payload['proposed_trajectory'] = trajectory
    return payload


def _prompt(
    tool_results: Sequence[ap.ToolRecord],
    writes_by_action: Mapping[str, tuple[str, ...]],
    published_writes: Sequence[str],
    writes_truncated: bool,
    config: Mapping[str, Any],
    history: Sequence[ap.ToolRecord],
    *,
    held_tool: ap.BlockedAction | None = None,
    held_final: str | None = None,
    user_task: ap.UserTask | None = None,
    workspace: str = '',
) -> str:
    header = _verifier_instructions(is_final_review=held_final is not None)
    budget = int(config.get('max_prompt_bytes', _DEFAULT_PROMPT_BYTE_BUDGET))
    obs_cap = int(config.get('max_observation_chars', _MAX_OBSERVATION_CHARS))
    hist_cap = int(config.get('max_history_text_chars', _MAX_HISTORY_TEXT_CHARS))
    rendered = ''
    for obs_chars, hist_chars, hist_limit in (
        (obs_cap, hist_cap, 16),
        (min(obs_cap, 2400), min(hist_cap, 800), 10),
        (min(obs_cap, 800), min(hist_cap, 300), 8),
        (min(obs_cap, 400), min(hist_cap, 160), 4),
        (200, 0, 0),
    ):
        payload = _build_payload(
            tool_results,
            writes_by_action,
            published_writes,
            writes_truncated,
            held_tool,
            held_final,
            history,
            user_task,
            workspace,
            obs_chars=obs_chars,
            hist_chars=hist_chars,
            hist_limit=hist_limit,
        )
        rendered = header + json.dumps(payload, ensure_ascii=False)
        if len(rendered.encode('utf-8')) <= budget:
            return rendered
    return rendered


def _step_mutated_cow(
    record: ap.ToolRecord,
    write_record: ap.ActionWriteRecord | None,
    writes_truncated: bool,
    workspace: str,
) -> bool:
    name = _tool_name(record)
    if name in WRITE_TOOLS:
        return True
    if write_record is not None and (write_record.truncated or bool(_published_paths_for(write_record, workspace))):
        return True
    # Fail closed on non-pure-read tools when eBPF write capture truncated.
    if writes_truncated and name not in PURE_READ_TOOLS:
        return True
    return False


def _salvageable_readonly_prefix(
    tool_results: Sequence[ap.ToolRecord],
    executed_accept: int,
    write_records_by_id: Mapping[str, ap.ActionWriteRecord],
    writes_truncated: bool,
    action_freshness: ap.ActionFreshness,
    workspace: str,
) -> list[ap.DeliveredResult]:
    """Return verified pre-edit read-only steps in 1..executed_accept with files=().

    Stops at the first COW workspace write so neither unaccepted edits nor post-edit
    observations derived from discarded COW state ever leak into Authority.
    """
    salvageable: list[ap.DeliveredResult] = []
    for item in tool_results[:executed_accept]:
        aid = str(getattr(item, 'action_id', '') or '')
        if not aid:
            continue
        if _step_mutated_cow(item, write_records_by_id.get(aid), writes_truncated, workspace):
            break
        if action_freshness.available and not action_freshness.is_fresh(aid):
            break
        salvageable.append(ap.DeliveredResult(
            id=aid,
            notification=f'SpecAgent+AScout accepted read-only step: {_tool_name(item)}',
            files=(),
        ))
    return salvageable


def match(
    candidate: ap.CandidateFacts,
    candidate_results: Sequence[ap.ToolRecord],
    action_writes: ap.ActionWrites,
    action_freshness: ap.ActionFreshness,
    policy_config: Mapping[str, Any],
    capabilities: ap.Capabilities | None = None,
    history: ap.History = (),
    user_task: ap.UserTask | None = None,
    workspace: str = '',
) -> ap.Match:
    config = _cfg(policy_config)
    tool_results = [
        r for r in candidate_results
        if getattr(r, 'kind', '') != 'model_inference' and _tool_name(r)
    ]
    executed_ids = {str(r.action_id) for r in tool_results if getattr(r, 'action_id', None)}
    held_tool = _held_tool_action(candidate, executed_ids)
    held_final = None if held_tool is not None else _held_final_answer(candidate, candidate_results, config)
    executed_count = len(tool_results)
    n = executed_count + (1 if (held_tool is not None or held_final is not None) else 0)

    write_records_by_id = {rec.action_id: rec for rec in action_writes.by_action if rec.action_id}
    writes_by_action = {
        aid: _published_paths_for(rec, workspace)
        for aid, rec in write_records_by_id.items()
    }
    writes_truncated = bool(action_writes.truncated) or any(rec.truncated for rec in action_writes.by_action)
    published_writes = tuple(sorted(
        set(_published_paths_for(action_writes, workspace))
        | {path for paths in writes_by_action.values() for path in paths}
    ))
    freshness_ok = not action_freshness.available or all(
        action_freshness.is_fresh(r.action_id) and not action_freshness.has_waw_conflict(r.action_id)
        for r in tool_results if r.action_id
    )

    if (
        held_tool is None
        and held_final is None
        and n >= int(config.get('max_steps', 8))
        and n > 0
        and not writes_truncated
        and len(published_writes) == 0
        and freshness_ok
    ):
        return ap.Match.compatible({
            'accepted_steps': n,
            'candidate_length': n,
            'executed_steps': executed_count,
            'modified_files': [],
            'writes_truncated': False,
            'reason': None,
            'replacement_action': None,
            'strong_review': False,
            'readonly_commit': True,
        })

    if n == 0:
        return ap.Match.incompatible({
            'accepted_steps': 0,
            'candidate_length': 0,
            'executed_steps': 0,
            'modified_files': list(published_writes),
            'writes_truncated': writes_truncated,
            'reason': 'empty_draft',
            'replacement_action': None,
            'strong_review': False,
        })

    if capabilities is None:
        return ap.Match.incompatible({
            'accepted_steps': 0,
            'candidate_length': n,
            'executed_steps': executed_count,
            'modified_files': list(published_writes),
            'writes_truncated': writes_truncated,
            'reason': 'missing verifier',
            'replacement_action': None,
            'strong_review': True,
        })

    verifier_model = str(config.get('verifier_model', 'zai-coding-cn/glm-5.4'))
    provider, separator, model = verifier_model.partition('/')
    if not separator:
        model = provider
        provider = 'deepseek'
    is_final_review = held_final is not None
    has_workspace_edit = bool(published_writes) or any(_tool_name(r) in WRITE_TOOLS for r in tool_results)
    if is_final_review:
        max_tokens = int(config.get('verifier_final_max_tokens', 16384))
        thinking = config.get('verifier_final_thinking', 'high')
    elif has_workspace_edit:
        max_tokens = int(config.get('verifier_commit_max_tokens', 4096))
        thinking = config.get('verifier_commit_thinking', 'low')
    else:
        max_tokens = int(config.get('verifier_max_tokens', 2048))
        thinking = config.get('verifier_thinking', 'low')
    request: dict[str, Any] = {
        'provider': provider,
        'model': model,
        'prompt': _prompt(
            tool_results,
            writes_by_action,
            published_writes,
            writes_truncated,
            config,
            history,
            held_tool=held_tool,
            held_final=held_final,
            user_task=user_task,
            workspace=workspace,
        ),
        'max_tokens': max_tokens,
    }
    if isinstance(thinking, str) and thinking.strip():
        request['thinking'] = thinking.strip()

    raw = capabilities.model_complete(request)
    try:
        verdict = _verdict(raw, n)
    except (ValueError, TypeError, json.JSONDecodeError) as exc:
        verdict = {'accepted_steps': 0, 'reason': f'Invalid verifier verdict: {exc}', 'replacement_action': None}

    verdict['strong_review'] = True
    verdict['candidate_length'] = n
    verdict['executed_steps'] = executed_count
    verdict['modified_files'] = list(published_writes)
    verdict['writes_truncated'] = writes_truncated
    verdict['has_held_action'] = held_tool is not None
    verdict['has_held_final_answer'] = held_final is not None

    if n > 0 and verdict['accepted_steps'] == n and freshness_ok:
        return ap.Match.compatible(verdict)

    executed_accept = min(max(int(verdict['accepted_steps']), 0), executed_count)
    salvageable = _salvageable_readonly_prefix(
        tool_results,
        executed_accept,
        write_records_by_id,
        writes_truncated,
        action_freshness,
        workspace,
    )
    return ap.Match.incompatible(verdict, salvageable_results=salvageable)


def dispose(candidates: list[ap.DisposeCandidate]) -> ap.Dispose:
    output: dict[str, ap.Disposition] = {}
    promoted = False
    for cand in candidates:
        details = cand.match.details or {}
        j = int(details.get('accepted_steps', 0))
        total_steps = int(details.get('candidate_length', 0))
        can_promote = (
            not promoted
            and cand.match.premise_compatible
            and cand.candidate.full_acceptance_eligible
            and cand.deferred_promote_eligible
            and (details.get('readonly_commit') or (total_steps > 0 and j == total_steps))
        )
        if can_promote:
            promoted = True
            output[cand.branch_id] = ap.Promote()
            continue

        reason = str(details.get('reason') or 'Strong verifier rejected the drafted trajectory.')
        replacement = details.get('replacement_action')
        # Strictly stay within match's verified pre-edit read-only salvage ceiling (files=() always).
        results = [
            ap.DeliveredResult(id=r.id, notification=r.notification, files=())
            for r in cand.filter_deferred_salvage(cand.match.salvageable_results)
        ]
        can_fuse = cand.candidate.model_output_eligible and cand.deferred_model_output_safe
        if _valid_replacement(replacement) and can_fuse:
            output[cand.branch_id] = ap.Salvage(
                results=results,
                model_output=ap.ModelOutput(
                    kind='tool_calls',
                    tool_calls=[{'name': _tool_name(replacement), 'arguments': dict(_args(replacement))}],
                ),
            )
        elif results:
            last = results[-1]
            results[-1] = ap.DeliveredResult(
                id=last.id,
                notification=f'{last.notification} {reason}'.strip(),
                files=(),
            )
            output[cand.branch_id] = ap.Salvage(results=results, model_output=None)
        else:
            output[cand.branch_id] = ap.Discard(notification=reason)
    return ap.Dispose(output)


def on_task_end(
    task: Any,
    authority_actions: Sequence[Any],
    speculations: Sequence[Any],
    meta: Any,
    capabilities: ap.Capabilities,
) -> None:
    _ = (authority_actions, meta)
    rows = []
    for speculation in speculations:
        if isinstance(speculation, Mapping):
            nested = speculation.get('settlements', ())
            if isinstance(nested, Sequence) and not isinstance(nested, (str, bytes, Mapping)):
                rows.extend(nested)
    if not rows:
        settlements = getattr(task, 'settlements', None)
        if settlements is None and isinstance(task, Mapping):
            settlements = task.get('settlements', ())
        if isinstance(settlements, Sequence) and not isinstance(settlements, (str, bytes, Mapping)):
            rows = list(settlements)
    counts = {'Promote': 0, 'Salvage': 0, 'Discard': 0}
    rules: dict[str, int] = {}
    for item in rows:
        kind = item.get('disposition', item.get('kind')) if isinstance(item, Mapping) else type(item).__name__
        if kind in counts:
            counts[kind] += 1
        rule = item.get('rule_name') if isinstance(item, Mapping) else getattr(item, 'rule_name', None)
        if rule:
            rules[str(rule)] = rules.get(str(rule), 0) + 1
    accepted, reviews, repairs = counts['Promote'], sum(counts.values()), counts['Salvage']
    capabilities.record_write('specagent_ascout/latest', {
        'accepted_steps': accepted,
        'review_calls': reviews,
        'repair_calls': repairs,
        'settlements': counts,
        'rules': rules,
        'acceptance_rate': accepted / reviews if reviews else 0.0,
    })
