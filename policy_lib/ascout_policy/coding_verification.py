_REFERENCE_HEADER = 'Additional message for reference:'
_INHERIT_CANDIDATE_OPTIONS = {'model': None, 'thinking': None, 'candidate_guidance': None}


def _verification_entry(entry):
    from ascout_policy.verification import is_verification_command

    return entry.get('tool_name') == 'bash' and is_verification_command(
        (entry.get('arguments') or {}).get('command'))


def _workspace_verification(command, workspace=None):
    from posixpath import normpath
    from ascout_policy.verification import verification_directories

    checks = verification_directories(command)
    root = normpath(workspace) if workspace else None
    for directories in checks:
        cwd = []
        for path in directories:
            for variable in ('$PWD', '${PWD}'):
                if path == variable or path.startswith(variable + '/'):
                    path = '.' + path[len(variable):]
                    break
            if path.startswith('~') or any(char in path for char in '$*?[]{}'):
                return False
            if path.startswith('/'):
                if root is None or not (path == root or path.startswith(root.rstrip('/') + '/')):
                    return False
                cwd = []
                path = path[len(root):].lstrip('/')
            for component in path.split('/'):
                if component == '..':
                    if not cwd:
                        return False
                    cwd.pop()
                elif component and component != '.':
                    cwd.append(component)
    return bool(checks)


def _succeeded(entry):
    return (entry.get('status') == 'succeeded' and entry.get('is_error') is not True
            and (entry.get('result') or {}).get('is_error') is not True)


def _scratch_path(path, workspace, directory):
    from posixpath import normpath, relpath

    if not isinstance(path, str) or any(char in path for char in '$`'):
        return False
    path = normpath(path)
    if workspace and path.startswith('/'):
        relative = relpath(path, workspace)
        if relative != '..' and not relative.startswith('../'):
            path = relative
    first, sep, _ = path.partition('/')
    return (path == '/tmp' or path.startswith('/tmp/')
            or first.startswith('.') and first not in ('.', '..') and (sep or directory))


def _mutation(entry, workspace):
    if entry.get('delivered_verification'):
        return False
    from ascout_policy.info_match import is_readonly_action

    tool, args = entry.get('tool_name'), entry.get('arguments') or {}
    if tool == 'bash' and entry.get('status') in ('succeeded', 'failed'):
        return not is_readonly_action(tool, args) and not _verification_entry(entry)
    return (tool in ('edit', 'write') and _succeeded(entry)
            and isinstance(path := args.get('path'), str) and not _scratch_path(path, workspace, False))


def _completed_verification(entry, workspace=None):
    return _workspace_verification_exit(entry, workspace) is not None


def _workspace_verification_exit(entry, workspace):
    if _verification_entry(entry):
        command = entry['arguments']['command']
        if _workspace_verification(command, workspace):
            return _verification_outcome(command, entry)


def _history_verifications(entry, workspace):
    from ascout_policy.verification import history_verification_commands

    if entry.get('tool_name') == 'bash' and entry.get('status') in ('succeeded', 'failed'):
        code = entry.get('exit_code', _verification_exit_code(entry.get('result') or entry))
        if code in (None, 0, 1):
            for command in history_verification_commands((entry.get('arguments') or {}).get('command')):
                if _workspace_verification(command, workspace):
                    yield {**entry, 'arguments': {'command': command}}


def _with_delivered_results(history, data):
    delivered = [{**check, 'delivered_verification': True}
                 for entry in ((data.get('context') or {}).get('policy_state') or {}).get('delivered_results', [])
                 if entry.get('started_at_ms') is not None
                 for check in _history_verifications(entry, (data.get('context') or data).get('workspace'))]
    if not delivered:
        return history
    return sorted([*history, *delivered], key=lambda entry: entry.get('timestamp_ms') or 0)


def _covers_verification(entry, command, workspace=None):
    from ascout_policy.verification import match_verification_calls

    previous = entry['arguments']['command']
    return previous == command or match_verification_calls(
        [{'name': 'bash', 'arguments': {'command': previous}}],
        [{'name': 'bash', 'arguments': {'command': command}}], workspace=workspace)['matched']


