"""Entry points for verification tool reuse without authority notifications."""
from __future__ import annotations

from collections.abc import Sequence

import ascout_policy as ap

import test_ahead


def select(pending_chances: Sequence[ap.PendingChance]) -> list[str]:
    return [chance.chance_id for chance in sorted(pending_chances, key=lambda chance: chance.assumption_depth)]


def test_ahead_admit(
    history: ap.History, action_writes: ap.ActionWrites, workspace: str, policy_state: ap.PolicyState,
) -> bool:
    return test_ahead.admit(history, action_writes, workspace, policy_state)


def test_ahead_predict(
    history: ap.History, action_writes: ap.ActionWrites, workspace: str, policy_state: ap.PolicyState,
) -> ap.WithState[ap.PredictBatch]:
    return test_ahead.predict(history, action_writes, workspace, policy_state)


def test_ahead_effect(effect: ap.EffectAction) -> ap.Effect:
    return test_ahead.effect(effect)


def test_ahead_extent(
    progress: ap.Progress, result_facts: ap.ResultFacts, semantic_facts: ap.SemanticFacts,
) -> ap.Extent:
    return test_ahead.extent(progress, result_facts, semantic_facts)


def test_ahead_match(
    authority: ap.CandidateFacts,
    authority_suffix: ap.AuthoritySuffix,
    candidate: ap.CandidateFacts,
    candidate_results: Sequence[ap.ToolRecord],
    action_freshness: ap.ActionFreshness,
    workspace: str,
) -> ap.Match:
    return test_ahead.match(authority, authority_suffix, candidate, candidate_results, action_freshness,
                            workspace, (), ())


def test_ahead_dispose(candidates: list[ap.DisposeCandidate]) -> ap.Dispose:
    return test_ahead.dispose(candidates)


def global_dispose(candidates: list[ap.DisposeCandidate]) -> ap.Dispose:
    promoted_chances: set[str] = set()
    dispositions: dict[str, ap.Disposition] = {}
    for candidate in candidates:
        disposition = candidate.local_disposition or ap.Discard()
        if isinstance(disposition, ap.Promote):
            if candidate.chance_id in promoted_chances:
                disposition = ap.Discard()
            else:
                promoted_chances.add(candidate.chance_id)
                disposition = ap.Promote()
        elif isinstance(disposition, ap.Yield):
            disposition = ap.Yield()
        elif isinstance(disposition, ap.Salvage):
            reuses = disposition.reuse_tool_result
            if reuses:
                source_ids = {reuse.source_action_id for reuse in reuses}
                results = [res for res in disposition.results if res.id in source_ids and not res.files]
                disposition = ap.Salvage(results=results, reuse_tool_result=reuses)
            else:
                disposition = ap.Discard()
        dispositions[candidate.branch_id] = disposition
    return ap.Dispose(dispositions)
