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


def _get(obj: Any, key: str, default: Any = None) -> Any:
    if obj is None:
        return default
    if isinstance(obj, Mapping):
        return obj.get(key, default)
    return getattr(obj, key, default)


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


def _index_by_action(section: Any) -> dict[str, Any]:
    if section is None:
        return {}
    by_action = _get(section, "by_action")
    if not isinstance(by_action, (list, tuple)):
        return {}
    indexed: dict[str, Any] = {}
    for record in by_action:
        action_id = _get(record, "action_id")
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


def evaluate_freshness(
    actions: Iterable[Any],
    *,
    action_reads: Any,
    authority_suffix: Any,
    action_writes: Any = None,
    unchanged_overlaps: Any = None,
) -> FreshnessReport:
    """Evaluate freshness for each candidate action in execution order."""
    if action_reads is None or authority_suffix is None:
        return FreshnessReport(available=False, statuses={})
    authority_writes = _get(authority_suffix, "action_writes")
    if authority_writes is None:
        return FreshnessReport(available=False, statuses={})

    auth_writes_paths = _str_set(_get(authority_writes, "paths"))
    auth_writes_truncated = bool(_get(authority_writes, "truncated")) or bool(
        _get(authority_suffix, "truncated")
    )

    unchanged_files = _str_set(_get(unchanged_overlaps, "files")) if unchanged_overlaps is not None else set()
    unchanged_dirs = _str_set(_get(unchanged_overlaps, "dirs")) if unchanged_overlaps is not None else set()
    effective_auth_file_writes = auth_writes_paths - unchanged_files

    reads_by_action = _index_by_action(action_reads)
    writes_by_action = _index_by_action(action_writes)

    tainted_writes: set[str] = set()
    tainted_writes_truncated = False
    statuses: dict[str, str] = {}

    for action in actions:
        action_id = _get(action, "action_id")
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
        if read_rec is None or bool(_get(read_rec, "truncated", True)):
            status = UNKNOWN
        elif auth_writes_truncated or tainted_writes_truncated:
            status = TAINTED
        else:
            read_paths = _str_set(_get(read_rec, "paths"))
            read_dirs = _str_set(_get(read_rec, "dir_listings"))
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
                if bool(_get(write_rec, "truncated")):
                    tainted_writes_truncated = True
                else:
                    tainted_writes.update(_str_set(_get(write_rec, "paths")))

    return FreshnessReport(available=True, statuses=statuses)


def evaluate_action_freshness(
    actions: Iterable[Any],
    context: Mapping[str, Any] | None,
) -> FreshnessReport:
    """Evaluate freshness from a raw context mapping."""
    if not isinstance(context, Mapping):
        return FreshnessReport(available=False, statuses={})
    return evaluate_freshness(
        actions,
        action_reads=context.get("action_reads"),
        authority_suffix=context.get("authority_suffix"),
        action_writes=context.get("action_writes"),
        unchanged_overlaps=context.get("unchanged_overlaps"),
    )


__all__ = [
    "FRESH",
    "TAINTED",
    "UNKNOWN",
    "FreshnessReport",
    "evaluate_action_freshness",
    "evaluate_freshness",
]
