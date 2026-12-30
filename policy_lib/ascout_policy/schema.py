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
    def model_embed(self, request: dict[str, Any]) -> dict[str, Any]: ...
    def record_read(self, key: str, scope: str = 'latest') -> Any: ...
    def record_write(self, key: str, value: Any) -> Any: ...
    def record_delete(self, key: str) -> bool: ...
    def record_list(self, prefix: str | None = None, scope: str = 'all') -> list[str]: ...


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


def _truncation_flags(raw: Mapping[str, Any]) -> tuple[bool, bool, bool]:
    nested = raw.get('result')
    fields = nested if isinstance(nested, Mapping) else raw
    legacy = bool(fields.get('truncated', raw.get('truncated', False)))
    source = bool(fields.get('source_truncated', legacy))
    preview = bool(fields.get('preview_truncated', False))
    return source, preview, bool(fields.get('truncated', source or preview))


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
    usage: Mapping[str, Any] | None = None
    branch_id: str | None = None
    action_reads: Mapping[str, Any] = field(default_factory=lambda: _EMPTY_MAP)
    source_truncated: bool = False
    preview_truncated: bool = False
    truncated: bool = False

    @classmethod
    def _from_raw(cls, raw: Any) -> ToolRecord:
        if isinstance(raw, ToolRecord):
            return raw
        if not isinstance(raw, Mapping):
            return cls('', '', None, None, _EMPTY_MAP, None, '', None, 0, None)
        kind = str(raw.get('kind') or raw.get('action_kind') or raw.get('role') or '')
        tool_name = raw.get('tool_name') or raw.get('name')
        source_truncated, preview_truncated, truncated = _truncation_flags(raw)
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
            usage=_freeze_map(raw['usage']) if raw.get('usage') is not None else None,
            branch_id=raw.get('branch_id'),
            action_reads=_freeze_map(raw.get('action_reads')),
            source_truncated=source_truncated,
            preview_truncated=preview_truncated,
            truncated=truncated,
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
    *,
    publish_filter: bool | None = None,
) -> tuple[str, ...]:
    if not mounts:
        return ()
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


def _merge_mount_dirs(mounts: Mapping[str, Any]) -> tuple[str, ...]:
    if not mounts:
        return ()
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

    @property
    def paths(self) -> tuple[str, ...]:
        return _merge_mount_paths(self.mounts)

    @property
    def published_paths(self) -> tuple[str, ...]:
        return _merge_mount_paths(self.mounts, publish_filter=True)

    @property
    def unpublished_paths(self) -> tuple[str, ...]:
        return _merge_mount_paths(self.mounts, publish_filter=False)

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
        return cls(
            action_id=str(raw.get('action_id') or ''),
            mounts=mounts,
            truncated=bool(raw.get('truncated', False)),
        )


@dataclass(frozen=True, slots=True)
class ActionWrites:
    mounts: Mapping[str, MountWrites] = field(default_factory=lambda: _EMPTY_MAP)
    by_action: Sequence[ActionWriteRecord] = ()
    truncated: bool = False

    @property
    def paths(self) -> tuple[str, ...]:
        return _merge_mount_paths(self.mounts)

    @property
    def published_paths(self) -> tuple[str, ...]:
        return _merge_mount_paths(self.mounts, publish_filter=True)

    @property
    def unpublished_paths(self) -> tuple[str, ...]:
        return _merge_mount_paths(self.mounts, publish_filter=False)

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
        return cls(
            mounts=mounts,
            by_action=_LazySeq(
                raw.get('by_action') or (),
                lambda item: ActionWriteRecord._from_raw(item, mount_publish),
            ),
            truncated=bool(raw.get('truncated', False)),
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
            dirs=tuple(raw.get('dir_listings') or ()),
            publish=bool(pub) if pub is not None else default_publish,
        )


