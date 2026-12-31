#!/usr/bin/env python3
"""Multi-turn live evaluation orchestrator for τ²-Bench (Airline & Retail) on AScout.

Compares Serial, SpecAgent-Vanilla, Speculative Actions, SpecAgent+AScout (EEC),
and Speculative Actions+AScout (EEC) locally over AScout's `--web` HTTP API with
zero Cloud Hypervisor VMs required.
"""
from __future__ import annotations

import argparse
from collections import Counter
import http.client
import json
import os
from pathlib import Path
import shutil
import socket
import subprocess
import sys
import tempfile
import time
from typing import Any, Callable
import urllib.error
import urllib.request

import yaml

_THIS_DIR = Path(__file__).resolve().parent
REPO_ROOT = _THIS_DIR.parents[1]
if str(_THIS_DIR) not in sys.path:
    sys.path.insert(0, str(_THIS_DIR))

from run_tau2 import (  # noqa: E402
    evaluate_task,
    render_runtime_toml,
    select_external_bound_tasks,
)
from tau2_domain import (  # noqa: E402
    DOMAINS,
    extract_initialization_actions,
    load_domain_db,
    load_domain_splits,
    load_domain_tasks,
    resolve_domain_data_dir,
    tool_definitions,
)
from tau2_server import Tau2HttpClient  # noqa: E402

DEFAULT_TAU2_ROOT = Path.home() / ".cache" / "ascout" / "tau2-bench"
PI_EXTENSION_SOURCE = _THIS_DIR / "pi-extension" / "tau2-tools.ts"
STOP_TOKENS = ("###STOP###", "###TRANSFER###", "###OUT-OF-SCOPE###")
_DEFAULT_USER_GUIDELINES = """# User Simulation Guidelines
You are playing the role of a customer contacting a customer service representative.
Your goal is to simulate realistic customer interactions while following specific scenario instructions.
- Generate one message at a time, maintaining natural conversation flow.
- Strictly follow the scenario instructions you have received. Never invent information not provided.
- Disclose information progressively when asked.
- When the goal is satisfied, output '###STOP###'.
- If transferred to a human agent, output '###TRANSFER###'.
- If the scenario lacks information to continue, output '###OUT-OF-SCOPE###'.
"""

_AGENT_SYSTEM_TEMPLATE = """You are a customer service agent that helps the user according to the <policy> provided below.
In each turn you can either:
- Send a message to the user.
- Make one or more domain tool calls.
Do not make up information that is not provided by the user or returned by the tools.
Use only the domain customer-service tools available to you.

<policy>
{domain_policy}
</policy>
"""


def _free_port() -> int:
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return int(sock.getsockname()[1])


def http_json(port: int, path: str, payload: dict[str, Any] | None = None, *, timeout: float = 15.0) -> Any:
    client = http.client.HTTPConnection("127.0.0.1", port, timeout=timeout)
    try:
        headers = {"Origin": f"http://127.0.0.1:{port}", "Content-Type": "application/json"}
        body = None if payload is None else json.dumps(payload)
        client.request("GET" if payload is None else "POST", path, body, headers)
        resp = client.getresponse()
        raw = resp.read().decode("utf-8", errors="replace")
        if not 200 <= resp.status < 300:
            raise RuntimeError(f"{path}: HTTP {resp.status}: {raw}")
        return json.loads(raw) if raw.strip() else {}
    finally:
        client.close()


def _wait_for(
    process: subprocess.Popen[Any] | None,
    seconds: float,
    description: str,
    probe: Callable[[], Any],
    *,
    poll_interval: float = 0.2,
) -> Any:
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        result = probe()
        if result is not None:
            return result
        if process is not None and process.poll() is not None:
            raise RuntimeError(f"process exited {process.returncode} while waiting for {description}")
        time.sleep(poll_interval)
    raise TimeoutError(f"timed out after {seconds}s waiting for {description}")


def resolve_policy_source(policy_spec: str) -> tuple[str, Path, str]:
    """Resolve a built-in policy name (`group` or `group/variant`) or path to `(policy_name, policy_dir, yaml_name)`."""
    candidate = Path(policy_spec)
    if candidate.is_file():
        parent = candidate.parent.resolve()
        name = parent.name if candidate.name == "policy.yaml" else f"{parent.name}/{candidate.stem}"
        return name, parent, candidate.name
    if candidate.is_dir() and (candidate / "policy.yaml").is_file():
        return candidate.name, candidate.resolve(), "policy.yaml"
    builtin = REPO_ROOT / "assets" / "policy" / policy_spec
    if (builtin / "policy.yaml").is_file():
        return policy_spec, builtin.resolve(), "policy.yaml"
    if "/" in policy_spec:
        group, variant = policy_spec.split("/", 1)
        variant_file = REPO_ROOT / "assets" / "policy" / group / f"{variant}.yaml"
        if variant_file.is_file():
            return f"{group}/{variant}", variant_file.parent.resolve(), variant_file.name
    raise FileNotFoundError(f"Policy not found: {policy_spec!r}")


def policy_uses_eec(policy_name: str, policy_dir: Path, yaml_name: str = "policy.yaml") -> bool:
    """Detect whether the selected policy variant relies on AScout EEC `effect: simulate`."""
    if policy_name.endswith("_ascout") or policy_name.endswith("/ascout"):
        return True
    yaml_path = policy_dir / yaml_name
    files_to_scan: list[Path] = [yaml_path]
    if yaml_path.is_file():
        try:
            loaded = yaml.safe_load(yaml_path.read_text(encoding="utf-8"))
        except Exception:  # noqa: BLE001
            loaded = None
        if isinstance(loaded, dict):
            for entry in loaded.get("files") or ():
                if isinstance(entry, str):
                    files_to_scan.append(policy_dir / entry)
    for path in files_to_scan:
        if path.is_file():
            text = path.read_text(encoding="utf-8", errors="replace")
            if "Effect.simulate" in text or "simulate_tools:" in text or "simulatable_tools:" in text:
                return True
    return False


