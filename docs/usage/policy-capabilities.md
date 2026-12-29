# AScout Policy 现有能力速查索引

本文面向 Policy 作者与实现 Agent，汇总当前代码库中 Policy 已落地的能力地图、配置与调用入口、源码真值位置以及已核实的机制边界，方便一次通读后按路径直跳源码。

> 按仓库文档约定，本文不抄录 dataclass 字段、完整 YAML/JSON schema 或枚举清单；具体类型与字段请直跳文内索引的真值文件核对。

---

## 1. 九类决策面与运行闭环

AScout 在控制面统一求值 9 类可替换决策（另加 1 个任务级收尾回调 `on_task_end`）。声明式配置与内置模式在控制面内存快路径直接求值；自定义逻辑在受控 Python worker 进程中执行；Instrumentation 仅持有控制面编译下发的无状态静态过滤表，用于跳过无需裁决的执行前往返。

### 运行闭环

```text
动作前拦截 (before_action)
  └─ 候选: extent → effect → admit  |  权威: effect → admit
        ↓ (首条命中规则创建 Chance)
  select (顶层准入排序与并发名额分配)
        ↓
  predict (生成 Proposal 批次 / Abstain)  +  launch (放行或挂起父调用)
        ↓
  候选隔离执行 (受 extent / effect / rebalance 约束)
        ↓ (父分支静止于动作边界)
  match (纯二值兼容判断 + 声明可移交资产上限)
        ↓ (按规则 gather: immediate | all 汇聚成批)
  dispose 三阶段单调结算 (rule.dispose → 可选顶层 dispose → 控制面物理裁剪)
```

### 九类决策面与源码真值

| 决策面 | 作用域 | 触发时机 | 常见声明式 / 返回形态 | 源码真值入口 |
|---|---|---|---|---|
| `admit` | 规则级 | 父分支动作前拦截；`model_inference` 支持在途复查 | `include`/`exclude` 静态过滤；Python 返回 `bool`、`Admit.recheck(ms)`、`Admit.deferred(ForkTrigger)` | `src/control_plane/coordination/controller/action_policy.rs:255` (`evaluate_admit`) |
| `select` | 顶层必选 | 存在 `Pending` Chance 且树 epoch 推进时 | `{max_active_candidates, order: shallowest_first \| fifo}`；Python 返回有序无重 `chance_id` 列表 | `src/control_plane/coordination/controller.rs:988` (`prepare_select`) |
| `rebalance` | 顶层必选 | `rebalance != false` 且存在活跃/暂停候选且 epoch 变化时 | `false`；Python 返回 `RebalanceAction(branch_id, pause \| resume \| preempt)` 列表 | `src/control_plane/speculative_tree/actions.rs:1365` (`complete_rebalance`) |
| `extent` | 规则级 | 候选非 `Blocked` 状态下每次动作前 | 硬上限 `max_steps` / `stop_at`；未命中时调 Python 返回 `Extent.CONTINUE \| STOP` | `src/control_plane/coordination/controller/action_policy.rs:146` (`perform_before_action`) |
| `predict` | 规则级 | Chance 被 `select` 选中进入 `Running` 后 | `{draft: ...}`；Python 返回 `PredictBatch([Proposal, ...])` 或 `Abstain(reason)` | `src/control_plane/speculative_tree/actions.rs:1231` (`complete_predict`) |
| `launch` | 规则级 | Chance 进入 `Running` 且父调用尚未放行时 | `eager`（默认）/ `lazy` / `absent`；Python 返回 `bool`（可配 `independent: true`） | `src/control_plane/speculative_tree/actions.rs:2554` (`progress_chances`) |
| `effect` | 顶层 / 规则级 | 工具执行前（权威默认 `allow`，候选默认 `block`）；或 `ActionEffectHeld` | 模式字符串、`{tools, default, fs_write, net_access}`；Python 返回 `Effect.allow/deny/block/simulate` | `src/control_plane/coordination/controller/action_policy.rs:206` (`evaluate_tool_effect`) |
| `match` | 规则级 | 父分支静止于动作边界且候选待决；或会话工具池匹配 | `{exact: tool_calls \| tool_output}`；Python 返回 `Match.compatible/incompatible(...)` | `src/control_plane/coordination/controller.rs:1280` (`prepare_match`/`perform_match`) |
| `dispose` | 规则级 + 可选顶层 | 同父分支待决候选完成 `match` 并满足 `gather` 后 | `promote_or_discard`；Python 返回 `Dispose({branch_id: Promote \| Salvage \| Yield \| Wait \| Discard})` | `src/control_plane/coordination/controller.rs:1787` (`perform_cohort_dispose`) |
| `on_task_end` | 顶层可选 | 每轮 Task 结束时在后台线程异步触发（不阻塞树推进） | 接收 `task`/`authority_actions`/`speculations`/`meta`；每条 speculation 保留 `proposals` 列表及指向首条提议内容的旧字段 `prediction`，常配合 `record` 持久化统计 | `src/control_plane/coordination/execution.rs:782` |

