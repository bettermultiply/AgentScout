# 效果管理设计

本文定义 AScout 对 Branch 运行中状态变化与外部影响的统一管理语义。其中以**共享、可观察的业务变化（Shared observable business change）**为管理核心，Branch-local state、Outcome 与 operational footprint 按各自规则协同处理（当前原型实现范围见 [runtime proxy 接入指南](../development/runtime-adapter.md)）。

## 1. 管理范围与保证边界

- **Branch-local state**：Agent 进程内存、环境变量、本地工作区与临时文件等私有状态。Instrumentation 在宿主管理会话，Runtime 为隔离环境内的文件与受管进程提供边界，确保淘汰分支无残留、胜者状态不丢失。
- **Shared observable business change**（管理核心）：会被其他分支、后续权威或外部世界观察并改变后续行为的变化（数据库写入、远程资源创建、发邮件、修改共享记录等）。凡在声明保证范围内影响可观察业务行为的变化，均属于 AScout 最低必须纳管范围，Policy 不可排除。
- **Outcome**：工具返回值、API 响应、用户输入或 validator 判断。本身由 Outcome 机制验证交付；仅当 Outcome 携带有保证范围内的共享业务变化时才进入 Effect Management 纳管范围。
- **Operational footprint**：token 费用、API 次数、CPU、限流与并发槽消耗。默认只做计量归属；Policy 可将其设为预算或准入条件，但不因此自动改变业务效果的分类纪律。
- **`observation surface` 与 `guarantee horizon`**：由 Service Adapter 声明“哪些外部响应、受管状态与共享约束属于保证范围，以及保证持续到何处”。在声明边界内，保证最终语义状态等价于已提交的 parent 操作与 winner 延续；边界之外仅作计量。

## 2. 效果管理过程

Effect Management 将策略意图落实为可执行、可清理的处理计划，整体按以下链路推进：

```text
识别状态变化 → 确定 StateDomain 与保证范围 → 校验 Policy/Contract/Runtime 能力
→ 形成处理计划 → 执行/暂存/阻塞/模拟 → 记录 obligation 与归属 → 随裁决提交、清理或补偿
```

- **按需建环境与边界阻塞**：纯 Branch-local 且无需隔离的可逆操作可使用共享受控视图；在需要独立本地状态或外部效果边界前，由 Instrumentation 申请建环境或请求 control plane 裁决 `effect`。当 Runtime 无法提前安全执行时，优先在效果边界阻塞候选并保留前置进展；只有连阻塞、接受后继续或淘汰清理都无法保证时，才拒绝投机或明确降级。
- **伪装执行（`simulate`）**：建立在 `stage` 暂存之上。Instrumentation 先在本机截留真实外部请求，再交由 Runtime 内的 **External Effect Coordinator** 判定能否模拟：
  - **可模拟**：返回明确标记来源的模拟结果让 Branch 继续本地推理；模拟值属于未验证假设，参与 `AssumptionSet` 验证且确认前不得释放其推导出的共享变化。
  - **不可模拟**：不返回模拟结果，让 Branch 安全阻塞在效果边界并保留已有进展；仅当该 Branch 成为全局权威后才放行真实请求，淘汰或前提失效则取消暂存。

## 3. 效果处理纪律与状态域

AScout 将**怎么处理（`EffectClass`）**与**作用于何处（`StateDomain`）**正交组合：

- **`EffectClass`（7 类处理纪律）**：
  - `PURE`：保证范围内无须隔离、提交或补偿的副作用。
  - `IDEMPOTENT`：按声明条件重放可收敛到相同状态。
  - `STAGEABLE`：可先暂存，满足提交条件后再释放生效。
  - `TRANSFORMABLE`：存在不产生真实变异的等价形式（如 dry-run / staging）。
  - `COMPENSABLE`：生效后可执行声明的反向补偿操作。
  - `OVERWRITABLE`：按约定覆盖顺序收敛。
  - `IRREVERSIBLE`：一旦释放无法撤销；须在发送前暂存阻塞，或通过已接入服务的受控模拟避免触碰外部世界。
- **`StateDomain`（8 类状态域）**：
  `filesystem`（工作区/overlay）、`process` & `memory`（namespace / COW / VM 快照）、`GUI`（离屏合成）、`network`（读直通 / 写代理暂存或延迟）、`database`（未提交事务 / savepoint）、`email` & `payment`（outbox / 补偿 / 硬闸）。

`EffectClass × StateDomain` 共同约束运行能力匹配，Policy 可设定优先级与 fallback，Runtime 负责兑现实际能力。

## 4. 责任边界

- **Policy**：选择处理纪律、优先级、预算与 fallback，但不能缩小最低纳管范围或把计划当作已完成。
- **Instrumentation**：拦截执行边界，落实 control plane 下发的效果处置命令，并把网络外部模拟或暂存交给 External Effect Coordinator。
- **Runtime / External Effect Coordinator**：负责实际效果执行、暂存释放、取消与补偿，并持有 obligation 归属。External Effect Coordinator 仅处理本机隔离覆盖不到的网络外部 API（与 network backend 协同，不负责本地文件与进程隔离），无需掌握整棵树即可依据 control plane 的接受/丢弃/失效通知放行或取消暂存请求（嵌套接受不绕过祖先未决依赖）。

## 5. 边界与不变量

### 固定保证
- 未满足提交条件或仍携带未决依赖的共享业务变化，不会对权威主线或外部世界生效。
- 模拟响应必须带来源标记且作为未验证假设处理，严禁静默当作真实观测。
- 在效果边界阻塞的分支保留前置进展；分支淘汰时所有暂存状态与受管效果必须清理、取消或补偿，winner 状态不因切换丢失。
- 效果计划必须由 Runtime 强制落实，不能仅停留在控制面 metadata 层面。

### 明确非保证边界
- 不保证 Service Adapter `observation surface` 与 `guarantee horizon` 之外的 provider 内部状态。
- 不自动把所有 operational footprint 纳入状态语义，也不自动推断任意操作的幂等性、可补偿性或可暂存性。
- 不负责 Proposal 生成、兼容性判断或投机拓扑调度。

## 相关文档

- [设计模型](../design-model.md)：抽象分层与跨领域约束
- [Policy Decisions 设计](policy-decisions.md)：`effect` 决策模式与配置
- [Branch 语义设计](branch-semantics.md)：`AssumptionSet`、commit barrier 与清理
- [control plane 设计](control-plane.md)：全局裁决与暂存释放通知
- [Speculation Contract 设计](speculation-contract.md)：能力声明与对齐契约