def stage_policy(
    policy_spec: str,
    staging_root: Path,
    *,
    model: str | None = None,
    spec_model: str | None = None,
) -> tuple[str, Path, bool]:
    """Copy a policy family into an isolated staging directory and rewrite model/tau2 settings."""
    policy_name, source_dir, yaml_name = resolve_policy_source(policy_spec)
    group_name = policy_name.split("/", 1)[0]
    staged_dir = staging_root / group_name
    if staged_dir.exists():
        shutil.rmtree(staged_dir)
    shutil.copytree(source_dir, staged_dir, ignore=shutil.ignore_patterns("__pycache__", ".state"))
    policy_file = staged_dir / yaml_name
    data = yaml.safe_load(policy_file.read_text(encoding="utf-8"))

    def _rewrite_models(value: Any) -> Any:
        if isinstance(value, dict):
            return {k: _rewrite_models(v) for k, v in value.items()}
        if isinstance(value, list):
            return [_rewrite_models(item) for item in value]
        if value == "deepseek/deepseek-flash" and spec_model:
            return spec_model
        if value == "zai-coding-cn/glm-5.4" and model:
            return model
        return value

    data = _rewrite_models(data)

    # When running vanilla `specagent` on τ²-Bench, configure adapter=tau2 and
    # hold_final_answer=false without mutating repo policy files.
    if policy_name == "specagent" and isinstance(data, dict):
        for rule in data.get("rules") or ():
            if not isinstance(rule, dict):
                continue
            predict = rule.get("predict")
            if isinstance(predict, dict) and isinstance(predict.get("draft"), dict):
                predict["draft"]["candidate_guidance"] = (
                    "Advance the τ²-Bench Airline/Retail customer request normally using the available domain tools. "
                    "Read-only queries execute speculatively; any state-changing action will be intercepted for Strong review automatically."
                )
            for section in ("effect", "match"):
                block = rule.get(section)
                if isinstance(block, dict) and isinstance(block.get("policy_config"), dict):
                    block["policy_config"]["adapter"] = "tau2"
                    block["policy_config"]["hold_final_answer"] = False
                    ro = list(block["policy_config"].get("readonly_tools") or [])
                    if "calculate" not in ro:
                        ro.append("calculate")
                        block["policy_config"]["readonly_tools"] = ro
                    # Ensure coding fs writes cannot escape during tau2 runs.
                    if section == "effect":
                        block.setdefault("fs_write", "deny")

    policy_file.write_text(yaml.safe_dump(data, sort_keys=False), encoding="utf-8")
    uses_eec = policy_uses_eec(policy_name, staged_dir, yaml_name)
    return policy_name, staging_root, uses_eec


def load_domain_policy_md(domain: str, tau2_root: Path | None) -> str:
    data_dir = resolve_domain_data_dir(domain, tau2_root)
    if data_dir is not None and (data_dir / "policy.md").is_file():
        return (data_dir / "policy.md").read_text(encoding="utf-8").strip()
    return f"Follow all {domain} customer-service rules accurately and verify user identity before changes."


def prepare_task_workspace(
    workspace: Path,
    domain: str,
    server_url: str,
    *,
    tau2_root: Path | None = None,
    extension_dir: Path | None = None,
) -> Path:
    """Create an isolated workspace and stage `tau2-tools.ts` + domain policy.

    Stages the extension into a single directory (`extension_dir` if provided,
    otherwise `workspace/.pi/extensions`) so Pi loads it once without duplicate
    tool-registration conflicts.
    """
    workspace.mkdir(parents=True, exist_ok=True)
    ext_dir = extension_dir if extension_dir is not None else (workspace / ".pi" / "extensions")
    ext_dir.mkdir(parents=True, exist_ok=True)

    domain_policy = load_domain_policy_md(domain, tau2_root)
    system_prompt = _AGENT_SYSTEM_TEMPLATE.format(domain_policy=domain_policy)
    tools = tool_definitions(domain)

    shutil.copy2(PI_EXTENSION_SOURCE, ext_dir / "tau2-tools.ts")
    prompt_file = ext_dir / "tau2-system-prompt.md"
    prompt_file.write_text(system_prompt, encoding="utf-8")
    manifest = {
        "serverUrl": server_url,
        "domain": domain,
        "systemPromptFile": str(prompt_file.resolve()),
        "tools": tools,
    }
    (ext_dir / "tau2-tools-manifest.json").write_text(
        json.dumps(manifest, indent=2), encoding="utf-8"
    )

    (workspace / "AGENTS.md").write_text(system_prompt + "\n", encoding="utf-8")
    return prompt_file


def _format_user_scenario(task: dict[str, Any]) -> str:
    scenario = task.get("user_scenario")
    if isinstance(scenario, str):
        return scenario
    if not isinstance(scenario, dict):
        return json.dumps(task.get("description") or {})
    parts: list[str] = []
    persona = scenario.get("persona")
    if persona:
        parts.append(f"Persona: {persona}")
    instructions = scenario.get("instructions")
    if isinstance(instructions, str):
        parts.append(instructions)
    elif isinstance(instructions, dict):
        for key in (
            "domain",
            "reason_for_call",
            "known_info",
            "unknown_info",
            "task_instructions",
        ):
            val = instructions.get(key)
            if val:
                parts.append(f"{key}: {val}")
    return "\n".join(parts) if parts else json.dumps(scenario)


def build_user_simulator_prompt(task: dict[str, Any], *, tau2_root: Path | None = None) -> str:
    guidelines = _DEFAULT_USER_GUIDELINES
    if tau2_root is not None:
        gpath = tau2_root / "data" / "tau2" / "user_simulator" / "simulation_guidelines.md"
        if gpath.is_file():
            guidelines = gpath.read_text(encoding="utf-8").strip()
    scenario_text = _format_user_scenario(task)
    return f"{guidelines}\n\n<scenario>\n{scenario_text}\n</scenario>"


def has_stop_token(text: str) -> str | None:
    for token in STOP_TOKENS:
        if token in text:
            return token
    return None


class ScriptedUserSimulator:
    """Deterministic zero-LLM customer simulator for offline/CI integration tests."""

    def __init__(self, turns: list[str]) -> None:
        self._turns = list(turns)
        self._idx = 0

    def next_message(self, assistant_reply: str | None) -> str:
        if self._idx >= len(self._turns):
            return "###STOP###"
        msg = self._turns[self._idx]
        self._idx += 1
        return msg


