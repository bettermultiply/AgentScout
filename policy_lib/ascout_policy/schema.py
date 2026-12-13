"""Typed Python policy contract schema (verified against Rust contract.rs by unit tests)."""
from __future__ import annotations

from collections.abc import Iterator, Mapping, Sequence
from dataclasses import dataclass, field
from enum import Enum
from types import MappingProxyType
from typing import Any, Generic, Protocol, TypeVar, overload

T = TypeVar('T')
_EMPTY_MAP: Mapping[str, Any] = MappingProxyType({})


def _freeze_map(value: Any) -> Mapping[str, Any]:
    if not value:
        return _EMPTY_MAP
    if isinstance(value, MappingProxyType):
        return value
    if isinstance(value, Mapping):
        return MappingProxyType(dict(value))
    return _EMPTY_MAP


class _LazySeq(Sequence[T]):
    __slots__ = ('_raw', '_conv', '_cache')

    def __init__(self, raw: Sequence[Any], conv: Any) -> None:
        self._raw = raw
        self._conv = conv
        self._cache: dict[int, T] = {}

    def __len__(self) -> int:
        return len(self._raw)

    @overload
    def __getitem__(self, index: int) -> T: ...
    @overload
    def __getitem__(self, index: slice) -> tuple[T, ...]: ...
    def __getitem__(self, index: int | slice) -> T | tuple[T, ...]:
        if isinstance(index, slice):
            return tuple(self[i] for i in range(*index.indices(len(self._raw))))
        if index < 0:
            index += len(self._raw)
        if index < 0 or index >= len(self._raw):
            raise IndexError(index)
        cached = self._cache.get(index)
        if cached is None:
            cached = self._conv(self._raw[index])
            self._cache[index] = cached
        return cached

    def __iter__(self) -> Iterator[T]:
        for i in range(len(self._raw)):
            yield self[i]

    def __reversed__(self) -> Iterator[T]:
        for i in range(len(self._raw) - 1, -1, -1):
            yield self[i]

    def __bool__(self) -> bool:
        return bool(self._raw)


class _PerBranchMap(Mapping[str, T]):
    __slots__ = ('_raw', '_conv', '_cache')

    def __init__(self, raw: Mapping[str, Any], conv: Any) -> None:
        self._raw = raw
        self._conv = conv
        self._cache: dict[str, T] = {}

    def __getitem__(self, key: str) -> T:
        if key not in self._raw:
            raise KeyError(key)
        cached = self._cache.get(key)
        if cached is None:
            cached = self._conv(self._raw[key])
            self._cache[key] = cached
        return cached

    def __iter__(self) -> Iterator[str]:
        return iter(self._raw)

    def __len__(self) -> int:
        return len(self._raw)


class ActionStatus(str, Enum):
    SUCCEEDED = 'succeeded'
    FAILED = 'failed'
    CANCELLED = 'cancelled'
    TIMED_OUT = 'timed_out'


class Phase(str, Enum):
    MODEL_INFERENCE = 'model_inference'
    TOOL_EXECUTION = 'tool_execution'
    NLE_ACTION = 'nle_action'


class BranchStatusKind(str, Enum):
    RUNNING = 'running'
    BLOCKED = 'blocked'
    FINISHED = 'finished'
    PROMOTING = 'promoting'
    PROMOTED = 'promoted'
    DISCARDED = 'discarded'


class BlockedReason(str, Enum):
    EXTENT_REACHED = 'extent_reached'
    REBALANCED = 'rebalanced'
    EFFECT_GATE = 'effect_gate'
    EFFECT_WRITE_HELD = 'effect_write_held'


class Extent(str, Enum):
    CONTINUE = 'continue'
    STOP = 'stop'


class EffectMode(str, Enum):
    ALLOW = 'allow'
    DENY = 'deny'
    BLOCK = 'block'
    SIMULATE = 'simulate'


class MatchVerdict(str, Enum):
    COMPATIBLE = 'compatible'
    INCOMPATIBLE = 'incompatible'
    INDETERMINATE = 'indeterminate'
    ERROR = 'error'


class RebalanceOp(str, Enum):
    PAUSE = 'pause'
    RESUME = 'resume'
    PREEMPT = 'preempt'





class PolicyState(Mapping[str, Any]):
    __slots__ = ('_data',)

    def __init__(self, data: Mapping[str, Any] | None = None) -> None:
        self._data = _freeze_map(data)

    def __getitem__(self, key: str) -> Any:
        return self._data[key]

    def __iter__(self) -> Iterator[str]:
        return iter(self._data)

    def __len__(self) -> int:
        return len(self._data)


class Capabilities(Protocol):
    def model_complete(self, request: dict[str, Any]) -> dict[str, Any]: ...
    def record_read(self, key: str) -> Any: ...
    def record_write(self, key: str, value: Any) -> Any: ...
    def record_delete(self, key: str) -> bool: ...
    def record_list(self, prefix: str | None = None) -> list[str]: ...


PerBranch = _PerBranchMap


def _enum_opt(cls: type[Enum], val: Any) -> Any:
    if val is None or isinstance(val, cls):
        return val
    try:
        return cls(val)
    except ValueError:
        return val


def _extract_output_text(raw: Mapping[str, Any]) -> str:
    if 'output_text' in raw and raw['output_text'] is not None:
        return str(raw['output_text'])
    if 'content' in raw and isinstance(raw['content'], str):
        return raw['content']
    res = raw.get('result')
    if isinstance(res, str):
        return res
    if isinstance(res, Mapping):
        content = res.get('content', res.get('payload', ''))
        if isinstance(content, list):
            return '\n'.join(str(p.get('text', '')) for p in content if isinstance(p, Mapping) and p.get('type') == 'text')
        return str(content or '')
    return ''


def _extract_exit_code(raw: Mapping[str, Any]) -> int | None:
    if 'exit_code' in raw:
        return raw['exit_code']
    res = raw.get('result')
    if isinstance(res, Mapping):
        if 'exit_code' in res:
            return res['exit_code']
        details = res.get('details')
        if isinstance(details, Mapping):
            return details.get('exitCode')
    return None


@dataclass(frozen=True, slots=True)
class ToolRecord:
    action_id: str
    kind: str
    tool_name: str | None
    status: ActionStatus | str | None
    arguments: Mapping[str, Any]
    exit_code: int | None
    output_text: str
    is_error: bool | None
    timestamp_ms: int
    started_at_ms: int | None
    role: str | None = None
    custom_type: str | None = None
    content: str = ''
    result: Any = None
    evidence: Any = None
    source_branch_id: str | None = None
    notification: str | None = None

    @classmethod
    def _from_raw(cls, raw: Any) -> ToolRecord:
        if isinstance(raw, ToolRecord):
            return raw
        if not isinstance(raw, Mapping):
            return cls('', '', None, None, _EMPTY_MAP, None, '', None, 0, None)
        kind = str(raw.get('kind') or raw.get('action_kind') or raw.get('role') or '')
        tool_name = raw.get('tool_name') or raw.get('name')
        return cls(
            action_id=str(raw.get('action_id') or ''),
            kind=kind,
            tool_name=str(tool_name) if tool_name is not None else None,
            status=_enum_opt(ActionStatus, raw.get('status')),
            arguments=_freeze_map(raw.get('arguments') if raw.get('arguments') is not None else raw.get('input')),
            exit_code=_extract_exit_code(raw),
            output_text=_extract_output_text(raw),
            is_error=raw.get('is_error'),
            timestamp_ms=int(raw.get('timestamp_ms') or 0),
            started_at_ms=raw.get('started_at_ms'),
            role=raw.get('role'),
            custom_type=raw.get('custom_type'),
            content=str(raw.get('content') or ''),
            result=raw.get('result') if raw.get('result') is not None else raw.get('output'),
            evidence=raw.get('evidence'),
            source_branch_id=raw.get('source_branch_id'),
            notification=raw.get('notification'),
        )


