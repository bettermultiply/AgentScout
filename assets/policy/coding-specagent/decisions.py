"""Initial read-only handoff and coding verification speculation."""
from __future__ import annotations

import shlex
from collections.abc import Mapping, Sequence
from posixpath import join, normpath, relpath
from typing import Any

import ascout_policy as ap
from ascout_policy.degradation import should_stop_degraded
from ascout_policy.freshness import FRESH, TAINTED, evaluate_freshness
from ascout_policy.guards import bash_commands, check_workspace_effect, workspace_shell_boundary
from ascout_policy.info_match import (
    extract_info_set,
    filter_novel_readonly,
    is_readonly_action,
    normalize_verification_command,
)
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


def _succeeded(entry: Mapping[str, Any]) -> bool:
    return (
        entry.get('status') == 'succeeded'
        and entry.get('is_error') is not True
        and (entry.get('result') or {}).get('is_error') is not True
    )


def _as_dict(entry: ap.ToolRecord) -> dict[str, Any]:
    status = entry.status.value if isinstance(entry.status, ap.ActionStatus) else entry.status
    return {
        'action_id': entry.action_id,
        'kind': entry.kind,
        'action_kind': entry.kind,
        'tool_name': entry.tool_name,
        'status': status,
        'arguments': dict(entry.arguments),
        'exit_code': entry.exit_code,
        'output_text': entry.output_text,
        'is_error': entry.is_error,
        'timestamp_ms': entry.timestamp_ms,
        'started_at_ms': entry.started_at_ms,
        'result': entry.result,
    }


def _readonly_action(tool: str | None, arguments: Mapping[str, Any]) -> bool:
    if tool in ('read', 'grep', 'glob'):
        path = arguments.get('path', '.')
        return (
            isinstance(path, str)
            and '..' not in path.split('/')
            and (tool != 'read' or extract_info_set([{'name': tool, 'arguments': dict(arguments)}]).pure_readonly)
        )
    if tool == 'bash':
        command = arguments.get('command')
        return (
            isinstance(command, str)
            and bool(command.strip())
            and extract_info_set([{'name': tool, 'arguments': dict(arguments)}]).pure_readonly
            and workspace_shell_boundary(command)
        )
    return False


def admit_readonly_handoff(branch: ap.BranchView) -> bool:
    if branch.is_candidate or branch.steps_completed != 1:
        return False
    tools = [
        (entry.tool_name, entry.arguments)
        for entry in branch.recent_actions
        if entry.kind == 'tool_execution'
    ]
    return (
        all(
            sum(totals.values()) <= sum(name == tool for name, _ in tools)
            for tool, totals in branch.tool_counts.items()
        )
        and all(_readonly_action(tool, arguments) for tool, arguments in tools)
    )


def readonly_effect(effect: ap.EffectAction) -> ap.Effect:
    if _readonly_action(effect.tool, effect.arguments):
        return ap.Effect.allow()
    return ap.Effect.block('readonly_handoff')


def match_readonly_handoff(
    candidate: ap.CandidateFacts,
    candidate_results: Sequence[ap.ToolRecord],
) -> ap.Match:
    branch = candidate.branch
    stopped = (
        branch.status is ap.BranchStatusKind.BLOCKED
        and branch.blocked_reason in (ap.BlockedReason.EXTENT_REACHED, ap.BlockedReason.EFFECT_GATE)
    )
    failed = any(
        entry.kind == 'model_inference' and entry.status is ap.ActionStatus.FAILED
        for entry in candidate_results
    )
    if not stopped or failed:
        return ap.Match(ap.MatchVerdict.INCOMPATIBLE)
    for entry in candidate_results:
        tool = entry.tool_name
        args = entry.arguments
        ok = (
            entry.status is ap.ActionStatus.SUCCEEDED
            and entry.is_error is not True
            and (not isinstance(entry.result, Mapping) or entry.result.get('is_error') is not True)
        )
        if ok and _readonly_action(tool, args) and (tool != 'bash' or is_readonly_action(tool, dict(args))):
            return ap.Match(ap.MatchVerdict.COMPATIBLE)
    return ap.Match(ap.MatchVerdict.INCOMPATIBLE)


