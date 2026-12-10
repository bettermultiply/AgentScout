"""Coding policy for the explore → modify → verify cycle."""

from ascout_policy.coding_verification import (
    _INHERIT_CANDIDATE_OPTIONS,
    _REFERENCE_HEADER,
    _authority_has_unverified_edits,
    _authority_run_history,
    _bash_commands,
    _candidate_overrides,
    _completed_verification,
    _contains_verification,
    _covers_verification,
    _deliverable_results,
    _fixture_experiment,
    _history_verifications,
    _mutation,
    _output,
    _passed_verification,
    _passing_verification,
    _readonly_results,
    _render_baseline_output,
    _result_key,
    _safe_results,
    _scratch_path,
    _started_after,
    _succeeded,
    _truncate_baseline_notification,
    _unverified_edit_verifications,
    _unverified_mutations,
    _verification_entry,
    _verification_exit_code,
    _verification_outcome,
    _verification_proposal,
    _with_delivered_results,
    _words,
    _workspace_shell_boundary,
    _workspace_shell_path,
    _workspace_verification,
    _workspace_verification_exit,
    effect as _base_effect,
    extent as _base_extent,
    match_proposal as _base_match_proposal,
    verify_command as _base_verify_command,
)


def _detect_stage(history, current_op, readonly_reset_steps, workspace, *, mutations=None):
    from ascout_policy.post_edit_test import detect_stage

    stage, main_command, unverified = detect_stage(history, current_op, readonly_reset_steps, workspace,
        history_verifications=_history_verifications, unverified_mutations=_unverified_mutations,
        succeeded=_succeeded, words=_words)
    if mutations is not None:
        mutations.extend(unverified)
    return stage, main_command, bool(unverified)



def _fast_model_text(capabilities, prompt, max_tokens):
    try:
        return capabilities.model_complete({'provider': 'deepseek', 'model': 'deepseek-flash',
                                            'prompt': prompt, 'max_tokens': max_tokens})['text']
    except (AttributeError, KeyError, OSError, RuntimeError, ValueError):
        return None


def _predict_verification(history, mutations, main_command, workspace, capabilities, *,
                          allow_simple_remaining=False, edit_only=False):
    from ascout_policy.post_edit_test import predict_verification

    return predict_verification(history, mutations, main_command, workspace, capabilities,
        complete=_fast_model_text, output=_output, workspace_verification=_workspace_verification,
        allow_simple_remaining=allow_simple_remaining, edit_only=edit_only)



def predict(data, *, policy_config, capabilities):
    return _predict(data, policy_config, capabilities, use_history=False)


def predict_from_history(data, *, policy_config, capabilities):
    return _predict(data, policy_config, capabilities, use_history=True)