History = _LazySeq[ToolRecord]


@dataclass(frozen=True, slots=True)
class MountWrites:
    paths: tuple[str, ...]
    publish: bool | None = None

    @classmethod
    def _from_raw(cls, raw: Any, default_publish: bool | None = None) -> MountWrites:
        if isinstance(raw, MountWrites):
            return raw
        if not isinstance(raw, Mapping):
            return cls((), default_publish)
        pub = raw.get('publish')
        return cls(
            paths=tuple(raw.get('paths') or ()),
            publish=bool(pub) if pub is not None else default_publish,
        )


def _merge_mount_paths(
    mounts: Mapping[str, Any],
    fallback: tuple[str, ...],
    *,
    publish_filter: bool | None = None,
) -> tuple[str, ...]:
    if not mounts:
        return fallback if publish_filter is not False else ()
    selected = [
        m.paths
        for m in mounts.values()
        if (
            publish_filter is None
            or (publish_filter is True and m.publish is not False)
            or (publish_filter is False and m.publish is False)
        )
    ]
    if not selected:
        return ()
    if len(selected) == 1:
        return selected[0]
    return tuple(sorted({p for group in selected for p in group}))


def _merge_mount_dirs(mounts: Mapping[str, Any], fallback: tuple[str, ...]) -> tuple[str, ...]:
    if not mounts:
        return fallback
    selected = [m.dirs for m in mounts.values() if m.dirs]
    if not selected:
        return ()
    if len(selected) == 1:
        return selected[0]
    return tuple(sorted({d for group in selected for d in group}))


@dataclass(frozen=True, slots=True)
class ActionWriteRecord:
    action_id: str
    mounts: Mapping[str, MountWrites] = field(default_factory=lambda: _EMPTY_MAP)
    truncated: bool = False
    _legacy_paths: tuple[str, ...] = ()

    @property
    def paths(self) -> tuple[str, ...]:
        return _merge_mount_paths(self.mounts, self._legacy_paths)

    @property
    def published_paths(self) -> tuple[str, ...]:
        return _merge_mount_paths(self.mounts, self._legacy_paths, publish_filter=True)

    @property
    def unpublished_paths(self) -> tuple[str, ...]:
        return _merge_mount_paths(self.mounts, self._legacy_paths, publish_filter=False)

    @classmethod
    def _from_raw(
        cls,
        raw: Any,
        mount_publish: Mapping[str, bool] | None = None,
    ) -> ActionWriteRecord:
        if isinstance(raw, ActionWriteRecord):
            return raw
        if not isinstance(raw, Mapping):
            return cls('')
        raw_mounts = raw.get('mounts')
        mounts: Mapping[str, MountWrites] = _EMPTY_MAP
        if isinstance(raw_mounts, Mapping) and raw_mounts:
            mounts = MappingProxyType({
                str(k): MountWrites._from_raw(
                    v,
                    mount_publish.get(str(k)) if mount_publish is not None else None,
                )
                for k, v in raw_mounts.items()
            })
        legacy = tuple(raw.get('paths') or ()) if not mounts else ()
        return cls(
            action_id=str(raw.get('action_id') or ''),
            mounts=mounts,
            truncated=bool(raw.get('truncated', False)),
            _legacy_paths=legacy,
        )


@dataclass(frozen=True, slots=True)
class ActionWrites:
    mounts: Mapping[str, MountWrites] = field(default_factory=lambda: _EMPTY_MAP)
    by_action: Sequence[ActionWriteRecord] = ()
    truncated: bool = False
    _legacy_paths: tuple[str, ...] = ()

    @property
    def paths(self) -> tuple[str, ...]:
        return _merge_mount_paths(self.mounts, self._legacy_paths)

    @property
    def published_paths(self) -> tuple[str, ...]:
        return _merge_mount_paths(self.mounts, self._legacy_paths, publish_filter=True)

    @property
    def unpublished_paths(self) -> tuple[str, ...]:
        return _merge_mount_paths(self.mounts, self._legacy_paths, publish_filter=False)

    @classmethod
    def _from_raw(cls, raw: Any) -> ActionWrites:
        if isinstance(raw, ActionWrites):
            return raw
        if not isinstance(raw, Mapping):
            return cls()
        raw_mounts = raw.get('mounts')
        mounts: Mapping[str, MountWrites] = _EMPTY_MAP
        mount_publish: dict[str, bool] = {}
        if isinstance(raw_mounts, Mapping) and raw_mounts:
            parsed: dict[str, MountWrites] = {}
            for k, v in raw_mounts.items():
                mk = str(k)
                mw = MountWrites._from_raw(v)
                parsed[mk] = mw
                if mw.publish is not None:
                    mount_publish[mk] = mw.publish
            mounts = MappingProxyType(parsed)
        legacy = tuple(raw.get('paths') or ()) if not mounts else ()
        return cls(
            mounts=mounts,
            by_action=_LazySeq(
                raw.get('by_action') or (),
                lambda item: ActionWriteRecord._from_raw(item, mount_publish),
            ),
            truncated=bool(raw.get('truncated', False)),
            _legacy_paths=legacy,
        )


@dataclass(frozen=True, slots=True)
class MountReads:
    paths: tuple[str, ...]
    dirs: tuple[str, ...] = ()
    publish: bool | None = None

    @property
    def dir_listings(self) -> tuple[str, ...]:
        return self.dirs

    @classmethod
    def _from_raw(cls, raw: Any, default_publish: bool | None = None) -> MountReads:
        if isinstance(raw, MountReads):
            return raw
        if not isinstance(raw, Mapping):
            return cls((), (), default_publish)
        pub = raw.get('publish')
        return cls(
            paths=tuple(raw.get('paths') or ()),
            dirs=tuple(raw.get('dir_listings') or raw.get('dirs') or ()),
            publish=bool(pub) if pub is not None else default_publish,
        )


@dataclass(frozen=True, slots=True)
class ActionReadRecord:
    action_id: str
    mounts: Mapping[str, MountReads] = field(default_factory=lambda: _EMPTY_MAP)
    truncated: bool = False
    _legacy_paths: tuple[str, ...] = ()
    _legacy_dirs: tuple[str, ...] = ()

    @property
    def paths(self) -> tuple[str, ...]:
        return _merge_mount_paths(self.mounts, self._legacy_paths)

    @property
    def published_paths(self) -> tuple[str, ...]:
        return _merge_mount_paths(self.mounts, self._legacy_paths, publish_filter=True)

    @property
    def unpublished_paths(self) -> tuple[str, ...]:
        return _merge_mount_paths(self.mounts, self._legacy_paths, publish_filter=False)

    @property
    def dirs(self) -> tuple[str, ...]:
        return _merge_mount_dirs(self.mounts, self._legacy_dirs)

    @property
    def dir_listings(self) -> tuple[str, ...]:
        return self.dirs

    @classmethod
    def _from_raw(
        cls,
        raw: Any,
        mount_publish: Mapping[str, bool] | None = None,
    ) -> ActionReadRecord:
        if isinstance(raw, ActionReadRecord):
            return raw
        if not isinstance(raw, Mapping):
            return cls('')
        raw_mounts = raw.get('mounts')
        mounts: Mapping[str, MountReads] = _EMPTY_MAP
        if isinstance(raw_mounts, Mapping) and raw_mounts:
            mounts = MappingProxyType({
                str(k): MountReads._from_raw(
                    v,
                    mount_publish.get(str(k)) if mount_publish is not None else None,
                )
                for k, v in raw_mounts.items()
            })
        legacy_paths = tuple(raw.get('paths') or ()) if not mounts else ()
        legacy_dirs = tuple(raw.get('dir_listings') or raw.get('dirs') or ()) if not mounts else ()
        return cls(
            action_id=str(raw.get('action_id') or ''),
            mounts=mounts,
            truncated=bool(raw.get('truncated', False)),
            _legacy_paths=legacy_paths,
            _legacy_dirs=legacy_dirs,
        )