def _started_after(entry, edited):
    started = entry.get('started_at_ms')
    return started is None or edited is None or started >= edited


def _unverified_mutations(history, verifications, workspace):
    latest = None
    for entry, checks in zip(reversed(history), reversed(verifications)):
        if _mutation(entry, workspace) and (latest is None or not _started_after(latest, entry.get('timestamp_ms'))):
            yield entry
        if latest is None and checks:
            latest = checks[-1]


def _authority_has_unverified_edits(history, workspace):
    last_edit = next((entry for entry in reversed(history) if _mutation(entry, workspace)), None)
    if last_edit is None:
        return False
    edited = last_edit.get('timestamp_ms')
    checks = [check for entry in history for check in _history_verifications(entry, workspace)]
    previous = next((check['arguments']['command'] for check in reversed(checks)
                     if not _started_after(check, edited)), None)
    return not any(_started_after(check, edited)
                   and (previous is None or _covers_verification(check, previous, workspace))
                   for check in checks)


def _unverified_edit_verifications(actions, history, workspace, outcome=None, *, freshness=None):
    from ascout_policy.freshness import FRESH, TAINTED

    if isinstance(outcome, dict) and any(
            _mutation({'tool_name': call.get('name'), 'arguments': call.get('arguments'),
                       'status': 'succeeded'}, workspace)
            for call in outcome.get('tool_calls') or []):
        return []
    if not _authority_has_unverified_edits(history, workspace):
        return []
    last_edit = next((entry for entry in reversed(history) if _mutation(entry, workspace)), None)
    edited = last_edit.get('timestamp_ms') if last_edit else None
    covered = [check for entry in history for check in _history_verifications(entry, workspace)
               if _started_after(check, edited)]
    if any(_mutation(entry, workspace) for entry in actions):
        return []
    preserved = []
    for entry in actions:
        if not _completed_verification(entry, workspace):
            continue
        status = freshness.status(entry.get('action_id')) if freshness and freshness.available else None
        if status == TAINTED:
            continue
        if status != FRESH and not _started_after(entry, edited):
            continue
        command = entry['arguments']['command']
        if any(_covers_verification(check, command, workspace) for check in covered):
            continue
        preserved.append(entry)
    return preserved


def verify_command(data, *, policy_config, capabilities):
    from ascout_policy.shell_split import split_by_predicate, top_level_statements
    from ascout_policy.verification import verification_stage_index

    command = data['op'].get('arguments', {}).get('command')
    stmts = top_level_statements(command)
    if not stmts:
        return False
    if len(stmts) == 1:
        return verification_stage_index(stmts[0][1]) is not None
    segments = split_by_predicate(command, lambda stmt: verification_stage_index(stmt) is not None)
    if segments is not None:
        return {'admit': False, 'split': {'segments': segments}}
    return False


def _candidate_overrides(config, prefix):
    fallback = config if prefix in ('early_modify_', 'baseline_') else {}
    model_key = prefix + 'candidate_model'
    if model_key not in config and 'candidate_model' not in fallback:
        return {}
    model = config.get(model_key, fallback.get('candidate_model'))
    if not model:
        return None
    thinking = config.get(prefix + 'candidate_thinking', fallback.get('candidate_thinking', 'off'))
    return {'model': model, 'thinking': 'off' if thinking is False else thinking}


