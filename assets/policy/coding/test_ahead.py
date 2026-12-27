"""Pre-run a verification after the preceding turn edits files or runs a check."""
from __future__ import annotations

from collections.abc import Mapping, Sequence
from pathlib import Path
import os
import shlex
import subprocess
from typing import Any

import ascout_policy as ap
from ascout_policy.repo_profile import RepoProfile, detect_python_test_entry
from ascout_policy.repo_test_index import RepoTestIndex
from ascout_policy.verification_matcher import (
    CachedRun, DEFAULT_REGISTRY, PytestAdapter, _join_continuations, uses_declarative_report,
    declarative_report_overlaps, registry_with_runner_specs,
)

from ascout_policy.guards import check_workspace_effect, is_workspace_write, last_turn_authority_tools, record_wrote_workspace
from ascout_policy.info_match import is_readonly_action
from ascout_policy.readonly_salvage import truncate_text
from ascout_policy.shell_parse import entry_output, iter_shell_tokens, may_expose_environment
from ascout_policy.verification import (
    _mutating_git_command,
    contains_verification,
    covers_verification,
    covers_verification_statement,
    is_non_mutating_verification,
    is_verification_call,
    is_verification_entry,
    match_verification_calls,
    tool_succeeded,
    verification_entry_outcome,
    verification_outcome,
    verification_output_covers,
    verification_pipe_filter,
    verification_ran_all_commands,
    verification_remainder,
    verification_tail,
)

_PYTEST = PytestAdapter()
_INDEX_CACHE: dict[str, RepoTestIndex] = {}
_FRESH_VERIFICATION = 'Reference\nFresh speculative verification on current unmodified workspace'


def _prediction_candidates(history: ap.History, changed: Sequence[str], workspace: str,
                           *, full: bool = False) -> tuple[list[str], list[str]]:
    if not workspace or not changed:
        return [], []
    root = Path(workspace).resolve()
    key = str(root)
    index = _INDEX_CACHE.get(key)
    if index is None:
        nearby = []
        for change in (() if full else changed):
            path = root / change
            if path.suffix != '.py' or not path.is_relative_to(root) or '..' in path.parts:
                continue
            if path.name.startswith('test_') or path.name.endswith('_test.py'):
                paths = (path,)
            else:
                parent = path.parent
                paths = (directory / name for directory in (parent, parent / 'tests', parent.parent / 'tests')
                         if directory.is_relative_to(root)
                         for name in (f'test_{path.stem}.py', f'{path.stem}_test.py'))
            for test in paths:
                if test.is_file() and test.resolve() == test:
                    nearby.append(test.relative_to(root).as_posix())
        if nearby:
            matches = list(dict.fromkeys(nearby))
            return matches, sorted(matches)
        try:
            index = RepoProfile.load(workspace).index
        except (OSError, ValueError, RuntimeError, subprocess.CalledProcessError):
            try:
                index = RepoTestIndex.build(workspace)
            except (OSError, ValueError, RuntimeError):
                return [], []
        if os.path.isdir(workspace):
            _INDEX_CACHE[key] = index
    index.update(changed_paths=changed)
    ranked = index.affected_tests(changed)
    tests = index.test_files
    recent = {}
    for entry in reversed(history):
        if entry.source_branch_id is not None:
            continue
        if entry.tool_name in ('read', 'grep', 'edit'):
            paths = [entry.arguments.get('path')]
        elif entry.tool_name == 'bash':
            try:
                lexer = shlex.shlex(str(entry.arguments.get('command') or ''), posix=True, punctuation_chars=True)
                lexer.whitespace_split = True
                words = list(lexer)
            except ValueError:
                continue
            paths = words if any(Path(word).name in ('pytest', 'py.test') for word in words) else []
        else:
            continue
        for path in paths:
            if isinstance(path, str):
                file = root / path.partition('::')[0]
                if file.is_relative_to(root) and (relative := file.relative_to(root).as_posix()) in tests:
                    recent.setdefault(relative, len(recent))
    return [item.path for item in sorted(ranked, key=lambda item: (
        item.reason != 'changed_test', recent.get(item.path, len(recent)),
    ))], sorted(tests)


