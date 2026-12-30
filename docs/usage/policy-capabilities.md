# AScout Policy 能力说明

本文面向 Policy 作者与运维人员，说明当前已经落地的策略能力、配置边界和验证入口。字段契约与类型以 `src/control_plane/policy/decision.rs`、`policy_lib/ascout_policy/schema.py` 及对应源码为准，本文不重复抄录完整 schema。

## 1. 决策面与运行闭环

AScout 在控制面统一求值 `admit`、`select`、`rebalance`、`extent`、`predict`、`launch`、`effect`、`match`、`dispose` 九类决策，并支持任务结束回调 `on_task_end`。声明式规则和内建模式在控制面内存中求值，自定义函数在受控 Python worker 中求值。Instrumentation 只使用控制面编译出的静态过滤结果，动作生命周期仍由控制面接收。

一次典型闭环如下：动作前由 `admit` 登记 Chance，`select` 分配候选名额；`predict` 生成 Proposal，`launch` 决定是否放行权威动作；候选执行期间受 `extent`、`effect`、`rebalance` 约束；父分支停在动作边界后，候选依次经过 `match` 与 `dispose`。

源码入口按模块查看：`src/control_plane/coordination/controller`、`src/control_plane/speculative_tree/actions`、`src/control_plane/policy/decision.rs`、`policy_lib/ascout_policy/schema.py`。

## 2. 触发、复查与在途观测

`admit` 按规则声明顺序检查静态过滤和自定义函数，同一动作最多由一条规则创建 Chance。对正在进行的模型推理，策略可以返回：

- `Admit.recheck(ms)`：等待指定时间后再次检查，当前检查不创建 Chance。
- `Admit.admit_and_recheck(ms)`：立即创建 Chance，同时安排后续复查。

单次在途模型推理允许在有界上限内多次复查，并依次创建多个 Chance。推理结束、复查失效或结果迟到时，控制面清理相应等待；迟到结果自动丢弃。

Bash 还支持通过 `Admit.deferred(ForkTrigger)` 在指定语句边界创建延迟分叉。无法唯一定位语句、语句被跳过或运行时无法确认写入者静止时，动作退化为普通执行。

策略可在 `admit`、`predict`、`rebalance` 按需声明 `in_flight_inference` 和 `in_flight_content`。存在活跃候选或暂停候选 `Blocked(Rebalanced)` 时，权威的新流式进展会唤醒 `rebalance`，由策略决定暂停、恢复或抢占。Pi 流式 `output_tokens` 按模型提供商是否在流式分片中返回 usage 而可选提供（未返回时为 `None`，始终提供 `output_chars` 与 `approx_tokens`），也不提供 `logprobs` 或在途工具 stdout/stderr 流。

流式数据有两类截断标记：`source_truncated` 表示适配器或流式缓存已经截断源输出，`preview_truncated` 表示控制面注入策略前截断了预览；`truncated` 只表示两者任一发生。控制面文本预览默认 256 KiB，可配置的上限为 2 MiB。

## 3. 候选、预测与同批输出

`predict` 返回一个非空 `PredictBatch` 或显式 `Abstain`。每个 Proposal 都可携带假定输出、模型配置或候选提示词。多个 Proposal 会在隔离候选中并行执行；候选可以通过 `candidate.sibling_outputs` 读取同一个 `PredictBatch` 内其他兄弟 Proposal 的输出。

省略 Proposal 的 `payload` 时，候选自行调用模型；设置 `base_chance_id` 可指定候选从当前分叉点或任务初始状态派生。候选再次触发 `admit` 时会继承未决假设集合，只有满足祖先假设约束的结果才能继续向上接受。

## 4. 状态、记录与工具池

`policy_state` 是分支内存状态。候选创建时继承父分支的普通状态；`Yield(candidate_policy_state=...)` 只更新候选私有状态。它随内存树生命周期存在，不跨进程持久化。

需要跨运行保存数据时使用 `record` 和 `capabilities.record_read/write/delete/list`。默认记录路径为 `<runs_dir>/policy_state/<policy>/runs/<run_id>.json`。读取支持 `scope="run" | "latest" | "all"`，`record_list` 支持 `run | all`。`record_delete` 删除不存在的键时不会创建空文件。

声明 `session_tool_reuse` 后，控制面维护跨轮工具池 `session_reusable_tools`。池中条目包含 `started_at_ms`，只接收完成、无不安全工作区写入且通过新鲜度与冲突检查的结果。工具池保存有限文本预览和元数据；Pi 侧另有结果缓存，缓存淘汰后会回退正常执行。

