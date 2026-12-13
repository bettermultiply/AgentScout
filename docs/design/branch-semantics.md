# Branch 语义设计

本文定义 AScout 的 Branch 与 Speculative Tree 目标语义：节点结构、状态机、隔离与可见性、信息传播及 `resolve` 裁决。

默认情况下，Agent 无需感知 Branch、Proposal 或生命周期状态；协作型 Agent 的受控显式感知作为未来扩展保留在第 6 节。

## 1. Branch 与 Speculative Tree

**Branch** 是 Speculative Tree 中的单个分支节点，拥有稳定身份和自身状态；同时指代该节点及其全部嵌套后代时，使用**“Branch 及其子树”**。

```text
Speculative Tree T
└── Branch r
    ├── Branch a
    │   └── Branch c
    └── Branch b
```

每个 Session 对应一棵 Speculative Tree，以初始 **Authority** 为根，多轮 Task 共用同一棵树。Branch 身份、candidate handle、capability 与裁决的作用域均限定在所属树内，禁止跨树操作。

## 2. Branch 状态、身份与依赖

Branch 在树中的生命周期与对应执行活动（running / waiting / suspended）是正交的两组状态：暂时挂起、未占用 CPU 的 live Branch 仍保留父子关系与能力，并在事件到达后恢复。

每个 Branch 可选绑定一个由 Runtime 建立并返回身份的独占环境（`Branch -> Option<Environment>`）。逻辑 Branch 可在独立环境建立前登记并推进；child 不感知祖先 PID 或执行活跃度。

### 2.1 未决假设集合（`AssumptionSet`）

每个候选 Branch 携带路径上尚未确认的 Proposal 引用集合：

```text
Assumption = (chance_id, proposal_id)
AssumptionSet = frozenset[Assumption]
```

- `AssumptionSet == ∅` 表示当前工作单元已无未决依赖，属于权威工作。
- 非空 `AssumptionSet` 产生的数据不能直接进入权威上下文；Proposal 确认时从依赖它的工作单元移除对应引用。
- Branch 仅保存所属 `chance_id`；Proposal 内容与验证依据归属 Chance。

### 2.2 状态机枚举

- **`ChanceStage`**（Chance 从待选到收敛）：`Pending`（已 `admit`、等待 `select`）→ `Running`（已选中并推进）→ `Resolving`（按已有依据 `match` 与处置）→ `Accepted(proposal_id)` 或 `Discarded(reason)`，抛弃原因取 `MatchRejected`、`NotSelected`、`AncestorInvalidated`、`BudgetExhausted` 或 `Failed`。
- **`AuthorityState`**（与 Chance 并行的真实结果取得状态）：`NotRequested`、`Fetching`、`Arrived`、`Unavailable`；由 `launch` 驱动，不取消已创建的 Proposal 或 Branch。
- **`BranchStatus`**（Branch 生命周期与运行状态）：`Running`、`Blocked(reason)`（原因取 `ExtentReached`、`Rebalanced`、`EffectGate` 或 `EffectWriteHeld`，仅保留最近一次）、`Finished`（已跑完等待裁决）、`Promoting`（晋级过渡期，关闭新调用和写入准入）、`Promoted`、`Discarded`。`Blocked` 与 `Running` 可随决策切换；等待 Runtime 建环境不构成 Policy 阻塞。
- **`CleanupState`**（独立跟踪资源释放）：`NotNeeded`、`Pending`、`Done`、`Failed`。淘汰分支立即进入 `Discarded` 退出策略选择；释放 Agent 会话并清理 Environment 后进入 `Done`，失败保留原因并支持重试。胜者延续仍引用的源 Environment 保留至最后一个依赖释放，但其原 Agent 会话先释放。

嵌套 Chance 依附于仍存活的父 Branch（可为全局权威，也可为另一候选）。内层 Proposal 确认后，仅向携带相同未决祖先引用的直接父级接受；向全局权威提交仍须外层依赖全部确认。父 Proposal 被否定时，其未收敛 Chance 以 `AncestorInvalidated` 结束，后代随抛弃流程取消和清理。

## 3. 执行基础与承载

