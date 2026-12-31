"""Unit & JSON-RPC 2.0 protocol tests for tau2_eec_adapter.py."""
from __future__ import annotations

import json
from pathlib import Path
import subprocess
import sys
import time
import unittest

TOOLS_DIR = Path(__file__).resolve().parents[1]
ADAPTER_SCRIPT = TOOLS_DIR / "tau2_eec_adapter.py"


class _JsonRpcProcess:
    def __init__(self, *extra_args: str) -> None:
        self.proc = subprocess.Popen(
            [sys.executable, str(ADAPTER_SCRIPT), *extra_args],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        self._seq = 0

    def call_raw(self, method: str, params: dict) -> dict:
        self._seq += 1
        req = {"jsonrpc": "2.0", "id": self._seq, "method": method, "params": params}
        assert self.proc.stdin is not None and self.proc.stdout is not None
        self.proc.stdin.write(json.dumps(req) + "\n")
        self.proc.stdin.flush()
        line = self.proc.stdout.readline()
        if not line:
            err = self.proc.stderr.read() if self.proc.stderr else ""
            raise AssertionError(f"Adapter closed unexpectedly: {err}")
        resp = json.loads(line)
        assert resp["jsonrpc"] == "2.0" and resp["id"] == self._seq
        return resp

    def call(self, method: str, params: dict):
        resp = self.call_raw(method, params)
        if "error" in resp:
            raise AssertionError(f"Unexpected RPC error on {method}: {resp['error']}")
        return resp["result"]

    def close(self) -> None:
        for pipe in (self.proc.stdin, self.proc.stdout, self.proc.stderr):
            if pipe is not None:
                pipe.close()
        self.proc.wait(timeout=5)

    def __enter__(self) -> _JsonRpcProcess:
        return self

    def __exit__(self, *_: object) -> None:
        self.close()


class TestTau2EecAdapterProtocol(unittest.TestCase):
    def test_airline_describe_fork_simulate_discard_leaves_authority_untouched(self) -> None:
        with _JsonRpcProcess("--domain", "airline") as rpc:
            desc = rpc.call("describe", {})
            self.assertIn("book_reservation", desc["tools"])
            self.assertIn("cancel_reservation", desc["tools"])
            self.assertIn("update_reservation_flights", desc["tools"])
            self.assertIn("get_reservation_details", desc["tools"])
            self.assertEqual(desc["network"], [])

            self.assertIsNone(rpc.call("fork", {"parent_state": None, "child_state": "s-cand"}))

            # Read before write
            before = rpc.call(
                "simulate",
                {
                    "state": "s-cand",
                    "op_id": "op-1",
                    "invocation": {
                        "kind": "tool",
                        "action_id": "a-1",
                        "tool": "get_reservation_details",
                        "arguments": {"reservation_id": "RES001"},
                    },
                },
            )
            self.assertFalse(before["isError"])
            self.assertIsNone(before["details"]["value"]["status"])

            # Mutate on speculative branch
            cancelled = rpc.call(
                "simulate",
                {
                    "state": "s-cand",
                    "op_id": "op-2",
                    "invocation": {
                        "kind": "tool",
                        "action_id": "a-2",
                        "tool": "cancel_reservation",
                        "arguments": {"reservation_id": "RES001"},
                    },
                },
            )
            self.assertFalse(cancelled["isError"])
            self.assertEqual(cancelled["details"]["value"]["status"], "cancelled")

            # Read inside speculative branch sees the simulated cancellation
            inside = rpc.call(
                "simulate",
                {
                    "state": "s-cand",
                    "op_id": "op-3",
                    "invocation": {
                        "kind": "tool",
                        "action_id": "a-3",
                        "tool": "get_reservation_details",
                        "arguments": {"reservation_id": "RES001"},
                    },
                },
            )
            self.assertEqual(inside["details"]["value"]["status"], "cancelled")

            # Discard speculative branch
            self.assertIsNone(rpc.call("discard", {"state": "s-cand"}))

            # Fresh fork from authority must see original un-cancelled reservation
            rpc.call("fork", {"parent_state": None, "child_state": "s-check"})
            after = rpc.call(
                "simulate",
                {
                    "state": "s-check",
                    "op_id": "op-4",
                    "invocation": {
                        "kind": "tool",
                        "action_id": "a-4",
                        "tool": "get_reservation_details",
                        "arguments": {"reservation_id": "RES001"},
                    },
                },
            )
            self.assertIsNone(after["details"]["value"]["status"])
            self.assertEqual(len(after["details"]["value"]["payment_history"]), 1)

    def test_airline_commit_updates_authority_and_rejects_stale_sibling(self) -> None:
        with _JsonRpcProcess("--domain", "airline") as rpc:
            rpc.call("fork", {"parent_state": None, "child_state": "s-win"})
            rpc.call("fork", {"parent_state": None, "child_state": "s-stale"})

            # Winner reads + updates flights
            rpc.call(
                "simulate",
                {
                    "state": "s-win",
                    "op_id": "op-r1",
                    "invocation": {
                        "kind": "tool",
                        "action_id": "a-r1",
                        "tool": "search_direct_flight",
                        "arguments": {"origin": "SFO", "destination": "JFK", "date": "2024-05-22"},
                    },
                },
            )
            rpc.call(
                "simulate",
                {
                    "state": "s-win",
                    "op_id": "op-w1",
                    "invocation": {
                        "kind": "tool",
                        "action_id": "a-w1",
                        "tool": "update_reservation_flights",
                        "arguments": {
                            "reservation_id": "RES001",
                            "cabin": "economy",
                            "flights": [{"flight_number": "HAT101", "date": "2024-05-22"}],
                            "payment_id": "gift_card_2001",
                        },
                    },
                },
            )

            # Stale sibling simulates a competing cancellation
            rpc.call(
                "simulate",
                {
                    "state": "s-stale",
                    "op_id": "op-stale",
                    "invocation": {
                        "kind": "tool",
                        "action_id": "a-stale",
                        "tool": "cancel_reservation",
                        "arguments": {"reservation_id": "RES001"},
                    },
                },
            )

            # Commit winner -> only mutating op returned, authority updated
            committed = rpc.call("commit", {"state": "s-win"})
            self.assertEqual(committed, {"commit_ops": ["op-w1"]})

            # Stale sibling commit must be rejected with conflict (-32001)
            conflict = rpc.call_raw("commit", {"state": "s-stale"})
            self.assertIn("error", conflict)
            self.assertEqual(conflict["error"]["code"], -32001)
            self.assertIn("conflict", conflict["error"]["message"])

            # Post-commit fork from s-win sees updated date and gift_card balance (500 - 40 = 460)
            rpc.call("fork", {"parent_state": "s-win", "child_state": "s-next"})
            res = rpc.call(
                "simulate",
                {
                    "state": "s-next",
                    "op_id": "op-next-r",
                    "invocation": {
                        "kind": "tool",
                        "action_id": "a-next-r",
                        "tool": "get_reservation_details",
                        "arguments": {"reservation_id": "RES001"},
                    },
                },
            )
            self.assertEqual(res["details"]["value"]["flights"][0]["date"], "2024-05-22")
            user = rpc.call(
                "simulate",
                {
                    "state": "s-next",
                    "op_id": "op-next-u",
                    "invocation": {
                        "kind": "tool",
                        "action_id": "a-next-u",
                        "tool": "get_user_details",
                        "arguments": {"user_id": "sara_doe_496"},
                    },
                },
            )
            self.assertEqual(user["details"]["value"]["payment_methods"]["gift_card_2001"]["amount"], 460.0)
            # Post-commit read-only child commits empty ops cleanly
            self.assertEqual(rpc.call("commit", {"state": "s-next"}), {"commit_ops": []})

    def test_retail_nested_fork_book_modify_return_exchange_and_tool_errors(self) -> None:
        with _JsonRpcProcess("--domain", "retail") as rpc:
            desc = rpc.call("describe", {})
            self.assertIn("modify_pending_order_items", desc["tools"])
            self.assertIn("return_delivered_order_items", desc["tools"])
            self.assertIn("exchange_delivered_order_items", desc["tools"])

            rpc.call("fork", {"parent_state": None, "child_state": "p"})
            mod = rpc.call(
                "simulate",
                {
                    "state": "p",
                    "op_id": "op-mod",
                    "invocation": {
                        "kind": "tool",
                        "action_id": "a-mod",
                        "tool": "modify_pending_order_items",
                        "arguments": {
                            "order_id": "#W1001",
                            "item_ids": ["V100_M"],
                            "new_item_ids": ["V100_L"],
                            "payment_method_id": "gift_card_9002",
                        },
                    },
                },
            )
            self.assertFalse(mod["isError"])
            self.assertEqual(mod["details"]["value"]["status"], "pending (item modified)")

            # Tool-level domain error returns isError=True (does NOT kill RPC session)
            bad = rpc.call(
                "simulate",
                {
                    "state": "p",
                    "op_id": "op-err",
                    "invocation": {
                        "kind": "tool",
                        "action_id": "a-err",
                        "tool": "return_delivered_order_items",
                        "arguments": {
                            "order_id": "#W1001",
                            "item_ids": ["V100_L"],
                            "payment_method_id": "gift_card_9002",
                        },
                    },
                },
            )
            self.assertTrue(bad["isError"])
            self.assertIn("Non-delivered", bad["content"][0]["text"])

            # Fork child from uncommitted parent p, then exchange delivered order #W1002
            rpc.call("fork", {"parent_state": "p", "child_state": "c"})
            exch = rpc.call(
                "simulate",
                {
                    "state": "c",
                    "op_id": "op-exch",
                    "invocation": {
                        "kind": "tool",
                        "action_id": "a-exch",
                        "tool": "exchange_delivered_order_items",
                        "arguments": {
                            "order_id": "#W1002",
                            "item_ids": ["V200_S"],
                            "new_item_ids": ["V200_L"],
                            "payment_method_id": "gift_card_9002",
                        },
                    },
                },
            )
            self.assertFalse(exch["isError"])
            self.assertEqual(exch["details"]["value"]["status"], "exchange requested")

            # Commit child -> inherits op-mod + adds op-exch (failed op-err excluded)
            self.assertEqual(rpc.call("commit", {"state": "c"}), {"commit_ops": ["op-mod", "op-exch"]})

    def test_http_simulation_and_api_latency(self) -> None:
        with _JsonRpcProcess(
            "--domain", "airline", "--http-host", "tau2.local", "--api-latency-ms", "40"
        ) as rpc:
            desc = rpc.call("describe", {})
            self.assertTrue(
                any(r["domain"] == "tau2.local" and r["path"] == "/tools/cancel_reservation" and not r["read_only"] for r in desc["network"])
            )
            self.assertTrue(
                any(r["domain"] == "tau2.local" and r["path"] == "/tools/get_reservation_details" and r["read_only"] for r in desc["network"])
            )
            rpc.call("fork", {"parent_state": None, "child_state": "h1"})
            body = list(json.dumps({"reservation_id": "RES001"}).encode("utf-8"))
            t0 = time.monotonic()
            resp = rpc.call(
                "simulate",
                {
                    "state": "h1",
                    "op_id": "op-http",
                    "invocation": {
                        "kind": "http",
                        "scheme": "http",
                        "host": "tau2.local",
                        "port": 8765,
                        "method": "POST",
                        "path": "/tools/cancel_reservation",
                        "headers": [],
                        "body": body,
                    },
                },
            )
            elapsed_ms = (time.monotonic() - t0) * 1000.0
            self.assertGreaterEqual(elapsed_ms, 30.0)
            self.assertEqual(resp["status"], 200)
            decoded = json.loads(bytes(resp["body"]).decode("utf-8"))
            self.assertTrue(decoded["ok"])
            self.assertEqual(decoded["result"]["status"], "cancelled")

    def test_authority_state_file_sync_across_direct_mutations(self) -> None:
        import tempfile
        sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
        from tau2_domain import builtin_fixture_db
        from tau2_server import Tau2ToolState

        with tempfile.TemporaryDirectory() as tmp:
            state_file = Path(tmp) / "authority-db.json"
            server_state = Tau2ToolState(
                "airline", builtin_fixture_db("airline"), state_file=state_file
            )
            with _JsonRpcProcess(
                "--domain", "airline", "--authority-state-file", str(state_file)
            ) as rpc:
                rpc.call("fork", {"parent_state": None, "child_state": "root"})
                rpc.call("fork", {"parent_state": "root", "child_state": "stale"})
                # Direct authority mutation on tau2_server (e.g. after Discard)
                ok, _ = server_state.invoke(
                    "cancel_reservation", {"reservation_id": "RES001"}
                )
                self.assertTrue(ok)
                # Next fork from clean root observes the direct authority mutation
                rpc.call("fork", {"parent_state": "root", "child_state": "fresh"})
                res = rpc.call(
                    "simulate",
                    {
                        "state": "fresh",
                        "op_id": "op-r1",
                        "invocation": {
                            "kind": "tool",
                            "action_id": "a-r1",
                            "tool": "get_reservation_details",
                            "arguments": {"reservation_id": "RES001"},
                        },
                    },
                )
                self.assertEqual(res["details"]["value"]["status"], "cancelled")
                # Stale branch forked before direct mutation gets conflict on commit
                conflict = rpc.call_raw("commit", {"state": "stale"})
                self.assertIn("error", conflict)
                self.assertEqual(conflict["error"]["code"], -32001)


if __name__ == "__main__":
    unittest.main()
