# runtime proxy 契约设计

本文定义 Runtime 通过 **runtime proxy** 面向 control plane 的正式接入契约，涵盖生命周期操作、身份顺序、隔离声明、Registry 解析校验与失败收敛。

## 1. 契约边界

runtime proxy 负责把 control plane 经 Gateway 发来的环境操作映射到具体 Runtime，并把实际结果与事件规范化返回；transport 与 wire format 由 runtime proxy 自行决定，但不得改变操作原子性、身份校验或状态所有权。

- **独立事实边界**：Runtime 的操作状态、环境资源与剩余责任归属 Runtime，按 `request_id` 与 `environment_id` 关联；control plane 不直接修改 Runtime 可变状态，Runtime 也不解释 Agent prompt、候选质量或 Speculative Tree 视图。
- **身份隔离**：`ControlSession` 仅代表控制网络连接；`environment_id` 由 Runtime 在建立/派生时生成返回，control plane 持久化 Branch 绑定后引用该 ID，不向 Runtime 传 Branch 身份，也不以 workspace 路径推导权限或分支归属。
- **部署解耦**：节点持有静态 Backend、Service Adapter 与 `allowed_roots` 配置；每次 run 的隔离路径随初始请求发送，实际校验与环境分配归 Runtime。

## 2. 环境操作

### 2.1 固定生命周期操作

所有合格 runtime proxy 必须完整支持以下六类固定操作（不降级为可选能力声明）：

| 操作 | 契约语义 |
|---|---|
| `establish_environment` | 按请求的 `isolated_paths` 建立可用的初始隔离环境并返回 `environment_id`。 |
| `launch_agent` | 由 `agent supervisor` 在 Branch 隔离环境外的可信宿主启动、监视并回收 run 唯一的 Agent 与 Instrumentation 宿主（control plane 只指定产品与版本，不下发 shell 命令）。 |
| `accept_environment` | 指定 `SpB` 来源环境与授权方式向直接父级移交：Runtime 暂停目标、等待来源写者并按能力合并；Full 允许直接接替来源环境并在回执标明后续身份与执行地址，Part 仅移交获准成果且保证文件级依赖完整。 |
| `suspend_environment` | 阻止新操作，促使在飞操作完成或返回明确未完成状态（`preserved` 保持状态）。 |
| `resume_environment` | 让静止环境恢复接受操作，原有状态与隔离边界保持不变。 |
| `cleanup_environment` | 先停止环境内受管操作与进程，再回收环境资源、临时状态与租约；失败须如实报告残留并支持新请求 ID 重试。 |

`isolated_paths` 条目可用字符串路径或 `{path, target?, publish?}`；`path` 是宿主源目录，`target` 默认为源路径，`publish` 默认为 `true`。节点规范化源路径，并在配置非空 `allowed_roots` 时拒绝不属于任何允许目录的请求。文件系统后端拒绝状态目录重叠；空清单回退到节点静态路径。旧请求 `{"operation":"establish_environment"}` 等同空清单。

基础状态闭环：`established(可用) ⇄ suspended(静止) → cleanup(清理)`。部分完成或失败时必须返回环境实际停留状态。

### 2.2 环境派生操作（可选）

- **`mark_environment { mark_id }`** / **`release_mark { mark_id }`**：在支持标记的环境上创建或释放只读分叉基准；标记归属 Chance，释放后仅在子环境仍引用时保留。
- **`branch_environment`**：默认基于父环境 `base_mark_id` 派生独立子可写层（无需再暂停或读取父可写层）；`environment_base: "initial"` 从任务初始工作区派生（不兼用标记，不合入父增量）。不支持派生的后端须显式返回 `Unsupported`。

### 2.3 非干扰与共享环境

control plane 强制每个 Branch 独占一个 `environment_id`；Runtime 内部可在多个 Environment 间多对多共享 Backend instance（`backend_id` 不暴露给 control plane），前提是通过 `non_interference` 声明证明相互之间及与权威路径的隔离保证（独立环境、写入暂存、作用前阻止等）。

### 2.4 扩展环境操作

固定与派生操作之外的扩展（如未来 `migrate_environment`）须纳入 AScout 统一契约定义后方能被 control plane 调用；runtime proxy 不得通过能力声明暴露私有操作。

### 2.5 环境工具操作

Runtime 可在能力声明中登记环境工具（含 `name`、`description`、`parameters` schema），供 Instrumentation 经独立执行端点直接调用：
- **`tool_context`**：在握手中通过 `capabilities.features` 声明并供 Policy `requires.runtime_features` 校验，仅读取公开上下文以辅助预测。
- **执行隔离边界**：环境工具不创建 Branch；Candidate 调用遵守 Policy 与隔离门槛，未声明的工具不得调用，系统外模型回放仍按相同门槛真实执行工具。

## 3. 操作身份与顺序

### 3.1 身份与关联

