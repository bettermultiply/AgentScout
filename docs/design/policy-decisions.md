# Policy Decisions

## 1. 概述与决策模型

Policy Decision 是 Policy 针对投机执行作出的可替换选择。九类决策语义定义在抽象模型 **Edge** 上，运行时作用于通过 `admit` 的 **Chance**，并由 **Branch** 承载具体执行：

```text
S = (admit, select, rebalance, extent, predict, launch, effect, match, dispose)
```

- **全局调度**：`select`（待选 Chance 选择）与 `rebalance`（运行中工作调度）位于 Policy 顶层。
- **局部规则组**：其余七类 Decision 组织在按顺序声明的命名 `rules` 中。一个待决操作至多创建一个 Chance，由首个通过 `admit` 的规则组决定并绑定其 `rule_name` 供后续局部决策使用。
- **作用状态**：Chance 由 `ChanceStage`（`Pending`、`Running`、`Resolving`、`Accepted(proposal_id)`、`Discarded(reason)`）与并行 `AuthorityState`（`NotRequested`、`Fetching`、`Arrived`、`Unavailable`）刻画；Branch 由 `BranchStatus`（`Running`、`Blocked(reason)`、`Finished`、`Promoting`、`Promoted`、`Discarded`）与 `CleanupState` 刻画。`extent`、`effect` 与 `rebalance` 可将 Branch 暂置为 `Blocked`，`launch` 不取消已创建的 Proposal 或 Branch。

九类 Decision 统一由 control plane 求值。Instrumentation 使用控制面编译并下发的无状态静态过滤表。无需裁决或结算的动作可直接通过执行前拦截，省去这一次控制通信；真实执行事实仍照常上报。

| Decision | 决定内容 | 主要阶段 |
|---|---|---|
| `admit` | 该边界是否准入待选集合（静态条件与可选 `check`） | 待选准入 |
| `select` | 在当前有效待选 Chance 间选择现在启动哪些 | 启动选择 |
| `rebalance` | 对运行或暂停中的候选执行暂停、恢复或抢占 | 过程执行 |
| `extent` | 单个候选过程推进幅度及停等裁决的时机 | 过程执行 |
| `predict` | 生成哪些 Proposal 及候选推理配置 | 预测生成 |
| `launch` | 是否及何时放行 Chance 对应的真实调用 | 启动选择、真实放行 |
| `effect` | 投机中产生外部效果的处理纪律 | 过程执行、处置提交 |
| `match` | 判定 Proposal 与验证依据兼容或可接受的条件 | 验证 |
| `dispose` | 裁决、取消或停止后的处置意图 | 处置与提交 |

Policy 可在 YAML 中为各 Decision 函数配置独立算法参数（不设全局共享参数），且依存关系必须显式声明。Policy 也可退化为纯顺序策略；启用 AScout 不承诺必然加速。

### 可选分支与运行指标

在 `policy.yaml` 顶层用 `metrics: [action_writes, action_reads, action_net_accesses, tool_latency, inference_load]` 或在具体 Decision 的 `inputs` 中声明对应 `context.<metric>`（声明 `context.action_freshness` 自动启用 `action_reads` 与 `action_writes`）按需开启指标；未启用时不收集、不注入对应 `context` 字段。分支级动作指标（`action_writes`、`action_reads`、`action_net_accesses`）按当前 Decision 对应的分支统计（`match` / `dispose` 中 `action_writes` 与 `action_reads` 指向候选分支），只包含该分支创建后已结束的动作，不继承祖先统计，也不因接受其它分支的结果而合并计数；延迟与推理负载指标（`tool_latency`、`inference_load`）在树范围内聚合。

