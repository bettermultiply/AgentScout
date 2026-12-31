"""Unit tests for τ²-Bench scoring, HTTP bridge, runtime.toml, and EEC policies."""
from __future__ import annotations

import importlib.util
from pathlib import Path
import sys
import unittest

REPO_ROOT = Path(__file__).resolve().parents[3]
TOOLS_DIR = Path(__file__).resolve().parents[1]
POLICY_LIB = REPO_ROOT / "policy_lib"

for p in (str(TOOLS_DIR), str(POLICY_LIB)):
    if p not in sys.path:
        sys.path.insert(0, p)

import ascout_policy as ap  # noqa: E402
from run_tau2 import (  # noqa: E402
    evaluate_task,
    render_runtime_toml,
    replay_gold_via_eec,
    select_external_bound_tasks,
)
from tau2_domain import (  # noqa: E402
    builtin_fixture_db,
    builtin_fixture_tasks,
    load_domain_splits,
)
from tau2_server import Tau2HttpClient, Tau2HttpServer, Tau2ToolState  # noqa: E402


def _load_module(name: str, path: Path):
    spec = importlib.util.spec_from_file_location(name, path)
    assert spec is not None and spec.loader is not None
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


class TestTau2ScoringAndBridge(unittest.TestCase):
    def test_airline_and_retail_scoring_pass_and_fail(self) -> None:
        for domain in ("airline", "retail"):
            db = builtin_fixture_db(domain)
            task = builtin_fixture_tasks(domain)[0]
            gold_actions = task["evaluation_criteria"]["actions"]
            comm = " ".join(task["evaluation_criteria"]["communicate_info"])

            passed = evaluate_task(
                domain,
                db,
                task,
                executed_actions=gold_actions,
                assistant_messages=[f"Completed: {comm}"],
            )
            self.assertTrue(passed["passed"], passed)
            self.assertEqual(passed["reward"], 1.0)
            self.assertTrue(passed["db_check"]["db_match"])
            self.assertTrue(all(c["matched"] for c in passed["action_checks"]))
            self.assertTrue(all(c["met"] for c in passed["communicate_checks"]))

            # Missing mutating action -> DB hash mismatch -> reward 0.0
            missing_write = evaluate_task(
                domain,
                db,
                task,
                executed_actions=gold_actions[:-1],
                assistant_messages=[f"Completed: {comm}"],
            )
            self.assertFalse(missing_write["passed"])
            self.assertEqual(missing_write["reward"], 0.0)
            self.assertFalse(missing_write["db_check"]["db_match"])

            # Missing required communicate_info -> DB passes but overall reward 0.0
            missing_comm = evaluate_task(
                domain,
                db,
                task,
                executed_actions=gold_actions,
                assistant_messages=["Done."],
            )
            self.assertTrue(missing_comm["db_check"]["db_match"])
            self.assertFalse(missing_comm["passed"])
            self.assertEqual(missing_comm["reward"], 0.0)

    def test_http_bridge_end_to_end_and_reset(self) -> None:
        db = builtin_fixture_db("airline")
        state = Tau2ToolState("airline", db)
        with Tau2HttpServer(state, host="127.0.0.1", port=0) as server:
            client = Tau2HttpClient(server.base_url)
            health = client.health()
            self.assertEqual(health["status"], "ok")
            self.assertEqual(health["domain"], "airline")
            initial_hash = health["db_hash"]

            tools = client.tools()["tools"]
            self.assertTrue(any(t["name"] == "book_reservation" and t["mutating"] for t in tools))

            # Book a brand-new reservation via HTTP bridge
            booked = client.call_tool(
                "book_reservation",
                {
                    "user_id": "sara_doe_496",
                    "origin": "SFO",
                    "destination": "JFK",
                    "flight_type": "one_way",
                    "cabin": "economy",
                    "flights": [{"flight_number": "HAT101", "date": "2024-05-20"}],
                    "passengers": [{"first_name": "Sara", "last_name": "Doe", "dob": "1991-07-12"}],
                    "payment_methods": [{"payment_id": "gift_card_2001", "amount": 270}],
                    "total_baggages": 1,
                    "nonfree_baggages": 0,
                    "insurance": "yes",
                },
            )
            self.assertTrue(booked["ok"], booked)
            self.assertEqual(booked["result"]["reservation_id"], "HATHAT")
            self.assertNotEqual(client.state()["db_hash"], initial_hash)

            # Reset restores exact initial DB hash
            reset = client.reset()
            self.assertTrue(reset["ok"])
            self.assertEqual(reset["db_hash"], initial_hash)

    def test_replay_gold_via_real_eec_subprocess_airline_and_retail(self) -> None:
        for domain in ("airline", "retail"):
            for task in builtin_fixture_tasks(domain):
                report = replay_gold_via_eec(domain, task)
                self.assertTrue(report["passed"], report)
                self.assertEqual(report["reward"], 1.0)
                self.assertTrue(report["db_check"]["db_match"])
                self.assertGreaterEqual(len(report["eec"]["committed_mutating_ops"]), 1)

    def test_replay_gold_tolerates_expected_domain_errors_and_excludes_failed_writes(self) -> None:
        # Mirrors official tau2-bench retail tasks (e.g. #39, #64) whose golden trajectories
        # contain a lookup miss or rejected guard call before the valid mutation.
        task = {
            "id": "fixture_retail_with_expected_errors",
            "initial_state": None,
            "evaluation_criteria": {
                "actions": [
                    {
                        "action_id": "e0",
                        "name": "find_user_id_by_name_zip",
                        "arguments": {"first_name": "Alex", "last_name": "Chen", "zip": "00000"},
                    },
                    {
                        "action_id": "e1",
                        "name": "exchange_delivered_order_items",
                        "arguments": {
                            "order_id": "#W1001",
                            "item_ids": ["V100_M"],
                            "new_item_ids": ["V100_L"],
                            "payment_method_id": "gift_card_9002",
                        },
                    },
                    {
                        "action_id": "e2",
                        "name": "modify_pending_order_items",
                        "arguments": {
                            "order_id": "#W1001",
                            "item_ids": ["V100_M"],
                            "new_item_ids": ["V100_L"],
                            "payment_method_id": "gift_card_9002",
                        },
                    },
                ],
                "communicate_info": ["#W1001"],
                "reward_basis": ["DB", "ACTION", "COMMUNICATE"],
            },
        }
        report = replay_gold_via_eec("retail", task)
        self.assertTrue(report["passed"], report)
        self.assertEqual(report["reward"], 1.0)
        self.assertTrue(report["db_check"]["db_match"])
        self.assertEqual(report["eec"]["committed_mutating_ops"], ["op-3"])
        self.assertEqual(len(report["eec"]["simulated_errors"]), 2)
        self.assertEqual(len(report["eec"]["bridge_errors"]), 2)

    def test_subset_selection_and_runtime_toml(self) -> None:
        tasks = builtin_fixture_tasks("retail")
        splits = load_domain_splits("retail")
        s1 = select_external_bound_tasks("retail", tasks, splits, split="test", num_tasks=1, seed=42)
        s2 = select_external_bound_tasks("retail", tasks, splits, split="test", num_tasks=1, seed=42)
        self.assertEqual([t["id"] for t in s1], [t["id"] for t in s2])
        self.assertEqual(len(s1), 1)

        toml_text = render_runtime_toml("airline", api_latency_ms=750, timeout_ms=2000)
        self.assertIn("[[service_adapters]]", toml_text)
        self.assertIn('id = "tau2-airline"', toml_text)
        self.assertIn("tau2_eec_adapter.py", toml_text)
        self.assertIn("--api-latency-ms", toml_text)
        self.assertIn("timeout_ms = 2750", toml_text)


