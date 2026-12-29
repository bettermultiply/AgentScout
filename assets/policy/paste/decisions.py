"""PASTE: single-session speculation of fully bound tool calls."""
from __future__ import annotations

import json
import re
import time
from collections.abc import Mapping, Sequence
from typing import Any

import ascout_policy as ap
from ascout_policy.guards import is_readonly_bash

_COUNTS = "paste_counts"
_URL = re.compile(r"https?://[^\s\"'<>\]\)]+")
_TEST = re.compile(r"(?:python(?:3)? -m pytest|pytest|cargo test|go test|(?:npm|pnpm) test)(?:\s|$)")
_SETUP = re.compile(r"(?:cd\s+[^\n;&]+\s*&&\s*)?(?:make|npm ci|pnpm install|cargo check|(?:python(?:3)? -m )?pip install)(?:\s|$)")
_WORKSPACE = {"bash", "read", "grep", "glob", "edit", "write", "pytest"}
_REQUIRED = {"bash": "command", "read": "path", "write": "path", "edit": "path", "pytest": "path",
             "visit": "url", "fetch": "url", "search": "query", "grep": "pattern", "glob": "pattern"}
_SHARED = re.compile(r"(?<![\w./-])/(?:tmp|var/tmp|run|proc|sys|dev|home|root|etc)(?:/|(?=$|[\s;]))|"
                     r"~[/\w]|\$\{?(?:HOME|TMPDIR|\w*(?:TOKEN|SECRET|PASSWORD|API_KEY)\w*)\b|"
                     r"(?:^|[/\s'\"])(?:\.ssh|\.aws|\.git|\.env(?:\.[\w-]+)?)(?:[/\s'\"]|$)|"
                     r"(?:^|\s)--(?:token|password|credentials|secret)(?:[-=\s]|$)", re.I)
_NETWORK = re.compile(r"https?://|(?:^|[\s;|&])(?:curl|wget|ssh|scp|nc)(?:\s|$)")


def _call(name, arguments):
    return {"name": name, "arguments": dict(arguments)}


def _calls(value):
    if not isinstance(value, Mapping):
        return ()
    if isinstance(value.get("tool_calls"), (list, tuple)):
        return tuple(c for c in value["tool_calls"] if isinstance(c, Mapping))
    content = value.get("content")
    return tuple(c for c in content if isinstance(c, Mapping) and c.get("type") == "toolCall") if isinstance(content, list) else ()


def _same(left, right):
    def identity(call):
        args = call.get("arguments", call.get("input"))
        if not isinstance(args, Mapping):
            return None
        return (call.get("name") or call.get("tool_name"), json.dumps(dict(args), sort_keys=True),
                call.get("cwd"), call.get("env"))
    key = identity(left)
    return key is not None and bool(key[0]) and key == identity(right)


def _complete(name, args):
    field = _REQUIRED.get(name)
    if not field or not isinstance(args, Mapping) or not isinstance(args.get(field), str) or not args[field].strip():
        return False
    if name == "write":
        return isinstance(args.get("content"), str)
    if name == "edit":
        edits = args.get("edits")
        return isinstance(edits, list) and bool(edits) and all(
            isinstance(e, Mapping) and isinstance(e.get("oldText"), str) and bool(e["oldText"])
            and isinstance(e.get("newText"), str) for e in edits)
    return True


def _stream(content, flight):
    if content is None or content.source_truncated or flight is None:
        return None
    # Pi emits raw JSON argument deltas separated by newlines between calls.
    rest = content.toolcall.lstrip()
    decoder = json.JSONDecoder()
    for name in flight.tool_names:
        try:
            args, end = decoder.raw_decode(rest)
        except ValueError:
            break
        command = str(args.get("command", ""))
        safe_stream = name == "read" or (name == "bash" and (is_readonly_bash(command) or _TEST.match(re.sub(r"^\s*cd\s+(?:'[^']*'|\"[^\"]*\"|[^;&]+?)\s*&&\s*", "", command))))
        if _complete(name, args) and safe_stream and (not rest[end:] or rest[end:].isspace()):
            return _call(name, args)
        rest = rest[end:].lstrip()
    return None


