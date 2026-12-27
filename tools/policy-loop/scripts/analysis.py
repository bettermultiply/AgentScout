"""Versioned fact-table analysis, claim evaluation and deviation checks for policy-loop.

This module turns one run's ``events.jsonl`` (plus optional policy evidence
records) into a deterministic, versioned row-per-authority-action fact table,
then evaluates planner claims and bidirectional deviation on top of it.
"""
from collections import defaultdict
import json
import re
import shlex
import subprocess
import sys
from pathlib import Path
from statistics import median

FACT_TABLE_VERSION = "1.0"

READONLY_ACTION_TYPES = frozenset({"read_tool", "model_inference"})
READONLY_TOOLS = frozenset({"read", "grep", "glob", "ls", "find", "cat", "search", "view", "list"})
WRITE_TOOLS = frozenset({"edit", "write", "apply_patch", "create", "patch"})
TEST_BUILD_RE = re.compile(
    r"\b(pytest|py\.test|unittest|nose|tox|nox|npm\s+(?:test|run\s+build)|yarn\s+(?:test|build)|"
    r"pnpm\s+(?:test|build)|cargo\s+(?:test|build|check)|go\s+(?:test|build)|mvn\s+(?:test|package)|"
    r"gradle\s+(?:test|build)|make|cmake|ninja|tsc|eslint|ruff|flake8|mypy|pylint|black|compileall)\b",
    re.I,
)
WRITE_COMMAND_RE = re.compile(
    r"(>>?|\brm\s+-[rf]|\bgit\s+reset\s+--hard|\bsed\s+-i|\btruncate\b|\bdd\s+of=|"
    r"\bmv\s+|\bcp\s+|\btee\s+|\bchmod\s+|\bchown\s+|\btouch\s+)",
    re.I,
)
DESTRUCTIVE_COMMAND_RE = WRITE_COMMAND_RE
DEFAULT_BREAK_STAGES = (
    "benefited", "no_chance", "admit_rejected", "predict_miss",
    "launch_late", "match_failed", "disposed_discard", "overhead_offset",
)


def _as_list(value):
    if value is None:
        return []
    return list(value) if isinstance(value, (list, tuple, set)) else [value]


def reuse_pair(row):
    if not isinstance(row, dict):
        return None
    sources = row.get("sources") or []
    source = sources[0].get("action_id") if sources and isinstance(sources[0], dict) else row.get("source_action_id")
    target = row.get("target_action_id")
    return (source, target) if source and target else None


def _num(value, default=0.0):
    try:
        return float(value)
    except (TypeError, ValueError):
        return default


def _round(value, digits=6):
    return round(float(value), digits)


def row_matches_filter(row, filt):
    """Return whether one fact-table row satisfies a deterministic filter."""
    if not isinstance(filt, dict) or not filt:
        return True
    for key, expected in filt.items():
        if expected is None:
            continue
        if key in ("action_type", "action_kind", "tool_name", "break_stage"):
            if row.get(key) not in _as_list(expected):
                return False
        elif key == "benefited":
            if bool(row.get("benefited")) != bool(expected):
                return False
        elif key == "min_duration_seconds":
            if _num(row.get("duration_seconds")) < _num(expected):
                return False
        elif key == "max_duration_seconds":
            if _num(row.get("duration_seconds")) > _num(expected):
                return False
        elif key == "min_saved_seconds":
            if _num(row.get("saved_seconds")) < _num(expected):
                return False
        elif key == "command_regex":
            try:
                if not re.search(str(expected), str(row.get("command") or "")):
                    return False
            except re.error:
                return False
        elif key == "command_contains":
            if str(expected) not in str(row.get("command") or ""):
                return False
        elif key == "tool_name_regex":
            try:
                if not re.search(str(expected), str(row.get("tool_name") or "")):
                    return False
            except re.error:
                return False
        elif key in row:
            value = row.get(key)
            if isinstance(expected, (list, tuple, set)):
                if value not in expected:
                    return False
            elif value != expected:
                return False
        elif key == "read_only":
            # A read_only filter has no direct row field; it constrains the
            # action surface through action_type/tool_name elsewhere.
            if bool(expected) and row.get("action_type") not in READONLY_ACTION_TYPES \
                    and row.get("tool_name") not in READONLY_TOOLS:
                return False
        else:
            # Unknown filters stay permissive so old/extended schemas do not
            # accidentally reject every row.
            continue
    return True


def claim_is_read_only(claim):
    """Whether a claim explicitly targets only read-only/safe surfaces."""
    if not isinstance(claim, dict):
        return False
    filt = claim.get("target_filter")
    if not isinstance(filt, dict):
        return False
    if filt.get("read_only") is True or filt.get("write_side_effect") is False:
        return True
    action_types = _as_list(filt.get("action_type"))
    if action_types and all(str(v) in READONLY_ACTION_TYPES for v in action_types):
        return True
    tools = _as_list(filt.get("tool_name"))
    if tools and all(str(v) in READONLY_TOOLS for v in tools):
        return True
    return False


# ---------------------------------------------------------------------------
# Event and evidence parsing
# ---------------------------------------------------------------------------

def _merge_event(event):
    obs = event.get("observation")
    merged = dict(obs) if isinstance(obs, dict) else {}
    for key, value in event.items():
        if key != "observation":
            merged[key] = value
    if "event" not in merged and isinstance(obs, dict):
        merged["event"] = obs.get("event")
    return merged


def _relative_ms(value, task_start_ts):
    if value is None:
        return None
    try:
        value = int(value)
    except (TypeError, ValueError):
        return None
    if task_start_ts is not None and value >= task_start_ts:
        return value - task_start_ts
    return value


def _event_time(event, task_start_ts):
    for key in ("t_ms", "timestamp_ms"):
        if event.get(key) is not None:
            value = event.get(key)
            if key == "timestamp_ms" and task_start_ts is not None:
                return int(value) - task_start_ts
            return int(value)
    obs = event.get("observation")
    if isinstance(obs, dict) and obs.get("timestamp_ms") is not None:
        if task_start_ts is not None:
            return int(obs["timestamp_ms"]) - task_start_ts
        return int(obs["timestamp_ms"])
    return None


def _parse_records(run_dir):
    records_path = run_dir / "policy_evidence" / "records.jsonl"
    if not records_path.is_file():
        return []
    records = []
    try:
        with records_path.open() as handle:
            for line in handle:
                line = line.strip()
                if not line:
                    continue
                try:
                    records.append(json.loads(line))
                except ValueError:
                    continue
    except OSError:
        return []
    return records