def _bounded_test_suite(root: Path, leaf: str) -> str | None:
    path = Path(leaf)
    if not (root / path).is_file():
        return None
    # Probe at most the two enclosing functional directories, never a top-level package.
    parents = [parent for parent in path.parents if len(parent.parts) >= 2 and parent.name != 'tests'][:2]
    scanned = 0
    widest = None
    for parent in parents:
        count = 0
        pending = [root / parent]
        try:
            while pending and count <= 30:
                with os.scandir(pending.pop()) as entries:
                    for entry in entries:
                        scanned += 1
                        if scanned > 4096 or 'benchmark' in entry.name.lower() or entry.is_symlink():
                            raise ValueError
                        if entry.name.startswith('.') or entry.name == '__pycache__':
                            continue
                        if entry.is_dir(follow_symlinks=False):
                            pending.append(entry.path)
                        elif entry.name.endswith('.py') and (entry.name.startswith('test_') or entry.name.endswith('_test.py')):
                            count += 1
                            if count > 30:
                                break
        except (OSError, ValueError):
            break
        if count > 30:
            break
        if count >= 2:
            widest = parent.as_posix()
    return widest


def _completed_tool_actions(candidate_results: Sequence[ap.ToolRecord]) -> list[ap.ToolRecord]:
    return [entry for entry in candidate_results if entry.tool_name is not None]


def _verification_command(entry: ap.ToolRecord | Mapping[str, Any] | None) -> str | None:
    if entry is None:
        return None
    name = entry.get('name') or entry.get('tool_name') if isinstance(entry, Mapping) else entry.tool_name
    args = entry.get('arguments') if isinstance(entry, Mapping) else entry.arguments
    return str(args.get('command') or '') if is_verification_call(name, args) else None


def _candidate_verification(
    actions: Sequence[ap.ToolRecord],
    active_tools: Sequence[Mapping[str, Any]],
) -> tuple[ap.ToolRecord | None, str, Mapping[str, Any]] | None:
    if len(actions) == 1:
        action = actions[0]
        cmd = _verification_command(action)
        code = verification_entry_outcome(action)
        if cmd is None or code is None or not verification_ran_all_commands(cmd, code == 0):
            return None
        return action, cmd, action.arguments
    if not actions:
        for tool in active_tools:
            if (cmd := _verification_command(tool)) is not None:
                return None, cmd, tool.get('arguments') or {}
    return None


def _same_shell_context(source: Mapping[str, Any], target: Mapping[str, Any]) -> bool:
    return (not (source.get('run_in_background') or target.get('run_in_background'))
            and all(source.get(key) == target.get(key) for key in ('workdir', 'cwd', 'sandbox_permissions')))


def _check_premise(
    actions: Sequence[ap.ToolRecord],
    authority_suffix: ap.AuthoritySuffix,
    action_freshness: ap.ActionFreshness,
    workspace: str,
) -> str:
    """Return 'unmodified', 'disjoint', or 'conflict'."""
    if (
        actions
        and action_freshness.available
        and any(
            action_freshness.is_tainted(a.action_id) or action_freshness.has_waw_conflict(a.action_id)
            for a in actions
        )
    ):
        return 'conflict'
    if not record_wrote_workspace(authority_suffix.action_writes, workspace):
        return 'unmodified'
    if (
        actions
        and action_freshness.available
        and all(
            action_freshness.is_fresh(a.action_id) and not action_freshness.has_waw_conflict(a.action_id)
            for a in actions
        )
    ):
        return 'disjoint'
    return 'conflict'


def _no_write_intent(
    tool: str | None, args: Mapping[str, Any] | None, references: set[str] | frozenset[str] = frozenset(),
) -> bool:
    if tool in ('read', 'grep', 'glob') or is_readonly_action(tool, args):
        return True
    command = args.get('command') if tool == 'bash' and isinstance(args, Mapping) else None
    return isinstance(command, str) and (command in references or is_non_mutating_verification(command))