def _with_baseline(result, process, config, state):
    task = process.get('task_id')
    if (config.get('baseline_enabled', True) and process.get('is_authority')
            and 'filesystem' in (process.get('runtime_backends') or [])
            and (task is None or (state or {}).get('baseline_task') != task)
            and not any((b.get('proposal_provenance') or {}).get('label') == 'baseline_verification'
                        and (b.get('active') or b.get('tool_counts', {}).get('bash'))
                        for b in process.get('task_branches', []))):
        settings = _candidate_overrides(config, 'baseline_')
        if settings is None:
            settings = _candidate_overrides(config, '')
        if settings is None:
            return result
        proposals = result.get('proposals', [])
        proposals.append({
            **settings,
            'allow_promote': False, 'environment_base': 'initial',
            'candidate_guidance': ('Based on the current task, run baseline tests covering the files or modules already '
                'affected or likely to be affected (including files that may be modified next). Cover relevant test files '
                'or modules rather than a single narrow test case, without running the entire repository suite. Stop as '
                'soon as you have the test results; do not modify repository files.'),
            'provenance': {'source': 'rule', 'label': 'baseline_verification', 'extra': {'max_steps': 4}},
        })
        result = {'generation': 'batch', 'proposals': proposals}
        if task is not None and state is not None:
            return {'result': result, 'policy_state_patch': {'baseline_task': task}}
    return result


def predict(data, *, policy_config, capabilities):
    chance = data['chance']
    process = data.get('context') or {}
    workspace = process.get('workspace')
    history = _with_delivered_results((data.get('context') or {}).get('history') or [], data)
    checks = [list(_history_verifications(entry, workspace)) for entry in history]
    edits = next(_unverified_mutations(history, checks, workspace), None) is not None
    phase, failures = ('post_edit' if edits else 'pre_edit'), [False]
    if edits and policy_config.get('adaptive_dual_tool_speculation', True):
        failures.append(True)
    proposals = [_verification_proposal(failure, phase, policy_config) for failure in failures]
    return _with_baseline({'generation': 'batch', 'proposals': proposals}, process,
                          policy_config, (data.get('context') or {}).get('policy_state'))


def _verification_proposal(failure, phase, config):
    if failure:
        kind = 'expected_test_failure'
        message = ('The command failed. Do not rerun it. '
                   'Inspect the source code you think may have caused the test failure.')
    else:
        kind, message = 'verification_pass', 'All tests passed.'
    settings = _candidate_overrides(config, 'fail_') if failure else None
    if settings is not None and (guidance := config.get('fail_candidate_guidance')):
        settings['candidate_guidance'] = guidance
    return {
        'payload': {'content': [{'type': 'text', 'text': message}], 'isError': failure},
        'provenance': {'source': 'fast_model' if settings is not None else 'rule', 'label': kind,
                       'extra': {'phase': phase, 'uses_candidate_model': settings is not None}},
        **(settings if settings is not None else _INHERIT_CANDIDATE_OPTIONS),
    }


def extent(data, *, policy_config, capabilities):
    from ascout_policy.degradation import should_stop_degraded

    state = {**data['progress'], **(data.get('context') or {})}
    facts = state.get('semantic_facts', {})
    next_action = facts.get('next_action') or {}
    kind = next_action.get('kind') or state.get('phase')
    model_boundary = state.get('phase') == 'model_inference' or kind == 'model_inference'
    completed = state.get('result_facts', {}).get('completed_tools', [])
    provenance = facts.get('proposal_provenance') or {}
    if provenance.get('label') == 'baseline_verification':
        limit = provenance['extra']['max_steps']
        return 'stop' if model_boundary and (state['steps_completed'] >= limit or any(
            _completed_verification(entry, facts.get('workspace')) for entry in completed)) else 'continue'
    if facts.get('allow_promote') is False:
        return 'stop' if model_boundary else 'continue'
    if facts.get('speculation_kind') == 'tool_execution' and kind == 'tool_execution':
        if _verification_entry({'tool_name': next_action.get('name'), 'arguments': next_action.get('arguments')}):
            workspace = facts.get('workspace')
            for index in range(len(completed) - 1, -1, -1):
                mutation = completed[index]
                if _mutation(mutation, workspace):
                    verified = any(_passing_verification(entry, mutation, workspace) for entry in completed[index + 1:])
                    return 'stop' if verified else 'continue'
            return 'stop'
    if completed and should_stop_degraded(completed, next_action)[0]:
        return 'stop'
    return 'continue'


def _words(command):
    import re
    import shlex

    try:
        words = shlex.split(command, comments=True)
    except ValueError:
        return []
    while words and (re.match(r'^\w+=', words[0]) or words[0] in ('env', 'command', '--')):
        words.pop(0)
    return words


