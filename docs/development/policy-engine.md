# Policy Engine 原型

本文记录当前 Policy Engine 的 YAML/Python 原型接口、求值边界、运行策略记录与已知差距；目标语义见 [Policy Engine 设计](../design/control-plane/policy-engine.md)。

一次启动建立一棵树，进程内多轮 task 共用同一份 Policy；长期设计支持动态修改，首版不实现运行期切换。

## 1. 已实现架构与执行边界

### 控制面统一求值与执行前过滤

- **常驻 Python worker**：控制面按 Policy digest 复用 worker（普通求值 4 线程、模型授权 16 线程，各上限 32 并发请求，IPC 单帧上限 8 MiB，源码上限 1 MiB，默认优先 `/usr/bin/python3`，求值期限默认 5 秒）。策略函数为模块顶层普通同步函数，跨请求状态由树托管。
- **控制面内存路径**：`admit` 完整过滤、`select` 容量及顺序、`rebalance: false`、`launch` 内建模式、`predict.draft`、`match.exact`、默认 `dispose`、`extent` 声明上限和 `effect` 工具表均在 Rust 中处理。配置自定义函数时按需进入 Python。九类 Decision 均由控制面求值。
- **静态过滤表**：`src/control_plane/policy/compile.rs` 生成 `local_policy` 使用的过滤条目，Gateway 下发策略摘要、操作种类及名称条件、`extent` 检查标记和静态允许的 `effect` 工具。完整 `admit` 条件中的 `max_depth` 由控制面判定，依赖深度的排除项不会用于端侧过滤。Agent 仅在需要控制面裁决或结算时发出 `before_action_request`。
- **异步合并求值**：`speculative_tree/` 根据 `action_started`、`action_finished` 和执行前边界维护唯一的分支进度。`coordination/controller.rs` 从树构造只读输入，由 Speculation Coordinator 异步求值并将结果交回树，按 `extent` → `effect` → 可选命令前缀拆分 → `admit` 处理适用项。
- **外部模型授权（`policy_model_grant`）**：YAML 顶层声明 `decisions`、`models`（`provider/model`）、`max_requests`（`1..=16`）与 `timeout_ms`（`100..=300_000`）。控制面在当次求值中代理 `capabilities.model_complete(request)`，通过现有 Agent 控制连接调用 Pi 或 dsh 宿主的无状态模型补全。控制面和 Agent 宿主均接受最多 128 KiB（131072 字节）的 UTF-8 prompt，`max_tokens` 范围为 `1..=1024`。控制面按剩余时间下发 `timeout_ms`，宿主接受 `1..=300000` 毫秒。求值结束、超时或取消即撤销授权。策略源码和授权均由控制面保管。

### 运行策略记录与独立 CLI
- **运行记录（`policy.json`）**：原子发布于运行目录，保存策略 `name`、`parameters`（全局名或 `<rule_name>/<decision>`）、`source` 与声明式模式（`launch_modes`、`rebalance_disabled`、`effects`、`exact_matches`、`dispose_modes`、`predict_defaults`），供 `--resume` 沿用（显式 `--policy` 覆盖）。
- **配置与目录**：从 `~/.config/ascout/config.toml` 读取 `policy_dir`、`runs_dir`、`default_policy`、`log_path`（开发示例需将 `policy_dir` 指向 `assets/policy`）。启动时一次性核对 `requires.runtime_features` 与 `requires.models`，缺失即报错。
- **独立编译与求值工具**：
  ```sh
  cargo run --example policy -- compile assets/policy/coding/policy.yaml /tmp/opencode/policy.json
  printf '%s\n' '{"process_state":{"steps_completed":12,"phase":"model_inference","result_facts":{},"semantic_facts":{}}}' \
    | cargo run --example policy -- evaluate /tmp/opencode/policy.json model_explore/extent -
  ```

## 2. 首版 YAML 与调用约定

顶层必需字段：`version: 1`、`language: python`、`files`、`select`、`rebalance`、`rules`（`rules: []` 表示串行）。可选 `runtime`、`requires`、`policy_model_grant`。
- **内置策略（`assets/policy/<name>/`）**：`coding`、`nle`、`pi-tool`、`policy`、`serial-baseline`。
- **安全与解析约束**：严格遵循 YAML 1.2（拒绝重复键、锚点/别名、tag、`yes`/`on` 等非标准布尔），文件总数 ≤ 128、数据嵌套 ≤ 32 层；源码须为相对路径并经 `O_NOFOLLOW` 打开（拒绝符号链接与覆盖标准库）。
- **编译期自洽校验**（编译与 `--resume` 恢复参数时统一执行）：
  - `launch: absent` 不得搭配依赖权威结果的 `match.exact` 或 `match.outcome`。
  - `admit.include` 仅含 `model_inference` 时不得使用 `match.exact: tool_output`；仅含非 `model_inference` 操作时不得使用 `match.exact: tool_calls`（空列表或含无 `kind` 通配项时不拦截）。
  - 静态 `predict.draft` 设置 `allow_promote: false` 时不得搭配默认 `dispose: promote_or_discard`（不拦截自定义 Python `predict`）。
  - 含无条件通配（无 `kind`/`names`/`max_depth`）、无 `exclude` 且无 `admit.check` 的兜底规则不得位于其他规则之前。
