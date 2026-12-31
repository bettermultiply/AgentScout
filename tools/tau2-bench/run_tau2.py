#!/usr/bin/env python3
"""τ²-Bench (Airline & Retail) task harness, runtime.toml generator, and scorer.

Integrates τ²-Bench tasks with AScout's real EEC StdioAdapter (`tau2_eec_adapter.py`)
and local stateful tool bridge (`tau2_server.py`). Supports both official
`sierra-research/tau2-bench` checkouts (pinned commit a2c024725189473d2d7cea3a5cfdbcc67478e41f)
and zero-network built-in fixtures.
"""
from __future__ import annotations

import argparse
import json
import os
from pathlib import Path
import random
import subprocess
import sys
from typing import Any

_THIS_DIR = Path(__file__).resolve().parent
if str(_THIS_DIR) not in sys.path:
    sys.path.insert(0, str(_THIS_DIR))

from tau2_domain import (  # noqa: E402
    DOMAINS,
    Tau2DomainEngine,
    apply_initialization_actions,
    extract_initialization_actions,
    is_mutating_tool,
    load_domain_db,
    load_domain_splits,
    load_domain_tasks,
    load_task_initialization_actions,
)
from tau2_server import Tau2HttpClient, Tau2HttpServer, Tau2ToolState  # noqa: E402


def _canonical_value(value: Any) -> Any:
    if isinstance(value, bool):
        return value
    if isinstance(value, (int, float)):
        return float(value)
    if isinstance(value, list):
        return [_canonical_value(v) for v in value]
    if isinstance(value, dict):
        return {str(k): _canonical_value(v) for k, v in sorted(value.items())}
    return value


def actions_match(expected: dict[str, Any], actual: dict[str, Any]) -> bool:
    """Compare a golden action against a recorded tool call (numeric-type tolerant)."""
    expected_name = expected.get("name") or expected.get("tool")
    actual_name = actual.get("name") or actual.get("tool")
    if expected_name != actual_name:
        return False
    expected_args = expected.get("arguments") or {}
    actual_args = actual.get("arguments") or {}
    compare_keys = expected.get("compare_args")
    if compare_keys is not None:
        expected_args = {k: expected_args.get(k) for k in compare_keys}
        actual_args = {k: actual_args.get(k) for k in compare_keys}
    return _canonical_value(expected_args) == _canonical_value(actual_args)


def task_has_mutating_action(domain: str, task: dict[str, Any]) -> bool:
    actions = (task.get("evaluation_criteria") or {}).get("actions") or []
    return any(is_mutating_tool(domain, str(a.get("name", ""))) for a in actions)


def select_external_bound_tasks(
    domain: str,
    tasks: list[dict[str, Any]],
    splits: dict[str, list[str]],
    *,
    split: str = "test",
    num_tasks: int = 10,
    seed: int = 42,
    mutating_only: bool = True,
) -> list[dict[str, Any]]:
    """Deterministically select a fixed-seed subset of τ²-Bench tasks."""
    allowed_ids = set(splits.get(split, [])) if split in splits else None
    candidates = [
        t
        for t in tasks
        if (allowed_ids is None or str(t["id"]) in allowed_ids)
        and (not mutating_only or task_has_mutating_action(domain, t))
    ]
    candidates.sort(key=lambda t: str(t["id"]))
    if num_tasks <= 0 or num_tasks >= len(candidates):
        return candidates
    rng = random.Random(seed)
    chosen = rng.sample(candidates, num_tasks)
    chosen.sort(key=lambda t: str(t["id"]))
    return chosen


