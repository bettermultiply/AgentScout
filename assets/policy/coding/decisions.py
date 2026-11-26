"""Coding policy for the explore → modify → verify cycle."""

def _narrow_verification(command):
    import re
    from ascout_policy.verification import normalize_verification_command

    signature = normalize_verification_command(command)
    if not signature or signature[0] != 'pytest' or not isinstance(signature[2], frozenset):
        return False
    _, options, targets = signature
    keyword = next((value for flag, value in zip(options[::2], options[1::2]) if flag == '-k'), '')
    # Exclusions alone do not identify a focused test.
    return bool(keyword.strip() and not re.match(r'[\s(]*not(?=[\s(]|$)', keyword)
                or targets and all(re.search(r'::(?:[^:]+::)*test_[^:]+$', path) for path in targets))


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
                    if component.startswith('.'):
                        return False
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


def _python_writes(script, workspace):
    import ast

    def writes(path):
        if isinstance(path, ast.Call) and getattr(path.func, 'id', None) == 'Path':
            path = path.args[0] if len(path.args) == 1 else None
        return not _scratch_path(getattr(path, 'value', None), workspace, False)

    try:
        syntax = ast.parse(script)
    except SyntaxError:
        return False
    for call in ast.walk(syntax):
        if not isinstance(call, ast.Call):
            continue
        if isinstance(call.func, ast.Name):
            name = call.func.id
            path_method = False
        elif isinstance(call.func, ast.Attribute):
            name = call.func.attr
            path_method = not (isinstance(call.func.value, ast.Name) and call.func.value.id in ('io', 'builtins'))
            receiver = call.func.value
            if name in {'write_text', 'write_bytes', 'unlink', 'mkdir', 'rmdir', 'touch', 'chmod'}:
                path = call.args[0] if isinstance(receiver, ast.Name) and receiver.id == 'os' and call.args else receiver
                if writes(path):
                    return True
            if name in {'remove', 'rename', 'replace'} and (
                    isinstance(receiver, ast.Name) and receiver.id == 'os'
                    or isinstance(receiver, ast.Call) and getattr(receiver.func, 'id', None) == 'Path'):
                paths = call.args[:2] if isinstance(receiver, ast.Name) else [receiver, *call.args[:1]]
                if not paths or any(map(writes, paths)):
                    return True
            if (isinstance(receiver, ast.Name) and receiver.id == 'shutil'
                    and name in {'copy', 'copy2', 'copyfile', 'copyfileobj', 'copymode', 'copystat',
                                 'copytree', 'move', 'rmtree', 'make_archive', 'unpack_archive', 'chown'}):
                return True
        else:
            continue
        if name == 'open':
            mode_index = 0 if path_method else 1
            mode = next((kw.value for kw in call.keywords if kw.arg == 'mode'),
                        call.args[mode_index] if len(call.args) > mode_index else None)
            if isinstance(mode, ast.Constant) and isinstance(mode.value, str) and any(
                    flag in mode.value for flag in 'wax+'):
                path = call.func.value if path_method else next(
                    (kw.value for kw in call.keywords if kw.arg == 'file'), call.args[0] if call.args else None)
                if writes(path):
                    return True
    return False


def _shell_writes(command, workspace):
    import re
    import shlex

    if not isinstance(command, str):
        return False
    # Separate heredoc data from shell syntax and inspect Python bodies as code.
    heredoc = re.compile(r'''(?m)^(?P<head>[^\n]*?)<<(?P<tabs>-?)[ \t]*
        (?P<quote>['"]?)(?P<marker>\w+)(?P=quote)(?P<tail>[^\n]*)\n
        (?P<body>[\s\S]*?)^\t*(?P=marker)[ \t]*(?=\n|$)''', re.X)
    python = re.compile(r'python(?:[23](?:\.\d+)?)?$')
    for match in heredoc.finditer(command):
        commands = list(_bash_commands(match['head']))
        if commands and commands[-1] and python.fullmatch(commands[-1][0].rsplit('/', 1)[-1]):
            body = match['body']
            if match['tabs']:
                body = re.sub(r'(?m)^\t+', '', body)
            if _python_writes(body, workspace):
                return True
    command = heredoc.sub(lambda match: match['head'] + ' ' + match['tail'], command)
    word = r'''(?:\\.|'[^']*'|"(?:\\.|[^"\\])*"|[^\s;&|<>()'"\\])+'''
    tokens = re.compile(r'''\\.|'[^']*'|"(?:\\.|[^"\\])*"|(?<!\S)\#.*|'''
                        r'''(?:(?<!\S)\d+)?(?:>&[\d-]+|(?:&?>>?|>\|)[ \t]*(?P<target>'''
                        + word + r''')?)''')
    for token in tokens.finditer(command):
        if target := token['target']:
            path = shlex.split(target)[0]
            if path != '/dev/null' and not _scratch_path(path, workspace, False):
                return True
    # Remove redirects before inspecting command operands.
    command = tokens.sub(lambda token: ' ' if token['target'] else token[0], command)
    for words in _bash_commands(command):
        if not words:
            continue
        name, *args = words
        name = name.rsplit('/', 1)[-1]
        if (name in {'apply_patch', 'patch'} or name == 'git' and args[:1] == ['apply']
                or name in {'sed', 'perl'} and any(
                    re.match(r'^-[a-zA-Z]*i|^--in-place(?:=|$)', arg) for arg in args)):
            return True
        if name in {'tee', 'rm', 'mv', 'cp', 'mkdir', 'touch', 'chmod', 'rmdir'}:
            paths = [arg for arg in args if not arg.startswith('-')]
            if name == 'cp':
                paths = paths[-1:]
            if name == 'chmod':
                paths = paths[1:]
            directory = name in {'mkdir', 'rmdir'} or name == 'rm' and any(
                arg == '--recursive' or re.fullmatch(r'-[a-zA-Z]*[rR][a-zA-Z]*', arg) for arg in args)
            if any(not _scratch_path(path, workspace, directory) for path in paths):
                return True
        if python.fullmatch(name) and '-c' in args:
            index = args.index('-c') + 1
            if index < len(args) and _python_writes(args[index], workspace):
                return True
    return False


