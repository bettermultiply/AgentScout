"""SpecAgent+AScout: COW-isolated Weak drafting, eBPF action_writes audit, and non-binary Salvage.

Reuses SpecAgent-Vanilla helpers from sibling `decisions.py` with zero duplication and works
both inside `specagent/ascout.yaml` and via `@specagent/cow.py` in composed policies.
"""
from __future__ import annotations

from collections.abc import Mapping, Sequence
from typing import Any

import ascout_policy as ap
from ascout_policy.guards import check_cow_workspace_effect, is_workspace_write, paths_overlap

try:
    from . import decisions as _base
except ImportError:
    import decisions as _base

WORKSPACE_TOOLS = frozenset({'read', 'grep', 'glob', 'ls', 'edit', 'write', 'bash'})
PURE_READ_TOOLS = frozenset({'read', 'grep', 'glob', 'ls'})
WRITE_TOOLS = frozenset({'edit', 'write'})
_COW_TOOL_CONFIG = {
    'adapter': 'coding',
    'readonly_tools': sorted(PURE_READ_TOOLS),
    'write_tools': sorted(WRITE_TOOLS),
}


def _valid_cow_replacement(value: Any) -> bool:
    return _base._tool_name(value) in WORKSPACE_TOOLS and _base._valid_replacement(value, _COW_TOOL_CONFIG)


def _published_paths_for(record: ap.ActionWriteRecord | ap.ActionWrites | None, workspace: str) -> tuple[str, ...]:
    if record is None:
        return ()
    return tuple(sorted({p for p in record.published_paths if is_workspace_write(p, workspace)}))


def specagent_admit(op: ap.AdmitOp, branch: ap.BranchView) -> bool:
    _ = op
    return not branch.is_candidate and branch.assumption_depth == 0


def specagent_extent(
    progress: ap.Progress,
    result_facts: ap.ResultFacts,
    semantic_facts: ap.SemanticFacts,
) -> ap.Extent:
    return _base.extent(progress, result_facts, semantic_facts)


def specagent_effect(effect: ap.EffectAction, workspace: str = '') -> ap.Effect:
    """Allow all workspace tools (including edit/write/pytest) inside COW; block external effects."""
    return check_cow_workspace_effect(
        effect,
        workspace,
        allowed_tools=WORKSPACE_TOOLS,
        allow_reason='cow_workspace_tool',
        domain_reason='external_effect_boundary',
        non_workspace_reason='external_effect_boundary',
        network_reason='external_network_barrier',
    )


def _cow_verifier_instructions(*, is_final_review: bool = False) -> str:
    final_audit = _base._FINAL_AUDIT_BLOCK if is_final_review else ''
    verification = (
        '4. Executed edits/writes/tests (pending=false) and final answers: verify that the edited code actually '
        'implements the requested behavior end-to-end and that tests genuinely exercise the changed behavior. '
        'Reject wrong edits, incomplete fixes, or unverified final answers.\n'
        if is_final_review else
        '4. Executed edits/writes/tests (pending=false) and final answers: verify that the edited code implements '
        'the requested behavior and is grounded. If every step in 1..K is sound and grounded, accept K so the COW '
        'overlay promotes atomically. Near the step budget, accept a sound code edit before tests run; reject only '
        'an actual defect: a bug, ungrounded oldText, missing import, syntax error, or failing test contradicting the edit.\n'
    )
    return ''.join((
        'You are the Strong verifier for a COW-isolated Weak-led speculative coding agent.\n',
        'All steps with pending=false (including read, edit, write, and bash/test runs) ALREADY EXECUTED inside an isolated copy-on-write overlay; modified_files lists the exact kernel eBPF-recorded workspace writes.\n',
        'Review proposed_trajectory (1-indexed steps 1..K) against the task, anchors, confirmed_history, and modified_files, and commit the longest valid leading prefix 1..j:\n',
        '1. If accepted_steps == K: the ENTIRE COW overlay (all file edits and verified state) will be atomically promoted into the real workspace. Accept K ONLY when every edit, test outcome, and any pending external action or final_answer is correct and verified.\n',
        '2. If accepted_steps == j < K: steps j+1..K are discarded; verified prefix steps 1..j are salvaged, including clean COW file edits not overwritten by discarded later steps.\n',
        '3. Executed reads (pending=false, no writes): reject ONLY when arguments are invalid or ungrounded.\n',
        verification,
        '5. Rejection diagnosis (j < K): write a concise, evidence-based reason (<= 300 chars) naming the failing step and what the main agent must do next.\n',
        '6. Fused replacement (j < K): if a single valid next tool call grounded in retained evidence repairs or continues cleanly, return replacement_action {"tool": "...", "arguments": {...}}, else null.\n',
        final_audit,
        '7. Output ONLY one raw JSON object with exact keys in this order (no markdown fences, no prose):\n',
        '{"reason": <string or null>, "accepted_steps": <int 0..K>, "replacement_action": <{"tool": "...", "arguments": {...}} or null>}\n',
        'If K > 0 and accepted_steps == K, set both "reason" and "replacement_action" to null.\n\n',
    ))


