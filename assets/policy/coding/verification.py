"""Standalone bash verification policy.

Admits verification bash executions (including mid-action deferred forks on
compound commands), always speculates the authority continuation on pass, adds
fast-model read-only fault inspection when failure is predicted or uncertain,
and settles with single-winner Promote or deduplicated read-only Salvage.
"""
from __future__ import annotations

from collections.abc import Mapping, Sequence
import posixpath
import shlex
from typing import Any

import ascout_policy as ap
from ascout_policy._verification_shell import _join_continuations, _module_argv, _shell
from ascout_policy.degradation import should_stop_degraded
from ascout_policy.guards import check_workspace_effect
from ascout_policy.readonly_salvage import collect_readonly_salvage
from ascout_policy.shell_split import split_pipeline_stages, top_level_statements
from ascout_policy.verification import (
    admit_verification,
    has_verification_stage,
    is_workspace_shell_mutation,
    verification_outcome,
    verification_stage_index,
    _unwrap_group,
)
from ascout_policy.verification_matcher import DEFAULT_REGISTRY
from ascout_policy.verification_predict import predict_outcomes_by_model


def admit(op: ap.AdmitOp, workspace: str = '') -> bool | dict[str, Any]:
    return admit_verification(op.arguments.get('command'), workspace=workspace)


def predict(
    chance: ap.ChanceInfo,
    history: ap.History,
    policy_config: Mapping[str, Any],
    capabilities: ap.Capabilities | None,
) -> ap.PredictBatch:
    command = str(chance.arguments.get('command') or '')
    outcomes = predict_outcomes_by_model(
        history,
        command,
        capabilities,
        model_spec=policy_config['predictor_model'],
    )

    proposals = [ap.Proposal(
        payload=ap.ToolOutput('Command exited with status 0 (all tests passed; verbose output omitted).'),
        provenance=ap.Provenance(source='fast_model', label='verification_pass', extra={'authority_command': command}),
        candidate_guidance=(policy_config.get('on_pass') or {}).get('guidance'),
    )]
    if 'fail' in outcomes:
        on_failure = policy_config['on_failure']
        proposals.append(ap.Proposal(
            payload=ap.ToolOutput('The command failed.', is_error=True),
            provenance=ap.Provenance(source='fast_model', label='expected_test_failure'),
            model=on_failure['model'],
            thinking=on_failure['thinking'],
            candidate_guidance=on_failure['guidance'],
        ))
    return ap.PredictBatch(proposals)


def _verification_stages(command, workspace):
    cwd = workspace
    command, _ = _unwrap_group(_join_continuations(command))
    for _, statement in top_level_statements(command) or ():
        if statement.startswith(('cd ', 'cd\t')):
            directory = _shell(statement + ' && true', cwd)
            if not directory:
                break
            cwd = directory.cwd
        elif (index := verification_stage_index(statement)) is not None:
            stage = split_pipeline_stages(statement)[index]
            if parsed := _shell(stage, cwd):
                yield parsed


def _rerun_argv(parsed):
    argv = _module_argv(parsed.argv) or parsed.argv
    if posixpath.basename(argv[0]) in ('pytest', 'py.test'):
        return ('pytest', *argv[1:])
    if posixpath.basename(argv[0]).startswith('python') and argv[1:3] == ('-m', 'pytest'):
        return argv[2:]
    return argv


def _bin_test_targets(parsed):
    argv = _module_argv(parsed.argv)
    script = 1 if posixpath.basename(argv[0]).startswith('python') else 0
    if argv[script:script + 1] in (('bin/test',), ('./bin/test',)):
        return [posixpath.normpath(posixpath.join(parsed.cwd, arg))
                for arg in argv[script + 1:] if not arg.startswith('-')] or [parsed.cwd]
    return None


