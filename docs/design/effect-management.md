# 效果管理设计

AScout 区分 Branch-local state、共享可观察的业务变化、Outcome 与运行成本。分支私有进程和文件由 Runtime 管理；保证范围内的共享业务变化不得在提交前对权威或外部世界生效。Outcome 由验证机制处理，token 等运行成本默认只计量。

Service Adapter 声明 `observation surface`（可观测的响应和状态）与 `guarantee horizon`（保证覆盖的状态和持续范围）。默认网络直通不提供网络隔离保证；要求网络隔离的 Policy 必须声明该能力。

## 1. 效果与处置动作

工具可同时写入文件系统和访问网络。文件域只配置全局 `fs_write`。网络规则可限定域名或方法，命中多条规则时按 `allow ⊑ simulate ⊑ block ⊑ deny` 取最严格的动作。工具名本身不能确定黑盒工具实际访问的域。

执行前，`allow` 放行，`block` 保留待执行调用，`deny` 拒绝调用。`simulate` 返回带来源标记的模拟结果，按未验证假设处理。文件域把 `simulate` 视为 `block`，执行期语义见第 3 节。

## 2. 预下发与能力门控

控制面按 `branch_id` 绑定权威或候选规则。Instrumentation 收到工具映射、默认动作、自定义函数标记和能力门控结论；Runtime 收到对应 Environment 的域规则。两个部分分别执行，工具许可不覆盖域约束。工具白名单与较严格的域规则同时配置时，加载器提示两者的关系。

Runtime 声明文件系统 COW 隔离、文件系统实时拦截、网络实时拦截、效果模拟四项能力。缺少任一受限域所需能力时，Instrumentation 不得放行可能触及该域的黑盒工具，而是通过 `Suspend(EffectGate)` 说明降级原因；工具表显式 `deny` 仍直接拒绝。没有 COW 时，不允许候选工具在未隔离的环境执行。权威默认全 `allow` 不受候选 COW 要求限制。缺少模拟能力时，`simulate` 降为 `block`。

## 3. 执行期文件写入

Runtime 以挂载实例 ID 强制隔离写入。Policy 的 `fs_write` 只作用于隔离挂载内的写操作，读取正常进行。

| 动作 | 执行与交付 |
|---|---|
| `allow` | 命令可写入本分支 OverlayFS，结束后正常交付输出。 |
| `block` | 纯只读命令正常交付。写命令在分支 OverlayFS 中运行到结束。Instrumentation 暂存输出并上报暂停，分支等待全量晋升或淘汰。 |
| `deny` | 内核拒绝落盘并立即发送 `SIGKILL`，Runtime 清空命令 cgroup。Agent 收到明确的文件策略拒绝结果。 |

## 4. 执行期网络访问

受管 TCP 经过代理裁决。`allow` 观测并转发，`simulate` 通过 External Effect Coordinator（EEC）取得本地 Service Adapter 的响应；未匹配、超时或失败时按 `block` 处理。`block` 和 `deny` 都关闭当前请求连接，在 Runtime 内存记录结构化终态，再终止命令。获准前业务请求零外发。对配置 resolver IP 的 UDP 53 放行属于端点级例外，载荷不在检查范围内。全 `deny` 同时拒绝 resolver UDP，并将拒绝计入命令终态。

SNI 透传以握手声明的域名约束整条连接。方法条件或模拟注册项需要 HTTP/1.1 逐请求裁决时，代理解密 TLS 并检查 SNI 与 `Host` 一致。不可判定的请求按规则集最严上界裁决。规则收紧时关闭旧的透传隧道。

Instrumentation 在向 Agent 交付输出前，按分支、动作和执行代次等待明确裁决。Policy 可查阅文件写入和网络访问观测，并选择 `Discard` 或 `Deliver`。`Deliver` 可附替换结果。规则绑定或晋升本身不能释放网络动作结果。

## 5. 模拟、晋升与清理

Policy 决定处置动作和分支去向。Service Adapter 只声明可模拟的 HTTP 请求或工具，并维护本地模拟状态，不进行真实的外部调用。Instrumentation 直接向 Runtime 请求工具模拟，成功则用模拟结果替代真实工具执行；来源、Adapter ID 和操作 ID 单独作为观测上报。未匹配或模拟失败时进入 `EffectGate`。

派生环境复制模拟状态。全量接受时保留胜出状态，淘汰时丢弃，不要求 Adapter 合并状态。条件晋升和部分接受均不发送真实请求。只有晋升为没有未决义务的全局权威时，EEC 才按 Adapter 首次使用顺序，并按每个 Adapter 返回的操作顺序释放。Runtime 重放 HTTP 请求；Instrumentation 使用宿主工具及其现有认证重放工具调用。控制面须等待全部成功才放行权威。首次失败即停止，报告已完成的操作、失败位置和原因，不自动重试或补偿。

一个全局权威对应一份同步的 EEC 权威基线。权威直接执行并成功完成真实工具（非模拟、非结果复用、非提交重放）后，控制面主动通过 `observe` 将结果同步给匹配的 Service Adapter；若权威状态发生变化，递增该 Adapter 的权威纪元，使此前派生且未提交的候选分支在提交时按版本冲突被拒绝，但不中止 Adapter 进程。若 Adapter 不支持 `observe`，则 fail-closed 标记其权威状态已偏离，拒绝后续模拟与提交。

全量晋升先合入分支状态并绑定接收位置的规则，再交付已暂存的文件写入结果。每条写命令只运行一次。原先因执行前门控而等待的调用仍按接收位置的规则裁决。只有成为权威时才采用顶层 `effect`。部分接受继续使用原规则，写结果仍暂存。保留源环境时，后台连接适用该环境的当前规则。源环境合入另一个环境或被淘汰时，清理源环境的后台连接和受管进程。

配置格式见 [Policy Decisions](policy-decisions.md)。