def evaluate_task(
    domain: str,
    base_db: dict[str, Any],
    task: dict[str, Any],
    *,
    executed_actions: list[dict[str, Any]],
    assistant_messages: list[str] | None = None,
    final_db_hash: str | None = None,
) -> dict[str, Any]:
    """Score a task using τ²-Bench's DB-state hash, action checks, and communicate checks."""
    criteria = task.get("evaluation_criteria") or {}
    golden_actions = criteria.get("actions") or []
    communicate_info = criteria.get("communicate_info") or []
    reward_basis = list(criteria.get("reward_basis") or ["DB"])

    init_actions = extract_initialization_actions(task)

    gold_engine = Tau2DomainEngine(domain, base_db)
    apply_initialization_actions(gold_engine, init_actions)
    gold_errors: list[str] = []
    for action in golden_actions:
        try:
            gold_engine.execute(action["name"], action.get("arguments") or {})
        except Exception as exc:  # noqa: BLE001
            gold_errors.append(f"{action.get('name')}: {exc}")
    expected_db_hash = gold_engine.hash()

    replay_errors: list[str] = []
    if final_db_hash is None:
        pred_engine = Tau2DomainEngine(domain, base_db)
        apply_initialization_actions(pred_engine, init_actions)
        for action in executed_actions:
            name = action.get("name") or action.get("tool")
            if not name:
                continue
            try:
                pred_engine.execute(name, action.get("arguments") or {})
            except Exception as exc:  # noqa: BLE001
                replay_errors.append(f"{name}: {exc}")
        actual_db_hash = pred_engine.hash()
    else:
        actual_db_hash = final_db_hash

    db_match = actual_db_hash == expected_db_hash
    db_reward = 1.0 if db_match else 0.0

    action_checks = []
    for gold in golden_actions:
        matched = any(actions_match(gold, pred) for pred in executed_actions)
        action_checks.append(
            {
                "action_id": gold.get("action_id"),
                "name": gold.get("name"),
                "matched": matched,
                "reward": 1.0 if matched else 0.0,
            }
        )
    action_reward = 1.0 if all(c["matched"] for c in action_checks) else 0.0

    messages = [m for m in (assistant_messages or []) if isinstance(m, str)]
    communicate_checks = []
    for info in communicate_info:
        needle = str(info).lower()
        met = any(needle in msg.lower().replace(",", "") for msg in messages)
        communicate_checks.append({"info": info, "met": met, "reward": 1.0 if met else 0.0})
    communicate_reward = 1.0 if all(c["met"] for c in communicate_checks) else 0.0

    reward_breakdown: dict[str, float] = {}
    reward = 1.0
    if "DB" in reward_basis:
        reward_breakdown["DB"] = db_reward
        reward *= db_reward
    if "ACTION" in reward_basis:
        reward_breakdown["ACTION"] = action_reward
        reward *= action_reward
    if "COMMUNICATE" in reward_basis:
        reward_breakdown["COMMUNICATE"] = communicate_reward
        reward *= communicate_reward

    return {
        "task_id": str(task["id"]),
        "domain": domain,
        "reward": reward,
        "passed": reward == 1.0,
        "reward_basis": reward_basis,
        "reward_breakdown": reward_breakdown,
        "db_check": {
            "db_match": db_match,
            "db_reward": db_reward,
            "expected_db_hash": expected_db_hash,
            "actual_db_hash": actual_db_hash,
        },
        "action_checks": action_checks,
        "communicate_checks": communicate_checks,
        "gold_errors": gold_errors,
        "replay_errors": replay_errors,
    }


def _toml_quote(value: str) -> str:
    escaped = value.replace("\\", "\\\\").replace('"', '\\"')
    return f'"{escaped}"'


def render_runtime_toml(
    domain: str,
    *,
    adapter_script: Path | None = None,
    python_bin: str = "/usr/bin/python3",
    db_path: str | Path | None = None,
    tau2_root: str | Path | None = None,
    task_id: str | None = None,
    init_actions_json: str | None = None,
    api_latency_ms: int = 0,
    timeout_ms: int = 5000,
    state_dir: str | Path | None = None,
    http_host: str | None = None,
    authority_state_file: str | Path | None = None,
    enable_eec: bool = True,
) -> str:
    """Render an AScout runtime.toml (with [[service_adapters]] when enable_eec=True)."""
    if domain not in DOMAINS:
        raise ValueError(f"Unsupported domain: {domain}")
    lines = [
        f'adapter_instance = "tau2-{domain}"',
        "",
        "[[backends]]",
        'id = "filesystem"',
        'type = "filesystem"',
    ]
    if state_dir is not None:
        lines.extend(
            [
                "",
                "[backends.config]",
                f"state_directory = {_toml_quote(str(Path(state_dir).resolve()))}",
            ]
        )
    if enable_eec:
        script = (adapter_script or (_THIS_DIR / "tau2_eec_adapter.py")).resolve()
        args = [str(script), "--domain", domain]
        if db_path is not None:
            args.extend(["--db-path", str(Path(db_path).resolve())])
        elif tau2_root is not None:
            args.extend(["--tau2-root", str(Path(tau2_root).resolve())])
        if task_id is not None:
            args.extend(["--task-id", str(task_id)])
        if init_actions_json:
            args.extend(["--init-actions-json", init_actions_json])
        if api_latency_ms > 0:
            args.extend(["--api-latency-ms", str(api_latency_ms)])
        if http_host:
            args.extend(["--http-host", http_host])
        if authority_state_file is not None:
            args.extend(["--authority-state-file", str(Path(authority_state_file).resolve())])

        effective_timeout = max(int(timeout_ms), int(api_latency_ms) + 2000)
        effective_timeout = min(effective_timeout, 30_000)
        formatted_args = ", ".join(_toml_quote(item) for item in args)
        lines.extend(
            [
                "",
                "[[service_adapters]]",
                f'id = "tau2-{domain}"',
                f"command = {_toml_quote(python_bin)}",
                f"args = [{formatted_args}]",
                f"timeout_ms = {effective_timeout}",
            ]
        )
    lines.append("")
    return "\n".join(lines)