@dataclass(frozen=True, slots=True)
class ActionReads:
    mounts: Mapping[str, MountReads] = field(default_factory=lambda: _EMPTY_MAP)
    by_action: Sequence[ActionReadRecord] = ()
    truncated: bool = False
    _legacy_paths: tuple[str, ...] = ()
    _legacy_dirs: tuple[str, ...] = ()

    @property
    def paths(self) -> tuple[str, ...]:
        return _merge_mount_paths(self.mounts, self._legacy_paths)

    @property
    def published_paths(self) -> tuple[str, ...]:
        return _merge_mount_paths(self.mounts, self._legacy_paths, publish_filter=True)

    @property
    def unpublished_paths(self) -> tuple[str, ...]:
        return _merge_mount_paths(self.mounts, self._legacy_paths, publish_filter=False)

    @property
    def dirs(self) -> tuple[str, ...]:
        return _merge_mount_dirs(self.mounts, self._legacy_dirs)

    @property
    def dir_listings(self) -> tuple[str, ...]:
        return self.dirs

    @classmethod
    def _from_raw(cls, raw: Any) -> ActionReads:
        if isinstance(raw, ActionReads):
            return raw
        if not isinstance(raw, Mapping):
            return cls()
        raw_mounts = raw.get('mounts')
        mounts: Mapping[str, MountReads] = _EMPTY_MAP
        mount_publish: dict[str, bool] = {}
        if isinstance(raw_mounts, Mapping) and raw_mounts:
            parsed: dict[str, MountReads] = {}
            for k, v in raw_mounts.items():
                mk = str(k)
                mr = MountReads._from_raw(v)
                parsed[mk] = mr
                if mr.publish is not None:
                    mount_publish[mk] = mr.publish
            mounts = MappingProxyType(parsed)
        legacy_paths = tuple(raw.get('paths') or ()) if not mounts else ()
        legacy_dirs = tuple(raw.get('dir_listings') or raw.get('dirs') or ()) if not mounts else ()
        return cls(
            mounts=mounts,
            by_action=_LazySeq(
                raw.get('by_action') or (),
                lambda item: ActionReadRecord._from_raw(item, mount_publish),
            ),
            truncated=bool(raw.get('truncated', False)),
            _legacy_paths=legacy_paths,
            _legacy_dirs=legacy_dirs,
        )


@dataclass(frozen=True, slots=True)
class UnchangedOverlaps:
    files: tuple[str, ...]
    dirs: tuple[str, ...]

    @classmethod
    def _from_raw(cls, raw: Any) -> UnchangedOverlaps:
        if isinstance(raw, UnchangedOverlaps):
            return raw
        if not isinstance(raw, Mapping):
            return cls((), ())
        return cls(files=tuple(raw.get('files') or ()), dirs=tuple(raw.get('dirs') or ()))


@dataclass(frozen=True, slots=True)
class ActionFreshness:
    available: bool
    statuses: Mapping[str, str]

    def status(self, action_id: str | None) -> str | None:
        if not self.available or action_id is None:
            return None
        return self.statuses.get(action_id)

    def is_fresh(self, action_id: str | None) -> bool:
        return self.status(action_id) == 'fresh'

    def is_tainted(self, action_id: str | None) -> bool:
        return self.status(action_id) == 'tainted'

    def is_unknown(self, action_id: str | None) -> bool:
        return self.status(action_id) == 'unknown'

    @classmethod
    def _from_raw(cls, raw: Any) -> ActionFreshness:
        if isinstance(raw, ActionFreshness):
            return raw
        if not isinstance(raw, Mapping):
            return cls(False, _EMPTY_MAP)
        raw_statuses = raw.get('statuses')
        statuses = (
            MappingProxyType({str(k): str(v) for k, v in raw_statuses.items()})
            if isinstance(raw_statuses, Mapping) and raw_statuses
            else _EMPTY_MAP
        )
        return cls(available=bool(raw.get('available', False)), statuses=statuses)


@dataclass(frozen=True, slots=True)
class UserTask:
    prompts: tuple[str, ...]

    @classmethod
    def _from_raw(cls, raw: Any) -> UserTask:
        if isinstance(raw, UserTask):
            return raw
        return cls(prompts=tuple((raw or {}).get('prompts') or ()))


@dataclass(frozen=True, slots=True)
class BranchView:
    branch_id: str
    is_candidate: bool
    assumption_depth: int
    steps_completed: int
    tool_counts: Mapping[str, Mapping[str, int]]
    recent_actions: Sequence[ToolRecord]
    status: BranchStatusKind | str | None = None
    blocked_reason: BlockedReason | str | None = None
    execution_position: Mapping[str, Any] = field(default_factory=lambda: _EMPTY_MAP)
    execution_state: Mapping[str, Any] = field(default_factory=lambda: _EMPTY_MAP)

    @classmethod
    def _from_raw(cls, raw: Any) -> BranchView:
        if isinstance(raw, BranchView):
            return raw
        if not isinstance(raw, Mapping):
            return cls('', False, 0, 0, _EMPTY_MAP, ())
        return cls(
            branch_id=str(raw.get('branch_id') or ''),
            is_candidate=bool(raw.get('is_candidate', raw.get('role') == 'candidate')),
            assumption_depth=int(raw.get('assumption_depth', len(raw.get('assumption_set') or ()))),
            steps_completed=int(raw.get('steps_completed', 0)),
            tool_counts=_freeze_map(raw.get('tool_counts')),
            recent_actions=_LazySeq(raw.get('recent_actions') or (), ToolRecord._from_raw),
            status=_enum_opt(BranchStatusKind, raw.get('status')),
            blocked_reason=_enum_opt(BlockedReason, raw.get('blocked_reason')),
            execution_position=_freeze_map(raw.get('execution_position')),
            execution_state=_freeze_map(raw.get('execution_state')),
        )


@dataclass(frozen=True, slots=True)
class RuntimeView:
    tools: tuple[str, ...]
    features: tuple[str, ...]
    models: tuple[str, ...]
    capabilities: Mapping[str, Any]

    @classmethod
    def _from_raw(cls, raw: Any) -> RuntimeView:
        if isinstance(raw, RuntimeView):
            return raw
        raw = raw or {}
        return cls(
            tools=tuple(raw.get('tools') or ()),
            features=tuple(raw.get('features') or ()),
            models=tuple(raw.get('models') or ()),
            capabilities=_freeze_map(raw.get('capabilities')),
        )


@dataclass(frozen=True, slots=True)
class CandidateSummary:
    branch_id: str
    chance_id: str | None
    status: BranchStatusKind | str
    blocked_reason: BlockedReason | str | None
    speculation_kind: str | None
    proposal_provenance: Mapping[str, Any] | None
    yielded: bool
    active_tools: tuple[Mapping[str, Any], ...]
    assumption_depth: int
    usage: Mapping[str, Any]
    started_at_ms: int = 0
    base_chance_id: str | None = None
    tool_counts: Mapping[str, int] = field(default_factory=lambda: _EMPTY_MAP)

    @classmethod
    def _from_raw(cls, raw: Any) -> CandidateSummary:
        if isinstance(raw, CandidateSummary):
            return raw
        raw = raw or {}
        return cls(
            branch_id=str(raw.get('branch_id') or ''),
            chance_id=raw.get('chance_id'),
            status=_enum_opt(BranchStatusKind, raw.get('status') or 'running'),
            blocked_reason=_enum_opt(BlockedReason, raw.get('blocked_reason')),
            speculation_kind=raw.get('speculation_kind'),
            proposal_provenance=_freeze_map(raw.get('proposal_provenance')) if raw.get('proposal_provenance') is not None else None,
            yielded=bool(raw.get('yielded', False)),
            active_tools=tuple(raw.get('active_tools') or ()),
            assumption_depth=int(raw.get('assumption_depth', 0)),
            usage=_freeze_map(raw.get('usage')),
            started_at_ms=int(raw.get('started_at_ms', 0) or 0),
            base_chance_id=raw.get('base_chance_id'),
            tool_counts=_freeze_map(raw.get('tool_counts')),
        )