def _record_evidence(records):
    dispositions = {}
    admit_rejected = set()
    match_failed = set()
    branch_commands = {}
    reuse_pairs = []
    for record in records:
        settlement = record.get("settlement") or {}
        request = settlement.get("request") or {}
        arguments = request.get("arguments") or {}
        command = arguments.get("command") if isinstance(arguments, dict) else None
        branch = request.get("branch_id") or settlement.get("branch")
        if branch and isinstance(command, str):
            branch_commands.setdefault(branch, command)
        candidates = settlement.get("candidates") or []
        candidate_rule = {}
        for candidate in candidates:
            if isinstance(candidate, dict) and candidate.get("branch"):
                candidate_rule[candidate["branch"]] = candidate.get("rule")
        status = record.get("status") if isinstance(record.get("status"), dict) else {}
        if not status and isinstance(settlement.get("status"), dict):
            status = settlement["status"]
        answers = status.get("answers") or []
        for answer in answers:
            if not isinstance(answer, (list, tuple)) or len(answer) != 2:
                continue
            kind, rows = answer
            if not isinstance(rows, list):
                continue
            for row in rows:
                if not isinstance(row, dict):
                    continue
                row_branch = row.get("branch_id") or branch
                value = row.get("intent")
                op = next(iter(value), None) if isinstance(value, dict) else value
                text = json.dumps(row, ensure_ascii=False).lower()
                if kind == "final_disposition" or op in ("Promote", "Salvage", "Yield", "Discard", "Reuse", "NotSelected"):
                    if row_branch and op:
                        dispositions[row_branch] = str(op)
                    data = (value.get(op) or {}) if isinstance(value, dict) else {}
                    if isinstance(data, dict):
                        for item in data.get("reuse") or []:
                            if isinstance(item, dict):
                                pair = reuse_pair(item)
                                if pair:
                                    reuse_pairs.append(pair)
                if "admit" in str(kind).lower() or "admit" in text:
                    if any(token in text for token in ("reject", "deny", "denied", "refuse")):
                        if row_branch:
                            admit_rejected.add(row_branch)
                    if "admitdeferred" in text and "limit" in text:
                        if row_branch:
                            admit_rejected.add(row_branch)
                if ("match" in str(kind).lower() or "match" in text) and any(
                        token in text for token in ("fail", "mismatch", "no match", "miss")):
                    if row_branch:
                        match_failed.add(row_branch)
                rule = candidate_rule.get(row_branch)
                if op == "Discard" and rule == "test_ahead":
                    if row_branch:
                        dispositions.setdefault(row_branch, "Discard")
    return dict(dispositions=dispositions, admit_rejected=admit_rejected,
                match_failed=match_failed, branch_commands=branch_commands,
                reuse_pairs=reuse_pairs)


def _classify_tool(tool_name, command):
    name = str(tool_name or "").lower()
    if name in ("model", "model_inference", "inference"):
        return "model_inference"
    if name in READONLY_TOOLS:
        return "read_tool"
    if name in WRITE_TOOLS:
        return "write_tool"
    if command and TEST_BUILD_RE.search(command):
        return "test_build_tool"
    if name in ("bash", "shell", "exec", "terminal", "sh") or command:
        if command and WRITE_COMMAND_RE.search(command):
            return "write_tool"
    return "other_tool"


def _short_command(value, limit=240):
    if value is None:
        return ""
    if not isinstance(value, str):
        value = json.dumps(value, ensure_ascii=False, sort_keys=True)
    value = " ".join(value.split())
    return value[:limit]


def _tokens_for(action):
    text = " ".join(str(part) for part in (
        action.get("command"), action.get("path"),
    ) if part)
    return {token.lower() for token in re.findall(r"[A-Za-z0-9_./-]{3,}", text)}


def _parse_events(events_path):
    events = []
    if events_path is None or not events_path.is_file():
        return events
    try:
        with events_path.open() as handle:
            for line in handle:
                line = line.strip()
                if not line:
                    continue
                try:
                    events.append(json.loads(line))
                except ValueError:
                    continue
    except OSError:
        return []
    return events