def _fresh_verification_summary(
    action: ap.ToolRecord,
    command: str,
    candidate: ap.CandidateFacts,
    observations: Sequence[ap.ToolRecord],
    workspace: str,
) -> ap.DeliveredResult | None:
    code = verification_entry_outcome(action)
    if (
        code is None
        or action.action_id in candidate.yielded_action_ids
        or action.action_id in candidate.reused_source_actions
        or may_expose_environment(command)
        or not is_non_mutating_verification(command)
    ):
        return None

    # Only compare prior handoffs from this workspace state. The observation
    # carries the check's execution time, not the later delivery time.
    last_write = max((entry.timestamp_ms for entry in observations
                      if not entry.source_branch_id and entry.tool_name
                      and not _no_write_intent(entry.tool_name, entry.arguments)), default=0)
    for entry in observations:
        if (entry.source_branch_id and (entry.notification or '').startswith(_FRESH_VERIFICATION)
                and (entry.started_at_ms or entry.timestamp_ms) >= last_write
                and (previous := _verification_command(entry)) is not None
                and verification_entry_outcome(entry) == code
                and covers_verification(previous, command, workspace)
                and covers_verification(command, previous, workspace)):
            return None

    limit = 1500 if code == 0 else 3500
    header = f'{_FRESH_VERIFICATION}\nCommand: {truncate_text(command, 500)}\nExit code: {code}\n'
    output = entry_output(action).rstrip()
    budget = limit - len(header)
    if code == 0:
        output = '\n'.join(output.splitlines()[-20:])[-budget:]
    else:
        output = truncate_text(output, budget)
    return ap.DeliveredResult(id=action.action_id, notification=header + output, files=())


def _edit_epoch(history: ap.History, action_writes: ap.ActionWrites, workspace: str) -> tuple[str, list[str]]:
    writes_by_action = {w.action_id: w for w in reversed(action_writes.by_action)}
    epoch_id = 'none'
    checks: dict[str, None] = {}
    for entry in reversed(history):
        if entry.source_branch_id is not None or not entry.tool_name:
            continue
        cmd = str(entry.arguments.get('command') or '') if entry.tool_name == 'bash' else ''
        if cmd and _mutating_git_command(cmd):
            continue
        if record_wrote_workspace(writes_by_action.get(entry.action_id), workspace):
            epoch_id = entry.action_id or 'none'
            break
        if cmd and (is_verification_entry(entry) or contains_verification(cmd)):
            checks[verification_tail(cmd) or cmd] = None
    return epoch_id, list(reversed(checks))


def admit(
    history: ap.History, action_writes: ap.ActionWrites, workspace: str = '',
    policy_state: ap.PolicyState | None = None,
) -> bool:
    last_turn = list(last_turn_authority_tools(history))
    writes_by_action = {w.action_id: w for w in reversed(action_writes.by_action)}
    if any(entry.tool_name == 'bash' and _mutating_git_command(entry.arguments.get('command'))
           for entry in last_turn):
        return False
    if not any(
        record_wrote_workspace(writes_by_action.get(entry.action_id), workspace) or is_verification_entry(entry)
        or (entry.tool_name == 'bash' and contains_verification(str(entry.arguments.get('command') or '')))
        for entry in last_turn
    ):
        return False
    return True


