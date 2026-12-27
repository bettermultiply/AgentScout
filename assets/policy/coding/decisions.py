"""Entry points and global disposition for the combined coding policy."""
from __future__ import annotations

from collections.abc import Mapping, Sequence
from typing import Any

import ascout_policy as ap
from ascout_policy.readonly_salvage import ReadonlySalvageBatch

import baseline_verification
import model_explore
import test_ahead
import verification


def select(
    pending_chances: Sequence[ap.PendingChance],
    scheduling: ap.SchedulingView,
    policy_config: Mapping[str, Any],
) -> list[str]:
    # Select receives the rule on pending chances, but only proposal provenance on active branches.
    remaining = policy_config.get('max_active_model_explore', 2) - sum(
        (branch.proposal_provenance or {}).get('label') == 'model_explore'
        for branch in scheduling.active_branches
    )
    selected = []
    # Preserve the built-in shallowest-first order; the runtime applies the global cap.
    for chance in sorted(pending_chances, key=lambda chance: chance.assumption_depth):
        if chance.rule_name == 'model_explore':
            if remaining <= 0:
                continue
            remaining -= 1
        selected.append(chance.chance_id)
    return selected


def baseline_admit(
    user_task: ap.UserTask,
    policy_state: ap.PolicyState,
    history: ap.History,
    action_writes: ap.ActionWrites,
    workspace: str,
) -> bool:
    return baseline_verification.admit(user_task, policy_state, history, action_writes, workspace)


def baseline_predict(
    user_task: ap.UserTask,
    policy_state: ap.PolicyState,
    history: ap.History,
    action_writes: ap.ActionWrites,
    workspace: str,
) -> ap.WithState[ap.PredictBatch]:
    return baseline_verification.predict(user_task, policy_state, history, action_writes, workspace)


def baseline_effect(effect: ap.EffectAction) -> ap.Effect:
    return baseline_verification.effect(effect)


def baseline_extent(
    progress: ap.Progress,
    result_facts: ap.ResultFacts,
    semantic_facts: ap.SemanticFacts,
) -> ap.Extent:
    return baseline_verification.extent(progress, result_facts, semantic_facts)


def baseline_match(
    candidate_results: Sequence[ap.ToolRecord], action_writes: ap.ActionWrites, workspace: str,
) -> ap.Match:
    return baseline_verification.match(candidate_results, action_writes, workspace)


def baseline_dispose(candidates: list[ap.DisposeCandidate]) -> ap.Dispose:
    return baseline_verification.dispose(candidates)


def model_explore_admit(
    history: ap.History,
    action_writes: ap.ActionWrites,
    workspace: str,
    policy_config: Mapping[str, Any],
) -> bool:
    return model_explore.admit(history, action_writes, workspace, policy_config)


def model_explore_extent(
    result_facts: ap.ResultFacts,
    semantic_facts: ap.SemanticFacts,
    action_writes: ap.ActionWrites,
    branch: ap.BranchView,
    parent_policy_state: ap.PolicyState,
) -> ap.Extent:
    return model_explore.extent(result_facts, semantic_facts, action_writes, branch, parent_policy_state)


def model_explore_effect(effect: ap.EffectAction) -> ap.Effect:
    return model_explore.effect(effect)


def model_explore_match(
    candidate: ap.CandidateFacts,
    candidate_results: Sequence[ap.ToolRecord],
    history: ap.History,
    authority_observations: Sequence[ap.ToolRecord],
    action_freshness: ap.ActionFreshness,
    workspace: str,
    policy_config: Mapping[str, Any],
    policy_state: ap.PolicyState,
    authority_suffix: ap.AuthoritySuffix | None = None,
    action_writes: ap.ActionWrites | None = None,
    authority: ap.CandidateFacts | None = None,
) -> ap.Match:
    authority_suffix = authority_suffix or ap.AuthoritySuffix._from_raw({})
    action_writes = action_writes or ap.ActionWrites()
    authority = authority or candidate
    return model_explore.match(
        candidate, candidate_results, history, authority_observations,
        action_freshness, workspace, policy_config, policy_state,
        authority_suffix, action_writes, authority,
    )