### 契约与编译真值索引

- **输入白名单与上下文划分**：`src/control_plane/policy/decision.rs:7`（`ContextField`）、`:156`（`Decision` 定义各决策的必需主体参数、默认轻量上下文、可选按需上下文与作用域内注入字段）。
- **Python 强类型包装与输出原语**：`policy_lib/ascout_policy/schema.py`（输入包装 L206–1332，输出原语 `WithState`/`ForkTrigger`/`Admit`/`PredictBatch`/`ToolReuse`/`Promote`/`Salvage`/`Yield`/`Dispose` 等 L1355–1741）。
- **编译规范化与参数自动推导**：`src/control_plane/policy/compile.rs:1270`（`PolicyEngine::compile`）、`:1430`（`apply_sig` 按函数形参自动启用按需上下文与底层采集指标）、`:1611`（`normalize_slot` 负责从顶层 `files` 自动解析函数归属，禁止在单个决策下写 `file:`）。
- **输入输出强校验与快路径**：`src/control_plane/policy/contract.rs:263`（`validate_decision_result`）、`src/control_plane/policy/engine.rs:187`（`declarative_decision`）、`src/control_plane/policy/validation.rs:443-468`（`history` 形参必须配 `policy.yaml` 的 `history: {mode: transcript_tail, max_entries}`；`action_reads`/`action_writes` 形参必须配 `action_io_scope: since_chance | full`，且 `select`/`rebalance` 只能为 `full`）。

---

## 2. 触发时机与在途观测

### 三类触发路径

1. **动作前准入（同步边界）**：按 `rules` 声明顺序逐条检查静态过滤（`kind`、`name`/`names`、`max_depth`）与可选自定义 `admit`，**首条命中即停**，同一 `(branch_id, action_id)` 最多创建一个 Chance（`action_policy.rs:255`、`actions.rs:535-547`）。
2. **在途推理复查（`Admit.recheck(ms)`）**：`admit` 对 `model_inference` 返回 `Admit.recheck(ms)` 时，原推理立即放行，控制面登记定时器并在到期后调度 `EvaluateMidInferenceAdmit`（`actions.rs:576-590, 620-665, 749-782`）。可多次续约，直到某条规则准入或推理结束自动清理。
3. **Bash 语句级延迟分叉（`Admit.deferred(ForkTrigger(statement_offset))`）**：放行外层 Bash 时指定目标语句的 UTF-8 字节偏移（可用辅助函数 `policy_lib/ascout_policy/shell_split.py:32` 计算），Runtime 抵达该语句前静止写入者并创建一致快照，再经 `on_fork_point_reached` 建 Chance；未能命中或无法确认静止时自动退化为普通执行（`actions.rs:548-575, 671-747`、`src/runtime/backends/filesystem/execution.rs:402-433, 511`）。

### 在途与运行期观测面

所有上下文由 `ContextBuilder::build_at`（`src/control_plane/coordination/context.rs:39`）按声明按需组装：

- **在途流式推理**（仅 `admit` / `predict` 可选，`decision.rs:235-305`）：
  - `in_flight_inference`（`schema.py:1242`、`context.rs:247`）：含 `action_id`、`elapsed_ms`、`output_chars`、`output_tokens`、`approx_tokens`、`phase`（`thinking`/`text`/`toolcall`）与已出现的 `tool_names`。
  - `in_flight_content`：含 `thinking`/`text`/`toolcall` 增量正文。`source_truncated` 表示适配器或流式缓存已裁剪，`preview_truncated` 表示注入 Policy 时又裁剪；旧字段 `truncated` 为两者的逻辑或。控制面流式缓存每段最多 32 KiB。