def _predict(data, policy_config, capabilities, *, use_history):
    chance = data['chance']
    process = data.get('context') or {}
    branches = process.get('active_branches', [])
    history = (data.get('context') or {}).get('history') or []
    workspace = process.get('workspace')
    mutations = []
    history = _with_delivered_results(history, data)
    stage, main_command, edits = _detect_stage(
        history, chance, policy_config.get('readonly_reset_steps', 2), workspace, mutations=mutations)
    if stage == 'verify':
        command = chance['arguments']['command']
        if not _workspace_verification(command, process.get('workspace')):
            return {'abstain': True, 'reason': 'non_workspace_verification'}
        phase, failures = ('post_edit' if edits else 'pre_edit'), [False]
        if edits and policy_config.get('adaptive_dual_tool_speculation', True):
            failures.append(True)
        proposals = [_verification_proposal(failure, phase, policy_config) for failure in failures]
        result = {'generation': 'batch', 'proposals': proposals}
        return result

    if chance.get('kind') not in ('model_inference', 'modelinference'):
        return {'abstain': True, 'reason': 'unrecognized_command'}
    if stage in ('modify_ready', 'modify_early'):
        from ascout_policy.post_edit_test import verification_proposal, verification_running

        if verification_running(process):
            return {'abstain': True, 'reason': 'verification_running'}
        test_enabled = policy_config.get('active_post_edit_test', True)
        modify_enabled = policy_config.get('speculate_early_modify', False)
        if test_enabled or modify_enabled:
            command = main_command if use_history and test_enabled and _workspace_verification(main_command, workspace) else None
            simple_remaining = False
            if not use_history or (command is None and modify_enabled):
                predicted_command, simple_remaining = _predict_verification(
                    history, mutations, main_command, workspace, capabilities,
                    allow_simple_remaining=modify_enabled, edit_only=use_history or not test_enabled)
                if not use_history:
                    command = predicted_command
            if test_enabled and command:
                result = {'generation': 'batch', 'proposals': [verification_proposal(command)]}
                return result
            if (simple_remaining and modify_enabled
                    and not any(branch.get('allow_promote', True) and branch.get('speculation_kind') == 'model_inference'
                                for branch in branches)):
                settings = _candidate_overrides(policy_config, 'early_modify_')
                if settings is not None:
                    return {'generation': 'batch', 'proposals': [{'candidate_guidance': None, **settings}]}
            return {'abstain': True, 'reason': stage if stage == 'modify_early' and not modify_enabled else 'verification_not_ready'}
        return {'abstain': True, 'reason': 'verification_disabled'}
    if stage == 'explore' and any(
            branch.get('allow_promote', True) and branch.get('speculation_kind') == 'model_inference'
            and (branch.get('proposal_provenance') or {}).get('label') != 'active_post_edit_test'
            for branch in branches):
        return {'abstain': True, 'reason': 'active_explore_branch'}
    candidate_count = policy_config.get('candidate_count', 1)
    if candidate_count <= 0:
        return {'abstain': True, 'reason': 'candidate_count_disabled'}
    settings = _candidate_overrides(policy_config, '')
    if settings is None:
        return {'abstain': True, 'reason': 'candidate_model_disabled'}
    if stage == 'explore' and (guidance := policy_config.get('explore_candidate_guidance')):
        settings['candidate_guidance'] = guidance
    return {'generation': 'batch', 'proposals': [dict(settings) for _ in range(candidate_count)]}



def extent(data, *, policy_config, capabilities):
    state = {**data['progress'], **(data.get('context') or {})}
    facts = state.get('semantic_facts', {})
    next_action = facts.get('next_action') or {}
    kind = next_action.get('kind') or state.get('phase')
    model_boundary = state.get('phase') == 'model_inference' or kind == 'model_inference'
    completed = state.get('result_facts', {}).get('completed_tools', [])
    if facts.get('prediction_kind') == 'predicted_tool_calls' and model_boundary:
        return 'stop'
    if (facts.get('speculation_kind') == 'model_inference' and model_boundary
            and len(completed) == 1 and _verification_entry(completed[0])):
        return 'stop'
    return _base_extent(data, policy_config=policy_config, capabilities=capabilities)


def rebalance(data, *, policy_config, capabilities):
    active, paused = data['active'], data['paused']
    context = (data.get('context') or {}).get('scheduling') or {}
    last_edit = max((entry['timestamp_ms'] for entry in context.get('authority_recent_actions', [])
                     if _mutation(entry, None)), default=0)
    failed_limit = policy_config.get('preempt_failed_tools', 2)
    preempt = [branch for branch in active + paused if branch['tool_counts']['failed'] >= failed_limit
               or (not branch.get('allow_promote', True) and branch.get('speculation_kind') == 'model_inference'
                   and branch.get('environment_base') != 'initial' and last_edit > branch['started_at_ms'])]
    removed = {branch['branch_id'] for branch in preempt}
    waiting = context.get('waiting_chance')
    limit = policy_config['max_active_candidates']
    running = [branch for branch in active if branch['branch_id'] not in removed]
    excess = max(0, len(running) - limit + int(bool(waiting and limit > 0)))
    yielding = sorted((branch for branch in running if not branch.get('allow_promote', True)),
                      key=lambda branch: (branch['started_at_ms'], branch['branch_id']))
    evicted = yielding[:excess]
    available = max(0, limit - len(running) + len(evicted) - int(bool(waiting)))
    resumable = sorted((branch for branch in paused if branch['branch_id'] not in removed),
                      key=lambda branch: (branch['started_at_ms'], branch['branch_id']))
    return ([{'branch_id': branch['branch_id'], 'action': 'preempt'} for branch in preempt + evicted]
            + [{'branch_id': branch['branch_id'], 'action': 'resume'} for branch in resumable[:available]])