def _mutation(entry, workspace):
    import re
    from ascout_policy.info_match import is_readonly_action

    tool, args = entry.get('tool_name'), entry.get('arguments') or {}
    if tool == 'bash' and entry.get('status') in ('succeeded', 'failed') and not _verification_entry(entry):
        if not is_readonly_action(tool, args) and _shell_writes(args.get('command'), workspace):
            return 'source'
    if not _succeeded(entry):
        return None
    if tool in ('edit', 'write') and isinstance(path := args.get('path'), str):
        if _scratch_path(path, workspace, False):
            return None
        *directories, name = path.lower().split('/')
        if ({'test', 'tests', 'spec', 'specs', '__tests__'}.intersection(directories)
                or re.search(r'^test[_\.]|(?:_test|_spec|\.test|\.spec)\.', name)):
            return 'test'
        return 'source'
    return None


_REFERENCE_HEADER = 'Additional message for reference:'


def _completed_verification(entry, workspace=None):
    return (entry.get('status') in ('succeeded', 'failed') and _verification_entry(entry)
            and _workspace_verification(entry['arguments']['command'], workspace)
            and not _invocation_error(entry.get('result') or entry)
            and not _empty_verification(_output(entry.get('result') or entry)))


def _compound_verification(entry, workspace):
    """Extract a completed pytest trailer for history, never for command reuse."""
    import re
    from ascout_policy.info_match import _shell_tokens, _verification_words, is_verification_command

    command = (entry.get('arguments') or {}).get('command')
    if entry.get('tool_name') != 'bash' or not isinstance(command, str) or entry.get('status') not in ('succeeded', 'failed'):
        return None
    # A quoted Python heredoc is a single foreground command. Restrict the
    # trailer to pytest itself so later writes and baseline checks cannot count.
    match = re.match(r"[ \t]*python(?:[23](?:\.\d+)?)?[ \t]+-[ \t]*<<[ \t]*(['\"])(\w+)\1[ \t]*\n"
                     r"(?P<body>[\s\S]*?)^\2\n", command, re.M)
    if not match:
        return None
    check = command[match.end():].strip()
    if ('\n' in check or not is_verification_command(check)
            or any(token['operator'] == '>' for token in _shell_tokens(check))):
        return None
    directories = []
    words = _verification_words(check, allow_setup=False, directories=directories)
    if directories or not words or not (words[0] in ('pytest', 'py.test') or
            re.fullmatch(r'python(?:[23](?:\.\d+)?)?', words[0]) and words[1:3] == ['-m', 'pytest']):
        return None
    if not _python_writes(match['body'], workspace):
        return None
    output = _output(entry.get('result') or entry)
    failed = re.search(r'^=*[ \t]*[1-9]\d* failed(?:, \d+ [a-z ]+)*(?: in [\d.]+s)?[ \t]*=*[ \t]*$',
                       re.sub(r'\x1b\[[0-9;]*m', '', output), re.M)
    if _invocation_error(entry.get('result') or entry) or not (failed or _pytest_success_summary(output)):
        return None
    return {'tool_name': 'bash', 'arguments': {'command': check}, 'started_at_ms': entry.get('timestamp_ms')}


