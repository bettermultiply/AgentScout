from collections.abc import Mapping
from typing import Any

from .verification import verification_stage_index

_OUTCOME_MAP = {
    'pass': ('pass',),
    'fail': ('fail',),
    'both': ('pass', 'fail'),
}
_SCRATCH_DIRS = frozenset({'.pytest_cache', '__pycache__', '.mypy_cache', '.ruff_cache'})


def _get(obj: Any, key: str, default: Any = None) -> Any:
    if obj is None:
        return default
    if isinstance(obj, Mapping):
        return obj.get(key, default)
    return getattr(obj, key, default)


def _status_str(entry: Any) -> str | None:
    status = _get(entry, 'status')
    return status.value if hasattr(status, 'value') else status


def _is_scratch_write(path: str) -> bool:
    return (
        path == '/tmp'
        or path.startswith('/tmp/')
        or any(part in _SCRATCH_DIRS for part in path.split('/'))
    )


def _published_paths_for_item(item: Any, summary_mounts: Any) -> tuple[str, ...]:
    pub = _get(item, 'published_paths')
    if pub is not None:
        return tuple(pub)
    raw_mounts = _get(item, 'mounts')
    if isinstance(raw_mounts, Mapping):
        out: list[str] = []
        for mk, bucket in raw_mounts.items():
            sm = summary_mounts.get(mk) if isinstance(summary_mounts, Mapping) else None
            is_pub = _get(bucket, 'publish')
            if is_pub is None:
                is_pub = _get(sm, 'publish', True)
            if is_pub is not False:
                out.extend(_get(bucket, 'paths') or ())
        return tuple(out)
    return tuple(_get(item, 'paths') or ())


def predict_outcomes_by_edits(history, action_writes=None) -> tuple[str, ...]:
    """Return ('pass', 'fail') if any non-scratch write happened since the last verification."""
    by_action = _get(action_writes, 'by_action') or ()
    summary_mounts = _get(action_writes, 'mounts')
    writes_by_action = {}
    for item in by_action:
        aid = _get(item, 'action_id')
        if aid:
            writes_by_action[aid] = (
                _published_paths_for_item(item, summary_mounts),
                bool(_get(item, 'truncated')),
            )

    for entry in reversed(history or ()):
        tool = _get(entry, 'tool_name')
        status = _status_str(entry)
        args = _get(entry, 'arguments') or {}
        if tool == 'bash' and status in ('succeeded', 'failed'):
            command = args.get('command')
            if verification_stage_index(command) is not None:
                return ('pass',)
        action_id = _get(entry, 'action_id')
        record = writes_by_action.get(action_id)
        if record is not None:
            paths, truncated = record
            if any(not _is_scratch_write(p) for p in paths):
                return ('pass', 'fail')
            if truncated and tool in ('edit', 'write'):
                return ('pass', 'fail')
        elif tool in ('edit', 'write') and status == 'succeeded':
            path = args.get('path') or ''
            if not _is_scratch_write(path):
                return ('pass', 'fail')
    return ('pass',)


def _format_history_tail(history, limit: int = 8) -> str:
    lines = []
    for entry in list(history or ())[-limit:]:
        tool = _get(entry, 'tool_name')
        if tool:
            args = _get(entry, 'arguments') or {}
            target = args.get('command') or args.get('path') or ''
            lines.append(f"[{tool} ({_status_str(entry) or '?'})] {str(target)[:200]}")
        elif text := (_get(entry, 'output_text') or _get(entry, 'text') or _get(entry, 'content')):
            role = _get(entry, 'role', 'assistant')
            lines.append(f"[{role}] {str(text)[:300]}")
    return '\n'.join(lines)


def predict_outcomes_by_model(history, command: str, capabilities, *, model_spec: str) -> tuple[str, ...]:
    """Ask a fast model to predict whether the verification command will pass, fail, or is uncertain (both)."""
    provider, _, model = model_spec.partition('/')
    if not provider or not model:
        return ('pass', 'fail')
    prompt = (
        "Based on the recent agent history and the test command about to run, "
        "predict the likely outcome.\n"
        "Reply with exactly one word: pass, fail, or both.\n\n"
        f"Recent history:\n{_format_history_tail(history)}\n\n"
        f"Command:\n{command}\n\n"
        "Prediction:"
    )
    try:
        raw = capabilities.model_complete({
            'provider': provider,
            'model': model,
            'prompt': prompt,
            'max_tokens': 8,
        })['text']
    except (AttributeError, KeyError, OSError, RuntimeError, ValueError):
        return ('pass', 'fail')
    token = (raw or '').strip().lower().split()[0].strip('.,:;!') if (raw or '').strip() else ''
    return _OUTCOME_MAP.get(token, ('pass', 'fail'))
