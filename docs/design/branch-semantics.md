# Branch 语义设计

本文定义 AScout 的 Branch 与 Speculative Tree 目标语义：节点结构、状态机、隔离与可见性、过继及 `resolve` 裁决。Agent 业务逻辑默认无需感知 Branch、Proposal 或投机生命周期状态。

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

在 `pending-result boundary` 处，control plane 通过短暂原子的 **Branch barrier** 建立共同 `execution base` 并登记候选分支，随后让父分支与候选以各自角色恢复推进。Branch 是活的计算延续，不以静态 Snapshot 建模。

Barrier 必须登记或排空在飞操作；资源或策略条件只能支持少于请求数量的候选时，允许显式降级并准确记录实际登记集合。

### 4.2 运行、等待与暂停

在 speculation window 内，control plane 协调 parent 真实操作（若按策略发起）、验证依据（真实 outcome 或 validator 判断）就绪、candidate 推进与 `resolve`。Parent 可在等待期间挂起或继续；Parent 执行意外丢失时，children 不会自动成为 winner，无法确认生命周期可控时系统 fail closed 并停止相关受管活动。

### 4.3 父边界静止就绪（Boundary-Anchored Readiness）

候选分支在推进至 `extent_reached`、`effect_gate` 或自身执行完成时仅停留在受控暂停或待决终态，不存在脱离父边界确认的提前提交（也不保留跨上下文传播的未验证 `obligation`）；只要父分支仍有在飞动作或未达动作边界，控制面绝不抢跑结算。

### 4.4 resolve（`match` → `dispose`）

父分支静止于动作边界后，`resolve` 按同一父分支汇聚待决候选，依次执行二值兼容审计与单调处置：
1. 由规则绑定的 `match` Decision（内存 `exact` 匹配或自定义函数，Proposal 自身不携带兼容性谓词）独立产出二值裁决 `compatible | incompatible` 并界定允许移交的资产上限（`salvageable_results` 与 `reusable_tools`），再交由规则及可选全局 `dispose` 决策具体意图（`Promote` / `Salvage` / `Yield` / `Wait` / `Discard`）；未通过验证时导向部分回收或淘汰，AScout 不修补基于错误具体值完成的计算；
2. 进入 `Promoting` 后关闭相关分支的新调用和写入准入，暂停目标环境，等待候选在飞调用与受管写者收敛；
3. Runtime 确认环境或部分资产移交后，才允许胜者或原父分支继续推进。

### 4.5 Accept 与 winner continuation

Accept 在同一 Chance 至多选出一个胜者，目标为其直接父分支，分为两种模式：

- **Full（`Promote`）**：将候选相对分叉基线的增量覆盖合入父分支，保留未受影响的父分支改动，由候选接管后续执行。Agent 在沙箱外时，Pi 沿用候选的 Branch、session 和独立后代；在飞模型推理不必结束即可接管。Runtime 仍须协调文件写入和环境交接；若旧父分支关键进展无法保留，则拒绝 Full。
- **Part（`Yield` / `Salvage`）**：保留父分支原 Branch 与 session，按候选动作 ID 移交结果、关联文件和可复用的工具结果。文件经过冲突与新鲜度检查；Pi 优先追加原生消息，仅在没有可用原生消息时写入通知。`Yield` 不选赢家，从候选提取部分内容（或空交付）并**维持候选当前执行状态**：仍在运行的候选继续后台推进，已停止（如命中 `ExtentReached` / `EffectGate` 或 turn 结束）但仍持有未消费可复用工具结果的候选保持停止状态等待后续轮次消费（不再占用活跃并发名额），已交付的动作 ID 不会重复投递。`Salvage` 清理候选及其后代；同一父分支结算批次内由控制面统一保证 Single-Winner（`Promote`）、Single-Writer 与 WAW/RAW 文件冲突剥离以及 `target_action_id` 工具复用唯一性，无物理冲突的显式 `files: []` 纯通知 `Salvage` 可与胜者并存投递。

`Salvage` / `Yield` 可用 `<namespace>:<source_action_id>` 命名锚定到候选已完成动作的 `DeliveredResult`，显式指定 `files: []`，使其仅通过通知交付，不追加原生消息。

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

无需创建新 Chance：若原父级仍是权威，后台候选没有未决祖先假设，权威模型产出工具调用且尚未执行时，Policy 可通过 `Yield` 或 `Salvage` 复用候选已完成的工具结果。`Yield` 保留候选，后续轮次仍可选择尚未交付的结果；同一目标调用只能接受一条复用映射，但这条映射可聚合当前候选和同父级就绪候选的多个工具结果。跨分支只移交缓存，不从来源分支物化文件；控制面保留来源缓存至 Pi 确认已把数据移交给权威会话，之后按正常生命周期回收。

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

Instrumentation 识别并规范化动作执行边界，在真实操作完成后上报真实 outcome 与证据；若策略跳过原调用而仅由 validator 裁决，则不产生真实 outcome。共享或外部操作效果受 [效果管理设计](effect-management.md) 约束。

### 5.4 输入传播

进入某 Branch 的新输入对该 Branch 及其所有 descendants 可见；每个 Branch 独立维护输入读取位置，消费彼此互不抢占。Root 收到的输入 fan-out 给所有活跃 descendants，child 私有输入不进入 sibling。输入是否读完不阻塞子树提交。

当用户输入（如中止操作）改变了已有 Proposal 依赖的前提时，所有依赖该前提的 Branch 及其子树立即剪枝清理；未受该前提影响的分支继续保留。

## 边界与不变量

- **单一赢家**：每个 Chance 至多接受一个直接子分支；没有通用 sibling merge。
- **未决隔离**：`AssumptionSet != ∅` 的数据与效果不得进入全局权威上下文或向外部真实世界释放。
- **失败等效无痕**：未获接受分支的失败/丢弃不得向权威或外界遗留状态变化或部分成功产物。
- **事实分离**：逻辑 Branch 登记、Agent 执行活跃度、Environment 创建与 Cleanup 各自独立跟踪，不以命令发送冒充完成。

## 相关文档

- [架构](../architecture.md)：三侧责任边界与模块结构
- [心智模型](../mental-model.md)：全局定位与跨领域设计不变量
- [效果管理设计](effect-management.md)：文件与网络域外部效果门控、模拟与释放
- [Instrumentation 设计](agent-integration.md)：接入组件与历史父链整理
- [设计决策](decisions.md)：Branch 生命周期关键取舍速查
