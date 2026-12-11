"""Initial read-only handoff and coding verification speculation."""


def _readonly_action(tool, arguments):
    from ascout_policy.info_match import extract_info_set

    if tool in ('read', 'grep', 'glob'):
        path = arguments.get('path', '.')
        return (isinstance(path, str) and '..' not in path.split('/')
                and (tool != 'read' or extract_info_set([{'name': tool, 'arguments': arguments}]).pure_readonly))
    if tool == 'bash':
        command = arguments.get('command')
        return (isinstance(command, str) and bool(command.strip())
                and extract_info_set([{'name': tool, 'arguments': arguments}]).pure_readonly
                and _workspace_shell_boundary(command))
    return False


def admit_readonly_handoff(data, *, policy_config, capabilities):
    state = data['context']['branch']
    if state.get('is_candidate') or state.get('steps_completed') != 1:
        return False
    tools = [(entry.get('tool_name') or entry.get('name'), entry.get('arguments') or {})
             for entry in state.get('recent_actions', []) if entry.get('kind') == 'tool_execution']
    return (all(sum(totals.values()) <= sum(name == tool for name, _ in tools)
                for tool, totals in (state.get('tool_counts') or {}).items())
            and all(_readonly_action(tool, arguments) for tool, arguments in tools))


def readonly_effect(data, *, policy_config, capabilities):
    action = data['effect']
    if _readonly_action(action.get('tool'), action.get('arguments') or {}):
        return {'mode': 'allow'}
    return {'mode': 'block', 'reason': 'readonly_handoff'}


def match_readonly_handoff(data, *, policy_config, capabilities):
    from ascout_policy.info_match import is_readonly_action

    context = data['context']
    status = context['candidate']['branch']['status']
    results = context['candidate_results']
    stopped = status in ({'blocked': 'extent_reached'}, {'blocked': 'effect_gate'})
    failed = any(entry.get('action_kind') == 'model_inference' and entry.get('status') == 'failed'
                 for entry in results)
    if not stopped or failed:
        return {'verdict': 'incompatible'}
    for entry in results:
        tool = entry.get('tool_name')
        args = entry.get('arguments') or {}
        if (_succeeded(entry) and _readonly_action(tool, args)
                and (tool != 'bash' or is_readonly_action(tool, args))):
            return {'verdict': 'compatible'}
    return {'verdict': 'incompatible'}


def dispose_readonly_handoff(data, *, policy_config, capabilities):
    dispositions = {}
    has_accepted = any(entry['resolution'] == 'accepted' for entry in data['candidates'])
    winner_chosen = False
    for entry in data['candidates']:
        branch_id = entry['branch_id']
        resolution = entry['resolution']
        if resolution == 'accepted' and not winner_chosen:
            winner_chosen = True
            actions = [{
                'intent': 'Promote',
                'notification': (
                    'The preceding read-only exploration steps were executed by a fast scout model and may be incomplete. '
                    'Independently verify all affected source files, domains, and tests before deciding on edits or finishing.'
                ),
            }]
        elif resolution == 'extent_reached' and not has_accepted:
            actions = []
        else:
            actions = [{'intent': 'Discard'}]
        dispositions[branch_id] = {'actions': actions}
    return {'dispositions': dispositions}


from ascout_policy.coding_verification import (
    _succeeded,
    _workspace_shell_boundary,
    dispose as _base_dispose,
    effect as _base_effect,
    extent as _base_extent,
    match_proposal as _base_match_proposal,
    predict as _base_predict,
    verify_command as _base_verify_command,
)


def verify_command(data, *, policy_config, capabilities):
    return _base_verify_command(data, policy_config=policy_config, capabilities=capabilities)


def predict(data, *, policy_config, capabilities):
    return _base_predict(data, policy_config=policy_config, capabilities=capabilities)


def verify_extent(data, *, policy_config, capabilities):
    return _base_extent(data, policy_config=policy_config, capabilities=capabilities)


def effect(data, *, policy_config, capabilities):
    return _base_effect(data, policy_config=policy_config, capabilities=capabilities)


def match_proposal(data, *, policy_config, capabilities):
    return _base_match_proposal(data, policy_config=policy_config, capabilities=capabilities)


def dispose(data, *, policy_config, capabilities):
    return _base_dispose(data, policy_config=policy_config, capabilities=capabilities)