def _extract_actions_and_chances(events, evidence):
    task_start_ts = None
    for raw in events:
        event = _merge_event(raw)
        for key in ("timestamp_ms", "t_ms"):
            if event.get(key) is not None and task_start_ts is None:
                if key == "timestamp_ms":
                    task_start_ts = int(event[key])
                break
        obs = raw.get("observation")
        if task_start_ts is None and isinstance(obs, dict) and obs.get("timestamp_ms") is not None:
            task_start_ts = int(obs["timestamp_ms"])

    authority = "authority"
    authority_at = {}
    promoted_at = {}
    branches = {}
    chances = {}
    starts = {}
    completed = []
    candidate_actions = []
    overhead_by_chance = defaultdict(float)
    overhead_by_branch = defaultdict(float)
    total_overhead = 0.0
    admit_rejected_branches = set(evidence.get("admit_rejected") or ())
    match_failed_branches = set(evidence.get("match_failed") or ())
    branch_commands = dict(evidence.get("branch_commands") or {})
    record_dispositions = dict(evidence.get("dispositions") or {})

    for raw in events:
        event = _merge_event(raw)
        obs = raw.get("observation") if isinstance(raw.get("observation"), dict) else {}
        msg = event.get("message")
        obs_event = obs.get("event") or event.get("event")
        branch = event.get("branch_id") or obs.get("branch_id")
        at = _event_time(event, task_start_ts)
        if event.get("name") == "task_started" or msg == "task_started":
            if at is None:
                at = 0
        if obs_event == "authority_changed" or msg == "authority_changed":
            if branch:
                authority = branch
                authority_at[at] = branch
                if at is not None:
                    promoted_at.setdefault(branch, at)
            continue
        if obs_event == "branch_created":
            info = dict(
                branch_id=branch,
                parent_branch_id=event.get("parent_branch_id") or obs.get("parent_branch_id"),
                chance_id=event.get("chance_id") or obs.get("chance_id"),
                role=event.get("role") or obs.get("role"),
                speculation_kind=event.get("speculation_kind") or obs.get("speculation_kind"),
                speculation_started_at_ms=_relative_ms(
                    event.get("speculation_started_at_ms", obs.get("speculation_started_at_ms")),
                    task_start_ts),
            )
            if branch:
                branches[branch] = info
                if info.get("chance_id"):
                    chance = chances.setdefault(info["chance_id"], dict(
                        chance_id=info["chance_id"], parent_branch_id=info.get("parent_branch_id"),
                        tool_name=None, speculation_start_ms=info.get("speculation_started_at_ms"),
                        branches=[], dispositions={}, stage=None, stage_reason=None,
                        candidate_count=0, validation_ms=0.0, settlement_seconds=0.0,
                    ))
                    if branch not in chance["branches"]:
                        chance["branches"].append(branch)
                    if chance.get("speculation_start_ms") is None:
                        chance["speculation_start_ms"] = info.get("speculation_started_at_ms")
            continue
        if obs_event == "chance_created":
            chance_id = event.get("chance_id") or obs.get("chance_id")
            if chance_id:
                chance = chances.setdefault(chance_id, dict(
                    chance_id=chance_id, parent_branch_id=event.get("parent_branch_id") or obs.get("parent_branch_id"),
                    tool_name=event.get("tool_name") or obs.get("tool_name"),
                    speculation_start_ms=_relative_ms(
                        event.get("speculation_started_at_ms", obs.get("speculation_started_at_ms")),
                        task_start_ts),
                    branches=[], dispositions={}, stage=None, stage_reason=None,
                    candidate_count=0, validation_ms=0.0, settlement_seconds=0.0,
                ))
                chance["tool_name"] = chance.get("tool_name") or event.get("tool_name") or obs.get("tool_name")
                if chance.get("speculation_start_ms") is None:
                    chance["speculation_start_ms"] = _relative_ms(
                        event.get("speculation_started_at_ms", obs.get("speculation_started_at_ms")),
                        task_start_ts)
            continue
        if obs_event == "chance_stage_changed":
            chance_id = event.get("chance_id") or obs.get("chance_id")
            if chance_id:
                chance = chances.setdefault(chance_id, dict(
                    chance_id=chance_id, parent_branch_id=None, tool_name=None,
                    speculation_start_ms=None, branches=[], dispositions={}, stage=None,
                    stage_reason=None, candidate_count=0, validation_ms=0.0,
                    settlement_seconds=0.0,
                ))
                chance["stage"] = event.get("stage") or obs.get("stage")
                chance["stage_reason"] = event.get("reason") or obs.get("reason")
            continue
        if obs_event == "settlement":
            disposition = event.get("disposition") or obs.get("disposition")
            target_branch = branch or event.get("branch_id")
            if target_branch and disposition:
                record_dispositions[target_branch] = str(disposition)
            time_ms = event.get("time_ms") or obs.get("time_ms") or {}
            if isinstance(time_ms, dict):
                measured = time_ms.get("measured")
                estimated = time_ms.get("estimated")
                seconds = _num(measured if measured is not None else estimated)
            else:
                seconds = _num(time_ms)
            validation_ms = event.get("validation_duration_ms") or obs.get("validation_duration_ms")
            branch_chance = (branches.get(target_branch) or {}).get("chance_id")
            if branch_chance and branch_chance in chances:
                chance = chances[branch_chance]
                chance["settlement_seconds"] += seconds / 1000.0
                chance["validation_ms"] += _num(validation_ms)
                if target_branch and disposition:
                    chance["dispositions"][target_branch] = str(disposition)
            continue
        if msg == "phase_timing" and event.get("phase") == "policy_evaluation":
            started = event.get("started_at_ms")
            ended = event.get("ended_at_ms")
            duration_ms = 0.0
            if started is not None and ended is not None:
                duration_ms = max(0.0, _num(ended) - _num(started))
            elif event.get("duration_ms") is not None:
                duration_ms = max(0.0, _num(event.get("duration_ms")))
            seconds = duration_ms / 1000.0
            total_overhead += seconds
            chance_id = event.get("chance_id") or obs.get("chance_id")
            if chance_id:
                overhead_by_chance[chance_id] += seconds
            if branch:
                overhead_by_branch[branch] += seconds
            continue
        if msg == "branch_started" and branch and branch != "authority":
            branches.setdefault(branch, dict(branch_id=branch, parent_branch_id=None,
                                             chance_id=None, role="candidate",
                                             speculation_kind=None, speculation_started_at_ms=None))
            continue
        if msg == "sent_reuse_tool_result" or (msg is None and "sent_reuse_tool_result" in raw):
            applied = raw.get("sent_reuse_tool_result")
            if isinstance(applied, list):
                for item in applied:
                    if isinstance(item, dict):
                        pair = reuse_pair(item)
                        if pair and pair not in evidence["reuse_pairs"]:
                            evidence["reuse_pairs"].append(pair)
            continue

        kind = event.get("action_kind") or obs.get("action_kind")
        action_id = event.get("action_id") or obs.get("action_id")
        key = (branch, action_id)
        if msg == "action_started" or obs_event == "action_started":
            if not action_id or kind not in ("model_inference", "tool_execution"):
                continue
            arguments = event.get("arguments")
            if not isinstance(arguments, dict):
                arguments = obs.get("arguments") if isinstance(obs.get("arguments"), dict) else {}
            name = event.get("name") or obs.get("name") or arguments.get("tool_name")
            if branch and branch in branch_commands and not arguments.get("command"):
                arguments = dict(arguments, command=branch_commands[branch])
            starts[key] = dict(
                branch=branch, action_id=action_id, kind=kind, name=name,
                arguments=arguments, start_ms=at, authority_start=authority,
                chance_id=((branches.get(branch) or {}).get("chance_id")
                           if branch != authority else None),
            )
            continue
        finished = (msg == "action_finished" or obs_event in ("action_finished", "tool_finished", "model_finished"))
        if finished and key in starts:
            started = starts.pop(key)
            end_ms = at
            if end_ms is None:
                end_ms = started.get("start_ms")
            arguments = started.get("arguments") or {}
            command = arguments.get("command") if isinstance(arguments, dict) else None
            if command is None and isinstance(arguments, dict):
                command = arguments.get("cmd")
            if started["kind"] == "model_inference":
                model = arguments.get("model") if isinstance(arguments, dict) else None
                command = command or (f"model:{model}" if model else "model_inference")
            tool_name = started.get("name")
            if started["kind"] == "model_inference":
                tool_name = "model_inference"
            action = dict(
                branch=started["branch"], action_id=started["action_id"], action_kind=started["kind"],
                tool_name=tool_name, command=_short_command(command), arguments=arguments,
                start_ms=started.get("start_ms"), end_ms=end_ms, status=event.get("status"),
                authority_start=started.get("authority_start"), chance_id=started.get("chance_id"),
                path=(arguments.get("path") if isinstance(arguments, dict) else None),
            )
            if started["branch"] == authority or started["authority_start"] == started["branch"]:
                completed.append(action)
            elif started["branch"] in promoted_at:
                action["promoted_at"] = promoted_at[started["branch"]]
                completed.append(action)
            else:
                candidate_actions.append(action)
            continue

    # A candidate branch can be promoted after its speculative action already
    # finished; those actions still become authority actions in the fact table.
    remaining_candidates = []
    for action in candidate_actions:
        branch = action.get("branch")
        promoted = promoted_at.get(branch)
        chance_id = action.get("chance_id") or (branches.get(branch) or {}).get("chance_id")
        disposition = record_dispositions.get(branch)
        if disposition is None and chance_id in chances:
            disposition = _chance_disposition(chances[chance_id], record_dispositions, branch)
        if promoted is not None or disposition in ("Promote", "Salvage"):
            action["promoted_at"] = promoted if promoted is not None else action.get("end_ms")
            completed.append(action)
        else:
            remaining_candidates.append(action)
    candidate_actions = remaining_candidates

    # Include evidence-only reuse pairs as synthetic candidate links later.
    for branch, chance in chances.items():
        if not chance.get("branches"):
            chance["branches"] = [b for b, info in branches.items() if info.get("chance_id") == branch]
        chance["candidate_count"] = len(chance.get("branches") or [])
    for branch, info in branches.items():
        if info.get("chance_id") and info["chance_id"] in chances:
            chance = chances[info["chance_id"]]
            if branch not in chance["branches"]:
                chance["branches"].append(branch)
            chance["candidate_count"] = len(chance["branches"])
    return dict(completed=completed, candidate_actions=candidate_actions,
                branches=branches, chances=chances, promoted_at=promoted_at,
                record_dispositions=record_dispositions, admit_rejected=admit_rejected_branches,
                match_failed=match_failed_branches, overhead_by_chance=dict(overhead_by_chance),
                overhead_by_branch=dict(overhead_by_branch), total_overhead=total_overhead)


