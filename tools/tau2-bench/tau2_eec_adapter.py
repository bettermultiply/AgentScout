#!/usr/bin/env python3
"""Real AScout EEC StdioAdapter for τ²-Bench (Airline & Retail).

Implements AScout's exact line-delimited JSON-RPC 2.0 protocol over stdin/stdout
(`src/runtime/eec/stdio.rs`):
  - describe() -> {"tools": [...], "network": [...]}
  - fork(parent_state, child_state) -> null
  - simulate(state, op_id, invocation) -> ToolResult | HttpResponse
  - commit(state) -> {"commit_ops": [...]}
  - discard(state) -> null

Runs purely in-memory using non-socket stdlib modules so it passes AScout's
`disable_sockets` seccomp sandbox and cleared environment without modification.
"""
from __future__ import annotations

import argparse
from dataclasses import dataclass, field
import json
from pathlib import Path
import sys
import time
from typing import Any

# Ensure sibling module import works even under StdioAdapter's env_clear().
_THIS_DIR = str(Path(__file__).resolve().parent)
if _THIS_DIR not in sys.path:
    sys.path.insert(0, _THIS_DIR)

from tau2_domain import (  # noqa: E402
    DOMAINS,
    Tau2DomainEngine,
    apply_initialization_actions,
    is_mutating_tool,
    load_domain_db,
    load_task_initialization_actions,
)


class RpcError(Exception):
    """Structured JSON-RPC 2.0 error returned for protocol or commit-conflict failures."""

    def __init__(self, code: int, message: str) -> None:
        super().__init__(message)
        self.code = code
        self.message = message


@dataclass
class BranchState:
    engine: Tau2DomainEngine
    base_version: int
    mutating_ops: list[str] = field(default_factory=list)
    seen_ops: set[str] = field(default_factory=set)
    committed: bool = False
    committed_version: int | None = None