def predict(
    history: ap.History, action_writes: ap.ActionWrites, workspace: str, policy_state: ap.PolicyState,
) -> ap.WithState[ap.PredictBatch | ap.Abstain]:
    epoch_id, already_ran = _edit_epoch(history, action_writes, workspace)
    prior_count = ((policy_state.get('test_ahead_epoch_count') or 0)
                   if policy_state.get('test_ahead_epoch_edit_id') == epoch_id else 0)
    if not already_ran:
        guidance = (
            'If verification is next, emit one bash call with no extra text. Run the targeted '
            'test file or test module covering the edited code directly, without piping or '
            "redirecting, using the repository's own test runner (e.g. pytest -q -p no:cacheprovider "
            'or python tests/runtests.py). Do not edit '
            'or run other commands. If verification is not next, stop without a tool call.'
        )
    else:
        checks = '\n'.join(f'- {truncate_text(cmd, 180)}' for cmd in already_ran)
        guidance = (
            'Already executed on this exact unchanged workspace (do NOT repeat these):\n'
            f'{checks}\n'
            'If broader verification is likely next, use the repository\'s own test runner to run the '
            'immediate parent test subpackage or sibling test files (one level up, e.g. `astropy/nddata` '
            'or `tests/config tests/lint` — NEVER the top-level package like `astropy` or `tests/`). '
            'Emit one bash call running it directly without piping or redirecting. '
            'Do not edit or repeat any check listed above. Otherwise stop immediately without a tool call.'
        )
    prior_targets = list(policy_state.get('test_ahead_epoch_targets', ())) if prior_count else []
    changed = [path for record in action_writes.by_action if record_wrote_workspace(record, workspace)
               for path in record.published_paths]
    ranked, tests = _prediction_candidates(history, changed, workspace)
    entry = detect_python_test_entry(workspace) if ranked else None

    def label(path):
        if not entry:
            return path
        target = Path(path)
        if target.is_absolute() or not target.is_relative_to('tests'):
            return None
        parts = target.relative_to('tests').with_suffix('').parts if target != Path('tests') else ()
        return '.'.join(parts) if parts and all(part.isidentifier() for part in parts) else None

    def command_for(group, *, verbose):
        if entry:
            return shlex.join(('python', entry, *(label(p) for p in group), *(('-v', '2') if verbose else ())))
        return 'python -m pytest ' + ('-v -p no:cacheprovider ' if verbose else '') + shlex.join(group)

    def eligible(path):
        return (label(path) is not None and 'benchmark' not in path.lower()
                and not any(Path(path).is_relative_to(previous) for previous in prior_targets)
                and not any(covers_verification(cmd, command_for([path], verbose=False), workspace)
                            for cmd in already_ran))

    targets = [path for path in ranked if eligible(path)][:1]
    groups = [targets] if targets else []
    if targets:
        leaf = targets[0]
        leaf_dir = Path(leaf).parent
        wider = _bounded_test_suite(Path(workspace), leaf)
        if wider and eligible(wider) and not any(Path(previous).is_relative_to(wider) for previous in prior_targets):
            groups.append([wider])
        else:
            # A flat tests directory cannot be used as a functional subpackage.
            # Load the graph on demand only for this layout, not on a nested miss.
            if (len(ranked) < 3 and leaf_dir.name == 'tests' and len(leaf_dir.parts) <= 2
                    and (Path(workspace) / leaf).is_file()):
                ranked, tests = _prediction_candidates(history, changed, workspace, full=True)
            related = [path for path in ranked if path != leaf and eligible(path)][:4]
            if len(related) >= 2:
                groups.append(related)
    targets = [path for group in groups for path in group]
    proposals = [ap.Proposal(
        payload={'kind': 'predicted_tool_calls', 'tool_calls': [{'name': 'bash', 'arguments': {
            'command': command_for(group, verbose=True),
        }}]},
        provenance=ap.Provenance(source='rule', label='test_ahead'),
    ) for group in groups]
    if not prior_count and tests:
        guidance += ('\nOnly supplement dynamic or integration checks. Do not repeat dispatched tests: '
                     + ', '.join(targets) + '\nRepository test files:\n' + '\n'.join(tests))
    elif 1 <= prior_count <= 2 and already_ran and targets:
        guidance += '\nDo not repeat the standalone checks already dispatched: ' + ', '.join(targets) + '.'
    if not prior_count or (1 <= prior_count <= 2 and already_ran) or not (already_ran or prior_targets or targets):
        proposals.append(ap.Proposal(provenance=ap.Provenance(source='rule', label='test_ahead'),
                                     candidate_guidance=guidance))
    patch = {'test_ahead_epoch_edit_id': epoch_id, 'test_ahead_epoch_count': prior_count + 1}
    if prior_targets or targets:
        patch['test_ahead_epoch_targets'] = [*prior_targets, *targets]
    result = ap.PredictBatch(proposals) if proposals else ap.Abstain(
        'No new verification proposal for this edit epoch.')
    return ap.WithState(result, patch)