- `context.action_writes` 包含按受管隔离挂载根路径（`isolated_paths` 建立的沙箱内目标挂载点 `target`，如 `"/workspace"`、`"/tmp"`、`"/home/u/.cache"`）分桶的累计汇总 `mounts`（仅保留有记录写入的挂载点，每项含 `publish` 布尔标记与累计去重排序的 `paths`）、按结束顺序排列的 `by_action`（每项含 `action_id`、按挂载分桶的 `mounts: { "<target>": { "paths": [...] } }` 与 `truncated`）以及累计 `truncated`。嵌套子挂载按最内层（最长挂载根路径前缀）归属；所有路径统一使用沙箱内规范化绝对路径。启用但没有完成动作或未产生写入时 `mounts` 为空对象。后端不能可靠归属或只得到部分路径时会标记 `truncated: true`，不能将空 `mounts` 解释成没有写入。它不是审核记录，也不单独授权提交路径。
- `context.action_reads` 结构与 `context.action_writes` 完全对称，包含按受管挂载根路径分桶的累计汇总 `mounts`（仅保留有记录读取或目录列举的挂载点，每项含 `publish`、`paths` 及非空时才出现的 `dir_listings`）、`by_action`（每项含 `action_id`、`mounts: { "<target>": { "paths": [...], "dir_listings"?: [...] } }`、`truncated`）和累计 `truncated`。`paths` 中不带尾 `/` 的路径表示精确文件读取，以单个 `/` 结尾的路径（根目录为 `"/"`）表示自动折叠后的目录子树前缀（匹配该前缀下的任意路径）；`dir_listings` 为不带尾 `/`（根目录为 `"/"`）的目录路径列表，表示该动作列举了对应目录的直接子项（仅当写路径的直接父目录等于该目录时冲突，与 `paths` 中带尾 `/` 的折叠子树前缀区分）。非受管只读系统路径不记入挂载桶；无内核拦截能力或事件丢失/超限时标记 `truncated: true`。
- `context.action_net_accesses` 按分支统计已结束动作受管网络访问的汇总与 `by_action` 明细及 `truncated` 标记。
- `context.tool_latency` 与 `context.inference_load` 在树级统计：前者按工具名记录近期调用耗时样本与分位数（如 `last_ms`、`p50_ms`），后者汇总当前 `total_in_flight` 及按模型分桶的 `in_flight`、`max_in_flight_ms`、`recent_count`、`recent_failures` 与耗时分位数。

### 统一决策输入与共享 `context` 模型

九类 Decision 采用同构的两层只读输入结构：**各 Decision 专属的必需决策对象 + 共享只读 `context`**。`context` 中的字段按真实代价划分为两类，并由控制面按 Decision 白名单在编译期与运行期双重校验：

- **默认轻量上下文**：零额外采集成本且体积小，由控制面 `ContextBuilder` 统一提取并按各 Decision 职责默认提供：
  - `context.user_task`：小对象 `{"prompts": [...]}`，按轮次有序保存当前树中用户提交的任务描述，供 `effect`、`match`、`dispose`、`predict`、`admit.check` 等需要意图判断的决策点读取。
  - `context.branch`：当前分支摘要（`branch_id`、`is_candidate`、`assumption_depth`、`steps_completed`、`tool_counts`、`recent_actions`）。
  - `context.workspace`：当前工作区路径。
  - `context.runtime`：只读运行时能力描述（`tools`、`features`、`models`），与 Python 函数第三个可调用代理参数 `capabilities`（如 `capabilities.model_complete`）分离。
  - `context.policy_state`：树托管的可继承分支策略便签。