- **历史、权威后缀与新鲜度**：
  - `history`：合并转录尾部与最近已完成动作，按时间截取 `max_entries`（`1..=64`，`controller.rs:2342`、`validation.rs:443`）。
  - `authority_suffix`（`context.rs:527`）：分叉后父分支已完成/在飞动作及按挂载 `publish` 属性分桶的写集。
  - `unchanged_overlaps` 与 `action_freshness`（`src/control_plane/speculative_tree/conflict.rs:123`）：结合 Runtime 路径内容比对，给出候选各动作的新鲜度状态（`fresh`/`tainted`/`unknown`）以及 RAW/WAW 依赖关系；探针丢失或越界时以 `truncated: true` fail-closed。
- **工具状态与树级延迟指标**：
  - 分支默认视图提供 `tool_counts`、`recent_actions`（最近 16 条，`messages.rs:476`），`extent` 可按需读取 `completed_tools`、`hook_count`、`active_time`、`resource_counters` 等。
  - 树级 `tool_latency` 按工具名维护滑动窗口（最多 32 工具桶 × 32 样本），提供 `count`/`p50_ms`/`p90_ms`/`last_ms`（`src/control_plane/speculative_tree/metrics.rs:7, 625`）。
  - 树级 `inference_load` 按模型维护最多 16 桶，提供 `in_flight`/`max_in_flight_ms`/`recent_count`/`recent_failures`/`p50_ms`/`p90_ms`/`last_ms`（`metrics.rs:699`）。
- **模型 token 与费用**：`model_usage` 返回当前 `branch` 与整棵 `tree`（拆分为 `total`、`authority`、`speculative`、`policy`、`speculative_discarded`）的调用次数、输入/输出/缓存读写 token 及美元费用（`speculative_tree/mod.rs:629`、`messages.rs:204`、`context.rs:303`）。
- **当前明确未提供的观测**：无 `logprobs`；无在途工具 stdout/stderr 实时流（`ActionProgress` 仅覆盖 `model_inference`）；Pi 流式阶段未上报精确 `output_tokens`（仅上报 `output_chars` 与 `approx_tokens = ceil(output_chars / 4)`，`instrumentation/pi/main.ts:760-775`）；无逐调用首 token 延迟（TTFT）指标。

---

## 3. 多分支发射与依赖模型

- **`PredictBatch` 多 Proposal 并行**：`predict` 可一次返回多个 `Proposal`，控制面为每个 `Proposal` 创建独立候选分支与隔离环境并行执行；无可预测内容时须显式返回 `Abstain`，非弃权空列表会触发 `policy_error`（`contract.rs:314`、`actions.rs:1231`）。
  - **带 `payload`**：直接注入假定工具输出，或传入 `{"kind": "predicted_tool_calls", "tool_calls": [...]}` 让候选跳过模型推理直接执行预估工具（`instrumentation/pi/main.ts:1352`）。
  - **省略 `payload`**：候选使用 `Proposal`（或 `predict.defaults`）指定的 `model`/`thinking`/`candidate_guidance` 自行推理；`Promote` 后自动恢复权威模型配置并剥离 `candidate_guidance`（`main.ts:1588-1595`）。
  - **`base_chance_id`**：省略时默认从父分支当前分叉点派生；设为 `"initial"` 时从任务初始快照派生（`controller.rs:542-575`）。