@dataclass(frozen=True, slots=True)
class SchedulingView:
    active_candidate_count: int
    blocked_candidate_count: int
    pending_chance_count: int
    active_branches: Sequence[CandidateSummary]
    waiting_chance: bool = False
    authority_recent_actions: Sequence[ToolRecord] = ()
    authority_active_tools: Sequence[ToolRecord] = ()

    @classmethod
    def _from_raw(cls, raw: Any) -> SchedulingView:
        if isinstance(raw, SchedulingView):
            return raw
        raw = raw or {}
        branches_raw = raw.get('active_branches') if 'active_branches' in raw else raw.get('branches')
        return cls(
            active_candidate_count=int(raw.get('active_candidate_count', 0)),
            blocked_candidate_count=int(raw.get('blocked_candidate_count', 0)),
            pending_chance_count=int(raw.get('pending_chance_count', 0)),
            active_branches=_LazySeq(branches_raw or (), CandidateSummary._from_raw),
            waiting_chance=bool(raw.get('waiting_chance', False)),
            authority_recent_actions=_LazySeq(raw.get('authority_recent_actions') or (), ToolRecord._from_raw),
            authority_active_tools=_LazySeq(raw.get('authority_active_tools') or (), ToolRecord._from_raw),
        )


@dataclass(frozen=True, slots=True)
class AdmitOp:
    kind: str
    name: str | None
    arguments: Mapping[str, Any]
    action_id: str | None = None

    @classmethod
    def _from_raw(cls, raw: Any) -> AdmitOp:
        if isinstance(raw, AdmitOp):
            return raw
        return cls(
            kind=str(raw.get('kind') or ''),
            name=raw.get('name'),
            arguments=_freeze_map(raw.get('arguments')),
            action_id=raw.get('action_id'),
        )


@dataclass(frozen=True, slots=True)
class PendingChance:
    chance_id: str
    operation_id: str
    action_kind: str
    name: str | None
    assumption_depth: int
    speculation_kind: str | None
    parent_branch_id: str
    rule_name: str | None = None

    @classmethod
    def _from_raw(cls, raw: Any) -> PendingChance:
        if isinstance(raw, PendingChance):
            return raw
        return cls(
            chance_id=str(raw.get('chance_id') or ''),
            operation_id=str(raw.get('operation_id') or ''),
            action_kind=str(raw.get('action_kind') or ''),
            name=raw.get('name'),
            assumption_depth=int(raw.get('assumption_depth', 0)),
            speculation_kind=raw.get('speculation_kind'),
            parent_branch_id=str(raw.get('parent_branch_id') or ''),
            rule_name=raw.get('rule_name'),
        )


@dataclass(frozen=True, slots=True)
class Progress:
    steps_completed: int
    phase: Phase | str
    action_id: str | None = None
    tool_name: str | None = None
    arguments: Mapping[str, Any] = field(default_factory=lambda: _EMPTY_MAP)

    @classmethod
    def _from_raw(cls, raw: Any) -> Progress:
        if isinstance(raw, Progress):
            return raw
        return cls(
            steps_completed=int(raw.get('steps_completed', 0)),
            phase=_enum_opt(Phase, raw.get('phase') or ''),
            action_id=raw.get('action_id'),
            tool_name=raw.get('tool_name'),
            arguments=_freeze_map(raw.get('arguments')),
        )


@dataclass(frozen=True, slots=True)
class ResultFacts:
    last_action: ToolRecord
    completed_tools: Sequence[ToolRecord]

    @classmethod
    def _from_raw(cls, raw: Any) -> ResultFacts:
        if isinstance(raw, ResultFacts):
            return raw
        raw = raw or {}
        return cls(
            last_action=ToolRecord._from_raw(raw.get('last_action') or {}),
            completed_tools=_LazySeq(raw.get('completed_tools') or (), ToolRecord._from_raw),
        )


@dataclass(frozen=True, slots=True)
class SemanticFacts:
    workspace: str
    speculation_kind: str | None
    yielded: bool
    prediction_kind: str | None
    proposal_provenance: Mapping[str, Any] | None
    base_chance_id: str | None
    parent_steps_completed: int
    next_action: Mapping[str, Any] | None
    next_action_kind: str | None
    next_action_name: str | None
    arguments: Mapping[str, Any]

    @classmethod
    def _from_raw(cls, raw: Any) -> SemanticFacts:
        if isinstance(raw, SemanticFacts):
            return raw
        raw = raw or {}
        next_action_raw = raw.get('next_action')
        next_action_map = next_action_raw if isinstance(next_action_raw, Mapping) else {}
        return cls(
            workspace=str(raw.get('workspace') or ''),
            speculation_kind=raw.get('speculation_kind'),
            yielded=bool(raw.get('yielded', False)),
            prediction_kind=raw.get('prediction_kind'),
            proposal_provenance=_freeze_map(raw.get('proposal_provenance')) if raw.get('proposal_provenance') is not None else None,
            base_chance_id=raw.get('base_chance_id'),
            parent_steps_completed=int(raw.get('parent_steps_completed', 0)),
            next_action=_freeze_map(next_action_raw) if next_action_raw is not None else None,
            next_action_kind=raw.get('next_action_kind') or next_action_map.get('kind'),
            next_action_name=raw.get('next_action_name') or next_action_map.get('name'),
            arguments=_freeze_map(raw.get('arguments') if raw.get('arguments') is not None else next_action_map.get('arguments')),
        )


@dataclass(frozen=True, slots=True)
class ResourceCounters:
    model_inferences: int
    tool_executions: int
    failed_tools: int

    @classmethod
    def _from_raw(cls, raw: Any) -> ResourceCounters:
        if isinstance(raw, ResourceCounters):
            return raw
        raw = raw or {}
        return cls(
            model_inferences=int(raw.get('model_inferences', 0)),
            tool_executions=int(raw.get('tool_executions', 0)),
            failed_tools=int(raw.get('failed_tools', 0)),
        )


@dataclass(frozen=True, slots=True)
class EffectAction:
    kind: str
    tool: str | None
    arguments: Mapping[str, Any]
    action_id: str | None = None
    domain: str | None = None
    method: str | None = None

    @classmethod
    def _from_raw(cls, raw: Any) -> EffectAction:
        if isinstance(raw, EffectAction):
            return raw
        return cls(
            kind=str(raw.get('kind') or ''),
            tool=raw.get('tool'),
            arguments=_freeze_map(raw.get('arguments')),
            action_id=raw.get('action_id'),
            domain=raw.get('domain'),
            method=raw.get('method'),
        )


@dataclass(frozen=True, slots=True)
class ChanceInfo:
    chance_id: str
    operation_id: str
    kind: str
    action_kind: str
    name: str | None
    tool_name: str | None
    arguments: Mapping[str, Any]
    assumption_depth: int
    speculation_kind: str | None
    parent_branch_id: str

    @classmethod
    def _from_raw(cls, raw: Any) -> ChanceInfo:
        if isinstance(raw, ChanceInfo):
            return raw
        raw = raw or {}
        kind_val = str(raw.get('kind') or raw.get('action_kind') or '')
        name_val = raw.get('name') or raw.get('tool_name')
        return cls(
            chance_id=str(raw.get('chance_id') or ''),
            operation_id=str(raw.get('operation_id') or ''),
            kind=kind_val,
            action_kind=str(raw.get('action_kind') or kind_val),
            name=name_val,
            tool_name=raw.get('tool_name') or name_val,
            arguments=_freeze_map(raw.get('arguments')),
            assumption_depth=int(raw.get('assumption_depth', 0)),
            speculation_kind=raw.get('speculation_kind'),
            parent_branch_id=str(raw.get('parent_branch_id') or ''),
        )