class TestEecPolicies(unittest.TestCase):
    def test_spec_actions_ascout_effect_simulates_mutations_and_allows_reads(self) -> None:
        mod = _load_module(
            "spec_actions_ascout_decisions",
            REPO_ROOT / "assets" / "policy" / "spec_actions_ascout" / "decisions.py",
        )
        cfg = {
            "readonly_tools": ["get_reservation_details"],
            "readonly_prefixes": ["get_"],
            "simulatable_tools": ["cancel_reservation", "modify_pending_order_items"],
        }
        eff_read = mod.effect(
            ap.EffectAction(kind="tool", tool="get_reservation_details", arguments={"reservation_id": "RES001"}),
            cfg,
        )
        self.assertEqual(eff_read.mode, ap.EffectMode.ALLOW)

        eff_sim = mod.effect(
            ap.EffectAction(kind="tool", tool="cancel_reservation", arguments={"reservation_id": "RES001"}),
            cfg,
        )
        self.assertEqual(eff_sim.mode, ap.EffectMode.SIMULATE)

        eff_deny = mod.effect(
            ap.EffectAction(kind="tool", tool="transfer_to_human_agents", arguments={"summary": "help"}),
            cfg,
        )
        self.assertEqual(eff_deny.mode, ap.EffectMode.DENY)

    def test_specagent_tau2_ascout_effect_and_no_simulated_salvage_on_reject(self) -> None:
        mod = _load_module(
            "specagent_tau2_ascout_decisions",
            REPO_ROOT / "assets" / "policy" / "specagent_tau2_ascout" / "decisions.py",
        )
        cfg = {
            "adapter": "tau2",
            "hold_final_answer": False,
            "readonly_tools": ["get_reservation_details"],
            "readonly_prefixes": ["get_"],
            "simulate_tools": ["cancel_reservation"],
            "block_tools": ["transfer_to_human_agents"],
            "verifier_model": "zai-coding-cn/glm-5.4",
        }
        self.assertEqual(
            mod.effect(ap.EffectAction(kind="tool", tool="get_reservation_details", arguments={}), cfg).mode,
            ap.EffectMode.ALLOW,
        )
        self.assertEqual(
            mod.effect(ap.EffectAction(kind="tool", tool="cancel_reservation", arguments={}), cfg).mode,
            ap.EffectMode.SIMULATE,
        )
        self.assertEqual(
            mod.effect(ap.EffectAction(kind="tool", tool="transfer_to_human_agents", arguments={}), cfg).mode,
            ap.EffectMode.BLOCK,
        )

        # Fake Strong verifier accepting step 1 (read) + rejecting step 2 (simulated mutation)
        class _FakeCaps:
            def model_complete(self, request):
                assert '"simulated": true' in request["prompt"]
                return {"text": '{"reason": "bad cancel", "accepted_steps": 1, "replacement_action": null}'}

        cand = ap.CandidateFacts._from_raw({"branch": {"branch_id": "c-1", "is_candidate": True}})
        results = [
            ap.ToolRecord._from_raw({
                "action_id": "act-read",
                "kind": "tool_execution",
                "tool_name": "get_reservation_details",
                "arguments": {"reservation_id": "RES001"},
                "status": "succeeded",
                "output_text": "ok",
            }),
            ap.ToolRecord._from_raw({
                "action_id": "act-sim",
                "kind": "tool_execution",
                "tool_name": "cancel_reservation",
                "arguments": {"reservation_id": "RES001"},
                "status": "succeeded",
                "output_text": "cancelled",
                "evidence": {"simulated": True, "adapter_id": "tau2-airline", "op_id": "op-1"},
            }),
        ]
        m = mod.match(cand, results, cfg, capabilities=_FakeCaps())
        self.assertEqual(m.verdict, ap.MatchVerdict.INCOMPATIBLE)
        self.assertEqual([r.id for r in m.salvageable_results], ["act-read"])

    def test_specagent_tau2_ascout_verdict_trailing_prose_and_strict_malformed(self) -> None:
        mod = _load_module(
            "specagent_tau2_ascout_decisions_parse",
            REPO_ROOT / "assets" / "policy" / "specagent_tau2_ascout" / "decisions.py",
        )
        # Valid JSON verdict followed by trailing commentary (including braces) parses cleanly
        trailing = (
            '{"reason": "needs flight search", "accepted_steps": 1, '
            '"replacement_action": {"tool": "search_direct_flight", "arguments": {"origin": "JFK", "destination": "LAX", "date": "2024-05-20"}}}\n\n'
            'Note: step 2 skipped searching {direct flights} before booking.'
        )
        parsed = mod._verdict({"text": trailing}, 2)
        self.assertEqual(parsed["accepted_steps"], 1)
        self.assertEqual(parsed["replacement_action"]["tool"], "search_direct_flight")

        # Markdown-fenced JSON verdict followed by trailing prose also parses cleanly
        fenced = (
            'Here is the verdict:\n```json\n'
            '{"reason": null, "accepted_steps": 2, "replacement_action": null}\n'
            '```\nExtra note: {all good}.'
        )
        parsed_fenced = mod._verdict({"text": fenced}, 2)
        self.assertEqual(parsed_fenced["accepted_steps"], 2)
        self.assertIsNone(parsed_fenced["reason"])

        # Missing required key / malformed / non-object payloads are still rejected strictly
        with self.assertRaises(ValueError):
            mod._verdict({"text": '{"reason": "no count"} trailing'}, 2)
        with self.assertRaises(ValueError):
            mod._verdict({"text": '[1, 2, 3] trailing'}, 2)
        with self.assertRaises(ValueError):
            mod._verdict({"text": 'not json at all'}, 2)

    def test_specagent_tau2_ascout_drops_duplicate_replacement_action(self) -> None:
        mod = _load_module(
            "specagent_tau2_ascout_decisions_dedup",
            REPO_ROOT / "assets" / "policy" / "specagent_tau2_ascout" / "decisions.py",
        )
        cfg = {
            "adapter": "tau2",
            "hold_final_answer": False,
            "readonly_tools": ["get_user_details", "get_reservation_details"],
            "readonly_prefixes": ["get_"],
            "simulate_tools": ["cancel_reservation"],
            "block_tools": ["transfer_to_human_agents"],
            "verifier_model": "zai-coding-cn/glm-5.4",
        }
        cand = ap.CandidateFacts._from_raw({
            "branch": {"branch_id": "c-loop", "is_candidate": True},
            "model_output_eligible": True,
        })
        history = [
            ap.ToolRecord._from_raw({
                "action_id": "hist-1",
                "kind": "tool_execution",
                "tool_name": "get_user_details",
                "arguments": {"user_id": "omar_davis_3817"},
                "status": "succeeded",
                "output_text": '{"user_id": "omar_davis_3817"}',
            }),
        ]
        results = [
            ap.ToolRecord._from_raw({
                "action_id": "act-res",
                "kind": "tool_execution",
                "tool_name": "get_reservation_details",
                "arguments": {"reservation_id": "RES001"},
                "status": "succeeded",
                "output_text": '{"reservation_id": "RES001"}',
            }),
            ap.ToolRecord._from_raw({
                "action_id": "act-sim",
                "kind": "tool_execution",
                "tool_name": "cancel_reservation",
                "arguments": {"reservation_id": "RES001"},
                "status": "succeeded",
                "output_text": "cancelled",
                "evidence": {"simulated": True},
            }),
        ]

        # Case 1: replacement_action duplicates a succeeded call in confirmed_history -> dropped
        class _DupHistoryCaps:
            def model_complete(self, request):
                return {
                    "text": (
                        '{"reason": "re-check user", "accepted_steps": 0, '
                        '"replacement_action": {"tool": "get_user_details", "arguments": {"user_id": "omar_davis_3817"}}}'
                    )
                }

        m_hist = mod.match(cand, results, cfg, capabilities=_DupHistoryCaps(), history=history)
        self.assertEqual(m_hist.verdict, ap.MatchVerdict.INCOMPATIBLE)
        self.assertIsNone(m_hist.details["replacement_action"])
        self.assertTrue(m_hist.details.get("dropped_duplicate_replacement"))

        # Dispose must fall back to Discard (not Salvage with fused duplicate tool_calls)
        dc = ap.DisposeCandidate._from_raw({
            "branch_id": "c-loop",
            "candidate": {"branch": {"branch_id": "c-loop", "is_candidate": True}, "model_output_eligible": True},
            "candidate_results": [],
            "match": {
                "verdict": "incompatible",
                "premise_compatible": False,
                "details": m_hist.details,
            },
            "deferred_model_output_safe": True,
        })
        disp = mod.dispose([dc])
        self.assertIsInstance(disp.by_branch["c-loop"], ap.Discard)

        # Case 2: replacement_action duplicates an accepted step in steps[:accepted_steps] -> dropped
        class _DupPrefixCaps:
            def model_complete(self, request):
                return {
                    "text": (
                        '{"reason": "re-check reservation", "accepted_steps": 1, '
                        '"replacement_action": {"tool": "get_reservation_details", "arguments": {"reservation_id": "RES001"}}}'
                    )
                }

        m_pref = mod.match(cand, results, cfg, capabilities=_DupPrefixCaps(), history=history)
        self.assertIsNone(m_pref.details["replacement_action"])
        self.assertTrue(m_pref.details.get("dropped_duplicate_replacement"))

        # Case 3: fresh, non-duplicate replacement_action is preserved cleanly
        class _FreshCaps:
            def model_complete(self, request):
                return {
                    "text": (
                        '{"reason": "check other reservation", "accepted_steps": 1, '
                        '"replacement_action": {"tool": "get_reservation_details", "arguments": {"reservation_id": "RES999"}}}'
                    )
                }

        m_fresh = mod.match(cand, results, cfg, capabilities=_FreshCaps(), history=history)
        self.assertEqual(
            m_fresh.details["replacement_action"],
            {"tool": "get_reservation_details", "arguments": {"reservation_id": "RES999"}},
        )
        self.assertNotIn("dropped_duplicate_replacement", m_fresh.details)


if __name__ == "__main__":
    unittest.main()
