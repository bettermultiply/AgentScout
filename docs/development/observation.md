# control plane 观察接口

本文说明 control plane 的只读 HTTP/SSE 观察接口、`events.jsonl` 持久化格式、UI Projection 与系统运行日志实现、收益结算口径与模型用量配对机制（WebUI 前端行为见 [control plane WebUI](web-ui.md)）。

## 1. HTTP/SSE 只读接口

接口仅绑定 loopback 并校验 Host（写操作均要求同源 Origin 与 `application/json`）：

- `GET /api/runs`：扫描 `runs_dir` 下已持久化的运行目录并叠加活跃运行状态，返回 `{default_run_id, current_run_id, runs}`（按运行中、活跃、更新时间倒序排列），每项包含 `run_id`、`active`、`running`、`ready`、`resumable`、`workspace_path`、`policy_name`、`started_at_ms`、`updated_at_ms`、`event_count` 与按任务聚合的 `tasks` 摘要（首条用户消息标题、状态、分支数、Chance 数、命中/未命中次数）；休眠运行的摘要按文件大小与修改时间缓存。
- `POST /api/runs`：基于启动模板新建一次运行并返回 `201 Created {"run_id": ...}`，支持可选 `workspace`、`policy`、`model`、`thinking` 参数。
- `GET /api/runs/{run_id}/state-event-set[?task_id=...]`：活跃运行直接读取内存 `UiProjection`，休眠运行从磁盘 `events.jsonl` 读取完整 `{sequence, chances, events}`（支持可选 `task_id` 过滤）；非法 `run_id` 返回 400，未知运行或任务返回 404。
- `GET /api/runs/{run_id}/events?after=N`：按 `run_id` 订阅活跃运行的 SSE 增量流（优先读取 `Last-Event-ID`，15s 心跳，仅补发 `sequence > N` 事件；非法序号返回 400，超前序号或休眠运行返回 409）。
- `GET /api/runs/{run_id}/branches/{branch_id}/conversation`：活跃运行委托实时 `Presentation`，休眠运行按 `events.jsonl` 的 `transcript` 引用结合 `session.jsonl`（沿 `parentId` 链还原 `inherited`，缺省时回退 `final-tree.json`）重建 `{inherited, messages, streaming, role, status}`。
- `GET /api/runs/{run_id}/input-status`：返回指定运行的输入就绪状态 `{sequence, ready, error}`。
- `POST /api/runs/{run_id}/request`：向指定运行投递 `prompt` / `interrupt` / `model` / `ui_prompt_answer` / `get_commands` / `shutdown`；若目标运行处于休眠且收到 `prompt`（且 `session.jsonl` 完整、非 `dsh` 运行），控制面按需就地唤醒该运行并投递该消息，返回 `202 Accepted {"queued": true, "resumed": true}`；单运行的 `shutdown` 仅停止该运行，不关闭整个 WebUI。
- `POST /api/shutdown`：优雅停止所有活跃运行并退出 `--web` 服务进程。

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