def model_explore_dispose(
    candidates: list[ap.DisposeCandidate], workspace: str, policy_config: Mapping[str, Any],
    policy_state: ap.PolicyState | None = None,
    user_task: ap.UserTask = ap.UserTask(()),
) -> ap.WithState[ap.Dispose]:
    return model_explore.dispose(candidates, workspace, policy_config, policy_state, user_task)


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
    progress: ap.Progress,
    result_facts: ap.ResultFacts,
    semantic_facts: ap.SemanticFacts,
) -> ap.Extent:
    return test_ahead.extent(progress, result_facts, semantic_facts)


def test_ahead_match(
    authority: ap.CandidateFacts,
    authority_suffix: ap.AuthoritySuffix,
    candidate: ap.CandidateFacts,
    candidate_results: Sequence[ap.ToolRecord],
    action_freshness: ap.ActionFreshness,
    workspace: str,
    history: ap.History,
    authority_observations: Sequence[ap.ToolRecord],
) -> ap.Match:
    return test_ahead.match(
        authority,
        authority_suffix,
        candidate,
        candidate_results,
        action_freshness,
        workspace,
        history,
        authority_observations,
    )


def test_ahead_dispose(candidates: list[ap.DisposeCandidate]) -> ap.Dispose:
    return test_ahead.dispose(candidates)


def verification_admit(op: ap.AdmitOp) -> bool | dict[str, Any]:
    return verification.admit(op)


def verification_predict(
    chance: ap.ChanceInfo,
    history: ap.History,
    policy_config: Mapping[str, Any],
    capabilities: ap.Capabilities | None,
) -> ap.PredictBatch:
    return verification.predict(chance, history, policy_config, capabilities)


def verification_extent(
    progress: ap.Progress,
    result_facts: ap.ResultFacts,
    semantic_facts: ap.SemanticFacts,
) -> ap.Extent:
    return verification.extent(progress, result_facts, semantic_facts)


def verification_effect(effect: ap.EffectAction) -> ap.Effect:
    return verification.effect(effect)


def verification_match(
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
    action_writes: ap.ActionWrites,
) -> ap.Match:
    return verification.match(
        proposal,
        candidate,
        authority,
        authority_outcome,
        candidate_results,
        history,
        authority_observations,
        action_freshness,
        workspace,
        policy_config,
        policy_state,
        action_writes=action_writes,
    )


def verification_dispose(candidates: list[ap.DisposeCandidate]) -> ap.Dispose:
    return verification.dispose(candidates)


def global_dispose(
    candidates: list[ap.DisposeCandidate], workspace: str, policy_config: Mapping[str, Any],
) -> ap.Dispose:
    # Promotion retires the parent continuation, including a live pre-edit trial.
    preserve_trial = any(
        isinstance(candidate.local_disposition, ap.Yield)
        and candidate.proposal.label == 'sandbox_trial'
        for candidate in candidates
    )
    promoted_chances: set[str] = set()
    batch = ReadonlySalvageBatch(workspace, policy_config.get('max_batch_chars', 16000))
    dispositions: dict[str, ap.Disposition] = {}
    for candidate in candidates:
        disposition = candidate.local_disposition or ap.Discard()
        if isinstance(disposition, ap.Promote):
            # Keep the first locally approved promotion for each Chance.
            if preserve_trial or candidate.chance_id in promoted_chances:
                disposition = ap.Discard()
            else:
                promoted_chances.add(candidate.chance_id)
        elif (
            isinstance(disposition, (ap.Salvage, ap.Yield))
            and not disposition.reuse_tool_result
            and (not isinstance(disposition, ap.Salvage) or disposition.model_output is None)
            and all(not result.files for result in disposition.results)
        ):
            # Includes notification-only results whose synthetic IDs have no candidate action.
            kept = batch.select(candidate, disposition.results)
            if isinstance(disposition, ap.Yield):
                disposition = ap.Yield(
                    results=kept,
                    reuse_tool_result=disposition.reuse_tool_result,
                    model=disposition.model,
                    thinking=disposition.thinking,
                    candidate_guidance=disposition.candidate_guidance,
                    survive_promotion=disposition.survive_promotion,
                    authority_results=disposition.authority_results,
                )
            else:
                disposition = ap.Salvage(results=kept) if kept else ap.Discard()
        dispositions[candidate.branch_id] = disposition
    return ap.Dispose(dispositions)
