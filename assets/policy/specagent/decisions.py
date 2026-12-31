"""SpecAgent trajectory drafting, semantic review, and prefix disposal.

Calibrated to SpecAgent (arXiv:2610.21463v1 §3.2, Appendix D Table 9 & D.1)
and the upstream SpecAgent protocol (rp_fused / reflective_prefix).
"""
from __future__ import annotations

import json
import re
from collections.abc import Mapping, Sequence
from typing import Any

import ascout_policy as ap
from ascout_policy.guards import is_readonly_bash

_DEFAULT_READONLY_TOOLS = frozenset({'read', 'grep', 'glob', 'ls'})
_DEFAULT_WRITE_TOOLS = frozenset({'edit', 'write'})

# Upstream SpecAgent (src/specagent/protocol/side_effects.py) 4-level classifier tables.
_MUTATING_EXACT = frozenset({
    'claim_done',
    'python_execute',
    'write_file',
    'edit_file',
    'create_file',
    'create_directory',
    'move_file',
    'search_and_replace',
    'check_in',
    'execute_tool',
})

_READONLY_EXACT = frozenset({
    'list_allowed_directories',
    'list_directory',
    'list_events',
    'get_workbook_metadata',
    'get_document_text',
    'read_data_from_excel',
    'read_file',
    'read',
    'web_search',
    'memory_search',
    'session_status',
    'maps__directions',
    'maps__geocode',
    'maps__distance_matrix',
    'directions',
    'geocode',
    'reverse_geocode',
    'distance_matrix',
    'notion__API-post-search',
    'post_search',
    'post_database_query',
    'check_connection',
    'check_entry_requirements',
    'canvas_health_check',
    'canvas_get_user_profile',
    'canvas_get_course_grades',
    'canvas_get_submission',
    'canvas_get_assignment',
    'canvas_get_course',
    'canvas_get_account_reports',
    'canvas_list_announcements',
    'canvas_list_assignments',
    'canvas_list_courses',
    'canvas_list_quizzes',
    'canvas_list_assignment_groups',
    'canvas_list_account_users',
    'woo_coupons_list',
    'woo_products_list',
    'woo_products_reviews_list',
    'woo_products_categories_list',
    'manage_context',
    'sleep',
    'search',
    'get_document',
    'api_search',
    'search_tools',
    'base64_encode',
    'web_fetch',
    'memory_get',
    'dir_list',
    'resources_list',
    'prompts_list',
    'listaccounts',
    'weather__check',
    'calculator_calculate',
    'cli-mcp-server_show_security_rules',
    'clinicaltrialsgov-mcp-server_clinicaltrials_analyze_trends',
    'context7_resolve-library-id',
    'filesystem_directory_tree',
    'git_git_diff',
    'git_git_diff_staged',
    'git_git_diff_unstaged',
    'git_git_log',
    'git_git_show',
    'mcp-code-executor_check_installed_packages',
    'memory_open_nodes',
    'osm-mcp-server_analyze_commute',
    'osm-mcp-server_analyze_neighborhood',
    'osm-mcp-server_explore_area',
    'osm-mcp-server_geocode_address',
    'osm-mcp-server_reverse_geocode',
    'osm-mcp-server_suggest_meeting_point',
    'whois_whois_as',
    'whois_whois_domain',
    'whois_whois_ip',
    'whois_whois_tld',
    'wikipedia_extract_key_facts',
    'wikipedia_summarize_article_for_query',
    'wikipedia_summarize_article_section',
})

_SAFE_HTTP_METHODS = frozenset({'GET', 'HEAD', 'OPTIONS'})

_WRITE_MARKERS = (
    'create_',
    'write_',
    'update_',
    'send_',
    'add_',
    'delete_',
    'remove_',
    'insert_',
    'upload_',
    'rename_',
    'move_',
    'format_',
    'append_',
    'post_',
    'schedule_',
    'share_',
    'edit_',
    'replace',
    'mark_',
)

_READ_MARKERS = (
    'list_',
    'get_',
    'search_',
    'read_',
    'find_',
    'lookup_',
    'fetch_',
    'describe_',
    'retrieve',
    'track_',
    'estimate_',
    'health',
    'metadata',
)