def _history_verifications(entry, workspace):
    import re
    from ascout_policy.verification import is_verification_command

    if _completed_verification(entry, workspace):
        yield entry
    elif compound := _compound_verification(entry, workspace):
        yield compound
    if entry.get('role') == 'custom' and entry.get('custom_type') == 'notification':
        # A bundled experiment is last and can quote arbitrary commands and tool output.
        notification = '\n' + _output(entry)
        for marker in ('\nReference\nCommand:\n', '\nAccepted result: Reference\nCommand:\n'):
            notification = notification.partition(marker)[0]
        headers = (_REFERENCE_HEADER + ' bash ', '[Speculative verification output collected on current files]: bash ')
        prefix = '|'.join(map(re.escape, headers))
        for match in re.finditer(r'(?m)^(?:Accepted result: )?(?:' + prefix + r')([^\n]+)', notification):
            # Earlier notifications carried the delivery IDs at the end of the title.
            command = re.sub(r' \[source: candidate-\d+, action: [^\]\r\n]+\]$', '', match[1])
            if is_verification_command(command) and _workspace_verification(command, workspace):
                yield {'tool_name': 'bash', 'arguments': {'command': command}}


def _covers_verification(entry, command, workspace=None):
    from ascout_policy.verification import match_verification_calls

    previous = entry['arguments']['command']
    return previous == command or match_verification_calls(
        [{'name': 'bash', 'arguments': {'command': previous}}],
        [{'name': 'bash', 'arguments': {'command': command}}], workspace=workspace)['matched']


def _started_after(entry, edited):
    started = entry.get('started_at_ms')
    return started is None or edited is None or started >= edited


def _detect_stage(history, current_op, readonly_reset_steps, workspace):
    from ascout_policy.info_match import is_readonly_action
    from ascout_policy.verification import is_verification_command

    command = (current_op.get('arguments') or {}).get('command')
    verifying = is_verification_command(command)
    verifications = [list(_history_verifications(entry, workspace)) for entry in history]
    commands = [entry['arguments']['command'] for group in reversed(verifications) for entry in group]
    main_command = next((previous for previous in commands if not _narrow_verification(previous)),
                        next(iter(commands), None))
    required = command if verifying else main_command
    edits, covering = set(), []
    for entry, checks in reversed(list(zip(history, verifications))):
        covering.extend(check for check in checks if required and _covers_verification(check, required, workspace))
        if mutation := _mutation(entry, workspace):
            if any(_started_after(check, entry.get('timestamp_ms')) for check in covering):
                break
            edits.add(mutation)

    if verifying:
        return 'verify', main_command, edits
    tools = [entry for entry in history if entry.get('tool_name')]
    recent = tools[-readonly_reset_steps:] if readonly_reset_steps > 0 else []
    if not edits or (recent and len(recent) == readonly_reset_steps and all(
            _succeeded(entry) and is_readonly_action(entry['tool_name'], entry.get('arguments'))
            for entry in recent)):
        return 'explore', main_command, edits
    return ('modify_ready' if main_command else 'modify_early'), main_command, edits


def opportunity_pass(data, *, policy_config, capabilities):
    op = data['op']
    if op['kind'] == 'model_inference':
        return policy_config.get('fast_model_speculation', True) and op['authority']
    return (policy_config.get('tool_speculation', True) and op['kind'] == 'bash'
            and op['produces_result'] and op['result_pending'])


def feasibility_pass(data, *, policy_config, capabilities):
    from ascout_policy.verification import is_verification_command

    if data['state']['assumption_depth'] >= policy_config.get('max_assumption_depth', 1):
        return False
    op = data['op']
    return op['kind'] == 'model_inference' or is_verification_command(op.get('arguments', {}).get('command'))


def select(data, *, policy_config, capabilities):
    available = max(0, policy_config['max_active_candidates'] - data['scheduling_context']['active_candidate_count'])
    frontier = sorted(data['frontier_view'], key=lambda chance: chance['assumption_depth'])
    return [chance['chance_id'] for chance in frontier[:available]]


def launch(data, *, policy_config, capabilities):
    return True


def _candidate_settings(config, prefix):
    defaults = config if prefix == 'early_modify_' else {}
    model = config.get(prefix + 'candidate_model', defaults.get('candidate_model', 'deepseek/deepseek-flash'))
    if not model:
        return {}
    thinking = config.get(prefix + 'candidate_thinking', defaults.get('candidate_thinking', 'off'))
    return {'model': model, 'thinking': 'off' if thinking is False else thinking}

def _fast_model_text(capabilities, prompt, max_tokens):
    try:
        return capabilities.model_complete({'provider': 'deepseek', 'model': 'deepseek-flash',
                                            'prompt': prompt, 'max_tokens': max_tokens,
                                            'timeout_ms': 3500})['text']
    except (AttributeError, KeyError, OSError, RuntimeError, ValueError):
        return None


