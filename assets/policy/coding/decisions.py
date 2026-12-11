"""Standalone coding policy for the explore → modify → verify cycle."""
from __future__ import annotations

import json
import re
import shlex
from collections.abc import Mapping, Sequence
from posixpath import join, normpath, relpath
from typing import Any

import ascout_policy as ap
from ascout_policy.degradation import should_stop_degraded
from ascout_policy.freshness import FRESH, TAINTED, evaluate_freshness
from ascout_policy.guards import bash_commands, check_workspace_effect
from ascout_policy.info_match import (
    filter_novel_readonly,
    is_readonly_action,
    normalize_verification_command,
)
from ascout_policy.post_edit_test import (
    POST_EDIT_TEST,
    detect_stage,
    match_verification,
    predict_verification,
    verification_proposal,
    verification_running,
)
from ascout_policy.shell_observations import is_literal_readonly, split_literal_and
from ascout_policy.shell_parse import entry_output, iter_shell_tokens, may_expose_environment, split_shell_commands
from ascout_policy.shell_split import match_or_split, split_pipeline_stages, top_level_statements
from ascout_policy.verification import (
    _is_verification_runner,
    _unwrap_timeout,
    history_verification_commands,
    is_verification_command,
    match_verification_calls,
    verification_directories,
    verification_exit_code,
    verification_outcome,
    verification_stage_index,
)

_REFERENCE_HEADER = 'Additional message for reference:'
_BASELINE_MAX_CHARS = 12000


def _words(source: str) -> list[str]:
    try:
        words = shlex.split(source, comments=True)
    except ValueError:
        return []
    while words and (re.match(r'^\w+=', words[0]) or words[0] in ('env', 'command', '--')):
        words.pop(0)
    return words


def _succeeded(entry: ap.ToolRecord) -> bool:
    res = entry.result if isinstance(entry.result, Mapping) else {}
    return entry.status is ap.ActionStatus.SUCCEEDED and entry.is_error is not True and res.get('is_error') is not True


def _verification_entry(entry: ap.ToolRecord | Mapping[str, Any]) -> bool:
    tool = entry.tool_name if isinstance(entry, ap.ToolRecord) else entry.get('tool_name')
    args = entry.arguments if isinstance(entry, ap.ToolRecord) else (entry.get('arguments') or {})
    return tool == 'bash' and is_verification_command(args.get('command'))


def _workspace_verification(command: str | None, workspace: str | None = None) -> bool:
    checks = verification_directories(command)
    root = normpath(workspace) if workspace else None
    for directories in checks:
        cwd: list[str] = []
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


def _scratch_path(path: Any, workspace: str, directory: bool) -> bool:
    if not isinstance(path, str) or any(char in path for char in '$`'):
        return False
    path = normpath(path)
    if workspace and path.startswith('/'):
        relative = relpath(path, workspace)
        if relative != '..' and not relative.startswith('../'):
            path = relative
    first, sep, _ = path.partition('/')
    return (
        path == '/tmp'
        or path.startswith('/tmp/')
        or (first.startswith('.') and first not in ('.', '..') and bool(sep or directory))
    )


def _mutation_call(
    tool: str | None,
    args: Mapping[str, Any],
    status: ap.ActionStatus | str | None,
    succeeded: bool,
    workspace: str | None,
) -> bool:
    if tool == 'bash' and status in (ap.ActionStatus.SUCCEEDED, ap.ActionStatus.FAILED, 'succeeded', 'failed'):
        return not is_readonly_action(tool, args) and not is_verification_command(args.get('command'))
    path = args.get('path')
    return (
        tool in ('edit', 'write')
        and succeeded
        and isinstance(path, str)
        and not _scratch_path(path, workspace or '', False)
    )


def _mutation(entry: ap.ToolRecord, workspace: str | None) -> bool:
    if entry.custom_type == 'delivered_verification':
        return False
    return _mutation_call(entry.tool_name, entry.arguments, entry.status, _succeeded(entry), workspace)


def _started_after(started: int | None, edited: int | None) -> bool:
    return started is None or edited is None or started >= edited


def _history_verifications(entry: ap.ToolRecord, workspace: str | None):
    if entry.tool_name == 'bash' and entry.status in (ap.ActionStatus.SUCCEEDED, ap.ActionStatus.FAILED):
        code = entry.exit_code
        if code is None and isinstance(entry.result, Mapping):
            code = verification_exit_code(entry.result)
        if code in (None, 0, 1):
            for command in history_verification_commands(entry.arguments.get('command')):
                if _workspace_verification(command, workspace):
                    yield (entry.started_at_ms, command)


def _covers_verification(previous: str, command: str, workspace: str | None = None) -> bool:
    return previous == command or match_verification_calls(
        [{'name': 'bash', 'arguments': {'command': previous}}],
        [{'name': 'bash', 'arguments': {'command': command}}],
        workspace=workspace,
    )['matched']


def _with_delivered_results(
    history: Sequence[ap.ToolRecord],
    policy_state: ap.PolicyState,
    workspace: str,
) -> list[ap.ToolRecord]:
    delivered: list[ap.ToolRecord] = []
    for raw in (policy_state.get('delivered_results') or ()):
        if not isinstance(raw, Mapping) or raw.get('started_at_ms') is None:
            continue
        rec = ap.ToolRecord._from_raw({**raw, 'custom_type': 'delivered_verification'})
        if any(_history_verifications(rec, workspace)):
            delivered.append(rec)
    if not delivered:
        return list(history)
    return sorted([*history, *delivered], key=lambda entry: entry.timestamp_ms)


