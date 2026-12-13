"""Standalone bash verification policy."""
from __future__ import annotations

from collections.abc import Mapping, Sequence
from typing import Any

import ascout_policy as ap
from ascout_policy.readonly_salvage import collect_readonly_salvage
from ascout_policy.shell_split import match_or_fork_trigger, top_level_statements
from ascout_policy.verification import verification_outcome, verification_stage_index
from ascout_policy.verification_predict import predict_outcomes_by_edits, predict_outcomes_by_model


def verify_command(op: ap.AdmitOp) -> bool | dict[str, Any]:
    command = op.arguments.get('command')
    result = match_or_fork_trigger(command, lambda stmt: verification_stage_index(stmt) is not None)
    if isinstance(result, ap.ForkTrigger):
        return ap.Admit.deferred(result)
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
        stmts = top_level_statements(semantic_facts.arguments.get('command'))
        if any(verification_stage_index(stmt) is not None for _, stmt in stmts or ()):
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
) -> ap.Match:
    if not isinstance(authority_outcome, Mapping):
        return ap.Match.incompatible()

    code = verification_outcome(authority.arguments.get('command'), authority_outcome, compound=True)
    if proposal.label == 'verification_pass':
        return ap.Match.compatible() if code == 0 else ap.Match.incompatible()

    if proposal.label == 'expected_test_failure' and code is not None and 1 <= code < 126:
        salvageable = collect_readonly_salvage(
            candidate_results=candidate_results,
            history=history,
            candidate=candidate,
            authority_observations=authority_observations,
            action_freshness=action_freshness,
            workspace=workspace,
            config=policy_config,
        )
        return ap.Match.incompatible(salvageable_results=salvageable)

    return ap.Match.incompatible()


def dispose(candidates: list[ap.DisposeCandidate]) -> ap.Dispose:
    dispositions: dict[str, ap.Disposition] = {}
    for cand in candidates:
        if (
            cand.match.verdict == ap.MatchVerdict.COMPATIBLE
            and not cand.yielded
            and cand.candidate.full_acceptance_eligible
        ):
            dispositions[cand.branch_id] = ap.Promote()
        elif cand.match.salvageable_results:
            dispositions[cand.branch_id] = ap.Salvage(results=list(cand.match.salvageable_results))
        else:
            dispositions[cand.branch_id] = ap.Discard()
    return ap.Dispose(dispositions)
