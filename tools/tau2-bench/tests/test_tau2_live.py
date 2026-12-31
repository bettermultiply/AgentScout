"""Tests for JSON Schema parameters, init-action parity, Pi extension, and run_tau2_live.py."""
from __future__ import annotations

from http import HTTPStatus
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import inspect
import json
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import threading
import unittest

import yaml

REPO_ROOT = Path(__file__).resolve().parents[3]
TOOLS_DIR = Path(__file__).resolve().parents[1]
if str(TOOLS_DIR) not in sys.path:
    sys.path.insert(0, str(TOOLS_DIR))

from run_tau2 import render_runtime_toml, replay_gold_via_eec  # noqa: E402
from run_tau2_live import (  # noqa: E402
    OpenAIUserSimulator,
    build_user_simulator_prompt,
    extract_ascout_metrics,
    prepare_task_workspace,
    resolve_pi_user_model,
    run_multiturn_session,
    stage_policy,
)
from tau2_domain import (  # noqa: E402
    Tau2DomainEngine,
    builtin_fixture_db,
    domain_tools,
    tool_definitions,
)
from tau2_server import Tau2HttpClient, Tau2HttpServer, Tau2ToolState  # noqa: E402

PI_EXTENSION = TOOLS_DIR / "pi-extension" / "tau2-tools.ts"
ADAPTER_SCRIPT = TOOLS_DIR / "tau2_eec_adapter.py"


