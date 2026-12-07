# Runtime 生命周期协议

本文说明当前 Rust Runtime（`src/runtime/`、`src/bin/ascout-runtime-adapter.rs`）在运行期如何创建与绑定 Environment 身份、编排多 Backend 组合、执行 Full/Part 接受与异常清理。正式接入契约见 [runtime proxy 契约设计](../design/runtime-adapter-contract.md)，Branch 语义见 [Branch 语义设计](../design/branch-semantics.md)。

## 1. 责任边界与环境身份

- **组件装配**：`config.rs` 将配置规范化为 `BackendRegistry` 登记项与路由策略；`BaseRuntime` 创建并持有 Backend 实例；`RuntimeProxy` 持有 `Arc<BaseRuntime>` 管理连接、请求去重与异步队列；`AgentSupervisor` 持有 run 唯一的宿外 Agent 与 Instrumentation 进程。
- **关闭顺序**：EOF 或关闭时，`RuntimeProxy` 先停止受理并取消接入请求；`BaseRuntime` 回收宿主后等待已受理操作结束（包括关闭窗口内刚完成建立的资源），再逆序清理环境。
- **双身份严格正交**：
  - **请求身份**：`request_id`、`task_id`（control plane 用于幂等关联，超时阈值 30 秒，失败须用新 `request_id` 重试）。
  - **环境身份**：`establish()` / `branch()` 由 `BaseRuntime` 分配并返回新 `environment_id`（不接收预定 ID 或逻辑 `branch_id`）；control plane 持久化 `BranchRecord.environment_id`（创建前允许无绑定，失败若产生残留环境仍保存绑定用于清理）。内部以 `backend_id` 区分多对多实例。

### 启动与异常退出

Runtime Adapter 先装配 TOML 配置，再绑定 `--listen` 或 `listen` 指定的 TCP/Unix endpoint，并输出实际 endpoint。控制面托管短生命周期 Adapter 时使用 `--single-session`；常驻或远程 Adapter 由控制面通过 `--runtime-endpoint`、`runtime_endpoint` 或 `ASCOUT_RUNTIME_ENDPOINT` 主动连接。每条连接对应一个独立的 ControlSession，断开只取消并逆序清理该会话的环境和 Agent Supervisor。

Linux 上，控制面主线程启动 Runtime Adapter 时设置 `PR_SET_PDEATHSIG=SIGTERM`，并在子进程中核对父 PID。控制面进程退出时，Adapter 收到 `SIGTERM` 后关闭控制连接，按上面的关闭顺序清理。控制连接收到 EOF 时也执行同一关闭流程。Agent host 和 namespace holder 由 Runtime 显式回收，策略提供者由策略请求的调用方回收。环境 worker 的退出不直接影响这些进程的生命周期。

## 2. 生命周期操作

`BaseRuntime` 按配置路由顺序下传 `BackendContext` 推进生命周期（暂停/恢复中途失败按逆序回滚；`cleanup` 尽力覆盖全部参与者并汇总失败）：

| 操作 | 完成条件与失败行为 |
|---|---|
| `establish` / `branch` | 全部选中 Backend 依次建立/派生完成后返回可用环境；中途失败回滚已建部分并上报 |
| `launch_agent` | 启动或复用可信宿主并启动目标环境执行资源（如 FS holder），交付独立执行端点地址 |
| `accept_environment` | 暂停目标环境并等待来源写者收敛，Full 确认后续使用环境（合并或接替），Part 报告实际移交结果 |
| `suspend` / `resume` | 阻止新操作或恢复环境继续接收操作；保持已有隔离边界 |
| `mark_environment` / `release_mark` | 按 `mark_id` 创建或释放环境上的只读分叉基准 |
| `cleanup_environment` | 停止受管操作与进程并回收资源租约，失败保留状态供重试 |

## Full 与 part 接受

- **移交时序**：Pi 先阻断双侧新调用并等待候选在飞模型调用收敛；Runtime 暂停目标环境、关闭写入准入并等待受管写者排空后，执行三方冲突检测（Part）或增量覆盖（Full）。NLE 单世界共享无需重复写回，Firecracker Full 可直接保留来源 VM 接替。
- **并发输入与取消**：控制面在移交期间保留新 Prompt，等移交完成或暂停解除后，按收到的顺序交给当时的权威会话；仍需等待上一任务结算。`Interrupt` 清掉中断前的排队输入，但不会清掉中断后提交的输入；`Shutdown` 拒绝后续输入。若取消先于 `accept_environment` 发出，控制面等暂停回执，再恢复目标，不发起接受；若接受已发出，则保留双方，等 Runtime 及 Agent 确认结果后再取消和清理。Agent 未确认已提交的移交时，不选择新权威，进入失败清理。
- **嵌套移交（`A → B → C`）**：`C` 仅向直接父级 `B` 移交（继承相同未决 `AssumptionSet`），不影响 `A`；Full 保留 `C` 会话并承接 `B` 的外层 Chance，Part 交付结果给 `B` 后丢弃 `C`；外层拒绝时依赖延续整体淘汰。
- **当前限制**：Firecracker 与独立可执行 Backend 尚无隔离状态合并实现，跨多个独立隔离 Backend 尚无联合提交；`bash` 命令尚无逐动作修改文件自动发现能力。

## 3. 顺序、队列与多 Backend 组合

- **环境串行队列与中断**：每个环境维护单一执行队列，`suspend` 与 `cleanup` 优先排队并经 `CancelHandle` 协作中断在飞操作。
- **Policy 驱动路由（`BackendPolicy`）**：由 `default` 列表与 `routes`（按 `operation` / `task_id` / `environment_id` 精确/最长约束匹配，同具体度歧义报错）决定 Backend 列表与执行顺序，禁止静默广播。
- **多输出与状态聚合**：
  - 所有参与 Backend 的输出全部保留在 `outputs`；仅单输出或配置了 `output_backend` 时填写主 `output`（否则降级 `PartiallyCompleted`）。
  - 任一参与 Backend 状态缺失或不一致时，环境聚合状态为 `PartiallyAvailable`（`can_accept_operations = false`），操作失败如实携带 `completed`、`remaining`、`cleanup_failures` 与已产生 `outputs`。
  - 建立/派生回滚按参与顺序逆序清理，并仅在已参与过该环境建立的 Backend 集合内执行操作与清理。

## 相关文档

- [runtime proxy 契约设计](../design/runtime-adapter-contract.md)：正式接入契约与校验要求
- [runtime proxy 接入指南](runtime-adapter.md)：Backend 实现指南与操作限制
- [Branch 语义设计](../design/branch-semantics.md)：Branch 状态机与 resolve 语义
- [Runtime 设计](../design/runtime.md)：Runtime 组件职责与物化条件
