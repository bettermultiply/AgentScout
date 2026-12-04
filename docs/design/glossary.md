# 术语表

本表给出 AScout 标准术语的一句话定义与权威出处。完整语义以各设计文档为准：抽象概念见 [`../design-model.md`](../design-model.md)，目标语义见 [`branch-semantics.md`](branch-semantics.md)、[`effect-management.md`](effect-management.md)、[`speculation-contract.md`](speculation-contract.md) 与 [`control-plane.md`](control-plane.md)。

**权威范围**：一级架构以 `decisions.md` D-039 和 [`../architecture.md`](../architecture.md) 为准；Branch 状态机以 [`branch-semantics.md`](branch-semantics.md) 为准；投机决策抽象以 [`../design-model.md`](../design-model.md) 与 [`policy-decisions.md`](policy-decisions.md) 为准。

## 视角映射

`decisions.md`（Speculative Tree 视角）与 `speculation-decisions.md`（投机执行底座视角）描述同一个系统，跨视角关键术语对应如下：

| 底座视角 | Speculative Tree 视角 | 说明 |
|---|---|---|
| `commit` / `commit request` | candidate 显式提交 subtree | 同一提交语义 |
| Salvage / Promote | `accept` 的两种落实 | Salvage 移交选中结果并保留 AuB；Promote 替换主延续 |
| Discard / Preempt | `discard`（含 live-child discard） | 淘汰并清理子树的同义处置 |
| Equivalence `≈` | Proposal compatibility / 可接受条件 | 验证候选是否兼容权威真实结果或达到 validator 可接受标准 |
| Yield | 无直接对应 | 非终止地向权威交付中间客观结果或信号 |

## 系统级

- **AScout（Agent Scout）**：位于投机策略与执行机制之间的通用投机执行底座，使策略设计与底层隔离解耦。（`../mental-model.md`；`../architecture.md`）
- **run id**：AScout 管理的运行标识及 `runs_dir` 子目录名（新建前缀 `run-`，续聊保留原 id），与 Agent 原生 session id、task id 独立。（`../mental-model.md`）
- **Speculative Tree**：一个 Session 在控制面对应的投机树，以初始 Authority 为根记录所有 Branch 的派生关系。（`../mental-model.md` §4）
- **Task**：Agent 在 Session 中的一轮工作，从接收输入开始至完成本轮并等待用户输入时结束。（`../mental-model.md` §4；`branch-semantics.md`）
- **Instrumentation**：接入具体 Agent 的一侧，负责拦截执行点、按无状态静态过滤表筛选执行边界上报并落实控制命令。（`../architecture.md` §1；`agent-integration.md`）
- **Product Integration**：面向具体 Agent product 的接入适配层（如 Pi integration），连接产品内部执行点与通用 Interposer。（`agent-integration.md` §2.1）
- **control plane**：拥有 Session 的 Speculative Tree、Policy 绑定、状态校验与编排的控制主体。（`../architecture.md` §1；`control-plane.md`）
- **Runtime**：承载 Agent 一步动作并提供隔离环境、资源边界、外部效果协调与物化的完整执行系统。（`../architecture.md` §1；`runtime.md`）
- **runtime proxy**：Runtime 面向 control plane 的接入边界，呈现能力声明、规范化操作结果与事件。（`../architecture.md` §1；`runtime-adapter-contract.md`）
- **agent supervisor**：Runtime 中在 Branch 隔离环境外启动、监视并回收 run 唯一 Agent 宿主的组件。（`runtime.md`）
- **backend registry**：Runtime 内登记可用 backend 实现、接口与能力声明并汇集独立验证结果的组件。（`runtime.md`）
- **base runtime**：根据登记项创建并管理 backend 实例、维护 Environment 关联与启停顺序的 Runtime 组件。（`runtime.md`）
- **Guest Agent**：Runtime 在虚拟机 guest 内执行宿主命令的服务（`ascout-guest-agent`），非 Instrumentation 或 Agent。（`../development/runtime-adapter.md`）
- **交互接口**：Agent 侧声明、AScout 发现并转发的输入能力（命令清单、编辑器）与对话提示（confirm/select/input/editor）。（`agent-integration.md` §3.1）
- **`/ascout`**：TUI 内打开当前 Session 投机树的只读观察命令，用于查看 Branch 关系与投机状态。（`../development/decisions.md`）