class TestToolSchemasAndInitParity(unittest.TestCase):
    def test_all_airline_and_retail_tool_schemas_match_engine_signatures(self) -> None:
        expected_counts = {"airline": 14, "retail": 16}
        for domain, count in expected_counts.items():
            defs = tool_definitions(domain)
            self.assertEqual(len(defs), count)
            self.assertEqual(tuple(d["name"] for d in defs), domain_tools(domain))

            engine = Tau2DomainEngine(domain, builtin_fixture_db(domain))
            for tool in defs:
                params = tool.get("parameters")
                self.assertIsInstance(params, dict, tool["name"])
                self.assertEqual(params.get("type"), "object")
                self.assertIsInstance(params.get("properties"), dict)
                self.assertIsInstance(params.get("required"), list)
                self.assertFalse(params.get("additionalProperties"))

                handler = getattr(engine, f"_{domain}_{tool['name']}", None) or getattr(
                    engine, f"_common_{tool['name']}"
                )
                sig_params = [
                    p.name
                    for p in inspect.signature(handler).parameters.values()
                    if p.name != "self"
                ]
                self.assertEqual(
                    set(params["properties"].keys()),
                    set(sig_params),
                    f"Schema mismatch for {domain}.{tool['name']}",
                )
                self.assertEqual(
                    set(params["required"]),
                    set(sig_params),
                    f"Required keys mismatch for {domain}.{tool['name']}",
                )

    def test_initialization_actions_parity_between_server_and_eec_adapter(self) -> None:
        init_actions = [
            {
                "name": "update_reservation_baggages",
                "arguments": {
                    "reservation_id": "RES001",
                    "total_baggages": 3,
                    "nonfree_baggages": 2,
                    "payment_id": "gift_card_2001",
                },
            }
        ]
        init_json = json.dumps(init_actions, separators=(",", ":"))

        # 1. Runtime TOML forwards task_id and init_actions_json
        toml_with_eec = render_runtime_toml(
            "airline", task_id="task-init", init_actions_json=init_json, enable_eec=True
        )
        self.assertIn("[[service_adapters]]", toml_with_eec)
        self.assertIn("--task-id", toml_with_eec)
        self.assertIn("--init-actions-json", toml_with_eec)

        toml_no_eec = render_runtime_toml("airline", enable_eec=False)
        self.assertNotIn("[[service_adapters]]", toml_no_eec)

        # 2. Both Tau2ToolState (server) and tau2_eec_adapter.py see identical initialized state
        state = Tau2ToolState(
            "airline", builtin_fixture_db("airline"), initialization_actions=init_actions
        )
        with Tau2HttpServer(state, host="127.0.0.1", port=0) as server:
            client = Tau2HttpClient(server.base_url)
            server_res = client.call_tool("get_reservation_details", {"reservation_id": "RES001"})
            self.assertTrue(server_res["ok"])
            self.assertEqual(server_res["result"]["total_baggages"], 3)
            self.assertEqual(server_res["result"]["nonfree_baggages"], 2)

        proc = subprocess.Popen(
            [
                sys.executable,
                str(ADAPTER_SCRIPT),
                "--domain",
                "airline",
                "--init-actions-json",
                init_json,
            ],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        try:
            assert proc.stdin is not None and proc.stdout is not None
            for req in (
                {"jsonrpc": "2.0", "id": 1, "method": "fork", "params": {"parent_state": None, "child_state": "s1"}},
                {
                    "jsonrpc": "2.0",
                    "id": 2,
                    "method": "simulate",
                    "params": {
                        "state": "s1",
                        "op_id": "op-1",
                        "invocation": {
                            "kind": "tool",
                            "action_id": "a1",
                            "tool": "get_reservation_details",
                            "arguments": {"reservation_id": "RES001"},
                        },
                    },
                },
            ):
                proc.stdin.write(json.dumps(req) + "\n")
                proc.stdin.flush()
                resp = json.loads(proc.stdout.readline())
            self.assertEqual(resp["result"]["details"]["value"], server_res["result"])
        finally:
            for pipe in (proc.stdin, proc.stdout, proc.stderr):
                if pipe is not None:
                    pipe.close()
            proc.wait(timeout=5)

        # 3. replay_gold_via_eec handles tasks with non-empty initial_state.initialization_actions
        task_with_init = {
            "id": "fixture_airline_with_init",
            "initial_state": {"initialization_actions": init_actions},
            "evaluation_criteria": {
                "actions": [
                    {"action_id": "i0", "name": "cancel_reservation", "arguments": {"reservation_id": "RES001"}},
                ],
                "communicate_info": ["RES001"],
                "reward_basis": ["DB", "ACTION", "COMMUNICATE"],
            },
        }
        report = replay_gold_via_eec("airline", task_with_init)
        self.assertTrue(report["passed"], report)
        self.assertEqual(report["reward"], 1.0)
        self.assertTrue(report["db_check"]["db_match"])


class TestRunTau2LiveOrchestration(unittest.TestCase):
    def test_stage_policy_rewrites_models_and_tau2_adapter_without_mutating_repo(self) -> None:
        orig_specagent = (REPO_ROOT / "assets/policy/specagent/policy.yaml").read_text(encoding="utf-8")
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            # Vanilla specagent -> adapter=tau2, hold_final_answer=false, EEC disabled
            name, staged_root, uses_eec = stage_policy(
                "specagent",
                root / "s1",
                model="openai/strong-x",
                spec_model="openai/weak-y",
            )
            self.assertEqual(name, "specagent")
            self.assertFalse(uses_eec)
            cfg = yaml.safe_load((staged_root / name / "policy.yaml").read_text(encoding="utf-8"))
            self.assertEqual(cfg["requires"]["models"], ["openai/weak-y"])
            self.assertEqual(cfg["policy_model_grant"]["models"], ["openai/strong-x"])
            rule = cfg["rules"][0]
            self.assertEqual(rule["effect"]["policy_config"]["adapter"], "tau2")
            self.assertFalse(rule["effect"]["policy_config"]["hold_final_answer"])
            self.assertEqual(rule["match"]["policy_config"]["adapter"], "tau2")
            self.assertFalse(rule["match"]["policy_config"]["hold_final_answer"])
            self.assertEqual(rule["match"]["policy_config"]["verifier_model"], "openai/strong-x")

            # EEC policies auto-detect uses_eec=True
            for pol in ("spec_actions_ascout", "specagent_tau2_ascout"):
                _, _, eec_flag = stage_policy(pol, root / pol, model="m/s", spec_model="m/w")
                self.assertTrue(eec_flag, pol)

            # Non-EEC baseline auto-detects uses_eec=False
            _, _, serial_eec = stage_policy("serial-baseline", root / "serial")
            self.assertFalse(serial_eec)

        # Repo file untouched
        self.assertEqual(
            (REPO_ROOT / "assets/policy/specagent/policy.yaml").read_text(encoding="utf-8"),
            orig_specagent,
        )

    def test_prepare_workspace_and_extract_ascout_metrics(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            ws = Path(tmp) / "ws"
            global_ext = Path(tmp) / "pi-agent" / "extensions"
            prompt_file = prepare_task_workspace(
                ws, "airline", "http://127.0.0.1:9999", extension_dir=global_ext
            )
            self.assertTrue(prompt_file.is_file())
            self.assertFalse((ws / ".pi/extensions/tau2-tools.ts").exists())
            self.assertTrue((global_ext / "tau2-tools.ts").is_file())
            self.assertTrue((global_ext / "tau2-tools-manifest.json").is_file())
            self.assertTrue((ws / "AGENTS.md").is_file())
            manifest = json.loads((global_ext / "tau2-tools-manifest.json").read_text(encoding="utf-8"))
            self.assertEqual(manifest["domain"], "airline")
            self.assertEqual(len(manifest["tools"]), 14)

            events_file = Path(tmp) / "events.jsonl"
            events = [
                {"message": "branch_created", "branch_id": "cand-1", "timestamp_ms": 1000},
                {"message": "action_started", "branch_id": "authority", "action_id": "m1", "action_kind": "model_inference", "timestamp_ms": 1000},
                {"message": "action_finished", "branch_id": "authority", "action_id": "m1", "action_kind": "model_inference", "timestamp_ms": 1500, "usage": {"cost": {"total": 0.012}}},
                {"message": "action_started", "branch_id": "cand-1", "action_id": "t1", "action_kind": "tool_execution", "timestamp_ms": 1200},
                {"message": "action_finished", "branch_id": "cand-1", "action_id": "t1", "action_kind": "tool_execution", "timestamp_ms": 1400, "evidence": {"simulated": True}},
                {"message": "settlement", "timestamp_ms": 1600, "answers": [["final_disposition", [{"intent": {"Promote": {}}}]]]},
                {"message": "branch_promoted", "branch_id": "cand-1", "timestamp_ms": 1650},
                {"message": "branch_discarded", "branch_id": "cand-2", "timestamp_ms": 1700},
                {"message": "policy_error", "timestamp_ms": 1750, "error": "sample"},
            ]
            events_file.write_text("\n".join(json.dumps(e) for e in events) + "\n", encoding="utf-8")
            metrics = extract_ascout_metrics(events_file)
            self.assertEqual(metrics["authority_model_calls"], 1)
            self.assertEqual(metrics["authority_model_seconds"], 0.5)
            self.assertEqual(metrics["candidate_starts"], 1)
            self.assertAlmostEqual(metrics["cost_usd"], 0.012)
            self.assertEqual(metrics["settlements"].get("Promote"), 1)
            self.assertEqual(metrics["eec"]["simulated_tools"], 1)
            self.assertEqual(metrics["eec"]["commit_events"], 1)
            self.assertEqual(metrics["eec"]["discard_events"], 1)
            self.assertEqual(metrics["policy_errors"], 1)

            prompt = build_user_simulator_prompt({"user_scenario": {"instructions": {"reason_for_call": "Cancel flight"}}})
            self.assertIn("Cancel flight", prompt)
            self.assertIn("###STOP###", prompt)

    def test_resolve_pi_user_model_and_openai_anthropic_simulators(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            pi_dir = Path(tmp)
            (pi_dir / "models-store.json").write_text(
                json.dumps(
                    {
                        "zai-coding-cn": {
                            "models": [
                                {
                                    "id": "glm-5.3-flash",
                                    "api": "openai-completions",
                                    "baseUrl": "https://example.invalid/paas/v4",
                                    "reasoning": True,
                                    "compat": {"thinkingFormat": "zai"},
                                }
                            ]
                        }
                    }
                ),
                encoding="utf-8",
            )
            (pi_dir / "models.json").write_text(
                json.dumps(
                    {
                        "providers": {
                            "anthropic-custom": {
                                "baseUrl": "https://anthropic.invalid",
                                "api": "anthropic-messages",
                                "models": [{"id": "claude-test"}],
                            }
                        }
                    }
                ),
                encoding="utf-8",
            )
            (pi_dir / "auth.json").write_text(
                json.dumps(
                    {
                        "zai-coding-cn": {"type": "api_key", "key": "synthetic-zai-token"},
                        "anthropic-custom": {"type": "api_key", "key": "synthetic-anth-token"},
                    }
                ),
                encoding="utf-8",
            )

            zai = resolve_pi_user_model("zai-coding-cn/glm-5.3-flash", agent_dir=pi_dir)
            self.assertEqual(zai["model"], "glm-5.3-flash")
            self.assertEqual(zai["api"], "openai-completions")
            self.assertEqual(zai["base_url"], "https://example.invalid/paas/v4")
            self.assertEqual(zai["api_key"], "synthetic-zai-token")
            self.assertTrue(zai["reasoning"])
            self.assertEqual(zai["thinking_format"], "zai")

            anth = resolve_pi_user_model("anthropic-custom/claude-test", agent_dir=pi_dir)
            self.assertEqual(anth["api"], "anthropic-messages")
            self.assertEqual(anth["api_key"], "synthetic-anth-token")

        # Exercise OpenAI (with ZAI thinking disabled) & Anthropic paths against local mock HTTP server
        seen: list[tuple[str, dict, dict]] = []

        class MockLlmHandler(BaseHTTPRequestHandler):
            def log_message(self, format: str, *args: object) -> None:  # noqa: A002
                return

            def do_POST(self) -> None:  # noqa: N802
                length = int(self.headers.get("Content-Length") or 0)
                body = json.loads(self.rfile.read(length).decode("utf-8"))
                seen.append((self.path, {k.lower(): v for k, v in self.headers.items()}, body))
                if self.path == "/chat/completions":
                    resp = {"choices": [{"message": {"content": "Please cancel my booking."}}]}
                else:
                    resp = {"content": [{"type": "text", "text": "Thanks! ###STOP###"}]}
                raw = json.dumps(resp).encode("utf-8")
                self.send_response(HTTPStatus.OK)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(raw)))
                self.end_headers()
                self.wfile.write(raw)

        srv = ThreadingHTTPServer(("127.0.0.1", 0), MockLlmHandler)
        url = f"http://127.0.0.1:{srv.server_address[1]}"
        t = threading.Thread(target=srv.serve_forever, daemon=True)
        t.start()
        try:
            oai_sim = OpenAIUserSimulator(
                base_url=url,
                model="glm-5.3-flash",
                api_key="synthetic-key",
                api="openai-completions",
                system_prompt="sys",
                disable_thinking=True,
                thinking_format="zai",
            )
            self.assertEqual(oai_sim.next_message(None), "Please cancel my booking.")
            self.assertEqual(seen[-1][0], "/chat/completions")
            self.assertEqual(seen[-1][2].get("thinking"), {"type": "disabled"})

            anth_sim = OpenAIUserSimulator(
                base_url=url,
                model="claude-test",
                api_key="synthetic-anth",
                api="anthropic-messages",
                system_prompt="sys",
            )
            self.assertEqual(anth_sim.next_message("All done!"), "Thanks! ###STOP###")
            self.assertEqual(seen[-1][0], "/v1/messages")
            self.assertEqual(seen[-1][1].get("x-api-key"), "synthetic-anth")
        finally:
            srv.shutdown()
            srv.server_close()
            t.join(timeout=5.0)

    def test_multiturn_orchestration_against_mock_control_plane_and_real_bridge(self) -> None:
        state = Tau2ToolState("airline", builtin_fixture_db("airline"))
        with Tau2HttpServer(state, host="127.0.0.1", port=0) as bridge:
            bridge_client = Tau2HttpClient(bridge.base_url)

            # Lightweight mock of AScout's `--web` HTTP API
            conv_messages: list[dict] = []
            seq = [1]

            class MockControlHandler(BaseHTTPRequestHandler):
                def log_message(self, format: str, *args: object) -> None:  # noqa: A002
                    return

                def _send(self, payload: dict) -> None:
                    data = json.dumps(payload).encode("utf-8")
                    self.send_response(HTTPStatus.OK)
                    self.send_header("Content-Type", "application/json")
                    self.send_header("Content-Length", str(len(data)))
                    self.end_headers()
                    self.wfile.write(data)

                def do_GET(self) -> None:  # noqa: N802
                    if self.path.endswith("/input-status"):
                        self._send({"ready": True, "sequence": seq[0], "error": None})
                    elif self.path.endswith("/state-event-set"):
                        self._send({"authority": "authority"})
                    elif self.path.endswith("/conversation"):
                        self._send({"messages": conv_messages})
                    else:
                        self.send_response(HTTPStatus.NOT_FOUND)
                        self.end_headers()

                def do_POST(self) -> None:  # noqa: N802
                    length = int(self.headers.get("Content-Length") or 0)
                    body = json.loads(self.rfile.read(length).decode("utf-8")) if length else {}
                    if self.path.endswith("/request") and body.get("action") == "prompt":
                        prompt_text = body["prompt"]
                        conv_messages.append({"role": "user", "content": prompt_text})
                        if "cancel" in prompt_text.lower():
                            bridge_client.call_tool("cancel_reservation", {"reservation_id": "RES001"})
                            conv_messages.append(
                                {
                                    "role": "assistant",
                                    "content": [{"type": "text", "text": "Reservation RES001 is now cancelled."}],
                                }
                            )
                        else:
                            conv_messages.append(
                                {
                                    "role": "assistant",
                                    "content": [{"type": "text", "text": "Sure, please confirm your reservation ID."}],
                                }
                            )
                        seq[0] += 1
                        self._send({"ok": True})
                    else:
                        self.send_response(HTTPStatus.NOT_FOUND)
                        self.end_headers()

            mock_server = ThreadingHTTPServer(("127.0.0.1", 0), MockControlHandler)
            mock_port = mock_server.server_address[1]
            t = threading.Thread(target=mock_server.serve_forever, daemon=True)
            t.start()
            try:
                from run_tau2_live import ScriptedUserSimulator

                sim = ScriptedUserSimulator(["Hi, I need help.", "Please cancel RES001.", "Thanks! ###STOP###"])
                result = run_multiturn_session(
                    mock_port,
                    "run-test-1",
                    user_sim=sim,
                    bridge_client=bridge_client,
                    max_turns=5,
                    turn_timeout=5.0,
                    poll_interval=0.02,
                )
                self.assertEqual(result["stop_reason"], "###STOP###")
                self.assertEqual(result["turns"], 3)
                self.assertEqual(len(result["assistant_messages"]), 2)
                self.assertIn("cancelled", result["assistant_messages"][-1])
                self.assertEqual(bridge_client.state()["mutating_call_count"], 1)
            finally:
                mock_server.shutdown()
                mock_server.server_close()
                t.join(timeout=5.0)

    def test_authority_promotion_conversation_and_real_eec_events_extraction(self) -> None:
        from run_tau2_live import _extract_assistant_texts, _resolve_authority_branch

        # Promoted branch returns parent messages under `inherited` and new messages under `messages`
        conv = {
            "inherited": [
                {"role": "user", "content": [{"type": "text", "text": "Hi"}]},
                {"role": "assistant", "content": [{"type": "text", "text": "Turn 1 reply"}]},
            ],
            "messages": [
                {"role": "user", "content": [{"type": "text", "text": "Next"}]},
                {"role": "assistant", "content": [{"type": "text", "text": "Turn 2 reply"}]},
            ],
        }
        self.assertEqual(_extract_assistant_texts(conv), ["Turn 1 reply", "Turn 2 reply"])

        # Real /state-event-set emits `events` with `event == "authority_changed"`
        class MockStateHandler(BaseHTTPRequestHandler):
            def log_message(self, format: str, *args: object) -> None:  # noqa: A002
                return

            def do_GET(self) -> None:  # noqa: N802
                body = json.dumps(
                    {
                        "sequence": 42,
                        "events": [
                            {"event": "authority_changed", "branch_id": "authority", "previous_authority": None},
                            {"event": "authority_changed", "branch_id": "candidate-5", "previous_authority": "authority"},
                        ],
                    }
                ).encode("utf-8")
                self.send_response(HTTPStatus.OK)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

        srv = ThreadingHTTPServer(("127.0.0.1", 0), MockStateHandler)
        t = threading.Thread(target=srv.serve_forever, daemon=True)
        t.start()
        try:
            self.assertEqual(_resolve_authority_branch(srv.server_address[1], "run-x"), "candidate-5")
        finally:
            srv.shutdown()
            srv.server_close()
            t.join(timeout=5.0)

        # Real events.jsonl records policy_model_usage, top-level disposition, and EEC replay/finished
        with tempfile.TemporaryDirectory() as tmp:
            ev_path = Path(tmp) / "events.jsonl"
            rows = [
                {"message": "observation", "observation": {"event": "authority_changed", "branch_id": "candidate-5", "timestamp_ms": 1000}},
                {"message": "policy_model_usage", "duration_ms": 2500, "usage": {"cost": {"total": 0.01}}},
                {"branch_id": "candidate-2", "disposition": "Discard", "verdict": "incompatible", "accepted": False},
                {"branch_id": "candidate-5", "disposition": "Promote", "verdict": "compatible", "accepted": True},
                {"message": "runtime_event", "event": {"payload": {"result": {"output": {"stdout": json.dumps({"phase": "replay", "op_id": "op-1", "tool": "update_reservation_flights"})}}}}},
                {"message": "runtime_event", "event": {"payload": {"result": {"output": {"stdout": json.dumps({"phase": "finished", "report": {"committed_ops": ["op-1", "op-2"], "failed_op": None, "error": None}})}}}}},
            ]
            ev_path.write_text("\n".join(json.dumps(r) for r in rows) + "\n", encoding="utf-8")
            m = extract_ascout_metrics(ev_path)
            self.assertEqual(m["verifier_calls"], 1)
            self.assertAlmostEqual(m["verifier_seconds"], 2.5)
            self.assertEqual(m["settlements"], {"Discard": 1, "Promote": 1})
            self.assertEqual(m["eec"]["replay_effects"], 1)
            self.assertEqual(m["eec"]["commit_events"], 1)
            self.assertEqual(m["eec"]["committed_ops"], 2)
            self.assertAlmostEqual(m["cost_usd"], 0.01)


class TestPiExtensionLoadAndExecution(unittest.TestCase):
    def test_tau2_tools_ts_registers_tools_hides_coding_tools_and_invokes_bridge(self) -> None:
        node = shutil.which("node")
        self.assertIsNotNone(node, "node is required to validate tau2-tools.ts")

        state = Tau2ToolState("airline", builtin_fixture_db("airline"))
        with Tau2HttpServer(state, host="127.0.0.1", port=0) as server:
            with tempfile.TemporaryDirectory() as tmp:
                ws = Path(tmp) / "ws"
                prepare_task_workspace(ws, "airline", server.base_url)
                ext_path = (ws / ".pi/extensions/tau2-tools.ts").resolve()
                harness = """
import ext from %s;
const tools = new Map();
const handlers = new Map();
let activeTools = ["read", "bash", "edit", "write"];
const api = {
  registerTool(t) { tools.set(t.name, t); },
  setActiveTools(names) { activeTools = [...names]; },
  on(ev, fn) { handlers.set(ev, fn); },
};
ext(api);
await handlers.get("session_start")?.();
const before = handlers.get("before_agent_start")?.();
const okRes = await tools.get("get_reservation_details").execute("c1", { reservation_id: "RES001" });
const errRes = await tools.get("cancel_reservation").execute("c2", { reservation_id: "MISSING" });
console.log(JSON.stringify({
  toolCount: tools.size,
  activeTools,
  hasSystemPrompt: typeof before?.systemPrompt === "string" && before.systemPrompt.includes("<policy>"),
  okIsError: okRes.isError,
  okHasRes: okRes.content[0].text.includes("RES001"),
  errIsError: errRes.isError,
  errText: errRes.content[0].text,
}));
""" % json.dumps(ext_path.as_uri())

                proc = subprocess.run(
                    [node, "--input-type=module", "-e", harness],
                    capture_output=True,
                    text=True,
                    check=False,
                    timeout=15,
                )
                self.assertEqual(proc.returncode, 0, f"stderr={proc.stderr}\nstdout={proc.stdout}")
                out = json.loads(proc.stdout.strip())
                self.assertEqual(out["toolCount"], 14)
                self.assertEqual(len(out["activeTools"]), 14)
                for coding_tool in ("read", "bash", "edit", "write"):
                    self.assertNotIn(coding_tool, out["activeTools"])
                self.assertTrue(out["hasSystemPrompt"])
                self.assertFalse(out["okIsError"])
                self.assertTrue(out["okHasRes"])
                self.assertTrue(out["errIsError"])
                self.assertIn("Error:", out["errText"])


if __name__ == "__main__":
    unittest.main()