@dataclass(frozen=True, slots=True)
class AssumptionRef:
    chance_id: str
    proposal_id: str

    @classmethod
    def _from_raw(cls, raw: Any) -> AssumptionRef:
        if isinstance(raw, AssumptionRef):
            return raw
        return cls(chance_id=str(raw['chance_id']), proposal_id=str(raw['proposal_id']))


@dataclass(frozen=True, slots=True)
class ProposalView:
    id: str
    payload: Any
    provenance: Mapping[str, Any] | None
    model_options: Mapping[str, Any] | None
    base_chance_id: str | None
    model: str | None = None
    thinking: str | None = None

    @property
    def label(self) -> str | None:
        return self.provenance.get('label') if isinstance(self.provenance, Mapping) else None

    @classmethod
    def _from_raw(cls, raw: Any) -> ProposalView:
        if isinstance(raw, ProposalView):
            return raw
        raw = raw or {}
        model_opts = raw.get('model_options')
        model_val = raw.get('model')
        if model_val is None and isinstance(model_opts, Mapping):
            model_val = model_opts.get('model')
        thinking_val = raw.get('thinking')
        if thinking_val is None and isinstance(model_opts, Mapping):
            thinking_val = model_opts.get('thinking')
        return cls(
            id=str(raw.get('id') or ''),
            payload=raw.get('payload'),
            provenance=_freeze_map(raw.get('provenance')) if raw.get('provenance') is not None else None,
            model_options=_freeze_map(model_opts) if model_opts is not None else None,
            base_chance_id=raw.get('base_chance_id'),
            model=model_val,
            thinking=thinking_val,
        )


@dataclass(frozen=True, slots=True)
class MatchResult:
    verdict: MatchVerdict | str
    reusable_tools: tuple[ToolReuse, ...] = ()
    salvageable_results: tuple[DeliveredResult, ...] = ()
    details: Mapping[str, Any] | None = None

    @property
    def premise_compatible(self) -> bool:
        return self.verdict == MatchVerdict.COMPATIBLE

    @classmethod
    def _from_raw(cls, raw: Any) -> MatchResult | None:
        if raw is None or isinstance(raw, MatchResult):
            return raw
        reusable = tuple(
            ToolReuse(
                source_action_id=str(item['source_action_id']),
                target_action_id=str(item['target_action_id']),
                arguments=_freeze_map(item['arguments']) if item.get('arguments') is not None else None,
                output_position=item.get('output_position'),
            )
            for item in (raw.get('reusable_tools') or ())
        )
        salvageable = tuple(
            DeliveredResult(
                id=str(item['id']),
                notification=str(item['notification']),
                files=tuple(item['files']) if 'files' in item and item['files'] is not None else None,
            )
            for item in (raw.get('salvageable_results') or ())
        )
        return cls(
            verdict=_enum_opt(MatchVerdict, raw.get('verdict') or 'indeterminate'),
            reusable_tools=reusable,
            salvageable_results=salvageable,
            details=_freeze_map(raw.get('details')) if raw.get('details') is not None else None,
        )


@dataclass(frozen=True, slots=True)
class CandidateFacts:
    branch: BranchView
    yielded: bool
    yielded_action_ids: tuple[str, ...]
    reused_source_actions: tuple[str, ...]
    active_tools: tuple[Mapping[str, Any], ...]
    action_id: str
    action_kind: str | None
    status: ActionStatus | str | None
    speculation_kind: str | None
    model: str | None
    result: Any
    evidence: Any
    usage: Mapping[str, Any]
    tool_calls: tuple[Mapping[str, Any], ...]
    pairing: Mapping[str, Any]
    full_acceptance_eligible: bool = False
    reattached: bool = False
    tool_reuse_eligible: bool = False
    round_boundary: bool = False
    arguments: Mapping[str, Any] = field(default_factory=lambda: _EMPTY_MAP)
    claimed_targets: tuple[str, ...] = ()

    @classmethod
    def _from_raw(cls, raw: Any) -> CandidateFacts:
        if isinstance(raw, CandidateFacts):
            return raw
        raw = raw or {}
        return cls(
            branch=BranchView._from_raw(raw.get('branch')),
            yielded=bool(raw.get('yielded', False)),
            yielded_action_ids=tuple(raw.get('yielded_action_ids') or ()),
            reused_source_actions=tuple(raw.get('reused_source_actions') or ()),
            active_tools=tuple(raw.get('active_tools') or ()),
            action_id=str(raw.get('action_id') or ''),
            action_kind=raw.get('action_kind'),
            status=_enum_opt(ActionStatus, raw.get('status')),
            speculation_kind=raw.get('speculation_kind'),
            model=raw.get('model'),
            result=raw.get('result'),
            evidence=raw.get('evidence'),
            usage=_freeze_map(raw.get('usage')),
            tool_calls=tuple(raw.get('tool_calls') or ()),
            pairing=_freeze_map(raw.get('pairing')),
            full_acceptance_eligible=bool(raw.get('full_acceptance_eligible', False)),
            reattached=bool(raw.get('reattached', False)),
            tool_reuse_eligible=bool(raw.get('tool_reuse_eligible', False)),
            round_boundary=bool(raw.get('round_boundary', False)),
            arguments=_freeze_map(raw.get('arguments')),
            claimed_targets=tuple(raw.get('claimed_targets') or ()),
        )


@dataclass(frozen=True, slots=True)
class DisposeCandidate:
    branch_id: str
    operation_id: str
    proposal: ProposalView
    resolution: str
    match: MatchResult | None
    yielded: bool
    is_finished: bool
    candidate: CandidateFacts
    candidate_results: Sequence[ToolRecord]
    usage: Mapping[str, Any]
    action_writer_conflicts: Mapping[str, tuple[str, ...]] = field(default_factory=lambda: _EMPTY_MAP)

    def conflicts_with_writer(self, action_id: str, writer_branch_id: str | None) -> bool:
        if not writer_branch_id:
            return False
        return writer_branch_id in (self.action_writer_conflicts.get(action_id) or ())

    @classmethod
    def _from_raw(cls, raw: Any) -> DisposeCandidate:
        if isinstance(raw, DisposeCandidate):
            return raw
        raw_conflicts = raw.get('action_writer_conflicts')
        conflicts = (
            MappingProxyType({str(k): tuple(str(w) for w in v) for k, v in raw_conflicts.items()})
            if isinstance(raw_conflicts, Mapping) and raw_conflicts
            else _EMPTY_MAP
        )
        return cls(
            branch_id=str(raw['branch_id']),
            operation_id=str(raw.get('operation_id') or ''),
            proposal=ProposalView._from_raw(raw.get('proposal')),
            resolution=str(raw.get('resolution') or ''),
            match=MatchResult._from_raw(raw.get('match')),
            yielded=bool(raw.get('yielded', False)),
            is_finished=bool(raw.get('is_finished', False)),
            candidate=CandidateFacts._from_raw(raw.get('candidate')),
            candidate_results=_LazySeq(raw.get('candidate_results') or (), ToolRecord._from_raw),
            usage=_freeze_map(raw.get('usage')),
            action_writer_conflicts=conflicts,
        )


