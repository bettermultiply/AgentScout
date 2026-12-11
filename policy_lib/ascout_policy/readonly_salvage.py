"""Pure read-only salvageable asset auditing for Match decisions."""

from __future__ import annotations

from collections.abc import Mapping, Sequence
from typing import Any

import ascout_policy as ap
from ascout_policy.freshness import evaluate_freshness
from ascout_policy.info_match import filter_novel_readonly
from ascout_policy.shell_parse import entry_output
from ascout_policy.verification import is_verification_command

_REFERENCE_HEADER = 'Additional message for reference:'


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
        notification = f'{_REFERENCE_HEADER} {label}\n{output}'
        if max_chars is not None and len(notification) > max_chars:
            marker = '\n... [truncated {} chars] ...\n'
            kept = max_chars - len(marker.format(len(notification)))
            if kept >= 2:
                head = (kept + 1) // 2
                tail = kept // 2
                notification = (
                    notification[:head]
                    + marker.format(len(notification) - kept)
                    + notification[-tail:]
                )
            else:
                notification = '...'[:max(0, max_chars)]
        batch_chars += len(notification)
        if results and max_batch_chars and batch_chars > max_batch_chars:
            break
        results.append(ap.DeliveredResult(id=entry['action_id'], notification=notification, files=()))
    return results


def collect_readonly_salvage(
    *,
    candidate_results: Sequence[ap.ToolRecord],
    candidate: ap.CandidateFacts | None,
    history: Sequence[ap.ToolRecord],
    authority_observations: Sequence[ap.ToolRecord] | None,
    authority_suffix: ap.AuthoritySuffix | None,
    action_reads: ap.ActionReads | None,
    action_writes: ap.ActionWrites | None,
    unchanged_overlaps: ap.UnchangedOverlaps | None,
    workspace: str | None,
    config: Mapping[str, Any] | None = None,
) -> list[ap.DeliveredResult]:
    actions = [entry for entry in candidate_results if entry.tool_name]
    if not actions:
        return []
    authority_entries = authority_observations if authority_observations is not None else history

    def exclude(entry: ap.ToolRecord) -> bool:
        return entry.tool_name == 'bash' and is_verification_command(
            entry.arguments.get('command')
        )

    freshness = evaluate_freshness(
        actions,
        action_reads=action_reads,
        authority_suffix=authority_suffix,
        action_writes=action_writes,
        unchanged_overlaps=unchanged_overlaps,
    )
    readonly = filter_novel_readonly(
        actions,
        authority_entries,
        workspace=workspace,
        authority_summaries=authority_observations is None,
        include_shell_references=True,
        exclude_candidate=exclude,
    )
    if freshness.available:
        readonly = [entry for entry in readonly if not freshness.is_tainted(entry.get('action_id'))]
    yielded = set(candidate.yielded_action_ids) if candidate is not None else set()
    return _format_salvage(readonly, config or {}, yielded)