def _unverified_mutations(
    history: Sequence[ap.ToolRecord],
    verifications: Sequence[Sequence[tuple[int | None, str]]],
    workspace: str | None,
):
    latest: tuple[int | None, str] | None = None
    for entry, checks in zip(reversed(history), reversed(verifications)):
        if _mutation(entry, workspace) and (latest is None or not _started_after(latest[0], entry.timestamp_ms)):
            yield entry
        if latest is None and checks:
            latest = checks[-1]


def _authority_has_unverified_edits(history: Sequence[ap.ToolRecord], workspace: str | None) -> bool:
    last_edit = next((entry for entry in reversed(history) if _mutation(entry, workspace)), None)
    if last_edit is None:
        return False
    edited = last_edit.timestamp_ms
    checks = [check for entry in history for check in _history_verifications(entry, workspace)]
    previous = next((cmd for started, cmd in reversed(checks) if not _started_after(started, edited)), None)
    return not any(
        _started_after(started, edited) and (previous is None or _covers_verification(cmd, previous, workspace))
        for started, cmd in checks
    )


def _workspace_verification_exit(entry: ap.ToolRecord, workspace: str | None) -> int | None:
    command = entry.arguments.get('command')
    if not (_verification_entry(entry) and _workspace_verification(command, workspace)):
        return None
    if entry.status not in (ap.ActionStatus.SUCCEEDED, ap.ActionStatus.FAILED):
        return None
    res_obj: Mapping[str, Any] = (
        entry.result
        if isinstance(entry.result, Mapping) and entry.result
        else {'exit_code': entry.exit_code, 'content': entry.output_text}
    )
    return verification_outcome(command, res_obj)


def _completed_verification(entry: ap.ToolRecord, workspace: str | None) -> bool:
    return _workspace_verification_exit(entry, workspace) is not None


def _passing_verification(entry: ap.ToolRecord, mutation_entry: ap.ToolRecord, workspace: str | None) -> bool:
    return (
        _started_after(entry.started_at_ms, mutation_entry.timestamp_ms)
        and _workspace_verification_exit(entry, workspace) == 0
    )


def _contains_verification(source: str) -> bool:
    if is_verification_command(source):
        return True
    commands = split_shell_commands(source)
    if commands is None:
        return True
    for command in commands:
        redirect = next(
            (token.start() for token in iter_shell_tokens(command.source) if token['operator'] in ('>', '>>', '2>&1')),
            len(command.source),
        )
        for words in bash_commands(command.source[:redirect]):
            stage = _unwrap_timeout(words)
            if stage and stage[1:3] == ['-B', '-m']:
                stage = [stage[0], *stage[2:]]
            if _is_verification_runner(stage):
                return True
    return False


def _candidate_overrides(config: Mapping[str, Any], prefix: str) -> dict[str, Any] | None:
    fallback = config if prefix in ('early_modify_', 'baseline_') else {}
    model_key = prefix + 'candidate_model'
    if model_key not in config and 'candidate_model' not in fallback:
        return {}
    model = config.get(model_key, fallback.get('candidate_model'))
    if not model:
        return None
    thinking = config.get(prefix + 'candidate_thinking', fallback.get('candidate_thinking', 'off'))
    settings: dict[str, Any] = {
        'model': model,
        'thinking': 'off' if thinking is False else thinking,
    }
    guidance = config.get(prefix + 'candidate_guidance')
    if isinstance(guidance, str) and guidance.strip():
        settings['candidate_guidance'] = guidance
    return settings


def _verification_proposal(failure: bool, phase: str, config: Mapping[str, Any]) -> ap.Proposal:
    if failure:
        kind = 'expected_test_failure'
        message = (
            'The command failed. Do not rerun it. '
            'Inspect the source code you think may have caused the test failure.'
        )
    else:
        kind, message = 'verification_pass', 'All tests passed.'
    settings = _candidate_overrides(config, 'fail_') if failure else None
    if settings is not None and (guidance := config.get('fail_candidate_guidance')):
        settings['candidate_guidance'] = guidance
    return ap.Proposal(
        payload=ap.ToolOutput(text=message, is_error=failure),
        provenance=ap.Provenance(
            source='fast_model' if settings is not None else 'rule',
            label=kind,
            extra={'phase': phase, 'uses_candidate_model': settings is not None},
        ),
        model=settings.get('model') if settings is not None else None,
        thinking=settings.get('thinking') if settings is not None else None,
        candidate_guidance=settings.get('candidate_guidance') if settings is not None else None,
    )


def _detect_stage(
    history: Sequence[ap.ToolRecord],
    current_op: ap.ChanceInfo,
    readonly_reset_steps: int,
    workspace: str,
    *,
    mutations: list[ap.ToolRecord] | None = None,
) -> tuple[str, str | None, bool]:
    stage, main_command, unverified = detect_stage(
        history,
        current_op,
        readonly_reset_steps,
        workspace,
        history_verifications=_history_verifications,
        unverified_mutations=_unverified_mutations,
        succeeded=_succeeded,
        words=_words,
    )
    if mutations is not None:
        mutations.extend(unverified)
    return stage, main_command, bool(unverified)


def _fast_model_text(capabilities: ap.Capabilities | None, prompt: str, max_tokens: int) -> str | None:
    if capabilities is None:
        return None
    try:
        return capabilities.model_complete({
            'provider': 'deepseek',
            'model': 'deepseek-flash',
            'prompt': prompt,
            'max_tokens': max_tokens,
        })['text']
    except (AttributeError, KeyError, OSError, RuntimeError, ValueError):
        return None