Child 从 `Branch barrier` 上的 parent `execution base` 开始推进，不要求在登记瞬间即刻创建独立环境。当 Policy、Contract 或效果管理要求独立承载时，control plane 向 Runtime 申请独占 Environment，并严格依据返回的实际建立或失败结果更新 Branch 视图；登记失败不得留下半创建 Branch。

Branch 允许在承载未分离前使用受控的共享执行视图，但必须保证**不影响权威路径和其他 Branch**：可能影响外部或同级的操作必须在生效前被阻止、暂存或受控隔离。具体契约边界见 [runtime proxy 契约设计](runtime-adapter-contract.md)。

## 4. Branch 生命周期

### 4.1 创建与 Branch barrier

在 `pending-result boundary` 处，control plane 通过短暂原子的 **Branch barrier** 建立共同 `execution base`、`OutcomeSlot`、candidate handles 与 capabilities，随后让 parent 与 candidates 以不同角色恢复推进。Branch 是活的计算延续，不以 Snapshot 建模。

Barrier 必须登记或排空在飞操作；资源或策略条件只能支持少于请求数量的候选时，允许显式降级并准确记录实际登记集合。

### 4.2 运行、等待与暂停

在 speculation window 内，control plane 协调 parent 真实操作（若按策略发起）、验证依据（真实 outcome 或 validator 判断）就绪、candidate 推进与 `resolve`。Parent 可在等待期间挂起或继续；Parent 执行意外丢失时，children 不会自动成为 winner，无法确认生命周期可控时系统 fail closed 并停止相关受管活动。

### 4.3 Commit

control plane 可将完整候选子树（允许含活跃 descendants）标记为达到提交条件；若验证依据（真实 outcome 或 validator 判断）尚未就绪，则进入 conditional commit，未验证 Proposal 作为 `obligation` 随子树保留，确认前不得向不携带该假设的上下文提交。

### 4.4 resolve

`resolve` 依据真实结果返回或 validator 直接裁决（含无真实结果返回的跳过 / L3 路径）验证 Proposal、落实裁决并传播依赖变化：
1. 进入 `Promoting` 后关闭相关分支的新调用和写入准入，暂停目标环境，等待候选在飞调用与受管写者收敛；
2. Runtime 确认移交后，才允许胜者或原父分支继续；
3. 依赖真实结果比对时，Proposal 须声明 compatibility 条件（exact payload、基于受保证字段的 predicate 或受控映射）；无真实结果返回、仅由 validator 裁决时，按 validator 的可接受性标准判定。未通过验证（不兼容或不可接受）时导向 discard 或重执行，AScout 不修补基于错误具体值完成的计算。

### 4.5 Accept 与 winner continuation

Accept 在同一 Chance 至多选出一个胜者，目标为其直接父级（`AuB`），分为两种模式：

- **Full（`Promote`）**：将候选（`SpB`）相对分叉基线的增量覆盖合入 `AuB`，保留未受影响的 `AuB` 改动，由 `SpB` 接管后续执行。Agent 在沙箱外时，Pi 沿用候选的 Branch、session 和独立后代；在飞模型推理不必结束即可接管。Runtime 仍须协调文件写入和环境交接；若旧 `AuB` 关键进展无法保留，则拒绝 Full。
- **Part（`Yield` / `Salvage`）**：保留 `AuB` 原 Branch 与 session，按候选动作 ID 移交结果、关联文件和可复用的工具结果。文件经过三方冲突检查；Pi 优先追加原生消息，仅在没有可用原生消息时写入通知。`Yield` 不选赢家，保留尚有后续工作的候选并记住已交付的动作 ID。`Salvage` 清理 `SpB` 及其后代；同一父分支结算批次内由控制面统一保证 Single-Winner（`Promote`）、Single-Writer 与 WAW/RAW 文件冲突剥离以及 `target_action_id` 工具复用唯一性，无物理冲突的显式 `files: []` 纯通知 `Salvage` 可与胜者并存投递。

直接父级仍为投机分支时，Full 继承父级外层依赖，Part 让原父级继续承担外层依赖；仅当外层确认后，结果和受管效果才向外层释放。