- **嵌套假设 `AssumptionSet`**：候选分支内再次命中 `admit`（受 `admit.include[].max_depth` 约束，`compile.rs:607`）会继承父分支未决假设并追加自身 `(chance_id, proposal_id)`（`candidates.rs:124`）。向全局 Authority 提交必须祖先假设全部已确认；内层候选只能先向持有相同未决假设集的直接父候选接受（`candidates.rs:365-415`、`chances.rs:382`）。
- **`eager` vs `speculative-first`（`launch`）**：
  - `eager`（默认）：`select` 选中后立即并行放行父调用（工具调用先打 `MarkEnvironment` 分叉基线，`actions.rs:1284-1305`）。
  - `lazy`（speculative-first）：挂起父调用让候选先行，仅当无候选或全部候选结算失败且未满足边界时回退放行一次（`actions.rs:2565-2571`）。
  - `absent`：永不放行原调用；编译期禁止与 `match.exact` 或 `authority_outcome` 混用（`compile.rs:1197-1215`）。
  - 自定义函数返回 `bool`（`false` 仅表示当前暂缓）；默认等待 `predict` 完成，设 `independent: true` 可并发求值（`actions.rs:2572-2581`）。
- **子树级联丢弃**：任一候选被丢弃或祖先假设被证伪时，`discard_candidate_subtree` 递归淘汰其整个后代子树，并将挂载其上的未终结 Chance 标记为 `Discarded(AncestorInvalidated)`（`candidates.rs:743`、`chances.rs:389`）。

---

## 4. 跨轮状态、记忆与工具复用

### `policy_state` 与跨运行持久化

- **分支便签 `policy_state`**：任何决策均可通过 `WithState(result, patch)` 增量更新所属分支的 `policy_state`（受管键 `delivered_results` 禁止策略直接写入，由控制面自动维护最近 32 条已交付的 `bash`/`read` 摘要，`validation.rs:707`、`actions.rs:2317`）。
- **继承与生命周期**：新候选创建时继承父分支的非候选私有键；`Yield(candidate_policy_state=...)` 写入候选独占键，既不回写父分支也不传给孙分支；分支丢弃时清空（`tree.rs:196, 422`、`actions.rs:2166`）。`policy_state` 在 `BranchRecord` 中标记为 `#[serde(skip)]`（`speculative_tree/mod.rs:397`），**仅随内存树在同 Session 多轮内有效，不跨进程持久化**。
- **跨运行持久化 `record`**：需跨进程/跨任务保存状态时，在 `policy.yaml` 声明 `record: true`（默认落在策略目录 `.state/records.json`）或 `record: {dir: ...}`，通过 `capabilities.record_read/write/delete/list` 原子读写（`compile.rs:1347`、`src/control_plane/policy/record.rs:7`）。

### `session_tool_reuse` 跨轮结果池

- **启用方式**：在规则的 `match:` 下声明 `session_tool_reuse: true`（控制面选用首条声明该标志的规则，`compile.rs:249, 1053`）。当主线 `model_inference` 返回工具调用且无活跃候选认领目标时，控制面触发 `SessionToolMatch`，经 `candidate.session_reusable_tools` 提供池中条目（`actions.rs:426-448, 973-1003`、`controller.rs:239-262`）。
- **入池条件与容量**：控制面 `session_reusable_tools` 为纯内存 FIFO 队列（`#[serde(skip)]`，容量 128，`speculative_tree/mod.rs:756`、`candidates.rs:535-595`）。仅当工具已完成、非复用产出、工作区写集完整且为空（忽略 `.git/index`、常见缓存目录及 `ignore_globs`），且（若来自候选）不与祖先及分叉后权威写集冲突时才入池。
- **冲突失效**：主线每完成工具执行（除非携带 `workspace_unchanged: true`）或发生 `Promote` 时，控制面按写集截断或与条目 `read_paths`/`read_dirs` 重叠（`reads_incomplete` 时遇任意写即失效，fail-closed）逐条清理（`candidates.rs:597-624`）。
- **双池边界**：控制面池仅保存最多 256 KiB 的文本预览与元数据；完整工具返回体由 Pi 侧 `RetainedToolResults` 单独缓存，上限 64 条且总计 ≤ 64 MiB（`instrumentation/pi/retained-tool-results.ts:3-29`），超出部分可能被 Pi 独立淘汰而回退到正常执行。

### `ToolReuse` 协议与限制