def _step_mutated_cow(
    record: ap.ToolRecord,
    write_record: ap.ActionWriteRecord | None,
    writes_truncated: bool,
    workspace: str,
) -> bool:
    name = _base._tool_name(record)
    if name in WRITE_TOOLS:
        return True
    if write_record is not None and (write_record.truncated or bool(_published_paths_for(write_record, workspace))):
        return True
    return bool(writes_truncated and name not in PURE_READ_TOOLS)


def _valid_part_path(path: str) -> bool:
    return path.startswith('/') and '\0' not in path and all(
        part not in ('', '.', '..') for part in path[1:].split('/')
    )


def _salvageable_verified_prefix(tool_results, executed_accept, write_records_by_id, action_writes,
                                 writes_truncated, action_freshness, workspace):
    prefix, suffix = tool_results[:executed_accept], tool_results[executed_accept:]
    safe = not writes_truncated and not getattr(action_writes, 'unpublished_paths', ())
    latest_owner, suffix_paths = {}, set()
    for item in prefix:
        aid = str(getattr(item, 'action_id', '') or '')
        record = write_records_by_id.get(aid)
        if not _step_mutated_cow(item, record, writes_truncated, workspace):
            continue
        pub = _published_paths_for(record, workspace)
        if (not aid or record is None or record.truncated or getattr(record, 'unpublished_paths', ())
                or not pub or any(not _valid_part_path(p) for p in pub)
                or (action_freshness.available and (not action_freshness.is_fresh(aid)
                    or action_freshness.has_waw_conflict(aid)))):
            safe = False
        else:
            latest_owner.update({path: aid for path in pub})
    for item in suffix:
        aid = str(getattr(item, 'action_id', '') or '')
        record = write_records_by_id.get(aid)
        if not _step_mutated_cow(item, record, writes_truncated, workspace):
            continue
        pub = _published_paths_for(record, workspace)
        if record is None or record.truncated or getattr(record, 'unpublished_paths', ()):
            safe = False
        suffix_paths.update(pub)
    paths = tuple(sorted(latest_owner))
    safe = bool(safe and paths and not paths_overlap(paths, tuple(sorted(suffix_paths))))
    if not safe:
        return False, (), []
    owned = {}
    for path, aid in latest_owner.items():
        owned[aid] = tuple(sorted((*owned.get(aid, ()), path)))
    results = []
    for item in prefix:
        aid = str(getattr(item, 'action_id', '') or '')
        if not aid or (action_freshness.available and not action_freshness.is_fresh(aid)):
            continue
        files = owned.get(aid, ())
        rel = tuple(p.removeprefix(workspace + '/').removeprefix(workspace) for p in files)
        note = f'SpecAgent+AScout accepted step: {_base._tool_name(item)}'
        if rel:
            note += f" (salvaged files: {', '.join(rel)})"
        results.append(ap.DeliveredResult(id=aid, notification=note, files=files))
    return True, paths, results