def resolve_pi_user_model(
    model_spec: str,
    *,
    agent_dir: Path | None = None,
    base_url_override: str | None = None,
    api_key_override: str | None = None,
    api_override: str | None = None,
) -> dict[str, Any]:
    """Resolve provider base_url, api type, compat flags, and api_key from ~/.pi/agent/.

    Never logs or returns secrets in exception messages.
    """
    if agent_dir is not None:
        pi_dir = agent_dir
    elif os.environ.get("PI_CODING_AGENT_DIR"):
        pi_dir = Path(os.environ["PI_CODING_AGENT_DIR"])
    else:
        pi_dir = Path.home() / ".pi" / "agent"
    if "/" in model_spec:
        provider, model_id = model_spec.split("/", 1)
    else:
        provider, model_id = "", model_spec

    base_url = base_url_override
    api = api_override
    api_key = api_key_override
    reasoning = False
    thinking_format: str | None = None

    def _inspect_model_entry(entry: dict[str, Any], prov_defaults: dict[str, Any]) -> None:
        nonlocal base_url, api, api_key, reasoning, thinking_format
        if not base_url:
            base_url = entry.get("baseUrl") or prov_defaults.get("baseUrl")
        if not api:
            api = entry.get("api") or prov_defaults.get("api")
        if not api_key and prov_defaults.get("apiKey"):
            raw_key = str(prov_defaults["apiKey"])
            api_key = os.environ.get(raw_key[1:], raw_key) if raw_key.startswith("$") else raw_key
        if entry.get("reasoning") is True:
            reasoning = True
        compat = entry.get("compat")
        if isinstance(compat, dict) and compat.get("thinkingFormat"):
            thinking_format = str(compat["thinkingFormat"])

    # 1. Check models.json (user overrides) then models-store.json (Pi synced catalog)
    for fname in ("models.json", "models-store.json"):
        path = pi_dir / fname
        if not path.is_file():
            continue
        try:
            raw = json.loads(path.read_text(encoding="utf-8"))
        except (OSError, json.JSONDecodeError):
            continue
        if not isinstance(raw, dict):
            continue
        providers_map = raw.get("providers") if isinstance(raw.get("providers"), dict) else raw
        prov_cfg = providers_map.get(provider) if provider else None
        if not isinstance(prov_cfg, dict):
            continue
        models = prov_cfg.get("models")
        if isinstance(models, list):
            for item in models:
                if isinstance(item, dict) and str(item.get("id")) == model_id:
                    _inspect_model_entry(item, prov_cfg)
                    break
        elif isinstance(models, dict) and model_id in models and isinstance(models[model_id], dict):
            _inspect_model_entry(models[model_id], prov_cfg)
        # Apply provider-level defaults even if model wasn't listed explicitly
        if not base_url and prov_cfg.get("baseUrl"):
            base_url = str(prov_cfg["baseUrl"])
        if not api and prov_cfg.get("api"):
            api = str(prov_cfg["api"])
        if not api_key and prov_cfg.get("apiKey"):
            raw_key = str(prov_cfg["apiKey"])
            api_key = os.environ.get(raw_key[1:], raw_key) if raw_key.startswith("$") else raw_key

    # 2. Check auth.json for provider API key
    if not api_key and provider:
        auth_path = pi_dir / "auth.json"
        if auth_path.is_file():
            try:
                auth_data = json.loads(auth_path.read_text(encoding="utf-8"))
            except (OSError, json.JSONDecodeError):
                auth_data = {}
            if isinstance(auth_data, dict) and provider in auth_data:
                entry = auth_data[provider]
                if isinstance(entry, str) and entry:
                    api_key = entry
                elif isinstance(entry, dict):
                    for key_field in ("key", "apiKey", "token", "access_token"):
                        val = entry.get(key_field)
                        if isinstance(val, str) and val:
                            api_key = val
                            break

    if not base_url:
        raise RuntimeError(
            f"Could not resolve base_url for user model {model_spec!r} from {pi_dir}; "
            "pass --user-base-url or configure ~/.pi/agent/models*.json."
        )
    return {
        "provider": provider,
        "model": model_id,
        "base_url": str(base_url).rstrip("/"),
        "api": str(api or "openai-completions"),
        "api_key": str(api_key or "EMPTY"),
        "reasoning": reasoning,
        "thinking_format": thinking_format,
    }


class OpenAIUserSimulator:
    """OpenAI-completions & Anthropic-messages LLM customer simulator for τ²-Bench."""

    def __init__(
        self,
        *,
        base_url: str,
        model: str,
        api_key: str,
        system_prompt: str,
        api: str = "openai-completions",
        temperature: float = 0.7,
        timeout: float = 60.0,
        disable_thinking: bool = True,
        thinking_format: str | None = None,
        max_tokens: int = 512,
    ) -> None:
        self.base_url = base_url.rstrip("/")
        self.model = model
        self.api_key = api_key
        self.api = api
        self.system_prompt = system_prompt
        self.temperature = temperature
        self.timeout = timeout
        self.disable_thinking = disable_thinking
        self.thinking_format = thinking_format
        self.max_tokens = max_tokens
        self.messages: list[dict[str, str]] = [
            {"role": "system", "content": system_prompt},
            {"role": "user", "content": "Hi! How can I help you today?"},
        ]

    def _call_openai(self) -> str:
        payload: dict[str, Any] = {
            "model": self.model,
            "messages": self.messages,
            "temperature": self.temperature,
            "max_tokens": self.max_tokens,
        }
        if self.disable_thinking:
            if self.thinking_format == "zai":
                payload["thinking"] = {"type": "disabled"}
            elif self.thinking_format == "qwen":
                payload["chat_template_kwargs"] = {"enable_thinking": False}
        req = urllib.request.Request(
            f"{self.base_url}/chat/completions",
            data=json.dumps(payload).encode("utf-8"),
            headers={
                "Content-Type": "application/json",
                "Authorization": f"Bearer {self.api_key}",
            },
            method="POST",
        )
        with urllib.request.urlopen(req, timeout=self.timeout) as resp:
            data = json.loads(resp.read().decode("utf-8"))
        msg = data["choices"][0]["message"]
        content = str(msg.get("content") or "").strip()
        if not content and msg.get("reasoning_content"):
            # Fallback if a reasoning endpoint ignored thinking disable
            content = str(msg["reasoning_content"]).strip().splitlines()[-1].strip()
        return content

    def _call_anthropic(self) -> str:
        url = self.base_url if self.base_url.endswith("/messages") else (
            f"{self.base_url}/messages" if self.base_url.endswith("/v1") else f"{self.base_url}/v1/messages"
        )
        non_system = [m for m in self.messages if m["role"] != "system"]
        payload: dict[str, Any] = {
            "model": self.model,
            "system": self.system_prompt,
            "messages": non_system,
            "temperature": self.temperature,
            "max_tokens": self.max_tokens,
        }
        req = urllib.request.Request(
            url,
            data=json.dumps(payload).encode("utf-8"),
            headers={
                "Content-Type": "application/json",
                "x-api-key": self.api_key,
                "anthropic-version": "2023-06-01",
            },
            method="POST",
        )
        with urllib.request.urlopen(req, timeout=self.timeout) as resp:
            data = json.loads(resp.read().decode("utf-8"))
        blocks = data.get("content") or []
        parts = [str(b.get("text", "")).strip() for b in blocks if isinstance(b, dict) and b.get("type") == "text"]
        return "\n".join(p for p in parts if p).strip()

    def next_message(self, assistant_reply: str | None) -> str:
        if assistant_reply is not None:
            self.messages.append({"role": "user", "content": assistant_reply})
        text = self._call_anthropic() if self.api == "anthropic-messages" else self._call_openai()
        if not text:
            text = "Could you please help me with my request?"
        self.messages.append({"role": "assistant", "content": text})
        return text


