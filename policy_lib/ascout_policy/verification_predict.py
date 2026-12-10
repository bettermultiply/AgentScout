from .verification import verification_stage_index

_OUTCOME_MAP = {
    'pass': ('pass',),
    'fail': ('fail',),
    'both': ('pass', 'fail'),
}
_SCRATCH_DIRS = frozenset({'.pytest_cache', '__pycache__', '.mypy_cache', '.ruff_cache'})


def _is_scratch_write(path: str) -> bool:
    return (
        path == '/tmp'
        or path.startswith('/tmp/')
        or any(part in _SCRATCH_DIRS for part in path.split('/'))
    )


def predict_outcomes_by_edits(history, action_writes=None) -> tuple[str, ...]:
    """Return ('pass', 'fail') if any non-scratch write happened since the last verification."""
    writes_by_action = {
        item['action_id']: (item.get('paths') or (), bool(item.get('truncated')))
        for item in (action_writes or {}).get('by_action') or []
        if isinstance(item, dict) and item.get('action_id')
    }
    for entry in reversed(history or []):
        tool = entry.get('tool_name')
        if tool == 'bash' and entry.get('status') in ('succeeded', 'failed'):
            command = (entry.get('arguments') or {}).get('command')
            if verification_stage_index(command) is not None:
                return ('pass',)
        action_id = entry.get('action_id')
        record = writes_by_action.get(action_id)
        if record is not None:
            paths, truncated = record
            if any(not _is_scratch_write(p) for p in paths):
                return ('pass', 'fail')
            if truncated and tool in ('edit', 'write'):
                return ('pass', 'fail')
        elif tool in ('edit', 'write') and entry.get('status') == 'succeeded':
            path = (entry.get('arguments') or {}).get('path') or ''
            if not _is_scratch_write(path):
                return ('pass', 'fail')
    return ('pass',)


def _format_history_tail(history, limit: int = 8) -> str:
    lines = []
    for entry in (history or [])[-limit:]:
        tool = entry.get('tool_name')
        if tool:
            args = entry.get('arguments') or {}
            target = args.get('command') or args.get('path') or ''
            lines.append(f"[{tool} ({entry.get('status', '?')})] {str(target)[:200]}")
        elif text := entry.get('text') or entry.get('content'):
            role = entry.get('role', 'assistant')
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