- **多源映射**：`ToolReuse(sources=[ToolReuseSource(action_id, branch_id?)], target_action_id, arguments?, output_position?)` 可引用本候选、同父兄弟候选或会话池中的单个/多个已完成工具结果，映射到主线当前 `model_inference` 产出的唯一 `target_action_id`（`acceptance.rs:6-48`、`candidates.rs:629-657`）。
- **完整复用 vs 组合复用**：省略 `arguments` 与 `output_position` 为完整复用（多源自动 JSON 打包）；若需接续命令或管道过滤，两者必须成对提供（`contract.rs:373-387`），`output_position` 支持 `before`（源输出在前、余下命令在后）、`after`（余下命令在前、源输出在后）、`pipe`（源输出经 stdin 喂给目标命令）。
- **当前工具限制**：`pipe` **仅允许目标工具为 `bash`**，且拼装输入 ≤ 32 MiB（`instrumentation/pi/main.ts:809-818, 1075`、`instrumentation/pi/tool-reuse.ts:27`）；`before` 要求源结果无错误（`main.ts:1081`）；若 Pi 扩展注册了 `tool_call` 或 `tool_result` 钩子，整批复用被跳过/拒绝（`main.ts:1516, 1543`）。

---

## 5. 分支处置谱系

所有待结算候选统一遵守**父分支边界静止触发**，按 `gather: immediate | all` 汇聚成批，经过三阶段单调管道（`rule.match >= rule.dispose >= global.dispose`），最终由控制面按固定优先级（`Promote` > `Salvage(model_output)` > 含文件写或工具复用的 `Salvage`/`Yield` > 纯通知 `Salvage`/`Yield` > `Wait` > `Discard`）机械裁剪，强制兜底 Single-Winner、Single-Writer、WAW/RAW 冲突剥离与 `target_action_id` 唯一性（`controller.rs:1787-2065`、`contract.rs:481-563`）。

| 意图 / 动作 | 终止候选 | 核心语义与可移交资产 | 关键约束与源码入口 |
|---|---|---|---|
| `Promote` | 接替父分支 | 全量接管会话与环境；常规晋升合入增量并恢复权威模型，已 `Yield`/重挂接候选走 `replace: true` 整环境与会话替换 | 需 `verdict == compatible`、`full_acceptance_eligible` 且满足延迟分叉后段无冲突（`candidates.rs:365-445`、`controller.rs:652-735`、`main.ts:1573`） |
| `Salvage` | 是 | 保留父会话，移交获准资产：（1）传入候选**真实已完成动作 ID** 时，Pi 接入层从候选历史克隆该步原生 **`(assistant toolCall, toolResult)` 消息对**（或模型纯文本回复）直接追加进主线对话历史（`instrumentation/pi/main.ts:1008-1021`、`session-tree.ts:76-88`），并同步移交获准的文件子集（省略 `files` 默认全量 `publish: true` 写入），其中工具消息对当前固定剥离 `assistant` 的 `text`/`thinking` 段（仅保留 `[call]`）；（2）仅传入合成键 `namespace:action_id` 且 `files: []` 时，退化为不追加原生消息的纯通知条目（`session-tree.ts:88-93`）；（3）工具复用（`reuse_tool_result`）；（4）`lazy` 边界 `model_output` | 不得越过 `match` 资产上限；`model_output` 与 `reuse_tool_result` 互斥（`contract.rs:409-425`、`controller.rs:2204-2305`） |
| `Yield` | 否 | 非终止交付资产或保持存活；支持 `authority_results` 反向同步父分支只读结果、`candidate_policy_state` 推进候选私有阶段、`model`/`thinking`/`candidate_guidance` 触发 `ContinueCandidate` 在原环境续跑、`survive_promotion: true` 跨常规晋升存活 | 候选已停止且无续跑配置及可复用资产时自动回收（`actions.rs:1724-1740, 2150-2200`） |
| `Wait` | 否 | 父分支停驻当前边界，等待候选产出新进展或停止后重走 `match -> dispose` | 仅 `!is_finished` 合法（`contract.rs:535-536`、`actions.rs:1994, 2059`） |
| `Discard` | 是 | 淘汰候选及其子树并释放环境资源 | `actions.rs:2201`、`candidates.rs:743` |
| `Preempt`（`rebalance`） | 标记抢占 | 立即暂停运行并释放并发名额供 `select` 使用，待父分支静止边界时以 `is_finished = true` 进入 `match -> dispose` 回收残余价值或丢弃 | `actions.rs:1365-1415`、`candidates.rs:241` |