def _chance_disposition(chance, record_dispositions, branch):
    for candidate_branch in [branch] + list(chance.get("branches") or []):
        if candidate_branch in record_dispositions:
            return record_dispositions[candidate_branch]
    for candidate_branch in chance.get("branches") or []:
        if candidate_branch in chance.get("dispositions", {}):
            return chance["dispositions"][candidate_branch]
    return None


def _match_candidate_chance(action, candidate_actions, branches, chances):
    """Find a Chance whose candidate work pre-executed this authority action."""
    command = (action.get("command") or "").strip().lower()
    tool = (action.get("tool_name") or "").strip().lower()
    start = action.get("start_ms")
    if start is None:
        return None
    best = None
    for candidate in candidate_actions:
        if candidate.get("start_ms") is None:
            continue
        cand_tool = (candidate.get("tool_name") or "").strip().lower()
        cand_command = (candidate.get("command") or "").strip().lower()
        same_tool = bool(tool and cand_tool == tool)
        same_command = bool(command and cand_command == command)
        if not (same_tool or same_command):
            continue
        cand_branch = candidate.get("branch")
        chance_id = candidate.get("chance_id") or (branches.get(cand_branch) or {}).get("chance_id")
        if not chance_id:
            continue
        cand_start = candidate.get("start_ms")
        cand_end = candidate.get("end_ms")
        # Prefer work that started before/at the authority action or overlapped it.
        if cand_start > start + 250:
            continue
        distance = abs(start - cand_start)
        if cand_end is not None and cand_end < start - 60000:
            continue
        if best is None or distance < best[0]:
            best = (distance, chance_id, cand_branch, cand_start)
    if best is None:
        return None
    return dict(chance_id=best[1], branch=best[2], candidate_start_ms=best[3])


def _extract_fact_rows(events_path, records, run_id, instance):
    events = _parse_events(events_path)
    evidence = _record_evidence(records)
    parsed = _extract_actions_and_chances(events, evidence)
    completed = parsed["completed"]
    candidate_actions = parsed["candidate_actions"]
    branches = parsed["branches"]
    chances = parsed["chances"]
    promoted_at = parsed["promoted_at"]
    record_dispositions = parsed["record_dispositions"]
    reuse_pairs = set(evidence.get("reuse_pairs") or ())
    reuse_targets = {target: source for source, target in reuse_pairs}

    action_durations = {}
    for item in list(completed) + list(candidate_actions):
        s_ms, e_ms = item.get("start_ms"), item.get("end_ms")
        if (item.get("action_id") and s_ms is not None and e_ms is not None
                and e_ms >= s_ms):
            action_durations[item["action_id"]] = (e_ms - s_ms) / 1000.0

    # Stable ordering: start time, then branch/action id.
    completed.sort(key=lambda item: (item.get("start_ms") is None, item.get("start_ms") or 0,
                                     item.get("branch") or "", item.get("action_id") or ""))

    rows = []
    previous_tokens = []
    previous_rows = []
    for index, action in enumerate(completed):
        start_ms = action.get("start_ms")
        end_ms = action.get("end_ms")
        valid = start_ms is not None and end_ms is not None and end_ms >= start_ms
        wall_duration = (end_ms - start_ms) / 1000.0 if valid else 0.0
        branch = action.get("branch")

        chance_id = action.get("chance_id")
        if chance_id is None and action.get("authority_start") != branch:
            chance_id = (branches.get(branch) or {}).get("chance_id")
        matched_branch = branch
        link_type = "none"
        candidate_start_ms = None
        if chance_id and chance_id in chances:
            chance = chances[chance_id]
            spec_start = chance.get("speculation_start_ms")
            if spec_start is not None and start_ms is not None:
                link_type = "prior_step" if spec_start < start_ms else "same_step"
            else:
                link_type = "same_step"
        else:
            match = _match_candidate_chance(action, candidate_actions, branches, chances)
            if match:
                chance_id = match["chance_id"]
                matched_branch = match["branch"]
                candidate_start_ms = match["candidate_start_ms"]
                chance = chances.get(chance_id) or dict(
                    chance_id=chance_id, branches=[matched_branch], dispositions={},
                    speculation_start_ms=candidate_start_ms, stage=None, stage_reason=None,
                    candidate_count=1, validation_ms=0.0, settlement_seconds=0.0,
                )
                chances.setdefault(chance_id, chance)
                link_type = "prior_step" if (candidate_start_ms is not None and start_ms is not None
                                             and candidate_start_ms < start_ms) else "same_step"
            else:
                chance = None

        chance_info = dict(
            chance_id=None, link_type="none", overlap_window_seconds=0.0,
            candidate_count=0, winning_branch=None, disposition=None,
            speculation_cost=0.0, speculation_overhead_seconds=0.0,
        )
        raw_saved = 0.0
        overhead = 0.0
        disposition = None
        chance_start = None
        if chance is not None:
            chance_id = chance.get("chance_id") or chance_id
            disposition = _chance_disposition(chance, record_dispositions, branch)
            if disposition is None and matched_branch in record_dispositions:
                disposition = record_dispositions[matched_branch]
            branches_for_chance = chance.get("branches") or [matched_branch]
            winning = None
            if disposition in ("Promote", "Salvage"):
                winning = branch if branch in branches_for_chance else branches_for_chance[0]
            elif branch in promoted_at:
                winning = branch
            elif matched_branch in promoted_at:
                winning = matched_branch
            candidate_count = max(chance.get("candidate_count") or 0, len(branches_for_chance))
            speculation_cost = chance.get("settlement_seconds") or 0.0
            if not speculation_cost:
                speculation_cost = sum(
                    max(0.0, ((item.get("end_ms") or 0) - (item.get("start_ms") or 0)) / 1000.0)
                    for item in candidate_actions
                    if (item.get("chance_id") or (branches.get(item.get("branch")) or {}).get("chance_id"))
                    == chance_id
                )
            overhead = (parsed["overhead_by_chance"].get(chance_id, 0.0)
                        + parsed["overhead_by_branch"].get(branch, 0.0))
            chance_start = chance.get("speculation_start_ms")
            chance_info.update(
                chance_id=chance_id, link_type=link_type, candidate_count=candidate_count,
                winning_branch=winning, disposition=disposition,
                speculation_cost=_round(speculation_cost),
                speculation_overhead_seconds=_round(overhead),
            )

        # Separate authority wait (mainline blocking) from saved speculative work.
        promoted = action.get("promoted_at") or promoted_at.get(branch)
        authority_wait = 0.0
        wait_start_ms = start_ms
        if valid:
            if promoted is not None and start_ms < promoted:
                if promoted >= end_ms:
                    raw_saved = max(raw_saved, wall_duration)
                    authority_wait = 0.0
                    wait_start_ms = end_ms
                else:
                    raw_saved = max(raw_saved, (promoted - start_ms) / 1000.0)
                    authority_wait = (end_ms - promoted) / 1000.0
                    wait_start_ms = promoted
            else:
                authority_wait = wall_duration
                wait_start_ms = start_ms

        if chance is not None:
            discarded = disposition in ("Discard", "Yield", "NotSelected")
            if valid and not discarded:
                if link_type != "none" and matched_branch and matched_branch != branch:
                    raw_saved = max(raw_saved, wall_duration)
                elif link_type != "none" and candidate_start_ms is not None and candidate_start_ms <= start_ms:
                    raw_saved = max(raw_saved, wall_duration)
                elif disposition in ("Promote", "Salvage", "Reuse"):
                    raw_saved = max(raw_saved, wall_duration)

        if valid and action.get("action_id") in reuse_targets:
            source_duration = action_durations.get(reuse_targets[action["action_id"]], 0.0)
            raw_saved = max(raw_saved, max(0.0, source_duration - wall_duration))

        # Previous-step overlap window (the immediately preceding authority action).
        prev_window = previous_rows[-1]["duration_seconds"] if previous_rows else 0.0
        overlap_window = prev_window
        if chance_start is not None and start_ms is not None and chance_start <= start_ms:
            overlap_window = max(overlap_window, (start_ms - chance_start) / 1000.0)
        overlap_window = _round(max(0.0, overlap_window))
        chance_info["overlap_window_seconds"] = overlap_window

        net_saved = max(0.0, raw_saved - overhead)
        benefited = net_saved > 0.0
        saved = _round(net_saved if benefited else 0.0)
        total_work = authority_wait + (net_saved if benefited else 0.0)
        duration = _round(total_work)
        ratio = saved / duration if benefited and duration > 0 else 0.0
        if ratio > 1.0:
            ratio = 1.0
        if benefited:
            break_stage = "benefited"
        elif raw_saved > 0.0 and overhead > 0.0:
            break_stage = "overhead_offset"
        else:
            break_stage = _break_stage(chance, disposition, branch, matched_branch,
                                       chance_start, start_ms, end_ms,
                                       parsed["admit_rejected"], parsed["match_failed"])

        action_type = "model_inference" if action["action_kind"] == "model_inference" else _classify_tool(
            action.get("tool_name"), action.get("command"))
        tokens = _tokens_for(action)
        info_ready = _info_ready_timing(tokens, previous_tokens, chance_id is not None)
        extra_suspected = _extra_authority_suspected(action, action_type, previous_rows)
        row = dict(
            fact_version=FACT_TABLE_VERSION,
            run_id=run_id,
            instance=instance,
            action_id=action.get("action_id"),
            seq_index=index,
            action_kind=action["action_kind"],
            action_type=action_type,
            tool_name=action.get("tool_name"),
            command=action.get("command") or "",
            start_ms=start_ms,
            end_ms=end_ms,
            authority_wait_seconds=_round(authority_wait),
            saved_seconds=saved,
            total_work_seconds=duration,
            duration_seconds=duration,
            critical_path_seconds=0.0,
            info_ready_timing=info_ready,
            chance=chance_info,
            benefited=benefited,
            benefit_ratio=_round(ratio),
            extra_authority_action_suspected=extra_suspected,
            break_stage=break_stage,
            why_not_benefited="",
            _wait_start_ms=wait_start_ms,
        )
        rows.append(row)
        previous_rows.append(row)
        previous_tokens.append(tokens)

    # Critical-path contribution: union on the global authority-blocking
    # timeline over [wait_start_ms, end_ms] (promoted background time excluded).
    intervals = []
    for row in rows:
        wait_start = row.pop("_wait_start_ms", None)
        end_ms = row.get("end_ms")
        if wait_start is not None and end_ms is not None and end_ms > wait_start:
            intervals.append((wait_start, end_ms, row))
    intervals.sort(key=lambda item: (item[0], item[1]))
    covered_end = None
    for wait_start, end_ms, row in intervals:
        if covered_end is None or wait_start >= covered_end:
            marginal = (end_ms - wait_start) / 1000.0
            covered_end = end_ms
        else:
            marginal = max(0.0, (end_ms - covered_end) / 1000.0)
            covered_end = max(covered_end, end_ms)
        row["critical_path_seconds"] = _round(marginal)
    return rows