_READ_SUFFIXES = (
    '_list',
    '_get',
    '_search',
    '_status',
    '_info',
)
_MAX_OBSERVATION_CHARS = 1600
_MAX_HISTORY_TEXT_CHARS = 600
_CODING_MAX_OBSERVATION_CHARS = 6000
_CODING_MAX_HISTORY_TEXT_CHARS = 2000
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


def _readonly_tools(config: Mapping[str, Any]) -> set[str]:
    configured = config.get('readonly_tools')
    return {str(v) for v in configured} if configured is not None else set(_DEFAULT_READONLY_TOOLS)


def _write_tools(config: Mapping[str, Any]) -> set[str]:
    configured = config.get('write_tools')
    return {str(v) for v in configured} if configured is not None else set(_DEFAULT_WRITE_TOOLS)


def _hold_final_answer(config: Mapping[str, Any]) -> bool:
    if 'hold_final_answer' in config:
        return bool(config['hold_final_answer'])
    return str(config.get('adapter', 'coding')).lower() != 'tau2'


def _normalized_suffix(name: str) -> str:
    """Strip an MCP `server__` prefix and `API-` prefix; unify `-` to `_`."""
    suffix = name.rsplit('__', 1)[-1]
    if suffix.startswith('API-'):
        suffix = suffix[4:]
    return suffix.replace('-', '_')


def _tool_class_override(name: str, suffix: str, config: Mapping[str, Any]) -> bool | None:
    classes = config.get('tool_classes')
    if not isinstance(classes, Mapping):
        return None
    for key in (name, suffix):
        if key in classes:
            val = classes[key]
            if isinstance(val, bool):
                return val
            if isinstance(val, str):
                low = val.strip().lower()
                if low in ('write', 'mutating', 'state_changing', 'block'):
                    return True
                if low in ('read', 'readonly', 'read_only', 'allow'):
                    return False
    return None


def _tool_mutates_state(action: Any, config: Mapping[str, Any]) -> bool:
    """SpecAgent 4-level read/write classifier (returns True when action must be held)."""
    name = _tool_name(action)
    if not name:
        return True
    suffix = _normalized_suffix(name)
    candidates = (name, suffix)

    # Level 1: Official tool-class map and explicit write_tools
    override = _tool_class_override(name, suffix, config)
    if override is not None:
        return override
    write_tools = _write_tools(config)
    if any(c in write_tools for c in candidates):
        return True

    # Level 2: Explicit readonly_tools and bash via is_readonly_bash
    if name == 'bash':
        return not is_readonly_bash(_args(action).get('command'))
    readonly_tools = _readonly_tools(config)
    if any(c in readonly_tools for c in candidates):
        return False

    # Level 3: Upstream exact mutating/readonly tables + api_fetch HTTP method check
    if any(c in _MUTATING_EXACT for c in candidates):
        return True
    if any(c in _READONLY_EXACT for c in candidates):
        return False
    if suffix.lower() == 'api_fetch':
        method = str(_args(action).get('method') or '').strip().upper()
        return not method or method not in _SAFE_HTTP_METHODS

    # Level 4: Name-marker heuristics (write markers checked before read markers/suffixes)
    lowered = suffix.lower()
    if any(marker in lowered for marker in _WRITE_MARKERS):
        return True
    prefixes = tuple(str(v) for v in config.get('readonly_prefixes', ()))
    if any(name.startswith(prefix) or suffix.startswith(prefix) for prefix in prefixes):
        return False
    if any(marker in lowered for marker in _READ_MARKERS):
        return False
    if lowered.endswith(_READ_SUFFIXES):
        return False
    return True


def _is_readonly(action: Any, config: Mapping[str, Any]) -> bool:
    name = _tool_name(action)
    return bool(name) and not _tool_mutates_state(action, config)


def _is_held(action: Any, config: Mapping[str, Any]) -> bool:
    name = _tool_name(action)
    if name:
        return _tool_mutates_state(action, config)
    kind = str(action.get('kind', '') if isinstance(action, Mapping) else getattr(action, 'kind', ''))
    return _hold_final_answer(config) and kind in ('final', 'final_answer', 'message', 'text')


def _truncate(text: str, limit: int) -> str:
    if limit <= 0 or len(text) <= limit:
        return text
    marker = '... [truncated]'
    if limit <= len(marker):
        return text[:limit]
    return text[:limit - len(marker)] + marker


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