---

## 6. 策略内模型调用与验证器

- **`policy_model_grant` 声明与约束**：在 `policy.yaml` 顶层声明 `decisions`（非空不重复）、`models`（`provider/model` 格式）、`max_requests`（`1..=16`）与 `timeout_ms`（`100..=300_000`）（`compile.rs:663`、`validation.rs:387`）。获授权决策的 Python 函数声明 `capabilities` 形参并调用 `capabilities.model_complete({"provider", "model", "prompt", "max_tokens"})`（`runner.py:191`）。
- **执行边界**：控制面强制检查 `prompt` 的 UTF-8 字节数（`policy_model_grant.max_prompt_bytes` 默认 128 KiB，可配 1 KiB 至 2 MiB）、`max_tokens` 在 `1..=1024`、模型在授权列表内以及预算/截止时间（`engine.rs:117-147`）；经宿主通道以 `maxRetries: 0` 调用并计入 `tree_usage.policy`（`controller.rs:958`、`instrumentation/pi/main.ts:1685`）。离线模式（`PolicyEngine::offline()`）屏蔽模型与 `record` 能力（`engine.rs:103`）。
- **独立 / 异步验证器挂接方式**（当前无独立外部 validator 进程协议，支持两类模式）：
  1. **决策内同步验证 / 草稿预测**：给 `match` 或 `predict` 授予 `policy_model_grant`，在决策求值内调 `model_complete`（worker 使用独立 16 线程 `model` 线程池且支持取消，不阻塞纯本地决策，`runner.py:212`）。参考：`assets/policy/tomasullm/decisions.py`、`assets/policy/coding/verification.py`。
  2. **候选内异步独立验收**：候选完成探索与试改后，在 `dispose` 中返回 `Yield(model=..., thinking=..., candidate_guidance=..., candidate_policy_state={'phase': 'acceptance'})`，让候选在原隔离环境内异步执行无工具独立验收轮次，不阻塞主线；下一静止边界再由 `match` 读取验收结论决定 `Promote` 或 `Salvage`。参考：`assets/policy/coding/model_explore.py:276-365`。

---

## 7. 副作用、隔离与能力声明

- **`policy.yaml` 顶层声明项**（`compile.rs:519`）：
  - `requires.models` 与 `requires.runtime_features`（如 `net_isolation`、`branch_environment` 等）：启动期由 `confirm_models`（`execution.rs:298`、`compile.rs:928`）与 `confirm_runtime`（`session.rs:108`、`compile.rs:935`）强校验，任一不满足即拒绝启动。
  - `runtime`：可选指向 Runtime 配置文件，加载期经 `confirm_backends` 核对所有声明的后端 ID 均可用（`compile.rs:951`）。
  - `ignore_globs`：从 `action_reads`/`action_writes`、新鲜度判定、延迟分叉后段写集及会话工具池中过滤噪声路径（`compile.rs:1680`、`context.rs:333`、`conflict.rs:117`）。
- **`effect` 工具与域双层规则**：顶层 `effect` 约束权威分支（工具默认 `allow`），规则级 `effect` 约束候选分支（工具默认 `block`）；同时支持 `tools` 精确表、`default`、Python 自定义函数与 `fs_write`/`net_access` 域规则（支持按 `domain`/`method` 条件匹配），**工具放行不覆盖域约束**（`compile.rs:196-235, 1087`、`protocol/contract.rs:90-147`）。候选执行期触发域拦截产生 `ActionEffectHeld` 时，若规则绑定了自定义 `effect` 函数会异步回调裁决，否则默认 `Discard`（`execution.rs:1179`、`controller.rs:445`）。
- **Runtime 保护降级契约**：`EffectOptions::tools` 根据 `RuntimeCapabilities.effect_protection`（`fs_cow`/`fs_intercept`/`net_intercept`/`eec`，`protocol/contract.rs:149`）计算 `block_detail`；缺少所需保护（如隔离写缺 `fs_cow`、写/网约束缺对应拦截或 `simulate` 缺 `eec`）时强制降级为 `Blocked(EffectGate)`，绝不静默放行未受保护的副作用（`compile.rs:218-235`、`action_policy.rs:206-248`）。