def _extract_assistant_texts(conversation: Any) -> list[str]:
    """Extract ordered assistant text messages from AScout's `/conversation` payload.

    Combines `inherited` (parent lineage messages before promotion) and `messages`
    (messages on the active authority branch) so assistant history stays monotonic
    across branch promotions.
    """
    if isinstance(conversation, dict):
        inherited = conversation.get("inherited")
        own = (
            conversation.get("messages")
            or conversation.get("entries")
            or conversation.get("conversation")
            or []
        )
        entries = [*(inherited if isinstance(inherited, list) else []), *(own if isinstance(own, list) else [])]
    elif isinstance(conversation, list):
        entries = conversation
    else:
        entries = []

    texts: list[str] = []
    for entry in entries:
        if not isinstance(entry, dict):
            continue
        msg = entry.get("message") if isinstance(entry.get("message"), dict) else entry
        if msg.get("role") != "assistant":
            continue
        content = msg.get("content")
        if isinstance(content, str) and content.strip():
            texts.append(content.strip())
        elif isinstance(content, list):
            parts = [
                str(block.get("text", "")).strip()
                for block in content
                if isinstance(block, dict) and block.get("type") == "text" and block.get("text")
            ]
            joined = "\n".join(parts).strip()
            if joined:
                texts.append(joined)
    return texts


def extract_ascout_metrics(events_path: Path) -> dict[str, Any]:
    """Extract timing, cost, verifier, settlement, EEC, and policy_error metrics from `events.jsonl`."""
    settlements: Counter[str] = Counter()
    policy_errors = 0
    authority = "authority"
    authority_model_calls = 0
    authority_tool_calls = 0
    authority_model_ms = 0
    authority_tool_ms = 0
    verifier_calls = 0
    verifier_ms = 0
    candidate_starts = 0
    simulated_tools = 0
    eec_commits = 0
    eec_committed_ops = 0
    eec_replay_effects = 0
    eec_discards = 0
    cost_usd = 0.0
    starts: dict[tuple[str, str], tuple[str, int]] = {}
    first_ts: int | None = None
    last_ts: int | None = None

    if events_path.is_file():
        for raw_line in events_path.read_text(encoding="utf-8", errors="replace").splitlines():
            if not raw_line.strip():
                continue
            try:
                ev = json.loads(raw_line)
            except json.JSONDecodeError:
                continue
            obs = ev.get("observation") if isinstance(ev.get("observation"), dict) else {}
            raw_msg = ev.get("message")
            msg = raw_msg or obs.get("event")
            branch = ev.get("branch_id") or obs.get("branch_id")
            ts = obs.get("timestamp_ms")
            if ts is None:
                ts = ev.get("timestamp_ms")
            if ts is None:
                ts = ev.get("t_ms")
            if isinstance(ts, (int, float)):
                ts_int = int(ts)
                first_ts = ts_int if first_ts is None else min(first_ts, ts_int)
                last_ts = ts_int if last_ts is None else max(last_ts, ts_int)

            if msg == "policy_error" or ev.get("policy_error") is not None:
                policy_errors += 1
            if raw_msg == "branch_created" and branch and branch != authority:
                candidate_starts += 1
            if (raw_msg == "branch_promoted" or obs.get("event") == "authority_changed") and branch:
                authority = str(branch)
            if raw_msg == "branch_discarded":
                eec_discards += 1

            if raw_msg == "policy_model_usage":
                verifier_calls += 1
                if isinstance(ev.get("duration_ms"), (int, float)):
                    verifier_ms += int(ev["duration_ms"])

            usage = (
                ev.get("usage") or (ev.get("result") or {}).get("usage")
                if isinstance(ev.get("result"), dict)
                else ev.get("usage")
            )
            if isinstance(usage, dict):
                c = usage.get("cost")
                if isinstance(c, dict) and isinstance(c.get("total"), (int, float)):
                    cost_usd += float(c["total"])
                elif isinstance(c, (int, float)):
                    cost_usd += float(c)

            action_id = ev.get("action_id")
            action_kind = ev.get("action_kind")
            if raw_msg == "action_started" and branch and action_id and isinstance(ts, (int, float)):
                starts[(str(branch), str(action_id))] = (str(action_kind or ""), int(ts))
            elif raw_msg == "action_finished" and branch and action_id:
                evidence = ev.get("evidence")
                if isinstance(evidence, dict) and evidence.get("simulated") is True:
                    simulated_tools += 1
                start_info = starts.pop((str(branch), str(action_id)), None)
                dur = max(0, int(ts) - start_info[1]) if (start_info and isinstance(ts, (int, float))) else 0
                kind = str(action_kind or (start_info[0] if start_info else ""))
                if branch == authority:
                    if kind == "model_inference":
                        authority_model_calls += 1
                        authority_model_ms += dur
                    elif kind == "tool_execution":
                        authority_tool_calls += 1
                        authority_tool_ms += dur

            if raw_msg in ("effect_committed", "effects_committed"):
                eec_commits += 1

            # Real EEC runtime_event CommitProgress payloads (replay / finished)
            if raw_msg == "runtime_event":
                stdout = (
                    ((ev.get("event") or {}).get("payload") or {})
                    .get("result", {})
                    .get("output", {})
                    .get("stdout")
                )
                if isinstance(stdout, str) and stdout.startswith("{"):
                    try:
                        progress = json.loads(stdout)
                    except json.JSONDecodeError:
                        progress = None
                    if isinstance(progress, dict):
                        phase = progress.get("phase")
                        if phase == "replay":
                            eec_replay_effects += 1
                        elif phase == "finished" and isinstance(progress.get("report"), dict):
                            ops = progress["report"].get("committed_ops")
                            if isinstance(ops, list) and ops:
                                eec_commits += 1
                                eec_committed_ops += len(ops)

            # Real control-plane settlement records (top-level line without `message`)
            if raw_msg is None and isinstance(ev.get("disposition"), str):
                disp = ev["disposition"]
                settlements[disp] += 1
                if disp == "Discard":
                    eec_discards += 1

            # Legacy/synthetic settlement trace entries
            answers = ev.get("answers") or obs.get("answers")
            if isinstance(answers, list):
                for item in answers:
                    if isinstance(item, list) and len(item) == 2 and item[0] == "final_disposition":
                        for row in item[1] or ():
                            intent_val = row.get("intent") if isinstance(row, dict) else None
                            op = next(iter(intent_val), None) if isinstance(intent_val, dict) else intent_val
                            if isinstance(op, str):
                                settlements[op] += 1
                                if op == "Promote":
                                    eec_commits += 1

    return {
        "events_wall_seconds": round((last_ts - first_ts) / 1000.0, 3)
        if (first_ts is not None and last_ts is not None)
        else None,
        "authority_model_calls": authority_model_calls,
        "authority_tool_calls": authority_tool_calls,
        "authority_model_seconds": round(authority_model_ms / 1000.0, 3),
        "authority_tool_seconds": round(authority_tool_ms / 1000.0, 3),
        "verifier_calls": verifier_calls,
        "verifier_seconds": round(verifier_ms / 1000.0, 3),
        "candidate_starts": candidate_starts,
        "cost_usd": round(cost_usd, 6),
        "settlements": dict(settlements),
        "eec": {
            "simulated_tools": simulated_tools,
            "commit_events": eec_commits,
            "committed_ops": eec_committed_ops,
            "replay_effects": eec_replay_effects,
            "discard_events": eec_discards,
        },
        "policy_errors": policy_errors,
    }


