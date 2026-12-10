from dataclasses import dataclass, field
from typing import Any


@dataclass(frozen=True)
class ToolOutput:
    text: str
    is_error: bool = False

    def to_dict(self) -> dict[str, Any]:
        return {
            'content': [{'type': 'text', 'text': self.text}],
            'isError': self.is_error,
        }


@dataclass(frozen=True)
class Provenance:
    source: str
    label: str
    confidence: float | None = None
    extra: dict[str, Any] | None = None

    def to_dict(self) -> dict[str, Any]:
        out: dict[str, Any] = {'source': self.source, 'label': self.label}
        if self.confidence is not None:
            out['confidence'] = self.confidence
        if self.extra is not None:
            out['extra'] = self.extra
        return out


@dataclass(frozen=True)
class Proposal:
    payload: ToolOutput | dict[str, Any] | None = None
    provenance: Provenance | None = None
    model: str | None = None
    thinking: str | None = None
    candidate_guidance: str | None = None
    allow_promote: bool | None = None
    environment_base: str | None = None

    def to_dict(self) -> dict[str, Any]:
        out: dict[str, Any] = {}
        if self.payload is not None:
            out['payload'] = self.payload.to_dict() if hasattr(self.payload, 'to_dict') else self.payload
        if self.provenance is not None:
            out['provenance'] = self.provenance.to_dict()
        for key in ('model', 'thinking', 'candidate_guidance', 'allow_promote', 'environment_base'):
            value = getattr(self, key)
            if value is not None:
                out[key] = value
        return out


@dataclass(frozen=True)
class PredictBatch:
    proposals: list[Proposal] = field(default_factory=list)

    def to_dict(self) -> dict[str, Any]:
        return {
            'generation': 'batch',
            'proposals': [p.to_dict() for p in self.proposals],
        }


@dataclass(frozen=True)
class Abstain:
    reason: str | None = None

    def to_dict(self) -> dict[str, Any]:
        return {'abstain': True, **({'reason': self.reason} if self.reason else {})}
