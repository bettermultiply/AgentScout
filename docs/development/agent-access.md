# Instrumentation 通用层

本文记录 Instrumentation 通用层与 Pi、dsh 接入原型的当前实现、接口及已知限制。目标语义见 [Instrumentation 设计](../design/agent-integration.md)。

## 1. 分层与执行通道

通用宿主引擎位于 `instrumentation/core/`，通过 `ProductDriver` 接入产品。控制面用 `--agent pi|dsh` 选择驱动，默认使用 Pi。

| 目录 | 文件及职责 |
|---|---|
| `instrumentation/core/` | `index.ts` 导出 `createHost`、`ProductDriver` 与 `createInterposer`；`host.ts` 装配宿主、分发控制命令并跟踪在飞 action；`interposer.ts` 负责静态过滤、执行前请求和命令落实；`waits.ts` 实现 Branch Gate 与 Action Hold。 |
| `instrumentation/core/` | `asc-proxy.ts` 管理控制和独立执行连接、分支执行端点及按需绑定等待；`execution-wire.ts` 编解码执行帧；`telemetry.ts` 记录通用遥测。 |
| `instrumentation/pi/` | `main.ts` 接入 Pi 执行 Hook 和产品驱动；`session-tree.ts` 管理原生会话与历史；`interaction.ts` 绑定交互提示；`notification.ts` 追加原生通知并核对落盘。 |
| `instrumentation/pi/` | `tools.ts` 适配环境工具；`model-runtime.ts` 初始化模型运行时并加载附加 provider 配置，供 Branch 推理和 Policy 补全共用。 |
| `instrumentation/dsh/` | `installation.ts` 解析安装根目录。`main.ts` 启动原生 dsh profile 并管理分支会话。`boundaries.ts` 接入工具和模型执行边界。`interaction.ts` 转发交互提示。`execution.ts` 将 dsh 会话关联到 AScout Branch，三个 provider 通过 AscProxy 使用该 Branch 的执行环境。 |

Pi 将产品专有 checkpoint 作为不透明数据交给通用层透传。

### dsh 原型

运行 `ascout --agent dsh --policy serial-baseline`。驱动优先从 `PATH` 中 `dsh` 命令的真实路径定位 `@deepseek-ai/dsh`，找不到 `dsh` 时读取 `ASCOUT_DSH_ROOT`。该变量可指向已构建的 checkout 或 dsh 包目录。原生 `ascout` profile 加载 `@deepseek-ai/dsh-base`，应用 dsh 的配置、凭据和插件。可通过 `--model <provider/model>` 指定模型，省略时读取 dsh 的默认模型选择。

驱动支持文本对话与中断、工具执行前和模型请求前的投机、Bash 前缀拆分、从 checkpoint 分叉、注入预测工具结果或工具调用、候选使用替代模型，以及整分支晋升或丢弃。晋升后，输入和中断转到新 Authority。宿主保留其 dsh 原生会话引用，并可追加无需立即启动回合的通知。

初始 Authority 创建完成后，驱动从 dsh 命令服务获取一次斜杠命令清单。控制面在权威切换和前端重连后复用清单。工具提问、计划审查和权限确认通过前端的文本输入、选择或确认提示完成。候选提示在控制面挂起，候选成为 Authority 后才显示。丢弃、清理、中断或宿主退出都会取消对应的等待。`ask_user_question` 使用阻塞式提问。

首版的分支拦截和交互限于 AScout 管理的顶层 dsh 会话。`subagent` 和 `agent-team`、部分接受以及复用实际工具结果仍待接入。`--resume` 目前支持 Pi 会话。文件、搜索和命令工具需要配置支持环境操作的 Runtime。

`ascout` profile 在 dsh 的配置后应用一层覆写，停用 `fs-sandbox`、`subprocess` 和 `sandbox`，注册 AScout 的三个对应服务。`bash-sandbox`、文件观察策略和上层工具继续通过 dsh 的服务接口运行。文件身份包含 Branch 和 Runtime 中的规范路径，观察策略使用 Runtime 返回的文件版本检查过期修改。

有 dsh initiator 时，按其会话选择 Branch。没有 initiator 时，仅在当前只有一个已注册 Branch 的情况下使用该 Branch。无法匹配时操作失败。环境接入和按需绑定由通用宿主和 AscProxy 处理。

隔离由 Runtime 提供。dsh 的沙箱 provider 透传命令参数，因此 dsh 的文件策略模式不会在 Runtime 内再施加一层文件限制。子进程支持一次性 stdin、实时输出、批量输出的内存尾部和后台任务取消。交互 PTY、持续写入的 stdin、控制通道和输出溢写文件需要 Runtime 扩展。

### 执行与控制双通道