def _resolve_authority_branch(control_port: int, run_id: str, fallback: str = "authority") -> str:
    try:
        state = http_json(control_port, f"/api/runs/{run_id}/state-event-set")
        if isinstance(state, dict):
            events = state.get("events")
            if isinstance(events, list):
                for ev in reversed(events):
                    if isinstance(ev, dict) and ev.get("event") == "authority_changed":
                        bid = ev.get("branch_id")
                        if isinstance(bid, str) and bid:
                            return bid
            for key in ("authority_branch_id", "authority_branch", "authority"):
                val = state.get(key)
                if isinstance(val, str) and val:
                    return val
            tree = state.get("tree")
            if isinstance(tree, dict) and isinstance(tree.get("authority"), str):
                return tree["authority"]
    except (OSError, http.client.HTTPException, RuntimeError, ValueError):
        pass
    return fallback


def run_multiturn_session(
    control_port: int,
    run_id: str,
    *,
    user_sim: Any,
    bridge_client: Tau2HttpClient,
    max_turns: int = 20,
    turn_timeout: float = 180.0,
    process: subprocess.Popen[Any] | None = None,
    poll_interval: float = 0.2,
) -> dict[str, Any]:
    """Drive a multi-turn τ²-Bench conversation over AScout's `--web` HTTP API."""
    api = f"/api/runs/{run_id}"

    def _ready_status() -> dict[str, Any] | None:
        try:
            st = http_json(control_port, f"{api}/input-status")
        except (OSError, http.client.HTTPException, RuntimeError):
            return None
        if st.get("error"):
            raise RuntimeError(f"control plane error: {st['error']}")
        return st if st.get("ready") else None

    initial_status = _wait_for(
        process,
        min(90.0, turn_timeout),
        "authority readiness",
        _ready_status,
        poll_interval=poll_interval,
    )
    last_sequence = int(initial_status.get("sequence", 0))
    transcript: list[dict[str, str]] = []
    assistant_messages: list[str] = []
    seen_assistant_count = 0
    stop_reason = "max_turns"

    last_reply: str | None = None
    for turn in range(1, max_turns + 1):
        customer_msg = user_sim.next_message(last_reply)
        transcript.append({"role": "user", "content": customer_msg})
        token = has_stop_token(customer_msg)
        if token is not None:
            stop_reason = token
            break

        http_json(control_port, f"{api}/request", {"action": "prompt", "prompt": customer_msg})

        def _turn_done() -> dict[str, Any] | None:
            st = _ready_status()
            if st is None:
                return None
            if int(st.get("sequence", 0)) > last_sequence:
                return st
            # Also check if a new assistant message appeared even if sequence stayed equal
            auth = _resolve_authority_branch(control_port, run_id)
            try:
                conv = http_json(control_port, f"{api}/branches/{auth}/conversation")
            except (OSError, http.client.HTTPException, RuntimeError):
                return None
            if len(_extract_assistant_texts(conv)) > seen_assistant_count:
                return st
            return None

        done_status = _wait_for(
            process,
            turn_timeout,
            f"turn {turn} completion",
            _turn_done,
            poll_interval=poll_interval,
        )
        last_sequence = int(done_status.get("sequence", last_sequence))

        auth_branch = _resolve_authority_branch(control_port, run_id)
        conv = http_json(control_port, f"{api}/branches/{auth_branch}/conversation")
        all_replies = _extract_assistant_texts(conv)
        new_replies = all_replies[seen_assistant_count:]
        seen_assistant_count = len(all_replies)
        reply_text = "\n\n".join(new_replies).strip()
        assistant_messages.extend(new_replies)
        transcript.append({"role": "assistant", "content": reply_text})
        last_reply = reply_text

        # Stop immediately if the agent called `transfer_to_human_agents` on the authority bridge.
        bridge_state = bridge_client.state()
        if any(
            c.get("tool") == "transfer_to_human_agents" and c.get("ok")
            for c in (bridge_state.get("calls") or ())
        ):
            stop_reason = "transfer_to_human_agents"
            break

    return {
        "turns": sum(1 for m in transcript if m["role"] == "user"),
        "stop_reason": stop_reason,
        "transcript": transcript,
        "assistant_messages": assistant_messages,
    }


def _shutdown_control_plane(process: subprocess.Popen[Any], port: int) -> None:
    if process.poll() is None:
        try:
            http_json(port, "/api/shutdown", {}, timeout=5.0)
        except (OSError, http.client.HTTPException, RuntimeError):
            process.terminate()
        try:
            process.wait(timeout=15)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait(timeout=5)


