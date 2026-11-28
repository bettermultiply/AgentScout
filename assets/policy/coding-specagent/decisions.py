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
    state = data['state']
    if state.get('is_candidate') or state.get('steps_completed') != 0:
        return False
    counts = state.get('tool_counts') or {}
    if any(sum(counts.get(tool, {}).values()) for tool in ('edit', 'write')):
        return False
    bash = [entry for entry in state.get('recent_actions', []) if entry.get('tool_name') == 'bash']
    return (sum(counts.get('bash', {}).values()) <= len(bash)
            and all(_readonly_action('bash', entry.get('arguments') or {}) for entry in bash))


def readonly_effect(data, *, policy_config, capabilities):
    action = data['effect_descriptor']
    if _readonly_action(action.get('tool'), action.get('arguments') or {}):
        return {'mode': 'allow'}
    return {'mode': 'block', 'reason': 'readonly_handoff'}


def match_readonly_handoff(data, *, policy_config, capabilities):
    from ascout_policy.info_match import is_readonly_action

    context = data['match_context']
    status = context['candidate']['branch']['status']
    results = context['candidate_results']
    stopped = status in ('finished', {'blocked': 'extent_reached'}, {'blocked': 'effect_gate'})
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
    resolution = data['resolution']
    if resolution == 'extent_reached':
        return {'actions': []}
    if resolution == 'accepted':
        return {'actions': [{
            'intent': 'Promote',
            'notification': (
                'The preceding read-only exploration steps were executed by a fast scout model and may be incomplete. '
                'Independently verify all affected source files, domains, and tests before deciding on edits or finishing.'
            ),
        }]}
    return {'actions': [{'intent': 'Discard'}]}


_REFERENCE_HEADER = 'Additional message for reference:'
_INHERIT_CANDIDATE_OPTIONS = {'model': None, 'thinking': None, 'candidate_guidance': None}


# Verification decisions from the coding policy, scoped to bash verification.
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
    if entry.get("delivered_verification"):
        return None
    import re
    from ascout_policy.info_match import is_readonly_action

    tool, args = entry.get('tool_name'), entry.get('arguments') or {}
    if tool == 'bash' and entry.get('status') in ('succeeded', 'failed'):
        if not is_readonly_action(tool, args) and not _verification_entry(entry):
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
                 for entry in (data.get('policy_state') or {}).get('delivered_results', [])
                 if entry.get('started_at_ms') is not None
                 for check in _history_verifications(entry, (data.get('process_context') or data).get('workspace'))]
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
        if mutation := _mutation(entry, workspace):
            if latest is None or not _started_after(latest, entry.get('timestamp_ms')):
                yield entry, mutation
        if latest is None and checks:
            latest = checks[-1]


def _authority_has_unverified_edits(history, workspace):
    verifications = [list(_history_verifications(entry, workspace)) for entry in history]
    commands = [check['arguments']['command'] for group in reversed(verifications) for check in group]
    main_command = next((command for command in commands if not _narrow_verification(command)),
                        next(iter(commands), None))
    last_edit = next((entry for entry in reversed(history) if _mutation(entry, workspace)), None)
    if last_edit is None:
        return False
    edited = last_edit.get('timestamp_ms')
    return not any(_started_after(check, edited)
                   and (not main_command or _covers_verification(check, main_command, workspace))
                   for group in verifications for check in group)


def _unverified_edit_verifications(actions, history, workspace, outcome=None):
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
        if not (_completed_verification(entry, workspace) and _started_after(entry, edited)):
            continue
        command = entry['arguments']['command']
        if any(_covers_verification(check, command, workspace) for check in covered):
            continue
        preserved.append(entry)
    return preserved