def _first_url(output):
    try:
        value = json.loads(output)
    except ValueError:
        found = _URL.search(output)
        return found[0].rstrip(".,;") if found else None
    results = value.get("results", ()) if isinstance(value, Mapping) else value
    if isinstance(results, list):
        for row in results:
            url = row.get("url") if isinstance(row, Mapping) else None
            if isinstance(url, str) and _URL.fullmatch(url):
                return url
    return None


def _success(entry):
    return entry.status in (None, ap.ActionStatus.SUCCEEDED) and not entry.is_error and entry.exit_code in (None, 0)


def _bind(history, user_task, content, flight):
    if call := _stream(content, flight):
        return "stream", call
    tools = [e for e in history if e.tool_name and e.kind != "model_inference"
             and not e.source_branch_id and e.role != "assistant"]
    last = tools[-1] if tools else None
    if last and _success(last):
        if last.tool_name in ("search", "web_search") and not last.source_truncated:
            output = last.output_text or (json.dumps(last.result) if isinstance(last.result, Mapping) else "")
            if url := _first_url(output):
                return "search", _call("visit", {"url": url})
        if last.tool_name in ("edit", "write") or (last.tool_name == "bash" and re.search(r"(?:python\s+-\s*<<|sed\s+-i|>)", str(last.arguments.get("command", "")))):
            for entry in reversed(tools[:-1]):
                if entry.tool_name == "bash" and _TEST.match(re.sub(r"^\s*cd\s+(?:'[^']*'|\"[^\"]*\"|[^;&]+?)\s*&&\s*", "", str(entry.arguments.get("command", "")))):
                    return "retest", _call("bash", entry.arguments)
    if not tools:
        for prompt in reversed(user_task.prompts):
            lines = [*re.findall(r"(?<!`)`([^`\n]+)`(?!`)", prompt), *prompt.splitlines()]
            for line in lines:
                command = line.strip().removeprefix("$ ").strip("`")
                if _SETUP.match(command) or _TEST.match(command):
                    return "prompt", _call("bash", {"command": command})
    return None


def _mode(call):
    name = call["name"]
    args = call.get("arguments") or {}
    command = str(args.get("command", ""))
    command_for_match = re.sub(r"^\s*cd\s+(?:'[^']*'|\"[^\"]*\"|[^;&]+?)\s*&&\s*", "", command)
    if name == "bash":
        if _TEST.match(command_for_match):
            return "test"
        if re.match(r"(?:npm|pnpm) (?:run )?build(?:\s|$)", command_for_match):
            return "build"
    return name


def _label(source, call):
    return f"{source}:{call['name']}:{_mode(call)}"


def _counts(policy_state, capabilities):
    try:
        persisted = capabilities.record_read(_COUNTS, scope="all") if capabilities else None
    except RuntimeError:
        persisted = None  # Offline policy evaluation has no record store.
    totals = {}
    recorded = set()
    for entry in persisted or ():
        row = entry["value"]
        for label, (hits, count) in row.get("counts", {}).items():
            h, n = totals.get(label, (0, 0))
            totals[label] = (h + hits, n + count)
        recorded.update(row.get("recent_observations", ()))
    for observation_id, (label, hit) in policy_state.get("paste_observations", {}).items():
        if observation_id not in recorded:
            h, n = totals.get(label, (0, 0))
            totals[label] = (h + hit, n + 1)
    return totals


def _probability(label, counts):
    hits, total = counts.get(label, (0, 0))
    return hits / total if total else 0.5  # Cold start, not a fabricated count.


def _density(p, duration, lead, cpu):
    return p * min(duration, lead) / (cpu * duration)


def _profile(source, call, elapsed, latency, load, config, counts, now):
    mode = _mode(call)
    profile = config.get("profiles", {}).get(mode, {})
    samples = latency.get(call["name"], {})
    duration = max(1, profile.get("duration_ms") or samples.get("p50_ms") or 1000)
    model_ms = max((bucket.get("p50_ms") or 0 for bucket in load.get("by_model", {}).values()), default=0)
    lead = max(0, (profile.get("lead_ms") or model_ms or 4000) - elapsed)
    cost = profile.get("cpu", 1 if mode in {"read", "grep", "glob", "visit", "search"} else 2)
    if cost <= 0:
        raise ValueError("profile cpu must be positive")
    label = _label(source, call)
    p = _probability(label, counts)
    return {"label": label, "p": p, "cpu": cost, "duration_ms": duration,
            "v": _density(p, duration, lead, cost), "deadline_ms": now + lead}