def _bash_commands(command):
    from ascout_policy.shell_parse import iter_shell_tokens as _shell_tokens

    if not isinstance(command, str):
        return
    start = 0
    for match in _shell_tokens(command):
        if match['operator'] in (';', '&', '|', '(', ')', '\n', '`'):
            yield _words(command[start:match.start()])
            start = match.end()
    yield _words(command[start:])


def _workspace_shell_path(path, directories):
    if not isinstance(path, str):
        return False, None
    if path.startswith('$PWD') or path.startswith('${PWD}'):
        prefix = '${PWD}' if path.startswith('${PWD}') else '$PWD'
        if path == prefix:
            path = '.'
        elif path.startswith(prefix + '/'):
            path = path[len(prefix) + 1:]
        else:
            return False, None
    if not path or path.startswith('~') or any(char in path for char in '$`*?[]{}'):
        return False, None
    components = [component for component in path.split('/') if component not in ('', '.')]
    # An absolute target, like a relative one under an unknown base, hides its
    # location in the workspace; only a path without '..' is provably inside.
    if path.startswith('/') or directories is None:
        return ('..' not in components), None
    parts = list(directories)
    for component in components:
        if component == '..':
            if not parts:
                return False, None
            parts.pop()
        else:
            parts.append(component)
    return True, parts


def _workspace_shell_boundary(command):
    from ascout_policy.shell_parse import iter_shell_tokens as _shell_tokens
    import shlex

    if not isinstance(command, str):
        return True
    directories = []
    stack = []
    start = 0

    def inspect(source):
        nonlocal directories
        try:
            words = shlex.split(source, comments=True)
        except ValueError:
            return False
        if not words:
            return True
        name, *operands = words
        if name == 'cd':
            if len(operands) != 1 or operands[0] == '-':
                return False
            resolved, directories = _workspace_shell_path(operands[0], directories)
            return resolved
        for operand in operands:
            candidate = operand.split('=', 1)[1] if '=' in operand and operand.split('=', 1)[0].isidentifier() else operand
            if '..' in candidate.split('/') and not _workspace_shell_path(candidate, directories)[0]:
                return False
        return True

    for token in _shell_tokens(command):
        operator = token['operator']
        if operator == '(':
            if not inspect(command[start:token.start()]):
                return False
            stack.append(list(directories))
            start = token.end()
        elif operator == ')':
            if not inspect(command[start:token.start()]):
                return False
            if not stack:
                return False
            directories = stack.pop()
            start = token.end()
        elif operator in (';', '|', '&', '\n'):
            if not inspect(command[start:token.start()]):
                return False
            start = token.end()
        elif operator == '>':
            if not inspect(command[start:token.start()]):
                return False
            target_text = command[token.end():]
            lexer = shlex.shlex(target_text, posix=True)
            lexer.whitespace_split = True
            target = next(lexer, None)
            if target is None or not _workspace_shell_path(target, directories)[0]:
                return False
            start = token.end()
    return inspect(command[start:]) and not stack


def effect(data, *, policy_config, capabilities):
    action = data['effect']
    tool, args = action.get('tool'), action.get('arguments') or {}
    path = args.get('path')
    if tool in ('read', 'edit', 'write') and isinstance(path, str) and '..' in path.split('/'):
        return {'mode': 'deny', 'reason': 'outside_workspace_boundary'}
    if tool == 'bash':
        command = args.get('command')
        if not _workspace_shell_boundary(command):
            return {'mode': 'deny', 'reason': 'outside_workspace_boundary'}
        for words in _bash_commands(command):
            if not words:
                continue
            name, *operands = words
            name = name.rsplit('/', 1)[-1]
            if (name in ('curl', 'wget', 'ssh', 'scp', 'rsync')
                    or name == 'git' and 'push' in operands
                    or name == 'gh' and 'pr' in operands
                    or name == 'twine' and 'upload' in operands
                    or name in ('npm', 'pnpm', 'yarn') and 'publish' in operands):
                return {'mode': 'block', 'reason': 'external_effect_boundary'}
            if name == 'find' and '/' in operands:
                return {'mode': 'deny', 'reason': 'outside_workspace_boundary'}
    return {'mode': 'allow'}


