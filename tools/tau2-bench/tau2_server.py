#!/usr/bin/env python3
"""Local stateful HTTP/JSON tool bridge for τ²-Bench Airline & Retail.

Exposes the authoritative τ²-Bench domain database over a clean localhost REST
API so Pi / AScout agents (and AScout's host replay_effect on EEC commit) can
invoke domain tools and inspect authoritative DB hashes.
"""
from __future__ import annotations

import argparse
from http import HTTPStatus
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import sys
import threading
import time
from typing import Any
from urllib.parse import urlparse
import urllib.error
import urllib.request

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
    tool_definitions,
)


class Tau2ToolState:
    """Thread-safe authoritative DB holder and call ledger for the HTTP bridge."""

    def __init__(
        self,
        domain: str,
        initial_db: dict[str, Any],
        *,
        api_latency_ms: int = 0,
        initialization_actions: list[dict[str, Any]] | None = None,
        state_file: str | Path | None = None,
    ) -> None:
        self.domain = domain
        self._initial = Tau2DomainEngine(domain, initial_db)
        apply_initialization_actions(self._initial, initialization_actions)
        self._engine = self._initial.clone()
        self.api_latency_ms = max(0, int(api_latency_ms))
        self._state_file = Path(state_file) if state_file is not None else None
        self._version = 0
        self._lock = threading.Lock()
        self._calls: list[dict[str, Any]] = []
        self._write_state_file()

    def _write_state_file(self) -> None:
        if self._state_file is None:
            return
        self._state_file.parent.mkdir(parents=True, exist_ok=True)
        tmp = self._state_file.with_suffix(self._state_file.suffix + ".tmp")
        payload = {"version": self._version, "db": self._engine.db}
        tmp.write_text(json.dumps(payload, separators=(",", ":")), encoding="utf-8")
        os.replace(tmp, self._state_file)

    def reset(self, initialization_actions: list[dict[str, Any]] | None = None) -> dict[str, Any]:
        with self._lock:
            self._engine = self._initial.clone()
            self._calls.clear()
            apply_initialization_actions(self._engine, initialization_actions)
            self._version += 1
            self._write_state_file()
            return {"domain": self.domain, "db_hash": self._engine.hash(), "calls": 0}

    def invoke(self, tool_name: str, arguments: dict[str, Any]) -> tuple[bool, dict[str, Any]]:
        started = time.monotonic()
        if self.api_latency_ms > 0:
            time.sleep(self.api_latency_ms / 1000.0)
        with self._lock:
            mutating = tool_name in self._engine.list_tools() and is_mutating_tool(
                self.domain, tool_name
            )
            try:
                result = self._engine.execute(tool_name, arguments)
                ok = True
                error = None
            except Exception as exc:  # noqa: BLE001
                result = None
                ok = False
                error = str(exc)
            latency_ms = round((time.monotonic() - started) * 1000.0, 2)
            entry = {
                "index": len(self._calls) + 1,
                "tool": tool_name,
                "arguments": arguments,
                "mutating": mutating,
                "ok": ok,
                "latency_ms": latency_ms,
                "error": error,
            }
            self._calls.append(entry)
            if ok and mutating:
                self._version += 1
                self._write_state_file()
            if ok:
                return True, {
                    "ok": True,
                    "tool": tool_name,
                    "mutating": mutating,
                    "result": result,
                    "latency_ms": latency_ms,
                }
            return False, {
                "ok": False,
                "tool": tool_name,
                "mutating": mutating,
                "error": error,
                "latency_ms": latency_ms,
            }

    def snapshot(self) -> dict[str, Any]:
        with self._lock:
            return {
                "domain": self.domain,
                "db_hash": self._engine.hash(),
                "tool_count": len(self._engine.list_tools()),
                "call_count": len(self._calls),
                "mutating_call_count": sum(1 for c in self._calls if c["mutating"] and c["ok"]),
                "calls": list(self._calls),
            }


