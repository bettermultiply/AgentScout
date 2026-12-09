"""Action freshness and forward multi-step taint evaluation.

Consumes control-plane filesystem read/write facts (``context.action_reads``,
``context.action_writes``, ``context.authority_suffix.action_writes``) and
optional lazy ``ComparePaths`` results (``context.unchanged_overlaps``) to
classify each candidate action as ``fresh``, ``tainted``, or ``unknown``.
"""

from __future__ import annotations

from dataclasses import dataclass
from posixpath import dirname
from typing import Any, Iterable, Mapping

FRESH = "fresh"
TAINTED = "tainted"
UNKNOWN = "unknown"


@dataclass(frozen=True)
class FreshnessReport:
    """Per-action freshness evaluation result for a candidate branch."""

    available: bool
    statuses: dict[str, str]

    def status(self, action_id: str | None) -> str | None:
        if not self.available or action_id is None:
            return None
        return self.statuses.get(action_id)

    def is_fresh(self, action_id: str | None) -> bool:
        return self.status(action_id) == FRESH

    def is_tainted(self, action_id: str | None) -> bool:
        return self.status(action_id) == TAINTED

    def is_unknown(self, action_id: str | None) -> bool:
        return self.status(action_id) == UNKNOWN


def _parent_dir(path: str) -> str | None:
    """Return direct parent directory matching Rust ``Path::parent`` semantics."""
    if not path or path == "/":
        return None
    trimmed = path.rstrip("/")
    if not trimmed:
        return None
    return dirname(trimmed)


def _str_set(values: Any) -> set[str]:
    if not isinstance(values, (list, tuple, set, frozenset)):
        return set()
    return {item for item in values if isinstance(item, str) and item}


def _index_by_action(section: Any) -> dict[str, Mapping[str, Any]]:
    if not isinstance(section, Mapping):
        return {}
    by_action = section.get("by_action")
    if not isinstance(by_action, list):
        return {}
    indexed: dict[str, Mapping[str, Any]] = {}
    for record in by_action:
        if isinstance(record, Mapping):
            action_id = record.get("action_id")
            if isinstance(action_id, str) and action_id:
                indexed[action_id] = record
    return indexed


def _paths_overlap(read_paths: set[str], write_paths: set[str]) -> bool:
    if not read_paths or not write_paths:
        return False
    prefixes: list[str] = []
    for path in read_paths:
        if path.endswith("/"):
            prefixes.append(path)
        elif path in write_paths:
            return True
    for prefix in prefixes:
        if prefix == "/":
            return True
        bare = prefix[:-1]
        if any(write == bare or write.startswith(prefix) for write in write_paths):
            return True
    return False


def _dir_listings_overlap(dir_listings: set[str], write_paths: set[str]) -> bool:
    if not dir_listings or not write_paths:
        return False
    for write in write_paths:
        parent = _parent_dir(write)
        if parent is not None and parent in dir_listings:
            return True
    return False


def evaluate_action_freshness(
    actions: Iterable[Mapping[str, Any]],
    context: Mapping[str, Any] | None,
) -> FreshnessReport:
    """Evaluate freshness for each candidate action in execution order.

    Returns ``FreshnessReport(available=False, statuses={})`` when read or
    authority write observations are absent so callers can fall back cleanly to
    legacy heuristics.
    """
    if not isinstance(context, Mapping):
        return FreshnessReport(available=False, statuses={})
    action_reads = context.get("action_reads")
    authority_suffix = context.get("authority_suffix")
    if not isinstance(action_reads, Mapping) or not isinstance(authority_suffix, Mapping):
        return FreshnessReport(available=False, statuses={})
    authority_writes = authority_suffix.get("action_writes")
    if not isinstance(authority_writes, Mapping):
        return FreshnessReport(available=False, statuses={})

    auth_writes_paths = _str_set(authority_writes.get("paths"))
    auth_writes_truncated = bool(authority_writes.get("truncated")) or bool(
        authority_suffix.get("truncated")
    )

    unchanged = context.get("unchanged_overlaps")
    unchanged_files = _str_set(unchanged.get("files")) if isinstance(unchanged, Mapping) else set()
    unchanged_dirs = _str_set(unchanged.get("dirs")) if isinstance(unchanged, Mapping) else set()
    effective_auth_file_writes = auth_writes_paths - unchanged_files

    reads_by_action = _index_by_action(action_reads)
    writes_by_action = _index_by_action(context.get("action_writes"))

    tainted_writes: set[str] = set()
    tainted_writes_truncated = False
    statuses: dict[str, str] = {}

    for action in actions:
        if not isinstance(action, Mapping):
            continue
        action_id = action.get("action_id")
        if not isinstance(action_id, str) or not action_id:
            continue

        has_writes = (
            auth_writes_truncated
            or bool(auth_writes_paths)
            or tainted_writes_truncated
            or bool(tainted_writes)
        )
        if not has_writes:
            statuses[action_id] = FRESH
            continue

        read_rec = reads_by_action.get(action_id)
        if read_rec is None or bool(read_rec.get("truncated", True)):
            status = UNKNOWN
        elif auth_writes_truncated or tainted_writes_truncated:
            status = TAINTED
        else:
            read_paths = _str_set(read_rec.get("paths"))
            read_dirs = _str_set(read_rec.get("dir_listings"))
            auth_conflict = _paths_overlap(
                read_paths, effective_auth_file_writes
            ) or _dir_listings_overlap(read_dirs - unchanged_dirs, auth_writes_paths)
            tainted_conflict = _paths_overlap(
                read_paths, tainted_writes
            ) or _dir_listings_overlap(read_dirs, tainted_writes)
            status = TAINTED if (auth_conflict or tainted_conflict) else FRESH

        statuses[action_id] = status
        if status in (TAINTED, UNKNOWN):
            write_rec = writes_by_action.get(action_id)
            if write_rec is not None:
                if bool(write_rec.get("truncated")):
                    tainted_writes_truncated = True
                else:
                    tainted_writes.update(_str_set(write_rec.get("paths")))

    return FreshnessReport(available=True, statuses=statuses)


__all__ = [
    "FRESH",
    "TAINTED",
    "UNKNOWN",
    "FreshnessReport",
    "evaluate_action_freshness",
]