## 实体与抽象

- **Edge**：描述完整投机形状的纯设计期抽象模型（`u --i--> v`），无运行时 id；九类 Decision 定义于其上。（`../design-model.md` §3.1）
- **Chance**：通过 `admit` 接纳的具体投机触发点（有运行时 id 与命中 `rule_name`），关联其下的 Proposal、Branch 与裁决。（`../design-model.md` §3.1；`policy-decisions.md`）
- **Branch**：Speculative Tree 中的单个分支节点，可选独占绑定一个 `Environment`；含后代时称“Branch 及其子树”。（`branch-semantics.md` §1）
- **Authority（Authority Branch）**：当前权威执行主线，主对话输入输出与正式产物沿该主线路由。（`../mental-model.md` §4；`branch-semantics.md`）
- **Proposal `î`**：Chance 边界上的不可变候选输入或推理配置（含 `allow_promote`、`environment_base`、`provenance`）。（`policy-decisions.md` §2.3）
- **`AssumptionSet`**：Branch 携带的未决 Proposal 引用集合 `frozenset[(chance_id, proposal_id)]`；为空当且仅当该工作已无未决依赖。（`branch-semantics.md` §2.1）
- **pending-result boundary**：真实 operation 结果未到的执行边界，控制面在此登记分支并按需绑定隔离环境。（`branch-semantics.md` §4.1）
- **真实结果 / `validator`**：前者指父 Branch 真实调用或输入产生的结果；后者是无真实结果或辅助裁决时判断可接受性的独立验证器。（`policy-decisions.md` §2.4、§2.6）
- **Predictor `S_u`**：`u` 的廉价实现或规则，产出 Proposal（由 `predict` 表达）。（`policy-decisions.md` §2.3）
- **OutcomeSlot**：真实 outcome 的投递槽位。（`branch-semantics.md` §4.1）
- **Disposition**：`dispose` 返回的处置意图，包括 `Promote`、`Salvage`、`Yield`、`Discard`、`Compensate`。（`policy-decisions.md` §2.7）
- **notification**：Policy 在 `Promote`/`Salvage`/`Yield` 中可选构造的非空白上下文通知文本，缺省零记录。（`agent-integration.md` §3.3）
- **Equivalence `≈`**：判定命中的可插拔同余关系，分 L0 语法相等 / L1 语义等价 / L2 效果同余 / L3 结果可接受四层。（`../development/spec-exec-abstraction.md`）
- **效果域与处置动作**：效果域表示访问的对象（`fs_read`、`fs_write`、`net_access`）；处置动作表示访问应如何处理（`allow`、`simulate`、`block`、`deny`）。命中多条规则时取最严格的动作。见[效果管理设计](effect-management.md)。
- **Fidelity 契约**：由决策组合与 Runtime 能力导出的保真度承诺（Trajectory-equivalent / Outcome-equivalent / Bounded-degradation / Best-effort）。（`policy-decisions.md` §5）
- **权威 session 文件**：汇总并整理为单一原生记录的权威执行历史（存在真实结果时预测后首条后续记录 `parentId` 改接真实结果 ID；无真实结果、仅由 validator 接受时保留候选原生历史）。（`agent-integration.md` §3.3）

## 操作与事件