def admit(op: ap.AdmitOp) -> bool:
    return True


def predict(
    chance: ap.ChanceInfo,
    history: ap.History,
    policy_config: Mapping[str, Any] | None = None,
    capabilities: ap.Capabilities | None = None,
) -> ap.PredictBatch:
    return ap.PredictBatch([ap.Proposal()])


def extent(progress: ap.Progress, result_facts: ap.ResultFacts, semantic_facts: ap.SemanticFacts) -> ap.Extent:
    return ap.Extent.CONTINUE


def effect(effect: ap.EffectAction, policy_config: Mapping[str, Any] | None = None) -> ap.Effect:
    config = _cfg(policy_config)
    if _is_readonly(effect, config):
        return ap.Effect.allow()
    return ap.Effect.block('specagent_pending_strong_review')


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
    if not _hold_final_answer(config):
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


def _record_action(record: Any, index: int = 1, max_obs_chars: int = _MAX_OBSERVATION_CHARS) -> dict[str, Any]:
    raw_status = getattr(record, 'status', None) if not isinstance(record, Mapping) else record.get('status')
    status = raw_status.value if isinstance(raw_status, ap.ActionStatus) else (str(raw_status) if raw_status is not None else 'succeeded')
    raw_is_error = getattr(record, 'is_error', None) if not isinstance(record, Mapping) else record.get('is_error')
    is_error = bool(raw_is_error) if raw_is_error is not None else (status == 'failed')
    obs = getattr(record, 'output_text', '') if not isinstance(record, Mapping) else str(record.get('output_text', record.get('observation', '')) or '')
    exit_code = getattr(record, 'exit_code', None) if not isinstance(record, Mapping) else record.get('exit_code')
    entry: dict[str, Any] = {
        'index': index,
        'tool': _tool_name(record),
        'arguments': dict(_args(record)),
        'pending': False,
        'status': status,
        'is_error': is_error,
        'output_text': _truncate(str(obs), max_obs_chars),
    }
    if exit_code is not None:
        entry['exit_code'] = exit_code
    return entry


def _record_held_tool(blocked: ap.BlockedAction, index: int) -> dict[str, Any]:
    return {
        'index': index,
        'tool': _tool_name(blocked),
        'arguments': dict(_args(blocked)),
        'pending': True,
        'observation': None,
    }