def _terminate_proc(process: subprocess.Popen[Any] | None) -> None:
    if process is None or process.poll() is not None:
        return
    process.terminate()
    try:
        process.wait(timeout=5)
    except subprocess.TimeoutExpired:
        process.kill()
        process.wait(timeout=5)


def _make_user_simulator(args: argparse.Namespace, task: dict[str, Any], tau2_root: Path | None) -> Any:
    if args.scripted_user is not None:
        raw = Path(args.scripted_user)
        turns = json.loads(raw.read_text(encoding="utf-8")) if raw.is_file() else json.loads(args.scripted_user)
        if isinstance(turns, dict):
            turns = turns.get(str(task["id"])) or turns.get("default") or []
        return ScriptedUserSimulator([str(t) for t in turns])

    model = args.user_model or os.environ.get("SPECAGENT_USER_MODEL") or os.environ.get("SPECAGENT_JUDGE_MODEL")
    if not model:
        raise RuntimeError(
            "User simulator not configured: pass --user-model (e.g. zai-coding-cn/glm-5.3-flash) "
            "or set SPECAGENT_JUDGE_MODEL, or use --scripted-user for offline tests."
        )
    base_url = args.user_base_url or os.environ.get("SPECAGENT_USER_BASE_URL") or os.environ.get("SPECAGENT_JUDGE_BASE_URL")
    api_key = args.user_api_key or os.environ.get("SPECAGENT_USER_API_KEY") or os.environ.get("SPECAGENT_JUDGE_API_KEY")
    resolved = resolve_pi_user_model(
        model,
        base_url_override=base_url,
        api_key_override=api_key,
    )
    return OpenAIUserSimulator(
        base_url=resolved["base_url"],
        model=resolved["model"],
        api_key=resolved["api_key"],
        api=resolved["api"],
        system_prompt=build_user_simulator_prompt(task, tau2_root=tau2_root),
        temperature=args.user_temperature,
        disable_thinking=True,
        thinking_format=resolved["thinking_format"],
    )