def dispose_readonly_handoff(candidates: list[ap.DisposeCandidate]) -> ap.Dispose:
    dispositions: dict[str, ap.Disposition] = {}
    has_accepted = any(entry.resolution == 'accepted' for entry in candidates)
    winner_chosen = False
    for entry in candidates:
        if entry.resolution == 'accepted' and not winner_chosen:
            winner_chosen = True
            dispositions[entry.branch_id] = ap.Promote(
                notification=(
                    'The preceding read-only exploration steps were executed by a fast scout model and may be incomplete. '
                    'Independently verify all affected source files, domains, and tests before deciding on edits or finishing.'
                )
            )
        elif entry.resolution == 'extent_reached' and not has_accepted:
            dispositions[entry.branch_id] = ap.Wait()
        else:
            dispositions[entry.branch_id] = ap.Discard()
    return ap.Dispose(dispositions)


def _verification_entry(entry: Mapping[str, Any]) -> bool:
    return entry.get('tool_name') == 'bash' and is_verification_command(
        (entry.get('arguments') or {}).get('command')
    )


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


def _mutation(entry: Mapping[str, Any], workspace: str | None) -> bool:
    if entry.get('delivered_verification'):
        return False
    tool = entry.get('tool_name')
    args = entry.get('arguments') or {}
    if tool == 'bash' and entry.get('status') in ('succeeded', 'failed'):
        return not is_readonly_action(tool, args) and not _verification_entry(entry)
    path = args.get('path')
    return (
        tool in ('edit', 'write')
        and _succeeded(entry)
        and isinstance(path, str)
        and not _scratch_path(path, workspace, False)
    )


def _started_after(entry: Mapping[str, Any], edited: int | None) -> bool:
    started = entry.get('started_at_ms')
    return started is None or edited is None or started >= edited


def _history_verifications(entry: Mapping[str, Any], workspace: str | None):
    if entry.get('tool_name') == 'bash' and entry.get('status') in ('succeeded', 'failed'):
        code = entry.get('exit_code')
        if code is None:
            code = verification_exit_code(entry.get('result') or entry)
        if code in (None, 0, 1):
            for command in history_verification_commands((entry.get('arguments') or {}).get('command')):
                if _workspace_verification(command, workspace):
                    yield {**entry, 'arguments': {'command': command}}


def _covers_verification(entry: Mapping[str, Any], command: str, workspace: str | None = None) -> bool:
    previous = entry['arguments']['command']
    return previous == command or match_verification_calls(
        [{'name': 'bash', 'arguments': {'command': previous}}],
        [{'name': 'bash', 'arguments': {'command': command}}],
        workspace=workspace,
    )['matched']


def _with_delivered_results(
    history: list[dict[str, Any]],
    policy_state: ap.PolicyState,
    workspace: str,
) -> list[dict[str, Any]]:
    delivered = [
        {**check, 'delivered_verification': True}
        for entry in (policy_state.get('delivered_results') or [])
        if entry.get('started_at_ms') is not None
        for check in _history_verifications(entry, workspace)
    ]
    if not delivered:
        return history
    return sorted([*history, *delivered], key=lambda entry: entry.get('timestamp_ms') or 0)


def _unverified_mutations(history: list[dict[str, Any]], verifications: list[list[dict[str, Any]]], workspace: str | None):
    latest = None
    for entry, checks in zip(reversed(history), reversed(verifications)):
        if _mutation(entry, workspace) and (latest is None or not _started_after(latest, entry.get('timestamp_ms'))):
            yield entry
        if latest is None and checks:
            latest = checks[-1]


def verify_command(op: ap.AdmitOp) -> ap.Admit:
    command = op.arguments.get('command')
    result = match_or_split(command, lambda stmt: verification_stage_index(stmt) is not None)
    if isinstance(result, list):
        return ap.Admit(
            admit=False,
            split=[ap.SplitSegment(command=s['command'], op=s.get('op')) for s in result],
        )
    return ap.Admit(admit=bool(result))


