"""Standalone bash verification policy.

Admits verification bash executions (including mid-action deferred forks on
compound commands), asks a fast model to predict pass/fail/both, speculates the
authority continuation on predicted pass and/or a fast-model read-only fault
inspection on predicted fail, and settles with single-winner Promote or
deduplicated read-only Salvage.
"""
from __future__ import annotations

from collections.abc import Mapping, Sequence
from typing import Any

import ascout_policy as ap
from ascout_policy.degradation import should_stop_degraded
from ascout_policy.readonly_salvage import collect_readonly_salvage
from ascout_policy.shell_split import top_level_statements
from ascout_policy.verification import (
    admit_verification,
    is_verification_command,
    is_workspace_mutation,
    verification_entry_outcome,
    verification_outcome,
    verification_stage_index,
)
from ascout_policy.verification_predict import predict_outcomes_by_model


def _has_verification_stage(command: Any) -> bool:
    if is_verification_command(command):
        return True
    stmts = top_level_statements(command)
    return any(verification_stage_index(stmt) is not None for _, stmt in stmts or ())


def admit(op: ap.AdmitOp) -> bool | dict[str, Any]:
    return admit_verification(op.arguments.get('command'))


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

    on_failure = policy_config['on_failure']
    proposals = []
    for outcome in outcomes:
        if outcome == 'pass':
            proposals.append(ap.Proposal(
                payload=ap.ToolOutput('All tests passed.'),
                provenance=ap.Provenance(source='fast_model', label='verification_pass'),
            ))
        else:
            proposals.append(ap.Proposal(
                payload=ap.ToolOutput('The command failed.', is_error=True),
                provenance=ap.Provenance(source='fast_model', label='expected_test_failure'),
                model=on_failure['model'],
                thinking=on_failure['thinking'],
                candidate_guidance=on_failure['guidance'],
            ))
    return ap.PredictBatch(proposals)


def extent(
    progress: ap.Progress,
    result_facts: ap.ResultFacts,
    semantic_facts: ap.SemanticFacts,
) -> ap.Extent:
    completed = list(result_facts.completed_tools)
    label = (semantic_facts.proposal_provenance or {}).get('label')
    next_tool = semantic_facts.next_action_name
    next_args = semantic_facts.arguments

    if progress.phase is ap.Phase.TOOL_EXECUTION:
        checks = next_tool == 'bash' and _has_verification_stage(next_args.get('command'))
        if label == 'expected_test_failure':
            if next_tool in ('edit', 'write') or checks:
                return ap.Extent.STOP
        elif checks:
            workspace = semantic_facts.workspace
            last_mut_idx = next(
                (i for i in range(len(completed) - 1, -1, -1) if is_workspace_mutation(completed[i], workspace)),
                None,
            )
            if last_mut_idx is None or any(verification_entry_outcome(e) == 0 for e in completed[last_mut_idx + 1:]):
                return ap.Extent.STOP

    if completed and should_stop_degraded(completed, semantic_facts.next_action)[0]:
        return ap.Extent.STOP
    return ap.Extent.CONTINUE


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
