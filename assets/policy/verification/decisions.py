"""Standalone bash verification policy."""
from __future__ import annotations

from collections.abc import Mapping, Sequence
from typing import Any

import ascout_policy as ap
from ascout_policy.readonly_salvage import collect_readonly_salvage
from ascout_policy.shell_split import match_or_split
from ascout_policy.verification import (
    is_verification_command,
    stage_exit_code,
    verification_stage_index,
)
from ascout_policy.verification_predict import predict_outcomes_by_edits, predict_outcomes_by_model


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


def match(
    proposal: ap.ProposalView,
    authority: ap.CandidateFacts,
    candidate: ap.CandidateFacts,
    candidate_results: Sequence[ap.ToolRecord],
    history: ap.History,
    authority_observations: Sequence[ap.ToolRecord],
    authority_suffix: ap.AuthoritySuffix,
    action_reads: ap.ActionReads,
    action_writes: ap.ActionWrites,
    unchanged_overlaps: ap.UnchangedOverlaps,
    workspace: str,
    evidence: Any,
    authority_outcome: Any,
    policy_config: Mapping[str, Any],
) -> ap.Match:
    outcome = (evidence or {}).get('outcome', authority_outcome)
    if outcome is None:
        return ap.Match(ap.MatchVerdict.INDETERMINATE)
    if not isinstance(outcome, Mapping):
        return ap.Match(ap.MatchVerdict.INCOMPATIBLE)

    label = (proposal.provenance or {}).get('label')
    code = stage_exit_code(authority.arguments.get('command'), outcome)
    if label == 'verification_pass' and code == 0:
        return ap.Match(ap.MatchVerdict.COMPATIBLE)

    verdict = (
        ap.MatchVerdict.COMPATIBLE
        if label == 'expected_test_failure' and code is not None and 1 <= code < 126
        else ap.MatchVerdict.INCOMPATIBLE
    )
    salvageable = collect_readonly_salvage(
        candidate_results=candidate_results,
        candidate=candidate,
        history=history,
        authority_observations=authority_observations,
        authority_suffix=authority_suffix,
        action_reads=action_reads,
        action_writes=action_writes,
        unchanged_overlaps=unchanged_overlaps,
        workspace=workspace,
        config=policy_config,
    )
    if salvageable:
        return ap.Match(verdict, details={'salvageable_results': salvageable})
    return ap.Match(verdict)


def dispose(candidates: list[ap.DisposeCandidate]) -> ap.Dispose:
    dispositions: dict[str, ap.Disposition] = {}
    promoted = False
    for cand in candidates:
        label = (cand.proposal.provenance or {}).get('label')
        if label == 'verification_pass' and cand.resolution == 'accepted' and not promoted:
            promoted = True
            dispositions[cand.branch_id] = ap.Promote()
            continue
        details = (cand.match.details if cand.match is not None else None) or {}
        safe = [
            ap.DeliveredResult(
                id=item['id'],
                notification=item['notification'],
                files=tuple(item.get('files', ())),
            )
            for item in (details.get('salvageable_results') or ())
        ]
        dispositions[cand.branch_id] = ap.Salvage(results=safe) if safe else ap.Discard()
    return ap.Dispose(dispositions)
