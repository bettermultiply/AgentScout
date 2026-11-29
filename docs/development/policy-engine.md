# Policy Engine 原型

本文记录当前 Policy Engine 的 YAML/Python 原型接口、求值边界、运行策略记录与已知差距；目标语义见 [Policy Engine 设计](../design/control-plane/policy-engine.md)。

一次启动建立一棵树，进程内多轮 task 共用同一份 Policy；长期设计支持动态修改，首版不实现运行期切换。

## 1. 已实现架构与执行边界

### 常驻 Python 求值与内存捷径
- **控制面与端侧进程池**：控制面按 Policy digest 复用常驻多线程 Python worker（普通求值 4 线程、模型授权 16 线程，各上限 32 并发请求，IPC 单帧上限 8 MiB，源码上限 1 MiB，默认 `/usr/bin/python3` 与 5 秒期限）；Pi 端侧在 `packages/pi-integration/src/policy-worker.ts` 按需启动并复用同构 worker。仅允许调用模块顶层普通同步函数（禁止生成器、异步函数及模块全局跨请求状态）。
- **高频内存路径**：`admit` 初筛（`include`/`exclude`）、`select`（`max_active_candidates` 与 `order`）、`rebalance: false`、`launch` 内建模式（`eager`/`lazy`/`absent`）、`predict.draft`、`match.exact`（`tool_calls`/`tool_output`）、`dispose: promote_or_discard` 与 `extent`（`max_steps`/`stop_at`）直接在 Rust 或 Node 内存中执行，不经过 Python。
- **外部模型授权（`policy_model_grant`）**：YAML 顶层声明 `decisions`、`models`（`provider/model`）、`max_requests`（`1..=16`）与 `timeout_ms`（`100..=300_000`）。宿主加载时核对摘要并在求值期代理 `capabilities.model_complete(request)`（桥接 `instrumentation/pi/policy-provider.ts`，禁止自动重试），求值结束、超时或取消立即撤销授权。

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

顶层必需字段：`version: 1`、`language: python`、`files`、`fidelity: Best-effort`、`select`、`rebalance`、`rules`（`rules: []` 表示串行）。可选 `runtime`、`requires`、`policy_model_grant`。
- **内置策略（`assets/policy/<name>/`）**：`coding`、`nle`、`pi-tool`、`policy`、`serial-baseline`。
- **安全与解析约束**：严格遵循 YAML 1.2（拒绝重复键、锚点/别名、tag、`yes`/`on` 等非标准布尔），文件总数 ≤ 128、数据嵌套 ≤ 32 层；源码须为相对路径并经 `O_NOFOLLOW` 打开（拒绝符号链接与覆盖标准库）。
- **规则组与快捷配置**：
  - `select`：支持 `{max_active_candidates, order: shallowest_first | fifo}` 或绑定 Python（可选附容量上限截断）。
  - `predict.draft` / `predict.defaults`：配置候选 `model`、`thinking`、`candidate_guidance`、`allow_promote`、`environment_base`（显式 `null` 清除默认并继承父设置）。
  - `extent`：端侧校验 `max_steps` 与 `stop_at`（`model_inference` / `tool_execution`）优先于自定义 Python 函数。
  - `effect`：支持单值简写或 `{tools, file, function, default}`，端侧只落实 `block` / `deny`（其余挂起或需外部协调）。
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

## 4. Coding 三阶段循环与已知差距

- **Coding 策略流程**：`model_explore` 以快模型读取探索（支持 `Yield` 去重参考交付）→ 修改源码后由 `modify_early` / `modify_ready` 或初始基线预跑验证命令 → `bash_verification` 精准匹配或按 `Salvage` 复用测试结果（支持 `reuse_tool_result` 与 `Scopes` 发布）。
- **已知差距**：
  - 缺乏自动化领域 JSON Schema 注册校验、`Compensate` 执行器、增量预测与完整 Fidelity 运行期审计。
  - 外部效果协调器未接入时，`stage` / `simulate` 统一阻塞在 `EffectGate`。
  - 启动入口仍内嵌 Pi 启动参数，异步取消运行中的同步 Python 代码不可强制打断（仅撤销能力授权并等待或回收进程）。