def _candidate_overrides(config: Mapping[str, Any], prefix: str) -> dict[str, Any] | None:
    fallback = config if prefix in ('early_modify_', 'baseline_') else {}
    model_key = prefix + 'candidate_model'
    if model_key not in config and 'candidate_model' not in fallback:
        return {}
    model = config.get(model_key, fallback.get('candidate_model'))
    if not model:
        return None
    thinking = config.get(prefix + 'candidate_thinking', fallback.get('candidate_thinking', 'off'))
    return {'model': model, 'thinking': 'off' if thinking is False else thinking}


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
    guidance = config.get('fail_candidate_guidance') if settings is not None else None
    return ap.Proposal(
        payload=ap.ToolOutput(message, is_error=failure),
        provenance=ap.Provenance(
            source='fast_model' if settings is not None else 'rule',
            label=kind,
            extra={'phase': phase, 'uses_candidate_model': settings is not None},
        ),
        model=settings.get('model') if settings else None,
        thinking=settings.get('thinking') if settings else None,
        candidate_guidance=guidance,
    )


def predict(
    history: ap.History,
    workspace: str,
    is_authority: bool,
    runtime_backends: Sequence[str],
    task_id: str,
    task_branches: Sequence[ap.CandidateSummary],
    policy_state: ap.PolicyState,
    policy_config: Mapping[str, Any],
) -> ap.PredictBatch | ap.WithState[ap.PredictBatch]:
    hist_dicts = _with_delivered_results([_as_dict(e) for e in history], policy_state, workspace)
    checks = [list(_history_verifications(entry, workspace)) for entry in hist_dicts]
    edits = next(_unverified_mutations(hist_dicts, checks, workspace), None) is not None
    phase = 'post_edit' if edits else 'pre_edit'
    failures = [False]
    if edits and policy_config.get('adaptive_dual_tool_speculation', True):
        failures.append(True)
    proposals = [_verification_proposal(failure, phase, policy_config) for failure in failures]

    patch: dict[str, Any] | None = None
    if (
        policy_config.get('baseline_enabled', True)
        and is_authority
        and 'filesystem' in runtime_backends
        and (task_id is None or policy_state.get('baseline_task') != task_id)
        and not any(
            (b.proposal_provenance or {}).get('label') == 'baseline_verification'
            and (b.active or b.tool_counts.get('bash'))
            for b in task_branches
        )
    ):
        settings = _candidate_overrides(policy_config, 'baseline_')
        if settings is None:
            settings = _candidate_overrides(policy_config, '')
        if settings is not None:
            proposals.append(ap.Proposal(
                model=settings.get('model'),
                thinking=settings.get('thinking'),
                base_chance_id='initial',
                candidate_guidance=(
                    'Based on the current task, run baseline tests covering the files or modules already '
                    'affected or likely to be affected (including files that may be modified next). Cover relevant test files '
                    'or modules rather than a single narrow test case, without running the entire repository suite. Stop as '
                    'soon as you have the test results; do not modify repository files.'
                ),
                provenance=ap.Provenance(source='rule', label='baseline_verification', extra={'max_steps': 4}),
            ))
            if task_id is not None:
                patch = {'baseline_task': task_id}

    batch = ap.PredictBatch(proposals)
    return ap.WithState(batch, patch) if patch is not None else batch


def verify_extent(
    progress: ap.Progress,
    result_facts: ap.ResultFacts,
    semantic_facts: ap.SemanticFacts,
) -> ap.Extent:
    model_boundary = progress.phase is ap.Phase.MODEL_INFERENCE or semantic_facts.next_action_kind == 'model_inference'
    completed = [_as_dict(item) for item in result_facts.completed_tools]
    provenance = semantic_facts.proposal_provenance or {}
    workspace = semantic_facts.workspace
    if provenance.get('label') == 'baseline_verification':
        limit = (provenance.get('extra') or {}).get('max_steps', 4)
        done = any(
            _verification_entry(entry)
            and _workspace_verification((entry.get('arguments') or {}).get('command'), workspace)
            and verification_outcome((entry.get('arguments') or {}).get('command'), entry.get('result') or entry) is not None
            for entry in completed
        )
        return ap.Extent.STOP if model_boundary and (progress.steps_completed >= limit or done) else ap.Extent.CONTINUE
    if semantic_facts.yielded:
        return ap.Extent.STOP if model_boundary else ap.Extent.CONTINUE
    if semantic_facts.speculation_kind == 'tool_execution' and semantic_facts.next_action_kind == 'tool_execution':
        if _verification_entry({'tool_name': semantic_facts.next_action_name, 'arguments': semantic_facts.arguments}):
            for index in range(len(completed) - 1, -1, -1):
                mutation = completed[index]
                if _mutation(mutation, workspace):
                    verified = any(
                        _started_after(entry, mutation.get('timestamp_ms'))
                        and _verification_entry(entry)
                        and _workspace_verification((entry.get('arguments') or {}).get('command'), workspace)
                        and verification_outcome((entry.get('arguments') or {}).get('command'), entry.get('result') or entry) == 0
                        for entry in completed[index + 1:]
                    )
                    return ap.Extent.STOP if verified else ap.Extent.CONTINUE
            return ap.Extent.STOP
    if completed and should_stop_degraded(completed, dict(semantic_facts.next_action or {}))[0]:
        return ap.Extent.STOP
    return ap.Extent.CONTINUE