`PendingChance` 保留原始 `tool_name` 与 `arguments`。`ToolReuse` 可引用候选、同批兄弟或会话工具池中的结果，并可携带 `derived_output`。`lazy` 的权威工具边界也可以结算单个工具结果。工具复用仍受 `match` 的资产上限、目标唯一性、错误状态、新鲜度、工作区冲突和 Pi 扩展钩子约束。

## 5. 分支处置与复用

候选在父分支动作边界静止后经 `match` 和 `dispose` 结算。控制面强制维护单赢家、单写者、WAW/RAW 冲突剥离和 `target_action_id` 唯一性。

- `Promote` 接管候选会话和环境，前提是兼容裁决及实际接管条件成立。
- `Salvage` 保留父会话并交付获准的模型输出、工具结果、文件或复用映射。
- `Yield` 交付资产并让候选继续存活，可同步父分支只读结果或更新候选私有状态。
- `Wait` 只允许未完成候选等待后续进展。
- `Discard` 淘汰候选子树并释放资源，可带非空 `notification` 向父侧交付轻量通知。

`DeliveredResult` 支持可选的 `include_assistant_text` 与 `include_thinking`。这两个选项只能单调减少交付内容，控制面会校验其不能扩大已批准资产。`ToolReuse` 支持 `derived_output`，也支持 `lazy` 工具边界复用。`effect` 的默认上下文包含 `workspace`，策略可以据此判断工作区边界。

## 6. 策略内模型与 Embedding

`policy_model_grant` 限制策略可调用的模型、决策范围、请求数、超时和提示词大小。`max_prompt_bytes` 默认 128 KiB，允许的上限为 2 MiB。策略模型调用通过 `capabilities.model_complete` 完成，并计入策略用量预算。

`capabilities.model_embed` 的协议校验接受 `input`，同时兼容 `prompt`。当前 Pi 宿主尚未接入真实 embedding 后端，宿主提供的 `embed` 为 `None`；现阶段只通过宿主模拟回调验证协议和策略行为。

离线策略检查不会真实调用模型，也不会访问持久化记录。模型与记录能力的真实边界由宿主能力声明和策略授权共同决定。

## 7. 外部效果与能力边界

`effect` 同时约束工具、文件写入和网络访问。顶层规则约束权威分支，规则级配置约束候选分支；工具许可不覆盖文件和网络域约束。运行时缺少所需隔离或拦截能力时，控制面将动作降级为受保护的阻断状态。

策略不能绕过 Branch 状态、未决假设集合、单赢家与单写者边界、效果门控、并发预算或能力契约校验。`action_reads`、`action_writes`、新鲜度和冲突证据缺失时按 fail-closed 处理，不能把空集合解释为“没有读写”。

## 8. 任务结束、验证和参考策略

`on_task_end` 在任务结束时接收完整且有序的 `proposals` 以及结构化任务、权威动作、speculation 和元数据字段。worker IPC 帧在 8 MiB 预算内有界截断，超出预算的数据不会无限增长。

验证入口是：

```text
ascout-control-plane policy check <policy.yaml> --json
ascout-control-plane policy compile <policy.yaml> <artifact.json>
ascout-control-plane policy evaluate <path> <[rule/]decision> <input.json|->
```

`policy check` 会执行离线编译、正例准入、物理处置裁剪、新鲜度、目标占用、内部 ID 重命名等价性和输出扰动检查。代表策略位于 `assets/policy/`，包括 `coding`、`specagent`、`sherlock`、`swan`、`paste`、`tomasullm`、`cost_aware`、`spec_actions` 和 `spec_memory`。

策略实现的主要源码位置是 `src/control_plane/policy/runner.py`、`src/control_plane/policy/record.rs`、`src/control_plane/coordination/context.rs`、`src/control_plane/coordination/execution.rs`、`src/control_plane/speculative_tree/acceptance.rs`、`src/control_plane/speculative_tree/actions.rs`、`instrumentation/pi/main.ts` 和 `policy_lib/ascout_policy/schema.py`。

## 相关文档

- [心智模型](../mental-model.md)
- [Policy Decisions 设计](../design/policy-decisions.md)
- [效果管理设计](../design/effect-management.md)
- [Branch 语义设计](../design/branch-semantics.md)