---

## 8. 校验、调试、代表策略与已知边界

### 校验与离线调试命令

CLI 入口位于 `src/bin/ascout-control-plane/policy_cmd.rs:13`：

- `ascout policy check <policy.yaml> [--evidence <run_dir|evidence_dir>] [--json]`：离线编译校验 + 控制面物理裁剪探针 + 逐规则的新鲜度（`fresh`/`tainted`/`unknown`）、已占目标拒绝、内部 ID 重命名等价性与输出扰动灵敏度检查（`src/control_plane/coordination/policy_eval/check.rs:47`）。
- `ascout policy compile <policy.yaml> <artifact.json>` / `evaluate <path> <[rule/]decision> <input.json|->`：单点离线编译与沙箱决策求值。
- `ascout policy calibrate <run_dir>` / `compare <run_dir> --candidate <policy.yaml> [--baseline ...] [--rule ...] [--decision ...] [--holdout]`：基于真实运行证据回放对比策略差异（`--holdout` 仅输出聚合统计，不泄露单条样本）。

### 代表策略参考

| 策略目录 | 演示的核心能力 |
|---|---|
| `assets/policy/coding/`（`policy.yaml` / `specagent.yaml`） | 四规则编排、顶层全局 `dispose` 去重、`session_tool_reuse: true`、`Yield` 独立验收与 `survive_promotion`、`lazy` 只读交接 |
| `assets/policy/test_ahead/`（`policy.yaml` / `early_modify.yaml`） | 模型推理前预跑验证、`action_freshness` 新鲜度判定与工具输出复用 |
| `assets/policy/tomasullm/` | `max_depth: 3` 嵌套 `AssumptionSet`、`policy_model_grant` 观察草稿、`tool_latency` 加权 `select` |
| `assets/policy/verification/`、`model_explore/`、`readonly_handoff/`、`baseline_verification/`、`nle/`、`serial-baseline/` | 单规则最小参考（Bash 延迟分叉辅助、只读探索、NLE `ToolContext`、串行基线） |

### 当前源码实锤的已知边界清单

1. **单轮推理/单动作最多准入一次**：`admit` 按规则顺序命中首条即停，同一 `(branch_id, action_id)` 至多创建一个 Chance；`Admit.recheck` 仅对 `model_inference` 生效且首次准入后不再续约（`action_policy.rs:255`、`actions.rs:535-547, 611-665`）。
2. **文本预览默认上限 256 KiB**：适用于 `history`、`candidate_results`、`authority_suffix`、`session_reusable_tools` 和 `InFlightContent` 的文本预览。流式正文在生成预览前仍受每段 32 KiB 缓存上限约束；`user_task` 单条 prompt 另有 6000 字符上限。
3. **非 `bash` 无 `pipe` 复用与扩展钩子限制**：`ToolReuse` 的 `output_position: "pipe"` 仅允许目标工具为 `bash` 且输入 ≤ 32 MiB；`before` 要求源无错误；Pi 扩展若注册了 `tool_call`/`tool_result` 钩子则整批禁用工具复用（`instrumentation/pi/main.ts:809-818, 1075-1081, 1516, 1543`）。
4. **复用仲裁门内无法打断已放行主线工具**：`ToolReuse` 仅在 `model_inference` 结束后的 `result_arbitration` 门释放前生效，无法中途取消或替换已开始执行的主线工具（`instrumentation/pi/main.ts:969-975, 1070-1076, 1515-1530`、`candidates.rs:460-480`）。
5. **观测缺口**：无 `logprobs`；无在途工具 stdout 实时流；Pi 在途推理不上报精确 `output_tokens`（仅 `approx_tokens`，`instrumentation/pi/main.ts:760-775`）。
6. **内存态与容量限制**：`policy_state` 与 `session_reusable_tools` 均为 `#[serde(skip)]` 纯内存态，不跨进程持久化；会话池控制面 128 条而 Pi 原文池 64 条 / 64 MiB，且仅缓存无工作区写入的纯净工具（`speculative_tree/mod.rs:397, 756`、`candidates.rs:535-595`、`instrumentation/pi/retained-tool-results.ts:25`）。
7. **Python Worker 与模型调用硬限**：仅支持同步、顶层、无装饰器的 Python 函数（禁 async/generator、`*args`/`**kwargs`）；源码上限 128 文件 / 1 MiB、IPC 单帧 ≤ 8 MiB、JSON 嵌套 ≤ 32 层、默认决策超时 5s、`history.max_entries` `1..=64`、`policy.yaml` 禁 anchor/alias/tag/merge key；`policy_model_grant` 限 `max_requests` `1..=16`、`timeout_ms` `100..=300_000`、`max_prompt_bytes` 默认 128 KiB、可配 1 KiB 至 2 MiB，`max_tokens` `1..=1024` 且 `maxRetries: 0`（`policy/mod.rs:15`、`engine.rs:49, 133-147`、`validation.rs:246, 358, 387, 443`、`runner.py:83-112`、`main.ts:1685`）。
8. **延迟分叉前提限制**：`ForkTrigger` 仅支持 `bash` 且要求 `statement_offset > 0`；延迟分叉候选要 `Promote` 须后段写集完整且为空（或与候选 I/O 无交集且无在飞工具），遇写集缺失或截断一律 fail-closed（`protocol/contract.rs:437`、`actions.rs:715`、`candidates.rs:420`）。
9. **`Salvage` 原生消息剥离推理文本**：`Salvage` 追加原生 `(toolCall, toolResult)` 消息对时当前固定剥离候选 `assistant` 的 `text`/`thinking` 段，仅保留 `[call]`（`instrumentation/pi/main.ts:1016-1017`）。