def _predict_verification(
    history: Sequence[ap.ToolRecord],
    mutations: Sequence[ap.ToolRecord],
    main_command: str | None,
    workspace: str,
    capabilities: ap.Capabilities | None,
    *,
    allow_simple_remaining: bool = False,
    edit_only: bool = False,
) -> tuple[str | None, bool]:
    return predict_verification(
        history,
        mutations,
        main_command,
        workspace,
        capabilities,
        complete=_fast_model_text,
        output=entry_output,
        workspace_verification=_workspace_verification,
        allow_simple_remaining=allow_simple_remaining,
        edit_only=edit_only,
    )


def predict(
    chance: ap.ChanceInfo,
    history: ap.History,
    workspace: str,
    active_branches: Sequence[ap.CandidateSummary],
    authority_active_tools: Sequence[ap.ToolRecord],
    policy_state: ap.PolicyState,
    policy_config: Mapping[str, Any],
    capabilities: ap.Capabilities | None,
) -> ap.PredictBatch | ap.Abstain:
    return _predict(
        chance, history, workspace, active_branches, authority_active_tools,
        policy_state, policy_config, capabilities, use_history=False,
    )


def predict_from_history(
    chance: ap.ChanceInfo,
    history: ap.History,
    workspace: str,
    active_branches: Sequence[ap.CandidateSummary],
    authority_active_tools: Sequence[ap.ToolRecord],
    policy_state: ap.PolicyState,
    policy_config: Mapping[str, Any],
    capabilities: ap.Capabilities | None,
) -> ap.PredictBatch | ap.Abstain:
    return _predict(
        chance, history, workspace, active_branches, authority_active_tools,
        policy_state, policy_config, capabilities, use_history=True,
    )


def _predict(
    chance: ap.ChanceInfo,
    history: ap.History,
    workspace: str,
    active_branches: Sequence[ap.CandidateSummary],
    authority_active_tools: Sequence[ap.ToolRecord],
    policy_state: ap.PolicyState,
    policy_config: Mapping[str, Any],
    capabilities: ap.Capabilities | None,
    *,
    use_history: bool,
) -> ap.PredictBatch | ap.Abstain:
    hist = _with_delivered_results(history, policy_state, workspace)
    mutations: list[ap.ToolRecord] = []
    stage, main_command, edits = _detect_stage(
        hist, chance, policy_config.get('readonly_reset_steps', 2), workspace, mutations=mutations,
    )
    if stage == 'verify':
        command = chance.arguments.get('command')
        if not _workspace_verification(command, workspace):
            return ap.Abstain('non_workspace_verification')
        phase, failures = ('post_edit' if edits else 'pre_edit'), [False]
        if edits and policy_config.get('adaptive_dual_tool_speculation', True):
            failures.append(True)
        return ap.PredictBatch([_verification_proposal(failure, phase, policy_config) for failure in failures])

    if chance.kind not in ('model_inference', 'modelinference'):
        return ap.Abstain('unrecognized_command')
    if stage in ('modify_ready', 'modify_early'):
        if verification_running(authority_active_tools, active_branches):
            return ap.Abstain('verification_running')
        test_enabled = policy_config.get('active_post_edit_test', True)
        modify_enabled = policy_config.get('speculate_early_modify', False)
        if test_enabled or modify_enabled:
            command = main_command if use_history and test_enabled and _workspace_verification(main_command, workspace) else None
            simple_remaining = False
            if not use_history or (command is None and modify_enabled):
                predicted_command, simple_remaining = _predict_verification(
                    hist, mutations, main_command, workspace, capabilities,
                    allow_simple_remaining=modify_enabled, edit_only=use_history or not test_enabled,
                )
                if not use_history:
                    command = predicted_command
            if test_enabled and command:
                return ap.PredictBatch([verification_proposal(command)])
            if (
                simple_remaining
                and modify_enabled
                and not any(not b.yielded and b.speculation_kind == 'model_inference' for b in active_branches)
            ):
                settings = _candidate_overrides(policy_config, 'early_modify_')
                if settings is not None:
                    return ap.PredictBatch([ap.Proposal(
                        model=settings.get('model'),
                        thinking=settings.get('thinking'),
                        candidate_guidance=settings.get('candidate_guidance'),
                    )])
            return ap.Abstain(stage if stage == 'modify_early' and not modify_enabled else 'verification_not_ready')
        return ap.Abstain('verification_disabled')

    if stage == 'explore' and any(
        not b.yielded
        and b.speculation_kind == 'model_inference'
        and (b.proposal_provenance or {}).get('label') != POST_EDIT_TEST
        for b in active_branches
    ):
        return ap.Abstain('active_explore_branch')

    candidate_count = policy_config.get('candidate_count', 1)
    if candidate_count <= 0:
        return ap.Abstain('candidate_count_disabled')
    settings = _candidate_overrides(policy_config, '')
    if settings is None:
        return ap.Abstain('candidate_model_disabled')
    guidance = (
        policy_config.get('explore_candidate_guidance')
        if stage == 'explore' and policy_config.get('explore_candidate_guidance')
        else settings.get('candidate_guidance')
    )
    return ap.PredictBatch([
        ap.Proposal(model=settings.get('model'), thinking=settings.get('thinking'), candidate_guidance=guidance)
        for _ in range(candidate_count)
    ])


