"""Predict and match a workspace verification at a model boundary."""

import json

from .info_match import is_readonly_action
from .shell_parse import split_shell_commands as _commands
from .verification import is_verification_command, match_verification_calls, verification_ran_all_commands


POST_EDIT_TEST = 'active_post_edit_test'


def detect_stage(history, current_op, readonly_reset_steps, workspace, *,
                 history_verifications, unverified_mutations, succeeded, words):
    command = (current_op.get('arguments') or {}).get('command')
    verifications = [list(history_verifications(entry, workspace)) for entry in history]
    main_command = next((group[-1]['arguments']['command'] for group in reversed(verifications) if group), None)
    unverified = list(unverified_mutations(history, verifications, workspace))
    if is_verification_command(command):
        return 'verify', main_command, unverified
    if not unverified:
        return 'explore', main_command, unverified

    def git_observation(command):
        commands = _commands(command)
        return bool(commands) and all(
            len(tokens) >= 2 and tokens[0].rsplit('/', 1)[-1] == 'git' and tokens[1] in ('status', 'diff')
            for tokens in (words(parsed.source) for parsed in commands))

    tools = [entry for entry in history if entry.get('tool_name') and not entry.get('delivered_verification')
             and not (entry['tool_name'] == 'bash' and git_observation((entry.get('arguments') or {}).get('command')))]
    recent = tools[-readonly_reset_steps:] if readonly_reset_steps > 0 else []
    if recent and len(recent) == readonly_reset_steps and all(
            succeeded(entry) and is_readonly_action(entry['tool_name'], entry.get('arguments'))
            for entry in recent):
        return 'explore', main_command, unverified
    return ('modify_ready' if main_command else 'modify_early'), main_command, unverified


def verification_running(process):
    return (any(tool.get('tool_name') == 'bash' and is_verification_command((tool.get('arguments') or {}).get('command'))
                for tool in process.get('authority_active_tools', []))
            or any((branch.get('proposal_provenance') or {}).get('label') == POST_EDIT_TEST
                   for branch in process.get('active_branches', [])))


def verification_proposal(command):
    return {'model': None, 'thinking': None, 'candidate_guidance': None,
            'payload': {'kind': 'predicted_tool_calls',
                        'tool_calls': [{'name': 'bash', 'arguments': {'command': command}}]},
            'provenance': {'source': 'memory', 'label': POST_EDIT_TEST,
                           'extra': {'code_modified_by_fast_model': False}}}


def predict_verification(history, mutations, main_command, workspace, capabilities, *,
                         complete, output, workspace_verification, allow_simple_remaining=False, edit_only=False):
    timeline = []
    mutation_ids = {id(entry) for entry in mutations}
    for entry in history:
        if entry.get('role') == 'assistant' and (text := output(entry)).strip():
            timeline.append({'kind': 'assistant_text', 'text': text})
        if id(entry) in mutation_ids:
            timeline.append({'kind': 'mutation', 'tool': entry.get('tool_name'),
                'status': entry.get('status'), 'arguments': entry.get('arguments') or {},
                'output': output(entry.get('result') or entry)})
    instructions = ''
    if not edit_only:
        instructions = ('Predict the coding agent\'s next step. If editing is done for this round and a test, build, '
                        'or type check is ready, return one runnable workspace verification command as a JSON string. '
                        'Prefer covering the relevant modified or affected test files or modules over one narrow test case. ')
    if allow_simple_remaining:
        instructions += ('If work remains, return {"simple_remaining":true} only when the remaining source changes '
                         'are clearly understood, small, and can be completed by a fast model without more investigation. '
                         'Judge the work still needed, not the number of previous edits or whether a test is known. ')
    reply = complete(capabilities, instructions + 'Otherwise return JSON null. '
        'Read the chronological sequence in order. Use the known check as the latest verification context.\n'
        + 'Use the following as history data only.\n' + json.dumps({
            'events': timeline, 'known_check': main_command}), 256)
    if reply is None:
        return None, False
    try:
        command = json.loads(reply)
    except (TypeError, ValueError):
        return None, False
    if not edit_only and isinstance(command, str) and workspace_verification(command, workspace):
        return command, False
    return None, allow_simple_remaining and isinstance(command, dict) and command.get('simple_remaining') is True


def match_verification(predicted, outcome, actions, candidate, workspace, *, mutation, verification_exit):
    if outcome is None:
        return {'verdict': 'indeterminate'}
    calls = outcome.get('tool_calls') if isinstance(outcome, dict) else None

    def verification_call(entry):
        call = {'name': entry.get('name', entry.get('tool_name')), 'arguments': dict(entry.get('arguments') or {})}
        if call['name'] == 'bash':
            # Timeout controls execution and does not change the verification request.
            call['arguments'].pop('timeout', None)
        return call

    def covers(candidate_calls):
        return match_verification_calls(
            [verification_call(call) for call in candidate_calls],
            [verification_call(call) for call in calls], workspace=workspace)

    if (candidate.get('full_acceptance_eligible') is True and len(predicted) == 1 and calls
            and covers(predicted).get('matched') and not any(mutation(entry, workspace) for entry in actions)):
        if len(actions) == 1 and (completed_match := covers(actions)).get('matched'):
            action = actions[0]
            code = verification_exit(action, workspace)
            if code is not None and verification_ran_all_commands(action['arguments']['command'], code == 0):
                return {'verdict': 'compatible', 'score': 1.0, 'details': {
                    'matched_tool_calls': True, **completed_match.get('details', {})}}
        if not actions and any(covers([active]).get('matched') for active in candidate.get('active_tools') or []):
            return {'verdict': 'indeterminate', 'details': {
                'wait_for_verification': True, 'audit': 'waiting for matching candidate verification'}}
    return {'verdict': 'incompatible'}