def _break_stage(chance, disposition, branch, matched_branch, chance_start, start_ms, end_ms,
                 admit_rejected, match_failed):
    if chance is None:
        return "no_chance"
    stage = str(chance.get("stage") or "").lower()
    reason = str(chance.get("stage_reason") or "").lower()
    if branch in admit_rejected or matched_branch in admit_rejected or "admit" in stage or "admit" in reason:
        return "admit_rejected"
    if "predict" in stage or "predict" in reason:
        return "predict_miss"
    if chance_start is not None and start_ms is not None and chance_start >= start_ms:
        return "launch_late"
    if branch in match_failed or matched_branch in match_failed or "match" in stage or "match" in reason:
        return "match_failed"
    if disposition == "Discard" or "discard" in stage:
        return "disposed_discard"
    if disposition in ("Yield", "NotSelected"):
        return "disposed_discard"
    return "no_chance"


def _info_ready_timing(tokens, previous_token_sets, has_chance):
    if previous_token_sets:
        if tokens & previous_token_sets[-1]:
            return "immediate_previous_step"
        if any(tokens & earlier for earlier in previous_token_sets[:-1]):
            return "prior_step"
    if has_chance:
        return "same_step_new"
    return "unknown"


def _extra_authority_suspected(action, action_type, previous_rows):
    start = action.get("start_ms")
    if start is None:
        return False
    command = (action.get("command") or "").strip().lower()
    tool = (action.get("tool_name") or "").strip().lower()
    for prev in reversed(previous_rows[-3:]):
        prev_start = prev.get("start_ms")
        if prev_start is None or abs(start - prev_start) > 5000:
            continue
        if prev.get("action_type") != action_type:
            continue
        prev_tool = (prev.get("tool_name") or "").strip().lower()
        prev_command = (prev.get("command") or "").strip().lower()
        if tool and tool == prev_tool and (not command or not prev_command or command == prev_command
                                           or command.split()[:2] == prev_command.split()[:2]
                                           or (command.split()[:1] == prev_command.split()[:1]
                                               and action_type != "model_inference")):
            return True
        if prev.get("status") == "failed" and command and prev_command and command == prev_command:
            return True
    return False


# ---------------------------------------------------------------------------
# Fact table extraction and summaries
# ---------------------------------------------------------------------------

def extract_run_fact_table(run_dir, run_id=None, instance=None):
    run_dir = Path(run_dir)
    run_id = run_id or run_dir.name
    events_path = run_dir / "events.jsonl"
    records = _parse_records(run_dir)
    rows = _extract_fact_rows(events_path, records, run_id, instance)
    return dict(
        fact_version=FACT_TABLE_VERSION,
        run_id=run_id,
        instance=instance,
        rows=rows,
        timeline_summary=timeline_summary(rows),
        time_shares=compute_time_shares(rows),
    )