def _matched_tool_pairs(calls, actions, candidate, workspace):
    """Pair completed tools in execution order and keep their effect dependencies together."""
    from ascout_policy.shell_observations import is_literal_readonly, split_literal_and

    if not calls or not candidate.get('tool_reuse_eligible'):
        return None, False
    if any(not isinstance(call.get('id'), str) for call in calls):
        return None, False

    def relative(path):
        return isinstance(path, str) and all(piece not in ('', '.', '..') and '\0' not in piece for piece in path.split('/'))

    def separate(path, other):
        return relative(other) and path != other and not path.startswith(other + '/') and not other.startswith(path + '/')

    def pair(source, target, running=False):
        name, args = source.get('tool_name'), source.get('arguments') or {}
        target_args = target.get('arguments') or {}
        if name != target.get('name'):
            return None
        result = source.get('result') or {}
        code = _verification_exit_code(result)
        if not running and (source.get('status') not in ('succeeded', 'failed') or type(result.get('is_error')) is not bool):
            return None
        mapping = {'source_action_id': source['action_id'], 'target_action_id': target['id']}
        if name == 'write' and args == target_args and len(calls) > 1:
            path = args.get('path')
            if (isinstance(workspace, str) and workspace.startswith('/') and relative(path) and set(args) == {'path', 'content'} and isinstance(args['content'], str)
                    and (running or not result['is_error']) and all(call is target or call['name'] == 'read'
                        and separate(path, (call.get('arguments') or {}).get('path')) for call in calls)):
                return mapping, path
        if name != 'bash' or not running and (code is None or (code != 0) != result['is_error']):
            return None
        command = args.get('command')
        if not is_literal_readonly(command):
            return None
        if args == target_args and len(calls) > 1:
            return mapping, None
        parts = split_literal_and(target_args.get('command'))
        if not parts or {**args, 'command': target_args['command']} != target_args:
            return None
        if command == parts[0]:
            if running or code == 0:
                mapping.update(arguments={**target_args, 'command': ' && '.join(parts[1:])}, output_position='before')
            return mapping, None
        if command == parts[-1]:
            mapping.update(arguments={**target_args, 'command': ' && '.join(parts[:-1])}, output_position='after')
            return mapping, None
        return None

    active = candidate.get('active_tools') or []
    if active:
        return None, not actions and any(entry.get('started_at_ms') is not None and pair(entry, target, True)
                                         for entry in active for target in calls)
    available = iter(calls)
    pairs = []
    for entry in actions:
        for target in available:
            paired = pair(entry, target)
            if paired:
                pairs.append(paired)
                break
        else:
            return None, False
    if not pairs:
        return None, False
    return [{'mapping': mapping, 'file_dependency': dependency} for mapping, dependency in pairs], False


def _match_model(proposal, outcome, context):
    from ascout_policy.post_edit_test import POST_EDIT_TEST, match_verification

    candidate = context.get('candidate') or {}
    calls = outcome.get('tool_calls') if isinstance(outcome, dict) else None
    actions = [entry for entry in context.get('candidate_results', []) if entry.get('tool_name')]
    payload = proposal.get('payload')
    if payload is None:
        payload = candidate.get('result')
    payload = payload if isinstance(payload, dict) else {}
    predicted = candidate.get('tool_calls') if proposal.get('payload') is None else payload.get('tool_calls')
    predicted = predicted or []
    proactive = (proposal.get('provenance') or {}).get('label') == POST_EDIT_TEST
    workspace = context.get('workspace')
    pairs, running = _matched_tool_pairs(calls, actions, candidate, workspace)
    if pairs:
        return {'verdict': 'compatible', 'details': {'matched_tool_pairs': pairs}}
    if running:
        return {'verdict': 'indeterminate', 'details': {'matching_tool_running': True,
                'audit': 'waiting for matching candidate tool result'}}
    # A model branch can use full acceptance when its only continuation is the
    # same tool request, without speculative assistant text or other actions.
    sole_check = (len(predicted) == 1 and predicted[0].get('name') == 'bash'
                  and _workspace_verification((predicted[0].get('arguments') or {}).get('command'), workspace)
                  and payload.get('content') == predicted)
    if proactive or sole_check:
        if len(calls or []) > 1:
            # Only the batch path can reuse a verification without accepting the other calls.
            return {'verdict': 'incompatible'}
        verdict = match_verification(predicted, outcome, actions, candidate, workspace,
            mutation=_mutation, verification_exit=_workspace_verification_exit)
        if proactive or verdict['verdict'] != 'incompatible':
            return verdict

    if candidate.get('allow_promote', True) and calls:
        return {'verdict': 'indeterminate'}
    verdict = 'incompatible' if isinstance(outcome, dict) and calls == [] else 'indeterminate'
    return {'verdict': verdict}