def verify_command(data, *, policy_config, capabilities):
    from ascout_policy.verification import is_verification_command

    return is_verification_command(data['op'].get('arguments', {}).get('command'))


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
    chance = data['chance_context']
    process = data.get('process_context') or {}
    workspace = process.get('workspace')
    if not _workspace_verification(chance['arguments']['command'], workspace):
        return {'abstain': True, 'reason': 'non_workspace_verification'}
    history = _with_delivered_results(data.get('history') or [], data)
    checks = [list(_history_verifications(entry, workspace)) for entry in history]
    edits = {mutation for _, mutation in _unverified_mutations(history, checks, workspace)}
    if not edits:
        phase, failures = 'pre_edit', [False]
    elif edits == {'test'}:
        phase, failures = 'tdd_repro', [True]
    else:
        phase, failures = 'post_source_edit', [False]
        if policy_config.get('adaptive_dual_tool_speculation', True):
            failures.append(True)
    proposals = [_verification_proposal(failure, phase, policy_config) for failure in failures]
    return _with_baseline({'generation': 'batch', 'proposals': proposals}, process,
                          policy_config, data.get('policy_state'))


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

    state = data['process_state']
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
    from ascout_policy.info_match import _shell_tokens

    if not isinstance(command, str):
        return
    start = 0
    for match in _shell_tokens(command):
        if match['operator'] in (';', '&', '|', '(', ')', '\n', '`'):
            yield _words(command[start:match.start()])
            start = match.end()
    yield _words(command[start:])


def _workspace_shell_path(path, directories):
    """Resolve a shell path against the tracked workspace directory stack.

    Returns (True, directory stack) after the path, with a None stack for an
    absolute target that stays inside the workspace but cannot be related to its
    root from here. Returns (False, None) when the path may leave the workspace.
    Once the stack is unknown, only paths without '..' resolve.
    """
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
    from ascout_policy.info_match import _shell_tokens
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
    action = data['effect_descriptor']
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
    from ascout_policy.info_match import _entry_output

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
    code = result.get('exit_code')
    if type(code) is not int and isinstance(result.get('details'), dict):
        code = result['details'].get('exitCode')
    return code if type(code) is int else None


def _verification_outcome(command, entry):
    """Return the actual test exit code, not a shell or tool status proxy."""
    from ascout_policy.verification import verification_masks_exit

    if verification_masks_exit(command):
        return None
    code = _verification_exit_code(entry.get('result') or entry)
    return code if code in (0, 1) else None


def _fixture_experiment(actions, candidate, observations, workspace):
    import json
    import re
    from ascout_policy.shell_observations import _commands, may_expose_environment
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
            stages = _commands(command)
            checks = [index for index, stage in enumerate(stages or ()) if pytest(stage.source)]
            check = bool(checks) if stages is not None else pytest(command)
            if check and not changed and mutation:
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


def _authority_run_history(history, observations):
    # Prefer full observations over older clients' summaries of the same action.
    own = [entry for entry in observations or [] if 'source_branch_id' not in entry]
    observed_ids = {entry['action_id'] for entry in own if entry.get('action_id') is not None}
    return sorted([*(entry for entry in history if entry.get('action_id') not in observed_ids),
                   *own], key=lambda entry: entry.get('timestamp_ms') or 0)


def _deliverable_results(context, candidate, config, *, outcome=None):
    """Results a Yield or Salvage can hand to Authority, extracted only then.

    Deduplication parses the run history and the candidate's outputs, so only a
    decision that delivers them pays for it. Reference results are the ones a
    read-only comparison adds; a post-edit test candidate delivers only its own
    unverified verifications, which the reference path already keeps.
    """
    actions = [entry for entry in context.get('candidate_results', []) if entry.get('tool_name')]
    if not actions:
        return []
    workspace = context.get('workspace')
    observations = context.get('authority_observations')
    history = _with_delivered_results(
        _authority_run_history(context.get('authority_history') or [], observations), context)
    preserved = _unverified_edit_verifications(actions, history, workspace, outcome=outcome)
    yielded = set(candidate.get('yielded_action_ids') or [])
    experiment, experiment_ids = _fixture_experiment(actions, candidate, observations or [], workspace)
    last_edit = next((entry.get('timestamp_ms') for entry in reversed(history)
                      if _mutation(entry, workspace)), None)
    safe = _safe_results([entry for entry in _readonly_results(
        actions, workspace, observations if observations is not None else history,
        authority_after=last_edit, authority_summaries=observations is None)
        if entry['action_id'] not in experiment_ids] + preserved, config, yielded)
    if experiment:
        safe.append(experiment)
    return safe