- **按需声明上下文（`inputs: [context.<field>]`）**：仅当存在采集开销、较大传输体积或调度隔离语义时才通过各 Decision 独立的 `inputs` 白名单按需注入，互不跨 Decision 耦合：
  - `context.authority_suffix`（开放给 `match` / `dispose`）：从分叉点起权威主线的完整后缀，包含 `fork_operation_id`、`completed_actions`、`active_actions`、`truncated`，以及启用 `action_writes`（或存在过继继承的未闭合写入）时同构按挂载分桶的 `action_writes`（合并后缀已完成动作写入与过继继承的未闭合写入）。其中每条动作统一采用 `{ action_id, kind, name, status, input, output }` 格式（覆盖 `model_inference` 与 `tool_execution`，`active_actions` 省略 `status` 与 `output`）。
  - `context.authority_outcome`（开放给 `match` / `dispose`）：当前 Chance 对应权威操作的完整真实输出。
  - `context.candidate_results`（开放给 `match` / `dispose`）：候选分支已产出的动作与结果列表。
  - `context.history`（开放给 `admit.check` / `predict` / `effect` / `match` / `dispose`）：分支对话与动作尾部历史（支持独立配置 `history: {mode: transcript_tail, max_entries}`）。
  - `context.scheduling`（`select` / `rebalance` 默认提供，`predict` / `launch` 按需开放）：全局调度视图。
  - 细粒度进度与运行指标（`context.hook_count`、`context.active_time`、`context.resource_counters`、`context.result_facts`、`context.semantic_facts`、`context.action_writes`、`context.action_reads`、`context.action_net_accesses`、`context.tool_latency`、`context.inference_load`；其中 `context.action_writes` 与 `context.action_reads` 亦开放给 `match` / `dispose` 读取候选分支数据）。
  - `context.unchanged_overlaps` 与 `context.action_freshness`（开放给 `match` / `dispose`；在 `dispose` 中与 `action_writes`、`action_reads` 一并挂载在每个 `DisposeCandidate` 条目上）：前者默认 `{"files": [], "dirs": []}`，当候选读集合与权威后缀写集合相交时由控制面按需调用 `ComparePaths` 填入内容未变的文件和直接子项未变的目录；后者基于读写集合、过继未闭合写与 `unchanged_overlaps` 计算候选各动作的 `fresh` / `stale` 状态及依赖传播。
  - 在途模型推理观测（开放给 `admit.check` / `predict`）：`context.in_flight_inference` 含 `action_id`、`elapsed_ms`、`output_chars`、`output_tokens`、`approx_tokens`、`phase`（`thinking`、`text` 或 `toolcall`）和 `tool_names`（按工具名首次出现的顺序，每个调用块记录一次）。`context.in_flight_content` 含独立的 `thinking`、`text`、`toolcall` 字符串，任一字段被截断时 `truncated` 为 `true`。无进度时 `phase` 为 `null`、`tool_names` 为空列表，缺失的内容字段为空字符串；在推理尚未启动的 `BeforeAction` 边界（$t=0$）返回 `null`，推理途中唤醒与 `predict` 时返回同一时刻快照。
  - 模型累计消耗（开放给 `admit.check` / `select` / `rebalance` / `extent` / `predict` / `launch`）：`context.model_usage` 返回 `{"branch": UsageTotals, "tree": {"total", "authority", "speculative", "policy", "speculative_discarded"}}`；其中 `total = authority + speculative + policy`，`speculative_discarded` 为 `speculative` 中已进入 `Discarded` 分支的子集，每项 `UsageTotals` 含 `calls`、`input_tokens`、`output_tokens`、`cache_read_tokens`、`cache_write_tokens`、`total_tokens`、`cost_usd`、`cost_missing_calls`（`rebalance` 活跃/暂停候选与 `context.scheduling.active_branches` 复用同一 `usage` 子对象）。

## 2. 九类 Decision

### 2.1 `admit` - 是否进入待选集合

control plane 在待决边界按规则组声明顺序检查完整过滤条件：`include.some(match) && !exclude.some(match)`（`include` 为空拒绝全部；省略 `exclude` 视为空；`exclude` 优先；空条目 `{}` 匹配任意边界）：

| 字段 | 匹配规则 |
|---|---|
| `kind` | 匹配 `op.kind`（如 `model_inference`），`tool` 匹配任意工具执行 |
| `name` / `names` | 匹配 `op.name`（字符串或列表） |
| `max_depth` | 匹配 `state.assumption_depth < max_depth`（`0` 禁止投机，`1` 仅限权威主线，`2` 允许嵌套一层） |

完整过滤条件通过后，若未配置 `admit.check` 则直接准入。Python 策略可返回布尔值（或 `{"admit": bool}`）立即准入或跳过，也可返回 `{"admit": false, "recheck_after_ms": <int>}` 对运行中的模型推理续约复查。复查不暂停权威推理；首次准入后不再续约，迟到的决策不再生效。

对于 Bash，策略还可返回 `{"admit": true, "fork_trigger": {"statement_offset": 24}}`。偏移从原始 Bash 源码的首字节起计，以 UTF-8 字节为单位，指向目标语句的首字节。一次工具调用仍只产生一个 Action，Bash 源码原样运行。Runtime 只在支持的前台简单语句序列中触发。外层 Bash 必须实际抵达所选语句，且 Runtime 必须在程序启动前确认这次启动来自该语句。触发标记不会通过新增环境变量或额外文件描述符传给启动后的目标程序。跳过的语句、同一行上无法区分的相同调用、未知语法或缺失的进程证据都让命令照常执行。Runtime 只有在 cgroup 确认写入者静止后才创建一致快照。无法确认静止或无法投递的快照不产生 Chance。触发后沿用已有 Chance 和结算流程，候选能否推理、读、写由策略决定。晋升要求权威自快照起的写集完整且为空。依赖读写证据的结果复用遇到缺失证据或冲突时不得执行。Policy 可在顶层 `requires` 声明所需的模型与 Runtime 特性，由宿主在加载期校验。