---

## 9. Wave C 能力补充索引

- **预览与模型授权**：文本预览默认 256 KiB、可配置最高 2 MiB；`source_truncated` 与 `preview_truncated` 分开表示来源裁剪和注入裁剪。`policy_model_grant.max_prompt_bytes`、`embed_models` 与 `capabilities.model_embed` 的约束分别见 `src/control_plane/coordination/context.rs`、`src/control_plane/policy/engine.rs`、`src/control_plane/policy/compile.rs`。
- **record 与任务帧**：默认记录写入 `<runs_dir>/policy_state/<policy>/runs/<run_id>.json`，读取支持 `run`、`latest`、`all`；`on_task_end` 保留完整 `proposals`。帧预算为 16 KiB、64 KiB、8 MiB，入口见 `src/control_plane/policy/record.rs`、`src/control_plane/coordination/execution.rs`、`policy_lib/ascout_policy/runner.py`。
- **实时控制与预测**：`Admit.recheck(ms)`、`SessionReusableTool.started_at_ms`、只读 `predict`、流式 `rebalance` 的 `in_flight_inference`/`in_flight_content`、节流唤醒和单步 token 用量，见 `src/control_plane/speculative_tree/actions.rs`、`src/control_plane/coordination/context.rs`、`src/control_plane/speculative_tree/metrics.rs`。`match` 可读取与 `PredictBatch` 同批的 `sibling_outputs`，见 `src/control_plane/coordination/controller.rs`。
- **交付与工具复用**：`ToolReuse.derived_output` 支持字符串和结构化工具结果；`ToolReuse` 也可在权威分支停在 `launch: lazy` 的 `tool_execution` 边界时结算单个工具调用，Pi 保留来源存在性检查并在 `instrumentation/pi/main.ts:1082` 生成 `ToolResultMessage`；`Salvage` 的 `include_assistant_text`/`include_thinking` 由 `src/control_plane/speculative_tree/acceptance.rs:93` 转发到 Pi；`Discard(notification=...)` 在 `src/control_plane/speculative_tree/actions.rs` 交付轻量通知后释放候选。

## 相关文档

- [心智模型](../mental-model.md)：全局概念与三侧责任边界
- [Policy Decisions 设计](../design/policy-decisions.md)：九类决策的目标语义与单调结算模型
- [效果管理设计](../design/effect-management.md)：外部效果拦截、模拟重放与降级语义
- [Branch 语义设计](../design/branch-semantics.md)：分支生命周期、可见性与 single-winner 语义
