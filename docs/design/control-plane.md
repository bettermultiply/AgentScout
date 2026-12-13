# control plane 设计

control plane 是 AScout 中 **Mechanism** 与 **Speculation Contract** 的控制面实现主体。它拥有每个 Session 的 Speculative Tree，协调 Policy Engine 求值与合法状态转换，并通过 Gateway 衔接 Instrumentation、UI 与 Runtime。

## 1. 总体设计

每个 Session 在控制面对应一棵 Speculative Tree，多轮 Task 共用该树；前台 CLI 管理单个 run，WebUI 模式（`--web`）支持同一控制面并发管理多个独立 run，正常关闭时收尾 task 并清理受管资源。

control plane 围绕三条基本原则运作：
- **事实分源更新**：Agent action 事实（区分 task、Branch 与 action identity）、Agent 元事件、命令回执与 Runtime 结果分别更新对应状态，不相互冒充完成。
- **策略校验与翻译**：加载 Policy 时结合 Runtime 能力校验决策合法性；运行时把 Policy 决策意图翻译为受控的 Branch 状态转换与环境操作，并确保 Policy 无法绕过系统硬约束。
- **外部工具直连执行**：工具执行由 control plane 授权交付执行访问信息，Instrumentation 经独立执行连接直连 Runtime，control plane 不代执行或中转真实工具结果；Candidate 验证必须以父分支真实 outcome 或独立 validator 的裁决为依据，不得以候选自身结果冒充父分支真实结果。

## 2. 组件与状态

control plane 由 **Gateway**、**Policy Engine**、**Speculation Coordinator**、**UI Projection**、**Ledger** 以及进程级**系统运行日志**构成：

### 2.1 Gateway

Gateway 属于 control plane，由 control plane 统一启停（不独立部署，不规定必须同进程，也不要求自动打开浏览器），是面向 Instrumentation、UI 与 Runtime 的统一受管通信边界：

- 负责连接/会话管理、握手、入口格式与身份权限检查、消息转交及可靠交付；与 Runtime 采用网络通信。
- 除通信所需暂时状态外，不持有 Speculative Tree、Branch 生命周期、调度、预算、Policy 或 Runtime 状态，也不承担投机编排。
- 通信统一不改变 runtime proxy 契约、Registry 证明职责或各侧既有权限边界。

### 2.2 Policy Engine

Policy Engine 是 Policy 进入 control plane 的唯一固定入口，只承担**编译 Policy** 与**对已编译 Decision 求值**，不持有树状态或执行裁决权（决策语义见 [Policy Decisions](policy-decisions.md)）：

- **加载期静态自洽与能力校验**：解析 DSL、固定策略源码依赖，联合 Runtime 握手能力一次性校验顶层 `requires` 及规则内/规则间组合自洽性（缺失必需能力时拒绝启动），并生成供 Instrumentation 筛选执行前上报的无状态静态过滤表。
- **求值隔离与受管状态**：声明式条件与内建模式由控制面在内存求值；自定义函数交由常驻多线程 Python 求值进程执行，禁止用模块全局变量承载跨请求状态。跨轮分支便签由树托管（`policy_state`，按状态版本校验写回）；跨任务持久键值记录（`record`）与任务终态异步回调（`on_task_end`）不参与树状态转换。
- **单次求值模型授权（`policy_model_grant`）**：模型凭证由提供方进程持有，控制面仅在当次求值的 Decision 白名单、配额与超时边界内代理 `model_complete` 请求，求值结束、超时或取消即刻撤销。

### 2.3 与 Runtime 内 backend registry 的协作

Runtime 在启动握手中报告可用 backend 身份与能力。Policy 加载时，由 Policy Engine 一次性确认 `requires` 声明的 backend 与能力存在且匹配，缺失时明确拒绝启动或按策略声明降级。接口解析与环境保证的独立验证属于 Runtime 职责。

### 2.4 Speculation Coordinator

Speculation Coordinator 负责推动每棵树的事件循环、调用 Policy 决策并协调跨侧异步操作；它本身不保存第二份投机状态，所有状态集中保存在所属 Session 的 Speculative Tree 中。

- **Environment 独占绑定**：Coordinator 先在树中登记无环境绑定的 Branch，向 Runtime 请求建立或派生（派生仅传父 Environment 身份与基准参数）；收到 Runtime 返回的 `environment_id` 后持久化写入 `BranchRecord` 并下发启动命令。创建失败若已产生残留环境，仍保存绑定以便清理。
- **执行前合并求值**：Speculative Tree 统一维护分支进度，根据 action 生命周期和执行边界更新轮次、工具计数等事实。收到 `before_action_request` 后，Coordinator 基于树的快照异步检查适用的 `extent`、`effect` 和 `admit`，树接收结果后生成控制命令或登记 Chance。权威模型边界需要收集 `Yield` 时，先完成相应结算。
- **待选集合与全局调度**：Tree 维护已 `admit` 但尚未启动的待选机会集合，向 `select` 与 `rebalance` 提供待选、运行与暂停工作及预算成本事实，并在硬约束复核通过后执行启动、暂停、恢复或抢占（抢占暂停分支并释放并发槽位，待父分支静止于动作边界时经 `match -> dispose` 结算）。
- **`resolve` 与异步执行**：每棵树顺序处理消息与状态转换，避免状态竞态；耗时的 Runtime 操作与 Policy 求值异步执行，不阻塞其他 Branch 推进，返回后须经树有效性复核方能应用（过期结果不得恢复已取消工作）。`task_started` 在向 Agent 交付 Prompt 前持久化，任务结束物化及失败语义见 [Runtime 设计](runtime.md) 与 [Agent 接入设计](agent-integration.md) §5。