最终权威历史采用单一整理后的 session 文件表示：存在真实结果时，保留预测输入节点并将第一条后续记录的 `parentId` 改接真实结果 ID；无真实结果、仅由 validator 接受时保留候选原生历史（详见 [Instrumentation 设计](agent-integration.md) §3）。

### 4.6 Discard、失败与清理

control plane 可在 candidate 尚未达到提交条件时因 `dispose`、资源压力、前提失效或任务结束丢弃整个 child subtree，不要求 candidate 就绪，也不自动反馈部分状态。

尚未被接受的投机 Branch 失败或被丢弃后，对有效执行、成功产物与副作用的影响等效于从未创建（不重放、不保留部分成功产物，并收敛副作用）；审计记录与旁支消息保留供观察和导出。受控元数据应区分 `Proposal invalidated`、`evaluated but rejected`、`policy/resource cancelled`、`execution failed` 与 `superseded`。

### 4.7 后代 Branch 重新挂载（过继）

`Yield` 本质上是**带过继的部分接受**：权威分支推进到下一个 Chance（$C_{\text{next}}$）时，符合条件的 `Yield` 候选及其嵌套子分支可过继到 $C_{\text{next}}$ 重新参与 `match` / `dispose`。过继**不重挂物理 overlay、也不回滚权威历史**，而是保留原权威分叉锚点 $t_0$ 供后续后缀新鲜度校验（确保 $C_1 \to C_{\text{next}}$ 期间权威的写入不会丢失，也不会因权威修改无关文件而误杀在飞分支）。

当已 `Yield` 的候选 $B_1$ 自身不再有未交付工作而退休时，其嵌套子分支 $B_2$（于 $C_2$ 从 $B_1$ 分叉）无论是否仍在运行，都可直接过继到权威 $C_{\text{next}}$，并将未闭合写差集累积到 $B_2$ 及其后代分支：

$$U = (W_1@C_2 \setminus W_1^{\text{yield}}) \cup (W_1^{\text{post-}C_2} \cap W_1^{\text{yield}}) \cup W_1^{\text{straddle-}C_2}$$

过继时剥离已满足的 $(C_1, P_1)$ 前提（`assumption_depth` 减 1），继承权威分叉锚点 $t_0$，并按挂载 `publish` 属性将累积未闭合写差集拆分为持久化挂载未闭合写 $U_{\text{pub}}$（`publish: true`）与临时挂载未闭合写 $U_{\text{eph}}$（`publish: false`，如 `/tmp`、`~/.cache`）；存储层通过引用计数维持只读底层，控制面可立即回收 $B_1$：
- 后续新鲜度与部分接受校验（`match` / `dispose`）统一将 $W_A[t_0, t_2] \cup U_{\text{pub}} \cup U_{\text{eph}}$ 作为有效写集，要求动作读集与其不相交（$R_k \cap (W_A[t_0, t_2] \cup U_{\text{pub}} \cup U_{\text{eph}}) = \varnothing$，或经 `ComparePaths` 确认内容一致），防止后代复用曾读取退休父分支未移交临时产物的动作，且无需在过继时刻要求差集为空；
- 全量接受（`Promote`）：当 $U_{\text{pub}} \neq \varnothing$（或祖先写追踪截断）时，因持久化挂载底层与权威存在未物化差异，控制面禁止 `Promote`，仅允许部分接受（`Yield` / `Salvage`）；当 $U_{\text{pub}} = \varnothing$ 且 $U_{\text{eph}} \neq \varnothing$ 时，当且仅当候选累计读集未截断且与 $U_{\text{eph}}$ 不相交（$R_{B_2} \cap U_{\text{eph}} = \varnothing$）才允许 `Promote`。若前提被证伪，则拒绝过继并按子树清理。

无需创建新 Chance：若原父级仍是权威，后台候选没有未决祖先假设，权威模型产出工具调用且尚未执行时，Policy 可通过 `Yield` 或 `Salvage` 复用候选已完成的工具结果。`Yield` 保留候选，后续轮次仍可选择尚未交付的结果；同一源动作不能再次复用，同一目标调用只能接受一次结果。