Instrumentation 使用 `kind` 和 `name` / `names` 保守筛选上报；`max_depth` 与首个通过的规则组由控制面根据树中事实判定。

### 2.2 `extent` - 单个过程推进幅度

```text
extent(progress, context) -> stop | continue
```

规则组可声明正整数 `max_steps`（已完成轮次硬上限）或 `stop_at`（指定动作前停止）。控制面以 Speculative Tree 维护的分支进度先校验声明边界，未命中且绑定自定义函数时再求值函数（无函数则 `continue`）。当运行已被 effect / rebalance 等阻塞时不再检查 `extent`。

`progress` 必需字段与 `context` 可选指标包括：
- **必需**：`steps_completed`（从 0 起算轮次：一次模型推理及其工具批次为一轮，纯文本推理或 `predicted_tool_calls` 批次各计一轮）、`phase`（`model_inference` / `tool_execution` / `nle_action`）。
- **可选**：`user_task`、`hook_count`、`active_time`、`resource_counters`、`result_facts`、`semantic_facts` 及启用的分支/树级运行指标与 `model_usage`。

动态求值收敛为三类谓词的逻辑或：`extent_reached = progress_stop OR utility_stop OR semantic_stop`。到达 `extent` 表示暂停等待裁决，不直接等于丢弃。

### 2.3 `predict` - 生成哪些 Proposal

```text
predict(predict_input) -> ProposalSet
```

- **必需输入**：`chance`、`assumption_set`、`context`（默认含 `user_task`、`branch`、`workspace`、`runtime`、`policy_state`）；**可选**：`context.history`、`context.scheduling`、分支/树级运行指标、在途推理观测（`in_flight_inference` / `in_flight_content`）与 `context.model_usage`。
- **声明式草稿（`predict.draft`）**：控制面直接生成不含 `payload` 的单条 Proposal（至少指定 `model`、`thinking` 或 `candidate_guidance` 之一，`provenance.source` 默认 `draft_model`）。
- **输出（`ProposalSet`）**：`{ generation, proposals: [Proposal, ...] }` 或 `{ abstain: true, reason? }`（显式弃权使 Chance 收尾为 `Discarded(NotSelected)`；非弃权返回空列表视为 `policy_error`）。

```text
Proposal = {
    payload?: non-null JSON,
    provenance?: { source?, label?, confidence? ∈ [0,1], extra? },
    model?: nonblank string | null,
    thinking?: nonblank string | null,
    candidate_guidance?: nonblank string | null,
    environment_base?: "parent" | "initial" = "parent"
}
```

- 给定 `payload` 时候选将其作为假定输出跳过原动作；省略时须通过自身或规则组 `predict.defaults` 指定候选推理配置（显式 `null` 取消默认值并继承父配置；`Promote` 后恢复权威模型配置并移除 `candidate_guidance`）。候选自行推理时，`match` 从其首个完成模型动作读取输出，不回写不可变的 Proposal。
- `environment_base: "initial"` 表示从初始工作区而非父分支当前状态分叉；是否允许物理 `Promote` 或移交文件由运行时环境分叉关系与 `dispose` 共同决定。

### 2.4 `launch` - 是否取得真实结果

`launch` 决定 Chance 是否及何时放行真实调用（不取消已生成的 Proposal 或候选分支；系统外回放按键匹配，碰撞与匹配限制归开发文档）：

| 规则组声明 | 行为 |
|---|---|
| `launch: eager`（默认） | 选中后立即放行真实调用，不等待 `predict` |
| `launch: lazy` | 候选先行；无候选或候选全部淘汰后放行原真实调用一次 |
| `launch: absent` | 始终不放行原调用 |

自定义 `launch(input) -> bool` 返回 `false` 表示暂不放行，不等同于 `absent`。当真实来源为系统外输入（用户/环境）时，`eager`/`lazy` 语义对应“照常等待”或“必要时才等待”。

### 2.5 `effect` - 管理工具效果

