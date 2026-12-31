"""Compact boundary tests for τ²-Bench domain hashing, EEC observe/conflict, and gold replay."""
from __future__ import annotations

import copy
from pathlib import Path
import sys
import tempfile
import unittest

_TAU2_DIR = Path(__file__).resolve().parents[1]
if str(_TAU2_DIR) not in sys.path:
    sys.path.insert(0, str(_TAU2_DIR))

from run_tau2 import replay_gold_via_eec  # noqa: E402
from run_tau2_live import stage_policy  # noqa: E402
from tau2_domain import (  # noqa: E402
    Tau2DomainEngine,
    builtin_fixture_db,
    builtin_fixture_tasks,
    db_hash,
)
from tau2_eec_adapter import Tau2EecAdapter  # noqa: E402


class Tau2BoundaryTests(unittest.TestCase):
    def test_db_hash_is_canonical_and_sensitive_to_mutations(self) -> None:
        for domain in ("airline", "retail"):
            db_a = builtin_fixture_db(domain)
            db_b = copy.deepcopy(db_a)
            self.assertEqual(db_hash(domain, db_a), db_hash(domain, db_b))
            engine = Tau2DomainEngine(domain, db_a)
            clone = engine.clone()
            if domain == "airline":
                clone.execute("cancel_reservation", {"reservation_id": "RES001"})
            else:
                clone.execute(
                    "cancel_pending_order",
                    {"order_id": "#W1001", "reason": "no longer needed"},
                )
            # COW clone mutates independently without touching base engine.
            self.assertEqual(engine.hash(), db_hash(domain, db_b))
            self.assertNotEqual(clone.hash(), engine.hash())

    def test_adapter_observe_syncs_authority_and_rejects_stale_conflict_without_crashing(self) -> None:
        adapter = Tau2EecAdapter("airline", builtin_fixture_db("airline"))
        # Fork stale candidate before direct authority mutation.
        resp = adapter.handle_request(
            {"jsonrpc": "2.0", "id": 1, "method": "fork", "params": {"parent_state": None, "child_state": "stale"}}
        )
        self.assertNotIn("error", resp)
        adapter.handle_request(
            {
                "jsonrpc": "2.0",
                "id": 2,
                "method": "simulate",
                "params": {
                    "state": "stale",
                    "op_id": "op-1",
                    "invocation": {
                        "kind": "tool",
                        "tool": "cancel_reservation",
                        "arguments": {"reservation_id": "RES001"},
                    },
                },
            }
        )

        # Read-only and errored observe calls must NOT advance authority_version.
        ro = adapter.handle_request(
            {
                "jsonrpc": "2.0",
                "id": 3,
                "method": "observe",
                "params": {
                    "op_id": "obs-1",
                    "invocation": {
                        "kind": "tool",
                        "tool": "get_reservation_details",
                        "arguments": {"reservation_id": "RES001"},
                    },
                    "result": {"is_error": False},
                },
            }
        )
        self.assertEqual(ro["result"], {"mutated": False, "authority_version": 0})
        err_obs = adapter.handle_request(
            {
                "jsonrpc": "2.0",
                "id": 4,
                "method": "observe",
                "params": {
                    "op_id": "obs-2",
                    "invocation": {
                        "kind": "tool",
                        "tool": "cancel_reservation",
                        "arguments": {"reservation_id": "RES001"},
                    },
                    "result": {"is_error": True},
                },
            }
        )
        self.assertEqual(err_obs["result"], {"mutated": False, "authority_version": 0})

        # Succeeded direct authority mutation advances authority_version and updates authority DB.
        mut = adapter.handle_request(
            {
                "jsonrpc": "2.0",
                "id": 5,
                "method": "observe",
                "params": {
                    "op_id": "obs-3",
                    "invocation": {
                        "kind": "tool",
                        "tool": "update_reservation_baggages",
                        "arguments": {
                            "reservation_id": "RES001",
                            "total_baggages": 2,
                            "nonfree_baggages": 1,
                            "payment_id": "gift_card_2001",
                        },
                    },
                    "result": {"is_error": False},
                },
            }
        )
        self.assertEqual(mut["result"], {"mutated": True, "authority_version": 1})

        # Stale branch commit rejects with -32001 conflict; adapter remains usable.
        conflict = adapter.handle_request(
            {"jsonrpc": "2.0", "id": 6, "method": "commit", "params": {"state": "stale"}}
        )
        self.assertEqual(conflict["error"]["code"], -32001)

        # Fresh branch forked after observe sees total_baggages == 2 and commits cleanly.
        adapter.handle_request(
            {"jsonrpc": "2.0", "id": 7, "method": "fork", "params": {"parent_state": None, "child_state": "fresh"}}
        )
        read = adapter.handle_request(
            {
                "jsonrpc": "2.0",
                "id": 8,
                "method": "simulate",
                "params": {
                    "state": "fresh",
                    "op_id": "op-2",
                    "invocation": {
                        "kind": "tool",
                        "tool": "get_reservation_details",
                        "arguments": {"reservation_id": "RES001"},
                    },
                },
            }
        )
        self.assertEqual(read["result"]["details"]["value"]["total_baggages"], 2)
        adapter.handle_request(
            {
                "jsonrpc": "2.0",
                "id": 9,
                "method": "simulate",
                "params": {
                    "state": "fresh",
                    "op_id": "op-3",
                    "invocation": {
                        "kind": "tool",
                        "tool": "cancel_reservation",
                        "arguments": {"reservation_id": "RES001"},
                    },
                },
            }
        )
        committed = adapter.handle_request(
            {"jsonrpc": "2.0", "id": 10, "method": "commit", "params": {"state": "fresh"}}
        )
        self.assertEqual(committed["result"], {"commit_ops": ["op-3"]})
        self.assertEqual(adapter.authority_version, 2)

    def test_gold_replay_passes_for_airline_and_retail_fixtures(self) -> None:
        for domain in ("airline", "retail"):
            for task in builtin_fixture_tasks(domain):
                report = replay_gold_via_eec(domain, task)
                self.assertTrue(report["passed"], f"{domain}/{task['id']}: {report}")
                self.assertEqual(
                    report["db_check"]["actual_db_hash"],
                    report["db_check"]["expected_db_hash"],
                )

    def test_stage_policy_handles_baseline_and_same_family_variants(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            for spec, expected_eec, expected_rel in (
                ("specagent", False, "specagent/policy.yaml"),
                ("spec_actions", False, "spec_actions/policy.yaml"),
                ("specagent/tau2_ascout", True, "specagent/tau2_ascout.yaml"),
                ("spec_actions/ascout", True, "spec_actions/ascout.yaml"),
            ):
                name, staged, uses_eec = stage_policy(spec, root, model="m/strong", spec_model="m/weak")
                self.assertEqual(name, spec)
                self.assertEqual(staged, root)
                self.assertEqual(uses_eec, expected_eec)
                self.assertTrue((root / expected_rel).is_file())


if __name__ == "__main__":
    unittest.main()