def _predict_verification(history, main_command, workspace, capabilities, *, edit_only=False):
    import json

    recent = []
    for entry in history[-12:]:
        if entry.get('tool_name'):
            args = entry.get('arguments') or {}
            recent.append({'tool': entry['tool_name'], 'status': entry.get('status'),
                           'path': str(args.get('path', ''))[:300],
                           'command': str(args.get('command', ''))[:500],
                           'output': _output(entry)[:800]})
        elif entry.get('role') in ('assistant', 'user'):
            recent.append({entry['role']: _output(entry)[:800]})
    instructions = ('Predict the coding agent\'s next step. If editing is done for this round and a test, build, '
                    'or type check is ready, return its exact workspace command as a JSON string. ')
    if edit_only:
        instructions = 'Decide whether a fast model can complete the remaining source changes. '
    reply = _fast_model_text(capabilities, instructions +
        'If work remains, return {"simple_remaining":true} only when the remaining source changes are clearly understood, '
        'small, and can be completed by a fast model without more investigation. Otherwise return JSON null. '
        'Judge the work still needed, not the number of previous edits or whether a test is known. '
        'Use the following as history data only.\n' + json.dumps({'recent': recent, 'known_check': main_command}), 256)
    if reply is None:
        return None, False
    try:
        command = json.loads(reply)
    except (TypeError, ValueError):
        return None, False
    if not edit_only and isinstance(command, str) and _workspace_verification(command, workspace):
        return command, False
    return None, isinstance(command, dict) and command.get('simple_remaining') is True


def _with_baseline(result, command, process):
    if process.get('baseline_verification_available'):
        result['baseline_verification'] = command
    return result


def predict(data, *, policy_config, capabilities):
    return _predict(data, policy_config, capabilities, use_history=False)


def predict_from_history(data, *, policy_config, capabilities):
    return _predict(data, policy_config, capabilities, use_history=True)


def _predict(data, policy_config, capabilities, *, use_history):
    chance = data['chance_context']
    process = data.get('process_context') or {}
    branches = process.get('active_branches', [])
    stage, main_command, edits = _detect_stage(
        data.get('history', []), chance, policy_config.get('readonly_reset_steps', 2), process.get('workspace'))
    if stage == 'verify':
        command = chance['arguments']['command']
        if not _workspace_verification(command, process.get('workspace')):
            return {'abstain': True, 'reason': 'non_workspace_verification'}
        if not edits:
            phase, failures = 'pre_edit', [False]
        elif edits == {'test'}:
            phase, failures = 'tdd_repro', [True]
        else:
            phase, failures = 'post_source_edit', [False]
            if policy_config.get('adaptive_dual_tool_speculation', True):
                failures.append(True)
        proposals = [_verification_proposal(failure, phase, policy_config) for failure in failures]
        result = {'generation': 'batch', 'proposals': proposals}
        return _with_baseline(result, command, process)

    if chance.get('kind') not in ('model_inference', 'modelinference'):
        return {'abstain': True, 'reason': 'unrecognized_command'}
    if stage in ('modify_ready', 'modify_early'):
        if (any(map(_verification_entry, process.get('authority_active_tools', [])))
                or any((branch.get('proposal_provenance') or {}).get('kind') == 'active_post_edit_test'
                       for branch in branches)):
            return {'abstain': True, 'reason': 'verification_running'}
        history = data.get('history') or []
        workspace = process.get('workspace')
        test_enabled = policy_config.get('active_post_edit_test', True)
        modify_enabled = policy_config.get('speculate_early_modify', False)
        if test_enabled or modify_enabled:
            command = main_command if use_history and test_enabled and _workspace_verification(main_command, workspace) else None
            simple_remaining = False
            if not use_history or (command is None and modify_enabled):
                predicted_command, simple_remaining = _predict_verification(
                    history, main_command, workspace, capabilities, edit_only=use_history or not test_enabled)
                if not use_history:
                    command = predicted_command
            if test_enabled and command:
                result = {'generation': 'batch', 'proposals': [{
                    'payload': {'kind': 'predicted_tool_calls', 'active_post_edit_test': True,
                                'tool_calls': [{'name': 'bash', 'arguments': {'command': command}}]},
                    'provenance': {'kind': 'active_post_edit_test', 'code_modified_by_fast_model': False},
                }]}
                return _with_baseline(result, command, process)
            if (simple_remaining and modify_enabled
                    and not any(not branch.get('yield_only') and branch.get('speculation_kind') == 'model_inference'
                                for branch in branches)):
                settings = _candidate_settings(policy_config, 'early_modify_')
                if settings:
                    return {'predict': 'branch_model', **settings}
            return {'abstain': True, 'reason': stage if stage == 'modify_early' and not modify_enabled else 'verification_not_ready'}
        return {'abstain': True, 'reason': 'verification_disabled'}
    if stage == 'explore' and any(
            not branch.get('yield_only') and branch.get('speculation_kind') == 'model_inference'
            and (branch.get('proposal_provenance') or {}).get('kind') != 'active_post_edit_test'
            for branch in branches):
        return {'abstain': True, 'reason': 'active_explore_branch'}
    settings = _candidate_settings(policy_config, '')
    if not settings:
        return {'abstain': True, 'reason': 'candidate_model_disabled'}
    result = {'predict': 'branch_model', **settings}
    if policy_config.get('candidate_count', 1) > 1:
        result['candidates'] = policy_config['candidate_count']
    return result


