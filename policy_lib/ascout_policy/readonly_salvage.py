"""Pure read-only salvageable asset auditing for Match decisions."""

from __future__ import annotations

from collections.abc import Mapping, Sequence
from posixpath import basename
from typing import Any

import ascout_policy as ap
from ascout_policy.info_match import (InfoSet, _has_facts, _match_info, _merge, _readonly_info,
                                      extract_info_set, filter_novel_readonly)
from ascout_policy.shell_parse import entry_output
from ascout_policy.verification import contains_verification, is_verification_command

_REFERENCE_HEADER = 'Additional message for reference:'
_METADATA = {'ls', 'pwd', 'find', 'rg_files', 'git_log', 'git_status', 'git_diff'}
_DOC_PREFIXES = ('CHANGES', 'CHANGELOG', 'NEWS', 'README')


def _only_metadata_or_docs(info: InfoSet, workspace: str | None) -> bool:
    def is_doc(path: str) -> bool:
        if workspace:
            path = path.removeprefix(workspace.rstrip('/') + '/')
        return (basename(path.rstrip('/')).upper().startswith(_DOC_PREFIXES)
                or any(part in ('doc', 'docs') for part in path.rstrip('/').split('/')[:-1]))

    def is_doc_search(search) -> bool:
        return bool(search.scopes) and all(
            is_doc(path) or basename(path.rstrip('/')) in ('doc', 'docs') for path in search.scopes
        )

    # Unknown observations may contain code; drop only fully classified actions.
    return (info.pure_readonly and _has_facts(info)
            and all(is_doc(path) for path in (*info.file_ranges, *info.tail_ranges))
            and all(is_doc_search(search) for search in info.searches)
            and all(item[0] in _METADATA for item in info.observations)
            and all(is_doc_search(item) if kind == 'search' else kind == 'observation' and item[0] in _METADATA
                    for kind, item, _ in info.limited))


class ReadonlySalvageBatch:
    """Select and cap read-only reference notifications in batch order."""

    def __init__(self, workspace: str, max_batch_chars: int = 16000, *, max_notification_chars: int | None = None):
        self.workspace = workspace
        self.max_batch_chars = max_batch_chars
        self.max_notification_chars = max_notification_chars
        self.seen_notifications: set[str] = set()
        self.covered_info = InfoSet()
        self.batch_chars = 0

    def select(
        self, candidate: ap.DisposeCandidate, results: Sequence[ap.DeliveredResult],
    ) -> list[ap.DeliveredResult]:
        actions = {action.action_id: action for action in candidate.candidate_results} if results else {}
        selected = []
        for result in results:
            text = truncate_text(result.notification, self.max_notification_chars)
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
            selected.append(result if text == result.notification else ap.DeliveredResult(
                id=result.id, notification=text, files=result.files,
            ))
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
    exclude_metadata_and_docs: bool = False,
) -> list[ap.DeliveredResult]:
    actions = [entry for entry in candidate_results if entry.tool_name]
    if not actions:
        return []
    authority_entries = authority_observations if authority_observations is not None else history

    def exclude(entry: ap.ToolRecord) -> bool:
        if entry.tool_name == 'bash':
            cmd = entry.arguments.get('command')
            if is_verification_command(cmd) or contains_verification(str(cmd or '')):
                return True
        return exclude_metadata_and_docs and _only_metadata_or_docs(
            _readonly_info(entry.tool_name, entry.arguments, workspace), workspace,
        )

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