def effect(effect: ap.EffectAction) -> ap.Effect:
    if effect.tool in ('edit', 'write'):
        return ap.Effect.deny('test_ahead_readonly_verification')
    if effect.tool == 'bash':
        command = effect.arguments.get('command')
        if _mutating_git_command(command):
            return ap.Effect.deny('test_ahead_readonly_verification')
        if isinstance(command, str) and any(
            token['operator'] in ('|', '<', '>', '2>&1') for token in iter_shell_tokens(command)
        ):
            return ap.Effect.deny(
                'test_ahead_must_run_unfiltered: run one verification command directly without pipes or redirects '
                'so output can be reused'
            )
        if not is_verification_call('bash', effect.arguments):
            return ap.Effect.deny('test_ahead_verification_only')
    return check_workspace_effect(effect)


def extent(
    progress: ap.Progress,
    result_facts: ap.ResultFacts,
    semantic_facts: ap.SemanticFacts,
) -> ap.Extent:
    if result_facts.completed_tools:
        return ap.Extent.STOP
    if progress.phase is ap.Phase.TOOL_EXECUTION:
        if not is_verification_call(semantic_facts.next_action_name, semantic_facts.arguments):
            return ap.Extent.STOP
    return ap.Extent.CONTINUE


def _registry_match(candidate, actions, calls, claimed, premise, workspace):
    if not candidate.tool_reuse_eligible:
        return None
    specs = RepoProfile.cached_runner_specs(workspace)
    registry, installed = registry_with_runner_specs(specs, workspace) if specs else (DEFAULT_REGISTRY, ())

    def installed_command(command, *, source=False):
        return isinstance(command, str) and any(adapter.accepts(command, workspace, source=source) for adapter in installed)

    records = [(item, None) for item in actions] if all(
        _no_write_intent(item.tool_name, item.arguments)
        or (item.tool_name == 'bash' and installed_command(item.arguments.get('command'), source=True))
        for item in actions
    ) else []
    # Authority observations can inform summaries but are not live tool-reuse sources.
    if premise == 'unmodified':
        records.extend((ap.ToolRecord._from_raw(item), item['branch_id'])
                       for item in (*candidate.sibling_reusable_tools,
                                    *(getattr(candidate, 'session_reusable_tools', ()) or ()))
                       if isinstance(item.get('branch_id'), str) and item['branch_id'].strip())
    sources = []
    seen = set()
    for item, branch in records:
        identity = (branch or candidate.branch.branch_id, item.action_id)
        if identity in seen:
            continue
        source = _verification_command(item)
        if source and is_non_mutating_verification(source):
            code = verification_entry_outcome(item)
        elif (item.tool_name == 'bash' and item.status in (ap.ActionStatus.SUCCEEDED, ap.ActionStatus.FAILED)
              and installed_command(source := item.arguments.get('command'), source=True)):
            code = verification_outcome(source, item.result if isinstance(item.result, Mapping) and item.result
                                        else {'exit_code': item.exit_code})
        else:
            continue
        if not item.action_id.strip() or '|' in source or code is None:
            continue
        result = item.result if isinstance(item.result, Mapping) else {}
        is_error = result.get('is_error', item.is_error)
        if ((type(is_error) is bool and is_error != (code != 0))
                or any(isinstance(fields, Mapping) and fields.get('truncated')
                       for fields in (result, result.get('details'), result.get('payload')))):
            continue
        # Local records expose both a capped summary and the original content.
        output = entry_output(result) if 'content' in result else entry_output(item)
        if code:
            output = output.removesuffix(f'\n\nCommand exited with code {code}')
        seen.add(identity)
        sources.append((CachedRun(source, output, code), ap.ToolReuseSource(item.action_id, branch), item.arguments))
    for call in calls:
        target = call.get('id')
        args = call.get('arguments') or {}
        command = args.get('command') if (call.get('name') or call.get('tool_name')) == 'bash' else None
        if (not isinstance(target, str) or not target.strip() or target in claimed
                or not isinstance(command, str) or not command.strip()
                or ('|' in command and '2>&1 |' not in command and 'pytest' not in command
                    and not uses_declarative_report(command, workspace) and not installed_command(command))):
            continue
        selected = [(run, ref) for run, ref, source_args in sources if _same_shell_context(source_args, args)]
        if not selected:
            continue
        runs, refs = zip(*selected)
        command = _join_continuations(command)
        plan = registry.match(runs, command, workspace, require_unmodified_prefix=(
            not is_non_mutating_verification(command) and not installed_command(command)))
        if plan is None or plan.category == 'legacy exact' or not plan.used_indices:
            continue
        refs = tuple(refs[i] for i in plan.used_indices)
        args = {'target_action_id': target, 'arguments': {'command': plan.command}, 'output_position': 'pipe'}
        reuse = (ap.ToolReuse(source_action_id=refs[0].action_id, **args)
                 if len(refs) == 1 and refs[0].branch_id is None else ap.ToolReuse(sources=refs, **args))
        return ap.Match.incompatible({'premise': premise, 'command_matched': True,
                                      'partial_reuse': plan.partial_reuse}, reusable_tools=[reuse])
    return None


