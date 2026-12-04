# 效果管理设计

AScout 区分 Branch-local state、共享可观察的业务变化、Outcome 与运行成本。分支私有进程和文件由 Runtime 管理；保证范围内的共享业务变化不得在提交前对权威或外部世界生效。Outcome 由验证机制处理，token 等运行成本默认只计量。

Service Adapter 声明 `observation surface`（可观测的响应和状态）与 `guarantee horizon`（保证覆盖的状态和持续范围）。默认网络直通不提供网络隔离保证；要求网络隔离的 Policy 必须声明该能力。

## 1. 效果与处置动作

工具行为可涉及 `fs_read`、`fs_write`、`net_access` 的任意子集。文件规则可限定路径，网络规则可限定域名或方法。域规则依据实际访问匹配，不能从工具名推断黑盒工具只访问某一个域。

处置动作按 `allow ⊑ simulate ⊑ block ⊑ deny` 排列。多个命中的规则或效果取其中最严格的动作；例如同时读写时，读为 `deny`、写为 `allow`，合并为 `deny`。`allow` 允许在已声明的边界内真实执行；`simulate` 不执行真实效果，返回带来源标记的模拟结果并作为未验证假设处理；`block` 保留进展并等待；`deny` 拒绝本次调用。

## 2. 预下发与能力门控

控制面按 `branch_id` 绑定权威或候选规则。Instrumentation 收到工具映射、默认动作、自定义函数标记和能力门控结论；Runtime 收到对应 Environment 的域规则。两个部分分别执行，工具许可不覆盖域约束。工具白名单与较严格的域规则同时配置时，加载器提示两者的关系。

Runtime 声明文件系统 COW 隔离、文件系统实时拦截、网络实时拦截、效果模拟四项能力。缺少任一受限域所需能力时，Instrumentation 不得放行可能触及该域的黑盒工具，而是通过 `Suspend(EffectGate)` 说明降级原因；工具表显式 `deny` 仍直接拒绝。没有 COW 时，不允许候选工具在未隔离的环境执行。权威默认全 `allow` 不受候选 COW 要求限制。缺少模拟能力时，`simulate` 降为 `block`。

## 3. 晋升与清理

全量晋升先把 Runtime 和 Instrumentation 切换到接收位置的规则，再解除 `EffectGate` 并按新规则重新判断待执行调用。只有成为权威时才采用顶层 `effect`；部分接受不改变规则。淘汰会取消等待动作并清理受管环境。模拟结果不能静默当作真实响应，也不能绕过提交约束。

配置格式见 [Policy Decisions](policy-decisions.md)，后台实现状态见 [Runtime 接入指南](../development/runtime-adapter.md)。