def match_proposal(data, *, policy_config, capabilities):
    outcome = (data.get('evidence') or {}).get('outcome', data.get('outcome'))
    proposal = data['proposal']
    context = data.get('match_context') or {}
    if outcome is None:
        return {'verdict': 'indeterminate'}
    if isinstance(outcome, dict):
        kind = (proposal.get('provenance') or {}).get('label')
        if kind in ('verification_pass', 'expected_test_failure'):
            authority = context.get('authority') or {}
            command = (authority.get('arguments') or {}).get('command')
            code = _verification_outcome(command, outcome)
            if kind == 'verification_pass' and code == 0:
                return {'verdict': 'compatible', 'score': 1.0}
            if kind == 'expected_test_failure' and code == 1:
                return {'verdict': 'compatible', 'score': 0.9}
    return {'verdict': 'incompatible', 'score': 0.0}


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


def dispose(data, *, policy_config, capabilities):
    resolution = data['resolution']
    context = {**data['context'], 'policy_state': data.get('policy_state')}
    outcome = context.get('authority_outcome')
    candidate = context.get('candidate') or {}
    proposal = context.get('candidate_proposal') or {}
    provenance = proposal.get('provenance') or {}
    discard = {'intent': 'Discard'}
    if provenance.get('label') == 'baseline_verification':
        branch = candidate.get('branch') or {}
        if (resolution not in ('preempted', 'extent_reached', 'task_finished')
                and branch.get('status') not in ({'blocked': 'extent_reached'}, {'blocked': 'effect_gate'}, 'finished')
                and (branch.get('execution_state') or {}).get('turn_active') is not False):
            return {'actions': [{'intent': 'Yield', 'results': []}]}
        outputs = []
        for entry in context.get('candidate_results', []):
            if entry.get('tool_name') != 'bash' or entry.get('status') not in ('failed', 'succeeded'):
                continue
            output = entry.get('result') or {}
            code = output.get('exit_code', (output.get('details') or {}).get('exitCode'))
            text = _render_baseline_output(output.get('content'))
            if text or code is not None:
                outputs.append((entry, code, text))
        outputs = [item for item in outputs if item[1] in (0, 1)] or outputs
        if not outputs:
            return {'actions': [discard]}
        notice = ('Initial baseline verification:\nRan in an isolated unmodified initial-repository snapshot, '
                  'so it does not reflect your edits and does not touch your workspace.\n')
        for entry, code, text in outputs:
            notice += f"\nCommand: {(entry.get('arguments') or {}).get('command', '')}\nExit code: {code if code is not None else 'unavailable'}\nOutput:\n{text}\n"
        return {'actions': [{'intent': 'Salvage', 'results': [{'id': outputs[0][0]['action_id'],
                    'notification': _truncate_baseline_notification(notice), 'files': []}]}, discard]}
    model = (proposal.get('model_options') or {}).get('model') or (proposal.get('payload') or {}).get('model') or proposal.get('model')
    authority_model = (outcome or {}).get('model') if isinstance(outcome, dict) else None
    fast = model != authority_model if model else bool(provenance.get('extra', {}).get('uses_candidate_model'))
    accepted = resolution == 'accepted'
    if accepted and not fast:
        return {'actions': [{'intent': 'Promote'}]}
    if resolution in ('extent_reached', 'indeterminate') and outcome is None and candidate.get('allow_promote', True):
        return {'actions': []}
    safe = _deliverable_results(context, candidate, policy_config, outcome=outcome)
    if not safe:
        return {'actions': [discard]}
    return {'actions': [{'intent': 'Salvage', 'results': safe}] + ([] if accepted else [discard])}