- **规则组与快捷配置**：
  - `select`：支持 `{max_active_candidates, order: shallowest_first | fifo}` 或绑定 Python（可选附容量上限截断）。
  - `predict.draft` / `predict.defaults`：配置候选 `model`、`thinking`、`candidate_guidance`、`allow_promote`、`environment_base`（显式 `null` 清除默认并继承父设置）。
  - `extent`：控制面先检查 `max_steps` 与 `stop_at`（`model_inference` / `tool_execution`），再按需调用自定义函数。
  - `effect`：支持单值简写或 `{tools, file, function, default}`。候选工具可在环境已隔离且求值为 `allow` 时继续，`deny` 拒绝执行，其他模式在效果边界挂起。
  - `inputs`：显式声明可选输入（如 `process_state.active_time`、`history: {mode: transcript_tail, max_entries}`、`match.outcome: tool_output`）。

## 3. 输入输出与分支策略便签

| Decision | 必需顶层字段 | 可选输入 / 输出说明 |
|---|---|---|
| `admit.check` | `op`、`state`、`contract_context` | 返回布尔值；候选继承父 `tool_counts` 与最近 16 条 `recent_actions`，步数归零 |
| `select` | `frontier_view`、`scheduling_context` | 返回输入 `chance_id` 的无重复有序子集 |
| `rebalance` | `active_view`、`paused_view`、`scheduling_context` | 返回每 Branch 至多一次的 `pause`/`resume`/`preempt` |
| `extent` | `process_state`（含 `steps_completed`, `phase`） | 可选 `hook_count`、`active_time`、`resource_counters`、`result_facts`、`semantic_facts`；输出 `stop`/`continue` |
| `predict` | `chance_context`、`process_context`、`assumption_set`、`capability_context` | 可选 `history`；输出 `{abstain: true}` 或非空 `proposals`（可省 `payload` 由候选自推理） |
| `launch` | `chance_context`、`authority_state`、`candidate_view` | 可选 `scheduling_context`（`independent: true` 可先于预测求值）；输出布尔值 |
| `effect` | `effect_descriptor`、`context` | 输出 `allow`/`deny`/`block`/`default`/`stage`/`simulate` |
| `match` | `proposal`、`evidence`、`match_context` | 可选 `outcome`；输出 `verdict` + 可选 `score`/`details` |
| `dispose` | `branch`、`resolution`、`context` | 输出 `Promote`/`Salvage`/`Yield`/`Discard`（非接受 `Salvage` 须组合 `Discard`） |

- **分支策略便签（`policy_state`）**：树托管可继承 JSON 对象，决策可附带 `policy_state_patch` 写回；控制面在异步结果返回时复核依赖版本号（便签版本、Authority 身份、Chance/Branch 状态版本），过期条目一并丢弃。
- **观察与去重支撑**：`dispose` 可读取权威 `authority_observations` 与每分支最近 32 条 `delivered_results`（`Yield` 与已应用 `Part` 的 Bash 结果）；`ascout_policy.verification` 与 `verification_split` 负责识别测试/构建子命令（`PIPESTATUS` / 退出码）、分段执行（仅支持静态简单命令与显式 heredoc）与逐行原文去重。

- **Bash 前缀拆分**：权威 Bash 执行边界允许拆分时，控制面以 `inspection: verification_suffix` 调用匹配规则的 `admit.check`。Coding 策略用 `ascout_policy.verification_split` 识别静态简单命令和显式 heredoc，控制面核对返回片段能还原原命令后下发 `split_execute`，由 Instrumentation 执行前缀并处理验证后缀。

## 4. Coding 三阶段循环与已知差距

- **Coding 策略流程**：`model_explore` 以快模型读取探索（支持 `Yield` 去重参考交付）→ 修改源码后由 `modify_early` / `modify_ready` 或初始基线预跑验证命令 → `bash_verification` 精准匹配，或按 `Salvage` 复用可确认文件依赖的工具结果。
- **已知差距**：
  - 缺乏自动化领域 JSON Schema 注册校验、`Compensate` 执行器与增量预测。
  - 外部效果协调器未接入时，`stage` / `simulate` 统一阻塞在 `EffectGate`。
  - 启动入口仍内嵌 Pi 启动参数，异步取消运行中的同步 Python 代码不可强制打断（仅撤销能力授权并等待或回收进程）。

## 5. 回归入口

- `make test-fast` 包含 `tests/policy-decision.mjs`、`tests/predictor-fact.mjs` 与 `tests/policy-info-match.py`。
- `make test` 另覆盖 `tests/policy-decision-e2e.mjs`、`tests/coding-policy-e2e.mjs`、`tests/policy-requirements-e2e.mjs` 及 Rust 测试。Policy 模型提供方另可用 `cargo test --test policy_provider` 单独验证。