def _verification_overlaps(source, command, workspace):
    if not isinstance(source, str) or not isinstance(command, str):
        return False
    workspace = workspace or '/'
    if source.strip() == command.strip() or DEFAULT_REGISTRY.overlaps(source, command, workspace):
        return True
    previous = list(_verification_stages(source, workspace))
    for current in _verification_stages(command, workspace):
        for old in previous:
            if old.cwd != current.cwd:
                continue
            if old.argv == current.argv or DEFAULT_REGISTRY.overlaps(
                    shlex.join(_rerun_argv(old)), shlex.join(_rerun_argv(current)), current.cwd):
                return True
            if any(a == b or a.startswith(b.rstrip('/') + '/') or b.startswith(a.rstrip('/') + '/')
                   for a in _bin_test_targets(old) or () for b in _bin_test_targets(current) or ()):
                return True
    return False


def extent(
    progress: ap.Progress,
    result_facts: ap.ResultFacts,
    semantic_facts: ap.SemanticFacts,
) -> ap.Extent:
    completed = list(result_facts.completed_tools)
    provenance = semantic_facts.proposal_provenance or {}
    label = provenance.get('label')
    next_tool = semantic_facts.next_action_name
    next_args = semantic_facts.arguments

    if progress.phase is ap.Phase.TOOL_EXECUTION and label == 'verification_pass' and next_tool == 'bash':
        if _verification_overlaps(provenance.get('authority_command'), next_args.get('command'), semantic_facts.workspace):
            return ap.Extent.STOP

    if progress.phase is ap.Phase.TOOL_EXECUTION and label == 'expected_test_failure':
        if next_tool in ('edit', 'write') or (next_tool == 'bash' and (
            has_verification_stage(next_args.get('command')) or is_workspace_shell_mutation(next_args.get('command'))
        )):
            return ap.Extent.STOP

    if completed and should_stop_degraded(completed, semantic_facts.next_action)[0]:
        return ap.Extent.STOP
    return ap.Extent.CONTINUE


def effect(effect: ap.EffectAction) -> ap.Effect:
    return check_workspace_effect(effect)


def match(
    proposal: ap.ProposalView,
    candidate: ap.CandidateFacts,
    authority: ap.CandidateFacts,
    authority_outcome: Any,
    candidate_results: Sequence[ap.ToolRecord],
    history: ap.History,
    authority_observations: Sequence[ap.ToolRecord],
    action_freshness: ap.ActionFreshness,
    workspace: str,
    policy_config: Mapping[str, Any],
    policy_state: ap.PolicyState,
    action_writes: ap.ActionWrites | None = None,
) -> ap.Match:
    if not isinstance(authority_outcome, Mapping):
        return ap.Match.incompatible({'has_authority_outcome': False})

    code = verification_outcome(authority.arguments.get('command'), authority_outcome, compound=True)
    if proposal.label == 'verification_pass' and code == 0:
        return ap.Match.compatible({'exit_code': 0})

    if code is not None and 1 <= code < 126:
        salvageable = collect_readonly_salvage(
            candidate_results=candidate_results,
            history=history,
            candidate=candidate,
            authority_observations=authority_observations,
            action_freshness=action_freshness,
            workspace=workspace,
            config=policy_config,
            policy_state=policy_state,
            action_writes=action_writes,
        )
        return ap.Match.incompatible({'exit_code': code}, salvageable_results=salvageable)

    return ap.Match.incompatible({'exit_code': code})


def dispose(candidates: list[ap.DisposeCandidate]) -> ap.Dispose:
    promotable = [
        cand for cand in candidates
        if (
            cand.match.verdict is ap.MatchVerdict.COMPATIBLE
            and not cand.yielded
            and cand.candidate.full_acceptance_eligible
            and cand.deferred_promote_eligible
        )
    ]
    if promotable:
        winner = min(promotable, key=lambda c: not c.is_finished)
        return ap.Dispose({
            cand.branch_id: ap.Promote() if cand.branch_id == winner.branch_id else ap.Discard()
            for cand in candidates
        })

    seen: set[str] = set()
    dispositions: dict[str, ap.Disposition] = {}
    for cand in candidates:
        allowed = cand.filter_deferred_salvage(cand.match.salvageable_results)
        kept = [
            res for res in allowed
            if not (res.notification in seen or seen.add(res.notification))
        ]
        dispositions[cand.branch_id] = ap.Salvage(results=kept) if kept else ap.Discard()
    return ap.Dispose(dispositions)
