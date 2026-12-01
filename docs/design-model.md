# 设计模型

本文定义 AScout 的**抽象概念层**，阐述投机策略如何表达、机制如何落实、运行能力如何支撑，不涉及具体部署拓扑与产品适配细节。系统组件通信与模块划分见平级文档 [架构](architecture.md)。

## 1. 抽象分层：Policy / Mechanism / Runtime

```text
Policy（抽象决策面：作者只面对 9 类决策点）
   ↓
Mechanism（横跨三侧的实现责任：拦截、校验、编排、隔离、效果、调度）
   ↓
Runtime（动作承载、状态派生、环境与效果边界）
```

> 图中箭头表示策略意图向执行能力的抽象落实方向，不代表运行时调用方向。

- **Policy**：Policy 作者面对一组抽象决策点（何时投机、预测什么、如何验证、成本权衡与处置），自由组合算法，而无需关心命令拦截、隔离环境创建、并发竞态与失败清理。
- **Mechanism**：不是独立的第四侧，而是横跨 Instrumentation、control plane 与 Runtime 的固定正确性实现责任。它把 Policy 的可变意图翻译为受约束的生命周期操作；当 Runtime 能力不足时，Mechanism 拒绝执行或明确降级。
- **Runtime**：承载 Agent 的单步动作（模型推理或工具调用），提供环境隔离、状态派生、资源限制与外部效果协调能力，并通过 runtime proxy 向 control plane 呈现可校验的能力与结果。
- **Speculation Contract**：对齐 Policy 表达、control plane 编排与 Runtime 可观察语义的跨层契约，保证三者独立演化而不破坏系统不变量。

## 2. 工作模型：可组合的投机执行过程

投机执行的最小前提是：后续工作暂时依赖一个尚未确认的 **Proposal**，且之后存在验证依据（权威真实结果，或独立 validator 的可接受性判断）。

为支持不同算法（并行、延迟放行、无权威绕过、嵌套投机），AScout 将投机过程分解为 7 个可按需选择或省略的阶段，由 Mechanism 保障启用的阶段满足数据依赖与隔离约束：

1. **机会发现**：Instrumentation 识别并规范化 action 及其 `pending-result boundary`，按 Edge 模型描述潜在机会；此阶段尚无运行时 id。
2. **待选准入（`admit`）**：判断当前边界是否值得接纳；通过后在控制面登记为拥有唯一 id 的 **Chance** 并暂存。
3. **启动选择（`select` / `rebalance`）**：Policy 在同一 Session 全部有效待选 Chance 间权衡，决定现在启动哪些，并动态暂停、恢复或抢占已启动工作。
4. **预测生成（`predict`）**：产出一个或多个不可变 **Proposal**，作为候选推进的假定输入或推理配置。
5. **过程执行（`launch` / `extent` / `effect`）**：在独立 Branch 中基于 Proposal 提前推进计算，按策略决定权威原调用何时发起（`eager` / `lazy` / `absent`），并控制候选步数与副作用边界。
6. **验证（`match`）**：依据返回的真实结果或独立 validator 的直接裁决（含无真实结果返回的跳过 / L3 路径），检验 Proposal 是否兼容或达到可接受标准。
7. **处置与提交（`dispose`）**：执行 `resolve`，落实胜者（`Promote` / `Salvage`）、中间交付（`Yield`）或淘汰清理（`Discard` / `Preempt` / `Compensate`），并沿依赖树传播结果。

默认情况下 Agent 无需感知后台投机分支；面向协作型 Agent 的受控显式感知入口见 [Branch 语义设计](design/branch-semantics.md) §6。

## 3. 支撑模型

### 3.1 投机边、Chance 与 Policy Decisions

将产生结果的动作 `u`、原本产生的真实结果 `i` 及依赖该结果的后续动作 `v` 建模为抽象**投机边（Edge）**：`u --i--> v`。用候选输入 `Proposal (î)` 替代 `i` 提前启动 `v^n`，并在真实结果返回或独立 validator 直接裁决（含无真实结果返回的跳过 / L3 路径）后将结果收敛为单一有效延续。

- **Edge**：纯设计期抽象模型，无运行时 id。
- **Chance**：通过 `admit` 接纳的具体运行时触发点，拥有唯一 id，可关联多个 Proposal 与 Candidate Branch。
- **Policy Decisions**：定义在 Edge 上、作用于 Chance 的 9 类可替换决策，完整语义、阶段映射与 `AssumptionSet` 嵌套依赖规则见 [Policy Decisions 设计](design/policy-decisions.md)：
  - 全局调度：`select`、`rebalance`
  - 局部规则：`admit`、`predict`、`launch`、`extent`、`effect`、`match`、`dispose`

嵌套投机中，候选 Branch 内再次通过 `admit` 产生的新 Chance 会继承祖先尚未确认的 Proposal 集合（`AssumptionSet`）。任一祖先 Proposal 被否定，所有依赖它的后代自动失效；内层胜者只能向携带相同未决依赖的直接父级提交，直到外层全部确认后才进入全局权威路径。

### 3.2 状态与效果

状态与效果模型将文件系统、进程、内存、输入、GUI 与外部服务（网络、数据库、邮件、支付）纳入统一管理框架。投机产物在验证与提交条件满足前不得对权威路径或外界产生不可逆影响；能力不足时，系统可在效果边界安全阻塞候选并保留前置进展，或显式拒绝与降级。具体 `EffectClass × StateDomain` 分类与交叉纪律见 [效果管理设计](design/effect-management.md)。

### 3.3 Speculation Contract

Contract 把策略意图、Runtime 能力声明与运行期实际结果绑定为可执行校验：
- **加载/准入期**：校验 Policy 决策取值与组合是否被当前 Runtime 声明能力所满足。
- **运行期**：依据真实操作结果、validator 与清理回执更新状态，确保声明的能力在运行期被兑现。

完整契约与校验闭环见 [Speculation Contract 设计](design/speculation-contract.md) 与 [runtime proxy 契约设计](design/runtime-adapter-contract.md)。

## 4. 跨领域设计约束

以下不变量适用于 Policy、Mechanism、Runtime 及所有未来扩展：

1. **策略不固化**：凡可由 Policy 决定的调度、准入、验证与处置权，不固化在核心机制或 Runtime 中。
2. **正确性不依赖策略自律**：隔离、single-winner、资源归属、效果屏障与清理必须由 Mechanism 强制兜底。
3. **跨层语义显式表达**：策略要求、后端能力声明与运行时证据均须显式传递，不依赖隐含假设。
4. **能力不足不静默妥协**：Runtime 无法满足要求时必须拒绝执行或明确降级，不得静默降格保证强度。
5. **扩展不破坏固定不变量**：新增策略、Backend 或状态域不得绕过 Branch 边界、假设依赖与清理契约。

## 相关文档

- [架构](architecture.md)：系统一级组件、跨侧调用闭环与模块结构
- [Policy Decisions 设计](design/policy-decisions.md)：9 类决策与嵌套依赖语义
- [效果管理设计](design/effect-management.md)：`EffectClass × StateDomain` 与效果协调
- [Speculation Contract 设计](design/speculation-contract.md)：跨层语义对齐契约
- [control plane 设计](design/control-plane.md)：Mechanism 的控制面实现
- [Branch 语义设计](design/branch-semantics.md)：Branch 生命周期与裁决语义