def _now_ms():
    return time.time_ns() // 1_000_000


def admit(op: ap.AdmitOp, history: ap.History, user_task: ap.UserTask,
          in_flight_content: ap.InFlightContent | None, in_flight_inference: ap.InFlightInference | None):
    bound = _bind(history, user_task, in_flight_content, in_flight_inference)
    if bound is None:
        return ap.Admit.recheck(200)
    source, call = bound
    elapsed = in_flight_inference.elapsed_ms if source == "stream" and in_flight_inference else 0
    return ap.WithState(True, {"paste_binding": {"operation": op.action_id, "source": source,
                                                  "call": call, "elapsed": elapsed, "at_ms": _now_ms()}})


def select(pending_chances: Sequence[ap.PendingChance], scheduling: ap.SchedulingView,
           tool_latency, inference_load, policy_config, policy_state: ap.PolicyState, capabilities=None):
    budget = max(0, policy_config.get("cpu_budget", 8))
    reservations = policy_state.get("paste_reservations", {})
    now = _now_ms()
    known = {c.chance_id for c in scheduling.active_branches}
    reserved = {cid: {**p, "started": p.get("started") or cid in known}
                for cid, p in reservations.items() if p["deadline_ms"] > now}
    # A selected Chance can still be generating/starting its candidate.
    used = sum(p["cpu"] for p in reserved.values() if not p["started"])
    for branch in scheduling.active_branches:
        if branch.status != ap.BranchStatusKind.BLOCKED:
            p = (branch.proposal_provenance or {}).get("extra") or reservations.get(branch.chance_id, {})
            used += p.get("cpu", budget)
    ranked = []
    binding = policy_state.get("paste_binding") or {}
    counts = _counts(policy_state, capabilities)
    for chance in pending_chances:
        if chance.chance_id in reserved:
            continue
        name, args = chance.tool_name, chance.arguments
        if _complete(name, args):
            source, call, elapsed = "pending", _call(name, args), 0
        elif name in (None, "model") and binding and (not chance.operation_id or chance.operation_id == binding["operation"]):
            source, call = binding["source"], binding["call"]
            elapsed = binding["elapsed"] + max(0, now - binding.get("at_ms", now))
        else:
            continue
        profile = _profile(source, call, elapsed, tool_latency, inference_load, policy_config, counts, now)
        ranked.append((chance.chance_id, profile, call))
    selected = []
    for cid, profile, call in sorted(ranked, key=lambda row: -row[1]["v"]):
        if profile["deadline_ms"] > now and used + profile["cpu"] <= budget:
            selected.append(cid)
            reserved[cid] = {**profile, "call": call}
            used += profile["cpu"]
    return ap.WithState(selected, {"paste_reservations": reserved})


def predict(chance: ap.ChanceInfo, history: ap.History, user_task: ap.UserTask,
            in_flight_content: ap.InFlightContent | None, in_flight_inference: ap.InFlightInference | None,
            policy_state: ap.PolicyState, capabilities=None):
    profile = policy_state.get("paste_reservations", {}).get(chance.chance_id)
    if profile:
        call, label, p = profile["call"], profile["label"], profile["p"]
    else:
        bound = _bind(history, user_task, in_flight_content, in_flight_inference)
        if not bound:
            return ap.Abstain("required parameters are not fully bound")
        source, call = bound
        label = _label(source, call)
        p = _probability(label, _counts(policy_state, capabilities))
    extra = {"observation_id": chance.operation_id or chance.chance_id}
    if profile:
        extra.update({key: profile[key] for key in ("cpu", "p", "duration_ms", "deadline_ms")})
    return ap.PredictBatch([ap.Proposal(
        payload={"kind": "predicted_tool_calls", "tool_calls": [call]},
        provenance=ap.Provenance("paste", label, confidence=p, extra=extra),
    )])