- **建立与绑定**：初始请求不携带预定环境 ID；派生请求携带父 `environment_id` 与基准参数。Runtime 创建后返回新 `environment_id`，control plane 绑定 `BranchRecord.environment_id` 并下发执行地址（创建前允许无绑定，失败若产生残留环境仍保存绑定用于清理）。续聊发起新初始建立请求。
- **请求幂等**：control plane 为每次请求分配 `request_id`。同一连接内重发相同 `request_id` 表示等待原操作并复核内容一致，确保每个业务请求至多执行一次；失败后重试须使用新 `request_id`。

### 3.2 顺序与中断

同一环境同一时刻顺序排队执行一个操作；`suspend_environment` 与 `cleanup_environment` 优先排队并可打断正在进行的操作，被打断操作返回明确中断或部分完成状态。契约不单设操作级取消，需要终止环境工作时使用 `cleanup_environment`。

### 3.3 超时

请求超时由 control plane 掌握。超时后 control plane 可用原 `request_id` 安全重试等待结果，或直接转向清理；runtime proxy 不自行判定调用方超时。

## 4. 隔离声明

runtime proxy 须针对以下 7 类环境内容逐一提交隔离声明（不承担某类时显式标为 `not_applicable`）：

| 环境内容 | 关注对象 |
|---|---|
| `process` | 环境内进程、进程树关系与环境级执行 |
| `workspace` | 环境可见的文件、目录与临时工作区 |
| `memory` | 环境内存、共享内存与可访问执行状态 |
| `I/O` | 文件描述符、标准输入输出、本地 IPC 通道 |
| `network` | 网络命名空间、端口、socket 与环境间网络访问 |
| `resource` | CPU、内存额度、进程数、句柄与临时存储 |
| `environment-local control surface` | 环境操作控制入口及权限（宿外 Instrumentation 不在内） |

每项声明使用同一组属性，**禁止使用“未知”取值**（无法担保时诚实取最弱值 `full` / `residual`）：
- `visibility` / `modification` / `interference`：`none`（强） > `scoped` > `full`（弱）
- `lifetime`（静止/恢复期间保持）：`preserved` > `reset`
- `cleanup`（清理后残留）：`none` > `residual`
- `scope` 与 `limitations`：使用受控词表的结构化条目（自由文本仅作补充，不参与比较）

## 5. 能力声明与解析

runtime proxy 提交反映当前实例与实际配置的 **`AdapterDeclaration`**（含 `contract_version`、`adapter_instance`、`runtime_configuration`、`environment_contents`、`non_interference`、`environment_tools` 与 `deployment_conditions`）。

`backend registry` 经以下流程生成带有独立验证证据的 **`CapabilityView`**：

```text
AdapterDeclaration
    -> 结构解析与完整性/冲突检查
    -> 检查所需标准接口是否存在且可解析
    -> 结合独立验证结果与证据
    -> CapabilityView（供 Policy Engine 匹配、拒绝或降级）
```

- **验证身份独立**：`validation_status` 与 `validation_evidence` 仅能由 Registry 生成，runtime proxy 不得自填；接口可解析只代表可接入，不自动把环境保证标为已验证（当前接入范围见 [runtime proxy 接入指南](../development/runtime-adapter.md#当前接入范围)）。
- **比较规则**：`non_interference` 不按机制名称排序，仅按覆盖范围与限制的包含关系比较；`deployment_conditions` 或配置变化必须产生新声明并重新经过 Registry。

## 6. 验证状态

- **已验证**：独立主动验证证明在声明范围内兑现保证。
- **未验证（`unverified`）**：尚无充分证明但未失败；默认不按已验证能力使用，仅在部署方显式确认后受限使用（确认不改变其未验证状态）。
- **验证失败（`verification_failed`）**：主动验证证明声明不成立，不可通过配置确认绕过。

## 7. 结果、事件与失败收敛

### 7.1 操作结果与异步事件

- **操作结果**：禁止仅返回布尔 `success`；必须包含操作状态（已接受 / 进行中 / 完成 / 失败 / 部分完成 / 不适用 / 不支持）、环境实际停留状态、按内容归类的已处理与未完成资源、是否仍需后续操作、是否可接受新操作及失败原因。
- **异步事件**：主动上报异步操作完成与非操作直接导致的环境状态变化（如意外退出），作通知辅助，权威确认仍以请求结果为准。

### 7.2 失败收敛与配置变化

- **诚实收敛**：环境未建完、清理仅删 metadata、命令仅发出、或依赖拦截却未覆盖入口等情况，严禁报告为成功。环境回执不得冒充 Branch 裁决。
- **运行期偏差与降级**：runtime proxy 配置在运行期保持不可变；一旦证据显示实际行为与声明不符，Registry 立即将 `CapabilityView` 收缩到仍成立的已验证范围，control plane 停止并清理依赖失效能力的投机活动，后续重新验证通过亦不自动恢复已停止分支。

## 相关文档

- [Speculation Contract 设计](speculation-contract.md)：Policy 与 runtime proxy 之间的总体契约
- [Runtime 设计](runtime.md#runtime-的组件职责)：backend registry 的归属与整体责任
- [control plane 设计](control-plane.md)：control plane 如何使用能力视图与处理结果
- [runtime proxy 接入指南](../development/runtime-adapter.md)：Backend 实现建议与当前接入进度