@dataclass(frozen=True, slots=True)
class AuthoritySuffix:
    fork_operation_id: str | None
    completed_actions: Sequence[ToolRecord]
    active_actions: tuple[Mapping[str, Any], ...]
    truncated: bool
    action_writes: ActionWrites | None

    @classmethod
    def _from_raw(cls, raw: Any) -> AuthoritySuffix:
        if isinstance(raw, AuthoritySuffix):
            return raw
        raw = raw or {}
        aw = raw.get('action_writes')
        return cls(
            fork_operation_id=raw.get('fork_operation_id'),
            completed_actions=_LazySeq(raw.get('completed_actions') or (), ToolRecord._from_raw),
            active_actions=tuple(raw.get('active_actions') or ()),
            truncated=bool(raw.get('truncated', False)),
            action_writes=ActionWrites._from_raw(aw) if aw is not None else None,
        )


@dataclass(frozen=True, slots=True)
class InFlightInference:
    action_id: str
    elapsed_ms: int
    output_chars: int
    output_tokens: int | None
    approx_tokens: int
    phase: str | None
    tool_names: tuple[str, ...]

    @classmethod
    def _from_raw(cls, raw: Any) -> InFlightInference | None:
        if raw is None or isinstance(raw, InFlightInference):
            return raw
        return cls(
            action_id=str(raw.get('action_id') or ''),
            elapsed_ms=int(raw.get('elapsed_ms', 0)),
            output_chars=int(raw.get('output_chars', 0)),
            output_tokens=raw.get('output_tokens'),
            approx_tokens=int(raw.get('approx_tokens', 0)),
            phase=raw.get('phase'),
            tool_names=tuple(raw.get('tool_names') or ()),
        )


@dataclass(frozen=True, slots=True)
class InFlightContent:
    thinking: str
    text: str
    toolcall: str
    truncated: bool

    @classmethod
    def _from_raw(cls, raw: Any) -> InFlightContent | None:
        if raw is None or isinstance(raw, InFlightContent):
            return raw
        return cls(
            thinking=str(raw.get('thinking') or ''),
            text=str(raw.get('text') or ''),
            toolcall=str(raw.get('toolcall') or ''),
            truncated=bool(raw.get('truncated', False)),
        )


@dataclass(frozen=True, slots=True)
class ModelUsage:
    branch: Mapping[str, Any]
    tree: Mapping[str, Any]

    @classmethod
    def _from_raw(cls, raw: Any) -> ModelUsage:
        if isinstance(raw, ModelUsage):
            return raw
        raw = raw or {}
        return cls(branch=_freeze_map(raw.get('branch')), tree=_freeze_map(raw.get('tree')))


@dataclass(frozen=True, slots=True)
class TaskSummary:
    task_id: str
    outcome: str
    reason: str | None
    started_at_ms: int
    finished_at_ms: int
    user_task: UserTask

    @classmethod
    def _from_raw(cls, raw: Any) -> TaskSummary:
        if isinstance(raw, TaskSummary):
            return raw
        raw = raw or {}
        return cls(
            task_id=str(raw.get('task_id') or ''),
            outcome=str(raw.get('outcome') or ''),
            reason=raw.get('reason'),
            started_at_ms=int(raw.get('started_at_ms', 0)),
            finished_at_ms=int(raw.get('finished_at_ms', 0)),
            user_task=UserTask._from_raw(raw.get('user_task')),
        )


@dataclass(frozen=True, slots=True)
class TaskEndMeta:
    workspace: str
    runtime: Mapping[str, Any] | None
    policy_name: str | None

    @classmethod
    def _from_raw(cls, raw: Any) -> TaskEndMeta:
        if isinstance(raw, TaskEndMeta):
            return raw
        raw = raw or {}
        return cls(
            workspace=str(raw.get('workspace') or ''),
            runtime=_freeze_map(raw.get('runtime')) if raw.get('runtime') is not None else None,
            policy_name=raw.get('policy_name'),
        )


# --- Output Primitives ---

def _serialize_value(value: Any) -> Any:
    if hasattr(value, 'to_dict') and callable(value.to_dict):
        return _serialize_value(value.to_dict())
    if isinstance(value, Enum):
        return value.value
    if isinstance(value, (list, tuple)):
        return [_serialize_value(item) for item in value]
    if isinstance(value, Mapping):
        return {k: _serialize_value(v) for k, v in value.items()}
    return value


@dataclass(frozen=True, slots=True)
class WithState(Generic[T]):
    result: T
    patch: Mapping[str, Any]

    def to_dict(self) -> dict[str, Any]:
        return {'result': _serialize_value(self.result), 'policy_state_patch': dict(self.patch)}


@dataclass(frozen=True, slots=True)
class ArgvPattern:
    program_basename: str
    args_prefix: tuple[str, ...] = ()

    def to_dict(self) -> dict[str, Any]:
        return {
            'program_basename': self.program_basename,
            'args_prefix': list(self.args_prefix),
        }


@dataclass(frozen=True, slots=True)
class ForkTrigger:
    patterns: tuple[ArgvPattern, ...]

    def to_dict(self) -> dict[str, Any]:
        return {
            'patterns': [
                p.to_dict() if hasattr(p, 'to_dict') else dict(p) for p in self.patterns
            ]
        }


class Admit:
    @staticmethod
    def recheck(ms: int) -> dict[str, Any]:
        return {'admit': False, 'recheck_after_ms': ms}

    @staticmethod
    def deferred(trigger: ForkTrigger | Mapping[str, Any]) -> dict[str, Any]:
        return {
            'admit': True,
            'fork_trigger': trigger.to_dict() if hasattr(trigger, 'to_dict') else dict(trigger),
        }


@dataclass(frozen=True, slots=True)
class Effect:
    mode: EffectMode
    reason: str | None = None

    def to_dict(self) -> dict[str, Any]:
        out: dict[str, Any] = {'mode': self.mode.value}
        if self.reason is not None:
            out['reason'] = self.reason
        return out

    @classmethod
    def allow(cls, reason: str | None = None) -> Effect:
        return cls(EffectMode.ALLOW, reason)

    @classmethod
    def deny(cls, reason: str | None = None) -> Effect:
        return cls(EffectMode.DENY, reason)

    @classmethod
    def block(cls, reason: str | None = None) -> Effect:
        return cls(EffectMode.BLOCK, reason)

    @classmethod
    def simulate(cls, reason: str | None = None) -> Effect:
        return cls(EffectMode.SIMULATE, reason)


@dataclass(frozen=True, slots=True)
class Match:
    verdict: MatchVerdict
    reusable_tools: Sequence[ToolReuse] = ()
    salvageable_results: Sequence[DeliveredResult] = ()
    details: Mapping[str, Any] | None = None

    def to_dict(self) -> dict[str, Any]:
        out: dict[str, Any] = {'verdict': self.verdict.value}
        if self.reusable_tools:
            out['reusable_tools'] = [t.to_dict() for t in self.reusable_tools]
        if self.salvageable_results:
            out['salvageable_results'] = [r.to_dict() for r in self.salvageable_results]
        if self.details is not None:
            out['details'] = dict(self.details)
        return out

    @classmethod
    def compatible(
        cls,
        details: Mapping[str, Any] | None = None,
        *,
        reusable_tools: Sequence[ToolReuse] = (),
        salvageable_results: Sequence[DeliveredResult] = (),
    ) -> Match:
        return cls(
            MatchVerdict.COMPATIBLE,
            reusable_tools=reusable_tools,
            salvageable_results=salvageable_results,
            details=details,
        )

    @classmethod
    def incompatible(
        cls,
        details: Mapping[str, Any] | None = None,
        *,
        reusable_tools: Sequence[ToolReuse] = (),
        salvageable_results: Sequence[DeliveredResult] = (),
    ) -> Match:
        return cls(
            MatchVerdict.INCOMPATIBLE,
            reusable_tools=reusable_tools,
            salvageable_results=salvageable_results,
            details=details,
        )

    @classmethod
    def indeterminate(
        cls,
        details: Mapping[str, Any] | None = None,
        *,
        reusable_tools: Sequence[ToolReuse] = (),
        salvageable_results: Sequence[DeliveredResult] = (),
    ) -> Match:
        return cls(
            MatchVerdict.INDETERMINATE,
            reusable_tools=reusable_tools,
            salvageable_results=salvageable_results,
            details=details,
        )

    @classmethod
    def error(cls, details: Mapping[str, Any] | None = None) -> Match:
        return cls(MatchVerdict.ERROR, details=details)