def _verification_proposal(failure, phase, config):
    if failure:
        kind = 'expected_test_failure'
        message = ('The command failed. Do not rerun it. '
                   'Inspect the source code you think may have caused the test failure.')
    else:
        kind, message = 'verification_pass', 'All tests passed.'
    settings = _candidate_settings(config, 'fail_') if failure else {}
    if failure and settings and (guidance := config.get('fail_candidate_guidance')):
        settings['candidate_guidance'] = guidance
    return {
        'payload': {'content': [{'type': 'text', 'text': message}], 'isError': failure},
        'provenance': {'kind': kind, 'phase': phase, 'uses_candidate_model': bool(settings)},
        **settings,
    }


def extent(data, *, policy_config, capabilities):
    from ascout_policy.degradation import should_stop_degraded

    state = data['process_state']
    facts = state.get('semantic_facts', {})
    next_action = facts.get('next_action') or {}
    kind = next_action.get('kind') or state.get('phase')
    model_boundary = state.get('phase') == 'model_inference' or kind == 'model_inference'
    if facts.get('yield_only') is True:
        return 'stop' if model_boundary else 'continue'
    if state['steps_completed'] >= policy_config.get('max_steps', 12):
        return 'stop'
    completed = state.get('result_facts', {}).get('completed_tools', [])
    if facts.get('prediction_kind') == 'predicted_tool_calls' and model_boundary:
        return 'stop'
    if (facts.get('speculation_kind') == 'model_inference' and model_boundary
            and len(completed) == 1 and _verification_entry(completed[0])):
        return 'stop'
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
    from ascout_policy.info_match import _shell_tokens

    if not isinstance(command, str):
        return
    start = 0
    for match in _shell_tokens(command):
        if match['operator'] in (';', '&', '|', '(', ')', '\n', '`'):
            yield _words(command[start:match.start()])
            start = match.end()
    yield _words(command[start:])


def effect(data, *, policy_config, capabilities):
    action = data['effect_descriptor']
    tool, args = action.get('tool'), action.get('arguments') or {}
    path = args.get('path')
    if tool in ('read', 'edit', 'write') and isinstance(path, str) and '..' in path.split('/'):
        return {'mode': 'deny', 'reason': 'outside_workspace_boundary'}
    if tool == 'bash':
        for words in _bash_commands(args.get('command')):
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
            if (name == 'find' and '/' in operands) or '..' in '/'.join(operands).split('/'):
                return {'mode': 'deny', 'reason': 'outside_workspace_boundary'}
    return {'mode': 'allow'}


def rebalance(data, *, policy_config, capabilities):
    active, paused = data['active_view'], data['paused_view']
    context = data['scheduling_context']
    last_edit = max((entry['timestamp_ms'] for entry in context.get('authority_recent_actions', [])
                     if _mutation(entry, None)), default=0)
    failed_limit = policy_config.get('preempt_failed_tools', 2)
    preempt = [branch for branch in active + paused if branch['tool_counts']['failed'] >= failed_limit
               or (branch.get('yield_only') and branch.get('speculation_kind') == 'model_inference'
                   and last_edit > branch['started_at_ms'])]
    removed = {branch['branch_id'] for branch in preempt}
    waiting = context.get('waiting_chance')
    limit = policy_config['max_active_candidates']
    running = [branch for branch in active if branch['branch_id'] not in removed]
    excess = max(0, len(running) - limit + int(bool(waiting and limit > 0)))
    yielding = sorted((branch for branch in running if branch.get('yield_only')),
                      key=lambda branch: (branch['started_at_ms'], branch['branch_id']))
    evicted = yielding[:excess]
    available = max(0, limit - len(running) + len(evicted) - int(bool(waiting)))
    resumable = sorted((branch for branch in paused if branch['branch_id'] not in removed),
                      key=lambda branch: (branch['started_at_ms'], branch['branch_id']))
    return ([{'branch_id': branch['branch_id'], 'action': 'preempt'} for branch in preempt + evicted]
            + [{'branch_id': branch['branch_id'], 'action': 'resume'} for branch in resumable[:available]])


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
    from ascout_policy.info_match import _entry_output

    latest, seen = {}, set()
    for entry in entries:
        key = _result_key(entry)
        if entry['action_id'] in yielded:
            seen.add(key)
        latest.pop(key, None)
        latest[key] = entry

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
        results.append({'id': entry['action_id'], 'files': [], 'notification': notification})
    return results