- **控制连接**：ASC-Proxy 经 Gateway Unix socket 与 control plane 建立控制会话，握手核对 `agent_id` 与能力，Tree 校验 Branch/task/action 归属。当前握手与身份窗口不提供通用双向凭证认证（缺口见 [Gateway 实现核查](gateway.md)）。
- **独立执行连接**：Runtime 在状态目录写入 `tool-plans/<environment>.json`，`BaseRuntime` 将目标环境执行地址经 control plane 交付 Instrumentation。Pi 的 `read_file` / `write_file` / `replace_text` / `list_directory` / `exec` 及 NLE 声明工具经独立 Unix socket 直连目标环境执行（文件系统使用常驻 namespace holder，Firecracker 使用 vsock guest agent），不在 Runtime 内加载 Pi SDK 或逐工具启动 Node 进程。
- **按需绑定**：同一候选的并发环境操作共享一次 `environment_requested`。宿主在处理 `resolve_pending` 的 `bind_environment` 阶段时安装执行端点、解除等待，并沿用通用命令回执。驱动调用 ASC-Proxy 即可复用；Pi 在工具执行前先等待端点，以保留环境绑定与工具准入的原有顺序。
- **取消与代际边界**：执行端点使用 `req-N` 连续序号有界窗口（保留 256 指纹与 1024 未确认/乱序槽位）去重，并通过共享准入锁与 `generation` 协调取消——开始取消即推进 generation 并关闭新准入，待活跃操作终态与后台写者 `drain(cancel:true)` 完成后才开放新 generation。

### Policy 模型服务

控制面启动宿主时传入 Policy 的 `requires.models`。Pi 和 dsh 在 `agent_connected` 中返回各自目录中匹配的模型；控制面在创建 Authority 会话前完成校验。dsh 读取 `ctx.llm` 注册的目录，包括 `cordis.patch.yml` 中配置的 `llm-pi-ai` 路由。`--model`、候选替代模型、Policy 模型检查和补全共用路由解析：`deepseek` 优先匹配同名路由，也可匹配原生的 `deepseek-account` 或 `deepseek-official`。

控制面仅将已授权的补全请求发到同一条控制连接。宿主按请求 ID 并发派发，不等待 Branch 命令队列；请求取消、超时或连接关闭时中止模型调用。每次请求只发送一条用户文本，不提供工具、不写入 Branch 会话；模型客户端与凭据都由现有 Agent 宿主复用。

### 宿主与隔离边界

Pi 作为宿主单一进程托管 Authority 与全部 Candidate session（不使用原生 RPC 的 `fork`/`clone`，因其会切换单一当前 session 且缺乏并行候选与待决工具继续支持），由 Runtime 在 Branch 隔离环境外统一启停。`PI_CODING_AGENT_DIR`、配置项 `models` 所在目录或 `~/.pi/agent` 提供模型与认证配置，`--models` 追加 provider（重名报错）。**只有已适配的 Runtime 工具受到环境隔离约束；插件自带的 Node 文件/进程访问仍直接作用于宿主。**

## 2. Interposer 接口与能力覆盖

### `createInterposer(options)`

| 项 | 含义 |
|---|---|
| 选项 `taskId` / `report` / `now` | Task 身份、控制消息发送函数、可注入的时间来源 |
| `beforeAction(point)` | 检查 Branch Gate，按静态表和当前动作事实决定直接放行或发送 `before_action_request` 并等待命令 |
| `gate`（Branch Gate） | 按全局或 Branch 记录阻塞原因（`waitUntilClear` 支持取消） |
| `actions`（Action Hold） | 按 Branch 和操作 ID 等待执行回执，支持中断与恢复 |
| `control(command)` / `releaseAll()` | 按控制面命令更新阻塞、静态过滤表及规则绑定；退出时取消待决动作 |

`ExecutionPoint` 承载分支、动作身份和种类、工具名与参数、工作区、隔离状态、准入与 `Yield` 请求标记，以及延迟生成 checkpoint 的函数和取消信号。

### 静态过滤与执行前请求

- **静态过滤**：`local_policy` 交付策略摘要和无状态静态过滤表，`start_candidate` 指定候选规则。候选配置了任一 `extent` 检查时上报执行边界；候选工具只有在环境已隔离且被静态允许时才可跳过效果检查。无需任何控制面处理时免去执行前往返，生命周期事件仍照常上报。
- **合并路径**：`before_action_request` 统一承载动态准入、推进与效果检查，以及权威模型边界的 `Yield` 结算。Speculative Tree 维护分支进度，控制面求值后下发放行、挂起、拒绝或 `split_execute`。权威 Bash 命令的可拆前缀由控制面识别和验证，Pi 执行指定前缀，再按分隔符、退出状态与剩余时限决定是否继续处理验证后缀。
- **启动路径**：工具执行前与模型推理前（`sdk.ts` 请求前 Hook）均支持控制面选定的 `eager` / `lazy` / `absent`：
  - `eager` 立即并行放行真实调用；`lazy` 候选先行，无可用候选或全部淘汰后放行一次；`absent` 不放行真实调用（候选耗尽后取消回合）。
  - 注意：`before_provider_request` 取消无法保证 HTTP 请求完全未发出，Pi 缓存预热等后台调用也不经过该 Hook；`subagentPreExecutionInterception` 目前为 `false`。