def replay_gold_via_eec(
    domain: str,
    task: dict[str, Any],
    *,
    db_path: str | Path | None = None,
    tau2_root: str | Path | None = None,
    api_latency_ms: int = 0,
) -> dict[str, Any]:
    """Replay golden actions through the real tau2_eec_adapter.py JSON-RPC 2.0 + HTTP bridge."""
    base_db = load_domain_db(domain, db_path=db_path, tau2_root=tau2_root)
    init_actions = extract_initialization_actions(task)
    adapter_script = _THIS_DIR / "tau2_eec_adapter.py"
    cmd = [sys.executable, str(adapter_script), "--domain", domain]
    if db_path is not None:
        cmd.extend(["--db-path", str(db_path)])
    elif tau2_root is not None:
        cmd.extend(["--tau2-root", str(tau2_root)])
    if init_actions:
        cmd.extend(["--init-actions-json", json.dumps(init_actions, separators=(",", ":"))])
    if api_latency_ms > 0:
        cmd.extend(["--api-latency-ms", str(api_latency_ms)])

    proc = subprocess.Popen(
        cmd,
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    seq = 0

    def rpc(method: str, params: dict[str, Any]) -> Any:
        nonlocal seq
        seq += 1
        req = {"jsonrpc": "2.0", "id": seq, "method": method, "params": params}
        assert proc.stdin is not None and proc.stdout is not None
        proc.stdin.write(json.dumps(req) + "\n")
        proc.stdin.flush()
        line = proc.stdout.readline()
        if not line:
            stderr = proc.stderr.read() if proc.stderr else ""
            raise RuntimeError(f"EEC adapter closed unexpectedly: {stderr}")
        resp = json.loads(line)
        if "error" in resp:
            raise RuntimeError(f"EEC RPC error on {method}: {resp['error']}")
        return resp["result"]

    actions = (task.get("evaluation_criteria") or {}).get("actions") or []
    executed_on_bridge: list[dict[str, Any]] = []
    commit_ops: list[str] = []
    simulated_errors: list[dict[str, Any]] = []
    bridge_errors: list[dict[str, Any]] = []
    try:
        desc = rpc("describe", {})
        rpc("fork", {"parent_state": None, "child_state": "state-1"})
        op_map: dict[str, dict[str, Any]] = {}
        for idx, action in enumerate(actions, start=1):
            op_id = f"op-{idx}"
            op_map[op_id] = action
            sim = rpc(
                "simulate",
                {
                    "state": "state-1",
                    "op_id": op_id,
                    "invocation": {
                        "kind": "tool",
                        "action_id": f"act-{idx}",
                        "tool": action["name"],
                        "arguments": action.get("arguments") or {},
                    },
                },
            )
            if sim.get("isError"):
                simulated_errors.append(
                    {
                        "op_id": op_id,
                        "name": action["name"],
                        "error": (sim.get("details") or {}).get("error")
                        or (sim.get("content") or [{}])[0].get("text"),
                    }
                )
        commit_res = rpc("commit", {"state": "state-1"})
        commit_ops = list(commit_res["commit_ops"])
    finally:
        for pipe in (proc.stdin, proc.stdout, proc.stderr):
            if pipe is not None:
                pipe.close()
        proc.wait(timeout=5)

    # Replay actions against the authoritative HTTP tool bridge (matching official
    # tau2 EnvironmentEvaluator, which logs and continues past expected lookup/guard errors).
    state = Tau2ToolState(
        domain,
        base_db,
        api_latency_ms=api_latency_ms,
        initialization_actions=init_actions,
    )
    with Tau2HttpServer(state, host="127.0.0.1", port=0) as server:
        client = Tau2HttpClient(server.base_url)
        for action in actions:
            res = client.call_tool(action["name"], action.get("arguments") or {})
            if not res.get("ok"):
                bridge_errors.append({"name": action["name"], "error": res.get("error")})
            executed_on_bridge.append(
                {"name": action["name"], "arguments": action.get("arguments") or {}}
            )
        final_hash = client.state()["db_hash"]

    communicate_info = (task.get("evaluation_criteria") or {}).get("communicate_info") or []
    synthetic_reply = " ".join(str(x) for x in communicate_info)
    report = evaluate_task(
        domain,
        base_db,
        task,
        executed_actions=executed_on_bridge,
        assistant_messages=[synthetic_reply] if synthetic_reply else [],
        final_db_hash=final_hash,
    )
    report["eec"] = {
        "described_tool_count": len(desc["tools"]),
        "committed_mutating_ops": commit_ops,
        "simulated_errors": simulated_errors,
        "bridge_errors": bridge_errors,
    }
    return report


def _resolve_tau2_root(cli_root: str | None) -> str | None:
    if cli_root:
        return cli_root
    return os.environ.get("TAU2_BENCH_ROOT") or os.environ.get("TAU2_DATA_DIR")


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="command", required=True)

    p_list = sub.add_parser("list-tasks", help="List or select fixed-seed External-API-Bound tasks")
    p_list.add_argument("--domain", required=True, choices=DOMAINS)
    p_list.add_argument("--tau2-root", default=None)
    p_list.add_argument("--split", default="test", choices=("test", "train", "base"))
    p_list.add_argument("--num-tasks", type=int, default=10)
    p_list.add_argument("--seed", type=int, default=42)
    p_list.add_argument("--include-readonly", action="store_true")

    p_cfg = sub.add_parser("emit-runtime-config", help="Generate AScout runtime.toml with EEC StdioAdapter")
    p_cfg.add_argument("--domain", required=True, choices=DOMAINS)
    p_cfg.add_argument("--output", required=True)
    p_cfg.add_argument("--tau2-root", default=None)
    p_cfg.add_argument("--db-path", default=None)
    p_cfg.add_argument("--task-id", default=None)
    p_cfg.add_argument("--init-actions-json", default=None)
    p_cfg.add_argument("--python-bin", default="/usr/bin/python3")
    p_cfg.add_argument("--api-latency-ms", type=int, default=0)
    p_cfg.add_argument("--timeout-ms", type=int, default=5000)
    p_cfg.add_argument("--state-dir", default=None)
    p_cfg.add_argument("--http-host", default=None)
    p_cfg.add_argument("--no-eec", action="store_true", help="Omit [[service_adapters]] for non-EEC baseline runs")

    p_serve = sub.add_parser("serve", help="Run the local stateful τ²-Bench HTTP tool bridge")
    p_serve.add_argument("--domain", required=True, choices=DOMAINS)
    p_serve.add_argument("--host", default="127.0.0.1")
    p_serve.add_argument("--port", type=int, default=8765)
    p_serve.add_argument("--tau2-root", default=None)
    p_serve.add_argument("--db-path", default=None)
    p_serve.add_argument("--task-id", default=None)
    p_serve.add_argument("--init-actions-json", default=None)
    p_serve.add_argument("--api-latency-ms", type=int, default=0)

    p_score = sub.add_parser("score", help="Score a recorded trajectory JSON against a τ²-Bench task")
    p_score.add_argument("--domain", required=True, choices=DOMAINS)
    p_score.add_argument("--task-id", required=True)
    p_score.add_argument("--trajectory", required=True, help="JSON file with executed_actions, assistant_messages, optional final_db_hash")
    p_score.add_argument("--tau2-root", default=None)
    p_score.add_argument("--db-path", default=None)

    p_replay = sub.add_parser("replay-gold", help="Offline E2E check: replay a task's golden actions through EEC + bridge")
    p_replay.add_argument("--domain", required=True, choices=DOMAINS)
    p_replay.add_argument("--task-id", default=None)
    p_replay.add_argument("--tau2-root", default=None)
    p_replay.add_argument("--db-path", default=None)
    p_replay.add_argument("--api-latency-ms", type=int, default=0)

    return parser