def _output(outcome):
    content = outcome.get('content', outcome.get('payload', ''))
    if isinstance(content, list):
        return '\n'.join(part['text'] for part in content if part.get('type') == 'text')
    return str(content or '')


def _result_key(entry):
    from posixpath import join, normpath
    from ascout_policy.info_match import normalize_verification_command

    name, args = entry['tool_name'], entry['arguments']
    if _verification_entry(entry):
        directories = []
        command = args['command']
        signature = normalize_verification_command(command, directories=directories)
        return 'verification', normpath(join('.', *directories)), signature or command
    return name, args.get('command') or args.get('path'), args.get('offset'), args.get('limit'), _output(entry.get('result') or entry)


def _safe_results(entries, config, yielded):
    from ascout_policy.shell_parse import entry_output as _entry_output

    latest, seen = {}, set()
    for entry in entries:
        key = _result_key(entry)
        if entry['action_id'] in yielded:
            seen.add(key)
        latest.pop(key, None)
        latest[key] = entry

    max_chars = config.get('max_notification_chars', 12000)
    max_batch_chars = config.get('max_batch_chars', 24000)
    batch_chars = 0
    results = []
    for key, entry in latest.items():
        if entry['action_id'] in yielded or (key[0] == 'verification' and key in seen):
            continue
        output = entry['cropped_output'] if 'cropped_output' in entry else _entry_output(entry)
        name, args = entry['tool_name'], entry['arguments']
        target = args.get('command') or args.get('path')
        if not target or not output.strip():
            continue
        label = f'{name} {target}'
        if name == 'read':
            bounds = [f'{key}={args[key]}' for key in ('offset', 'limit') if key in args]
            if bounds:
                label += f" ({', '.join(bounds)})"
        label = entry.get('cropped_label', label)
        if entry.get('candidate_shell_reference'):
            label = 'candidate shell observation (candidate workspace)'
            output = f"Original command:\n{target}\n\n{output}"
        notification = f'{_REFERENCE_HEADER} {label}\n{output}'
        if max_chars is not None and len(notification) > max_chars:
            marker = '\n... [truncated {} chars] ...\n'
            kept = max_chars - len(marker.format(len(notification)))
            if kept >= 2:
                head = (kept + 1) // 2
                tail = kept // 2
                notification = notification[:head] + marker.format(len(notification) - kept) + notification[-tail:]
            else:
                notification = '...'[:max(0, max_chars)]
        batch_chars += len(notification)
        if results and max_batch_chars and batch_chars > max_batch_chars:
            break
        results.append({'id': entry['action_id'], 'files': [], 'notification': notification})
    return results


def _contains_verification(source):
    from ascout_policy.shell_parse import iter_shell_tokens as _shell_tokens
    from ascout_policy.shell_parse import split_shell_commands as _commands
    from ascout_policy.verification import _is_verification_runner, _unwrap_timeout, is_verification_command

    if is_verification_command(source):
        return True
    commands = _commands(source)
    if commands is None:
        # An opaque compound provides no reliable output boundary.
        return True
    for command in commands:
        redirect = next((token.start() for token in _shell_tokens(command.source)
                         if token['operator'] in ('>', '>>', '2>&1')), len(command.source))
        for words in _bash_commands(command.source[:redirect]):
            stage = _unwrap_timeout(words)
            if stage and stage[1:3] == ['-B', '-m']:
                stage = [stage[0], *stage[2:]]
            if _is_verification_runner(stage):
                return True
    return False


