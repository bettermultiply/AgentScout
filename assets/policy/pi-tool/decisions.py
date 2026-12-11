"""Pi tool example policy algorithms."""
from __future__ import annotations

import re
import secrets
from typing import Any

import ascout_policy as ap


def check_example_tool(op: ap.AdmitOp, policy_config: dict[str, Any]) -> bool:
    if policy_config.get("example_tools_only", False):
        if op.kind in ("read", "ls", "find", "grep"):
            return True
        command = str(op.arguments.get("command") or "")
        return op.kind == "bash" and (
            re.fullmatch(r"sleep [0-9]{1,2}(?:\.[0-9]+)?; printf '(?:example|true|false|different)'", command) is not None
            or command == "sleep 6; python3 -c 'import secrets; print(secrets.choice([\"example\", \"true\", \"false\"]), end=\"\")'"
        )
    return True


def predict(policy_config: dict[str, Any]) -> ap.PredictBatch | ap.Abstain:
    _ = policy_config["enum_values"]
    candidates = list(policy_config["candidates"])
    count = min(policy_config.get("sample_count", len(candidates)), len(candidates))
    if count <= 0:
        return ap.Abstain(reason="no_configured_proposals")
    selected = secrets.SystemRandom().sample(candidates, count)
    # Sampling chooses membership, not the identity order of proposals.
    selected.sort(key=candidates.index)
    return ap.PredictBatch([ap.Proposal(payload=value) for value in selected])


def match_proposal(proposal: ap.ProposalView, evidence: Any, policy_config: dict[str, Any]) -> ap.Match:
    if evidence is None:
        return ap.Match.indeterminate()
    if evidence.get("is_error", False):
        return ap.Match.incompatible()
    actual = evidence.get("payload")
    if actual is None:
        return ap.Match.indeterminate()
    if policy_config["value_type"] == "boolean" and actual in ("true", "false"):
        actual = actual == "true"
    elif policy_config["value_type"] == "enum":
        if actual not in policy_config["enum_values"]:
            return ap.Match.incompatible()
    return ap.Match.compatible() if proposal.payload == actual else ap.Match.incompatible()
