# AScout 心智模型

AScout（Agent Scout）是面向 Agent 投机执行的通用底座。Agent 可以在不修改自身核心执行逻辑的情况下接入，Runtime 则为每一步动作提供受控的执行、隔离与效果边界，而不绑定于某一种后端或某一个具体投机算法。

## 1. 定位与动机：为什么需要 AScout

随着模型智能趋近与调用成本下降，Agent 交互体验的瓶颈正从“能力不足”转向“等待过长”。在典型的 coding Agent 执行中，模型推理与工具执行各占约一半时间，用户和 Agent 经常被迫阻塞在慢结果（远程 API、测试套件、用户决策）之前。投机执行通过在慢结果到达前基于预测提前推进后续步骤，并在真实依据到达后验证、复用或清理，来压缩等待时间。

然而，现有投机执行方案存在三个结构性缺口：
1. **策略孤岛**：预测、验证、复用与失败处理被写死在针对特定任务的单一算法中，难以跨场景组合与复用。
2. **隔离碎片化**：不同方案对状态域和副作用的隔离深度各异，缺少统一框架回答“哪些状态可暂时生效、对谁可见、失败后如何丢弃或补偿”。
3. **上下层脱节**：上层策略无法以统一方式声明隔离与代价需求，底层运行时也缺乏投机语义契约，导致跨层对齐困难。

**AScout 的目标**是在投机策略与执行机制之间建立统一中间层，将投机机制与策略决策分离：
- **端用户**：通过稳定的主对话提交任务并获得结果，默认无需感知后台投机分支；需要时可只读观察投机树。
- **Agent 接入方**：尽量以最小接入面把步骤执行点交由 AScout 管理，无需重写 Agent 本身逻辑。
- **部署方**：按运行条件选择并组合可用的 Runtime 能力，在能力与策略不匹配时拒绝执行或明确降级，决不静默改变策略语义。
- **Policy 作者**：专注设计与组合投机算法（何时投机、预测什么、如何验证与处置），不负责隔离、清理与并发正确性。

> AScout 不是某个固定算法，不承诺每个任务必然加速；是否投机以及何时复用，由所绑定的 Policy、Runtime 能力与运行时条件共同决定。

## 2. 工作模型鸟瞰

AScout 不把投机执行固化为单一线性流程，而是组织为一组可组合的阶段：

**机会发现 → 待选准入 → 启动选择 → 预测生成 → 过程执行 → 验证 → 处置与提交**

- 在 `pending-result boundary` 处，通过准入的触发点称为 **Chance**；Policy 既可选择 **eager**（真实调用与候选并行），也可选择 **speculative-first**（先挂起原调用，让候选先行）。
- 每个 Chance 可基于不可变的 **Proposal** 衍生出一个或多个相互隔离的 **Candidate Branch** 提前执行。
- 真实结果或独立 **validator** 的可接受性判断到达后，系统执行 `resolve` 完成验证、裁决（每个 Chance 至多一个胜者）及祖先依赖传播：
  - **Full（`Promote`）**：保留胜者会话与状态延续，将增量合入并接替当前权威分支（Authority）。
  - **Part（`Salvage`）**：保留原权威会话，仅移交选中的已验证成果，随后丢弃候选。
  - **`Yield`**：候选在不终止的情况下向权威交付中间客观结果或信号，退出前再行结算。
  - **`Discard` / `Preempt`**：淘汰并停止候选及其子树，释放其占用资源。

状态转换与生命周期见 [Branch 语义设计](design/branch-semantics.md)。

## 3. 三个支撑模型

为分别应对策略孤岛、隔离碎片化与上下层脱节，AScout 建立三个支撑模型：

1. **投机过程与 Policy Decisions**：用抽象的投机边（Edge）刻画投机形状，运行时由 Chance、Proposal 与 Branch 承载；9 类可替换决策（`admit`、`select`、`rebalance`、`extent`、`predict`、`launch`、`effect`、`match`、`dispose`）覆盖从准入到处置的完整决策面，并由 `AssumptionSet` 追踪嵌套依赖。
2. **状态与效果**：统一管理文件、进程、内存、输入、外部服务等状态域与效果分类，在验证与提交条件满足前约束投机产物对外界与权威主线的可见性。
3. **Speculation Contract**：对齐 **Policy（9 类抽象决策面）→ Mechanism（横跨三侧的固定正确性实现责任）→ Runtime（动作承载与隔离边界）**，在加载期校验策略与后端能力匹配，在运行期凭真实回执推进状态转换。

支撑模型的详细设计见 [Policy Decisions 设计](design/policy-decisions.md)、[效果管理设计](design/effect-management.md) 与 [runtime proxy 契约设计](design/runtime-adapter-contract.md)。

## 4. 跨领域设计不变量

1. **策略不固化**：凡可由 Policy 决定的调度、准入、验证与处置权，不固化在核心机制或 Runtime 中。
2. **正确性不依赖策略自律**：隔离、single-winner、资源归属、效果屏障与清理必须由 Mechanism 强制兜底。
3. **跨层语义显式表达**：策略要求、后端能力声明与运行时证据均须显式传递，不依赖隐含假设。
4. **能力不足不静默妥协**：Runtime 无法满足要求时必须拒绝执行或明确降级，不得静默降格保证强度。
5. **扩展不破坏固定不变量**：新增策略、Backend 或状态域不得绕过 Branch 边界、假设依赖与清理契约。

## 5. 系统结构鸟瞰

### 三侧责任边界

- **Instrumentation（Agent 接入层）**：在可信宿主内接入 Agent 执行点，维护 Agent 会话，按控制面下发的无状态静态过滤表拦截执行并按需请求裁决，同时上报执行事实、落实控制命令。
- **control plane（控制面）**：拥有每个 Session 对应的 Speculative Tree，顺序处理树事件，编排 Policy 决策与裁决，维护全局控制状态与记录。
- **Runtime（运行时）**：承载动作执行，按需创建与管理独占环境、隔离边界、资源与外部效果，并在任务结束时将 Authority 成果物化到现实。

### 核心对象与所有权

- **Session → Speculative Tree → Task**（运行目录标识 `run id` 独立于原生 session id 与 task id）：一个 Session 对应一棵 Speculative Tree，同一对话中的多轮 Task 共用这棵树；Agent 完成本轮工作并等待用户输入时结束执行，待 Authority 成果确认物化后宣告任务成功。
- **Branch → `Option<Environment>`**：Branch 是 Tree 中的单个分支节点（含后代时称“Branch 及其子树”），可按需向 Runtime 申请并独占绑定一个 Environment。control plane 拥有树与绑定关系，Runtime 拥有环境及其底层资源。
- **权威主线与状态交接**：用户始终通过同一主对话操作当前 **Authority**；候选仅支持只读观察。系统必须通过机制保障状态交接正确性，并最终整理为反映真实结果序列的权威执行历史。

## 相关文档

- [架构](architecture.md)：系统一级组件与控制闭环
- [Branch 语义设计](design/branch-semantics.md)：Branch 生命周期、可见性与 single-winner 语义
- [Policy Decisions 设计](design/policy-decisions.md)：九类决策语义与单调结算管道
- [Policy 现有能力速查索引](usage/policy-capabilities.md)：Policy 能力地图、配置入口与源码真值索引
- [设计决策](design/decisions.md)：关键设计取舍与理由