class Tau2EecAdapter:
    """In-memory COW branch manager and JSON-RPC 2.0 dispatcher for τ²-Bench EEC."""

    def __init__(
        self,
        domain: str,
        initial_db: dict[str, Any],
        *,
        api_latency_ms: int = 0,
        http_host: str | None = None,
        initialization_actions: list[dict[str, Any]] | None = None,
        authority_state_file: str | Path | None = None,
    ) -> None:
        if domain not in DOMAINS:
            raise ValueError(f"Unsupported domain: {domain}")
        if api_latency_ms < 0:
            raise ValueError("api_latency_ms must be >= 0")
        self.domain = domain
        self.authority = Tau2DomainEngine(domain, initial_db)
        apply_initialization_actions(self.authority, initialization_actions)
        self.authority_version = 0
        self.api_latency_ms = api_latency_ms
        self.http_host = http_host
        self.authority_state_file = (
            Path(authority_state_file) if authority_state_file is not None else None
        )
        self._last_synced_file_version = -1
        self.branches: dict[str, BranchState] = {}

    def _sync_from_authority_file(self) -> None:
        """Refresh committed authority DB if tau2_server mutated outside EEC (e.g. post-Discard)."""
        if self.authority_state_file is None or not self.authority_state_file.is_file():
            return
        try:
            payload = json.loads(self.authority_state_file.read_text(encoding="utf-8"))
        except (OSError, ValueError):
            return
        if not isinstance(payload, dict) or not isinstance(payload.get("db"), dict):
            return
        file_version = int(payload.get("version", 0))
        if file_version <= self._last_synced_file_version:
            return
        self._last_synced_file_version = file_version
        candidate = Tau2DomainEngine(self.domain, payload["db"])
        if candidate.hash() != self.authority.hash():
            self.authority = candidate
            self.authority_version += 1

    def describe(self) -> dict[str, Any]:
        tools = list(self.authority.list_tools())
        network: list[dict[str, Any]] = []
        if self.http_host:
            for tool in tools:
                network.append(
                    {
                        "domain": self.http_host,
                        "method": "POST",
                        "path": f"/tools/{tool}",
                        "read_only": not is_mutating_tool(self.domain, tool),
                    }
                )
        return {"tools": tools, "network": network}

    def fork(self, parent_state: str | None, child_state: str) -> None:
        if not isinstance(child_state, str) or not child_state:
            raise RpcError(-32602, "child_state must be a non-empty string")
        if child_state in self.branches:
            raise RpcError(-32002, f"branch state already exists: {child_state}")
        if parent_state is None:
            self._sync_from_authority_file()
            self.branches[child_state] = BranchState(
                engine=self.authority.clone(),
                base_version=self.authority_version,
            )
            return
        parent = self.branches.get(parent_state)
        if parent is None:
            raise RpcError(-32002, f"unknown parent_state: {parent_state}")
        if parent.committed or not parent.mutating_ops:
            # Post-commit or clean-authority fork: stay synchronized with latest
            # authoritative DB (including any direct authority writes after Discard).
            self._sync_from_authority_file()
            self.branches[child_state] = BranchState(
                engine=self.authority.clone(),
                base_version=self.authority_version,
            )
        else:
            self.branches[child_state] = BranchState(
                engine=parent.engine.clone(),
                base_version=parent.base_version,
                mutating_ops=list(parent.mutating_ops),
                seen_ops=set(parent.seen_ops),
            )

    def _run_tool(
        self, branch: BranchState, state: str, op_id: str, tool: str, arguments: dict[str, Any]
    ) -> tuple[bool, Any]:
        if self.api_latency_ms > 0:
            time.sleep(self.api_latency_ms / 1000.0)
        try:
            value = branch.engine.execute(tool, arguments)
        except Exception as exc:  # noqa: BLE001
            return False, str(exc)
        if is_mutating_tool(self.domain, tool):
            branch.mutating_ops.append(op_id)
        return True, value

    def simulate(self, state: str, op_id: str, invocation: dict[str, Any]) -> dict[str, Any]:
        branch = self.branches.get(state)
        if branch is None:
            raise RpcError(-32002, f"unknown state: {state}")
        if branch.committed:
            raise RpcError(-32003, f"cannot simulate on committed state: {state}")
        if not isinstance(op_id, str) or not op_id:
            raise RpcError(-32602, "op_id must be a non-empty string")
        if op_id in branch.seen_ops:
            raise RpcError(-32002, f"duplicate op_id on state {state}: {op_id}")
        if not isinstance(invocation, dict):
            raise RpcError(-32602, "invocation must be an object")

        kind = invocation.get("kind")
        branch.seen_ops.add(op_id)
        if kind == "tool":
            tool = invocation.get("tool")
            arguments = invocation.get("arguments") or {}
            if not isinstance(tool, str) or not isinstance(arguments, dict):
                raise RpcError(-32602, "tool invocation requires string tool and object arguments")
            ok, value = self._run_tool(branch, state, op_id, tool, arguments)
            if ok:
                text = value if isinstance(value, str) else json.dumps(value, sort_keys=True)
                return {
                    "content": [{"type": "text", "text": text}],
                    "isError": False,
                    "details": {
                        "domain": self.domain,
                        "tool": tool,
                        "mutating": is_mutating_tool(self.domain, tool),
                        "simulated": True,
                        "state": state,
                        "base_version": branch.base_version,
                        "mutating_ops_count": len(branch.mutating_ops),
                        "value": value,
                    },
                }
            # Domain/tool errors must return a structured tool result (isError=true),
            # not a JSON-RPC protocol error, so StdioAdapter keeps the session alive.
            return {
                "content": [{"type": "text", "text": f"Error: {value}"}],
                "isError": True,
                "details": {
                    "domain": self.domain,
                    "tool": tool,
                    "mutating": is_mutating_tool(self.domain, tool),
                    "simulated": True,
                    "state": state,
                    "error": value,
                },
            }

        if kind == "http":
            path = str(invocation.get("path", "")).split("?", 1)[0]
            if not path.startswith("/tools/"):
                raise RpcError(-32602, f"unsupported HTTP simulation path: {path}")
            tool = path[len("/tools/"):]
            raw_body = invocation.get("body") or []
            try:
                body_bytes = bytes(raw_body)
                arguments = json.loads(body_bytes.decode("utf-8")) if body_bytes else {}
            except (TypeError, ValueError) as exc:
                raise RpcError(-32602, f"invalid HTTP JSON body: {exc}") from exc
            if not isinstance(arguments, dict):
                raise RpcError(-32602, "HTTP tool body must be a JSON object")
            ok, value = self._run_tool(branch, state, op_id, tool, arguments)
            payload = (
                {
                    "ok": True,
                    "tool": tool,
                    "result": value,
                    "mutating_ops_count": len(branch.mutating_ops),
                }
                if ok
                else {"ok": False, "tool": tool, "error": value}
            )
            encoded = json.dumps(payload, sort_keys=True).encode("utf-8")
            return {
                "status": 200 if ok else 400,
                "headers": [["content-type", "application/json"]],
                "body": list(encoded),
            }

        raise RpcError(-32602, f"unsupported invocation kind: {kind!r}")

    def commit(self, state: str) -> dict[str, Any]:
        self._sync_from_authority_file()
        branch = self.branches.get(state)
        if branch is None:
            raise RpcError(-32002, f"unknown state: {state}")
        if branch.committed:
            return {"commit_ops": []}
        if branch.base_version != self.authority_version:
            raise RpcError(
                -32001,
                f"conflict: stale state {state} (base_version={branch.base_version}, "
                f"authority_version={self.authority_version})",
            )
        ops = list(branch.mutating_ops)
        if ops:
            self.authority = branch.engine.clone()
            self.authority_version += 1
        branch.committed = True
        branch.committed_version = self.authority_version
        return {"commit_ops": ops}

    def discard(self, state: str) -> None:
        self.branches.pop(state, None)

    def handle_request(self, request: dict[str, Any]) -> dict[str, Any]:
        req_id = request.get("id")
        if request.get("jsonrpc") != "2.0" or "method" not in request:
            return {
                "jsonrpc": "2.0",
                "id": req_id,
                "error": {"code": -32600, "message": "invalid JSON-RPC 2.0 request"},
            }
        method = request["method"]
        params = request.get("params") or {}
        if not isinstance(params, dict):
            return {
                "jsonrpc": "2.0",
                "id": req_id,
                "error": {"code": -32602, "message": "params must be an object"},
            }
        try:
            if method == "describe":
                result: Any = self.describe()
            elif method == "fork":
                self.fork(params.get("parent_state"), params.get("child_state"))
                result = None
            elif method == "simulate":
                result = self.simulate(
                    params.get("state"), params.get("op_id"), params.get("invocation")
                )
            elif method == "commit":
                result = self.commit(params.get("state"))
            elif method == "discard":
                self.discard(params.get("state"))
                result = None
            else:
                raise RpcError(-32601, f"method not found: {method}")
            return {"jsonrpc": "2.0", "id": req_id, "result": result}
        except RpcError as err:
            return {
                "jsonrpc": "2.0",
                "id": req_id,
                "error": {"code": err.code, "message": err.message},
            }
        except Exception as exc:  # noqa: BLE001
            return {
                "jsonrpc": "2.0",
                "id": req_id,
                "error": {"code": -32603, "message": str(exc)},
            }

    def serve_stdio(self, stdin: Any = None, stdout: Any = None) -> None:
        reader = stdin if stdin is not None else sys.stdin
        writer = stdout if stdout is not None else sys.stdout
        for raw_line in reader:
            line = raw_line.strip()
            if not line:
                continue
            try:
                request = json.loads(line)
            except json.JSONDecodeError as exc:
                response = {
                    "jsonrpc": "2.0",
                    "id": None,
                    "error": {"code": -32700, "message": f"parse error: {exc}"},
                }
            else:
                if not isinstance(request, dict):
                    response = {
                        "jsonrpc": "2.0",
                        "id": None,
                        "error": {"code": -32600, "message": "request must be an object"},
                    }
                else:
                    response = self.handle_request(request)
            writer.write(json.dumps(response, separators=(",", ":")) + "\n")
            writer.flush()


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--domain", required=True, choices=DOMAINS)
    parser.add_argument("--db-path", default=None, help="Explicit path to tau2 db.json")
    parser.add_argument("--tau2-root", default=None, help="Path to sierra-research/tau2-bench checkout")
    parser.add_argument("--task-id", default=None, help="Task ID whose initial_state.initialization_actions should be applied")
    parser.add_argument("--init-actions-json", default=None, help="Optional JSON array of initialization actions to apply")
    parser.add_argument(
        "--api-latency-ms",
        type=int,
        default=0,
        help="Optional simulated external API latency in milliseconds per simulate call",
    )
    parser.add_argument(
        "--http-host",
        default=None,
        help="Optional HTTP host to also advertise POST /tools/<name> network rules for",
    )
    parser.add_argument(
        "--authority-state-file",
        default=None,
        help="Optional local JSON snapshot written by tau2_server.py to keep EEC in sync after direct authority writes",
    )
    return parser


def main(argv: list[str] | None = None) -> int:
    args = build_parser().parse_args(argv)
    db = load_domain_db(args.domain, db_path=args.db_path, tau2_root=args.tau2_root)
    init_actions = load_task_initialization_actions(
        args.domain,
        args.task_id,
        tau2_root=args.tau2_root,
        init_actions_json=args.init_actions_json,
    )
    adapter = Tau2EecAdapter(
        args.domain,
        db,
        api_latency_ms=args.api_latency_ms,
        http_host=args.http_host,
        initialization_actions=init_actions,
        authority_state_file=args.authority_state_file,
    )
    adapter.serve_stdio()
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