def extent(
    progress: ap.Progress,
    result_facts: ap.ResultFacts,
    semantic_facts: ap.SemanticFacts,
) -> ap.Extent:
    phase = progress.phase.value if isinstance(progress.phase, ap.Phase) else progress.phase
    kind = semantic_facts.next_action_kind or phase
    model_boundary = phase == 'model_inference' or kind == 'model_inference'
    completed = list(result_facts.completed_tools)
    if semantic_facts.prediction_kind == 'predicted_tool_calls' and model_boundary:
        return ap.Extent.STOP
    if (
        semantic_facts.speculation_kind == 'model_inference'
        and model_boundary
        and len(completed) == 1
        and _verification_entry(completed[0])
    ):
        return ap.Extent.STOP

    provenance = semantic_facts.proposal_provenance or {}
    if provenance.get('label') == 'baseline_verification':
        limit = (provenance.get('extra') or {}).get('max_steps', 4)
        done = any(_completed_verification(entry, semantic_facts.workspace) for entry in completed)
        return ap.Extent.STOP if model_boundary and (progress.steps_completed >= limit or done) else ap.Extent.CONTINUE
    if semantic_facts.yielded:
        return ap.Extent.STOP if model_boundary else ap.Extent.CONTINUE
    if semantic_facts.speculation_kind == 'tool_execution' and kind == 'tool_execution':
        if _verification_entry({'tool_name': semantic_facts.next_action_name, 'arguments': semantic_facts.arguments}):
            workspace = semantic_facts.workspace
            for index in range(len(completed) - 1, -1, -1):
                mut = completed[index]
                if _mutation(mut, workspace):
                    verified = any(_passing_verification(entry, mut, workspace) for entry in completed[index + 1:])
                    return ap.Extent.STOP if verified else ap.Extent.CONTINUE
            return ap.Extent.STOP
    if completed and should_stop_degraded(completed, semantic_facts.next_action)[0]:
        return ap.Extent.STOP
    return ap.Extent.CONTINUE


def rebalance(
    active: Sequence[ap.CandidateSummary],
    paused: Sequence[ap.CandidateSummary],
    scheduling: ap.SchedulingView,
    policy_config: Mapping[str, Any],
) -> list[ap.RebalanceAction]:
    last_edit = max(
        (entry.timestamp_ms for entry in scheduling.authority_recent_actions if _mutation(entry, None)),
        default=0,
    )
    failed_limit = policy_config.get('preempt_failed_tools', 2)
    preempt = [
        branch for branch in (*active, *paused)
        if branch.tool_counts.get('failed', 0) >= failed_limit
        or (
            branch.yielded
            and branch.speculation_kind == 'model_inference'
            and branch.base_chance_id != 'initial'
            and last_edit > branch.started_at_ms
        )
    ]
    removed = {branch.branch_id for branch in preempt}
    waiting = scheduling.waiting_chance
    limit = policy_config['max_active_candidates']
    running = [branch for branch in active if branch.branch_id not in removed]
    excess = max(0, len(running) - limit + int(bool(waiting and limit > 0)))
    yielding = sorted(
        (branch for branch in running if branch.yielded),
        key=lambda branch: (branch.started_at_ms, branch.branch_id),
    )
    evicted = yielding[:excess]
    available = max(0, limit - len(running) + len(evicted) - int(bool(waiting)))
    resumable = sorted(
        (branch for branch in paused if branch.branch_id not in removed),
        key=lambda branch: (branch.started_at_ms, branch.branch_id),
    )
    return (
        [ap.RebalanceAction(branch_id=b.branch_id, action=ap.RebalanceOp.PREEMPT) for b in (*preempt, *evicted)]
        + [ap.RebalanceAction(branch_id=b.branch_id, action=ap.RebalanceOp.RESUME) for b in resumable[:available]]
    )


def _matched_tool_pairs(
    calls: Sequence[Mapping[str, Any]] | None,
    actions: Sequence[ap.ToolRecord],
    candidate: ap.CandidateFacts,
    workspace: str,
) -> tuple[list[dict[str, Any]] | None, bool]:
    """Pair completed tools in execution order and keep their effect dependencies together."""
    if not calls or not candidate.tool_reuse_eligible:
        return None, False
    if any(not isinstance(call.get('id'), str) for call in calls):
        return None, False

    def relative(path: Any) -> bool:
        return isinstance(path, str) and all(piece not in ('', '.', '..') and '\0' not in piece for piece in path.split('/'))

    def separate(path: str, other: Any) -> bool:
        return relative(other) and path != other and not path.startswith(other + '/') and not other.startswith(path + '/')

    def pair(source: ap.ToolRecord | Mapping[str, Any], target: Mapping[str, Any], running: bool = False):
        is_rec = isinstance(source, ap.ToolRecord)
        name = source.tool_name if is_rec else source.get('tool_name')
        args = dict(source.arguments if is_rec else (source.get('arguments') or {}))
        target_args = target.get('arguments') or {}
        if name != target.get('name'):
            return None
        result = (source.result if is_rec else source.get('result')) or {}
        res_map = result if isinstance(result, Mapping) else {}
        code = source.exit_code if is_rec else verification_exit_code(res_map)
        if code is None and res_map:
            code = verification_exit_code(res_map)
        status = source.status if is_rec else source.get('status')
        is_error = res_map.get('is_error', source.is_error if is_rec else None)
        if not running and (
            status not in (ap.ActionStatus.SUCCEEDED, ap.ActionStatus.FAILED, 'succeeded', 'failed')
            or type(is_error) is not bool
        ):
            return None
        action_id = source.action_id if is_rec else source['action_id']
        mapping: dict[str, Any] = {'source_action_id': action_id, 'target_action_id': target['id']}
        if name == 'write' and args == target_args and len(calls) > 1:
            path = args.get('path')
            if (
                isinstance(workspace, str)
                and workspace.startswith('/')
                and relative(path)
                and set(args) == {'path', 'content'}
                and isinstance(args['content'], str)
                and (running or not is_error)
                and all(
                    call is target or (call['name'] == 'read' and separate(path, (call.get('arguments') or {}).get('path')))
                    for call in calls
                )
            ):
                return mapping, path
        if name != 'bash' or (not running and (code is None or (code != 0) != is_error)):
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

    active = candidate.active_tools
    if active:
        return None, not actions and any(
            entry.get('started_at_ms') is not None and pair(entry, target, True)
            for entry in active
            for target in calls
        )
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


