"""Standalone baseline verification policy."""

import ascout_policy as ap
from ascout_policy.guards import check_workspace_effect, is_scratch_write
from ascout_policy.verification import is_verification_command


def _is_completed_verification(item: ap.ToolRecord) -> bool:
    return (
        item.tool_name == 'bash'
        and item.status in (ap.ActionStatus.SUCCEEDED, ap.ActionStatus.FAILED)
        and is_verification_command(item.arguments.get('command'))
    )


def _has_non_scratch_edit(history: ap.History, action_writes: ap.ActionWrites) -> bool:
    writes_by_action = {w.action_id: w for w in action_writes.by_action}
    for entry in reversed(history):
        record = writes_by_action.get(entry.action_id)
        if record is not None:
            if any(not is_scratch_write(p) for p in record.published_paths) or (
                record.truncated and entry.tool_name in ('edit', 'write')
            ):
                return True
        elif entry.tool_name in ('edit', 'write') and entry.status is ap.ActionStatus.SUCCEEDED:
            if not is_scratch_write(str(entry.arguments.get('path') or '')):
                return True
    return False


def admit(policy_state: ap.PolicyState, history: ap.History, action_writes: ap.ActionWrites) -> bool:
    if policy_state.get('baseline_started'):
        return False
    if any(_is_completed_verification(entry) for entry in history):
        return False
    return _has_non_scratch_edit(history, action_writes)


def predict() -> ap.WithState[ap.PredictBatch]:
    batch = ap.PredictBatch([
        ap.Proposal(
            base_chance_id='initial',
            provenance=ap.Provenance(source='rule', label='baseline_verification'),
        )
    ])
    return ap.WithState(batch, {'baseline_started': True})


def extent(progress: ap.Progress, result_facts: ap.ResultFacts) -> ap.Extent:
    if progress.phase is not ap.Phase.MODEL_INFERENCE:
        return ap.Extent.CONTINUE
    if any(_is_completed_verification(item) for item in result_facts.completed_tools):
        return ap.Extent.STOP
    return ap.Extent.CONTINUE


def effect(effect: ap.EffectAction) -> ap.Effect:
    if effect.tool in ('edit', 'write'):
        return ap.Effect.deny('readonly_baseline_verification')
    return check_workspace_effect(effect)


def _baseline_salvage(candidate_results: list[ap.ToolRecord]) -> list[ap.DeliveredResult]:
    bash_results = [
        item for item in candidate_results
        if item.tool_name == 'bash'
        and item.status in (ap.ActionStatus.SUCCEEDED, ap.ActionStatus.FAILED)
    ]
    selected = [item for item in bash_results if _is_completed_verification(item)] or bash_results
    if not selected:
        return []
    sections = ['Initial baseline verification (unmodified initial-repository snapshot):']
    for item in selected:
        cmd = str(item.arguments.get('command') or '')
        sections.append(
            f"Command: {cmd}\nExit code: {item.exit_code}\nOutput:\n{item.output_text}"
        )
    return [ap.DeliveredResult(id=selected[0].action_id, notification='\n\n'.join(sections), files=())]


def match(candidate_results: list[ap.ToolRecord]) -> ap.Match:
    return ap.Match.incompatible(salvageable_results=_baseline_salvage(candidate_results))


def dispose(candidates: list[ap.DisposeCandidate]) -> ap.Dispose:
    by_branch: dict[str, ap.Disposition] = {}
    for cand in candidates:
        if not cand.is_finished:
            by_branch[cand.branch_id] = ap.Yield()
            continue
        results = list(cand.match.salvageable_results)
        by_branch[cand.branch_id] = ap.Salvage(results=results) if results else ap.Discard()
    return ap.Dispose(by_branch)