Policy 顶层的 `effect` 绑定权威分支，每条 `rule.effect` 绑定对应候选分支。省略时，权威工具默认 `allow`，候选工具默认 `block`，文件写入和网络访问默认 `allow`。简写 `effect: block` 等价于 `effect: {default: block}`。

```yaml
effect:
  tools: {read: allow, tee: allow, send_email: deny}
  default: block
  fs_write: block
  net_access: [{domain: example.com, method: POST, mode: block}]
```

工具名按精确名称匹配；未命中工具表时，可调用同一对象中 `file` 与 `function` 指定的 Python 函数，返回 `{mode, reason?}`，否则采用 `default`。工具许可不能覆盖域约束。配置 `requires.runtime_features: [net_isolation]` 时，没有网络拦截能力的 Runtime 不得启动任务。

工具级 `block` 在执行前保留待执行调用。全局 `fs_write` 接受 `allow`、`block` 和 `deny`，`simulate` 按 `block` 执行。隔离挂载内的写操作在 `allow` 下正常执行和交付。在 `block` 下，纯只读命令正常交付，发生写入的命令跑完后暂停分支，全量晋升时直接交付暂存结果。在 `deny` 下，写操作被拒绝，命令立即终止。

命令首次获准修改时上报首次写信号。文件变化是否成功或持久化须以其他结果判断。该信号独立于可选的 `action_writes` 已写文件路径。

处置动作、能力不足时的降级和晋升顺序见[效果管理设计](effect-management.md)。

### 2.6 `match` - 二值兼容判定与可交付资产审计

所有待结算候选（包括正常落定、`extent_reached`、`effect_gate`、`preempted`、`yielded` 及 `task_finishing`）统一遵循**父分支边界静止触发（Boundary-Anchored Settlement）**：只要父分支存在已开始执行的动作或正在获取权威结果的非终态 Chance（`parent_is_in_flight(parent) == true`），绝不抢跑触发结算；一旦父分支静止于动作边界，任何待决候选必先经过 `match`，再进入 `dispose`。

- **内建精确匹配（控制面内存计算）**：
  - `match: { exact: tool_calls }`：按顺序比较权威与候选调用列表的工具名与 JSON 参数（忽略 call ID 与对象键序），一致判 `compatible`，否则判 `incompatible`。
  - `match: { exact: tool_output }`：比对 `payload` 与真实 `evidence.payload` / `outcome`；一致且无错判 `compatible`，有错或缺少依据一律判 `incompatible`。
- **自定义函数**：
  `match(proposal, evidence, context) -> { verdict: compatible | incompatible, salvageable_results?, reusable_tools?, details? }`
  `match` 只承担两项职责：（1）产出严格二值的前提兼容性裁决 `verdict`（界定该候选是否具备 `Promote` 前提资格；当 Python `match` 抛错或返回非法结构时，控制面记录 `policy_error` 并按空资产 `incompatible` 处理）；（2）审计并声明该候选允许向父分支移交的资产上限 `salvageable_results` 与 `reusable_tools`。跨候选优劣比较与处置动作统一归 `dispose`。

### 2.7 `dispose` - 同构两级处置与物理安全裁剪

同一父分支下完成 `match` 的候选按父分支汇聚进入结算批次；规则可通过 `dispose.gather` 配置汇聚粒度：
- `immediate`（默认，低延迟）：已就绪且完成 `match` 的候选立即组建当前父分支结算批次。
- `all`（Best-of-$k$ 选优）：等待该规则对应 Chance 内全部活跃候选均完成 `match` 后再进入结算批次。

`dispose` 支持与 `effect` 对称的两级同构声明：**规则级 `rule.dispose`** 与**顶层可选（opt-in）全局 `dispose`**（仅在 `policy.yaml` 顶层显式书写 `dispose:` 时激活，不会将供规则引用的 `def dispose` 自动绑定到顶层）：

```text
dispose(parent_branch_id, candidates, context) -> { branch_id: Disposition }
```

每个 `DisposeCandidate` 携带正交结构化字段：`branch_id`、`chance_id`、`rule_name`、`operation_id`、`proposal`、非空 `match`（含二值 `verdict`、`salvageable_results`、`reusable_tools`、`details`）、`is_finished`（候选是否已停止推进新动作）、`yielded`、`candidate`、`candidate_results`、`usage`、`action_writer_conflicts`、按需候选级指标（`action_writes`、`action_reads`、`unchanged_overlaps`、`action_freshness`）以及 `local_disposition`（仅在调用顶层全局 `dispose` 时填入对应 `rule.dispose` 的提案）。