def _readonly_results(actions, workspace, authority_entries, *, authority_after=None, authority_summaries=False):
    from posixpath import join, normpath
    from ascout_policy.info_match import filter_novel_readonly
    from ascout_policy.shell_parse import iter_shell_tokens as _shell_tokens
    edits = [entry['timestamp_ms'] for entry in actions
             if isinstance(entry.get('timestamp_ms'), int) and _mutation(entry, workspace)]
    test_logs = set()

    def exclude(entry):
        if entry.get('tool_name') != 'bash':
            return False
        started = entry.get('started_at_ms')
        modified = isinstance(started, int) and any(edited <= started for edited in edits)
        command = entry['arguments']['command']
        check = _contains_verification(command)
        if check and not modified:
            for token in _shell_tokens(command):
                if token['operator'] in ('>', '>>', '&>', '&>>'):
                    words = _words(command[token.end():])
                    if words:
                        test_logs.add(normpath(join('.', words[0])))
        return _verification_entry(entry) or any(normpath(word) in test_logs for word in _words(command)) or check and not modified

    return filter_novel_readonly(actions, authority_entries, workspace=workspace,
                                 authority_after=authority_after, authority_summaries=authority_summaries,
                                 include_shell_references=True, mutation=lambda entry: _mutation(entry, workspace),
                                 exclude_candidate=exclude)


def _verification_exit_code(result):
    from ascout_policy.verification import verification_exit_code

    return verification_exit_code(result)


def _verification_outcome(command, entry):
    from ascout_policy.verification import verification_outcome

    return verification_outcome(command, entry.get('result') or entry)


def _fixture_experiment(actions, candidate, observations, workspace):
    import json
    from ascout_policy.shell_parse import may_expose_environment
    from ascout_policy.verification import is_verification_command

    source = (candidate.get('pairing') or {}).get('branch_id')
    delivered = [entry for entry in observations if entry.get('source_branch_id')
                 and (entry.get('notification') or '').startswith('Reference\n')]
    known = {entry['notification'] for entry in delivered}
    anchors = {entry.get('action_id') for entry in delivered if entry['source_branch_id'] == source}
    yielded = set(candidate.get('yielded_action_ids') or [])
    material, covered, changed, edited, latest = [], set(), False, None, None
    for entry in sorted(actions, key=lambda entry: entry.get('started_at_ms') or entry.get('timestamp_ms') or 0):
        tool, args, action_id = entry['tool_name'], entry['arguments'], entry['action_id']
        result = entry.get('result') or entry
        output = _output(result)
        mutation = _mutation(entry, workspace)
        edit_attempt = (tool in ('edit', 'write') and isinstance(args.get('path'), str)
                        and not _scratch_path(args['path'], workspace, False))
        check = False
        if tool == 'bash':
            command = args.get('command') or ''
            if may_expose_environment(command):
                continue
            check = is_verification_command(command)
        elif edit_attempt:
            command = f'{tool}\n' + json.dumps(args, ensure_ascii=False, indent=2)
        else:
            continue
        if mutation:
            changed = True
            edited = entry.get('timestamp_ms')
        if not (mutation or edit_attempt or changed and check):
            continue
        material.append((action_id, f'Command:\n{command}\nOutput:\n{output}'))
        if action_id in anchors:
            covered.update(item for item, _ in material)
            material.clear()
            latest = None
        elif (action_id not in yielded and check and changed and _started_after(entry, edited)
              and _verification_outcome(command, entry) == 1):
            latest = action_id, len(material)

    if latest is None:
        return None, covered
    action_id, count = latest
    notification = 'Reference\n' + '\n\n'.join(block for _, block in material[:count])
    covered.update(item for item, _ in material[:count])
    result = {'id': action_id, 'files': [], 'notification': notification}
    return (None if notification in known else result), covered


def _authority_run_history(history, observations):
    # Prefer full observations over older clients' summaries of the same action.
    own = [entry for entry in observations or [] if 'source_branch_id' not in entry]
    observed_ids = {entry['action_id'] for entry in own if entry.get('action_id') is not None}
    return sorted([*(entry for entry in history if entry.get('action_id') not in observed_ids),
                   *own], key=lambda entry: entry.get('timestamp_ms') or 0)