## 3. 候选会话、交互接口与历史交接

### 3.1 候选会话启动

`StartCandidate` 到达后，Pi 从注册的 checkpoint 创建独立原生 `SessionManager` 会话，不等待独立环境。存在 `payload` 时注入假定消息或配对的预测 `toolResult`（保留原生文本/图像块、`isError`、`details`、`usage` 等）；无 `payload` 时按 Proposal 模型/思考档位/指引从 checkpoint 推理。无环境候选 Full 晋升时，Pi 通过 ASC-Proxy 接管父执行端点，并恢复权威模型配置。

### 3.2 交互接口与命令清单

- Pi 通过 `session.bindExtensions({ uiContext })` 接入 `confirm`、`select`、`input`、`editor`，dsh 通过 `approval/request` 与 `user-questions/request` 接入确认、选择和输入。协调层按 Branch 保存待答提示，待所属候选晋升为全局权威后发布。权威切换、丢弃、中断或退出时，按所属 Branch 取消提示。
- 初始权威 session 绑定与资源发现完成后，通过原生 inline extension 公开的 `getCommands()` 一次性获取命令清单缓存于 `commandCatalog` 与 Ledger `commands_listed`，输入 `/` 仅筛选缓存。
- 协议消息与命令：`ui_prompt_requested`、`ui_prompt_cancelled`、`ui_notification`、`commands_listed`，以及 `ui_prompt_answer`、`get_commands`（HTTP 同名 action，过期/重复回答返回 HTTP 409）。

### 3.3 session 持久化、通知与已结束会话续聊

- **运行期持久化与最终汇总**：各运行分支通过独立的 `SessionManager` 追加原生记录，保留 `compaction` 与 `custom`。候选晋升为全局权威时立即确保该分支文件已落盘。分支停止时归档新增条目和预测对应的真实结果位置，释放 `SessionManager`。`session-tree.ts` 在权威回合完成（含取消收尾）和进程退出时校验引用，将预测后首条后续记录的 `parentId` 改接真实结果 ID，再原子写入包含所有旁支的单一权威 session 文件。失败时保留源文件。续聊会话在收到新 prompt 前保持只读。命中并晋升时，Pi 按 `toolCallId` 将占位预测替换为 Authority 原生 `toolResult`。
- **`Yield` 与 `notification`**：Pi Instrumentation 在 `agent.streamFunction` 外层运行 `beforeModelInference`，每次推理调用一次。工具批次完整配对后，该回调最多发送一次 `before_action_request`，将收到的 `Yield` 通知按控制面交付的原文持久化为原生 `custom_message` 并更新 checkpoint。`Promote` 附带非空白 `notification` 时使用 `sendCustomMessage(..., {triggerTurn:false})` 追加并核对落盘确认；通知 failures 在已 Promote 后通过 `adapter_capability_gap` 报告而不撤销 Promote。
- 局部结果回收以通知交付时，会话和 checkpoint 保留 Pi 原生消息。已暂停的推理恢复时，适配器用 Pi 的 `convertToLlm` 转换待交付消息，并与已捕获的模型上下文去重。
- **已结束会话的续聊**：`ascout runs` 列出 `runs_dir` 下所有有效 run id（含旧 `session-*` 目录）；`ascout --resume <run-id>` 获取 `run.lock`（单 run 独占），从 `events.jsonl` 定位最新成功 task 与权威原生会话引用后通过 `SessionManager.open` 先交付历史再开放输入，control plane 启动空 Tree 并基于当前工作区（支持 `--cwd` 覆盖）创建新根环境。默认沿用 `policy.json` 记录的策略名、参数与声明式模式并从策略目录重编译源码（显式 `--policy <name>` 覆盖）。

## 4. 已知限制与回归入口

- **已知差距**：
  - 无统一 sub-agent 启动前 Hook；工具 checkpoint 仅覆盖进入 transcript 的顶层调用（`ctx.executeTool()` 嵌套调用无独立投机 checkpoint）。
  - `pi-code-rollback` 已打通同仓库快照关联（`targetId`、`ref`、`repoRoot`），但跨仓库 Git 对象迁移与 NLE 外部资源迁移仍不在范围；在飞推理停止先于历史整理、compaction 原文以外的任意 custom payload 外部引用仍待补全验证。
  - `custom` 交互提示直接 reject；挂起提示与进程内通知去重表均不跨崩溃恢复。
- **核心回归入口**：`make test-fast` 覆盖宿主、代理、通知、历史和 Policy 协议，`make test` 另覆盖工具执行、取消、投机端到端场景，以及完整 AScout 退出后移交原生 Pi 续跑（`tests/pi-post-ascout-handoff.mjs`）。独立入口包括 `node --test tests/pi-filesystem-tools.mjs tests/resume-ended.mjs tests/predictor-fact-e2e.mjs`，以及在安装 dsh 和构建 Rust 二进制后运行的 `node tests/dsh-speculation-fixture.mjs`。这些回归使用伪造 SDK 或本地伪模型。
