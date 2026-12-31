"""Global scheduling (`select`, `rebalance`), monotonic `global_dispose`, and telemetry for `(TomasuLLM + SpecAgent)+AScout`."""
from __future__ import annotations

from collections.abc import Mapping, Sequence
from dataclasses import replace
from typing import Any

import ascout_policy as ap
from ascout_policy.readonly_salvage import ReadonlySalvageBatch

from tomasullm_runahead import TOMASULLM_RUNAHEAD, _valid_reuse_sources, dispatch_weight

SPECAGENT_COW = 'specagent_cow'
PENDING_CRITICAL_KEY = 'composed_pending_critical'


def select_composed(
    pending_chances: list[ap.PendingChance],
    scheduling: ap.SchedulingView,
    policy_state: ap.PolicyState,
    policy_config: Mapping[str, Any],
) -> list[str] | ap.WithState[list[str]]:
    """Share candidate budget between lazy `specagent_cow` (highest priority) and eager `tomasullm_runahead`."""
    budget = min(
        int(policy_config['max_select_batch']),
        int(policy_config['max_active_candidates']) - scheduling.active_candidate_count,
    )
    ema = {1: 250.0, 3: 750.0, 5: 1250.0, 30: 7500.0}
    for entry in scheduling.authority_recent_actions:
        start = entry.started_at_ms
        if entry.kind == 'tool_execution' and start is not None and entry.timestamp_ms >= start:
            w = dispatch_weight(entry.tool_name, entry.arguments)
            ema[w] += 0.25 * (entry.timestamp_ms - start - ema[w])

    def priority(chance: ap.PendingChance) -> tuple[int, float, int, str]:
        if chance.rule_name == SPECAGENT_COW or chance.action_kind == 'model_inference':
            # Lazy critical path always runs first so Authority never stalls waiting for a slot.
            return (0, 0.0, chance.assumption_depth, chance.chance_id)
        w = dispatch_weight(chance.tool_name, chance.arguments)
        return (1, -(w * ema[w]), chance.assumption_depth, chance.chance_id)

    ordered = sorted(pending_chances, key=priority)
    selected = [chance.chance_id for chance in ordered[:max(0, budget)]]
    selected_set = set(selected)
    waiting_critical = any(
        chance.chance_id not in selected_set
        and (
            chance.rule_name == SPECAGENT_COW
            or chance.action_kind == 'model_inference'
            or (chance.assumption_depth == 0 and dispatch_weight(chance.tool_name, chance.arguments) >= 30)
        )
        for chance in ordered
    )
    if waiting_critical != bool(policy_state.get(PENDING_CRITICAL_KEY)):
        return ap.WithState(selected, {PENDING_CRITICAL_KEY: waiting_critical})
    return selected


def _branch_priority(
    summary: ap.CandidateSummary,
    enriched: ap.CandidateSummary | None,
) -> tuple[int, int, int, int, str]:
    """Lower tuple = lower priority (preempt first).

    Tier 3: `specagent_cow` (lazy critical path; never preempted).
    Tier 2: outer depth-0/1 `tomasullm_runahead` (rank 1 > rank 2).
    Tier 1: nested `tomasullm_runahead` (depth >= 2).
    """
    info = enriched or summary
    prov = info.proposal_provenance or summary.proposal_provenance or {}
    label = prov.get('label')
    extra = prov.get('extra') if isinstance(prov.get('extra'), Mapping) else {}
    rank = int(extra.get('rank', 1) or 1)
    depth = info.assumption_depth if enriched is not None else summary.assumption_depth
    spec_kind = info.speculation_kind or summary.speculation_kind
    if label == SPECAGENT_COW or (label != TOMASULLM_RUNAHEAD and spec_kind == 'model_inference'):
        tier = 3
    elif depth <= 1:
        tier = 2
    else:
        tier = 1
    return (tier, -depth, -rank, int(summary.started_at_ms or 0), summary.branch_id)


def rebalance_composed(
    active: Sequence[ap.CandidateSummary],
    paused: Sequence[ap.CandidateSummary],
    scheduling: ap.SchedulingView,
    policy_state: ap.PolicyState,
    policy_config: Mapping[str, Any],
) -> list[ap.RebalanceAction]:
    """Preempt lower-priority `tomasullm_runahead` branches when slots saturate and critical work waits."""
    max_slots = int(policy_config.get('max_active_candidates', 6))
    by_id = {b.branch_id: b for b in scheduling.active_branches}
    actions: list[ap.RebalanceAction] = []

    critical_waiting = scheduling.pending_chance_count > 0 and (
        bool(policy_state.get(PENDING_CRITICAL_KEY))
        or any(dispatch_weight(t.tool_name, t.arguments) >= 30 for t in scheduling.authority_active_tools)
    )
    if critical_waiting and len(active) >= max_slots:
        preemptable = [
            c for c in active
            if _branch_priority(c, by_id.get(c.branch_id))[0] < 3
        ]
        preemptable.sort(key=lambda c: _branch_priority(c, by_id.get(c.branch_id)))
        needed = min(len(preemptable), max(1, scheduling.pending_chance_count))
        for victim in preemptable[:needed]:
            actions.append(ap.RebalanceAction(victim.branch_id, ap.RebalanceOp.PREEMPT))
        return actions

    free_slots = max_slots - len(active)
    if free_slots > 0 and paused and scheduling.pending_chance_count == 0:
        resumable = sorted(
            paused,
            key=lambda c: _branch_priority(c, by_id.get(c.branch_id)),
            reverse=True,
        )
        for cand in resumable[:free_slots]:
            actions.append(ap.RebalanceAction(cand.branch_id, ap.RebalanceOp.RESUME))
    return actions