def _deliverable_results(context, candidate, config, *, outcome=None, references=True):
    from ascout_policy.freshness import evaluate_action_freshness

    actions = [entry for entry in context.get('candidate_results', []) if entry.get('tool_name')]
    if not actions:
        return []
    workspace = context.get('workspace')
    observations = context.get('authority_observations')
    history = _with_delivered_results(
        _authority_run_history(context.get('history') or [], observations), context)
    freshness = evaluate_action_freshness(actions, context)
    preserved = _unverified_edit_verifications(actions, history, workspace, outcome=outcome, freshness=freshness)
    yielded = set(candidate.get('yielded_action_ids') or [])
    experiment, experiment_ids = _fixture_experiment(actions, candidate, observations or [], workspace)
    last_edit = next((entry.get('timestamp_ms') for entry in reversed(history)
                      if _mutation(entry, workspace)), None)
    readonly = _readonly_results(
        actions, workspace, observations if observations is not None else history,
        authority_after=last_edit, authority_summaries=observations is None)
    if freshness.available:
        readonly = [entry for entry in readonly if not freshness.is_tainted(entry.get('action_id'))]
    safe = _safe_results([entry for entry in readonly
        if entry['action_id'] not in experiment_ids] + preserved, config, yielded)
    if experiment:
        safe.append(experiment)
    return safe


def _stage_exit_code(command, outcome):
    from ascout_policy.shell_split import split_pipeline_stages, top_level_statements
    from ascout_policy.verification import verification_stage_index

    stmts = top_level_statements(command)
    if not stmts or len(stmts) != 1:
        return None
    stages = split_pipeline_stages(stmts[0][1])
    idx = verification_stage_index(stmts[0][1])
    if idx is None:
        return None
    if len(stages) > 1:
        details = outcome.get('details') if isinstance(outcome.get('details'), dict) else {}
        records = outcome.get('subcommands', details.get('subcommands'))
        if isinstance(records, list) and records and isinstance(records[0], dict):
            pipeline = records[0].get('pipestatus')
            if isinstance(pipeline, list) and idx < len(pipeline) and type(pipeline[idx]) is int:
                return pipeline[idx] if pipeline[idx] in (0, 1) else None
        return None
    code = _verification_exit_code(outcome)
    return code if code in (0, 1) else None


def match_proposal(data, *, policy_config, capabilities):
    context = data.get('context') or {}
    outcome = (data.get('evidence') or {}).get('outcome', context.get('authority_outcome'))
    proposal = data['proposal']
    kind = (proposal.get('provenance') or {}).get('label')
    if outcome is None:
        return {'verdict': 'indeterminate'}
    if isinstance(outcome, dict):
        if kind in ('verification_pass', 'expected_test_failure'):
            authority = context.get('authority') or {}
            command = (authority.get('arguments') or {}).get('command')
            code = _stage_exit_code(command, outcome)
            if kind == 'verification_pass' and code == 0:
                return {'verdict': 'compatible'}
            if kind == 'expected_test_failure' and code == 1:
                return {'verdict': 'compatible'}
    return {'verdict': 'incompatible'}


def _passed_verification(entry, workspace=None):
    return _workspace_verification_exit(entry, workspace) == 0


def _passing_verification(entry, mutation, workspace=None):
    return _started_after(entry, mutation.get('timestamp_ms')) and _passed_verification(entry, workspace)


def _render_baseline_output(content):
    if isinstance(content, str):
        return content
    return '\n'.join(block.get('text', '') for block in content or [] if isinstance(block, dict))


def _truncate_baseline_notification(text):
    limit = 12000
    if len(text) <= limit:
        return text
    marker = ''
    while True:
        remaining = limit - len(marker)
        next_marker = f'\n... [truncated {len(text) - remaining} chars] ...\n'
        if next_marker == marker:
            head = remaining // 2
            return text[:head] + marker + text[-(remaining - head):]
        marker = next_marker


def _candidate_context(context, entry):
    merged = dict(context)
    for key in ('candidate_results', 'action_writes', 'action_reads', 'unchanged_overlaps'):
        if key in entry:
            merged[key] = entry[key]
    return merged


def _notification_only_action(action):
    if action.get('reuse_tool_result') or action.get('model_output') is not None:
        return False
    results = action.get('results')
    return isinstance(results, list) and all(not (item.get('files') or []) for item in results)