def effect(effect: ap.EffectAction) -> ap.Effect:
    return check_workspace_effect(effect)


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
        if isinstance(records, list) and records and isinstance(records[0], Mapping):
            pipeline = records[0].get('pipestatus')
            if isinstance(pipeline, list) and idx < len(pipeline) and type(pipeline[idx]) is int:
                return pipeline[idx] if pipeline[idx] in (0, 1) else None
        return None
    code = verification_exit_code(outcome)
    return code if code in (0, 1) else None


def match_proposal(
    proposal: ap.ProposalView,
    authority: ap.CandidateFacts,
    evidence: Any,
    authority_outcome: Any,
) -> ap.Match:
    outcome = (evidence or {}).get('outcome', authority_outcome)
    if outcome is None:
        return ap.Match(ap.MatchVerdict.INDETERMINATE)
    label = (proposal.provenance or {}).get('label')
    if isinstance(outcome, Mapping) and label in ('verification_pass', 'expected_test_failure'):
        code = _stage_exit_code(authority.arguments.get('command'), outcome)
        if label == 'verification_pass' and code == 0:
            return ap.Match(ap.MatchVerdict.COMPATIBLE)
        if label == 'expected_test_failure' and code == 1:
            return ap.Match(ap.MatchVerdict.COMPATIBLE)
    return ap.Match(ap.MatchVerdict.INCOMPATIBLE)


def _render_baseline_output(content: Any) -> str:
    if isinstance(content, str):
        return content
    return '\n'.join(block.get('text', '') for block in (content or ()) if isinstance(block, Mapping))


def _truncate_baseline_notification(text: str) -> str:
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


def _contains_verification(source: str) -> bool:
    if is_verification_command(source):
        return True
    parsed = split_shell_commands(source)
    if parsed is None:
        return True
    for cmd in parsed:
        redirect = next(
            (t.start() for t in iter_shell_tokens(cmd.source) if t['operator'] in ('>', '>>', '2>&1')),
            len(cmd.source),
        )
        for words in bash_commands(cmd.source[:redirect]):
            stage = _unwrap_timeout(words)
            if stage and stage[1:3] == ['-B', '-m']:
                stage = [stage[0], *stage[2:]]
            if _is_verification_runner(stage):
                return True
    return False


