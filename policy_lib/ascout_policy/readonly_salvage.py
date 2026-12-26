"""Pure read-only salvageable asset auditing for Match decisions."""

from __future__ import annotations

from collections.abc import Mapping, Sequence
from typing import Any

import ascout_policy as ap
from ascout_policy.info_match import InfoSet, _has_facts, _match_info, _merge, extract_info_set, filter_novel_readonly
from ascout_policy.shell_parse import entry_output
from ascout_policy.verification import contains_verification, is_verification_command, is_workspace_mutation

_REFERENCE_HEADER = 'Additional message for reference:'


class ReadonlySalvageBatch:
    """Select a subset of the original notifications in batch order."""

    def __init__(self, workspace: str, max_batch_chars: int = 16000):
        self.workspace = workspace
        self.max_batch_chars = max_batch_chars
        self.seen_notifications: set[str] = set()
        self.covered_info = InfoSet()
        self.batch_chars = 0

    def select(
        self, candidate: ap.DisposeCandidate, results: Sequence[ap.DeliveredResult],
    ) -> list[ap.DeliveredResult]:
        actions = {action.action_id: action for action in candidate.candidate_results} if results else {}
        selected = []
        for result in results:
            text = result.notification
            if text in self.seen_notifications or (
                self.batch_chars and self.batch_chars + len(text) > self.max_batch_chars
            ):
                continue
            action = actions.get(result.id)
            info = extract_info_set(
                [{'name': action.tool_name, 'arguments': action.arguments}], workspace=self.workspace,
            ) if action is not None else InfoSet()
            if info.pure_readonly and _has_facts(info):
                coverage = _match_info(self.covered_info, info)
                if coverage['matched'] or coverage['coverage'] >= 0.5:
                    continue
                for covered, incoming in ((self.covered_info.file_ranges, info.file_ranges),
                                          (self.covered_info.tail_ranges, info.tail_ranges)):
                    for path, ranges in incoming.items():
                        covered[path] = _merge([*covered.get(path, ()), *ranges])
                self.covered_info.searches.update(info.searches)
                self.covered_info.observations.update(info.observations)
                self.covered_info.limited.update(info.limited)
                self.covered_info.absolute_cd.update(info.absolute_cd)
            selected.append(result)
            self.seen_notifications.add(text)
            self.batch_chars += len(text)
        return selected


def truncate_text(text: str, max_chars: int | None) -> str:
    if max_chars is None or len(text) <= max_chars:
        return text
    marker = '\n... [truncated {} chars] ...\n'
    kept = max_chars - len(marker.format(len(text)))
    if kept >= 2:
        head = (kept + 1) // 2
        tail = kept // 2
        return text[:head] + marker.format(len(text) - kept) + text[-tail:]
    return '...'[:max(0, max_chars)]


def _format_salvage(
    entries: Sequence[Mapping[str, Any]],
    config: Mapping[str, Any],
    yielded: set[str],
) -> list[ap.DeliveredResult]:
    latest: dict[Any, Mapping[str, Any]] = {}
    for entry in entries:
        args = entry['arguments']
        key = (
            entry['tool_name'],
            args.get('command') or args.get('path'),
            args.get('offset'),
            args.get('limit'),
            entry_output(entry),
        )
        latest.pop(key, None)
        latest[key] = entry

    max_chars = config.get('max_notification_chars', 12000)
    max_batch_chars = config.get('max_batch_chars', 24000)
    batch_chars = 0
    results: list[ap.DeliveredResult] = []
    for entry in latest.values():
        if entry['action_id'] in yielded:
            continue
        output = entry['cropped_output'] if 'cropped_output' in entry else entry_output(entry)
        name, args = entry['tool_name'], entry['arguments']
        target = args.get('command') or args.get('path')
        if not target or not output.strip():
            continue
        label = f'{name} {target}'
        if name == 'read':
            bounds = [f'{k}={args[k]}' for k in ('offset', 'limit') if k in args]
            if bounds:
                label += f" ({', '.join(bounds)})"
        label = entry.get('cropped_label', label)
        if entry.get('candidate_shell_reference'):
            label = 'candidate shell observation (candidate workspace)'
            output = f'Original command:\n{target}\n\n{output}'
        notification = truncate_text(f'{_REFERENCE_HEADER} {label}\n{output}', max_chars)
        batch_chars += len(notification)
        if results and max_batch_chars and batch_chars > max_batch_chars:
            break
        results.append(ap.DeliveredResult(id=entry['action_id'], notification=notification, files=()))
    return results


def collect_readonly_salvage(
    *,
    candidate_results: Sequence[ap.ToolRecord],
    history: Sequence[ap.ToolRecord],
    candidate: ap.CandidateFacts | None = None,
    authority_observations: Sequence[ap.ToolRecord] | None,
    action_freshness: ap.ActionFreshness | None,
    workspace: str | None,
    config: Mapping[str, Any] | None = None,
    policy_state: ap.PolicyState | None = None,
    action_writes: ap.ActionWrites | None = None,
) -> list[ap.DeliveredResult]:
    writes_by_action = {record.action_id: record for record in action_writes.by_action} if action_writes else {}
    actions = []
    for entry in candidate_results:
        if is_workspace_mutation(entry, workspace, record=writes_by_action.get(entry.action_id)):
            break
        if entry.tool_name:
            actions.append(entry)
    if not actions:
        return []
    authority_entries = authority_observations if authority_observations is not None else history

    def exclude(entry: ap.ToolRecord) -> bool:
        if entry.tool_name != 'bash':
            return False
        cmd = entry.arguments.get('command')
        return is_verification_command(cmd) or contains_verification(str(cmd or ''))

    readonly = filter_novel_readonly(
        actions,
        authority_entries,
        workspace=workspace,
        authority_summaries=authority_observations is None,
        authority_deliveries=[ap.ToolRecord._from_raw(raw) for raw in
                              ((policy_state or {}).get('delivered_results') or ())],
        include_shell_references=True,
        exclude_candidate=exclude,
    )
    if action_freshness is not None and action_freshness.available:
        readonly = [entry for entry in readonly if not action_freshness.is_tainted(entry.get('action_id'))]
    yielded = set(candidate.yielded_action_ids) if candidate is not None else set()
    return _format_salvage(readonly, config or {}, yielded)