def run_single_task(args: argparse.Namespace, task: dict[str, Any], tau2_root: Path | None, task_out: Path) -> dict[str, Any]:
    task_id = str(task["id"])
    task_out.mkdir(parents=True, exist_ok=True)
    init_actions = extract_initialization_actions(task)
    init_actions_json = json.dumps(init_actions, separators=(",", ":")) if init_actions else None

    policy_name, staged_policy_dir, inferred_eec = stage_policy(
        args.policy,
        task_out / "policy-staged",
        model=args.model,
        spec_model=args.spec_model,
    )
    use_eec = args.enable_eec if args.enable_eec is not None else inferred_eec

    server_port = _free_port()
    server_url = f"http://127.0.0.1:{server_port}"
    control_port = _free_port()
    home_dir = task_out / "home"
    share_ascout = home_dir / ".local" / "share" / "ascout"
    pi_state_ext_dir = share_ascout / "pi-agent" / "extensions"
    workspace = task_out / "workspace"
    prompt_file = prepare_task_workspace(
        workspace,
        args.domain,
        server_url,
        tau2_root=tau2_root,
        extension_dir=pi_state_ext_dir,
    )

    runtime_state_dir = Path(args.runtime_state_dir) if args.runtime_state_dir else (task_out / "fs-state")
    runtime_toml_path = task_out / "runtime.toml"
    runtime_toml_path.write_text(
        render_runtime_toml(
            args.domain,
            python_bin=args.python_bin,
            tau2_root=tau2_root,
            task_id=task_id if tau2_root is not None else None,
            init_actions_json=init_actions_json,
            api_latency_ms=args.api_latency_ms,
            timeout_ms=max(5000, args.api_latency_ms + 3000),
            state_dir=runtime_state_dir,
            enable_eec=use_eec,
        ),
        encoding="utf-8",
    )

    server_cmd = [
        sys.executable,
        str(_THIS_DIR / "tau2_server.py"),
        "--domain",
        args.domain,
        "--host",
        "127.0.0.1",
        "--port",
        str(server_port),
        "--api-latency-ms",
        str(args.api_latency_ms),
    ]
    if tau2_root is not None:
        server_cmd.extend(["--tau2-root", str(tau2_root), "--task-id", task_id])
    if init_actions_json:
        server_cmd.extend(["--init-actions-json", init_actions_json])

    agent_dir = home_dir / ".pi" / "agent"
    agent_dir.mkdir(parents=True, exist_ok=True)
    source_pi_dir = Path(os.environ["PI_CODING_AGENT_DIR"]) if os.environ.get("PI_CODING_AGENT_DIR") else (Path.home() / ".pi" / "agent")
    for cred in ("auth.json", "models.json", "models-store.json"):
        src = source_pi_dir / cred
        if src.is_file() and not os.path.lexists(agent_dir / cred):
            (agent_dir / cred).symlink_to(src)

    # Link repo instrumentation into isolated HOME so prebuilt binaries from another
    # build path always resolve `instrumentation/pi/main.ts` cleanly.
    share_ascout.mkdir(parents=True, exist_ok=True)
    inst_link = share_ascout / "instrumentation"
    if not os.path.lexists(inst_link):
        inst_link.symlink_to(REPO_ROOT / "instrumentation")

    runs_dir = share_ascout / "runs"
    env = dict(
        os.environ,
        HOME=str(home_dir),
        ASCOUT_POLICY_DIR=str(staged_policy_dir),
        TAU2_SERVER_URL=server_url,
        TAU2_SYSTEM_PROMPT_FILE=str(prompt_file.resolve()),
        PYTHONDONTWRITEBYTECODE="1",
    )
    nearby_adapter = Path(args.ascout_bin).parent / "ascout-runtime-adapter"
    if nearby_adapter.is_file():
        env.setdefault("ASCOUT_RUNTIME_ADAPTER", str(nearby_adapter.resolve()))

    run_uid: int | None = None
    run_gid: int | None = None
    if args.run_as_uid_gid:
        uid_s, sep, gid_s = args.run_as_uid_gid.partition(":")
        if not sep:
            raise ValueError("--run-as-uid-gid must be formatted as <uid>:<gid>")
        run_uid, run_gid = int(uid_s), int(gid_s)
        for root_dir, dirs, files in os.walk(task_out):
            os.chown(root_dir, run_uid, run_gid)
            for name in (*dirs, *files):
                p = Path(root_dir) / name
                if not p.is_symlink():
                    os.chown(p, run_uid, run_gid)

    effective_runtime_endpoint = args.runtime_endpoint
    adapter_proc: subprocess.Popen[Any] | None = None
    adapter_sock_path: Path | None = None
    adapter_log: Any = None
    adapter_uses_sudo = False
    if not effective_runtime_endpoint and (args.runtime_adapter_sudo or args.per_task_runtime_adapter):
        adapter_bin = str(nearby_adapter.resolve()) if nearby_adapter.is_file() else "ascout-runtime-adapter"
        sock_dir = Path(args.runtime_socket_dir)
        sock_dir.mkdir(parents=True, exist_ok=True)
        adapter_sock_path = sock_dir / f"tau2-{args.domain}-{task_id}-{os.getpid()}.sock"
        if adapter_sock_path.exists():
            adapter_sock_path.unlink()
        effective_runtime_endpoint = f"unix://{adapter_sock_path}"
        adapter_log = (task_out / "runtime-adapter.log").open("wb")
        caller_uid = run_uid if run_uid is not None else os.getuid()
        caller_gid = run_gid if run_gid is not None else os.getgid()
        adapter_uses_sudo = args.runtime_adapter_sudo and os.geteuid() != 0
        adapter_cmd = [
            *(["sudo", "-n"] if adapter_uses_sudo else []),
            adapter_bin,
            "--config",
            str(runtime_toml_path.resolve()),
            "--listen",
            effective_runtime_endpoint,
            "--state-dir",
            str(runtime_state_dir.resolve()),
            "--caller",
            f"{caller_uid}:{caller_gid}",
        ]
    else:
        adapter_cmd = None

    control_cmd = [
        str(args.ascout_bin),
        *([] if not args.pi_root else [str(args.pi_root)]),
        "--cwd",
        str(workspace),
        "--policy",
        policy_name,
        "--web",
        f"127.0.0.1:{control_port}",
    ]
    if args.model:
        control_cmd.extend(["--model", args.model])
    if args.thinking:
        control_cmd.extend(["--thinking", args.thinking])
    if effective_runtime_endpoint:
        control_cmd.extend(["--runtime-endpoint", effective_runtime_endpoint])
    else:
        control_cmd.extend(["--runtime-config", str(runtime_toml_path)])

    server_log = (task_out / "tau2-server.log").open("wb")
    control_log_path = task_out / "control.log"
    control_log = control_log_path.open("wb")
    server_proc: subprocess.Popen[Any] | None = None
    control_proc: subprocess.Popen[Any] | None = None
    started = time.monotonic()
    run_id: str | None = None
    session_info: dict[str, Any] = {"turns": 0, "stop_reason": "error", "transcript": [], "assistant_messages": []}
    bridge_state: dict[str, Any] = {"db_hash": None, "calls": []}
    error: str | None = None
    unpriv_kwargs: dict[str, Any] = (
        {"user": run_uid, "group": run_gid} if (run_uid is not None and run_gid is not None) else {}
    )

    try:
        server_proc = subprocess.Popen(
            server_cmd,
            stdin=subprocess.DEVNULL,
            stdout=server_log,
            stderr=subprocess.STDOUT,
            **unpriv_kwargs,
        )
        bridge_client = Tau2HttpClient(server_url)
        _wait_for(
            server_proc,
            15.0,
            "tau2_server health",
            lambda: (bridge_client.health() if _safe_health(bridge_client) else None),
        )

        if adapter_cmd is not None and adapter_sock_path is not None:
            adapter_proc = subprocess.Popen(
                adapter_cmd, stdin=subprocess.DEVNULL, stdout=adapter_log, stderr=subprocess.STDOUT
            )
            _wait_for(
                adapter_proc,
                20.0,
                "per-task ascout-runtime-adapter socket",
                lambda: True if adapter_sock_path.exists() else None,
            )

        control_proc = subprocess.Popen(
            control_cmd,
            cwd=workspace,
            env=env,
            stdin=subprocess.DEVNULL,
            stdout=control_log,
            stderr=subprocess.STDOUT,
            **unpriv_kwargs,
        )
        banner = f"AScout browser UI: http://127.0.0.1:{control_port}"
        _wait_for(
            control_proc,
            90.0,
            "ascout-control-plane browser UI",
            lambda: True if banner in control_log_path.read_text(errors="replace") else None,
        )
        run_id = str(http_json(control_port, "/api/runs", {})["run_id"])
        user_sim = _make_user_simulator(args, task, tau2_root)
        session_info = run_multiturn_session(
            control_port,
            run_id,
            user_sim=user_sim,
            bridge_client=bridge_client,
            max_turns=args.max_turns,
            turn_timeout=args.timeout,
            process=control_proc,
        )
        bridge_state = bridge_client.state()
    except Exception as exc:  # noqa: BLE001
        error = str(exc)
    finally:
        wall_seconds = round(time.monotonic() - started, 3)
        if control_proc is not None:
            _shutdown_control_plane(control_proc, control_port)
        if adapter_proc is not None:
            if adapter_uses_sudo:
                if adapter_proc.poll() is None:
                    subprocess.run(["sudo", "-n", "kill", "-TERM", str(adapter_proc.pid)], check=False)
                    try:
                        adapter_proc.wait(timeout=10)
                    except subprocess.TimeoutExpired:
                        subprocess.run(["sudo", "-n", "kill", "-KILL", str(adapter_proc.pid)], check=False)
                        adapter_proc.wait(timeout=5)
            else:
                _terminate_proc(adapter_proc)
        if adapter_sock_path is not None and adapter_sock_path.exists():
            try:
                adapter_sock_path.unlink()
            except OSError:
                pass
        _terminate_proc(server_proc)
        if adapter_log is not None:
            adapter_log.close()
        control_log.close()
        server_log.close()

    events_out = task_out / "events.jsonl"
    if run_id and (runs_dir / run_id / "events.jsonl").is_file():
        shutil.copyfile(runs_dir / run_id / "events.jsonl", events_out)
    else:
        events_out.touch()

    base_db = load_domain_db(args.domain, tau2_root=tau2_root)
    executed_actions = [
        {"name": c["tool"], "arguments": c.get("arguments") or {}}
        for c in (bridge_state.get("calls") or ())
    ]
    evaluation = evaluate_task(
        args.domain,
        base_db,
        task,
        executed_actions=executed_actions,
        assistant_messages=session_info.get("assistant_messages") or [],
        final_db_hash=bridge_state.get("db_hash"),
    )
    ascout_metrics = extract_ascout_metrics(events_out)

    metrics = {
        "task_id": task_id,
        "domain": args.domain,
        "policy": policy_name,
        "eec_enabled": use_eec,
        "api_latency_ms": args.api_latency_ms,
        "model": args.model,
        "spec_model": args.spec_model,
        "run_id": run_id,
        "wall_seconds": wall_seconds,
        "turns": session_info["turns"],
        "stop_reason": session_info["stop_reason"],
        "error": error,
        "passed": evaluation["passed"] and error is None,
        "reward": 0.0 if error is not None else evaluation["reward"],
        "evaluation": evaluation,
        "ascout": ascout_metrics,
        "bridge_calls": len(executed_actions),
    }
    (task_out / "conversation.json").write_text(
        json.dumps(session_info["transcript"], indent=2), encoding="utf-8"
    )
    (task_out / "metrics.json").write_text(json.dumps(metrics, indent=2), encoding="utf-8")
    return metrics