@dataclass(frozen=True, slots=True)
class RebalanceAction:
    branch_id: str
    action: RebalanceOp | str

    def to_dict(self) -> dict[str, Any]:
        op = self.action.value if isinstance(self.action, Enum) else self.action
        return {'branch_id': self.branch_id, 'action': op}


@dataclass(frozen=True, slots=True)
class ToolOutput:
    text: str
    is_error: bool = False

    def to_dict(self) -> dict[str, Any]:
        return {'content': [{'type': 'text', 'text': self.text}], 'isError': self.is_error}


@dataclass(frozen=True, slots=True)
class Provenance:
    source: str
    label: str
    confidence: float | None = None
    extra: Mapping[str, Any] | None = None

    def to_dict(self) -> dict[str, Any]:
        out: dict[str, Any] = {'source': self.source, 'label': self.label}
        if self.confidence is not None:
            out['confidence'] = self.confidence
        if self.extra is not None:
            out['extra'] = dict(self.extra)
        return out


@dataclass(frozen=True, slots=True)
class Proposal:
    payload: ToolOutput | Mapping[str, Any] | Any | None = None
    provenance: Provenance | None = None
    model: str | None = None
    thinking: str | None = None
    candidate_guidance: str | None = None
    base_chance_id: str | None = None

    def to_dict(self) -> dict[str, Any]:
        out: dict[str, Any] = {}
        if self.payload is not None:
            out['payload'] = self.payload.to_dict() if hasattr(self.payload, 'to_dict') else self.payload
        if self.provenance is not None:
            out['provenance'] = self.provenance.to_dict()
        for key in ('model', 'thinking', 'candidate_guidance', 'base_chance_id'):
            value = getattr(self, key)
            if value is not None:
                out[key] = value
        return out


@dataclass(frozen=True, slots=True)
class PredictBatch:
    proposals: Sequence[Proposal] = field(default_factory=list)

    def to_dict(self) -> dict[str, Any]:
        return {'generation': 'batch', 'proposals': [p.to_dict() for p in self.proposals]}


@dataclass(frozen=True, slots=True)
class Abstain:
    reason: str | None = None

    def to_dict(self) -> dict[str, Any]:
        return {'abstain': True, **({'reason': self.reason} if self.reason else {})}


@dataclass(frozen=True, slots=True)
class DeliveredResult:
    id: str
    notification: str
    files: Sequence[str] | None = None

    def to_dict(self) -> dict[str, Any]:
        out: dict[str, Any] = {'id': self.id, 'notification': self.notification}
        if self.files is not None:
            out['files'] = list(self.files)
        return out


@dataclass(frozen=True, slots=True)
class ToolReuse:
    source_action_id: str
    target_action_id: str
    arguments: Mapping[str, Any] | None = None
    output_position: str | None = None

    def to_dict(self) -> dict[str, Any]:
        out: dict[str, Any] = {
            'source_action_id': self.source_action_id,
            'target_action_id': self.target_action_id,
        }
        if self.arguments is not None:
            out['arguments'] = dict(self.arguments)
        if self.output_position is not None:
            out['output_position'] = self.output_position
        return out


@dataclass(frozen=True, slots=True)
class ModelOutput:
    kind: str
    tool_calls: Sequence[Mapping[str, Any]] | None = None
    text: str | None = None

    def to_dict(self) -> dict[str, Any]:
        if self.kind == 'tool_calls':
            return {'kind': 'tool_calls', 'tool_calls': [dict(c) for c in (self.tool_calls or ())]}
        return {'kind': 'text', 'text': self.text or ''}


@dataclass(frozen=True, slots=True)
class Promote:
    notification: str | None = None

    def to_dict(self) -> dict[str, Any]:
        out: dict[str, Any] = {'intent': 'Promote'}
        if self.notification is not None:
            out['notification'] = self.notification
        return out


@dataclass(frozen=True, slots=True)
class Salvage:
    results: Sequence[DeliveredResult] = ()
    reuse_tool_result: Sequence[ToolReuse] | None = None
    model_output: ModelOutput | Mapping[str, Any] | None = None

    def to_dict(self) -> dict[str, Any]:
        out: dict[str, Any] = {'intent': 'Salvage'}
        if self.results:
            out['results'] = [r.to_dict() for r in self.results]
        if self.reuse_tool_result is not None:
            out['reuse_tool_result'] = [t.to_dict() for t in self.reuse_tool_result]
        if self.model_output is not None:
            out['model_output'] = (
                self.model_output.to_dict()
                if hasattr(self.model_output, 'to_dict')
                else dict(self.model_output)
            )
        return out


@dataclass(frozen=True, slots=True)
class Yield:
    results: Sequence[DeliveredResult] = ()
    reuse_tool_result: Sequence[ToolReuse] | None = None

    def to_dict(self) -> dict[str, Any]:
        out: dict[str, Any] = {'intent': 'Yield'}
        if self.results:
            out['results'] = [r.to_dict() for r in self.results]
        if self.reuse_tool_result is not None:
            out['reuse_tool_result'] = [t.to_dict() for t in self.reuse_tool_result]
        return out


@dataclass(frozen=True, slots=True)
class Discard:
    def to_dict(self) -> dict[str, Any]:
        return {'intent': 'Discard'}


@dataclass(frozen=True, slots=True)
class Wait:
    def to_dict(self) -> dict[str, Any]:
        return {'intent': 'Wait'}


Disposition = Promote | Salvage | Yield | Discard | Wait


@dataclass(frozen=True, slots=True)
class Dispose:
    by_branch: Mapping[str, Disposition]

    def to_dict(self) -> dict[str, Any]:
        return {
            bid: disp.to_dict() if hasattr(disp, 'to_dict') else disp
            for bid, disp in self.by_branch.items()
        }


_PARAM_TYPES: dict[str, Any] = {
    'op': AdmitOp,
    'pending_chances': list[PendingChance],
    'active': list[CandidateSummary],
    'paused': list[CandidateSummary],
    'progress': Progress,
    'chance': ChanceInfo,
    'assumption_set': list[AssumptionRef],
    'candidates': list[CandidateSummary],
    'effect': EffectAction,
    'proposal': ProposalView,
    'evidence': Any,
    'chance_id': str,
    'task': TaskSummary,
    'authority_actions': list[dict[str, Any]],
    'speculations': list[dict[str, Any]],
    'meta': TaskEndMeta,
    'user_task': UserTask,
    'branch': BranchView,
    'workspace': str,
    'runtime': RuntimeView,
    'policy_state': PolicyState,
    'history': History,
    'authority_suffix': AuthoritySuffix,
    'authority_outcome': Any,
    'candidate_results': Sequence[ToolRecord],
    'scheduling': SchedulingView,
    'hook_count': int,
    'active_time': float,
    'resource_counters': ResourceCounters,
    'result_facts': ResultFacts,
    'semantic_facts': SemanticFacts,
    'action_counts': Mapping[str, Any],
    'action_writes': ActionWrites,
    'action_reads': ActionReads,
    'action_net_accesses': Mapping[str, Any],
    'tool_latency': Mapping[str, Any],
    'inference_load': Mapping[str, Any],
    'in_flight_inference': InFlightInference | None,
    'in_flight_content': InFlightContent | None,
    'model_usage': ModelUsage,
    'unchanged_overlaps': UnchangedOverlaps,
    'action_freshness': ActionFreshness,
    'observation': Any,
    'task_id': str,
    'active_branches': Sequence[CandidateSummary],
    'authority_active_tools': Sequence[ToolRecord],
    'is_authority': bool,
    'runtime_backends': Sequence[str],
    'task_branches': Sequence[CandidateSummary],
    'steps_completed': int,
    'operation_id': str,
    'authority': CandidateFacts,
    'candidate': CandidateFacts,
    'sibling_candidate_count': int,
    'authority_observations': Sequence[ToolRecord],
    'policy_config': Mapping[str, Any],
    'capabilities': Capabilities | None,
}