def _deliverable_results(
    cand: ap.DisposeCandidate,
    history_dicts: list[dict[str, Any]],
    observations: list[dict[str, Any]] | None,
    authority_suffix: ap.AuthoritySuffix,
    reads: ap.ActionReads,
    writes: ap.ActionWrites,
    overlaps: ap.UnchangedOverlaps,
    workspace: str,
    outcome: Any,
    policy_config: Mapping[str, Any],
) -> list[ap.DeliveredResult]:
    actions = [_as_dict(entry) for entry in cand.candidate_results if entry.tool_name]
    if not actions:
        return []
    own_obs = [entry for entry in (observations or []) if 'source_branch_id' not in entry]
    observed_ids = {entry['action_id'] for entry in own_obs if entry.get('action_id') is not None}
    merged_history = sorted(
        [*(entry for entry in history_dicts if entry.get('action_id') not in observed_ids), *own_obs],
        key=lambda e: e.get('timestamp_ms') or 0,
    )
    freshness = evaluate_freshness(
        actions,
        action_reads=reads,
        authority_suffix=authority_suffix,
        action_writes=writes,
        unchanged_overlaps=overlaps,
    )
    last_edit_ts = next((e.get('timestamp_ms') for e in reversed(merged_history) if _mutation(e, workspace)), None)
    readonly = filter_novel_readonly(
        actions,
        observations if observations is not None else merged_history,
        workspace=workspace,
        authority_after=last_edit_ts,
        authority_summaries=observations is None,
        include_shell_references=True,
        mutation=lambda e: _mutation(e, workspace),
        exclude_candidate=lambda e: _verification_entry(e) or (
            e.get('tool_name') == 'bash' and _contains_verification((e.get('arguments') or {}).get('command') or '')
        ),
    )
    if freshness.available:
        readonly = [e for e in readonly if not freshness.is_tainted(e.get('action_id'))]

    yielded = set(cand.candidate.yielded_action_ids)
    latest: dict[Any, dict[str, Any]] = {}
    for entry in readonly:
        name, args = entry['tool_name'], entry['arguments']
        key = (name, args.get('command') or args.get('path'), args.get('offset'), args.get('limit'), entry_output(entry))
        latest.pop(key, None)
        latest[key] = entry

    max_chars = policy_config.get('max_notification_chars', 12000)
    max_batch_chars = policy_config.get('max_batch_chars', 24000)
    batch_chars = 0
    results: list[ap.DeliveredResult] = []
    for entry in latest.values():
        if entry['action_id'] in yielded:
            continue
        output = entry['cropped_output'] if 'cropped_output' in entry else entry_output(entry)
        name, args = entry['tool_name'], entry['arguments']
        target = args.get('command') or args.get('path')
        if not target or not output.strip():
            continue
        label = entry.get('cropped_label', f'{name} {target}')
        notification = f'{_REFERENCE_HEADER} {label}\n{output}'
        if max_chars is not None and len(notification) > max_chars:
            notification = notification[:max_chars]
        batch_chars += len(notification)
        if results and max_batch_chars and batch_chars > max_batch_chars:
            break
        results.append(ap.DeliveredResult(id=entry['action_id'], notification=notification))
    return results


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
    hist_dicts = _with_delivered_results([_as_dict(e) for e in history], policy_state, workspace)
    obs_dicts = [_as_dict(e) for e in authority_observations] if authority_observations is not None else None
    raw: dict[str, ap.Disposition] = {}
    promote_winner: str | None = None

    for cand in candidates:
        provenance = cand.proposal.provenance or {}
        if provenance.get('label') == 'baseline_verification':
            if not cand.is_finished and cand.resolution not in ('preempted', 'extent_reached', 'task_finished'):
                raw[cand.branch_id] = ap.Yield()
                continue
            outputs = [
                (item, item.exit_code, item.output_text)
                for item in cand.candidate_results
                if item.tool_name == 'bash'
                and item.status in (ap.ActionStatus.SUCCEEDED, ap.ActionStatus.FAILED)
                and (item.output_text or item.exit_code is not None)
            ]
            outputs = [item for item in outputs if item[1] in (0, 1)] or outputs
            if not outputs:
                raw[cand.branch_id] = ap.Discard()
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
            raw[cand.branch_id] = ap.Salvage(
                results=[ap.DeliveredResult(id=outputs[0][0].action_id, notification=_truncate_baseline_notification(notice))]
            )
            continue

        model = cand.proposal.model or (cand.proposal.payload.get('model') if isinstance(cand.proposal.payload, Mapping) else None)
        authority_model = authority_outcome.get('model') if isinstance(authority_outcome, Mapping) else None
        fast = model != authority_model if model else bool((provenance.get('extra') or {}).get('uses_candidate_model'))
        if cand.resolution == 'accepted' and not fast:
            if promote_winner is None:
                promote_winner = cand.branch_id
                raw[cand.branch_id] = ap.Promote()
            else:
                raw[cand.branch_id] = ap.Discard()
            continue
        if cand.resolution in ('extent_reached', 'indeterminate') and authority_outcome is None and not cand.yielded:
            raw[cand.branch_id] = ap.Wait()
            continue
        safe = _deliverable_results(
            cand,
            hist_dicts,
            obs_dicts,
            authority_suffix,
            action_reads[cand.branch_id],
            action_writes[cand.branch_id],
            unchanged_overlaps[cand.branch_id],
            workspace,
            authority_outcome,
            policy_config,
        )
        raw[cand.branch_id] = ap.Salvage(results=safe) if safe else ap.Discard()

    if promote_winner is not None:
        for bid, disp in list(raw.items()):
            if bid != promote_winner and isinstance(disp, ap.Wait):
                raw[bid] = ap.Discard()
    return ap.Dispose(raw)
