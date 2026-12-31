# τ²-Bench Evaluation Harness & Real AScout EEC `StdioAdapter`

External-API-Bound benchmark tooling for evaluating **Serial**, **SpecAgent**, **Speculative Actions**, and EEC-accelerated **SpecAgent+AScout** (`specagent/tau2_ascout`) / **Speculative Actions+AScout** (`spec_actions/ascout`) on `τ²-Bench` (**Airline** and **Retail**) using AScout's External Effect Coordinator (`src/runtime/eec/stdio.rs`).

## Setup (Official `sierra-research/tau2-bench`)

Offline tests work with zero network access using built-in fixtures (`fixtures.py`). For full benchmark runs, clone `tau2-bench` at the pinned commit:

```bash
git clone https://github.com/sierra-research/tau2-bench.git "$HOME/.cache/ascout/tau2-bench"
cd "$HOME/.cache/ascout/tau2-bench"
git checkout a2c024725189473d2d7cea3a5cfdbcc67478e41f
export TAU2_BENCH_ROOT="$HOME/.cache/ascout/tau2-bench"
```

## Selecting Tasks & Emitting Runtime Config

```bash
python3 tools/tau2-bench/run_tau2.py list-tasks \
  --domain airline --tau2-root "$TAU2_BENCH_ROOT" --split test --num-tasks 10 --seed 42

python3 tools/tau2-bench/run_tau2.py emit-runtime-config \
  --domain airline \
  --tau2-root "$TAU2_BENCH_ROOT" \
  --api-latency-ms 1000 \
  --timeout-ms 5000 \
  --output /tmp/tau2-airline-runtime.toml
```

Run AScout Control Plane with a same-family EEC policy:

```bash
# SpecAgent + AScout EEC
ascout-control-plane --runtime-config /tmp/tau2-airline-runtime.toml --policy specagent/tau2_ascout ...

# Speculative Actions + AScout EEC
ascout-control-plane --runtime-config /tmp/tau2-airline-runtime.toml --policy spec_actions/ascout ...
```

## Multi-Turn Live Runner (`run_tau2_live.py`)

Supports all 5 policies (`serial-baseline`, `specagent`, `spec_actions`, `specagent/tau2_ascout`, `spec_actions/ascout`) locally over AScout's `--web` HTTP API:

```bash
export TAU2_BENCH_ROOT="$HOME/.cache/ascout/tau2-bench"
python3 tools/tau2-bench/run_tau2_live.py \
  --domain airline \
  --policy specagent/tau2_ascout \
  --model zai-coding-cn/glm-5.4 \
  --spec-model deepseek/deepseek-flash \
  --api-latency-ms 1000 \
  --split test --num-tasks 10 --seed 42 \
  --out-dir /tmp/tau2-runs/airline-specagent-ascout
```

- Automatically enables EEC (`[[service_adapters]]`) for EEC policies (`specagent/tau2_ascout`, `spec_actions/ascout`) and disables it for baselines (`--enable-eec` / `--no-eec` overrides).
- Stages policies into `--out-dir` without mutating repository files (and configures `adapter: tau2`, `hold_final_answer: false` for vanilla `specagent`).
- Applies each task's `initial_state.initialization_actions` identically to both `tau2_server.py` and `tau2_eec_adapter.py`.
- Supports `--scripted-user <json-or-file>` for deterministic zero-LLM integration testing.

## Offline Verification (Zero LLM Calls)

```bash
python3 tools/tau2-bench/run_tau2.py replay-gold --domain airline
python3 tools/tau2-bench/run_tau2.py replay-gold --domain retail
python3 -W error::ResourceWarning -m unittest discover -s tools/tau2-bench/tests -v
```
