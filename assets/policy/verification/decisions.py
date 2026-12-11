"""Standalone bash verification policy."""
from __future__ import annotations

import shlex
from collections.abc import Mapping, Sequence
from posixpath import join, normpath, relpath
from typing import Any

import ascout_policy as ap
from ascout_policy.freshness import FRESH, TAINTED, evaluate_freshness
from ascout_policy.guards import bash_commands
from ascout_policy.info_match import (
    filter_novel_readonly,
    is_readonly_action,
    normalize_verification_command,
)
from ascout_policy.shell_parse import entry_output, iter_shell_tokens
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
from ascout_policy.verification_predict import predict_outcomes_by_edits, predict_outcomes_by_model

_REFERENCE_HEADER = 'Additional message for reference:'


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


def _mutation_call(tool: str | None, args: Mapping[str, Any], status: ap.ActionStatus | str | None, succeeded: bool, workspace: str | None) -> bool:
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
    return _mutation_call(entry.tool_name, entry.arguments, entry.status, _succeeded(entry), workspace)


def _started_after(started: int | None, edited: int | None) -> bool:
    return started is None or edited is None or started >= edited


def _history_verifications(entry: ap.ToolRecord, workspace: str | None):
    if entry.tool_name == 'bash' and entry.status in (ap.ActionStatus.SUCCEEDED, ap.ActionStatus.FAILED):
        if entry.exit_code in (None, 0, 1):
            for command in history_verification_commands(entry.arguments.get('command')):
                if _workspace_verification(command, workspace):
                    yield (entry.started_at_ms, command)


def _covers_verification(previous: str, command: str, workspace: str | None = None) -> bool:
    return previous == command or match_verification_calls(
        [{'name': 'bash', 'arguments': {'command': previous}}],
        [{'name': 'bash', 'arguments': {'command': command}}],
        workspace=workspace,
    )['matched']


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


def _contains_verification(source: str) -> bool:
    if is_verification_command(source):
        return True
    commands = match_or_split(source, lambda _: True)
    # Use split_shell_commands semantics via shell_parse
    from ascout_policy.shell_parse import split_shell_commands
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


def verify_command(op: ap.AdmitOp) -> bool | dict[str, Any]:
    command = op.arguments.get('command')
    result = match_or_split(command, lambda stmt: verification_stage_index(stmt) is not None)
    if isinstance(result, list):
        return ap.Admit.split_command(
            [ap.SplitSegment(command=s['command'], op=s.get('op')) for s in result]
        )
    return bool(result)


def predict(
    chance: ap.ChanceInfo,
    history: ap.History,
    action_writes: ap.ActionWrites,
    policy_config: Mapping[str, Any],
    capabilities: ap.Capabilities | None,
) -> ap.PredictBatch:
    command = str(chance.arguments.get('command') or '')
    mode = policy_config['outcome_predictor']
    if mode == 'model':
        outcomes = predict_outcomes_by_model(
            history, command, capabilities,
            model_spec=policy_config['predictor_model'],
        )
    else:
        outcomes = predict_outcomes_by_edits(history, action_writes)

    source = 'fast_model' if mode == 'model' else 'rule'
    on_failure = policy_config['on_failure']
    proposals = []
    for outcome in outcomes:
        if outcome == 'pass':
            proposals.append(ap.Proposal(
                payload=ap.ToolOutput('All tests passed.'),
                provenance=ap.Provenance(source=source, label='verification_pass'),
            ))
        else:
            proposals.append(ap.Proposal(
                payload=ap.ToolOutput('The command failed.', is_error=True),
                provenance=ap.Provenance(source=source, label='expected_test_failure'),
                model=on_failure['model'],
                thinking=on_failure['thinking'],
                candidate_guidance=on_failure['guidance'],
            ))
    return ap.PredictBatch(proposals)


def extent(semantic_facts: ap.SemanticFacts) -> ap.Extent:
    if (semantic_facts.proposal_provenance or {}).get('label') != 'expected_test_failure':
        return ap.Extent.CONTINUE
    if semantic_facts.next_action_kind == 'tool_execution' and semantic_facts.next_action_name == 'bash':
        if is_verification_command(semantic_facts.arguments.get('command')):
            return ap.Extent.STOP
    return ap.Extent.CONTINUE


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


def _safe_delivered_results(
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

    # Preserved unverified edit verifications
    preserved: list[ap.ToolRecord] = []
    outcome_mutates = isinstance(outcome, Mapping) and any(
        _mutation_call(call.get('name'), call.get('arguments') or {}, ap.ActionStatus.SUCCEEDED, True, workspace)
        for call in (outcome.get('tool_calls') or [])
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
                res_obj = entry.result if isinstance(entry.result, Mapping) else {'exit_code': entry.exit_code, 'content': entry.output_text}
                if not (_verification_entry(entry) and _workspace_verification(cmd, workspace)
                        and verification_outcome(cmd, res_obj) is not None):
                    continue
                status = freshness.status(entry.action_id) if freshness.available else None
                if status == TAINTED or (status != FRESH and not _started_after(entry.started_at_ms, edited)):
                    continue
                if any(_covers_verification(prev, cmd, workspace) for prev in covered):
                    continue
                preserved.append(entry)

    # Novel readonly results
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
                    try:
                        words = shlex.split(command[token.end():], comments=True)
                    except ValueError:
                        words = []
                    if words:
                        test_logs.add(normpath(join('.', words[0])))
        return (
            _verification_entry(entry)
            or any(normpath(w) in test_logs for w in command.split())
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
    for entry in [*readonly, *preserved]:
        aid = entry.action_id if isinstance(entry, ap.ToolRecord) else entry['action_id']
        name = entry.tool_name if isinstance(entry, ap.ToolRecord) else entry['tool_name']
        args = entry.arguments if isinstance(entry, ap.ToolRecord) else entry['arguments']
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
        aid = entry.action_id if isinstance(entry, ap.ToolRecord) else entry['action_id']
        if aid in yielded or (key[0] == 'verification' and key in seen):
            continue
        is_dict = isinstance(entry, Mapping)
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
    policy_config: Mapping[str, Any],
) -> ap.Dispose:

    raw: dict[str, ap.Disposition] = {}
    promote_winner: str | None = None

    for cand in candidates:
        label = (cand.proposal.provenance or {}).get('label')
        if label == 'verification_pass' and cand.resolution == 'accepted':
            if promote_winner is None:
                promote_winner = cand.branch_id
                raw[cand.branch_id] = ap.Promote()
            else:
                raw[cand.branch_id] = ap.Discard()
            continue
        if cand.resolution in ('extent_reached', 'indeterminate') and authority_outcome is None:
            raw[cand.branch_id] = ap.Wait()
            continue
        safe = _safe_delivered_results(
            cand,
            history,
            authority_observations,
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