@dataclass(frozen=True, slots=True)
class ActionReadRecord:
    action_id: str
    mounts: Mapping[str, MountReads] = field(default_factory=lambda: _EMPTY_MAP)
    truncated: bool = False

    @property
    def paths(self) -> tuple[str, ...]:
        return _merge_mount_paths(self.mounts)

    @property
    def published_paths(self) -> tuple[str, ...]:
        return _merge_mount_paths(self.mounts, publish_filter=True)

    @property
    def unpublished_paths(self) -> tuple[str, ...]:
        return _merge_mount_paths(self.mounts, publish_filter=False)

    @property
    def dirs(self) -> tuple[str, ...]:
        return _merge_mount_dirs(self.mounts)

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
        return cls(
            action_id=str(raw.get('action_id') or ''),
            mounts=mounts,
            truncated=bool(raw.get('truncated', False)),
        )


@dataclass(frozen=True, slots=True)
class ActionReads:
    mounts: Mapping[str, MountReads] = field(default_factory=lambda: _EMPTY_MAP)
    by_action: Sequence[ActionReadRecord] = ()
    truncated: bool = False

    @property
    def paths(self) -> tuple[str, ...]:
        return _merge_mount_paths(self.mounts)

    @property
    def published_paths(self) -> tuple[str, ...]:
        return _merge_mount_paths(self.mounts, publish_filter=True)

    @property
    def unpublished_paths(self) -> tuple[str, ...]:
        return _merge_mount_paths(self.mounts, publish_filter=False)

    @property
    def dirs(self) -> tuple[str, ...]:
        return _merge_mount_dirs(self.mounts)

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
        return cls(
            mounts=mounts,
            by_action=_LazySeq(
                raw.get('by_action') or (),
                lambda item: ActionReadRecord._from_raw(item, mount_publish),
            ),
            truncated=bool(raw.get('truncated', False)),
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
    waw_conflicts: frozenset[str] = frozenset()
    raw_deps: Mapping[str, tuple[str, ...]] = field(default_factory=lambda: _EMPTY_MAP)
    waw_deps: Mapping[str, tuple[str, ...]] = field(default_factory=lambda: _EMPTY_MAP)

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

    def has_waw_conflict(self, action_id: str | None) -> bool:
        return bool(self.available and action_id is not None and action_id in self.waw_conflicts)

    def raw_deps_for(self, action_id: str | None) -> tuple[str, ...]:
        if action_id is None:
            return ()
        return self.raw_deps.get(action_id, ())

    def waw_deps_for(self, action_id: str | None) -> tuple[str, ...]:
        if action_id is None:
            return ()
        return self.waw_deps.get(action_id, ())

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
        raw_waw = raw.get('waw_conflicts')
        waw_conflicts = (
            frozenset(str(x) for x in raw_waw)
            if isinstance(raw_waw, (list, tuple, set, frozenset)) and raw_waw
            else frozenset()
        )
        def _parse_deps(val: Any) -> Mapping[str, tuple[str, ...]]:
            if not isinstance(val, Mapping) or not val:
                return _EMPTY_MAP
            return MappingProxyType({
                str(k): tuple(str(dep) for dep in v)
                for k, v in val.items()
                if isinstance(v, (list, tuple)) and v
            })
        return cls(
            available=bool(raw.get('available', False)),
            statuses=statuses,
            waw_conflicts=waw_conflicts,
            raw_deps=_parse_deps(raw.get('raw_deps')),
            waw_deps=_parse_deps(raw.get('waw_deps')),
        )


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
    policy_state: PolicyState = field(default_factory=PolicyState)

    @classmethod
    def _from_raw(cls, raw: Any) -> BranchView:
        if isinstance(raw, BranchView):
            return raw
        if not isinstance(raw, Mapping):
            return cls('', False, 0, 0, _EMPTY_MAP, ())
        return cls(
            branch_id=str(raw.get('branch_id') or ''),
            is_candidate=bool(raw.get('is_candidate', False)),
            assumption_depth=int(raw.get('assumption_depth', 0)),
            steps_completed=int(raw.get('steps_completed', 0)),
            tool_counts=_freeze_map(raw.get('tool_counts')),
            recent_actions=_LazySeq(raw.get('recent_actions') or (), ToolRecord._from_raw),
            status=_enum_opt(BranchStatusKind, raw.get('status')),
            blocked_reason=_enum_opt(BlockedReason, raw.get('blocked_reason')),
            execution_position=_freeze_map(raw.get('execution_position')),
            execution_state=_freeze_map(raw.get('execution_state')),
            policy_state=PolicyState(raw.get('policy_state')),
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
        return cls(
            active_candidate_count=int(raw.get('active_candidate_count', 0)),
            blocked_candidate_count=int(raw.get('blocked_candidate_count', 0)),
            pending_chance_count=int(raw.get('pending_chance_count', 0)),
            active_branches=_LazySeq(raw.get('active_branches') or (), CandidateSummary._from_raw),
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
    tool_name: str | None = None
    arguments: Mapping[str, Any] = field(default_factory=lambda: _EMPTY_MAP)

    @classmethod
    def _from_raw(cls, raw: Any) -> PendingChance:
        if isinstance(raw, PendingChance):
            return raw
        raw = raw or {}
        name = raw.get('name') or raw.get('tool_name')
        tool_name = raw.get('tool_name') or raw.get('name')
        return cls(
            chance_id=str(raw.get('chance_id') or ''),
            operation_id=str(raw.get('operation_id') or ''),
            action_kind=str(raw.get('action_kind') or ''),
            name=name,
            assumption_depth=int(raw.get('assumption_depth', 0)),
            speculation_kind=raw.get('speculation_kind'),
            parent_branch_id=str(raw.get('parent_branch_id') or ''),
            rule_name=raw.get('rule_name'),
            tool_name=tool_name,
            arguments=_freeze_map(raw.get('arguments')),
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
    rule_name: str | None = None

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
            id=str(raw.get('id') or raw.get('proposal_id') or ''),
            payload=raw.get('payload'),
            provenance=_freeze_map(raw.get('provenance')) if raw.get('provenance') is not None else None,
            model_options=_freeze_map(model_opts) if model_opts is not None else None,
            base_chance_id=raw.get('base_chance_id'),
            model=model_val,
            thinking=thinking_val,
            rule_name=raw.get('rule_name'),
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
    def _from_raw(cls, raw: Any) -> MatchResult:
        if isinstance(raw, MatchResult):
            return raw
        if not isinstance(raw, Mapping):
            return cls(verdict=MatchVerdict.INCOMPATIBLE)
        reusable = tuple(
            ToolReuse._from_raw(item)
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
            verdict=_enum_opt(MatchVerdict, raw.get('verdict') or 'incompatible'),
            reusable_tools=reusable,
            salvageable_results=salvageable,
            details=_freeze_map(raw.get('details')) if raw.get('details') is not None else None,
        )


@dataclass(frozen=True, slots=True)
class SiblingOutput:
    branch_id: str
    proposal_id: str
    provenance: Mapping[str, Any] | None
    status: BranchStatusKind | str | None
    is_finished: bool
    output_text: str
    source_truncated: bool
    preview_truncated: bool
    truncated: bool

    @classmethod
    def _from_raw(cls, raw: Mapping[str, Any]) -> SiblingOutput:
        source, preview, truncated = _truncation_flags(raw)
        return cls(
            branch_id=str(raw['branch_id']),
            proposal_id=str(raw['proposal_id']),
            provenance=_freeze_map(raw['provenance']) if raw.get('provenance') is not None else None,
            status=_enum_opt(BranchStatusKind, raw.get('status')),
            is_finished=bool(raw.get('is_finished')),
            output_text=str(raw.get('output_text') or ''),
            source_truncated=source,
            preview_truncated=preview,
            truncated=truncated,
        )


@dataclass(frozen=True, slots=True)
class BlockedAction:
    action_id: str
    action_kind: str | None
    name: str | None
    tool_name: str | None
    arguments: Mapping[str, Any]
    reason: BlockedReason | str | None = None
    detail: str | None = None

    @classmethod
    def _from_raw(cls, raw: Any) -> BlockedAction | None:
        if raw is None or isinstance(raw, BlockedAction):
            return raw
        if not isinstance(raw, Mapping):
            return None
        name = raw.get('name') or raw.get('tool_name')
        tool_name = raw.get('tool_name') or (
            name if raw.get('action_kind') in (None, 'tool_execution') else None
        )
        return cls(
            action_id=str(raw.get('action_id') or ''),
            action_kind=raw.get('action_kind'),
            name=str(name) if name is not None else None,
            tool_name=str(tool_name) if tool_name is not None else None,
            arguments=_freeze_map(raw.get('arguments')),
            reason=_enum_opt(BlockedReason, raw.get('reason')),
            detail=raw.get('detail'),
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
    model_output_eligible: bool = False
    reattached: bool = False
    tool_reuse_eligible: bool = False
    round_boundary: bool = False
    arguments: Mapping[str, Any] = field(default_factory=lambda: _EMPTY_MAP)
    claimed_targets: tuple[str, ...] = ()
    sibling_reusable_tools: tuple[Mapping[str, Any], ...] = ()
    session_reusable_tools: tuple[Mapping[str, Any], ...] = ()
    sibling_outputs: tuple[SiblingOutput, ...] = ()
    blocked_action: BlockedAction | None = None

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
            model_output_eligible=bool(raw.get('model_output_eligible', False)),
            reattached=bool(raw.get('reattached', False)),
            tool_reuse_eligible=bool(raw.get('tool_reuse_eligible', False)),
            round_boundary=bool(raw.get('round_boundary', False)),
            arguments=_freeze_map(raw.get('arguments')),
            claimed_targets=tuple(raw.get('claimed_targets') or ()),
            sibling_reusable_tools=tuple(_freeze_map(tool) for tool in (raw.get('sibling_reusable_tools') or ())),
            session_reusable_tools=tuple(_freeze_map(tool) for tool in (raw.get('session_reusable_tools') or ())),
            sibling_outputs=tuple(SiblingOutput._from_raw(item) for item in (raw.get('sibling_outputs') or ())),
            blocked_action=BlockedAction._from_raw(raw.get('blocked_action')),
        )


def _disposition_from_raw(raw: Any) -> Disposition | None:
    if raw is None:
        return None
    if isinstance(raw, (Promote, Salvage, Yield, Discard, Wait)):
        return raw
    if not isinstance(raw, Mapping):
        return None
    intent = raw.get('intent')
    if intent == 'Promote':
        return Promote(notification=raw.get('notification'))
    if intent == 'Discard':
        return Discard(notification=raw.get('notification'))
    if intent == 'Wait':
        return Wait()
    results = tuple(
        DeliveredResult(
            id=str(item['id']),
            notification=str(item['notification']),
            files=tuple(item['files']) if 'files' in item and item['files'] is not None else None,
            include_assistant_text=bool(item.get('include_assistant_text', False)),
            include_thinking=bool(item.get('include_thinking', False)),
        )
        for item in (raw.get('results') or ())
    )
    reuses = (
        tuple(
            ToolReuse._from_raw(item)
            for item in raw['reuse_tool_result']
        )
        if raw.get('reuse_tool_result') is not None
        else None
    )
    if intent == 'Yield':
        return Yield(results=results, reuse_tool_result=reuses,
            model=raw.get('model'), thinking=raw.get('thinking'),
            candidate_guidance=raw.get('candidate_guidance'),
            candidate_policy_state=_freeze_map(raw.get('candidate_policy_state')) or None,
            survive_promotion=raw.get('survive_promotion', False), authority_results=tuple(
                DeliveredResult(id=str(item['id']), notification=str(item['notification']),
                    files=tuple(item['files']) if item.get('files') is not None else None,
                    include_assistant_text=bool(item.get('include_assistant_text', False)),
                    include_thinking=bool(item.get('include_thinking', False)))
                for item in (raw.get('authority_results') or ())))
    if intent == 'Salvage':
        mo_raw = raw.get('model_output')
        model_output: ModelOutput | None = None
        if isinstance(mo_raw, Mapping):
            kind = str(mo_raw.get('kind') or '')
            if kind == 'tool_calls':
                model_output = ModelOutput(
                    kind='tool_calls',
                    tool_calls=tuple(_freeze_map(c) for c in (mo_raw.get('tool_calls') or ())),
                )
            elif kind == 'text':
                model_output = ModelOutput(kind='text', text=str(mo_raw.get('text') or ''))
        return Salvage(results=results, reuse_tool_result=reuses, model_output=model_output)
    return None


@dataclass(frozen=True, slots=True)
class DisposeCandidate:
    branch_id: str
    chance_id: str
    rule_name: str | None
    operation_id: str
    proposal: ProposalView
    match: MatchResult
    is_finished: bool
    yielded: bool
    candidate: CandidateFacts
    candidate_results: Sequence[ToolRecord]
    usage: Mapping[str, Any]
    action_writer_conflicts: Mapping[str, tuple[str, ...]] = field(default_factory=lambda: _EMPTY_MAP)
    local_disposition: Disposition | None = None
    deferred_fork_post_writes: Mapping[str, Any] | None = None
    deferred_unsalvageable_actions: frozenset[str] = frozenset()
    deferred_model_output_safe: bool = True

    def conflicts_with_writer(self, action_id: str, writer_branch_id: str | None) -> bool:
        if not writer_branch_id:
            return False
        return writer_branch_id in (self.action_writer_conflicts.get(action_id) or ())

    @property
    def deferred_promote_eligible(self) -> bool:
        pw = self.deferred_fork_post_writes
        if pw is None:
            return True
        return pw.get('complete') is True and pw.get('promote_eligible', pw.get('empty')) is True

    def filter_deferred_salvage(self, results: Sequence[DeliveredResult]) -> list[DeliveredResult]:
        pw = self.deferred_fork_post_writes
        if pw is None:
            return list(results)
        if not pw.get('complete'):
            return []
        empty = bool(pw.get('empty'))
        blocked = self.deferred_unsalvageable_actions
        return [
            r for r in results
            if r.id not in blocked and (empty or not r.files)
        ]

    @classmethod
    def _from_raw(cls, raw: Any, top_deferred: Any = None) -> DisposeCandidate:
        if isinstance(raw, DisposeCandidate):
            return raw
        raw_conflicts = raw.get('action_writer_conflicts')
        conflicts = (
            MappingProxyType({str(k): tuple(str(w) for w in v) for k, v in raw_conflicts.items()})
            if isinstance(raw_conflicts, Mapping) and raw_conflicts
            else _EMPTY_MAP
        )
        raw_pw = raw.get('deferred_fork_post_writes')
        if not isinstance(raw_pw, Mapping):
            raw_pw = top_deferred if isinstance(top_deferred, Mapping) else None
        raw_unsalvageable = raw.get('deferred_unsalvageable_actions') or ()
        return cls(
            branch_id=str(raw['branch_id']),
            chance_id=str(raw.get('chance_id') or ''),
            rule_name=raw.get('rule_name'),
            operation_id=str(raw.get('operation_id') or ''),
            proposal=ProposalView._from_raw(raw.get('proposal')),
            match=MatchResult._from_raw(raw.get('match')),
            is_finished=bool(raw.get('is_finished', False)),
            yielded=bool(raw.get('yielded', False)),
            candidate=CandidateFacts._from_raw(raw.get('candidate')),
            candidate_results=_LazySeq(raw.get('candidate_results') or (), ToolRecord._from_raw),
            usage=_freeze_map(raw.get('usage')),
            action_writer_conflicts=conflicts,
            local_disposition=_disposition_from_raw(raw.get('local_disposition')),
            deferred_fork_post_writes=_freeze_map(raw_pw) if raw_pw is not None else None,
            deferred_unsalvageable_actions=frozenset(str(a) for a in raw_unsalvageable),
            deferred_model_output_safe=bool(raw.get('deferred_model_output_safe', True)),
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
    source_truncated: bool = False
    preview_truncated: bool = False

    @classmethod
    def _from_raw(cls, raw: Any) -> InFlightContent | None:
        if raw is None or isinstance(raw, InFlightContent):
            return raw
        source_truncated, preview_truncated, truncated = _truncation_flags(raw)
        return cls(
            thinking=str(raw.get('thinking') or ''),
            text=str(raw.get('text') or ''),
            toolcall=str(raw.get('toolcall') or ''),
            truncated=truncated,
            source_truncated=source_truncated,
            preview_truncated=preview_truncated,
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
    authority_actions_truncated: bool = False
    speculations_truncated: bool = False

    @classmethod
    def _from_raw(cls, raw: Any) -> TaskEndMeta:
        if isinstance(raw, TaskEndMeta):
            return raw
        raw = raw or {}
        return cls(
            workspace=str(raw.get('workspace') or ''),
            runtime=_freeze_map(raw.get('runtime')) if raw.get('runtime') is not None else None,
            policy_name=raw.get('policy_name'),
            authority_actions_truncated=bool(raw.get('authority_actions_truncated', False)),
            speculations_truncated=bool(raw.get('speculations_truncated', False)),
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
class ForkTrigger:
    statement_offset: int

    def to_dict(self) -> dict[str, Any]:
        return {'statement_offset': self.statement_offset}


class Admit:
    @staticmethod
    def admit_and_recheck(ms: int) -> dict[str, Any]:
        return {'admit': True, 'recheck_after_ms': ms}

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
    include_assistant_text: bool = False
    include_thinking: bool = False

    def to_dict(self) -> dict[str, Any]:
        out: dict[str, Any] = {'id': self.id, 'notification': self.notification}
        if self.files is not None:
            out['files'] = list(self.files)
        if self.include_assistant_text:
            out['include_assistant_text'] = True
        if self.include_thinking:
            out['include_thinking'] = True
        return out


@dataclass(frozen=True, slots=True)
class ToolReuseSource:
    action_id: str
    branch_id: str | None = None

    def to_dict(self) -> dict[str, Any]:
        out = {'action_id': self.action_id}
        if self.branch_id is not None:
            out['branch_id'] = self.branch_id
        return out


@dataclass(frozen=True, slots=True)
class ToolReuse:
    sources: Sequence[ToolReuseSource] = ()
    target_action_id: str = ''
    arguments: Mapping[str, Any] | None = None
    output_position: str | None = None
    derived_output: str | Mapping[str, Any] | None = None

    @classmethod
    def _from_raw(cls, item: Mapping[str, Any]) -> ToolReuse:
        return cls(
            sources=tuple(ToolReuseSource(**source) for source in item['sources']),
            target_action_id=str(item['target_action_id']),
            arguments=_freeze_map(item['arguments']) if item.get('arguments') is not None else None,
            output_position=item.get('output_position'),
            derived_output=item.get('derived_output'),
        )

    def to_dict(self) -> dict[str, Any]:
        out: dict[str, Any] = {'sources': [source.to_dict() for source in self.sources], 'target_action_id': self.target_action_id}
        if self.arguments is not None:
            out['arguments'] = dict(self.arguments)
        if self.output_position is not None:
            out['output_position'] = self.output_position
        if self.derived_output is not None:
            out['derived_output'] = self.derived_output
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
    model: str | None = None
    thinking: str | None = None
    candidate_guidance: str | None = None
    authority_results: Sequence[DeliveredResult] = ()
    candidate_policy_state: Mapping[str, Any] | None = None
    survive_promotion: bool = False

    def to_dict(self) -> dict[str, Any]:
        out: dict[str, Any] = {'intent': 'Yield'}
        if self.results:
            out['results'] = [r.to_dict() for r in self.results]
        if self.reuse_tool_result is not None:
            out['reuse_tool_result'] = [t.to_dict() for t in self.reuse_tool_result]
        if self.model is not None:
            out['model'] = self.model
        if self.thinking is not None:
            out['thinking'] = self.thinking
        if self.candidate_guidance is not None:
            out['candidate_guidance'] = self.candidate_guidance
        if self.survive_promotion:
            out['survive_promotion'] = True
        if self.candidate_policy_state:
            out['candidate_policy_state'] = dict(self.candidate_policy_state)
        if self.authority_results:
            out['authority_results'] = [r.to_dict() for r in self.authority_results]
        return out


@dataclass(frozen=True, slots=True)
class Discard:
    notification: str | None = None

    def to_dict(self) -> dict[str, Any]:
        out = {'intent': 'Discard'}
        if self.notification is not None:
            out['notification'] = self.notification
        return out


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
    'session_reusable_tools': lambda val: _LazySeq(val or (), ToolRecord._from_raw),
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
        top_pw = data.get('deferred_fork_post_writes')
        return _LazySeq(val or (), lambda raw: DisposeCandidate._from_raw(raw, top_pw))
    if decision == 'on_task_end' and name == 'speculations':
        # Keep these rows as dictionaries for callbacks that read prediction or
        # disposition by key. Older payloads did not carry a proposal list.
        return [{'proposals': [], **row} for row in (val or ())]
    unpack = _UNPACKERS.get(name)
    return unpack(val) if unpack is not None else val
