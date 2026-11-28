"""Pi tool example policy algorithms."""


def check_example_tool(data, *, policy_config, capabilities):
    if policy_config.get("example_tools_only", False):
        import re
        op = data["op"]
        if op["kind"] in ("read", "ls", "find", "grep"):
            return True
        command = data["contract_context"].get("arguments", {}).get("command", "")
        return op["kind"] == "bash" and (
            re.fullmatch(r"sleep [0-9]{1,2}(?:\.[0-9]+)?; printf '(?:example|true|false|different)'", command) is not None
            or command == "sleep 6; python3 -c 'import secrets; print(secrets.choice([\"example\", \"true\", \"false\"]), end=\"\")'"
        )
    return True


def rebalance(data, *, policy_config, capabilities):
    return []


def extent(data, *, policy_config, capabilities):
    return "stop" if data["process_state"]["steps_completed"] >= policy_config["max_steps"] else "continue"


def predict(data, *, policy_config, capabilities):
    policy_config["enum_values"]
    import secrets
    candidates = list(policy_config["candidates"])
    count = min(policy_config.get("sample_count", len(candidates)), len(candidates))
    if count <= 0:
        return {"abstain": True, "reason": "no_configured_proposals"}
    selected = secrets.SystemRandom().sample(candidates, count)
    # Sampling chooses membership, not the identity order of proposals.
    selected.sort(key=candidates.index)
    return {"proposals": [{"payload": value} for value in selected], "generation": "batch"}


def launch(data, *, policy_config, capabilities):
    return True


def effect(data, *, policy_config, capabilities):
    return {"mode": "block"}


def match_proposal(data, *, policy_config, capabilities):
    evidence = data["evidence"]
    if evidence is None:
        return {"verdict": "indeterminate"}
    if evidence.get("is_error", False):
        return {"verdict": "incompatible"}
    actual = evidence.get("payload")
    if actual is None:
        return {"verdict": "indeterminate"}
    if policy_config["value_type"] == "boolean" and actual in ("true", "false"):
        actual = actual == "true"
    elif policy_config["value_type"] == "enum":
        if actual not in policy_config["enum_values"]:
            return {"verdict": "incompatible"}
    compatible = data["proposal"]["payload"] == actual
    return {"verdict": "compatible" if compatible else "incompatible"}


def dispose(data, *, policy_config, capabilities):
    if data["resolution"] in ("indeterminate", "error", "extent_reached"):
        return {"actions": []}
    if data["resolution"] == "accepted":
        return {"actions": [{"intent": "Promote"}]}
    return {"actions": [{"intent": "Discard"}]}
