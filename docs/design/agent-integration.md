# Instrumentation 设计

本文展开 [AScout 架构](../architecture.md) 中的 Instrumentation，定义 Agent 产品如何接入 AScout 的受控路径，以及端侧组件、执行事实、交互接口、会话历史整理与任务终止的责任边界。

## 1. 总体设计

Instrumentation 运行在 Branch 隔离环境外的可信宿主（由 Runtime 负责启动、监视与回收），围绕 Agent 主进程及其 sub-agent 提供本地管理，维护 Agent 上下文与 Branch 映射。

其核心职责分为两类：
- **拦截与事实采集**：识别真实 operation 的开始、`pending-result boundary`、完成和 outcome。根据 control plane 下发的无状态静态过滤表判断是否需要请求裁决，并持续上报执行事实。
- **执行与会话管理**：执行 control plane 下发的挂起、放行、取消与候选会话启动/接替命令；对需要独立环境的 Branch，通过 control plane 授权的执行连接直连 Runtime 发起文件与工具操作。

## 2. 接入组件

通用宿主引擎组合 Interposer 与 ASC-Proxy，管理控制命令分发、执行等待点、通用事件上报与遥测，并通过产品驱动调用原生会话生命周期和交互接口。

### 2.1 Product Integration

Product Integration 面向具体 Agent product，以最小产品改造接入其内部执行接缝，向 Interposer 报告步骤并在真实调用前落实继续、挂起、取消与候选 session 接替：
- **真实前拦截原则**：只有产品确实提供执行前接缝时，才能声明支持对应 action 投机；输出观察事件（如 `message_start`）不能冒充执行前 Hook。
- **不入侵业务逻辑**：从原调用返回路径自动采集 outcome，不要求 Agent 主动调用 AScout API；产品专有的消息、checkpoint 与 SDK 细节留在 Product Integration，不进入通用宿主引擎。
- **工具参数适配**：负责将产品工具参数、schema 与结果格式适配为通用 Runtime 操作，一次完整工具调用对应一次完整 Runtime 操作；Runtime 与 Backend 不加载产品 SDK。

### 2.2 ASC-Proxy

ASC-Proxy 是 Instrumentation 进程内的受管 Unix socket 客户端（不是独立代理进程，不需用户手动管理），同时持有两条通道：
1. **控制会话（经 Gateway 连 control plane）**：关联 Agent、Branch 与 action，提交执行事实、控制请求与 outcome，接收控制命令与编译后的无状态静态过滤表。
2. **独立 Runtime 执行连接**：使用 control plane 交付的执行访问信息，按 `environment_id` 与 `operation_id` 向目标环境端点直连发起 `read_file`、`write_file`、`replace_text`（目标内存全量检查匹配后原子落盘）、`list_directory`、`exec` 及 backend 声明工具。

**执行连接边界**：
- 未绑定环境的候选可先运行；首次触及受管环境操作时，通用宿主请求环境，ASC-Proxy 暂停同一分支的相关操作直到绑定完成。分支中止、丢弃、关闭或宿主退出时取消挂起的等待。
- 同 Environment 内受管 `write_file`/`replace_text` 按解析后的 `canonical path` 串行队列执行（`exec` 内部任意写不在该队列约束内）。
- 执行端以 `generation` 与共同准入边界协调 Branch 取消与新操作：取消立即关闭准入并推进 `generation`，等待活跃操作终态与后台写者排空（`drain`）完成后才允许新 generation 进入，确保延迟旧请求无法在清理后复活。
- 取消必须等待 backend 返回确定终态，不以本地等待结束替代。

### 2.3 Interposer

Interposer 负责产品无关的执行前拦截和等待点管理。

- **无状态静态过滤**：用操作种类、名称和控制面已绑定的规则判断是否需要上报。静态条件可排除准入检查，可标记候选需要检查 `extent`，也可识别已隔离且静态允许的工具。没有裁决或 `Yield` 结算需求时，执行前无需往返控制面，action 生命周期事实仍照常上报。
- **合并请求**：需要准入、候选推进或效果检查，或权威模型边界需要结算 `Yield` 时，发送一次 `before_action_request` 并挂起。控制面检查适用的 `extent`、`effect` 和 `admit`，Interposer 落实放行、挂起或拒绝。策略可在放行 Bash 时附带 `fork_trigger`；Runtime 保留原命令文本，外层 Bash 在执行所选语句之前同步触发一次执行中快照（支持单行管道和常见重定向）；触发与快照机制分离，不增加新的 Action。
- **通用 action 协议**：围绕 action（模型推理、工具执行、启动 sub-agent 等）而非角色组织事件，关联 `task_id`、`branch_id`、`action_id`、`action_kind` 与可选 `parent_action_id`：
  - `before_action_request` 在执行前登记等待点和 action 身份；`ActionStarted` 记录动作实际开始时刻。
  - `ActionFinished`：报告终态（成功/失败/取消/超时）与 `evidence`，配对原 `action_id`。
  - **源侧时间戳与用量**：事件自带 Instrumentation 测量的 Unix 毫秒 `timestamp_ms`，`Usage` 关联 `action_id` 并报告真实起止时间；确实无法配对的模型后台调用以 `action_id: null` 如实上报，不伪造或丢弃。
  - **元事件与命令回执**：Agent/Branch 生命周期元事件与 `CommandResult` 只确认 Instrumentation 侧落实状态，不代替 Runtime 环境建立或清理回执。