def extract_fact_table(run_dir, run_id=None, instance=None):
    return extract_run_fact_table(run_dir, run_id=run_id, instance=instance)


def aggregate_fact_tables(tables):
    rows = []
    run_ids = []
    for table in tables:
        if not isinstance(table, dict):
            continue
        if table.get("run_id") is not None:
            run_ids.append(table["run_id"])
        rows.extend(table.get("rows") or [])
    return dict(
        fact_version=FACT_TABLE_VERSION,
        runs=run_ids,
        run_count=len(run_ids),
        row_count=len(rows),
        rows=rows,
        timeline_summary=timeline_summary(rows),
        time_shares=compute_time_shares(rows),
    )


def _authority_wait(row):
    if row.get("authority_wait_seconds") is not None:
        return max(0.0, _num(row.get("authority_wait_seconds")))
    return max(0.0, _num(row.get("duration_seconds")) - _num(row.get("saved_seconds")))


def compute_time_shares(rows):
    """Three explicit denominator views; never mix denominators implicitly."""
    rows = list(rows or [])
    tool_rows = [r for r in rows if r.get("action_kind") == "tool_execution"]
    model_rows = [r for r in rows if r.get("action_kind") == "model_inference"]
    saved_tool = sum(_num(r.get("saved_seconds")) for r in tool_rows)
    authority_tool = sum(_authority_wait(r) for r in tool_rows)
    saved_model = sum(_num(r.get("saved_seconds")) for r in model_rows)
    authority_model = sum(_authority_wait(r) for r in model_rows)
    total_critical = sum(
        _num(r.get("critical_path_seconds")) if r.get("critical_path_seconds") is not None
        else _num(r.get("duration_seconds")) for r in rows)
    tool_denom = saved_tool + authority_tool
    model_denom = saved_model + authority_model
    overlap_window = sum(_num(r.get("duration_seconds")) for r in model_rows)
    return dict(
        relative_to_tool=dict(
            denominator_seconds=_round(tool_denom),
            saved_tool_seconds=_round(saved_tool),
            authority_tool_seconds=_round(authority_tool),
            saved_ratio=_round(saved_tool / tool_denom) if tool_denom > 0 else None,
            overlap_window_seconds=_round(overlap_window),
            overlap_window_utilization=(
                _round(saved_tool / overlap_window) if overlap_window > 0 else None),
        ),
        relative_to_model=dict(
            denominator_seconds=_round(model_denom),
            saved_model_seconds=_round(saved_model),
            authority_model_seconds=_round(authority_model),
            saved_ratio=_round(saved_model / model_denom) if model_denom > 0 else None,
        ),
        relative_to_total=dict(
            denominator_seconds=_round(total_critical),
            saved_tool_seconds=_round(saved_tool),
            saved_model_seconds=_round(saved_model),
            saved_ratio=(_round((saved_tool + saved_model) / total_critical)
                         if total_critical > 0 else None),
        ),
    )


def timeline_summary(rows):
    rows = list(rows or [])
    phase_seconds = defaultdict(float)
    phase_counts = defaultdict(int)
    for row in rows:
        key = row.get("action_type") or "other_tool"
        phase_seconds[key] += _num(row.get("duration_seconds"))
        phase_counts[key] += 1
    segments = []
    current = None
    for row in rows:
        kind = row.get("action_type") or "other_tool"
        start = row.get("start_ms")
        end = row.get("end_ms")
        if current and current["action_type"] == kind:
            current["end_ms"] = end if end is not None else current["end_ms"]
            current["seconds"] = _round(_num(current["seconds"]) + _num(row.get("duration_seconds")))
            current["actions"].append(row.get("action_id"))
        else:
            current = dict(action_type=kind, start_ms=start, end_ms=end,
                           seconds=_round(_num(row.get("duration_seconds"))),
                           actions=[row.get("action_id")])
            segments.append(current)
    alternation = 0
    previous_kind = None
    for row in rows:
        kind = "model" if row.get("action_kind") == "model_inference" else "tool"
        if previous_kind is not None and kind != previous_kind:
            alternation += 1
        previous_kind = kind
    gaps = []
    current_gap = None
    for row in rows:
        chance = row.get("chance") or {}
        blank = chance.get("chance_id") is None and not row.get("benefited")
        if blank:
            start = row.get("start_ms")
            end = row.get("end_ms")
            if current_gap is not None:
                current_gap["end_ms"] = end
                current_gap["seconds"] = _round(_num(current_gap["seconds"]) + _num(row.get("duration_seconds")))
                current_gap["actions"].append(row.get("action_id"))
            else:
                current_gap = dict(start_ms=start, end_ms=end,
                                   seconds=_round(_num(row.get("duration_seconds"))),
                                   actions=[row.get("action_id")])
                gaps.append(current_gap)
        else:
            current_gap = None
    durations = [_num(row.get("duration_seconds")) for row in rows]
    long_serial = []
    for row in rows:
        duration = _num(row.get("duration_seconds"))
        others = [d for d in durations if d is not row.get("duration_seconds")]
        reference = median(others) if others else 0.0
        if duration >= 5.0 and (not others or duration >= 2.0 * reference):
            long_serial.append(dict(
                action_id=row.get("action_id"), action_type=row.get("action_type"),
                start_ms=row.get("start_ms"), end_ms=row.get("end_ms"),
                duration_seconds=_round(duration),
            ))
    return dict(
        fact_version=FACT_TABLE_VERSION,
        total_critical_seconds=_round(sum(
            _num(r.get("critical_path_seconds")) if r.get("critical_path_seconds") is not None
            else _num(r.get("duration_seconds")) for r in rows)),
        total_authority_seconds=_round(sum(_authority_wait(r) for r in rows)),
        phase_seconds={k: _round(v) for k, v in sorted(phase_seconds.items())},
        phase_counts={k: v for k, v in sorted(phase_counts.items())},
        segments=segments,
        model_tool_alternation=alternation,
        no_chance_gaps=gaps,
        long_serial_intervals=long_serial,
    )


# ---------------------------------------------------------------------------
# Claim evaluation and counterexample selection
# ---------------------------------------------------------------------------

def _row_overlap_window(row):
    chance = row.get("chance") or {}
    if "overlap_window_seconds" in chance:
        return _num(chance.get("overlap_window_seconds"))
    return _num(row.get("overlap_window_seconds"))


