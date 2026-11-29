# Speculation Contract 设计

Speculation Contract 是 AScout 用来对齐 **Policy 意图**、**control plane 编排** 与 **Runtime 可观察能力** 的跨层契约。它避免策略与特定后端或 Agent 实现耦合，确保任一侧独立演化时不破坏系统正确性。runtime proxy 的具体接口、隔离声明与校验流程见 [runtime proxy 契约设计](runtime-adapter-contract.md)。

## 1. Contract 的定位与约束内容

```text
Policy 决策 ──(Policy DSL 校验)──▶ control plane (Mechanism) ──(runtime proxy 契约)──▶ Runtime
```

Contract 围绕三个核心约束建立跨层语义对齐：
1. **Policy 合法性**：Policy 通过九类 Decision 表达意图，其取值合法性是相对当前接入 Runtime 的——需要隔离或效果管理的能力若超出后端支持范围，control plane 必须在执行前拒绝或明确降级，且 Policy 返回的决策不能绕过树状态转换。
2. **Runtime 隔离对齐**：不同 Runtime 在同一接入契约下提供的隔离强度与保障范围各异，必须通过 `backend registry` 显式声明并接受检验，不按模块名称推定保证成立。
3. **失败收敛语义**：尚未被接受的投机 Branch 失败或淘汰后，对有效执行、成功产物与副作用的影响必须等效于从未创建（不重放、不保留部分成功产物，并收敛副作用）；审计旁支保留，可选的 `Salvage` 在此默认之上回收可移交成果。

## 2. 两段式受限执行闭环

Contract 通过受限入口而非文档自律发挥约束力，运行过程分为**启动/创建期静态校验**与**运行期操作闭环**：

1. **静态准入校验（一次性）**：Policy 加载及任务创建时，Policy Engine 联合 Runtime 能力声明校验决策表达、组合规则及 Fidelity 上界。通过后方建立受管状态；不兼容则拒绝或按声明降级。
2. **运行期闭环（每次操作）**：
   - Policy 产出推进或处置决策 → control plane 校验树状态合法性并形成语义操作；
   - Runtime 经 runtime proxy 接收并落实环境或效果约束，返回真实结果与异步事件；
   - control plane 依据真实结果（而非“命令已发出”）规范化更新 Branch、Proposal 与清理状态。

系统外回放仅在独立验证运行中按记录提供模型响应，不绕过 Runtime 效果边界或 single-winner 语义。

## 相关文档

- [control plane 设计](control-plane.md)：control plane 如何落实契约校验与编排
- [runtime proxy 契约设计](runtime-adapter-contract.md)：能力声明、操作契约与隔离验证细则
- [Policy Decisions 设计](policy-decisions.md)：九类决策面与 Fidelity 导出契约
- [Branch 语义设计](branch-semantics.md)：Branch 生命周期与失败收敛语义
- [效果管理设计](effect-management.md)：状态域分类与效果纪律