def _contains_verification(source):
    from ascout_policy.info_match import _shell_tokens
    from ascout_policy.shell_observations import _commands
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
    from ascout_policy.info_match import _shell_tokens, filter_novel_readonly
    from ascout_policy.shell_observations import _commands
    from ascout_policy.verification import normalize_verification_command

    def edited_workspace(entry):
        if not _mutation(entry, workspace):
            return False
        if entry['tool_name'] != 'bash':
            return True
        return any(not _contains_verification(stage.source) and _shell_writes(stage.source, workspace)
                   for stage in _commands(entry['arguments']['command']) or ())

    edits = [entry['timestamp_ms'] for entry in actions
             if isinstance(entry.get('timestamp_ms'), int) and edited_workspace(entry)]
    compound_edits = set()
    test_logs = set()

    def exclude(index, part, split):
        if part.get('tool_name') != 'bash':
            return False
        entry = actions[index]
        started = entry.get('started_at_ms')
        modified = index in compound_edits or isinstance(started, int) and any(edited <= started for edited in edits)
        command = part['arguments']['command']
        source = part.get('_shell_command', command)
        cwd = part.get('_cwd', '.')
        check = _contains_verification(command)
        if split and not check and _mutation(part, workspace):
            compound_edits.add(index)
        if check and not modified:
            for token in _shell_tokens(source):
                if token['operator'] in ('>', '>>', '&>', '&>>'):
                    words = _words(source[token.end():])
                    if words:
                        test_logs.add(normpath(join(cwd, words[0])))
        original = (entry.get('arguments') or {}).get('command')
        if _verification_entry(entry) and (not split or normalize_verification_command(original)):
            return True
        if any(normpath(join(cwd, word)) in test_logs for word in _words(source)):
            return True
        return check and not modified

    return filter_novel_readonly(actions, authority_entries, workspace=workspace,
                                 authority_after=authority_after, authority_summaries=authority_summaries,
                                 include_shell_references=True, mutation=lambda entry: _mutation(entry, workspace),
                                 exclude_candidate_part=exclude)


def _verification_exit_code(result):
    import re

    code = result.get('exit_code')
    if type(code) is not int and isinstance(result.get('details'), dict):
        code = result['details'].get('exitCode')
    if type(code) is int:
        return code
    match = re.search(r'(?m)^Command exited with code (-?\d+)\s*$', _output(result))
    return int(match[1]) if match else None


def _failed_verification(entry):
    import re
    from ascout_policy.verification import normalize_verification_command

    result = entry.get('result') or entry
    output = _output(result)
    if _invocation_error(result):
        return False
    code = _verification_exit_code(result)
    signature = normalize_verification_command(entry['arguments']['command'])
    if code is not None and (code < 0 or code >= 124 or signature and signature[0] == 'pytest' and code not in (0, 1)):
        return False
    return (_reported_test_failure(output) or code not in (None, 0)
            or bool(re.search(r'(?im)^(?:error(?:\[[^]]+\])?:|[^\n]+:\s*error:|AssertionError)', output)))


def _fixture_experiment(actions, candidate, observations, workspace):
    import json
    import re
    from ascout_policy.shell_observations import _commands, executed_commands, may_expose_environment
    from ascout_policy.verification import normalize_verification_command

    def pytest(source):
        # Only classify the first pipeline stage. The notification retains the complete pipeline.
        check = source.split('|', 1)[0].strip().removesuffix('2>&1').rstrip()
        signature = normalize_verification_command(check)
        return signature and signature[0] == 'pytest'

    source = (candidate.get('pairing') or {}).get('branch_id')
    delivered = [entry for entry in observations if entry.get('source_branch_id')
                 and (entry.get('notification') or '').startswith('Reference\n')]
    known = {entry['notification'] for entry in delivered}
    anchors = {entry.get('action_id') for entry in delivered if entry['source_branch_id'] == source}
    yielded = set(candidate.get('yielded_action_ids') or [])
    material, covered, changed, latest = [], set(), False, None
    for entry in sorted(actions, key=lambda entry: entry.get('started_at_ms') or entry.get('timestamp_ms') or 0):
        tool, args, action_id = entry['tool_name'], entry['arguments'], entry['action_id']
        result = entry.get('result') or entry
        output = _output(result)
        mutation = bool(_mutation(entry, workspace))
        edit_attempt = (tool in ('edit', 'write') and isinstance(args.get('path'), str)
                        and not _scratch_path(args['path'], workspace, False))
        check = False
        if tool == 'bash':
            command = args.get('command') or ''
            if may_expose_environment(command):
                continue
            details = result.get('details')
            traced = executed_commands(command, details, output) if isinstance(details, dict) else None
            stages = traced if traced is not None else _commands(command)
            if traced is not None:
                mutation = any(_shell_writes(stage.source, workspace) for stage in traced)
            checks = [index for index, stage in enumerate(stages or ()) if pytest(stage.source)]
            check = bool(checks) if stages is not None else pytest(command)
            if check and not changed and mutation and not any(
                    _shell_writes(stage.source, workspace) for stage in (stages or ())[:checks[0] if checks else 0]):
                changed = True
                continue
        elif edit_attempt:
            command = f'{tool}\n' + json.dumps(args, ensure_ascii=False, indent=2)
        else:
            continue
        changed |= mutation
        if not (mutation or edit_attempt or changed and check):
            continue
        material.append((action_id, f'Command:\n{command}\nOutput:\n{output}'))
        if action_id in anchors:
            covered.update(item for item, _ in material)
            material.clear()
            latest = None
        elif action_id not in yielded and check and re.search(r'(?m)^\s*(?:E\s+.*AssertionError|FAILED\s+.*)', output):
            latest = action_id, len(material)

    if latest is None:
        return None, covered
    action_id, count = latest
    notification = 'Reference\n' + '\n\n'.join(block for _, block in material[:count])
    covered.update(item for item, _ in material[:count])
    result = {'id': action_id, 'files': [], 'notification': notification}
    return (None if notification in known else result), covered


