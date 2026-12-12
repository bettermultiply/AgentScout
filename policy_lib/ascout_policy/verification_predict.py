from collections.abc import Mapping
from typing import Any

from .shell_split import split_pipeline_stages
from .verification import covers_verification, stage_exit_code, verification_stage_index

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


def _verification_stage(command: str | None) -> str | None:
    if not isinstance(command, str) or not command.strip():
        return None
    idx = verification_stage_index(command)
    if idx is None:
        return None
    stages = split_pipeline_stages(command)
    return stages[idx].strip() if stages and 0 <= idx < len(stages) else command


def _verification_passed(entry: Any, command: str) -> bool:
    if _status_str(entry) != 'succeeded':
        return False
    outcome = _get(entry, 'result') or _get(entry, 'outcome')
    if isinstance(outcome, Mapping):
        code = stage_exit_code(command, outcome)
        if code is not None:
            return code == 0
    return True


def predict_outcomes_by_edits(history, action_writes=None, *, command: str | None = None) -> tuple[str, ...]:
    """Return ('pass', 'fail') if any non-scratch write happened since the last passing covering verification."""
    by_action = _get(action_writes, 'by_action') or ()
    writes_by_action = {}
    for item in by_action:
        aid = _get(item, 'action_id')
        if aid:
            writes_by_action[aid] = (_get(item, 'paths') or (), bool(_get(item, 'truncated')))

    target_stage = _verification_stage(command)
    for entry in reversed(history or ()):
        tool = _get(entry, 'tool_name')
        status = _status_str(entry)
        args = _get(entry, 'arguments') or {}
        if tool == 'bash' and status in ('succeeded', 'failed'):
            prev_cmd = args.get('command')
            prev_stage = _verification_stage(prev_cmd)
            if prev_stage is not None and _verification_passed(entry, prev_cmd):
                if target_stage is None or covers_verification(prev_stage, target_stage):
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