def _is_pure_readonly_result(res: ap.DeliveredResult) -> bool:
    return res.files is not None and len(res.files) == 0


def _local_priority(cand: ap.DisposeCandidate) -> tuple[int, int]:
    """Higher-value dispositions claim targets and writer slots first (preserving rule order on ties)."""
    disp = cand.local_disposition
    rule_rank = 0 if cand.rule_name == SPECAGENT_COW else 1
    if isinstance(disp, ap.Promote):
        return (0, rule_rank)
    if isinstance(disp, ap.Salvage) and disp.model_output is not None:
        return (1, rule_rank)
    if isinstance(disp, (ap.Salvage, ap.Yield)) and disp.reuse_tool_result:
        return (2, rule_rank)
    if isinstance(disp, (ap.Salvage, ap.Yield)) and any(not _is_pure_readonly_result(r) for r in disp.results):
        return (3, rule_rank)
    if isinstance(disp, (ap.Salvage, ap.Yield)) and disp.results:
        return (4, rule_rank)
    if isinstance(disp, ap.Yield):
        return (5, rule_rank)
    if isinstance(disp, ap.Wait):
        return (6, rule_rank)
    return (7, rule_rank)


def global_dispose(
    candidates: list[ap.DisposeCandidate],
    workspace: str = '',
    policy_config: Mapping[str, Any] | None = None,
) -> ap.Dispose:
    """Stage-2 monotonic cross-rule coordinator (`rule.dispose >= global.dispose`).

    - When `specagent_cow` (or any rule) proposes `Promote`: preserve a single `Promote` winner,
      downgrade competing promotions/writes/reuses/model_outputs cleanly, and retain only
      conflict-free, deduplicated read-only notifications (`files=()`).
    - Otherwise: preserve highest-value `model_output` / `ToolReuse` / `Salvage` / `Yield`
      without duplicate target claims, competing file writers, or duplicate notifications.
    """
    batch = ReadonlySalvageBatch(workspace, int((policy_config or {}).get('max_batch_chars', 8000)))
    dispositions: dict[str, ap.Disposition] = {}

    promoters = [
        cand for cand in candidates
        if isinstance(cand.local_disposition, ap.Promote)
    ]
    if promoters:
        winner = min(promoters, key=lambda c: (0 if c.rule_name == SPECAGENT_COW else 1))
        dispositions[winner.branch_id] = winner.local_disposition  # type: ignore[assignment]
        for cand in candidates:
            if cand.branch_id == winner.branch_id:
                continue
            local = cand.local_disposition or ap.Discard()
            if isinstance(local, (ap.Promote, ap.Wait)):
                dispositions[cand.branch_id] = ap.Discard()
            elif isinstance(local, ap.Discard):
                dispositions[cand.branch_id] = local
            elif isinstance(local, (ap.Salvage, ap.Yield)):
                # Never mutate or replace the promoted winner's environment or model output;
                # retain only conflict-free, pure read-only notifications (files=()).
                ro_candidates = [
                    r for r in local.results
                    if _is_pure_readonly_result(r) and not cand.conflicts_with_writer(r.id, winner.branch_id)
                ]
                kept = batch.select(cand, ro_candidates)
                if kept:
                    # Monotonic downgrade: both Salvage->Salvage(ro) and Yield->Salvage(ro, model_output=None) are legal.
                    dispositions[cand.branch_id] = ap.Salvage(results=kept)
                elif isinstance(local, ap.Yield) and local.survive_promotion:
                    dispositions[cand.branch_id] = replace(local, results=(), reuse_tool_result=None)
                else:
                    dispositions[cand.branch_id] = ap.Discard()
            else:
                dispositions[cand.branch_id] = ap.Discard()
        return ap.Dispose(dispositions)

    # No Promote: arbitrate model_output, unique target_action_id, single-writer, and deduplicated notifications.
    claimed_targets: set[str] = set()
    writer_branch_id: str | None = None
    model_output_claimed = False

    ordered = sorted(enumerate(candidates), key=lambda item: (_local_priority(item[1]), item[0]))
    for _, cand in ordered:
        local = cand.local_disposition or ap.Discard()
        if isinstance(local, (ap.Discard, ap.Wait)):
            dispositions[cand.branch_id] = local
            continue
        if not isinstance(local, (ap.Salvage, ap.Yield)):
            dispositions[cand.branch_id] = ap.Discard()
            continue

        # 1. Filter reusable tools for unique target_action_id, live reuse eligibility, and writer conflict safety.
        kept_reuses: list[ap.ToolReuse] = []
        reuse_source_ids: set[str] = set()
        if cand.candidate.tool_reuse_eligible:
            already_claimed = claimed_targets | set(cand.candidate.claimed_targets)
            for reuse in (local.reuse_tool_result or ()):
                if reuse.target_action_id in already_claimed:
                    continue
                if not _valid_reuse_sources(reuse, cand.branch_id, cand.candidate.reused_source_actions):
                    continue
                if any(
                    src.branch_id is None and cand.conflicts_with_writer(src.action_id, writer_branch_id)
                    for src in reuse.sources
                ):
                    continue
                kept_reuses.append(reuse)
                claimed_targets.add(reuse.target_action_id)
                already_claimed.add(reuse.target_action_id)
                for src in reuse.sources:
                    if src.branch_id is None:
                        reuse_source_ids.add(src.action_id)

        # 2. Filter model_output (Salvage only, at most one, mutually exclusive with reuse).
        kept_model_output = None
        if isinstance(local, ap.Salvage) and local.model_output is not None and not model_output_claimed and not kept_reuses:
            kept_model_output = local.model_output
            model_output_claimed = True

        # 3. Filter DeliveredResults (enforce Single-Writer for file transfers + deduplicate pure notifications).
        kept_results: list[ap.DeliveredResult] = []
        for res in local.results:
            if not _is_pure_readonly_result(res):
                if writer_branch_id is not None and writer_branch_id != cand.branch_id:
                    continue
                if cand.conflicts_with_writer(res.id, writer_branch_id):
                    continue
                if local.reuse_tool_result and res.id not in reuse_source_ids:
                    continue
                writer_branch_id = cand.branch_id
                kept_results.append(res)
            else:
                if cand.conflicts_with_writer(res.id, writer_branch_id):
                    continue
                if res.id in reuse_source_ids or cand.rule_name == SPECAGENT_COW:
                    kept_results.append(res)
                else:
                    kept_results.extend(batch.select(cand, [res]))

        if isinstance(local, ap.Salvage):
            if kept_reuses or kept_model_output is not None or kept_results:
                dispositions[cand.branch_id] = ap.Salvage(
                    results=kept_results,
                    reuse_tool_result=kept_reuses or None,
                    model_output=kept_model_output,
                )
            else:
                dispositions[cand.branch_id] = ap.Discard()
        else:
            # Yield: preserve empty-asset park or filtered assets monotonically; if reuse was requested and all dropped, discard.
            had_reuse = bool(local.reuse_tool_result)
            if had_reuse and not kept_reuses:
                dispositions[cand.branch_id] = ap.Salvage(results=kept_results) if kept_results else ap.Discard()
            else:
                dispositions[cand.branch_id] = replace(
                    local,
                    results=kept_results,
                    reuse_tool_result=kept_reuses or None,
                )

    return ap.Dispose({cand.branch_id: dispositions[cand.branch_id] for cand in candidates})