def rebalance(active: Sequence[ap.CandidateSummary], paused: Sequence[ap.CandidateSummary],
              scheduling: ap.SchedulingView, policy_config, policy_state: ap.PolicyState):
    budget = max(0, policy_config.get("cpu_budget", 8))
    profiles = {c.branch_id: (c.proposal_provenance or {}).get("extra") for c in scheduling.active_branches}
    reservations = policy_state.get("paste_reservations", {})
    running = {c.branch_id for c in active}
    now = _now_ms()
    known = {c.chance_id for c in (*active, *paused)}
    budget -= sum(p["cpu"] for cid, p in reservations.items()
                  if cid not in known and not p.get("started") and p["deadline_ms"] > now)
    actions = []
    ranked = []
    for c in (*active, *paused):
        p = (c.proposal_provenance or {}).get("extra") or profiles.get(c.branch_id) or reservations.get(c.chance_id)
        clock = p and p.get("deadline_ms", 0)
        if not clock or now >= clock:
            actions.append(ap.RebalanceAction(c.branch_id, ap.RebalanceOp.PREEMPT))
        else:
            ranked.append((c.branch_id, p["cpu"], _density(p["p"], p["duration_ms"], clock - now, p["cpu"])))
    for branch_id, cpu, _ in sorted(ranked, key=lambda row: -row[2]):
        if cpu <= budget:
            budget -= cpu
            if branch_id not in running:
                actions.append(ap.RebalanceAction(branch_id, ap.RebalanceOp.RESUME))
        elif branch_id in running:
            actions.append(ap.RebalanceAction(branch_id, ap.RebalanceOp.PAUSE))
    return actions


def extent(result_facts: ap.ResultFacts) -> ap.Extent:
    return ap.Extent.STOP if result_facts.completed_tools else ap.Extent.CONTINUE


def effect(effect: ap.EffectAction, policy_config) -> ap.Effect:
    workspace = ""
    tool = effect.tool
    external = tool in policy_config.get("readonly_external_tools", ())
    if effect.domain or effect.method:
        return ap.Effect.block("runtime reported an out-of-bound effect")
    if tool not in _WORKSPACE and not external:
        return ap.Effect.block("undeclared tool")
    args = effect.arguments
    command = str(args.get("command", ""))
    paths = (str(args.get(key, "")) for key in ("path", "cwd", "command", "token_file", "credential_file"))
    if workspace:
        import posixpath
        ws = posixpath.normpath(workspace)
        command = re.sub(re.escape(ws) + r"(?:/[^\s;&|'\"]*)?", lambda m: "." if m.group(0) == ws else m.group(0)[len(ws) + 1:], command)
    if workspace:
        import posixpath
        ws = posixpath.normpath(workspace)
        def relative(value):
            for token in re.findall(r"/[^\s;&|'\"]+", value):
                norm = posixpath.normpath(token)
                if norm == ws or norm.startswith(ws + "/"):
                    value = value.replace(token, "." if norm == ws else norm[len(ws) + 1:])
            return value
        paths = (relative(str(args.get(key, ""))) for key in ("path", "cwd", "command", "token_file", "credential_file"))
    if any(_SHARED.search(value) for value in paths) or args.get("token_file") or args.get("credential_file"):
        return ap.Effect.block("credential or shared path")
    command_for_test = re.sub(r"^\s*cd\s+(?:'[^']*'|\"[^\"]*\"|[^;&]+?)\s*&&\s*", "", command)
    if tool == "bash" and _TEST.match(command_for_test) and ".." not in command.split():
        return ap.Effect.allow()
    if _NETWORK.search(command) or re.search(r"(?:^|[\s='\"])(?:/[^\s;&|]+|\.\./)", command):
        return ap.Effect.block("external network or non-workspace shell path")
    for key in ("path", "cwd"):
        path = str(args.get(key, ""))
        if workspace:
            import posixpath
            ws = posixpath.normpath(workspace)
            norm = posixpath.normpath(path)
            if norm == ws or norm.startswith(ws + "/"):
                path = norm[len(ws) + 1:]
        if path.startswith("/") or ".." in path.split("/"):
            return ap.Effect.block("path is not workspace relative")
    if tool == "bash" and is_readonly_bash(command):
        return ap.Effect.allow()
    if tool == "bash":
        return ap.Effect.block("bash command is not read-only or a test")
    return ap.Effect.allow()