省略或声明 `dispose: promote_or_discard` 时，控制面在内存执行默认策略：首个满足 `match.verdict == "compatible" && !yielded && candidate.full_acceptance_eligible` 的候选返回 `Promote`；尚未选出 `Promote` 赢家时，对 `!is_finished && match.verdict == "compatible"` 的在途候选返回 `Wait`；其余（包括一切 `is_finished == true` 的未晋升候选）一律返回 `Discard`。

结算沿**三阶段单调管道**收敛：
1. **阶段一（`rule.dispose` 局部提案与上限校验）**：按规则分组调用各自 `rule.dispose`，逐候选独立校验 `rule.match >= rule.dispose` 与生命周期正交性（`is_finished == true` 时严禁返回 `Wait` 或 `Yield`；`Promote` 要求 `compatible && !yielded && full_acceptance_eligible`；`Salvage`/`Yield` 移交的结果 ID、文件子集与工具复用对均不得越过 `match` 声明的上限）。
2. **阶段二（可选顶层 `global.dispose` 跨规则语义协调）**：若策略声明了顶层 `dispose`，控制面注入 `local_disposition` 调用顶层函数，执行跨规则择优或通知文本语义去重，并校验 `rule.dispose >= global.dispose`（严禁将任何候选逆向升级）。
3. **阶段三（控制面物理冲突机械裁剪）**：控制面按确定性优先级（`Promote` > `Salvage(model_output)` > 带文件写或工具复用的 `Salvage`/`Yield` > 纯通知 `Salvage`/`Yield` > `Wait` > `Discard`，同级按 `(rule_order_idx, branch_generation)` 决胜）统一执行物理安全保证：
   - **Single-Winner**：同批次存在 `Promote` 赢家时，其余候选的 `Promote`/`Wait`/`model_output`/文件写/工具复用一律裁剪，仅保留与赢家写集无 WAW/RAW 物理冲突的显式 `files: []` 纯通知（在 `Promote` 生效后投递给新权威）。
   - **Single-Writer 与 WAW/RAW 冲突剥离**：无 `Promote` 时至多允许一个分支写回文件，其余分支与该写集存在 WAW/RAW 重叠（复用 `conflict.rs` 路径与目录列举冲突判定）的动作被精确剥离，无冲突的纯通知条目予以保留。
   - **`target_action_id` 唯一性**：同一父分支目标工具调用至多被一个源动作复用，重复认领自动剥离。

处置意图包括：
- **`Promote`**（仅 `match.verdict == compatible && !yielded && full_acceptance_eligible`）：可选附非空白 `notification`，全量合入环境并接管后续执行。Pi 沿用候选会话与在飞推理；环境交接不要求等模型返回。
- **`Salvage`**：保留父会话，移交 `match.salvageable_results` / `match.reusable_tools` 子集内的成果或 `model_output`，随后终止并回收候选分支。`files` 支持省略（默认移交 `publish: true` 挂载全部已写路径，要求 `match` 上限同样未限制文件集且延迟分叉后写集为空）、显式 `files: []`（纯通知或纯输出复用，不写回任何文件）及显式非空子集 `files: [...]`。
- **`Yield`**（仅 `!is_finished`）：非终止地移交 `match` 上限内的中间结果或工具复用对；候选继续在后台推进，待后续父分支静止边界或候选停止时再次经 `match -> dispose` 结算，已交付动作 ID 不会重复投递。
- **`Wait`**（仅 `!is_finished`）：父分支保持在当前静止边界等待该在途候选产生新进展或停止后再重新 `match -> dispose`。
- **`Discard`**：淘汰候选分支及其未确认产物。

### 2.8 `select` - 从待选集合中选择启动机会

```text
select(pending_chances, context) -> ordered subset[ChanceId]
```

顶层 `select` 必选声明：
- **声明式配置**：指定非负整数 `max_active_candidates` 与 `order`（默认 `shallowest_first` 按 `assumption_depth` 递增同层先到先选，或 `fifo`），控制面直接在内存计算可用名额。
- **自定义函数**：读取 `pending_chances` 与 `context.scheduling` 返回有序无重复的 Chance 子集（若配 `max_active_candidates` 则截断为不超容量的前缀）。