def _match_model(
    proposal: ap.ProposalView,
    outcome: Any,
    candidate: ap.CandidateFacts,
    candidate_results: Sequence[ap.ToolRecord],
    workspace: str,
) -> ap.Match:
    calls = outcome.get('tool_calls') if isinstance(outcome, Mapping) else None
    actions = [entry for entry in candidate_results if entry.tool_name]
    payload = proposal.payload if proposal.payload is not None else candidate.result
    payload_map = payload if isinstance(payload, Mapping) else {}
    predicted = candidate.tool_calls if proposal.payload is None else (payload_map.get('tool_calls') or ())
    proactive = (proposal.provenance or {}).get('label') == POST_EDIT_TEST
    pairs, running = _matched_tool_pairs(calls, actions, candidate, workspace)
    if pairs:
        return ap.Match.compatible({'matched_tool_pairs': pairs})
    if running:
        return ap.Match.indeterminate({'matching_tool_running': True, 'audit': 'waiting for matching candidate tool result'})
    sole_check = (
        len(predicted) == 1
        and predicted[0].get('name') == 'bash'
        and _workspace_verification((predicted[0].get('arguments') or {}).get('command'), workspace)
        and payload_map.get('content') == predicted
    )
    if proactive or sole_check:
        if len(calls or ()) > 1:
            return ap.Match.incompatible()
        verdict = match_verification(
            predicted, outcome, actions, candidate, workspace,
            mutation=_mutation, verification_exit=_workspace_verification_exit,
        )
        if proactive or verdict.verdict is not ap.MatchVerdict.INCOMPATIBLE:
            return verdict

    if not candidate.yielded and calls:
        return ap.Match.indeterminate()
    if isinstance(outcome, Mapping) and calls == []:
        return ap.Match.incompatible()
    return ap.Match.indeterminate()


def _stage_exit_code(command: str | None, outcome: Mapping[str, Any]) -> int | None:
    stmts = top_level_statements(command)
    if not stmts or len(stmts) != 1:
        return None
    stages = split_pipeline_stages(stmts[0][1])
    idx = verification_stage_index(stmts[0][1])
    if idx is None:
        return None
    if len(stages) > 1:
        details = outcome.get('details') if isinstance(outcome.get('details'), Mapping) else {}
        records = outcome.get('subcommands', details.get('subcommands'))
        if isinstance(records, Sequence) and records and isinstance(records[0], Mapping):
            pipeline = records[0].get('pipestatus')
            if isinstance(pipeline, Sequence) and idx < len(pipeline) and type(pipeline[idx]) is int:
                return pipeline[idx] if pipeline[idx] in (0, 1) else None
        return None
    code = verification_exit_code(outcome)
    return code if code in (0, 1) else None


def _match_tool(
    proposal: ap.ProposalView,
    authority: ap.CandidateFacts,
    outcome: Any,
) -> ap.Match:
    if outcome is None:
        return ap.Match.indeterminate()
    if isinstance(outcome, Mapping):
        kind = (proposal.provenance or {}).get('label')
        if kind in ('verification_pass', 'expected_test_failure'):
            code = _stage_exit_code(authority.arguments.get('command'), outcome)
            if kind == 'verification_pass' and code == 0:
                return ap.Match.compatible()
            if kind == 'expected_test_failure' and code == 1:
                return ap.Match.compatible()
    return ap.Match.incompatible()


def match_proposal(
    proposal: ap.ProposalView,
    candidate: ap.CandidateFacts,
    authority: ap.CandidateFacts,
    candidate_results: Sequence[ap.ToolRecord],
    authority_outcome: Any,
    evidence: Any,
    workspace: str,
) -> ap.Match:
    outcome = (evidence or {}).get('outcome', authority_outcome) if isinstance(evidence, Mapping) else authority_outcome
    if candidate.speculation_kind == 'model_inference':
        return _match_model(proposal, outcome, candidate, candidate_results, workspace)
    return _match_tool(proposal, authority, outcome)


def _fixture_experiment(
    actions: Sequence[ap.ToolRecord],
    candidate: ap.CandidateFacts,
    observations: Sequence[ap.ToolRecord],
    workspace: str,
) -> tuple[ap.DeliveredResult | None, set[str]]:
    source = candidate.branch.branch_id if candidate.branch else None
    delivered = [
        entry for entry in observations
        if entry.source_branch_id and (entry.notification or '').startswith('Reference\n')
    ]
    known = {entry.notification for entry in delivered}
    anchors = {entry.action_id for entry in delivered if entry.source_branch_id == source}
    yielded = set(candidate.yielded_action_ids)
    material: list[tuple[str, str]] = []
    covered: set[str] = set()
    changed = False
    edited: int | None = None
    latest: tuple[str, int] | None = None
    for entry in sorted(actions, key=lambda e: e.started_at_ms or e.timestamp_ms or 0):
        tool, args, action_id = entry.tool_name, entry.arguments, entry.action_id
        output = entry_output(entry)
        mutation = _mutation(entry, workspace)
        path = args.get('path')
        edit_attempt = tool in ('edit', 'write') and isinstance(path, str) and not _scratch_path(path, workspace, False)
        check = False
        if tool == 'bash':
            command = str(args.get('command') or '')
            if may_expose_environment(command):
                continue
            check = is_verification_command(command)
        elif edit_attempt:
            command = f'{tool}\n' + json.dumps(dict(args), ensure_ascii=False, indent=2)
        else:
            continue
        if mutation:
            changed = True
            edited = entry.timestamp_ms
        if not (mutation or edit_attempt or (changed and check)):
            continue
        material.append((action_id, f'Command:\n{command}\nOutput:\n{output}'))
        if action_id in anchors:
            covered.update(item for item, _ in material)
            material.clear()
            latest = None
        elif (
            action_id not in yielded
            and check
            and changed
            and _started_after(entry.started_at_ms, edited)
            and _workspace_verification_exit(entry, workspace) == 1
        ):
            latest = (action_id, len(material))
    if latest is None:
        return None, covered
    action_id, count = latest
    notification = 'Reference\n' + '\n\n'.join(block for _, block in material[:count])
    covered.update(item for item, _ in material[:count])
    if notification in known:
        return None, covered
    return ap.DeliveredResult(id=action_id, notification=notification), covered