def _salvageable_readonly_prefix(
    tool_results: Sequence[ap.ToolRecord],
    executed_accept: int,
    write_records_by_id: Mapping[str, ap.ActionWriteRecord],
    writes_truncated: bool,
    action_freshness: ap.ActionFreshness,
    action_reads: ap.ActionReads,
    workspace: str,
) -> list[ap.DeliveredResult]:
    """Return fresh read-only steps whose reads are disjoint from COW writes."""
    salvageable: list[ap.DeliveredResult] = []
    saw_write = False
    saw_unknown_write = False
    cow_written_paths: set[str] = set()
    for item in tool_results[:executed_accept]:
        aid = str(getattr(item, 'action_id', '') or '')
        if not aid:
            continue
        record = write_records_by_id.get(aid)
        mutated = _step_mutated_cow(item, record, writes_truncated, workspace)
        if mutated:
            saw_write = True
            pub = _published_paths_for(record, workspace)
            unpub = tuple(getattr(record, 'unpublished_paths', ()) or ()) if record is not None else ()
            if writes_truncated or record is None or record.truncated or unpub or not pub:
                saw_unknown_write = True
            else:
                cow_written_paths.update(pub)
            continue
        if action_freshness.available and not action_freshness.is_fresh(aid):
            continue
        if saw_write:
            if saw_unknown_write or writes_truncated or action_reads.truncated:
                continue
            reads = next((r for r in action_reads.by_action if r.action_id == aid), None)
            if reads is None or reads.truncated or getattr(reads, 'unpublished_paths', ()):
                continue
            read_paths = tuple(reads.published_paths or ())
            read_dirs = tuple(reads.dirs or ())
            if not read_paths and not read_dirs:
                continue
            if paths_overlap(read_paths, tuple(cow_written_paths)) or any(paths_overlap((d.rstrip('/') + '/',), tuple(cow_written_paths)) for d in read_dirs):
                continue
        salvageable.append(ap.DeliveredResult(id=aid, notification=f'SpecAgent+AScout accepted read-only step: {_base._tool_name(item)}', files=()))
    return salvageable