def main(argv: list[str] | None = None) -> int:
    args = build_parser().parse_args(argv)
    tau2_root = _resolve_tau2_root(getattr(args, "tau2_root", None))

    if args.command == "list-tasks":
        tasks = load_domain_tasks(args.domain, tau2_root=tau2_root)
        splits = load_domain_splits(args.domain, tau2_root=tau2_root)
        selected = select_external_bound_tasks(
            args.domain,
            tasks,
            splits,
            split=args.split,
            num_tasks=args.num_tasks,
            seed=args.seed,
            mutating_only=not args.include_readonly,
        )
        summary = [
            {
                "id": str(t["id"]),
                "actions": [a["name"] for a in ((t.get("evaluation_criteria") or {}).get("actions") or [])],
                "mutating_actions": [
                    a["name"]
                    for a in ((t.get("evaluation_criteria") or {}).get("actions") or [])
                    if is_mutating_tool(args.domain, a["name"])
                ],
                "reward_basis": (t.get("evaluation_criteria") or {}).get("reward_basis") or ["DB"],
            }
            for t in selected
        ]
        print(json.dumps({"domain": args.domain, "split": args.split, "seed": args.seed, "tasks": summary}, indent=2))
        return 0

    if args.command == "emit-runtime-config":
        content = render_runtime_toml(
            args.domain,
            python_bin=args.python_bin,
            db_path=args.db_path,
            tau2_root=tau2_root,
            task_id=args.task_id,
            init_actions_json=args.init_actions_json,
            api_latency_ms=args.api_latency_ms,
            timeout_ms=args.timeout_ms,
            state_dir=args.state_dir,
            http_host=args.http_host,
            enable_eec=not args.no_eec,
        )
        out = Path(args.output)
        out.parent.mkdir(parents=True, exist_ok=True)
        out.write_text(content, encoding="utf-8")
        print(f"Wrote AScout runtime config to {out}")
        return 0

    if args.command == "serve":
        db = load_domain_db(args.domain, db_path=args.db_path, tau2_root=tau2_root)
        init_actions = load_task_initialization_actions(
            args.domain,
            args.task_id,
            tau2_root=tau2_root,
            init_actions_json=args.init_actions_json,
        )
        state = Tau2ToolState(
            args.domain,
            db,
            api_latency_ms=args.api_latency_ms,
            initialization_actions=init_actions,
        )
        server = Tau2HttpServer(state, host=args.host, port=args.port)
        print(f"TAU2_SERVER_LISTENING {server.base_url} domain={args.domain}", flush=True)
        try:
            server.serve_forever()
        except KeyboardInterrupt:
            pass
        finally:
            server.close()
        return 0

    if args.command == "score":
        tasks = load_domain_tasks(args.domain, tau2_root=tau2_root)
        task = next((t for t in tasks if str(t["id"]) == str(args.task_id)), None)
        if task is None:
            raise SystemExit(f"Task {args.task_id!r} not found in {args.domain}")
        traj = json.loads(Path(args.trajectory).read_text(encoding="utf-8"))
        base_db = load_domain_db(args.domain, db_path=args.db_path, tau2_root=tau2_root)
        result = evaluate_task(
            args.domain,
            base_db,
            task,
            executed_actions=traj.get("executed_actions") or [],
            assistant_messages=traj.get("assistant_messages") or [],
            final_db_hash=traj.get("final_db_hash"),
        )
        print(json.dumps(result, indent=2))
        return 0 if result["passed"] else 1

    if args.command == "replay-gold":
        tasks = load_domain_tasks(args.domain, tau2_root=tau2_root)
        if args.task_id is None:
            task = tasks[0]
        else:
            task = next((t for t in tasks if str(t["id"]) == str(args.task_id)), None)
            if task is None:
                raise SystemExit(f"Task {args.task_id!r} not found in {args.domain}")
        result = replay_gold_via_eec(
            args.domain,
            task,
            db_path=args.db_path,
            tau2_root=tau2_root,
            api_latency_ms=args.api_latency_ms,
        )
        print(json.dumps(result, indent=2))
        return 0 if result["passed"] else 1

    return 2


if __name__ == "__main__":
    raise SystemExit(main())