def _record_held_final(text: str, index: int, max_obs_chars: int = _MAX_OBSERVATION_CHARS) -> dict[str, Any]:
    return {
        'index': index,
        'kind': 'final_answer',
        'text': _truncate(text, max_obs_chars),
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


def _valid_replacement(value: Any, config: Mapping[str, Any]) -> bool:
    if not isinstance(value, Mapping):
        return False
    if value.get('type') == 'message':
        return False
    name = _tool_name(value)
    raw_args = value.get('arguments', value.get('input'))
    if not name or not isinstance(raw_args, Mapping):
        return False
    if any(v == 'missing' for v in raw_args.values()):
        return False
    try:
        serialized = json.dumps({'tool': name, 'arguments': dict(raw_args)}, ensure_ascii=False)
    except (TypeError, ValueError):
        return False
    if len(serialized) > _MAX_REPLACEMENT_ACTION_CHARS:
        return False
    suffix = _normalized_suffix(name)
    candidates = (name, suffix)
    write_tools = _write_tools(config)
    tool_classes = config.get('tool_classes') if isinstance(config.get('tool_classes'), Mapping) else {}
    known_mutating = (
        any(c in write_tools for c in candidates)
        or any(c in tool_classes for c in candidates)
        or any(c in _MUTATING_EXACT for c in candidates)
        or suffix.lower() == 'api_fetch'
    )
    allowed = name == 'bash' or _is_readonly(value, config) or known_mutating
    if not allowed:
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
    return True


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
        # Upstream SpecAgent salvage: if truncation damaged only the trailing replacement_action,
        # keep the core verdict and fall back to Strong repair instead of discarding the verdict.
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
        reason = 'Strong verifier rejected the next step.'
    replacement = None if dropped_replacement else value.get('replacement_action')
    if replacement is not None and not isinstance(replacement, Mapping):
        replacement = None
    return {'accepted_steps': j, 'reason': reason, 'replacement_action': dict(replacement) if isinstance(replacement, Mapping) else None}


_FINAL_AUDIT_BLOCK = (
    'FINAL PRE-SUBMISSION AUDIT: This draft proposes the final answer to complete the task. '
    'Inspect the actual code edits and observations (including earlier confirmed_history edits) against every '
    'task requirement and edge case, and verify that relevant existing regression tests (not just narrow '
    'self-written checks) were executed and passed. If any requirement, edge case, or regression check is '
    'missing or subtly wrong, REJECT the final answer (accepted_steps < K, replacement_action: null) with a '
    'concise diagnosis in reason.\n'
)


def _verifier_instructions(adapter: str, *, is_final_review: bool = False) -> str:
    final_audit = _FINAL_AUDIT_BLOCK if (adapter == 'coding' and is_final_review) else ''
    return (
        'You are the Strong prefix verifier for a Weak-led speculative agent.\n'
        'Review proposed_trajectory (1-indexed steps 1..K) against the task, anchors, and confirmed_history, '
        'and commit the longest leading prefix 1..j where every step is justified. Stop at the first defect.\n'
        '1. Executed reads (pending=false): their observation is already real. Reject an executed read ONLY when '
        'the tool or required arguments are invalid, violate a constraint, or invent an ungrounded identifier — '
        'never because another query or order would have been better.\n'
        '2. Pending mutations (pending=true tool calls, observation=null): judge as if the call will execute now. '
        'Reject wrong target paths, ungrounded arguments, wrong edits, or premature commands.\n'
        '3. Pending final answers (kind="final_answer", pending=true): reject if required edits, verification, or '
        'deliverables are missing or if claims contradict observations. Accept only if the task is genuinely complete.\n'
        '4. Rejection diagnosis (j < K): write a concise, evidence-based reason (<= 300 chars) naming the failing step '
        'and what the next step must do, without treating discarded-suffix facts as retained.\n'
        '5. Fused replacement (j < K): if a single valid next tool call from retained evidence repairs or continues '
        'from steps 1..j, return it as replacement_action {"tool": "...", "arguments": {...}}. '
        'Use null when the next step is a text reply or arguments cannot be grounded in retained observations.\n'
        f'{final_audit}'
        '6. Output ONLY one raw JSON object with exact keys in this order (no markdown fences, no prose, no extra keys):\n'
        '{"reason": <string or null>, "accepted_steps": <int 0..K>, "replacement_action": <{"tool": "...", "arguments": {...}} or null>}\n'
        'If K > 0 and accepted_steps == K, set both "reason" and "replacement_action" to null.\n\n'
    )


def _build_payload(
    tool_results: Sequence[ap.ToolRecord],
    held_tool: ap.BlockedAction | None,
    held_final: str | None,
    config: Mapping[str, Any],
    history: Sequence[ap.ToolRecord],
    user_task: ap.UserTask | None,
    workspace: str,
    *,
    obs_chars: int,
    hist_chars: int,
    hist_limit: int,
) -> dict[str, Any]:
    trajectory: list[dict[str, Any]] = [
        _record_action(record, index=idx, max_obs_chars=obs_chars)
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
            'text': _truncate(entry.output_text or entry.content, hist_chars),
        }
        if entry.tool_name and entry.arguments:
            item['arguments'] = dict(entry.arguments)
        if entry.is_error is not None:
            item['is_error'] = entry.is_error
        confirmed.append(item)

    payload: dict[str, Any] = {}
    prompts = tuple(getattr(user_task, 'prompts', ()) or ()) if user_task is not None else ()
    if prompts:
        payload['task'] = [_truncate(p, _MAX_TASK_PROMPT_CHARS) for p in prompts[-2:]]
    if workspace:
        payload['anchors'] = {'workspace_dir': workspace}
    if str(config.get('adapter', 'coding')).lower() != 'tau2':
        payload['tool_contracts'] = _CODING_TOOL_CONTRACTS
    payload['confirmed_history'] = confirmed
    payload['candidate_length'] = len(trajectory)
    payload['proposed_trajectory'] = trajectory
    return payload


def _prompt(
    tool_results: Sequence[ap.ToolRecord],
    config: Mapping[str, Any],
    history: Sequence[ap.ToolRecord],
    *,
    held_tool: ap.BlockedAction | None = None,
    held_final: str | None = None,
    user_task: ap.UserTask | None = None,
    workspace: str = '',
    header: str | None = None,
    enrich_payload: Any = None,
) -> str:
    adapter = str(config.get('adapter', 'coding')).lower()
    if header is None:
        header = _verifier_instructions(adapter, is_final_review=held_final is not None)
    budget = int(config.get('max_prompt_bytes', _DEFAULT_PROMPT_BYTE_BUDGET))
    default_obs = _MAX_OBSERVATION_CHARS if adapter == 'tau2' else _CODING_MAX_OBSERVATION_CHARS
    default_hist = _MAX_HISTORY_TEXT_CHARS if adapter == 'tau2' else _CODING_MAX_HISTORY_TEXT_CHARS
    obs_cap = int(config.get('max_observation_chars', default_obs))
    hist_cap = int(config.get('max_history_text_chars', default_hist))
    rendered = ''
    for obs_chars, hist_chars, hist_limit in (
        (obs_cap, hist_cap, 16),
        (min(obs_cap, 2400), min(hist_cap, 800), 10),
        (min(obs_cap, 800), min(hist_cap, 300), 8),
        (min(obs_cap, 400), min(hist_cap, 160), 4),
        (200, 0, 0),
    ):
        payload = _build_payload(
            tool_results, held_tool, held_final, config, history, user_task, workspace,
            obs_chars=obs_chars, hist_chars=hist_chars, hist_limit=hist_limit,
        )
        if enrich_payload is not None:
            enrich_payload(payload)
        rendered = header + json.dumps(payload, ensure_ascii=False)
        if len(rendered.encode('utf-8')) <= budget:
            return rendered
    return rendered


def _invoke_verifier(
    capabilities: ap.Capabilities,
    prompt: str,
    config: Mapping[str, Any],
    n: int,
    *,
    max_tokens: int | None = None,
    thinking: Any = None,
) -> dict[str, Any]:
    verifier_model = str(config.get('verifier_model', 'zai-coding-cn/glm-5.4'))
    provider, separator, model = verifier_model.partition('/')
    if not separator:
        model, provider = provider, 'deepseek'
    request: dict[str, Any] = {
        'provider': provider,
        'model': model,
        'prompt': prompt,
        'max_tokens': int(config.get('verifier_max_tokens', 2048)) if max_tokens is None else int(max_tokens),
    }
    thinking_val = config.get('verifier_thinking', 'low') if thinking is None else thinking
    if isinstance(thinking_val, str) and thinking_val.strip():
        request['thinking'] = thinking_val.strip()
    raw = capabilities.model_complete(request)
    try:
        return _verdict(raw, n)
    except (ValueError, TypeError, json.JSONDecodeError) as exc:
        return {'accepted_steps': 0, 'reason': f'Invalid verifier verdict: {exc}', 'replacement_action': None}


def match(
    candidate: ap.CandidateFacts,
    candidate_results: Sequence[ap.ToolRecord],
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
    readonly_count = sum(_is_readonly(item, config) for item in tool_results)

    if (
        held_tool is None
        and held_final is None
        and n >= int(config.get('max_steps', 6))
        and n > 0
        and readonly_count == n
    ):
        return ap.Match.compatible({
            'accepted_steps': n,
            'candidate_length': n,
            'executed_steps': executed_count,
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
            'reason': 'empty_draft',
            'replacement_action': None,
            'strong_review': False,
            'policy_config': dict(config),
        })
    if capabilities is None:
        return ap.Match.incompatible({
            'accepted_steps': 0,
            'candidate_length': n,
            'executed_steps': executed_count,
            'reason': 'missing verifier',
            'replacement_action': None,
            'strong_review': True,
            'policy_config': dict(config),
        })
    prompt = _prompt(
        tool_results,
        config,
        history,
        held_tool=held_tool,
        held_final=held_final,
        user_task=user_task,
        workspace=workspace,
    )
    verdict = _invoke_verifier(capabilities, prompt, config, n)
    verdict['strong_review'] = True
    verdict['candidate_length'] = n
    verdict['executed_steps'] = executed_count
    verdict['has_held_action'] = held_tool is not None
    verdict['has_held_final_answer'] = held_final is not None
    verdict['policy_config'] = dict(config)

    if n > 0 and verdict['accepted_steps'] == n:
        return ap.Match.compatible(verdict)
    executed_accept = min(verdict['accepted_steps'], executed_count)
    if executed_accept > 0:
        salvageable = [
            ap.DeliveredResult(
                id=str(item.action_id),
                notification=f'SpecAgent accepted step: {_tool_name(item)}',
                files=(),
            )
            for item in tool_results[:executed_accept]
            if getattr(item, 'action_id', None)
        ]
        return ap.Match.incompatible(verdict, salvageable_results=salvageable)
    return ap.Match.incompatible(verdict)


def _prefix(cand: ap.DisposeCandidate, j: int) -> list[ap.DeliveredResult]:
    records = [
        r for r in (getattr(cand, 'candidate_results', ()) or ())
        if getattr(r, 'kind', '') != 'model_inference' and _tool_name(r)
    ]
    out = []
    for item in records[:j]:
        action_id = str(getattr(item, 'action_id', '') or '')
        if action_id:
            out.append(ap.DeliveredResult(id=action_id, notification=f'SpecAgent accepted step: {_tool_name(item)}', files=()))
    return out


def _dispose_non_promoted(
    cand: ap.DisposeCandidate,
    details: Mapping[str, Any],
    results: list[ap.DeliveredResult],
    replacement_ok: bool,
    *,
    default_reason: str = 'Strong rejected the next action.',
) -> ap.Disposition:
    reason = str(details.get('reason') or default_reason)
    replacement = details.get('replacement_action')
    can_fuse = cand.candidate.model_output_eligible and cand.deferred_model_output_safe
    if replacement_ok and can_fuse:
        return ap.Salvage(
            results=results,
            model_output=ap.ModelOutput(
                kind='tool_calls',
                tool_calls=[{'name': _tool_name(replacement), 'arguments': dict(_args(replacement))}],
            ),
        )
    if results:
        last = results[-1]
        results[-1] = ap.DeliveredResult(
            id=last.id,
            notification=f'{last.notification} {reason}'.strip(),
            files=last.files,
        )
        return ap.Salvage(results=results, model_output=None)
    return ap.Discard(notification=reason)


def dispose(candidates: list[ap.DisposeCandidate]) -> ap.Dispose:
    output: dict[str, ap.Disposition] = {}
    for cand in candidates:
        details = cand.match.details or {}
        j = int(details.get('accepted_steps', 0))
        records = [
            r for r in (getattr(cand, 'candidate_results', ()) or ())
            if getattr(r, 'kind', '') != 'model_inference' and _tool_name(r)
        ]
        total_steps = int(details.get('candidate_length', len(records)))

        if details.get('readonly_commit') or (
            cand.match.premise_compatible and total_steps > 0 and j == total_steps
        ):
            output[cand.branch_id] = ap.Promote()
            continue
        replacement = details.get('replacement_action')
        config = details.get('policy_config', {})
        results = _prefix(cand, min(max(j, 0), len(records)))
        output[cand.branch_id] = _dispose_non_promoted(
            cand, details, results, _valid_replacement(replacement, config),
        )
    return ap.Dispose(output)


def on_task_end(
    task: Any,
    authority_actions: Sequence[Any],
    speculations: Sequence[Any],
    meta: Any,
    capabilities: ap.Capabilities,
) -> None:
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
    if not rows:  # compatibility with the old test summary format
        accepted = sum(1 for item in speculations if isinstance(item, Mapping) and item.get('accepted_steps') is not None)
        reviews = sum(1 for item in speculations if isinstance(item, Mapping) and item.get('strong_review'))
        repairs = sum(1 for item in speculations if isinstance(item, Mapping) and item.get('repair'))
    else:
        accepted, reviews, repairs = counts['Promote'], sum(counts.values()), counts['Salvage']
    capabilities.record_write('specagent/latest', {
        'accepted_steps': accepted, 'review_calls': reviews, 'repair_calls': repairs,
        'settlements': counts, 'rules': rules,
        'acceptance_rate': accepted / reviews if reviews else 0.0,
    })
