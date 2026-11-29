# Instrumentation 通用层

本文记录 Instrumentation 通用层与首个 Pi 接入原型的当前实现、接口及已知限制；目标语义见 [Instrumentation 设计](../design/agent-integration.md)。

## 1. 分层与执行通道

- **`instrumentation/core/`**：与具体 Agent product 无关的通用接入层，导出 `createInterposer(options): Interposer`，负责本地 Policy 求值、`extent` 步数计数与求值、`effect` 闸门、`Blocked`/`Resumed` 上报以及等待控制面处置的 hold。
- **`instrumentation/pi/`**：Pi 的 Product Integration 原型，通过 `main.ts` 接入 Pi 执行前接缝，`session-tree.ts` 维护各 Branch 的原生持久化 `SessionManager`，`interaction.ts` 提供交互提示绑定，`asc-proxy.ts` 与 `tools.ts` 实现进程内 **ASC-Proxy** 及通用环境工具适配。

通用层不读取 Pi 的消息结构、checkpoint、SDK 或 NLE 专有字段；Pi 把 `checkpoint` 作为不透明 admission fact 交给通用层透传。

### 执行与控制双通道

- **控制连接**：ASC-Proxy 经 Gateway Unix socket 与 control plane 建立控制会话，握手核对 `agent_id` 与能力，Tree 校验 Branch/task/action 归属。当前握手与身份窗口不提供通用双向凭证认证（缺口见 [Gateway 实现核查](gateway.md)）。
- **独立执行连接**：Runtime 在状态目录写入 `tool-plans/<environment>.json`，`BaseRuntime` 将目标环境执行地址经 control plane 交付 Instrumentation。Pi 的 `read_file` / `write_file` / `replace_text` / `list_directory` / `exec` 及 NLE 声明工具经独立 Unix socket 直连目标环境执行（文件系统使用常驻 namespace holder，Firecracker 使用 vsock guest agent），不在 Runtime 内加载 Pi SDK 或逐工具启动 Node 进程。
- **取消与代际边界**：执行端点使用 `req-N` 连续序号有界窗口（保留 256 指纹与 1024 未确认/乱序槽位）去重，并通过共享准入锁与 `generation` 协调取消——开始取消即推进 generation 并关闭新准入，待活跃操作终态与后台写者 `drain(cancel:true)` 完成后才开放新 generation。

### 宿主与隔离边界

Pi 作为宿主单一进程托管 Authority 与全部 Candidate session（不使用原生 RPC 的 `fork`/`clone`，因其会切换单一当前 session 且缺乏并行候选与待决工具继续支持），由 Runtime 在 Branch 隔离环境外统一启停。`PI_CODING_AGENT_DIR`、配置项 `models` 所在目录或 `~/.pi/agent` 提供模型与认证配置，`--models` 追加 provider（重名报错）。**只有已适配的 Runtime 工具受到环境隔离约束；插件自带的 Node 文件/进程访问仍直接作用于宿主。**

## 2. Interposer 接口与能力覆盖

### `createInterposer(options)`

| 项 | 含义 |
|---|---|
| 选项 `taskId` / `report` / `evaluate` | task 身份、向 control plane 发消息、注入的本地编译 Policy 求值器 |
| `beforeAction(point)` | 真实执行前调用：检查 Branch Gate、求值 `extent`/`effect`/`admit` 并等待回执 |
| `gate`（Branch Gate） | 按全局或 Branch 记录阻塞原因（`waitUntilClear` 支持取消） |
| `actions`（Action Hold） | 按 Branch 和操作 ID 等待执行回执，支持中断与恢复 |
| `control(command)` / `releaseAll()` | 按控制面命令更新阻塞与局部策略；退出时取消待决动作 |

`ExecutionPoint` 只承载通用事实（`branch`、`actionId`、`actionKind`、`name`、`arguments`、Policy `op` 与 `contractContext`、函数形式的延迟 `admit`/`admissionFacts`、取消信号）。

### 本地规则与四条放行路径

- **`admit`**：按顺序执行 `include`/`exclude` 初筛与可选 `admit.check`，命中的 `rule_name` 随 `speculative_admission_request` 上报；权威模型仅收集 `Yield` 时省略 `rule_name` 与摘要。
- **`extent` / `effect`**：`extent` 在候选模型与工具执行前按轮次计数（子 Chance 独立计数）；`effect` 仅在 `tool_execution` 求值，目前实现了 `block` 与 `deny`（其余模式由外层效果协调能力承载）。
- **四条启动路径**：覆盖工具执行前与模型推理前（`sdk.ts` 请求前 Hook）× `eager` / `lazy` / `absent`：
  - `eager` 立即并行放行真实调用；`lazy` 候选先行，无可用候选或全部淘汰后放行一次；`absent` 不放行真实调用（候选耗尽后取消回合）。
  - 注意：`before_provider_request` 取消无法保证 HTTP 请求完全未发出，Pi 缓存预热等后台调用也不经过该 Hook；`subagentPreExecutionInterception` 目前为 `false`。