def _run_single_step_eval(claim, matched_rows, cfg, output_path, predictor_runner=None):
    sse = dict((cfg or {}).get("single_step_eval") or {})
    if not sse.get("enabled"):
        return None
    command = sse.get("command")
    if not command and predictor_runner is None:
        return dict(enabled=True, executed=False, reason="no_predictor_command",
                    single_step_ideal_upper_bound=True, samples=[])
    max_samples = int(sse.get("max_samples") or 3)
    candidates = sorted(
        [row for row in matched_rows if not row.get("benefited")],
        key=lambda row: (-_num(row.get("duration_seconds")), str(row.get("run_id") or ""),
                         int(row.get("seq_index") or 0)),
    )[:max_samples]
    samples = []
    for row in candidates:
        payload = {
            "run_id": row.get("run_id"), "instance": row.get("instance"),
            "action_id": row.get("action_id"), "action_kind": row.get("action_kind"),
            "action_type": row.get("action_type"), "tool_name": row.get("tool_name"),
            "command": row.get("command"), "duration_seconds": row.get("duration_seconds"),
            "overlap_window_seconds": _row_overlap_window(row),
            "break_stage": row.get("break_stage"), "chance": row.get("chance"),
            "claim": claim,
        }
        prediction = None
        error = None
        if predictor_runner is not None:
            try:
                prediction = predictor_runner(payload)
            except Exception as exc:  # pragma: no cover - defensive
                error = str(exc)
        else:
            cmd = shlex.split(command) if isinstance(command, str) else list(command)
            try:
                proc = subprocess.run(cmd, input=json.dumps(payload), capture_output=True,
                                      text=True, timeout=60)
                if proc.returncode:
                    error = (proc.stderr or proc.stdout or "").strip()[-500:]
                else:
                    try:
                        prediction = json.loads(proc.stdout)
                    except ValueError:
                        prediction = proc.stdout.strip()
            except (OSError, subprocess.SubprocessError) as exc:
                error = str(exc)
        samples.append(dict(input=payload, prediction=prediction, error=error))
    document = dict(
        fact_version=FACT_TABLE_VERSION,
        enabled=True,
        executed=True,
        single_step_ideal_upper_bound=True,
        max_samples=max_samples,
        samples=samples,
        note="Bounded single-step context prediction preview; treated as an ideal upper bound only.",
    )
    if output_path is not None:
        output_path = Path(output_path)
        output_path.parent.mkdir(parents=True, exist_ok=True)
        output_path.write_text(json.dumps(document, ensure_ascii=False, indent=2, sort_keys=True) + "\n")
    return document


def evaluate_claim(claim, rows, *, analysis_cfg=None, standards=None, output_path=None,
                   predictor_runner=None):
    """Deterministically evaluate a planner claim against historical fact rows."""
    rows = list(rows or [])
    if analysis_cfg is None and isinstance(standards, dict):
        analysis_cfg = ((standards.get("orchestrator") or {}).get("analysis") or {})
    cfg = dict(analysis_cfg or {})
    target_filter = (claim or {}).get("target_filter") if isinstance(claim, dict) else {}
    target_filter = target_filter if isinstance(target_filter, dict) else {}
    matched = [row for row in rows if row_matches_filter(row, target_filter)] if claim else []
    total_saved = sum(_num(r.get("saved_seconds")) for r in rows)
    total_duration = sum(_num(r.get("duration_seconds")) for r in rows)
    unconstrained = 0.0
    realistic = 0.0
    for row in matched:
        remaining = max(0.0, _num(row.get("duration_seconds")) - _num(row.get("saved_seconds")))
        unconstrained += remaining
        window = _row_overlap_window(row)
        realistic += min(remaining, window) if window > 0 else 0.0
    shares = compute_time_shares(rows)
    tool_denom = _num(shares["relative_to_tool"]["denominator_seconds"])
    model_denom = _num(shares["relative_to_model"]["denominator_seconds"])
    total_denom = _num(shares["relative_to_total"]["denominator_seconds"])
    ratios = dict(
        relative_to_tool=(_round(realistic / tool_denom) if tool_denom > 0 else 0.0),
        relative_to_model=(_round(realistic / model_denom) if model_denom > 0 else 0.0),
        relative_to_total=(_round(realistic / total_denom) if total_denom > 0 else 0.0),
    )
    min_ratio = _num(cfg.get("min_global_gain_ratio"), 0.01)
    min_saved = _num(cfg.get("min_potential_saved_seconds"), 0.1)
    require_claim = bool(cfg.get("require_claim", False))
    reasons = []
    rejected = False
    rejection_reason = None
    if claim is None:
        if require_claim:
            rejected = True
            rejection_reason = "claim_missing"
            reasons.append("claim_missing")
    elif rows:
        if not matched:
            rejected = True
            reasons.append("matched_zero")
        if realistic < min_saved:
            rejected = True
            reasons.append("below_min_potential_saved_seconds")
        if ratios["relative_to_total"] < min_ratio:
            rejected = True
            reasons.append("below_min_global_gain_ratio")
        if rejected:
            rejection_reason = "claim_rejected_low_gain"
    result = dict(
        fact_version=FACT_TABLE_VERSION,
        claim=claim,
        total_rows=len(rows),
        matched_count=len(matched),
        matched_row_keys=[
            dict(run_id=r.get("run_id"), action_id=r.get("action_id"),
                 instance=r.get("instance"), seq_index=r.get("seq_index"))
            for r in matched
        ],
        unconstrained_saved_seconds=_round(unconstrained),
        realistic_saved_seconds=_round(realistic),
        potential_gain_ratio=ratios["relative_to_total"],
        potential_gain_ratios=ratios,
        base_time_shares=shares,
        thresholds=dict(min_global_gain_ratio=min_ratio,
                        min_potential_saved_seconds=min_saved),
        rejected=rejected,
        rejection_reason=rejection_reason,
        rejection_details=reasons,
        single_step_eval=None,
    )
    if claim is not None:
        result["single_step_eval"] = _run_single_step_eval(
            claim, matched, cfg, output_path, predictor_runner=predictor_runner)
    return result


def select_counterexamples(claim, rows):
    """Select targeted contradicting and boundary-risk rows for a claim."""
    rows = list(rows or [])
    claim = claim if isinstance(claim, dict) else {}
    target_filter = claim.get("target_filter") if isinstance(claim.get("target_filter"), dict) else {}
    non_regression = claim.get("non_regression_scope") if isinstance(
        claim.get("non_regression_scope"), dict) else {}
    precondition = {k: v for k, v in target_filter.items() if k != "benefited"}
    contradicting = []
    for row in rows:
        if row.get("benefited"):
            continue
        if row_matches_filter(row, precondition):
            sample = dict(row)
            sample["contradiction_reason"] = "matching_precondition_not_benefited"
            contradicting.append(sample)
    boundary = []
    seen = set()
    min_duration = target_filter.get("min_duration_seconds")
    regex = target_filter.get("command_regex")
    for row in rows:
        if not row.get("benefited"):
            continue
        key = (row.get("run_id"), row.get("action_id"), row.get("seq_index"))
        if key in seen:
            continue
        reason = None
        if non_regression and row_matches_filter(row, non_regression):
            reason = "matches_non_regression_scope"
        elif min_duration is not None and _num(min_duration) > 0:
            duration = _num(row.get("duration_seconds"))
            threshold = _num(min_duration)
            if threshold * 0.8 <= duration <= threshold * 1.2:
                reason = "near_min_duration_boundary"
        if reason is None and regex:
            other_filter = {k: v for k, v in target_filter.items()
                            if k not in ("command_regex", "benefited")}
            if row_matches_filter(row, other_filter):
                try:
                    matched_regex = bool(re.search(str(regex), str(row.get("command") or "")))
                except re.error:
                    matched_regex = False
                if not matched_regex:
                    reason = "near_command_filter_boundary"
        if reason is None:
            other_filter = {k: v for k, v in target_filter.items()
                            if k not in ("benefited", "command_regex", "min_duration_seconds",
                                         "max_duration_seconds")}
            if target_filter and other_filter and row_matches_filter(row, other_filter):
                # Benefited row sharing the target feature surface is a boundary
                # risk even when it currently sits outside the numeric/regex cut.
                if any(k in target_filter for k in ("min_duration_seconds", "command_regex")):
                    reason = "near_filter_boundary"
        if reason:
            sample = dict(row)
            sample["boundary_reason"] = reason
            boundary.append(sample)
            seen.add(key)
    return dict(
        fact_version=FACT_TABLE_VERSION,
        claim=claim,
        contradicting_samples=contradicting,
        boundary_risk_samples=boundary,
        counts=dict(contradicting=len(contradicting), boundary_risk=len(boundary)),
    )