def _deliverable_results(
    cand: ap.DisposeCandidate,
    history: Sequence[ap.ToolRecord],
    observations: Sequence[ap.ToolRecord] | None,
    authority_suffix: ap.AuthoritySuffix,
    reads: ap.ActionReads,
    writes: ap.ActionWrites,
    overlaps: ap.UnchangedOverlaps,
    workspace: str,
    outcome: Any,
    policy_config: Mapping[str, Any],
    *,
    references: bool = True,
) -> list[ap.DeliveredResult]:
    actions = [entry for entry in cand.candidate_results if entry.tool_name]
    if not actions:
        return []

    own_obs = list(observations or ())
    observed_ids = {entry.action_id for entry in own_obs if entry.action_id}
    merged_history = sorted(
        [*(entry for entry in history if entry.action_id not in observed_ids), *own_obs],
        key=lambda e: e.timestamp_ms,
    )

    freshness = evaluate_freshness(
        actions,
        action_reads=reads,
        authority_suffix=authority_suffix,
        action_writes=writes,
        unchanged_overlaps=overlaps,
    )

    preserved: list[ap.ToolRecord] = []
    outcome_mutates = isinstance(outcome, Mapping) and any(
        _mutation_call(call.get('name'), call.get('arguments') or {}, ap.ActionStatus.SUCCEEDED, True, workspace)
        for call in (outcome.get('tool_calls') or ())
    )
    if not outcome_mutates and _authority_has_unverified_edits(merged_history, workspace):
        last_edit = next((e for e in reversed(merged_history) if _mutation(e, workspace)), None)
        edited = last_edit.timestamp_ms if last_edit else None
        covered = [
            cmd for entry in merged_history
            for started, cmd in _history_verifications(entry, workspace)
            if _started_after(started, edited)
        ]
        if not any(_mutation(entry, workspace) for entry in actions):
            for entry in actions:
                cmd = entry.arguments.get('command')
                if not (_verification_entry(entry) and _workspace_verification_exit(entry, workspace) is not None):
                    continue
                status = freshness.status(entry.action_id) if freshness.available else None
                if status == TAINTED or (status != FRESH and not _started_after(entry.started_at_ms, edited)):
                    continue
                if any(_covers_verification(prev, cmd, workspace) for prev in covered):
                    continue
                preserved.append(entry)

    experiment: ap.DeliveredResult | None = None
    experiment_ids: set[str] = set()
    if references:
        experiment, experiment_ids = _fixture_experiment(actions, cand.candidate, own_obs, workspace)

    readonly: list[Any] = []
    if references:
        edits = [e.timestamp_ms for e in actions if _mutation(e, workspace)]
        test_logs: set[str] = set()

        def exclude(entry: ap.ToolRecord) -> bool:
            if entry.tool_name != 'bash':
                return False
            started = entry.started_at_ms
            modified = isinstance(started, int) and any(ed <= started for ed in edits)
            command = str(entry.arguments.get('command') or '')
            check = _contains_verification(command)
            if check and not modified:
                for token in iter_shell_tokens(command):
                    if token['operator'] in ('>', '>>', '&>', '&>>'):
                        words = _words(command[token.end():])
                        if words:
                            test_logs.add(normpath(join('.', words[0])))
            return (
                _verification_entry(entry)
                or any(normpath(w) in test_logs for w in _words(command))
                or (check and not modified)
            )

        last_edit_ts = next((e.timestamp_ms for e in reversed(merged_history) if _mutation(e, workspace)), None)
        readonly = filter_novel_readonly(
            actions,
            observations if observations is not None else merged_history,
            workspace=workspace,
            authority_after=last_edit_ts,
            authority_summaries=observations is None,
            include_shell_references=True,
            mutation=lambda e: _mutation(e, workspace),
            exclude_candidate=exclude,
        )
        if freshness.available:
            readonly = [e for e in readonly if not freshness.is_tainted(e.get('action_id'))]

    yielded = set(cand.candidate.yielded_action_ids)
    latest: dict[Any, Any] = {}
    seen: set[Any] = set()
    filtered_readonly = [
        e for e in readonly
        if (e['action_id'] if isinstance(e, Mapping) else e.action_id) not in experiment_ids
    ]
    for entry in [*filtered_readonly, *preserved]:
        is_dict = isinstance(entry, Mapping)
        aid = entry['action_id'] if is_dict else entry.action_id
        name = entry['tool_name'] if is_dict else entry.tool_name
        args = entry['arguments'] if is_dict else entry.arguments
        if _verification_entry(entry):
            sig = normalize_verification_command(args['command'], directories=[])
            key: Any = ('verification', '.', sig or args['command'])
        else:
            key = (name, args.get('command') or args.get('path'), args.get('offset'), args.get('limit'), entry_output(entry))
        if aid in yielded:
            seen.add(key)
        latest.pop(key, None)
        latest[key] = entry

    max_chars = policy_config.get('max_notification_chars', 12000)
    max_batch_chars = policy_config.get('max_batch_chars', 24000)
    batch_chars = 0
    results: list[ap.DeliveredResult] = []
    for key, entry in latest.items():
        is_dict = isinstance(entry, Mapping)
        aid = entry['action_id'] if is_dict else entry.action_id
        if aid in yielded or (key[0] == 'verification' and key in seen):
            continue
        output = entry['cropped_output'] if (is_dict and 'cropped_output' in entry) else entry_output(entry)
        name = entry['tool_name'] if is_dict else entry.tool_name
        args = entry['arguments'] if is_dict else entry.arguments
        target = args.get('command') or args.get('path')
        if not target or not output.strip():
            continue
        label = f'{name} {target}'
        if name == 'read':
            bounds = [f'{k}={args[k]}' for k in ('offset', 'limit') if k in args]
            if bounds:
                label += f" ({', '.join(bounds)})"
        if is_dict:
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
        results.append(ap.DeliveredResult(id=aid, notification=notification))
    if experiment is not None:
        results.append(experiment)
    return results