def match_proposal(data, *, policy_config, capabilities):
    context = data.get('context') or {}
    outcome = (data.get('evidence') or {}).get('outcome', context.get('authority_outcome'))
    if context.get('candidate', {}).get('speculation_kind') == 'model_inference':
        return _match_model(data['proposal'], outcome, context)
    return _base_match_proposal(data, policy_config=policy_config, capabilities=capabilities)


def _dispose_one(entry, context, *, policy_config):
    from ascout_policy.coding_verification import _candidate_context

    resolution = entry['resolution']
    outcome = context.get('authority_outcome')
    candidate = entry.get('candidate') or {}
    proposal = entry.get('proposal') or {}
    provenance = proposal.get('provenance') or {}
    details = (entry.get('match') or {}).get('details') or {}
    cand_ctx = _candidate_context(context, entry)
    discard = {'intent': 'Discard'}
    model = (proposal.get('model_options') or {}).get('model') or (proposal.get('payload') or {}).get('model') or proposal.get('model')
    authority_model = (outcome or {}).get('model') if isinstance(outcome, dict) else None
    fast = model != authority_model if model else bool(provenance.get('extra', {}).get('uses_candidate_model'))
    accepted = resolution == 'accepted'
    if accepted and details.get('matched_tool_pairs'):
        pairs = details['matched_tool_pairs']
        return [{
            'intent': 'Salvage',
            'reuse_tool_result': [pair['mapping'] for pair in pairs],
            'results': [
                {'id': pair['mapping']['source_action_id'],
                 'notification': 'Matching tool result transferred.', 'files': []}
                for pair in pairs if pair.get('file_dependency') is None
            ],
        }]
    if accepted and (not fast or details.get('matched_tool_calls')):
        return [{'intent': 'Promote'}]
    if details.get('verification_running') or details.get('matching_tool_running'):
        return []

    if resolution in ('extent_reached', 'indeterminate') and outcome is None and entry.get('allow_promote', candidate.get('allow_promote', True)):
        return []

    if (resolution == 'indeterminate' and candidate.get('speculation_kind') == 'model_inference'
            and entry.get('allow_promote', candidate.get('allow_promote', True))
            and isinstance(outcome, dict) and outcome.get('tool_calls')):
        return [{'intent': 'Yield', 'results': []}]
    if provenance.get('label') == 'active_post_edit_test':
        safe = _deliverable_results(cand_ctx, candidate, policy_config, outcome=outcome, references=False)
        if not safe:
            return [discard]
        return [{'intent': 'Salvage', 'results': safe}, discard]
    branch = candidate.get('branch') or {}
    stopped = (resolution in ('preempted', 'extent_reached')
               or branch.get('status') == {'blocked': 'extent_reached'}
               or (branch.get('execution_state') or {}).get('turn_active') is False)
    safe = _deliverable_results(cand_ctx, candidate, policy_config, outcome=outcome)
    if not accepted and candidate.get('speculation_kind') == 'model_inference' and (
            not stopped or candidate.get('round_boundary')):
        return [{'intent': 'Yield', 'results': safe}]
    if not safe:
        return [discard]
    return [{'intent': 'Salvage', 'results': safe}] + ([] if accepted else [discard])


def dispose(data, *, policy_config, capabilities):
    from ascout_policy.coding_verification import _finalize_cohort_dispositions

    context = data['context']
    entries = data['candidates']
    raw = {entry['branch_id']: _dispose_one(entry, context, policy_config=policy_config) for entry in entries}
    return _finalize_cohort_dispositions(entries, raw)


def verify_command(data, *, policy_config, capabilities):
    return _base_verify_command(data, policy_config=policy_config, capabilities=capabilities)