# ---------------------------------------------------------------------------
# Bidirectional deviation and coincidence checks
# ---------------------------------------------------------------------------

def compute_bidirectional_deviation(plan, deviation, round_fact_rows, history_fact_rows,
                                    analysis_cfg=None):
    """Classify under/over-performance and run deterministic coincidence checks."""
    plan = plan if isinstance(plan, dict) else {}
    deviation = deviation if isinstance(deviation, dict) else {}
    comparison = deviation.get("comparison") or {}
    expected = comparison.get("expected")
    actual = comparison.get("actual")
    direction = comparison.get("direction")
    if expected is None:
        classification = "on_target"
    elif actual is None:
        classification = "underperformed"
    elif _num(actual) == _num(expected):
        classification = "on_target"
    elif direction == "lower_is_better":
        classification = "overperformed" if actual < expected else "underperformed"
    else:
        classification = "overperformed" if actual > expected else "underperformed"

    claim = plan.get("claim") if isinstance(plan.get("claim"), dict) else None
    has_claim = isinstance(claim, dict)
    target_filter = (claim or {}).get("target_filter") if claim else {}
    target_filter = target_filter if isinstance(target_filter, dict) else {}
    surface_keys = {
        "action_kind", "action_type", "tool_name", "tool_name_regex",
        "command_regex", "command_contains", "min_duration_seconds",
        "max_duration_seconds", "read_only",
    }
    surface_filter = {k: v for k, v in target_filter.items() if k in surface_keys}

    def is_target(row):
        if not has_claim:
            return False
        if not surface_filter:
            return True
        return row_matches_filter(row, surface_filter)

    target_rows = [r for r in round_fact_rows if is_target(r)]
    unrelated_rows = [r for r in round_fact_rows if not is_target(r)]
    saved_target = sum(_num(r.get("saved_seconds")) for r in target_rows)
    saved_unrelated = sum(_num(r.get("saved_seconds")) for r in unrelated_rows)
    total_saved = saved_target + saved_unrelated
    attribution = dict(
        total_saved_seconds=_round(total_saved),
        target_saved_seconds=_round(saved_target),
        unrelated_saved_seconds=_round(saved_unrelated),
        target_saved_share=(_round(saved_target / total_saved) if total_saved > 0 else None),
        unrelated_saved_share=(_round(saved_unrelated / total_saved) if total_saved > 0 else None),
        target_row_count=len(target_rows),
        unrelated_row_count=len(unrelated_rows),
        target_benefited_row_count=sum(1 for r in target_rows if r.get("benefited")),
        unrelated_benefited_row_count=sum(1 for r in unrelated_rows if r.get("benefited")),
    )

    def duration_share(rows):
        total = sum(_num(r.get("duration_seconds")) for r in rows)
        if total <= 0:
            return None
        if not has_claim:
            return 0.0
        target = sum(_num(r.get("duration_seconds")) for r in rows if is_target(r))
        return target / total

    current_share = duration_share(round_fact_rows)
    history_share = duration_share(history_fact_rows)
    threshold = _num((analysis_cfg or {}).get("distribution_shift_threshold"), 0.15)
    delta = (current_share - history_share
             if current_share is not None and history_share is not None else None)
    significant = delta is not None and abs(delta) >= threshold
    distribution = dict(
        current_target_duration_share=(_round(current_share) if current_share is not None else None),
        history_target_duration_share=(_round(history_share) if history_share is not None else None),
        delta=(_round(delta) if delta is not None else None),
        threshold=threshold,
        significant_shift=bool(significant),
    )

    by_instance = defaultdict(lambda: dict(total=0, benefited=0))
    for row in round_fact_rows:
        instance = row.get("instance") or "unknown"
        by_instance[instance]["total"] += 1
        target = is_target(row) if has_claim else True
        if target and row.get("benefited"):
            by_instance[instance]["benefited"] += 1
    benefited_instances = sorted(inst for inst, data in by_instance.items() if data["benefited"] > 0)
    replication = dict(
        tasks_total=len(by_instance),
        tasks_with_target_benefit=len(benefited_instances),
        instances=benefited_instances,
        replicated=len(benefited_instances) >= 2,
    )

    tool_rows = [r for r in round_fact_rows if r.get("action_kind") == "tool_execution"]
    saved_tool = sum(_num(r.get("saved_seconds")) for r in tool_rows)
    overlap_total = sum(_row_overlap_window(r) for r in tool_rows)
    tool_overlap_verified = bool(saved_tool > 0 and overlap_total + 1e-9 >= saved_tool)

    versions = {r.get("fact_version") for r in list(round_fact_rows) + list(history_fact_rows)
                if r.get("fact_version") is not None}
    fact_version_mismatch = bool(versions and (versions - {FACT_TABLE_VERSION}))
    if any(r.get("fact_version") is None for r in list(round_fact_rows) + list(history_fact_rows)):
        fact_version_mismatch = True

    flags = []
    if total_saved > 0 and (not has_claim or saved_unrelated > saved_target):
        flags.append("unrelated_step_gain")
    if significant and (classification == "overperformed" or (delta is not None and delta > 0)):
        flags.append("distribution_shift_tailwind")
    if total_saved > 0 and len(benefited_instances) == 1:
        flags.append("single_task_only")
    if tool_overlap_verified:
        flags.append("tool_overlap_verified")
    if fact_version_mismatch:
        flags.append("fact_version_mismatch")

    return dict(
        classification=classification,
        bidirectional_deviation=dict(
            fact_version=FACT_TABLE_VERSION,
            classification=classification,
            attribution_consistency=attribution,
            distribution_shift=distribution,
            cross_task_replication=replication,
            coincidence_flags=flags,
        ),
        attribution_consistency=attribution,
        distribution_shift=distribution,
        cross_task_replication=replication,
        coincidence_flags=flags,
    )