_DECISION_PARAM_OVERRIDES: dict[tuple[str, str], Any] = {
    ('launch', 'authority'): Mapping[str, Any],
    ('dispose', 'candidates'): list[DisposeCandidate],
    ('dispose', 'action_writes'): PerBranch[ActionWrites],
    ('dispose', 'action_reads'): PerBranch[ActionReads],
    ('dispose', 'unchanged_overlaps'): PerBranch[UnchangedOverlaps],
    ('dispose', 'action_freshness'): PerBranch[ActionFreshness],
}

_DECISION_ALLOWED_PARAMS: dict[str, frozenset[str]] = {
    'admit.check': frozenset({'action_counts', 'action_net_accesses', 'action_reads', 'action_writes', 'branch', 'capabilities', 'history', 'in_flight_content', 'in_flight_inference', 'inference_load', 'model_usage', 'op', 'policy_config', 'policy_state', 'runtime', 'tool_latency', 'user_task'}),
    'select': frozenset({'action_counts', 'action_net_accesses', 'action_reads', 'action_writes', 'branch', 'capabilities', 'inference_load', 'model_usage', 'pending_chances', 'policy_config', 'policy_state', 'scheduling', 'tool_latency', 'user_task'}),
    'rebalance': frozenset({'action_counts', 'action_net_accesses', 'action_reads', 'action_writes', 'active', 'branch', 'capabilities', 'inference_load', 'model_usage', 'paused', 'policy_config', 'policy_state', 'scheduling', 'tool_latency', 'user_task'}),
    'extent': frozenset({'action_counts', 'action_net_accesses', 'action_reads', 'action_writes', 'active_time', 'branch', 'capabilities', 'hook_count', 'inference_load', 'model_usage', 'policy_config', 'policy_state', 'progress', 'resource_counters', 'result_facts', 'semantic_facts', 'tool_latency', 'user_task'}),
    'predict': frozenset({'action_counts', 'action_net_accesses', 'action_reads', 'action_writes', 'active_branches', 'assumption_set', 'authority_active_tools', 'branch', 'capabilities', 'chance', 'history', 'in_flight_content', 'in_flight_inference', 'inference_load', 'is_authority', 'model_usage', 'observation', 'policy_config', 'policy_state', 'runtime', 'runtime_backends', 'scheduling', 'steps_completed', 'task_branches', 'task_id', 'tool_latency', 'user_task', 'workspace'}),
    'launch': frozenset({'authority', 'branch', 'candidates', 'capabilities', 'chance', 'inference_load', 'model_usage', 'policy_config', 'policy_state', 'scheduling', 'tool_latency', 'user_task'}),
    'effect': frozenset({'action_counts', 'action_net_accesses', 'action_reads', 'action_writes', 'branch', 'capabilities', 'effect', 'history', 'policy_config', 'policy_state', 'runtime', 'user_task'}),
    'match': frozenset({'action_freshness', 'action_reads', 'action_writes', 'authority', 'authority_observations', 'authority_outcome', 'authority_suffix', 'branch', 'candidate', 'candidate_results', 'capabilities', 'evidence', 'history', 'operation_id', 'policy_config', 'policy_state', 'proposal', 'sibling_candidate_count', 'unchanged_overlaps', 'user_task', 'workspace'}),
    'dispose': frozenset({'action_freshness', 'action_reads', 'action_writes', 'authority_observations', 'authority_outcome', 'authority_suffix', 'candidates', 'capabilities', 'chance_id', 'history', 'policy_config', 'policy_state', 'unchanged_overlaps', 'user_task', 'workspace'}),
    'on_task_end': frozenset({'authority_actions', 'capabilities', 'meta', 'policy_config', 'speculations', 'task'}),
}

_UNPACKERS: dict[str, Any] = {
    'op': lambda val: AdmitOp._from_raw(val),
    'pending_chances': lambda val: _LazySeq(val or (), PendingChance._from_raw),
    'active': lambda val: _LazySeq(val or (), CandidateSummary._from_raw),
    'paused': lambda val: _LazySeq(val or (), CandidateSummary._from_raw),
    'progress': lambda val: Progress._from_raw(val),
    'chance': lambda val: ChanceInfo._from_raw(val),
    'assumption_set': lambda val: _LazySeq(val or (), AssumptionRef._from_raw),
    'candidates': lambda val: _LazySeq(val or (), CandidateSummary._from_raw),
    'effect': lambda val: EffectAction._from_raw(val),
    'proposal': lambda val: ProposalView._from_raw(val),
    'task': lambda val: TaskSummary._from_raw(val),
    'meta': lambda val: TaskEndMeta._from_raw(val),
    'user_task': lambda val: UserTask._from_raw(val),
    'branch': lambda val: BranchView._from_raw(val),
    'runtime': lambda val: RuntimeView._from_raw(val),
    'policy_state': lambda val: PolicyState(val),
    'history': lambda val: _LazySeq(val or (), ToolRecord._from_raw),
    'authority_suffix': lambda val: AuthoritySuffix._from_raw(val),
    'candidate_results': lambda val: _LazySeq(val or (), ToolRecord._from_raw),
    'scheduling': lambda val: SchedulingView._from_raw(val),
    'resource_counters': lambda val: ResourceCounters._from_raw(val),
    'result_facts': lambda val: ResultFacts._from_raw(val),
    'semantic_facts': lambda val: SemanticFacts._from_raw(val),
    'action_writes': lambda val: ActionWrites._from_raw(val),
    'action_reads': lambda val: ActionReads._from_raw(val),
    'in_flight_inference': lambda val: InFlightInference._from_raw(val),
    'in_flight_content': lambda val: InFlightContent._from_raw(val),
    'model_usage': lambda val: ModelUsage._from_raw(val),
    'unchanged_overlaps': lambda val: UnchangedOverlaps._from_raw(val),
    'action_freshness': lambda val: ActionFreshness._from_raw(val),
    'active_branches': lambda val: _LazySeq(val or (), CandidateSummary._from_raw),
    'authority_active_tools': lambda val: _LazySeq(val or (), ToolRecord._from_raw),
    'task_branches': lambda val: _LazySeq(val or (), CandidateSummary._from_raw),
    'authority': lambda val: CandidateFacts._from_raw(val),
    'candidate': lambda val: CandidateFacts._from_raw(val),
    'authority_observations': lambda val: _LazySeq(val or (), ToolRecord._from_raw),
}


def _unpack_param(decision: str, name: str, data: Mapping[str, Any]) -> Any:
    if decision == 'dispose' and name in ('action_writes', 'action_reads', 'unchanged_overlaps', 'action_freshness'):
        conv = {
            'action_writes': ActionWrites._from_raw,
            'action_reads': ActionReads._from_raw,
            'unchanged_overlaps': UnchangedOverlaps._from_raw,
            'action_freshness': ActionFreshness._from_raw,
        }[name]
        return _PerBranchMap({c['branch_id']: c.get(name) for c in data['candidates']}, conv)
    val = data[name] if (name in data and name != 'context') else (data.get('context') or {}).get(name)
    if decision == 'launch' and name == 'authority':
        return val
    if decision == 'dispose' and name == 'candidates':
        return _LazySeq(val or (), DisposeCandidate._from_raw)
    unpack = _UNPACKERS.get(name)
    return unpack(val) if unpack is not None else val