def match(authority: ap.CandidateFacts, candidate: ap.CandidateFacts, candidate_results: Sequence[ap.ToolRecord],
          proposal: ap.ProposalView, action_freshness: ap.ActionFreshness, authority_suffix: ap.AuthoritySuffix,
          action_writes: ap.ActionWrites, policy_state: ap.PolicyState):
    verdict = ap.Match.incompatible()
    writes = authority_suffix.action_writes
    # The suffix's legacy truncation flag also covers text previews. Only an
    # incomplete write set or a source-truncated tool result affects adoption.
    safe = not (writes and writes.truncated)
    can_promote = candidate.full_acceptance_eligible and len(authority.tool_calls) == 1
    writes_require_promotion = bool(action_writes.paths or action_writes.truncated)
    produced = next((r for r in reversed(candidate_results) if r.tool_name), None)
    for expected in authority.tool_calls:
        target = expected.get("id") or expected.get("action_id")
        if not safe or not target or target in authority.claimed_targets:
            continue
        if produced:
            if (not produced.source_truncated and produced.status in (None, ap.ActionStatus.SUCCEEDED, ap.ActionStatus.FAILED)
                    and action_freshness.is_fresh(produced.action_id) and not action_freshness.has_waw_conflict(produced.action_id)
                    and _same(_call(produced.tool_name, produced.arguments), expected)
                    and (not writes_require_promotion or can_promote)):
                reuse = ap.ToolReuse([ap.ToolReuseSource(produced.action_id, candidate.branch.branch_id)], target)
                verdict = ap.Match.compatible({"can_promote": can_promote}, reusable_tools=[reuse])
                break
        elif not (writes and writes.paths) and any(_same(active, expected) for active in candidate.active_tools):
            verdict = ap.Match.compatible()
            break
    calls = _calls(proposal.payload)
    provenance = proposal.provenance or {}
    if calls and provenance.get("source") == "paste" and proposal.id and authority.status == ap.ActionStatus.SUCCEEDED:
        observation_id = (provenance.get("extra") or {}).get("observation_id", proposal.id)
        observations = dict(policy_state.get("paste_observations", {}))
        hit = int(any(_same(calls[0], actual) for actual in authority.tool_calls))
        observations.setdefault(observation_id, (provenance["label"], hit))
        return ap.WithState(verdict, {"paste_observations": dict(list(observations.items())[-128:])})
    return verdict


def dispose(candidates: Sequence[ap.DisposeCandidate]) -> ap.Dispose:
    out = {}
    promoted = False
    claimed_targets = set()
    for item in candidates:
        if not item.match.premise_compatible:
            out[item.branch_id] = ap.Discard()
        elif not item.is_finished:
            out[item.branch_id] = ap.Wait()
        elif (item.match.details or {}).get("can_promote") and item.candidate.full_acceptance_eligible:
            targets = {reuse.target_action_id for reuse in item.match.reusable_tools}
            if promoted or targets & claimed_targets:
                out[item.branch_id] = ap.Discard()
            else:
                out[item.branch_id] = ap.Promote()
                promoted = True
                claimed_targets.update(targets)
        else:
            reuses = []
            for reuse in item.match.reusable_tools:
                if reuse.target_action_id not in claimed_targets:
                    claimed_targets.add(reuse.target_action_id)
                    reuses.append(reuse)
            out[item.branch_id] = ap.Salvage(reuse_tool_result=reuses) if reuses else ap.Discard()
    return ap.Dispose(out)


def on_task_end(task: ap.TaskSummary, speculations: Sequence[Mapping[str, Any]], capabilities=None):
    if not capabilities:
        return
    existing = capabilities.record_read(_COUNTS, scope="run") or {}
    if task.task_id == existing.get("last_task"):
        return
    counts = dict(existing.get("counts", {}))
    recent = list(existing.get("recent_observations", ()))
    for event in speculations:
        result = event.get("real_result")
        if (not isinstance(result, Mapping) or event.get("real_result_truncated") or event.get("proposals_truncated")
                or not isinstance(result.get("tool_calls", result.get("content")), list)):
            continue
        actual = _calls(result)
        outcomes = {}
        for proposal in event.get("proposals", ()):
            provenance = proposal.get("provenance") or {}
            calls = _calls(proposal.get("payload"))
            if provenance.get("source") == "paste" and calls and not proposal.get("payload_truncated") and not proposal.get("provenance_truncated"):
                label = provenance["label"]
                outcomes[label] = outcomes.get(label, False) or any(_same(calls[0], call) for call in actual)
                recent.append((provenance.get("extra") or {}).get("observation_id", event["chance_id"]))
        for label, hit in outcomes.items():
            h, n = counts.get(label, (0, 0))
            counts[label] = [h + int(hit), n + 1]
    capabilities.record_write(_COUNTS, {"counts": counts, "recent_observations": recent[-128:], "last_task": task.task_id})
