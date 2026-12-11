"""Standalone baseline verification policy."""

from ascout_policy import coding_verification as _cv
from ascout_policy.protocol import PredictBatch, Proposal, Provenance
from ascout_policy.verification import is_verification_command

_SCRATCH_DIRS = frozenset({'.pytest_cache', '__pycache__', '.mypy_cache', '.ruff_cache'})


def _is_scratch_write(path: str) -> bool:
    return (
        path == '/tmp'
        or path.startswith('/tmp/')
        or any(part in _SCRATCH_DIRS for part in path.split('/'))
    )


def _has_non_scratch_edit(history, action_writes) -> bool:
    writes_by_action = {
        item['action_id']: (item.get('paths') or (), bool(item.get('truncated')))
        for item in (action_writes or {}).get('by_action') or []
        if isinstance(item, dict) and item.get('action_id')
    }
    for entry in reversed(history or []):
        tool = entry.get('tool_name')
        record = writes_by_action.get(entry.get('action_id'))
        if record is not None:
            paths, truncated = record
            if any(not _is_scratch_write(p) for p in paths) or (truncated and tool in ('edit', 'write')):
                return True
        elif tool in ('edit', 'write') and entry.get('status') == 'succeeded':
            if not _is_scratch_write((entry.get('arguments') or {}).get('path') or ''):
                return True
    return False


def _has_prior_verification(history) -> bool:
    return any(
        entry.get('tool_name') == 'bash'
        and entry.get('status') in ('succeeded', 'failed')
        and is_verification_command((entry.get('arguments') or {}).get('command'))
        for entry in (history or [])
    )


def admit(data, *, policy_config, capabilities):
    context = data.get('context') or {}
    if (context.get('policy_state') or {}).get('baseline_started'):
        return False
    history = context.get('history') or []
    if _has_prior_verification(history):
        return False
    return _has_non_scratch_edit(history, context.get('action_writes'))


def predict(data, *, policy_config, capabilities):
    batch = PredictBatch([
        Proposal(
            base_chance_id='initial',
            provenance=Provenance(source='rule', label='baseline_verification'),
        )
    ]).to_dict()
    if (data.get('context') or {}).get('policy_state') is not None:
        return {'result': batch, 'policy_state_patch': {'baseline_started': True}}
    return batch


def extent(data, *, policy_config, capabilities):
    state = {**data['progress'], **(data.get('context') or {})}
    facts = state.get('semantic_facts') or {}
    next_action = facts.get('next_action') or {}
    kind = next_action.get('kind') or state.get('phase')
    model_boundary = state.get('phase') == 'model_inference' or kind == 'model_inference'
    completed = (state.get('result_facts') or {}).get('completed_tools') or []
    if model_boundary and any(_cv._completed_verification(entry, facts.get('workspace')) for entry in completed):
        return 'stop'
    return 'continue'


def effect(data, *, policy_config, capabilities):
    tool = (data.get('effect') or {}).get('tool')
    if tool in ('edit', 'write'):
        return {'mode': 'deny', 'reason': 'readonly_baseline_verification'}
    return _cv.effect(data, policy_config=policy_config, capabilities=capabilities)


def match_proposal(data, *, policy_config, capabilities):
    return {'verdict': 'indeterminate'}


def _is_finished(entry) -> bool:
    if entry['resolution'] in ('preempted', 'extent_reached', 'task_finished'):
        return True
    branch = (entry.get('candidate') or {}).get('branch') or {}
    return (
        branch.get('status') in ({'blocked': 'extent_reached'}, {'blocked': 'effect_gate'}, 'finished')
        or (branch.get('execution_state') or {}).get('turn_active') is False
    )


def dispose(data, *, policy_config, capabilities):
    context = data['context']
    dispositions = {}
    for entry in data['candidates']:
        bid = entry['branch_id']
        if not _is_finished(entry):
            dispositions[bid] = {'actions': [{'intent': 'Yield', 'results': []}]}
            continue

        cand_ctx = _cv._candidate_context(context, entry)
        bash_results = [
            item for item in cand_ctx.get('candidate_results', [])
            if item.get('tool_name') == 'bash' and item.get('status') in ('succeeded', 'failed')
        ]
        selected = [
            item for item in bash_results
            if is_verification_command((item.get('arguments') or {}).get('command'))
        ] or bash_results
        if not selected:
            dispositions[bid] = {'actions': [{'intent': 'Discard'}]}
            continue

        sections = ['Initial baseline verification (unmodified initial-repository snapshot):']
        for item in selected:
            cmd = (item.get('arguments') or {}).get('command', '')
            out = item.get('result') or {}
            code = out.get('exit_code', (out.get('details') or {}).get('exitCode'))
            text = _cv._render_baseline_output(out.get('content'))
            sections.append(f"Command: {cmd}\nExit code: {code}\nOutput:\n{text}")
        dispositions[bid] = {
            'actions': [
                {'intent': 'Salvage', 'results': [{
                    'id': selected[0]['action_id'],
                    'notification': '\n\n'.join(sections),
                    'files': [],
                }]},
                {'intent': 'Discard'},
            ]
        }
    return {'dispositions': dispositions}