- **等待点放行模式**：支持 `eager`（选中后立即并行放行真实调用，工具边界先打只读增量基准）、`lazy`（候选先行，全部不可接受或失败后放行原调用一次）与 `absent`（不放行原调用）。

## 3. Agent 执行接入路径

### 3.1 主对话、只读观察与交互接口

- **权威路由分离**：端用户始终面对稳定的主对话 Session；合法 `Promote` 后由接入层切换底层权威执行及输入、输出与中断路由，不中断用户会话。未获接受的候选内容与主对话隔离，仅支持只读观察。
- **交互接口**：Agent 侧声明并提供的命令清单、编辑器能力及对话式提示（`confirm`、`select`、`input`、`editor`），AScout 仅负责发现、排版与转发，不硬编码命令表或解释提示语义。
  - 命令清单在初始权威 session 启动与资源发现完成后获取一次，输入 `/` 仅筛选缓存，权威切换与重连复用该清单。
  - 候选 Branch 上触发的提示挂起，仅在晋升为权威后转给用户；分支丢弃、清理或退出时取消挂起提示。AScout 不为无人回答的提示增设默认超时或自动应答；首版交互能力承诺工具执行前批准/拒绝与整轮中断。

### 3.2 候选启动、并发推进与 Part 复用

- 候选从已登记的 checkpoint 启动独立 session，注入预测 `toolResult`（保留文本/图像块顺序、错误状态与消息详情）或以替代模型继续推理；替代模型只在候选内执行，不替旧父调用完成。
- Parent 获准放行并取得真实工具结果后照常接收；仅在存在存活候选等待裁决时，Parent 在进入下一轮模型推理前等待裁决收敛，否则立即继续。
- 同一消息含多个工具调用时，每个操作独立准入；候选续跑前须配对整批真实结果，不重复执行其他已完成的调用。若原调用批次仍在执行前等待点，`Part` 可按工具成果或合法 Scope 原子移交其中可独立成立的调用，其余调用沿正常路径完成。

### 3.3 单一最终权威 session 与真实结果通知

- **最终历史整理**：运行期允许多 session 独立追加记录（含 `compaction` 与 `custom`）。Instrumentation 在权威回合完成（含取消收尾）及进程退出时汇总为单一权威 session 文件。存在真实结果时，保留预测输入节点，并将预测后第一条后续记录的 `parentId` 改接真实结果 ID；依赖独立 validator 接受且无真实调用时保留候选原生历史。原主与被丢弃分支保留在文件旁支用于观察和恢复，但不赋予执行权。整理后的恢复上下文不承诺与运行期完全相同，且状态交接正确性由机制保证，不以历史父链整理代替运行期状态交接。
- **真实结果通知（`notification`）**：是否向获胜候选追加真实结果通知由 Policy 的 `dispose` 决定，缺省完全不追加（无占位消息）。若配置了非空白 `notification` 文本，仅在 Runtime 接受成功后以产品原生非触发方式（如 Pi `sendCustomMessage(..., {triggerTurn:false})`）持久化追加，不新启 turn 或中断当前推理，并在清理或 EOF 前核对落盘确认；`compaction` 原文保留。

### 3.4 向候选追加结果与原地续跑

`Yield` 选择的权威只读结果追加到候选会话，而不是替换其上下文，且不会打断在飞推理。候选停下后，可在同一会话与环境切换模型并续跑，保留此前的推理与工具记录。整体接替时不整理或拼接败者分叉后的会话；接入层切换到胜者，再按原流程回收败者。

## 4. 部署与生命周期


Instrumentation 与 Agent 宿主位于隔离环境之外，模型、内存与控制通信直接走宿主路径；Branch 建立独占环境后，受管文件与进程操作经执行访问地址路由至目标环境，宿主本身不随挂载切换或物化而重启。

## 5. 任务终止与续聊

- **任务终止**：`Ctrl-C` 或退出请求触发整轮终止。Instrumentation 中止在飞执行并如实上报完成事实，control plane 收尾候选及相关写入后交由 Runtime 物化并报告结果。`Ctrl-C` 保留程序与权威会话留在对话中以待下一轮输入；物化失败必须明确报错，不得宣告任务成功。原生取消帧不自行等同于 Chance 被 Discard，已发起动作须取得确定回执。
- **已结束会话续聊**：按运行记录中的权威原生会话文件打开（如 Pi `SessionManager.open`），先向界面交付已有历史，再开放输入；后续新 prompt 在当前工作区新建的根环境上运行，并照常参与投机准入。

## 边界与不变量

- **once-only 语义**：除策略明确的失败/降级后回退规则外，真实被拦截操作在权威路径上最多执行一次；取消与重传不得造成重复执行。
- **未适配即非隔离**：产品扩展或自定义工具绕过受管执行端点直接访问宿主文件系统或 shell 时，不获得 Branch 隔离保证。
- **汇总不替代运行交接**：最终单一文件仅代表经过验证的历史视图，不能仅靠重写文件父链替代运行期环境合并、在飞推理停止或外部资源交接。

## 相关文档

- [AScout 架构](../architecture.md)：三侧调用路径与模块边界
- [Branch 语义设计](branch-semantics.md)：Branch 生命周期、状态机与裁决约束
- [control plane 设计](control-plane.md)：Gateway 后的控制路径与观察投射