def make_handler(state: Tau2ToolState) -> type[BaseHTTPRequestHandler]:
    class Handler(BaseHTTPRequestHandler):
        def log_message(self, format: str, *args: Any) -> None:  # noqa: A002
            return

        def _send_json(self, status: int, payload: dict[str, Any]) -> None:
            encoded = json.dumps(payload, sort_keys=True).encode("utf-8")
            self.send_response(status)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(encoded)))
            self.end_headers()
            self.wfile.write(encoded)

        def _read_json(self) -> dict[str, Any]:
            length = int(self.headers.get("Content-Length") or 0)
            if length == 0:
                return {}
            raw = self.rfile.read(length)
            parsed = json.loads(raw.decode("utf-8"))
            if not isinstance(parsed, dict):
                raise ValueError("JSON body must be an object")
            return parsed

        def do_GET(self) -> None:  # noqa: N802
            path = urlparse(self.path).path
            if path == "/health":
                snap = state.snapshot()
                self._send_json(
                    HTTPStatus.OK,
                    {
                        "status": "ok",
                        "domain": snap["domain"],
                        "db_hash": snap["db_hash"],
                        "tool_count": snap["tool_count"],
                        "call_count": snap["call_count"],
                    },
                )
                return
            if path == "/tools":
                self._send_json(
                    HTTPStatus.OK,
                    {"domain": state.domain, "tools": tool_definitions(state.domain)},
                )
                return
            if path == "/state":
                self._send_json(HTTPStatus.OK, state.snapshot())
                return
            self._send_json(HTTPStatus.NOT_FOUND, {"ok": False, "error": f"unknown path: {path}"})

        def do_POST(self) -> None:  # noqa: N802
            path = urlparse(self.path).path
            try:
                body = self._read_json()
            except (ValueError, json.JSONDecodeError) as exc:
                self._send_json(HTTPStatus.BAD_REQUEST, {"ok": False, "error": str(exc)})
                return
            if path == "/reset":
                actions = body.get("initialization_actions")
                try:
                    info = state.reset(actions)
                except Exception as exc:  # noqa: BLE001
                    self._send_json(HTTPStatus.BAD_REQUEST, {"ok": False, "error": str(exc)})
                    return
                self._send_json(HTTPStatus.OK, {"ok": True, **info})
                return
            if path.startswith("/tools/"):
                tool_name = path[len("/tools/"):]
                ok, payload = state.invoke(tool_name, body)
                self._send_json(HTTPStatus.OK if ok else HTTPStatus.BAD_REQUEST, payload)
                return
            self._send_json(HTTPStatus.NOT_FOUND, {"ok": False, "error": f"unknown path: {path}"})

    return Handler


class Tau2HttpServer:
    """Lifecycle wrapper around ThreadingHTTPServer for τ²-Bench tool execution."""

    def __init__(
        self,
        state: Tau2ToolState,
        *,
        host: str = "127.0.0.1",
        port: int = 0,
    ) -> None:
        self.state = state
        self._server = ThreadingHTTPServer((host, port), make_handler(state))
        self._thread: threading.Thread | None = None

    @property
    def address(self) -> tuple[str, int]:
        host, port = self._server.server_address[:2]
        return str(host), int(port)

    @property
    def base_url(self) -> str:
        host, port = self.address
        return f"http://{host}:{port}"

    def start(self) -> None:
        if self._thread is not None:
            return
        self._thread = threading.Thread(
            target=self._server.serve_forever,
            name="tau2-http-server",
            daemon=True,
        )
        self._thread.start()

    def serve_forever(self) -> None:
        self._server.serve_forever()

    def close(self) -> None:
        self._server.shutdown()
        self._server.server_close()
        if self._thread is not None:
            self._thread.join(timeout=5.0)
            self._thread = None

    def __enter__(self) -> Tau2HttpServer:
        self.start()
        return self

    def __exit__(self, *_: object) -> None:
        self.close()


class Tau2HttpClient:
    """Minimal stdlib HTTP client for talking to a running Tau2HttpServer."""

    def __init__(self, base_url: str, *, timeout: float = 15.0) -> None:
        self.base_url = base_url.rstrip("/")
        self.timeout = timeout

    def _request(self, method: str, path: str, payload: dict[str, Any] | None = None) -> dict[str, Any]:
        data = json.dumps(payload).encode("utf-8") if payload is not None else None
        headers = {"Content-Type": "application/json"} if data is not None else {}
        req = urllib.request.Request(
            f"{self.base_url}{path}", data=data, headers=headers, method=method
        )
        try:
            with urllib.request.urlopen(req, timeout=self.timeout) as resp:
                return json.loads(resp.read().decode("utf-8"))
        except urllib.error.HTTPError as exc:
            body = exc.read().decode("utf-8", errors="replace")
            try:
                return json.loads(body)
            except json.JSONDecodeError:
                return {"ok": False, "error": f"HTTP {exc.code}: {body}"}

    def health(self) -> dict[str, Any]:
        return self._request("GET", "/health")

    def tools(self) -> dict[str, Any]:
        return self._request("GET", "/tools")

    def state(self) -> dict[str, Any]:
        return self._request("GET", "/state")

    def reset(self, initialization_actions: list[dict[str, Any]] | None = None) -> dict[str, Any]:
        return self._request("POST", "/reset", {"initialization_actions": initialization_actions or []})

    def call_tool(self, tool_name: str, arguments: dict[str, Any] | None = None) -> dict[str, Any]:
        return self._request("POST", f"/tools/{tool_name}", arguments or {})


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--domain", required=True, choices=DOMAINS)
    parser.add_argument("--host", default="127.0.0.1")
    parser.add_argument("--port", type=int, default=8765)
    parser.add_argument("--db-path", default=None)
    parser.add_argument("--tau2-root", default=None)
    parser.add_argument("--task-id", default=None)
    parser.add_argument("--init-actions-json", default=None)
    parser.add_argument("--api-latency-ms", type=int, default=0)
    parser.add_argument("--state-file", default=None)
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
    state = Tau2ToolState(
        args.domain,
        db,
        api_latency_ms=args.api_latency_ms,
        initialization_actions=init_actions,
        state_file=args.state_file,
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


if __name__ == "__main__":
    raise SystemExit(main())