## 3. 候选会话、交互接口与历史交接

### 3.1 候选会话启动

`StartCandidate` 到达后，Pi 从注册的 checkpoint 创建独立原生 `SessionManager` 会话，不等待独立环境。存在 `payload` 时注入假定消息或配对的预测 `toolResult`（保留原生文本/图像块、`isError`、`details`、`usage` 等）；无 `payload` 时按 Proposal 模型/思考档位/指引从 checkpoint 推理。首次需要环境工具时上报 `environment_requested` 并等待 `bind_environment`；无环境候选 Full 晋升时接管父执行端点并恢复权威模型配置。

### 3.2 交互接口与命令清单

- `bindInteraction` 调用 `session.bindExtensions({ uiContext })` 接入 `confirm`、`select`、`input`、`editor`（不支持 `custom`）。`SpeculativeTree.ui_prompts` 挂起候选提示直到晋升为权威后发布，换权威或丢弃/退出时取消旧提示，取消按 Pi RPC 宿主默认值（`confirm: false`，其余 `undefined`）结束等待以防异常中止进程，无人回答保持等待不设超时。
- 初始权威 session 绑定与资源发现完成后，通过原生 inline extension 公开的 `getCommands()` 一次性获取命令清单缓存于 `commandCatalog` 与 Ledger `commands_listed`，输入 `/` 仅筛选缓存。
- 协议消息与命令：`ui_prompt_requested`、`ui_prompt_cancelled`、`ui_notification`、`commands_listed`，以及 `ui_prompt_answer`、`get_commands`（HTTP 同名 action，过期/重复回答返回 HTTP 409）。

### 3.3 session 持久化、通知与已结束会话续聊

- **最终汇总**：运行分支使用独立持久化 `SessionManager`（完整保留 `compaction` 与 `custom`），停止写入后由 `session-tree.ts` 校验父引用并原子替换为单一最终权威 session 文件（将预测后首条后续记录 `parentId` 改接真实结果 ID）；失败保留源文件，活跃 winner 不删除。命中并晋升时，Pi 按 `toolCallId` 将占位预测替换为 Authority 原生 `toolResult`。
- **`Yield` 与 `notification`**：工具批次完整配对后，Pi 在 `beforeModelInference` 最多发送一次准入/结算请求，将收到的 `Yield` 通知持久化为原生 `custom_message` 并更新 checkpoint。`Promote` 附带非空白 `notification` 时使用 `sendCustomMessage(..., {triggerTurn:false})` 追加并核对落盘确认；通知 failures 在已 Promote 后通过 `adapter_capability_gap` 报告而不撤销 Promote。
- **已结束会话的续聊**：`ascout runs` 列出 `runs_dir` 下所有有效 run id（含旧 `session-*` 目录）；`ascout --resume <run-id>` 获取 `run.lock`（单 run 独占），从 `events.jsonl` 定位最新成功 task 与权威原生会话引用后通过 `SessionManager.open` 先交付历史再开放输入，control plane 启动空 Tree 并基于当前工作区（支持 `--cwd` 覆盖）创建新根环境。默认沿用 `policy.json` 记录的策略名、参数与声明式模式并从策略目录重编译源码（显式 `--policy <name>` 覆盖）。

## 4. 已知限制与回归入口

- **已知差距**：
  - 无统一 sub-agent 启动前 Hook；工具 checkpoint 仅覆盖进入 transcript 的顶层调用（`ctx.executeTool()` 嵌套调用无独立投机 checkpoint）。
  - `pi-code-rollback` 已打通同仓库快照关联（`targetId`、`ref`、`repoRoot`），但跨仓库 Git 对象迁移与 NLE 外部资源迁移仍不在范围；在飞推理停止先于历史整理、compaction 原文以外的任意 custom payload 外部引用仍待补全验证。
  - `custom` 交互提示直接 reject；挂起提示与进程内通知去重表均不跨崩溃恢复。
- **核心回归入口**：`node --test tests/pi-access.mjs tests/pi-asc-proxy.mjs tests/pi-filesystem-tools.mjs tests/pi-session-history.mjs tests/pi-notification-adapter.mjs tests/resume-ended.mjs` 与 `node --test tests/predictor-fact.mjs tests/predictor-fact-e2e.mjs`（均使用伪造 SDK 或本地伪模型，0 真实模型调用）。