def _match_model(proposal, outcome, context, config):
    from ascout_policy.verification import verification_masks_exit, verification_ran_all_commands

    candidate = context.get('candidate') or {}
    calls = outcome.get('tool_calls') if isinstance(outcome, dict) else None
    actions = [entry for entry in context.get('candidate_results', []) if entry.get('tool_name')]
    payload = proposal.get('payload') or {}
    predicted = payload.get('tool_calls') or []
    proactive = (proposal.get('provenance') or {}).get('kind') == 'active_post_edit_test'
    workspace = context.get('workspace')
    reuse = candidate.get('reusable_tool_result') or {}
    if reuse.get('source_action_id'):
        return {'verdict': 'compatible', 'score': 1.0, 'details': {'reuse_tool_result': True}}
    if reuse.get('running'):
        return {'verdict': 'indeterminate', 'details': {'wait_for_tool': True,
                'audit': 'waiting for matching candidate tool result'}}
    # A model branch can use full acceptance when its only continuation is the
    # same tool request, without speculative assistant text or other actions.
    sole_check = (len(predicted) == 1 and predicted[0].get('name') == 'bash'
                  and _workspace_verification((predicted[0].get('arguments') or {}).get('command'), workspace)
                  and payload.get('content') == predicted)
    if proactive or sole_check:
        if outcome is None:
            return {'verdict': 'indeterminate'}
        # Full acceptance carries the entire candidate result and its workspace
        # changes. Require an exact batch match, including the shell timeout.
        def matches(request):
            return (len(calls or []) == 1 and calls[0].get('name') == request.get('name', request.get('tool_name'))
                    and calls[0].get('arguments') == request.get('arguments'))

        if candidate.get('full_acceptance_eligible') is True and len(predicted) == 1 and matches(predicted[0]):
            if len(actions) == 1 and matches(actions[0]) and _completed_verification(actions[0], workspace):
                entry = actions[0]
                command = entry['arguments']['command']
                result = entry.get('result') or entry
                if (verification_ran_all_commands(command, _succeeded(entry))
                        and (not verification_masks_exit(command)
                             or _verification_pass_reported(command, _output(result))
                             or _reported_test_failure(_output(result)))):
                    return {'verdict': 'compatible', 'score': 1.0, 'details': {'matched_tool_calls': True}}
            if not actions and any(matches(request) for request in candidate.get('active_tools') or []):
                return {'verdict': 'indeterminate', 'details': {
                    'wait_for_verification': True, 'audit': 'waiting for matching candidate verification'}}
        if proactive:
            return {'verdict': 'incompatible'}

    last_edit = next((entry.get('timestamp_ms') for entry in reversed(context.get('authority_history') or [])
                      if _mutation(entry, workspace)), None)
    if not candidate.get('yield_only') and calls:
        return {'verdict': 'indeterminate', 'details': {'defer_references': True}}
    observations = context.get('authority_observations')
    experiment, experiment_ids = _fixture_experiment(actions, candidate, observations or [], workspace)
    safe = _safe_results([entry for entry in _readonly_results(
        actions, workspace, observations if observations is not None else context.get('authority_history') or [],
        authority_after=last_edit, authority_summaries=observations is None)
        if entry['action_id'] not in experiment_ids], config, set(candidate.get('yielded_action_ids') or []))
    if experiment:
        safe.append(experiment)
    verdict = 'incompatible' if isinstance(outcome, dict) and calls == [] else 'indeterminate'
    return {'verdict': verdict, 'score': 0.0, 'details': {'safe_results': safe}}


def match_proposal(data, *, policy_config, capabilities):
    outcome = (data.get('evidence') or {}).get('outcome', data.get('outcome'))
    proposal = data['proposal']
    context = data.get('match_context') or {}
    if context.get('candidate', {}).get('speculation_kind') == 'model_inference':
        return _match_model(proposal, outcome, context, policy_config)
    if outcome is None:
        return {'verdict': 'indeterminate'}
    if isinstance(outcome, dict):
        kind = (proposal.get('provenance') or {}).get('kind')
        status = outcome.get('status') or context.get('authority', {}).get('status')
        if kind in ('verification_pass', 'expected_test_failure'):
            if _invocation_error(outcome):
                return {'verdict': 'incompatible', 'score': 0.0}
            output = _output(outcome)
            if kind == 'verification_pass' and status == 'succeeded' and outcome.get('is_error') is False:
                command = ((context.get('authority') or {}).get('arguments') or {}).get('command')
                if _verification_pass_reported(command, output):
                    return {'verdict': 'compatible', 'score': 1.0}
            if kind == 'expected_test_failure' and (outcome.get('is_error') is True
                    or status == 'succeeded' and _reported_test_failure(output)):
                return {'verdict': 'compatible', 'score': 0.9}
    return {'verdict': 'incompatible', 'score': 0.0}