AScout 持有待选集合并在任务结束或前提失效时移除无效机会；Coordinator 仅复核硬约束并按需要延后启动，不用固定公式改写策略排序。

### 2.9 `rebalance` - 调整已经启动的投机工作

`rebalance: false` 时跳过调度视图构造与求值；启用时须绑定自定义函数：

```text
rebalance(active, paused, context) -> ordered actions[(BranchId, pause | resume | preempt)]
```

面向同一 Session 中正在运行或已暂停的分支重新分配运行机会：`pause` / `resume` 须执行在安全边界；`preempt` 立即暂停分支并释放活跃候选并发槽位供 `select` 调度新机会，待其父分支静止于动作边界时统一经由 `match -> dispose`（此时 `is_finished = true`）完成资产回收或丢弃。

### 任务结束回调（不属于投机决策）

Policy 可用顶层 `record` 授权跨任务持久记录，及 `on_task_end` 绑定任务终态回调。两者通过控制面 capabilities 协作，不改变树的状态语义；回调可在 `policy_model_grant` 明确授权时调用模型。

## 3. 阶段映射与决策依赖

| 阶段 | 代表性 Decision | 说明 |
|---|---|---|
| 机会发现 / 待选准入 | `admit` | 首个通过的规则组将边转化为带 id 的 Chance 进入待选集合 |
| 启动选择 | `select`、`launch` | `select` 选定待启 Chance；`launch` 决定真实调用时机 |
| 预测生成 | `predict` | 产出一个或多个不可变 Proposal |
| 过程执行 | `extent`、`effect`、`rebalance` | 控制推进上限、外部效果纪律及在运行分支间调度 |
| 验证 | `match` | 依据真实结果或 validator 判定兼容性或可接受性 |
| 处置与提交 | `dispose` | 执行 `Promote` / `Salvage` / `Yield` / `Wait` / `Discard` |

阶段映射用于划分责任，不强制九类决策按死板线性顺序调用（如 `effect` 横跨执行与提交，`rebalance` 抢占后在父分支边界进入 `match -> dispose`）。

## 4. 组合与嵌套

- **并行组合**：同一 Chance 下 `predict` 产出多个 Proposal 分别衍生独立候选 Branch，共享 `pending-result boundary` 与 `execution base`，默认彼此不协作，受 single-winner 约束。
- **嵌套与 `AssumptionSet`**：候选分支执行中遇到新边界可通过 `admit` 生成嵌套 Chance（各自独立计数 `extent`），并继承祖先未确认的 `(chance_id, proposal_id)` 形成 `AssumptionSet`。
  - 向全局权威提交必须 `AssumptionSet == ∅`；内层结果可先向携带相同祖先未决引用的直接父级接受（Full 延续继承外层依赖，Part 留由父级承担）。
  - 任一祖先 Proposal 被否定或因用户输入前提变更（如中止原操作）而失效时，所有依赖它的后续分支及其子树立即剪枝清理。
- **用户输入传播**：普通输入与用户中断沿当前权威主线广播至全部活跃后代；输入传播不赋予候选输出或交互通道，未受前提变化影响的分支不受影响。

## 5. Policy 与 Mechanism 的边界（不变量）

- **数据隔离**：每类 Decision 只能读取规范输入的只读投影与授权模型能力，不可访问控制面可变状态。
- **由 Mechanism 强制落实（Policy 不可自定义或绕过）**：
  1. Branch 生命周期转换、`AssumptionSet` 传播及“非空假设数据不得进入权威上下文”；
  2. single-winner、分支隔离、受控信息流、效果阻塞、commit barrier 与 obligation 边界；
  3. 待选集合维护、硬约束复核、预算限额、抢占清理与成本记账；
  4. Speculation Contract 的加载期检查和运行期兑现。

## 6. 扩展规则

九类 Decision 构成当前完整基础决策面。新增 Decision 必须证明其解决了独立策略问题、明确输入输出与阶段归属，且不破坏 Branch 生命周期、single-winner、`AssumptionSet` 与清理契约；否则应归为既有决策的参数、实现或优化（如 `breadth`、嵌套 `depth`）。