- **Prompt / Abort**：control plane 分别要求 Instrumentation 向指定 Branch 发送输入，或中断当前执行。（`agent-integration.md`）
- **Output / TurnCompleted**：Instrumentation 报告指定 Branch 的实际输出，或本轮执行结束（不等于可 Promote）。（`agent-integration.md`）
- **ActionStarted / ActionFinished**：动作真实开始及终态（成功/失败/取消/超时）事实；执行前需要控制面裁决或结算时发送 `before_action_request`。（`agent-integration.md` §2.3）
- **AgentSessionReleased / BranchReleased**：Instrumentation 分别确认会话已释放、分支执行已释放（独立于 Runtime 清理）。（`agent-integration.md` §2.3）
- **StartCandidate / ResolvePending**：control plane 分别要求启动候选续跑，或下发等待点裁决。（`agent-integration.md`）
- **branch / commit / accept / discard**：分别指创建直接子分支、标记子树达提交条件、选出唯一赢家（Promote/Salvage）与淘汰子树。（`branch-semantics.md` §4）
- **resolve**：使用真实结果或 validator 验证 Proposal、落实裁决并传播依赖变化。（`branch-semantics.md` §4.4）
- **Yield**：候选非终止地向权威交付中间客观结果或信号，停止时以 `Salvage + Discard` 结算。（`policy-decisions.md` §2.7）
- **Salvage**：保留父会话并移交选中的已验证成果或文件，随后丢弃候选。（`branch-semantics.md` §4.5）
- **PublishOutcome**：真实 operation 完成后由机制自动将结果投递至 `OutcomeSlot` 的内部操作。（`branch-semantics.md` §5.3）

## 组件

- **PolicyDefinition / Policy DSL / Policy Engine**：分别为 Policy 源码集合、编写入口与承担编译和求值职责的入口组件。（`control-plane/policy-engine.md`）
- **Speculation Coordinator**：control plane 中协调树、Policy 求值与跨侧异步操作的角色（不拥有 Tree 或第二份状态）。（`control-plane.md` §2.4）
- **Gateway**：control plane 面向 Instrumentation、UI 与 Runtime 的统一受管通信边界。（`control-plane.md` §2.1）
- **Ledger**：只追加、带递增序号的异步旁路运行记录存储，用于对齐、审计与回放。（`control-plane.md` §2.6）
- **UI Projection**：位于 Gateway 与 Ledger 之间，按序号读取记录并维护界面缓存及读取位置的服务。（`control-plane.md` §2.6）
- **系统运行日志**：control plane 进程直接持有的固定格式逐行告警日志（仅可配 `log_path`）。（`control-plane.md` §2.6）
- **ASC-Proxy**：Instrumentation 进程内受管 Unix socket 客户端，同时管理控制连接与独立 Runtime 执行连接。（`agent-integration.md` §2.2）
- **Interposer**：Instrumentation 中承担拦截、静态过滤、执行前请求与等待点管理的实体。（`agent-integration.md` §2.3）
- **External Effect Coordinator**：Runtime 内负责跨网络外部 API 请求暂存、受控模拟、释放与取消的组件。（`effect-management.md` §4）

## 状态、机制与范围边界

- **BranchStatus / CleanupState**：前者合并 Branch 生命周期与运行状态（6 态），后者独立跟踪会话与环境释放（4 态）。（`branch-semantics.md` §2.2）
- **ChanceStage / AuthorityState**：前者刻画 Chance 阶段（5 态），后者刻画真实结果取得进度（4 态）。（`branch-semantics.md` §2.2）
- **`role` / `obligation` / `capability`**：分别指 `Authority`/`Candidate` 角色、未验证前提随子树保留的提交义务，以及宿主授予的受限权限。（`branch-semantics.md` §2、§4.3、§6）
- **Policy Decision / commit barrier / 伪装执行（`simulate`）**：分别为 9 类策略决策、效果释放屏障，以及在暂存真实请求上返回带标记模拟结果的执行方式。（`policy-decisions.md`；`effect-management.md` §2）
- **规范化资源记账**：按“无论如何都要花 / 纯浪费 / 部分成本”三分口径记账，涵盖 token 之外的资源。（`../development/spec-exec-abstraction.md`）
- **Shadow / Replay**：前者为投机与串行同跑用于审计校准的影子模式；后者为在独立运行中用录制输出检验系统反应的外部验证工具。（`../development/replay.md`）
- **透明嵌套 / 反射 gating / Speculation Contract**：分别为实例同构无感知嵌套、Policy 读取客观成本事实自主门控，以及三侧语义对齐契约。（`speculation-contract.md`）
- **范围决策（engine plane 排除）**：仅强制要求 Agent Boundary 与 Isolation Boundary；推理引擎内部 KV cache / partial-token 调度不在当前范围。（`speculation-decisions.md` D-013/D-024）