def specagent_match(
    candidate: ap.CandidateFacts,
    candidate_results: Sequence[ap.ToolRecord],
    action_writes: ap.ActionWrites,
    action_freshness: ap.ActionFreshness,
    action_reads: ap.ActionReads,
    policy_config: Mapping[str, Any],
    capabilities: ap.Capabilities | None = None,
    history: ap.History = (),
    user_task: ap.UserTask | None = None,
    workspace: str = '',
) -> ap.Match:
    config = _base._cfg(policy_config)
    tool_results = [
        r for r in candidate_results
        if getattr(r, 'kind', '') != 'model_inference' and _base._tool_name(r)
    ]
    executed_ids = {str(r.action_id) for r in tool_results if getattr(r, 'action_id', None)}
    held_tool = _base._held_tool_action(candidate, executed_ids)
    held_final = None if held_tool is not None else _base._held_final_answer(candidate, candidate_results, config)
    executed_count = len(tool_results)
    n = executed_count + (1 if (held_tool is not None or held_final is not None) else 0)

    write_records_by_id = {rec.action_id: rec for rec in action_writes.by_action if rec.action_id}
    writes_by_action = {aid: _published_paths_for(rec, workspace) for aid, rec in write_records_by_id.items()}
    writes_truncated = bool(action_writes.truncated) or any(rec.truncated for rec in action_writes.by_action)
    published_writes = tuple(sorted(
        set(_published_paths_for(action_writes, workspace))
        | {path for paths in writes_by_action.values() for path in paths}
    ))
    freshness_ok = not action_freshness.available or all(
        action_freshness.is_fresh(r.action_id) and not action_freshness.has_waw_conflict(r.action_id)
        for r in tool_results if r.action_id
    )

    if (
        held_tool is None
        and held_final is None
        and n >= int(config.get('max_steps', 8))
        and n > 0
        and not writes_truncated
        and len(published_writes) == 0
        and freshness_ok
    ):
        return ap.Match.compatible({
            'accepted_steps': n, 'candidate_length': n, 'executed_steps': executed_count,
            'modified_files': [], 'writes_truncated': False, 'reason': None,
            'replacement_action': None, 'strong_review': False, 'readonly_commit': True,
        })

    if n == 0 or capabilities is None:
        return ap.Match.incompatible({
            'accepted_steps': 0, 'candidate_length': n, 'executed_steps': executed_count,
            'modified_files': list(published_writes), 'writes_truncated': writes_truncated,
            'reason': 'empty_draft' if n == 0 else 'missing verifier',
            'replacement_action': None, 'strong_review': n > 0,
        })

    has_workspace_edit = bool(published_writes) or any(_base._tool_name(r) in WRITE_TOOLS for r in tool_results)
    if held_final is not None:
        max_tokens = int(config.get('verifier_final_max_tokens', 4096))
        thinking = config.get('verifier_final_thinking', 'low')
    elif has_workspace_edit:
        max_tokens = int(config.get('verifier_commit_max_tokens', 4096))
        thinking = config.get('verifier_commit_thinking', 'low')
    else:
        max_tokens = int(config.get('verifier_max_tokens', 2048))
        thinking = config.get('verifier_thinking', 'low')

    def _enrich_cow_payload(payload: dict[str, Any]) -> None:
        for record, entry in zip(tool_results, payload['proposed_trajectory']):
            if step_writes := writes_by_action.get(record.action_id, ()):
                entry['modified_files'] = list(step_writes)
        payload['modified_files'] = list(published_writes)
        if writes_truncated:
            payload['writes_truncated'] = True

    prompt = _base._prompt(
        tool_results, {**_COW_TOOL_CONFIG, **config}, history,
        held_tool=held_tool, held_final=held_final, user_task=user_task, workspace=workspace,
        header=_cow_verifier_instructions(is_final_review=held_final is not None),
        enrich_payload=_enrich_cow_payload,
    )
    verdict = _base._invoke_verifier(capabilities, prompt, config, n, max_tokens=max_tokens, thinking=thinking)
    verdict.update({
        'strong_review': True, 'candidate_length': n, 'executed_steps': executed_count,
        'modified_files': list(published_writes), 'writes_truncated': writes_truncated,
        'has_held_action': held_tool is not None, 'has_held_final_answer': held_final is not None,
    })

    if n > 0 and verdict['accepted_steps'] == n and freshness_ok:
        return ap.Match.compatible(verdict)

    executed_accept = min(max(int(verdict['accepted_steps']), 0), executed_count)
    prefix_files_safe, salvaged_files, salvageable = _salvageable_verified_prefix(
        tool_results, executed_accept, write_records_by_id, action_writes,
        writes_truncated, action_freshness, workspace,
    )
    if not prefix_files_safe:
        salvageable = _salvageable_readonly_prefix(
            tool_results, executed_accept, write_records_by_id,
            writes_truncated, action_freshness, action_reads, workspace,
        )
    verdict['salvaged_files'] = list(salvaged_files) if prefix_files_safe else []
    return ap.Match.incompatible(verdict, salvageable_results=salvageable)


def specagent_dispose(candidates: list[ap.DisposeCandidate]) -> ap.Dispose:
    output: dict[str, ap.Disposition] = {}
    promoted = False
    for cand in candidates:
        details = cand.match.details or {}
        j = int(details.get('accepted_steps', 0))
        total_steps = int(details.get('candidate_length', 0))
        can_promote = (
            not promoted
            and cand.match.premise_compatible
            and cand.candidate.full_acceptance_eligible
            and cand.deferred_promote_eligible
            and (details.get('readonly_commit') or (total_steps > 0 and j == total_steps))
        )
        if can_promote:
            promoted = True
            output[cand.branch_id] = ap.Promote()
            continue
        results = [
            ap.DeliveredResult(id=r.id, notification=r.notification, files=r.files if r.files is not None else ())
            for r in cand.filter_deferred_salvage(cand.match.salvageable_results)
        ]
        output[cand.branch_id] = _base._dispose_non_promoted(
            cand, details, results, _valid_cow_replacement(details.get('replacement_action')),
            default_reason='Strong verifier rejected the drafted trajectory.',
        )
    return ap.Dispose(output)


def specagent_on_task_end(
    task: Any,
    authority_actions: Sequence[Any],
    speculations: Sequence[Any],
    meta: Any,
    capabilities: ap.Capabilities,
) -> None:
    class _RewriteKey:
        def record_write(self, _key: str, value: Any) -> Any:
            return capabilities.record_write('specagent_ascout/latest', value)

    _base.on_task_end(task, authority_actions, speculations, meta, _RewriteKey())