def match(
    authority: ap.CandidateFacts,
    authority_suffix: ap.AuthoritySuffix,
    candidate: ap.CandidateFacts,
    candidate_results: Sequence[ap.ToolRecord],
    action_freshness: ap.ActionFreshness,
    workspace: str,
    history: ap.History,
    authority_observations: Sequence[ap.ToolRecord],
) -> ap.Match:
    _ = history  # Requests authority_observations from context.rs.
    actions = _completed_tool_actions(candidate_results)
    cand = _candidate_verification(actions, candidate.active_tools)
    premise = _check_premise(actions, authority_suffix, action_freshness, workspace)
    calls = authority.tool_calls
    latest = None
    if candidate.yielded and not candidate.tool_reuse_eligible:
        # Outside a live reuse boundary, the authority facts may still describe the fork.
        latest = next((entry for entry in reversed(authority_suffix.completed_actions)
                       if entry.kind == 'model_inference' and isinstance(entry.result, Mapping)), None)
        if latest is not None:
            calls = tuple(latest.result.get('tool_calls') or ())

    authority_tools = (*calls, *authority.active_tools)
    pending_authority = latest is None and authority.status is None and authority.result is None
    if premise == 'conflict' or any(
        (call.get('name') or call.get('tool_name')) in ('edit', 'write')
        and is_workspace_write((call.get('arguments') or {}).get('path'), workspace)
        for call in authority_tools
    ):
        return ap.Match.incompatible({'premise': premise})
    if not calls and not pending_authority:
        return ap.Match.incompatible({'premise': premise})

    claimed = set(authority.claimed_targets)
    if cand is None:
        if registry_match := _registry_match(candidate, actions, calls, claimed, premise, workspace):
            return registry_match
        details = {'has_candidate_verification': False}
        if (
            premise == 'unmodified'
            and candidate.branch.status != ap.BranchStatusKind.FINISHED
            and not actions and not candidate.active_tools
            # Before the candidate's own model result, tool_calls can come from the authority's evidence.
            and (candidate.status is None or (
                candidate.status is ap.ActionStatus.SUCCEEDED and candidate.tool_calls
                and all(_verification_command(call) is not None for call in candidate.tool_calls)
            ))
        ):
            details.update(premise=premise, await_next=True)
        return ap.Match.incompatible(details)
    action, cand_cmd, source_args = cand
    structured_source = uses_declarative_report(cand_cmd, workspace)

    source = {'name': 'bash', 'arguments': {'command': cand_cmd}}
    matching_calls = [
        (call['id'], auth_cmd)
        for call in calls
        if not structured_source and isinstance(call.get('id'), str) and call['id'] not in claimed
        and is_non_mutating_verification(auth_cmd := _verification_command(call))
        and not uses_declarative_report(auth_cmd, workspace)
        and match_verification_calls([source], [call], workspace=workspace)['matched']
    ]
    target_id = next((action_id for action_id, auth_cmd in matching_calls
                      if verification_output_covers(cand_cmd, auth_cmd)
                      and (action is not None or covers_verification(auth_cmd, cand_cmd, workspace))), None)
    remainder = {}

    if target_id is None and candidate.tool_reuse_eligible and (action is None or action.action_id.strip()):
        exit_code = verification_entry_outcome(action) if action is not None else None
        succeeded = action is None or (tool_succeeded(action) and exit_code == 0)
        bash_calls = [call for call in calls if isinstance(call.get('id'), str) and call['id'].strip()
                      and call['id'] not in claimed and (call.get('name') or call.get('tool_name')) == 'bash']
        for call in bash_calls:
            args = call.get('arguments') or {}
            if structured_source or (isinstance(cmd := args.get('command'), str) and uses_declarative_report(cmd, workspace)):
                continue
            if action is None and not _same_shell_context(source_args, args):
                continue
            if split := verification_remainder(cand_cmd, args.get('command'), workspace,
                                               succeeded=action is not None and succeeded):
                target_id = call['id']
                rest, position = split
                remainder = {'arguments': {'command': rest}, 'output_position': position}
                break
        if target_id is None:
            result = action.result if action is not None and isinstance(action.result, Mapping) else {}
            truncated = any(isinstance(fields, Mapping) and fields.get('truncated')
                            for fields in (result, result.get('details'), result.get('payload')))
            # Before completion only match the command shape; recheck the actual output before reuse.
            output = entry_output(action) if action is not None else ''
            for call in bash_calls:
                args = call.get('arguments') or {}
                if (structured_source or not _same_shell_context(source_args, args)
                        or (isinstance(cmd := args.get('command'), str) and uses_declarative_report(cmd, workspace))):
                    continue
                if filter_cmd := verification_pipe_filter(
                    cand_cmd, args.get('command'), workspace, output_text=output, truncated=truncated,
                    exit_code=exit_code, succeeded=succeeded,
                ):
                    target_id = call['id']
                    remainder = {'arguments': {'command': filter_cmd}, 'output_position': 'pipe'}
                    break
    if target_id is None and action is None and candidate.tool_reuse_eligible:
        for call in bash_calls:
            args = call.get('arguments') or {}
            command = args.get('command')
            if (isinstance(command, str) and _same_shell_context(source_args, args)
                    and (_PYTEST.overlaps(cand_cmd, command, workspace)
                         or declarative_report_overlaps(cand_cmd, command, workspace))):
                return ap.Match.incompatible({
                    'premise': premise, 'command_matched': True,
                    'verification_running': True, 'target_action_id': call['id'],
                })
    if target_id is None:
        if registry_match := _registry_match(candidate, actions, calls, claimed, premise, workspace):
            return registry_match
    details = {'premise': premise, 'command_matched': target_id is not None}
    if target_id is not None:
        if (
            not remainder
            and premise == 'unmodified'
            and len(calls) == 1
            and not candidate.yielded
            and candidate.full_acceptance_eligible
        ):
            return ap.Match.compatible(details)
        if action is None and candidate.tool_reuse_eligible:
            return ap.Match.incompatible({
                **details, 'verification_running': True, 'target_action_id': target_id,
            })
        if action is not None and candidate.tool_reuse_eligible:
            return ap.Match.incompatible(
                {**details, 'partial_reuse': bool(remainder and contains_verification(remainder['arguments']['command']))},
                reusable_tools=[ap.ToolReuse(source_action_id=action.action_id, target_action_id=target_id,
                                             **remainder)],
            )

    if not calls:
        # An absent outcome is not a text-only turn.
        return ap.Match.incompatible({**details, 'await_next': True})

    references = {
        command for call in calls
        if call.get('id') not in claimed
        and (call.get('name') or call.get('tool_name')) == 'bash'
        and isinstance(command := (call.get('arguments') or {}).get('command'), str)
        and covers_verification_statement(cand_cmd, command, workspace, require_non_mutating=True)
    }
    # Unknown calls may still write. Wait for observed writes before handing off text.
    if action is None or not (matching_calls or references) or not all(
        _no_write_intent(call.get('name') or call.get('tool_name'), call.get('arguments'), references)
        for call in authority_tools
    ):
        return ap.Match.incompatible({**details, 'await_next': premise == 'unmodified'})
    summary = _fresh_verification_summary(action, cand_cmd, candidate, authority_observations, workspace)
    if summary is not None:
        return ap.Match.incompatible({**details, 'fresh_verification': True}, salvageable_results=[summary])
    return ap.Match.incompatible(details)