### 2.5 效果处理的衔接

control plane 求值 Policy 的 `effect` 并下发处置命令。Instrumentation 拦截待决操作并落实命令，需外部协调的模拟或暂存由 Runtime 的 External Effect Coordinator 承担。control plane 无需跟踪跨 Branch 命令去重，只在 Branch 接受、丢弃或前提失效时通知相应暂存请求释放或取消；具体纪律见 [效果管理设计](effect-management.md)。

### 2.6 Ledger、UI Projection 与系统运行日志

- **Ledger**：以异步旁路、只追加（append-only）方式记录运行事实（Policy 决策、状态转换、验证依据、效果与清理结果、用量与失败事件），在成功写入时分配同一 run 内连续递增序号。用于状态对齐、问题定位、shadow/replay 与契约校验，不反向决定生命周期，也不以内存缓存代替失败写入。
  - **归档容错**：已退出 Tree 的 Branch 归档首次写入失败后，须先安全恢复完整行边界再重试一次；若仍失败，向系统运行日志与 UI Projection 报警（含 run id、Branch id 与原因）后释放 `BranchRecord`，不放回 Tree 或阻塞运行。
  - **会话引用**：Ledger 的 transcript 事实仅记录 `branch_id`、`session_entry_id`、`role` 与文件位置（必须先写原生文件再写引用，不承诺跨文件原子提交）。
- **UI Projection**：位于 Gateway 与 Ledger 之间，按序号读取已保存记录并维护可丢弃的界面缓存及连接读取位置，向 WebUI 和 TUI 提供统一观察数据，不拥有 Tree 或写回 Ledger。
- **系统运行日志**：control plane 进程直接持有的固定格式 UTF-8 逐行日志（UTC 时间、级别、组件、可选 `run=<id>`、单行说明），仅可配置 `log_path`，启动打不开即拒绝启动，不做轮转。报警可通过 UI Projection 转发，但不写入 Ledger。

## 3. 失败处理：消除失败执行的有效影响

对尚未接受的投机 Branch，失败或被淘汰后的语义约束与清理流程统一遵循 [Branch 语义设计](branch-semantics.md) §4.6：control plane 沿固定状态入口撤销其控制状态并触发 Runtime 停止与回收；审计旁支保留，不可挽回失效时可选用 `Salvage` 回收可移交成果。

## 4. 与 runtime proxy 的衔接

control plane 经 Gateway 按 [runtime proxy 契约设计](runtime-adapter-contract.md) 与 Runtime 通信，不耦合底层 Overlay、容器或虚拟机实现细节，并依据 Registry 验证状态与运行期真实回执更新视图。

## 5. 只读观察

control plane 对外提供只读观察事件（经初次全量折叠列表 + 携序号 SSE 增量推送，不公开内部 Tree 或命令实体），所有事件携带序号、记录时刻与所属 task：

- **生命周期与环境事件**：投射 Branch 创建、`BranchStatus`、`CleanupState`、`ChanceStage`、`AuthorityState`（具体枚举见 [Branch 语义设计](branch-semantics.md) §2.2）、权威切换及经确认的隔离环境事件；未确认前保持未知状态。
- **对话内容事件**：仅通知某 Branch 对话更新，正文通过按 Branch 的只读接口按需拉取，并与角色、状态一并呈现；候选与主对话隔离展示。
- **用量与投机收益结算**：按一次投机发布一条结算事件（不按单次模型调用重复发布），分时间、金钱两维，实测与估计严格分开展示和累加（缺失留空，不填零或混加）：
  - **工具投机命中**：时间实测 = 权威 `ActionFinished` 的 Instrumentation 时刻 − 投机起点；金钱项均为空。
  - **模型投机命中（有权威模型校验）**：时间实测 = 权威推理耗时 − 快速模型推理耗时；金钱实测 = 权威费用 − 快速模型费用（取自双方 `Usage`，任一缺失则实测留空）。
  - **模型投机命中（无权威模型、仅校验器）**：实测留空，仅写估计部分并注明依据。
  - **未命中**：时间只记权威路径因此增加的额外延迟负值（无可靠测量时留空，不用候选时长替代）；金钱实测 = −(候选累计费用)。

## 边界与不变量

- **单一状态权威**：Speculative Tree 状态只由所属树的事件循环顺序改写；Gateway、UI Projection 与 Ledger 均不拥有或重裁树状态。
- **事实不越界伪造**：Agent 回执、Runtime 环境结果、文件写入提示与命令发送彼此独立，不互相替代确认。
- **观察与收益诚实**：缺测维度保持为空，禁止用零值、估算填充实测或把用量直接等同于收益。

## 相关文档

- [架构](../architecture.md)：三侧全局结构与模块划分
- [Branch 语义设计](branch-semantics.md)：Tree、Branch 与 Chance 状态机定义
- [Policy Decisions](policy-decisions.md)：九类决策语义与单调结算管道
- [Instrumentation 设计](agent-integration.md)：接入侧事实采集、交互接口与历史整理
- [runtime proxy 契约设计](runtime-adapter-contract.md)：Runtime 能力声明与线上操作契约