def _safe_health(client: Tau2HttpClient) -> bool:
    try:
        return client.health().get("status") == "ok"
    except Exception:  # noqa: BLE001
        return False


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--domain", required=True, choices=DOMAINS)
    parser.add_argument(
        "--tau2-root",
        default=os.environ.get("TAU2_BENCH_ROOT")
        or (str(DEFAULT_TAU2_ROOT) if DEFAULT_TAU2_ROOT.is_dir() else None),
        help="Path to pinned sierra-research/tau2-bench checkout (defaults to TAU2_BENCH_ROOT or ~/.cache/ascout/tau2-bench)",
    )
    parser.add_argument("--task-ids", nargs="*", default=None)
    parser.add_argument("--split", default="test", choices=("test", "train", "base"))
    parser.add_argument("--num-tasks", type=int, default=10)
    parser.add_argument("--seed", type=int, default=42)
    parser.add_argument("--policy", required=True, help="Policy name or path to policy.yaml")
    parser.add_argument("--model", default=None, help="Authority / Strong model (provider/model)")
    parser.add_argument("--thinking", default="low")
    parser.add_argument("--spec-model", default=None, help="Weak / Speculator model (provider/model)")
    parser.add_argument("--user-model", default=None, help="OpenAI-compatible User Simulator model")
    parser.add_argument("--user-base-url", default=None)
    parser.add_argument("--user-api-key", default=None)
    parser.add_argument("--user-temperature", type=float, default=0.7)
    parser.add_argument(
        "--scripted-user",
        default=None,
        help="JSON array (or file path) of scripted customer turns for zero-LLM testing",
    )
    parser.add_argument("--api-latency-ms", type=int, default=1000)
    parser.add_argument("--max-turns", type=int, default=20)
    parser.add_argument("--timeout", type=float, default=600.0, help="Per-turn timeout in seconds")
    parser.add_argument("--out-dir", required=True)
    parser.add_argument("--ascout-bin", default=shutil.which("ascout-control-plane") or "ascout-control-plane")
    parser.add_argument("--pi-root", default=os.environ.get("ASCOUT_PI_ROOT"))
    parser.add_argument("--python-bin", default="/usr/bin/python3")
    parser.add_argument("--runtime-endpoint", default=None)
    parser.add_argument(
        "--per-task-runtime-adapter",
        action="store_true",
        help="Start a per-task privileged ascout-runtime-adapter directly (as root) loaded with the task runtime.toml",
    )
    parser.add_argument(
        "--runtime-adapter-sudo",
        action="store_true",
        help="Start a per-task privileged ascout-runtime-adapter via `sudo -n` loaded with the task runtime.toml",
    )
    parser.add_argument(
        "--run-as-uid-gid",
        default=None,
        help="Drop privileges to <uid>:<gid> for tau2_server and ascout-control-plane while running ascout-runtime-adapter as root",
    )
    parser.add_argument(
        "--runtime-state-dir",
        default=None,
        help="Optional btrfs state directory passed to runtime.toml / per-task runtime-adapter",
    )
    parser.add_argument(
        "--runtime-socket-dir",
        default="/run/ascout",
        help="Directory for per-task unix sockets when --runtime-adapter-sudo is set",
    )
    eec_group = parser.add_mutually_exclusive_group()
    eec_group.add_argument("--enable-eec", dest="enable_eec", action="store_true", default=None)
    eec_group.add_argument("--no-eec", dest="enable_eec", action="store_false")
    return parser


def main(argv: list[str] | None = None) -> int:
    args = build_parser().parse_args(argv)
    tau2_root = Path(args.tau2_root).resolve() if args.tau2_root else None
    all_tasks = load_domain_tasks(args.domain, tau2_root=tau2_root)
    if args.task_ids:
        by_id = {str(t["id"]): t for t in all_tasks}
        selected = [by_id[str(tid)] for tid in args.task_ids]
    else:
        splits = load_domain_splits(args.domain, tau2_root=tau2_root)
        selected = select_external_bound_tasks(
            args.domain,
            all_tasks,
            splits,
            split=args.split,
            num_tasks=args.num_tasks,
            seed=args.seed,
        )

    out_dir = Path(args.out_dir).resolve()
    out_dir.mkdir(parents=True, exist_ok=True)
    results = []
    for task in selected:
        tid = str(task["id"])
        metrics = run_single_task(args, task, tau2_root, out_dir / f"task-{tid}")
        results.append(metrics)

    passed = sum(1 for r in results if r["passed"])
    summary = {
        "domain": args.domain,
        "policy": args.policy,
        "api_latency_ms": args.api_latency_ms,
        "total_tasks": len(results),
        "passed_tasks": passed,
        "pass_rate": round(passed / len(results), 4) if results else 0.0,
        "mean_wall_seconds": round(sum(r["wall_seconds"] for r in results) / len(results), 3)
        if results
        else 0.0,
        "total_cost_usd": round(sum(r["ascout"]["cost_usd"] for r in results), 6),
        "total_policy_errors": sum(r["ascout"]["policy_errors"] for r in results),
        "tasks": [
            {
                "task_id": r["task_id"],
                "passed": r["passed"],
                "reward": r["reward"],
                "wall_seconds": r["wall_seconds"],
                "turns": r["turns"],
                "stop_reason": r["stop_reason"],
                "error": r["error"],
            }
            for r in results
        ],
    }
    (out_dir / "summary.json").write_text(json.dumps(summary, indent=2), encoding="utf-8")
    print(json.dumps(summary, indent=2))
    return 0 if passed == len(results) else 1


if __name__ == "__main__":
    raise SystemExit(main())