def _dispose_one(
    entry: ap.DisposeCandidate,
    history: Sequence[ap.ToolRecord],
    observations: Sequence[ap.ToolRecord] | None,
    authority_suffix: ap.AuthoritySuffix,
    reads: ap.ActionReads,
    writes: ap.ActionWrites,
    overlaps: ap.UnchangedOverlaps,
    authority_outcome: Any,
    workspace: str,
    policy_config: Mapping[str, Any],
) -> ap.Disposition:
    cand = entry.candidate
    provenance = entry.proposal.provenance or {}
    details = (entry.match.details if entry.match else None) or {}
    model = entry.proposal.model or (
        entry.proposal.payload.get('model') if isinstance(entry.proposal.payload, Mapping) else None
    )
    authority_model = authority_outcome.get('model') if isinstance(authority_outcome, Mapping) else None
    fast = model != authority_model if model else bool((provenance.get('extra') or {}).get('uses_candidate_model'))
    accepted = entry.resolution == 'accepted'

    if accepted and details.get('matched_tool_pairs'):
        pairs = details['matched_tool_pairs']
        return ap.Salvage(
            reuse_tool_result=[
                ap.ToolReuse(
                    source_action_id=p['mapping']['source_action_id'],
                    target_action_id=p['mapping']['target_action_id'],
                    arguments=p['mapping'].get('arguments'),
                    output_position=p['mapping'].get('output_position'),
                )
                for p in pairs
            ],
            results=[
                ap.DeliveredResult(id=p['mapping']['source_action_id'], notification='Matching tool result transferred.')
                for p in pairs
                if p.get('file_dependency') is None
            ],
        )

    if accepted and (not fast or details.get('matched_tool_calls')):
        return ap.Promote()
    if details.get('verification_running') or details.get('matching_tool_running'):
        return ap.Wait()
    if entry.resolution in ('extent_reached', 'indeterminate') and authority_outcome is None and not entry.yielded:
        return ap.Wait()
    if (
        entry.resolution == 'indeterminate'
        and cand.speculation_kind == 'model_inference'
        and not entry.yielded
        and isinstance(authority_outcome, Mapping)
        and authority_outcome.get('tool_calls')
    ):
        return ap.Yield()

    if provenance.get('label') == POST_EDIT_TEST:
        safe = _deliverable_results(
            entry, history, observations, authority_suffix, reads, writes, overlaps,
            workspace, authority_outcome, policy_config, references=False,
        )
        return ap.Salvage(results=safe) if safe else ap.Discard()

    stopped = (
        entry.is_finished
        or entry.resolution in ('preempted', 'extent_reached')
        or (cand.branch.status is ap.BranchStatusKind.BLOCKED and cand.branch.blocked_reason is ap.BlockedReason.EXTENT_REACHED)
        or cand.branch.execution_state.get('turn_active') is False
    )
    safe = _deliverable_results(
        entry, history, observations, authority_suffix, reads, writes, overlaps,
        workspace, authority_outcome, policy_config,
    )
    if not accepted and cand.speculation_kind == 'model_inference' and (not stopped or cand.round_boundary):
        return ap.Yield(results=safe)
    return ap.Salvage(results=safe) if safe else ap.Discard()


def _notification_only_salvage(disp: ap.Salvage) -> bool:
    return not disp.reuse_tool_result and disp.model_output is None and all(not r.files for r in disp.results)


def _finalize_dispose(candidates: list[ap.DisposeCandidate], raw: dict[str, ap.Disposition]) -> ap.Dispose:
    promote_winner = next((c.branch_id for c in candidates if isinstance(raw[c.branch_id], ap.Promote)), None)
    if promote_winner is None:
        return ap.Dispose(raw)
    out: dict[str, ap.Disposition] = {}
    for c in candidates:
        bid = c.branch_id
        disp = raw[bid]
        if bid == promote_winner:
            out[bid] = disp
        elif isinstance(disp, (ap.Wait, ap.Promote)):
            out[bid] = ap.Discard()
        elif isinstance(disp, ap.Salvage):
            out[bid] = disp if _notification_only_salvage(disp) else ap.Discard()
        elif isinstance(disp, ap.Yield):
            if disp.results and not disp.reuse_tool_result and all(not r.files for r in disp.results):
                out[bid] = ap.Salvage(results=disp.results)
            else:
                out[bid] = ap.Discard()
        else:
            out[bid] = disp
    return ap.Dispose(out)