def _invocation_error(result):
    return any(marker in _output(result).lower() for marker in (
        "can't open file", 'no such file or directory', 'command not found', 'permission denied',
        'error collecting', 'unrecognized arguments', 'no module named', 'syntaxerror',
        'importerror', 'usage:',
    ))


def _reported_test_failure(output):
    import re

    output = re.sub(r'\x1b\[[0-9;]*m', '', output)
    return bool(re.search(
        r'^\s*=+\s+(?:FAILURES|ERRORS)\s+=+\s*$|^FAILED(?:\s|\s*\()|'
        r'\b[1-9]\d* (?:failed|errors?)\b|^Traceback \(most recent call last\):|'
        r'\bCommand exited with code [1-9]\d*\b', output, re.MULTILINE))


def _pytest_success_summary(output):
    import re

    lines = re.sub(r'\x1b\[[0-9;]*m', '', output).strip().splitlines()
    return bool(lines and re.fullmatch(
        r'=*\s*(?:[1-9]\d* passed(?:, \d+ [a-z ]+)*(?: in [\d.]+s)?)\s*=*', lines[-1])
        and not _reported_test_failure(output))


def _empty_verification(output):
    import re

    return bool(re.search(r'(?im)\bno tests ran\b|\bcollected 0 items\b', output))


def _verification_pass_reported(command, output):
    import re
    from ascout_policy.info_match import verification_masks_exit

    if _reported_test_failure(output) or _empty_verification(output):
        return False
    if not verification_masks_exit(command):
        return True
    # A display can omit the runner's diagnostics. Require its final success summary.
    lines = re.sub(r'\x1b\[[0-9;]*m', '', output).strip().splitlines()
    return bool(lines and re.fullmatch(
        r'=*\s*(?:[1-9]\d* passed(?:, \d+ [a-z ]+)*(?: in [\d.]+s)?|OK(?: \(skipped=\d+\))?)\s*=*',
        lines[-1]))


def _passed_verification(entry, workspace=None):
    result = entry.get('result') or entry
    return (_completed_verification(entry, workspace) and _succeeded(entry)
            and _verification_exit_code(result) in (None, 0) and not _failed_verification(entry)
            and _verification_pass_reported(entry['arguments']['command'], _output(result)))


def _passing_verification(entry, mutation, workspace=None):
    return _started_after(entry, mutation.get('timestamp_ms')) and _passed_verification(entry, workspace)


def dispose(data, *, policy_config, capabilities):
    resolution, context = data['resolution'], data['context']
    outcome = context.get('authority_outcome')
    candidate = context.get('candidate') or {}
    proposal = context.get('candidate_proposal') or {}
    provenance = proposal.get('provenance') or {}
    details = (context.get('match') or {}).get('details') or {}
    discard = {'intent': 'Discard'}
    model = (proposal.get('model_options') or {}).get('model') or (proposal.get('payload') or {}).get('model') or proposal.get('model')
    authority_model = (outcome or {}).get('model') if isinstance(outcome, dict) else None
    fast = model != authority_model if model else bool(provenance.get('uses_candidate_model'))
    accepted = resolution == 'accepted'
    if accepted and details.get('reuse_tool_result'):
        reuse = candidate['reusable_tool_result']
        return {'actions': [{'intent': 'Salvage', 'results': [
            {'id': reuse['source_action_id'], 'notification': 'Matching tool result transferred.'}]}]}
    if accepted and (not fast or details.get('matched_tool_calls')):
        return {'actions': [{'intent': 'Promote'}]}
    if details.get('wait_for_verification') or details.get('wait_for_tool'):
        return {'actions': []}

    if resolution in ('extent_reached', 'indeterminate') and outcome is None and not candidate.get('yield_only'):
        return {'actions': []}

    if provenance.get('kind') == 'active_post_edit_test':
        return {'actions': [discard]}
    if outcome is None:
        outcome = {} if resolution in ('preempted', 'extent_reached', 'rejected') else None
    if details.get('defer_references'):
        return {'actions': [{'intent': 'Yield', 'results': []}]}
    safe = details.get('safe_results')
    if safe is None:
        safe = _match_model(proposal, outcome, context, policy_config).get('details', {}).get('safe_results', [])
    branch = candidate.get('branch') or {}
    stopped = (resolution in ('preempted', 'extent_reached')
               or branch.get('status') == {'blocked': 'extent_reached'}
               or (branch.get('execution_state') or {}).get('turn_active') is False)
    if not accepted and candidate.get('speculation_kind') == 'model_inference' and (
            not stopped or candidate.get('round_boundary')):
        return {'actions': [{'intent': 'Yield', 'results': safe}]}
    if not safe:
        return {'actions': [discard]}
    return {'actions': [{'intent': 'Salvage', 'results': safe}] + ([] if accepted else [discard])}