def effect(data, *, policy_config, capabilities):
    return _base_effect(data, policy_config=policy_config, capabilities=capabilities)


def baseline_admit(data, *, policy_config, capabilities):
    if not policy_config.get('baseline_enabled', True):
        return False
    context = data.get('context') or {}
    branch = context.get('branch') or {}
    if branch.get('is_candidate') or branch.get('assumption_depth', 0) > 0:
        return False
    prompts = (context.get('user_task') or {}).get('prompts') or []
    state = context.get('policy_state') or {}
    return bool(prompts) and state.get('baseline_prompt_count') != len(prompts)


def baseline_predict(data, *, policy_config, capabilities):
    if not policy_config.get('baseline_enabled', True):
        return {'abstain': True, 'reason': 'baseline_disabled'}
    context = data.get('context') or {}
    prompts = (context.get('user_task') or {}).get('prompts') or []
    settings = _candidate_overrides(policy_config, 'baseline_')
    if settings is None:
        settings = _candidate_overrides(policy_config, '')
    if settings is None:
        return {'abstain': True, 'reason': 'candidate_model_disabled'}
    result = {'generation': 'batch', 'proposals': [{
        **settings,
        'allow_promote': False,
        'environment_base': 'initial',
        'provenance': {'source': 'rule', 'label': 'baseline_verification', 'extra': {'max_steps': 4}},
    }]}
    if prompts and context.get('policy_state') is not None:
        return {'result': result, 'policy_state_patch': {'baseline_prompt_count': len(prompts)}}
    return result


def baseline_extent(data, *, policy_config, capabilities):
    state = {**data['progress'], **(data.get('context') or {})}
    facts = state.get('semantic_facts', {})
    next_action = facts.get('next_action') or {}
    kind = next_action.get('kind') or state.get('phase')
    model_boundary = state.get('phase') == 'model_inference' or kind == 'model_inference'
    completed = state.get('result_facts', {}).get('completed_tools', [])
    if model_boundary and (state['steps_completed'] >= 4
                           or any(_completed_verification(entry, facts.get('workspace')) for entry in completed)):
        return 'stop'
    return 'continue'


def baseline_match(data, *, policy_config, capabilities):
    return {'verdict': 'indeterminate'}


def baseline_dispose(data, *, policy_config, capabilities):
    from ascout_policy.coding_verification import _candidate_context, _finalize_cohort_dispositions

    context = data['context']
    entries = data['candidates']
    discard = {'intent': 'Discard'}
    raw = {}
    for entry in entries:
        bid = entry['branch_id']
        resolution = entry['resolution']
        candidate = entry.get('candidate') or {}
        branch = candidate.get('branch') or {}
        if (resolution not in ('preempted', 'extent_reached', 'task_finished')
                and branch.get('status') not in ({'blocked': 'extent_reached'}, {'blocked': 'effect_gate'}, 'finished')
                and (branch.get('execution_state') or {}).get('turn_active') is not False):
            raw[bid] = [{'intent': 'Yield', 'results': []}]
            continue
        cand_ctx = _candidate_context(context, entry)
        outputs = []
        for item in cand_ctx.get('candidate_results', []):
            if item.get('tool_name') != 'bash' or item.get('status') not in ('failed', 'succeeded'):
                continue
            output = item.get('result') or {}
            code = output.get('exit_code', (output.get('details') or {}).get('exitCode'))
            text = _render_baseline_output(output.get('content'))
            if text or code is not None:
                outputs.append((item, code, text))
        outputs = [item for item in outputs if item[1] in (0, 1)] or outputs
        if not outputs:
            raw[bid] = [discard]
            continue
        notice = ('Initial baseline verification:\nRan in an isolated unmodified initial-repository snapshot, '
                  'so it does not reflect your edits and does not touch your workspace.\n')
        for item, code, text in outputs:
            notice += f"\nCommand: {(item.get('arguments') or {}).get('command', '')}\nExit code: {code if code is not None else 'unavailable'}\nOutput:\n{text}\n"
        raw[bid] = [{'intent': 'Salvage', 'results': [{'id': outputs[0][0]['action_id'],
                     'notification': _truncate_baseline_notification(notice), 'files': []}]}, discard]
    return _finalize_cohort_dispositions(entries, raw)
