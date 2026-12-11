from __future__ import annotations

from typing import Any

import ascout_policy as ap

# NLE's movement keys, as (dx, dy) offsets on the public character grid.
_MOVES = {
    1: (0, -1),  # k north
    2: (1, 0),  # l east
    3: (0, 1),  # j south
    4: (-1, 0),  # h west
    5: (1, -1),  # u northeast
    6: (1, 1),  # n southeast
    7: (-1, 1),  # b southwest
    8: (-1, -1),  # y northwest
}
_WALLS = set("|-")
_FLOOR = set(".#<>")


def predict(chance: ap.ChanceInfo, observation: Any, policy_config: dict[str, Any]) -> ap.PredictBatch | ap.Abstain:
    values = policy_config["enum_values"]
    if not isinstance(observation, dict):
        return ap.Abstain()
    try:
        action = int(chance.arguments.get("action"))
    except (TypeError, ValueError):
        return ap.Abstain()
    move = _MOVES.get(action)
    if move is None:
        return ap.Abstain()
    chars = observation.get("chars")
    stats = observation.get("blstats")
    if not chars or not stats:
        return ap.Abstain()
    x, y = int(stats[0]), int(stats[1])
    tx, ty = x + move[0], y + move[1]
    if not (0 <= ty < len(chars) and 0 <= tx < len(chars[ty])):
        return ap.Abstain()
    tile = chars[ty][tx]
    if tile in _WALLS:
        outcomes = ["blocked"]
    elif tile in _FLOOR:
        outcomes = ["moved"]
    else:
        outcomes = list(values)
    return ap.PredictBatch([ap.Proposal(payload=value) for value in outcomes])


def _actual_outcome(evidence: dict[str, Any]) -> str | None:
    start = (evidence.get("before") or {}).get("blstats")
    end = (evidence.get("after") or {}).get("blstats")
    if not isinstance(start, list) or not isinstance(end, list):
        return None
    if len(start) < 2 or len(end) < 2:
        return None
    return "moved" if (start[0], start[1]) != (end[0], end[1]) else "blocked"


def match_proposal(proposal: ap.ProposalView, evidence: Any, policy_config: dict[str, Any]) -> ap.Match:
    if evidence is None:
        return ap.Match.indeterminate()
    if evidence.get("is_error", False):
        return ap.Match.incompatible()
    if "before" in evidence and "after" in evidence:
        # The real outcome is the verifier's job: AScout only ships the
        # observations, the Policy decides what counts as moved or blocked.
        actual = _actual_outcome(evidence)
    else:
        actual = evidence.get("payload")
    if actual is None:
        return ap.Match.indeterminate()
    if policy_config["value_type"] == "boolean" and actual in ("true", "false"):
        actual = actual == "true"
    elif policy_config["value_type"] == "enum":
        if actual not in policy_config["enum_values"]:
            return ap.Match.incompatible()
    return ap.Match.compatible() if proposal.payload == actual else ap.Match.incompatible()