def dispose(candidates: list[ap.DisposeCandidate]) -> ap.Dispose:
    promotable = [
        cand for cand in candidates
        if (
            cand.match.verdict is ap.MatchVerdict.COMPATIBLE
            and not cand.yielded
            and cand.candidate.full_acceptance_eligible
        )
    ]
    if promotable:
        winner = min(promotable, key=lambda c: not c.is_finished)
        return ap.Dispose({
            cand.branch_id: ap.Promote() if cand.branch_id == winner.branch_id else ap.Discard()
            for cand in candidates
        })

    dispositions: dict[str, ap.Disposition] = {}
    claimed_targets: set[str] = set()
    seen_notes: set[str] = set()
    waits = {}
    for cand in candidates:
        details = cand.match.details
        if (not cand.is_finished and isinstance(details, Mapping) and details.get('verification_running')
                and isinstance(target := details.get('target_action_id'), str)):
            waits[cand.branch_id] = target
    waiting_targets = set(waits.values())

    def partial(cand):
        return isinstance(cand.match.details, Mapping) and cand.match.details.get('partial_reuse') is True

    # Full results take priority regardless of cohort order. A partial result
    # can enter the session pool without consuming a target a running test may cover.
    for cand in sorted(candidates, key=partial):
        if not (cand.candidate.tool_reuse_eligible and cand.match.reusable_tools):
            continue
        unclaimed = [reuse for reuse in cand.match.reusable_tools if reuse.target_action_id not in claimed_targets]
        reuses = [reuse for reuse in unclaimed if not partial(cand) or reuse.target_action_id not in waiting_targets]
        if not reuses:
            if unclaimed:
                dispositions[cand.branch_id] = ap.Yield()
            continue
        source_ids = {
            source_id
            for reuse in reuses
            for source_id in (
                ([reuse.source_action_id] if reuse.source_action_id is not None else [])
                + [src.action_id for src in (reuse.sources or ())
                   if src.branch_id in (None, cand.branch_id)]
            )
        }
        results = [res for res in cand.match.salvageable_results if res.id in source_ids]
        claimed_targets.update(reuse.target_action_id for reuse in reuses)
        dispositions[cand.branch_id] = ap.Salvage(results=results, reuse_tool_result=reuses)

    for cand in candidates:
        if cand.branch_id in dispositions:
            continue
        if cand.match.reusable_tools:
            # A reuse-only result must not turn into a text handoff if its target was claimed.
            dispositions[cand.branch_id] = ap.Discard()
            continue
        details = cand.match.details if isinstance(cand.match.details, Mapping) else {}
        safe = [
            res for res in cand.match.salvageable_results
            if not (res.notification in seen_notes or seen_notes.add(res.notification))
        ]
        wait_target = waits.get(cand.branch_id)
        if wait_target is not None and wait_target not in claimed_targets:
            claimed_targets.add(wait_target)
            dispositions[cand.branch_id] = ap.Wait()
        elif safe:
            dispositions[cand.branch_id] = (
                ap.Salvage(results=safe) if cand.is_finished or details.get('fresh_verification')
                else ap.Yield(results=safe)
            )
        elif details.get('await_next') and (not cand.is_finished or details.get('has_candidate_verification') is not False):
            dispositions[cand.branch_id] = ap.Yield()
        else:
            dispositions[cand.branch_id] = ap.Discard()

    return ap.Dispose(dispositions)