当父 Proposal 被确认而其后代仍携带其他未决 Proposal 时，父分支结束投机身份成为权威路径；后代保持原有 identity、执行承载与进展，仅在 Speculative Tree 中重挂到该权威延续之下继续运行，无需迁移或重放执行状态。父 Proposal 被否定时，后代无法重挂，直接进入取消与清理；后代部分成果仅在父分支进入 `Salvage` 时随父分支移交。

## 5. 状态可见性与信息传播

### 5.1 可见执行环境

任意 Branch B 的可见执行环境由四部分构成：B 自身的 local state（若已建独立环境）、分叉获得的 execution base、按状态类别规则可见的 ancestor state，以及树外全局计算环境。

- **覆盖语义状态（如 branch-local workspace）**：同一对象在可见范围内采用 **latest-visible-write**——ancestor 与 child 的先后写入按时间顺序相互覆盖，同级之间严格隔离。
- **其他状态域**：进程内存、Agent 上下文不共享；输入、Outcome 与外部服务遵循各自独立规则。
- **命令粒度**：文件工具与 shell 命令操作 Branch Workspace View；未适配命令作为 branch-private opaque execution，不可盲目去重。

### 5.2 Ancestor 与 Branch 间通信

Ancestor 对 descendant 的单向可见性不赋予 parent 读取或写入 descendant 未提交状态的权限。跨 Branch 通信必须经过显式受控通道，且不改变树结构或突破隔离边界。

### 5.3 Outcome 与效果边界

Instrumentation 识别并规范化 operation 与 `pending-result boundary`；当真实 operation 发起并完成后，由 `PublishOutcome` 自动将结果投递至 `OutcomeSlot`（非独立 Agent-facing 命令）；若策略跳过原调用而仅由 validator 裁决，则不产生真实 outcome 投递。共享或外部操作效果受 [效果管理设计](effect-management.md) 约束。

### 5.4 输入传播

进入某 Branch 的新输入对该 Branch 及其所有 descendants 可见；每个 Branch 独立维护输入读取位置，消费彼此互不抢占。Root 收到的输入 fan-out 给所有活跃 descendants，child 私有输入不进入 sibling。输入是否读完不阻塞子树提交。

当用户输入（如中止操作）改变了已有 Proposal 依赖的前提时，所有依赖该前提的 Branch 及其子树立即剪枝清理；未受该前提影响的分支继续保留。

## 6. 显式 Agent 感知设计（当前不支持）

本节保留未来协作型 Agent 显式参与 Branch 生命周期的设计接口位置，默认 Agent 不需要也不依赖此能力。

- 未来可开放两类查询（自身 `context`、direct `children`）与五类生命周期槽位（`branch`、`commit`、`accept`、`discard`、等待 `event`）。`branch` 创建 direct children，返回 session-scoped opaque candidate handles，限制只能操作直接子分支。
- Direct children 的 `resolver capability` 默认由 parent Agent 持有，可在 Session/Branch 创建时委托给 control plane（不设日常 `delegate-resolver` 命令）。
- 即便启用显式感知，端用户仍只通过主对话操作当前 Authority；候选仅以只读方式展示，且必须服从 control plane 的 single-winner、假设依赖与 Runtime 清理约束。

## 边界与不变量

- **单一赢家**：每个 Chance 至多接受一个直接子分支；没有通用 sibling merge。
- **未决隔离**：`AssumptionSet != ∅` 的数据与效果不得进入全局权威上下文或向外部真实世界释放。
- **失败等效无痕**：未获接受分支的失败/丢弃不得向权威或外界遗留状态变化或部分成功产物。
- **事实分离**：逻辑 Branch 登记、Agent 执行活跃度、Environment 创建与 Cleanup 各自独立跟踪，不以命令发送冒充完成。

## 相关文档

- [架构](../architecture.md)：三侧责任边界与模块结构
- [设计模型](../design-model.md)：抽象分层与跨领域约束
- [效果管理设计](effect-management.md)：shared/external operation 与 obligation
- [Instrumentation 设计](agent-integration.md)：接入组件与历史父链整理
- [设计决策](decisions.md)：Branch 生命周期关键取舍速查
