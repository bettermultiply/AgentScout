# Gateway 实现核查

Gateway 的代码职责统一归入 `src/control_plane/gateway/`，目标语义见 [control plane §2.1](../design/control-plane.md#21-gateway)。三侧统一的是源码通信边界，不强制同进程或合并三侧线协议；Gateway 不持有 Speculative Tree、Policy、调度预算或 Runtime 执行状态。

## 1. 源码边界与三侧职责

| 通道 | 核心源码与接口 | 控制侧保留职责与超时边界 |
|---|---|---|
| **Agent** | `gateway/agent/protocol.rs`（线封装与握手能力）、`Listener` / `Connection` | 握手校验 `agent_id` 与能力（等待 30s、读握手 10s、发送 5s）；`finish` 仅半关闭写侧，仅在 `draining` 状态下视 EOF 为正常；合法性转换交由 `speculative_tree/messages.rs` |
| **Runtime** | `gateway/runtime::{ControlServer, ControlSession}` | `send` 保持原 `request_id` 与 30s 结果等待、有界结果缓存和事件队列；`establish()` 不传预定身份，`branch()` 传父环境并返回新环境 ID，后续 `call(environment_id, op)` 不传 `branch_id` |
| **UI** | `gateway/ui.rs`（HTTP/SSE 入口）与 `UI Projection` | 绑定 loopback 并校验 Host / 同源 Origin / JSON 格式（读写超时 2s）；`Presentation` 仅提供 `input_status` 与 `conversation` 只读查询，HTTP 与 TUI 直连共享 `Connection` |

Runtime 通过 `launch_agent` 启动可信宿主并负责回收；主入口 `src/bin/ascout-control-plane.rs` 负责三侧装配、信号与关闭顺序（停止 UI listener 并唤醒 SSE 等待 → 通知 Runtime 清理并等待退出，超时 5s 强杀 → 关闭连接并 join 读线程）。

## 2. 异步反馈与接收确认边界

- **有界身份窗口与重试**：Agent 线协议使用 `delivery(id, command)` / `received(id)`，Runtime 使用 `received(request_id)` / `rejected(request_id)`。连接内使用连续受理序号 + 最近 256 指纹窗口 + 1024 乱序/未完成上限；过期或同 ID 不同内容明确报错拒绝，容量耗尽拒绝新增而不静默遗忘。Gateway `send` 至多尝试 3 次（每次最多等 200ms 接收回执，socket 写超时 5s，写失败立即关闭连接避免重放半帧）。
- **串行发送与取消令牌**：每连接配置串行发送线程与独立取消令牌；Branch 进入 `Abort`/`Discard`/`Cleanup` 时取消未发送启动消息与重试等待，已发出的清理令牌不受禁用，且发送超时不覆盖已经收到的启动成功事实。
- **Tree 同步校验与单次终态**：控制面在调度 `Select` / `Rebalance` / `Predict` / `Launch` / `Validate` 时记录单调状态计数与版本并在返回时复核（过滤失效条目）；`ActionFinished` 与 `complete_work`（保留最近 256 个已消费 SHA-256 指纹）只写入首次终态，冲突事实记入 `feedback_conflict` 系统 ERROR 日志。

## 3. 已知限制与覆盖缺口

- **通信安全与恢复**：当前无跨进程重启幂等恢复，也无通用双向凭证认证授权（Unix socket 与局部握手不构成通用安全认证）。
- **错误与故障注入缺口**：Runtime 读线程底层错误类型尚待细化传播；握手超时、发送中崩溃、SSE 全量重连与多组件并行取消竞态的完整故障矩阵仍待专项覆盖。
- **验证入口**：控制面与 Gateway 回归见 `cargo test --lib control_plane::gateway` 及 `tests/pi-access.mjs`、`tests/pi-notification-adapter.mjs`（均使用本地伪连接/伪模型）。