def _finalize_cohort_dispositions(entries, raw_actions):
    discard = {'intent': 'Discard'}
    promote_winner = None
    salvage_winner = None
    for entry in entries:
        bid = entry['branch_id']
        actions = raw_actions[bid]
        if not actions:
            continue
        intent = actions[0].get('intent')
        if intent == 'Promote' and promote_winner is None:
            promote_winner = bid
        elif intent == 'Salvage' and len(actions) == 1 and salvage_winner is None:
            salvage_winner = bid
    winner = promote_winner or salvage_winner
    dispositions = {}
    for entry in entries:
        bid = entry['branch_id']
        actions = raw_actions[bid]
        if bid == winner:
            dispositions[bid] = {'actions': actions}
            continue
        if promote_winner is not None:
            if not actions:
                actions = [discard]
            elif actions[0].get('intent') == 'Promote':
                actions = [discard]
            elif actions[0].get('intent') == 'Salvage':
                if _notification_only_action(actions[0]):
                    actions = [actions[0], discard]
                else:
                    actions = [discard]
            elif actions[0].get('intent') == 'Yield':
                results = actions[0].get('results') or []
                if _notification_only_action(actions[0]) and results:
                    actions = [{'intent': 'Salvage', 'results': results}, discard]
                else:
                    actions = [discard]
        elif salvage_winner is not None and actions and actions[0].get('intent') == 'Salvage' and len(actions) == 1:
            actions = [actions[0], discard]
        dispositions[bid] = {'actions': actions}
    return {'dispositions': dispositions}


def _dispose_one(entry, context, *, policy_config):
    resolution = entry['resolution']
    outcome = context.get('authority_outcome')
    candidate = entry.get('candidate') or {}
    proposal = entry.get('proposal') or {}
    provenance = proposal.get('provenance') or {}
    cand_ctx = _candidate_context(context, entry)
    discard = {'intent': 'Discard'}
    if provenance.get('label') == 'baseline_verification':
        branch = candidate.get('branch') or {}
        if (resolution not in ('preempted', 'extent_reached', 'task_finished')
                and branch.get('status') not in ({'blocked': 'extent_reached'}, {'blocked': 'effect_gate'}, 'finished')
                and (branch.get('execution_state') or {}).get('turn_active') is not False):
            return [{'intent': 'Yield', 'results': []}]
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
            return [discard]
        notice = ('Initial baseline verification:\nRan in an isolated unmodified initial-repository snapshot, '
                  'so it does not reflect your edits and does not touch your workspace.\n')
        for item, code, text in outputs:
            notice += f"\nCommand: {(item.get('arguments') or {}).get('command', '')}\nExit code: {code if code is not None else 'unavailable'}\nOutput:\n{text}\n"
        return [{'intent': 'Salvage', 'results': [{'id': outputs[0][0]['action_id'],
                    'notification': _truncate_baseline_notification(notice), 'files': []}]}, discard]
    model = (proposal.get('model_options') or {}).get('model') or (proposal.get('payload') or {}).get('model') or proposal.get('model')
    authority_model = (outcome or {}).get('model') if isinstance(outcome, dict) else None
    fast = model != authority_model if model else bool(provenance.get('extra', {}).get('uses_candidate_model'))
    accepted = resolution == 'accepted'
    if accepted and not fast:
        return [{'intent': 'Promote'}]
    if resolution in ('extent_reached', 'indeterminate') and outcome is None and entry.get('allow_promote', candidate.get('allow_promote', True)):
        return []
    safe = _deliverable_results(cand_ctx, candidate, policy_config, outcome=outcome)
    if not safe:
        return [discard]
    return [{'intent': 'Salvage', 'results': safe}] + ([] if accepted else [discard])


def dispose(data, *, policy_config, capabilities):
    context = data['context']
    entries = data['candidates']
    raw = {entry['branch_id']: _dispose_one(entry, context, policy_config=policy_config) for entry in entries}
    return _finalize_cohort_dispositions(entries, raw)
