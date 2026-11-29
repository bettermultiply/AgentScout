# control plane 观察接口

本文说明 control plane 的只读 HTTP/SSE 观察接口、`events.jsonl` 持久化格式、UI Projection 与系统运行日志实现、收益结算口径与模型用量配对机制（WebUI 前端行为见 [control plane WebUI](web-ui.md)）。

## 1. HTTP/SSE 只读接口

接口仅绑定 loopback 并校验 Host（写操作 `POST /api/request` 仅接受 Prompt / Interrupt / Shutdown 等控制请求并校验同源 Origin）：

- `GET /api/observation/state-event-set`：返回 `{sequence, chances, events}`——从第 1 号到当前最新 `sequence` 的完整有序公共事件集，以及折叠出的 `chances` 当前列表，供客户端初始化或重同步。
- `GET /api/observation/events?after=N`：SSE 增量流（优先读取 `Last-Event-ID`，15s 心跳），仅补发 `sequence > N` 事件；非法序号返回 400，超前序号返回 409。
- `GET /api/branches/{branch_id}/conversation`：按需读取指定 Branch（含已归档）的对话详情 `{inherited, messages, streaming, role, status}`，前端据 `role` 与 `status` 展示投机身份。

公共事件统一封装为 `{sequence, timestamp_ms, task_id, event, ...内容}`（`timestamp_ms` 为控制面记录时刻，枚举采用 `snake_case`）：
- **树与阶段事件**：`branch_created`（`speculation_started_at_ms` 来自准入请求源侧时间戳，权威为 `null`）、`chance_created`、`chance_stage_changed`（仅已确认 Promote 的 `accepted` 附带 `validation_id`）、`proposal_validated`（`match` 后 `dispose` 前采集 `validated_at_ms`）、`authority_state_changed`、`proposal_added`、`authority_changed`、`status_changed`、`cleanup_state_changed`、`environment_changed`、`environment_cleaned`、`run_status`、`conversation_updated`（不含正文）。
- **用量与结算事件**：`model_usage`（`action_id` 无法配对时为 `null`，`started_at_ms`/`finished_at_ms` 来自 Instrumentation）、`tool_finished`（`tool_name` 与 `started_at_ms` 均取自真实 `ActionStarted`，不合成开始时间）、`settlement`（每次准入投机恰好产生一次）。

## 2. 投机结算口径与已知数据缺口

`SpeculativeTree` 在 `insert_branch` 登记 `SpeculationRecord`，并于 `change_status` 进入 `Promoted` 或 `Discarded` 时调用 `queue_settlement` 发布一次 `settlement { branch_id, hit, time_ms, money, currency }`。`time_ms` 与 `money` 均为 `{measured, estimated}`，**实测与估计严格分离展示和累加，缺测保持 `null`（不补零、不混加）**，币种仅在存在金额时写 `"USD"`：

| 场景 | `time_ms` 计算 | `money` 计算 | 当前缺口 |
|---|---|---|---|
| **工具投机命中** | `measured` = 权威 `ActionFinished` 源时刻 − 投机起点 | 均为 `null` | 若 `ActionFinished` 晚于 Promote 到达则不回填 |
| **模型投机命中（有权威模型校验）** | `measured` = 权威模型耗时 − 快速模型耗时 | `measured` = 权威费用 − 快速费用 | 双方任一缺失则该维置空；权威 `Usage` 晚于 Promote 时按无校验估计 |
| **模型投机命中（仅校验器）** | `estimated` = 快速模型耗时（`measured` 留空） | `estimated` = 快速模型费用（`measured` 留空） | — |
| **任意未命中** | 两部分均留 `null` | `measured` = −(候选累计费用) | 缺权威额外延迟计时与校验器耗时计时，不以候选存活时长替代；晚于 `Discarded` 的 `Usage` 不回填 |

## 3. `events.jsonl`、UI Projection 与系统运行日志

### `events.jsonl` 三类记录

按顶层 `message` 字段区分，界面状态折叠**必须只消费第三类**：
1. **原始事实**：控制面/Runtime 运行事实、Policy 记录、调度记录及带 `session_entry_id` 的 transcript 引用（正文留在权威 session 文件中，不进入公共观察流）。
2. **Branch 归档**：`{"message":"branch_archived","branch_id":...,"branch":...}`，非观察事件。
3. **观察事件**：`{"message":"observation","observation":{...}}`，按单进程内连续递增 `sequence` 写入。

### Ledger 归档、UI Projection 与 SystemLog

- **Ledger 与并发读**：`Ledger::reader` 返回只读 `LedgerReader`；内存使用不可变 `Arc` 链保存索引并迭代析构以防长链栈溢出，读取在锁外遍历折叠，不阻塞追加。普通观察写入失败不推进序号、不产生内存事件，由协调循环经 `SystemLog` 报错；已退出 Tree 的 Branch 归档首次失败后安全检查并截除半行尾部，解除失败标志并**重试一次**，仍失败则先经 `SystemLog` 与 Projection 报警（包含 `run_id`、`branch_id` 与原因；SystemLog 失败回退 stderr）再释放记录。当前按序号扫描文件无偏移索引，不提供崩溃后完整 Tree 恢复或跨重启续传。
- **UI Projection**：位于 Gateway 与 Ledger 之间，缓存界面内容并追踪各连接读取位置；报警通过 SSE `system-warning` 或 TUI notice 转发，不回写 Ledger。
- **系统运行日志**：启动时打开 `log_path`（打不开拒绝启动），固定 UTF-8 单行 UTC 毫秒时间格式，不做轮转。

## 4. 模型 action 配对与 Pi 退出边界

- **action 与 usage 配对**：Pi 在每个 Branch 维护模型 action 队列：推理前入队并发送 `ActionStarted`；`message_start` 标记首个未见消息的 action；`stream.result()` 完成回调仅发 `ActionFinished` 不出队（流创建前即抛错除外）；`message_end` 出队并发送 `Usage`（未经过 Hook 的后台调用以 `action_id: null` 上报）。时间采用 `Date.now()` 墙钟与单调时钟 `durationMs` 锚定。
- **EOF 干净退出**：Pi 接入侧使用 `socket.iterator({destroyOnReturn:false})` 避免提前销毁 socket 引发写入 `AbortError`；排空发送队列、取消会话并报告 `agent_released` 后显式退出进程（防止被 kill 的 Python 求值子进程残留句柄拖住事件循环）。
