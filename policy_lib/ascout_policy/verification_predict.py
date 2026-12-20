from collections.abc import Mapping
from typing import Any

_OUTCOME_MAP = {
    'pass': ('pass',),
    'fail': ('fail',),
    'both': ('pass', 'fail'),
}


def _get(obj: Any, key: str, default: Any = None) -> Any:
    if obj is None:
        return default
    if isinstance(obj, Mapping):
        return obj.get(key, default)
    return getattr(obj, key, default)


def _status_str(entry: Any) -> str | None:
    status = _get(entry, 'status')
    return status.value if hasattr(status, 'value') else status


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
