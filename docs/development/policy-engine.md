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
  printf '%s\n' '{"progress":{"steps_completed":12,"phase":"model_inference"},"context":{"result_facts":{},"semantic_facts":{}}}' \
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
  - `inputs`：按 Decision 白名单显式声明可选 `context.*` 输入（如 `context.authority_suffix`、`context.authority_outcome`、`context.candidate_results`、`context.history`、`context.semantic_facts`、`context.active_time` 等；`history: {mode: transcript_tail, max_entries}` 与 `match.outcome: tool_output` 作为快捷写法自动规范化为对应的 `context.*` 声明）。

### 跨任务能力

- `record` 授权解析为 Policy 目录托管路径，记录采用单 JSON 文件、稳定锁文件与同目录原子替换；未授权的 record capability 由控制面拒绝。
- `on_task_end` 是编译绑定，运行器复用 `load_binding` 与标准 Policy 签名；控制面在任务终态后异步触发。Embedding 辅助模块仅依赖 Python 标准库，OpenAI 兼容请求使用 `urllib`。
- 回调 payload 含 `task`、`authority_actions`、`speculations`、`meta`；动作按开始时间（缺失时用完成时间）排序。长值按 UTF-8 安全截断，列表有上限；收益只报告已有的实测数据。物化失败即派发失败回调，同次物化重试不重复派发。

## 3. 输入输出与分支策略便签

| Decision | 必需顶层字段 | 默认 `context.*` | 允许按需 `inputs`（`context.*`）与输出说明 |
|---|---|---|---|
| `admit.check` | `op`、`context` | `user_task`、`branch`、`runtime`、`policy_state` | 可选 `history`、`action_*`、`tool_latency`、`inference_load`、`in_flight_inference`、`in_flight_content`；返回布尔值或 `{"admit": bool, "recheck_after_ms"?: int}`（拆前缀检查返回分段对象） |
| `select` | `pending_chances`、`context` | `branch`、`scheduling`、`policy_state` | 可选 `user_task`、`action_*`；返回输入 `chance_id` 的无重复有序子集 |
| `rebalance` | `active`、`paused`、`context` | `branch`、`scheduling`、`policy_state` | 可选 `user_task`、`action_*`；返回每 Branch 至多一次的 `pause`/`resume`/`preempt` |
| `extent` | `progress`、`context` | `branch`、`policy_state` | 可选 `user_task`、`hook_count`、`active_time`、`resource_counters`、`result_facts`、`semantic_facts`、`action_*`；输出 `stop`/`continue` |
| `predict` | `chance`、`assumption_set`、`context` | `user_task`、`branch`、`workspace`、`runtime`、`policy_state` | 可选 `history`、`scheduling`、`action_*`、`tool_latency`、`inference_load`、`in_flight_inference`、`in_flight_content`；输出 `{abstain: true}` 或非空 `proposals` |
| `launch` | `chance`、`authority`、`candidates`、`context` | `branch`、`policy_state` | 可选 `scheduling`、`user_task`（`independent: true` 可先于预测求值）；输出布尔值 |
| `effect` | `effect`、`context` | `user_task`、`branch`、`runtime`、`policy_state` | 可选 `history`、`action_*`；输出 `allow`/`deny`/`block`/`default`/`stage`/`simulate` |
| `match` | `proposal`、`evidence`、`context` | `user_task`、`branch`、`workspace`、`policy_state` | 可选 `authority_suffix`、`authority_outcome`、`candidate_results`、`history`；输出 `verdict` + 可选 `score`/`details` |
| `dispose` | `branch`、`resolution`、`context` | `user_task`、`workspace`、`policy_state` | 可选 `authority_suffix`、`authority_outcome`、`candidate_results`、`history`；输出 `Promote`/`Salvage`/`Yield`/`Discard` |

- **分支策略便签（`policy_state`）**：树托管可继承 JSON 对象，决策可附带 `policy_state_patch` 写回；控制面在异步结果返回时复核依赖版本号（便签版本、Authority 身份、Chance/Branch 状态版本），过期条目一并丢弃。
- **观察与去重支撑**：`dispose` 可读取权威 `authority_observations` 与每分支最近 32 条 `delivered_results`（`Yield` 与已应用 `Part` 的 Bash 结果）；`ascout_policy.verification` 与 `verification_split` 负责识别测试/构建子命令（`PIPESTATUS` / 退出码）、分段执行（仅支持静态简单命令与显式 heredoc）与逐行原文去重。

- **Bash 前缀拆分**：权威 Bash 执行边界允许拆分时，控制面以 `context.inspection: verification_suffix` 调用匹配规则的 `admit.check`。Coding 策略用 `ascout_policy.verification_split` 识别静态简单命令和显式 heredoc，控制面核对返回片段能还原原命令后下发 `split_execute`，由 Instrumentation 执行前缀并处理验证后缀。
- **模型推理途中准入（`recheck_after_ms`）**：`BeforeAction(ModelInference)` 返回 `{"admit": false, "recheck_after_ms": d}` 时，控制面立即放行权威并在 `SpeculativeTree::next_deadline()` 登记单次续约时刻；Pi 插桩层通过非阻塞 `action_progress` 节流上报在途字符数、估算 token 与流式文本（上限 32 KiB），控制面到期后复用 `admit.check` 尽力唤醒。首次中途准入直接将 `Chance` 置为 `AuthorityState::Fetching` 且不再续约，Pi / `dsh` 在收到 `start_candidate` 时恢复父 checkpoint 仲裁标记；过期中途决策在权威 `ActionFinished` 后自动丢弃。

## 4. Coding 三阶段循环与已知差距

- **Coding 策略流程**：`model_explore` 以快模型读取探索（支持 `Yield` 去重参考交付）→ 修改源码后由 `modify_early` / `modify_ready` 或初始基线预跑验证命令 → `bash_verification` 精准匹配，或按 `Salvage` 复用可确认文件依赖的工具结果。
- **已知差距**：
  - 缺乏自动化领域 JSON Schema 注册校验、`Compensate` 执行器与增量预测。
  - 外部效果协调器未接入时，`stage` / `simulate` 统一阻塞在 `EffectGate`。
  - 启动入口仍内嵌 Pi 启动参数，异步取消运行中的同步 Python 代码不可强制打断（仅撤销能力授权并等待或回收进程）。

## 5. 回归入口

- `make test-fast` 包含 `tests/policy-decision.mjs`、`tests/predictor-fact.mjs` 与 `tests/policy-info-match.py`。
- `make test` 另覆盖 `tests/policy-decision-e2e.mjs`、`tests/coding-policy-e2e.mjs`、`tests/policy-requirements-e2e.mjs` 及 Rust 测试。Policy 模型提供方另可用 `cargo test --test policy_provider` 单独验证。