def on_task_end(
    task: Any,
    authority_actions: Sequence[Any],
    speculations: Sequence[Any],
    meta: Any,
    capabilities: ap.Capabilities,
) -> None:
    _ = (authority_actions, meta)
    rows = []
    for speculation in speculations:
        if isinstance(speculation, Mapping):
            nested = speculation.get('settlements', ())
            if isinstance(nested, Sequence) and not isinstance(nested, (str, bytes, Mapping)):
                rows.extend(nested)
    if not rows:
        settlements = getattr(task, 'settlements', None)
        if settlements is None and isinstance(task, Mapping):
            settlements = task.get('settlements', ())
        if isinstance(settlements, Sequence) and not isinstance(settlements, (str, bytes, Mapping)):
            rows = list(settlements)
    counts = {'Promote': 0, 'Salvage': 0, 'Yield': 0, 'Discard': 0}
    rules: dict[str, int] = {}
    for item in rows:
        kind = item.get('disposition', item.get('kind')) if isinstance(item, Mapping) else type(item).__name__
        if kind in counts:
            counts[kind] += 1
        rule = item.get('rule_name') if isinstance(item, Mapping) else getattr(item, 'rule_name', None)
        if rule:
            rules[str(rule)] = rules.get(str(rule), 0) + 1
    total = sum(counts.values())
    capabilities.record_write('composed_ascout/latest', {
        'settlements': counts,
        'rules': rules,
        'useful_rate': (counts['Promote'] + counts['Salvage'] + counts['Yield']) / total if total else 0.0,
    })