def dispose(
    candidates: list[ap.DisposeCandidate],
    history: ap.History,
    authority_outcome: Any,
    authority_observations: Sequence[ap.ToolRecord],
    authority_suffix: ap.AuthoritySuffix,
    action_reads: ap.PerBranch[ap.ActionReads],
    action_writes: ap.PerBranch[ap.ActionWrites],
    unchanged_overlaps: ap.PerBranch[ap.UnchangedOverlaps],
    workspace: str,
    policy_state: ap.PolicyState,
    policy_config: Mapping[str, Any],
) -> ap.Dispose:
    hist = _with_delivered_results(history, policy_state, workspace)
    raw = {
        entry.branch_id: _dispose_one(
            entry,
            hist,
            authority_observations,
            authority_suffix,
            action_reads[entry.branch_id],
            action_writes[entry.branch_id],
            unchanged_overlaps[entry.branch_id],
            authority_outcome,
            workspace,
            policy_config,
        )
        for entry in candidates
    }
    return _finalize_dispose(candidates, raw)


def verify_command(op: ap.AdmitOp) -> bool | dict[str, Any]:
    command = op.arguments.get('command')
    result = match_or_split(command, lambda stmt: verification_stage_index(stmt) is not None)
    if isinstance(result, list):
        return ap.Admit.split_command(
            [ap.SplitSegment(command=s['command'], op=s.get('op')) for s in result]
        )
    return bool(result)


def effect(effect: ap.EffectAction) -> ap.Effect:
    return check_workspace_effect(effect)


def baseline_admit(
    branch: ap.BranchView,
    user_task: ap.UserTask,
    policy_state: ap.PolicyState,
    policy_config: Mapping[str, Any],
) -> bool:
    if not policy_config.get('baseline_enabled', True):
        return False
    if branch.is_candidate or branch.assumption_depth > 0:
        return False
    return bool(user_task.prompts) and policy_state.get('baseline_prompt_count') != len(user_task.prompts)


def baseline_predict(
    user_task: ap.UserTask,
    policy_state: ap.PolicyState,
    policy_config: Mapping[str, Any],
) -> ap.PredictBatch | ap.Abstain | ap.WithState[ap.PredictBatch]:
    if not policy_config.get('baseline_enabled', True):
        return ap.Abstain('baseline_disabled')
    settings = _candidate_overrides(policy_config, 'baseline_')
    if settings is None:
        settings = _candidate_overrides(policy_config, '')
    if settings is None:
        return ap.Abstain('candidate_model_disabled')
    batch = ap.PredictBatch([
        ap.Proposal(
            model=settings.get('model'),
            thinking=settings.get('thinking'),
            candidate_guidance=settings.get('candidate_guidance'),
            base_chance_id='initial',
            provenance=ap.Provenance(source='rule', label='baseline_verification', extra={'max_steps': 4}),
        )
    ])
    if user_task.prompts:
        return ap.WithState(batch, {'baseline_prompt_count': len(user_task.prompts)})
    return batch


def baseline_extent(
    progress: ap.Progress,
    result_facts: ap.ResultFacts,
    semantic_facts: ap.SemanticFacts,
) -> ap.Extent:
    phase = progress.phase.value if isinstance(progress.phase, ap.Phase) else progress.phase
    model_boundary = phase == 'model_inference' or semantic_facts.next_action_kind == 'model_inference'
    if model_boundary and (
        progress.steps_completed >= 4
        or any(_completed_verification(entry, semantic_facts.workspace) for entry in result_facts.completed_tools)
    ):
        return ap.Extent.STOP
    return ap.Extent.CONTINUE


def _truncate_baseline_notification(text: str) -> str:
    if len(text) <= _BASELINE_MAX_CHARS:
        return text
    marker = '\n... [truncated {} chars] ...\n'
    kept = _BASELINE_MAX_CHARS - len(marker.format(len(text)))
    if kept >= 2:
        head = (kept + 1) // 2
        tail = kept // 2
        return text[:head] + marker.format(len(text) - kept) + text[-tail:]
    return text[:_BASELINE_MAX_CHARS]


def baseline_dispose(candidates: list[ap.DisposeCandidate]) -> ap.Dispose:
    raw: dict[str, ap.Disposition] = {}
    for entry in candidates:
        if not entry.is_finished and entry.resolution not in ('preempted', 'extent_reached', 'task_finished'):
            raw[entry.branch_id] = ap.Yield()
            continue
        outputs = [
            (item, item.exit_code, item.output_text)
            for item in entry.candidate_results
            if item.tool_name == 'bash'
            and item.status in (ap.ActionStatus.SUCCEEDED, ap.ActionStatus.FAILED)
            and (item.output_text or item.exit_code is not None)
        ]
        outputs = [item for item in outputs if item[1] in (0, 1)] or outputs
        if not outputs:
            raw[entry.branch_id] = ap.Discard()
            continue
        notice = (
            'Initial baseline verification:\nRan in an isolated unmodified initial-repository snapshot, '
            'so it does not reflect your edits and does not touch your workspace.\n'
        )
        for item, code, text in outputs:
            notice += (
                f"\nCommand: {item.arguments.get('command', '')}\n"
                f"Exit code: {code if code is not None else 'unavailable'}\nOutput:\n{text}\n"
            )
        raw[entry.branch_id] = ap.Salvage(
            results=[ap.DeliveredResult(id=outputs[0][0].action_id, notification=_truncate_baseline_notification(notice))]
        )
    return ap.Dispose(raw)
