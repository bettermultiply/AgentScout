# τ²-Bench Evaluation Harness & Real AScout EEC `StdioAdapter`

External-API-Bound benchmark tooling for evaluating **Serial**, **SpecAgent-Vanilla**, **Speculative Actions**, and EEC-accelerated **SpecAgent+AScout** / **Speculative Actions+AScout** on `τ²-Bench` (**Airline** and **Retail**) using AScout's real External Effect Coordinator (`src/runtime/eec/stdio.rs`).

## Architecture

- [`tau2_domain.py`](tau2_domain.py): Pure-stdlib Airline & Retail domain engine with per-record COW snapshots, canonical SHA-256 DB hashing matching official `tau2-bench`, and built-in offline fixtures.
- [`tau2_eec_adapter.py`](tau2_eec_adapter.py): Real AScout EEC `StdioAdapter` speaking line-delimited JSON-RPC 2.0 (`describe`, `fork`, `simulate`, `commit`, `discard`) over stdin/stdout with zero socket imports (runs natively inside `StdioAdapter`'s `disable_sockets` seccomp sandbox).
- [`tau2_server.py`](tau2_server.py): Local stateful HTTP/JSON tool bridge exposing the authoritative DB to agent runs and AScout host `replay_effect`.
- [`pi-extension/tau2-tools.ts`](pi-extension/tau2-tools.ts): Workspace Pi extension that registers the 14 Airline or 16 Retail tools as real host tools, hides Pi's built-in coding tools via `pi.setActiveTools(...)`, and injects the official `τ²-Bench` customer-service system prompt + domain `policy.md`.
- [`run_tau2.py`](run_tau2.py): Task subset selector, AScout `runtime.toml` generator (with `--task-id` initialization parity), official DB-state/action/communicate evaluator, and offline gold-action replay verifier.
- [`run_tau2_live.py`](run_tau2_live.py): Multi-turn live orchestrator driving `ascout-control-plane --web` + `tau2_server.py` + an OpenAI-compatible (or scripted) `τ²-Bench` User Simulator locally with zero VMs required.

## Setup (Pinning Official `sierra-research/tau2-bench`)

Offline tests work with zero network access using built-in fixtures. For full benchmark runs, clone `tau2-bench` at the pinned commit:

```bash
git clone https://github.com/sierra-research/tau2-bench.git /path/to/tau2-bench
cd /path/to/tau2-bench
git checkout a2c024725189473d2d7cea3a5cfdbcc67478e41f
export TAU2_BENCH_ROOT=/path/to/tau2-bench
```

## Selecting a Fixed-Seed 10-Task External-API-Bound Subset

Select 10 deterministic test-split tasks that perform at least one state-mutating external API call:

```bash
python3 tools/tau2-bench/run_tau2.py list-tasks \
  --domain airline --tau2-root "$TAU2_BENCH_ROOT" --split test --num-tasks 10 --seed 42

python3 tools/tau2-bench/run_tau2.py list-tasks \
  --domain retail --tau2-root "$TAU2_BENCH_ROOT" --split test --num-tasks 10 --seed 42
```

## Generating AScout `runtime.toml` with Real EEC `StdioAdapter`

Generate a Runtime config registering `tau2_eec_adapter.py` via `[[service_adapters]]` (set `--api-latency-ms` to benchmark External-API-Bound latency, e.g. `500`–`2000`; `timeout_ms` is automatically sized above the configured latency):

```bash
python3 tools/tau2-bench/run_tau2.py emit-runtime-config \
  --domain airline \
  --tau2-root "$TAU2_BENCH_ROOT" \
  --api-latency-ms 1000 \
  --timeout-ms 5000 \
  --output /tmp/tau2-airline-runtime.toml
```

Start the authoritative local tool bridge (for real executions and EEC commit replays):

```bash
python3 tools/tau2-bench/run_tau2.py serve \
  --domain airline --tau2-root "$TAU2_BENCH_ROOT" --port 8765 --api-latency-ms 1000
```

Run AScout Control Plane with an EEC-enabled policy:

```bash
# Speculative Actions + AScout EEC
ascout-control-plane \
  --runtime-config /tmp/tau2-airline-runtime.toml \
  --policy assets/policy/spec_actions_ascout/policy.yaml \
  ...

# SpecAgent + AScout EEC (τ²-Bench, adapter=tau2, hold_final_answer=false)
ascout-control-plane \
  --runtime-config /tmp/tau2-airline-runtime.toml \
  --policy assets/policy/specagent_tau2_ascout/policy.yaml \
  ...
```

## Multi-Turn Live Orchestrator (`run_tau2_live.py`)

Run all 5 policies (`serial-baseline`, `specagent`, `spec_actions`, `specagent_tau2_ascout`, `spec_actions_ascout`) locally over AScout's `--web` HTTP API (no Cloud Hypervisor VMs needed):

```bash
export TAU2_BENCH_ROOT=/home/betmul/.cache/ascout/tau2-bench
export SPECAGENT_JUDGE_BASE_URL=http://127.0.0.1:8000/v1
export SPECAGENT_JUDGE_MODEL=deepseek-v4-flash-0731
export SPECAGENT_JUDGE_API_KEY=...

python3 tools/tau2-bench/run_tau2_live.py \
  --domain airline \
  --policy specagent_tau2_ascout \
  --model zai-coding-cn/glm-5.4 \
  --spec-model deepseek/deepseek-flash \
  --api-latency-ms 1000 \
  --split test --num-tasks 10 --seed 42 \
  --out-dir /tmp/tau2-runs/airline-specagent-ascout
```

- Automatically enables EEC (`[[service_adapters]]`) for `specagent_tau2_ascout` / `spec_actions_ascout` and disables it for non-EEC baselines (`--enable-eec` / `--no-eec` overrides).
- Stages policies into `--out-dir` without mutating repository files (and configures `adapter: tau2`, `hold_final_answer: false` for vanilla `specagent`).
- Applies each task's `initial_state.initialization_actions` identically to both `tau2_server.py` and `tau2_eec_adapter.py`.
- Supports `--scripted-user <json-or-file>` for deterministic zero-LLM integration testing.

## Scoring & Offline Verification (Zero LLM Calls)

Replay a task's golden actions end-to-end through `tau2_eec_adapter.py` + `tau2_server.py` and verify DB-state hash (`final_db_hash == expected_db_hash`), action match, and communicate assertions:

```bash
# Built-in offline fixture (no tau2-bench clone needed)
python3 tools/tau2-bench/run_tau2.py replay-gold --domain airline
python3 tools/tau2-bench/run_tau2.py replay-gold --domain retail

# Real tau2-bench task (once TAU2_BENCH_ROOT is present)
python3 tools/tau2-bench/run_tau2.py replay-gold \
  --domain airline --tau2-root "$TAU2_BENCH_ROOT" --task-id 1
```

Score a recorded run trajectory JSON (`executed_actions`, `assistant_messages`, optional `final_db_hash`):

```bash
python3 tools/tau2-bench/run_tau2.py score \
  --domain airline --tau2-root "$TAU2_BENCH_ROOT" --task-id 1 --trajectory /path/to/traj.json
```

Run the Python unit & protocol test suite:

```bash
python3 -m unittest discover -s tools/tau2-bench/tests -v
```
