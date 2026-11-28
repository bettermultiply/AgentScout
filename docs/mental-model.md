# AScout 心智模型

AScout 管理的运行身份称为 run id，对应的保存位置称为“运行记录目录”。Agent 原生会话仍使用 session/session id，工作区仍为 workspace；run id 与 task id 分别独立，新用户 prompt 仍开始新 task。

AScout（Agent Scout）是面向 Agent 投机执行的通用底座。Agent 可以在不修改自身执行逻辑的情况下接入，但接入实现应尽可能保持修改面小；具体产品仍可能需要 产品专用适配。AScout 提供一套自己的 Runtime：它承载 Agent 的一步动作，使动作能够正常、正确地运行，并把动作对真实世界或权威主线的影响限制在允许范围内。Runtime 的具体隔离和执行能力可以通过不同方式实现，并不绑定某一种后端。

## 1. 定位 - 为什么需要 AScout

投机执行想要解决的问题是，Agent 在执行过程中经常需要等待一个慢结果——例如，远程 API、用户决策、CI 测试——它会阻塞后续推理执行，甚至主导整个执行流程。投机执行允许在结果尚未到达时按预测提前推进后续步骤，从而加速整个执行过程。而不同投机执行策略所依赖的不同的准入、预测、验证、隔离、取消与复用等能力，正是 AScout 抽象为统一机制的那组能力。

现有投机执行工作大多针对特定执行对象或特定状态域设计，能力与任务绑定，方案之间难以组合，也无法让不同任务选择不同策略。这些[问题](problems-and-goals.md)集中表现为策略孤岛、隔离碎片化、上下层脱节三个缺口。

AScout 通过统一的投机执行机制连接策略与运行时，承接不同策略在预测、验证、拓扑和处置等方面的差异，使策略能够独立选择和组合，而不绑定具体的执行实现。投机执行涉及的不同状态与效果也通过同一框架纳入管理，并由明确的契约约束策略要求与运行时能力之间的匹配；当运行时无法满足策略要求时，AScout 不会静默改变策略语义，而是拒绝执行或进行明确降级。

落在使用上：
- 端用户提交任务并得到结果，通常无需感知背后的投机分支。
- Agent 可以在不修改自身执行逻辑的情况下接入 AScout，并获得由 AScout 和 Runtime 共同提供的投机执行能力；具体接入方式应尽可能保持修改面小。
- 部署方负责选择和配置可用的 Runtime 能力及其接入方式，并根据部署条件选择可运行的 Policy。
- Policy 作者只需专注于算法设计，例如如何预测、如何判断命中、如何选择拓扑、成本和处置方式，不必负责底层机制的具体实现。

AScout 不是某个固定算法，也不要求每个动作都建立完整、昂贵的独立环境。它也不承诺每个任务必然加速；是否投机、何时投机以及如何投机，由 control plane 根据所绑定的 Policy 决定。Runtime 可以按任务需要共享、复制、写时复制、重建或恢复状态，并优先使用满足要求的低成本方式。投机策略能否执行以及能够达到什么保证，则取决于 Runtime 能力、运行时条件和 Speculation Contract。

当前发布路线聚焦 coding Agent：v1.0.0 交付开发者可以实际接入、编写策略并验证收益的通用底座；CUA 等更广泛 Agent 可作为 v2 方向。阶段目标见 [版本规划](development/roadmap.md)。

记录、保存和恢复属于正常 AScout；模型输出回放是系统外的验证工具，通过正常模型接口及用户输入接口驱动普通运行，不进入运行机制。具体边界见[记录与回放](development/replay.md)。

系统最终必须把 Authority 的结果物化到现实。Agent 完成本轮工作、开始等待用户输入时，task 完成；正常完成须在无存活候选且任务相关写入完成后物化，不为物化暂停执行。Runtime 向 control plane 报告物化结果；物化失败按操作失败处理，control plane 必须等物化成功后才能宣告任务成功。Agent 常用的 Ctrl-C 或退出均终止任务，取消、失败和终止须结束候选并等待相关写入完成后物化。Ctrl-C 保留程序和 session，留在对话中，待上述处理完成后可接下一轮；物化失败须显示失败，不能宣告成功。目标边界见 [Runtime 设计](design/runtime.md)。

文件系统物化按 Authority 增量最终视图直接覆盖受影响路径，保留未涉及路径，不检测或报告物化冲突；禁止复制整个挂载。任务完成须等待物化确认，完成后以新的受管增量基准继续执行。具体写回范围和属性保留要求见[物化提案](fs-backend/materialize-proposal.md)；组合 Runtime、工具接入和存储后端的验收状态见[当前实现](fs-backend/current-state.md)。

## 2. AScout 的工作模型

Agent 以 action 及其结果报告执行事实，action 不限于工具调用。Agent 与 Branch 的生命周期、Agent 对控制命令的回执、Runtime 的操作与环境事实分别归属各自产生方；control plane 据此更新 Tree，不以“发出命令”冒充“已完成”。

投机执行由一组可组合的阶段构成，而不是固定的线性流程：机会发现 -> 待选准入 -> 启动选择 -> 预测生成 -> 过程执行 -> 验证 -> 处置与提交。AScout 可以暂存已经准入但尚未启动的机会；Policy 在同一 session 内全部有效待选机会之间选择现在启动哪些，并可以调整已经运行或挂起的投机工作。Policy 可以选择、替换和组合这些阶段，但被启用的阶段仍需遵守必要的数据依赖和 AScout 固定的正确性、隔离、资源与副作用约束。投机执行可以基于尚未确认的 Proposal 提前开展后续工作，并在获得权威依据或其他可接受性判断后继续、Promote 或结束。Parent 获得工具真实结果后照常接收结果。有存活候选等待裁决时，Parent 等本次裁决收敛后再进入下一轮推理。没有存活候选，或裁决结束但未接替 Parent 时，Parent 立即继续。Policy 接受后，正式提交还要求 Proposal 有效且候选进展与 Parent 相容。工具准入与结果兼容性由 Policy 结合实际能力判断，不由固定工具数量或结果类型代替策略决策。

Policy 将可替换的投机决策组织为整棵树的全局调度与按操作匹配的命名局部规则。每个 Chance 由第一个通过准入的规则产生，之后沿用该规则的局部决策。Agent 接入层和控制面各自采集执行事实，并根据职责落实决策。固定草稿由控制面直接生成 Proposal；候选的轮次上限和停止边界由接入层执行。不能晋升的候选可交付成果，但不会阻塞父分支的结果裁决。Runtime 为动作提供所需的环境与隔离。Policy 的能力要求和运行约束由 Speculation Contract 约定。

工具与模型推理均可 eager 并行启动真实调用，或 speculative-first 将真实调用挂在执行前、让独立候选先行。`resolve` 包括验证、裁决和依赖传播。接受时先阻止双方开始新调用，暂停目标环境，再等待候选自己已开始的调用和受管写者收敛。Full（`Promote`）把 SpB 状态合入 AuB，保留 SpB session 和后代，后续调用使用 AuB 的合并环境。Part（`Salvage`）只移交选中的结果与所需状态，保留 AuB session，丢弃 SpB 及其后代。`Yield` 允许仍存活的 SpB 向父分支／Authority 交付中间客观结果或信号，并继续在自己的隔离环境中执行。父分支／Authority 离开分叉点后，仍在运行的候选可继续 `Yield`，在 Authority 下一轮推理前批量交付工具和模型成果。候选停止后可通过 `Salvage + Discard` 结算剩余成果，Authority 会话和 Chance 的赢家保持原状。Full 以候选增量覆盖同路径改动并保留其余 AuB 进展，Part 检查所选范围的冲突，full 降为 part 须经 Policy 预先接受。全部候选不可接受时，尚未执行的原调用放行一次，已完成的工具调用按上述规则放行下一轮推理。

工作模型的完整权威描述见 [设计模型](design-model.md) §2。

## 3. 支撑模型

AScout 用三个支撑模型承接不同投机执行策略在预测、验证、拓扑和处置等方面的差异：

- **投机过程与 Policy Decisions**：Edge 描述完整投机过程的形状，供设计 Policy 使用，没有运行时 id。Chance 是经准入的具体投机触发点，也是控制面追踪的运行时对象。一个 Chance 可有多个 Proposal 和候选 Branch。候选基于不可变 Proposal 提前工作，验证后由 `resolve` 收敛。
- **状态与效果**：Agent 接入层管理 Agent 会话的内部状态，Runtime 为动作提供执行环境和效果边界，控制面决定何时接受或丢弃候选。
- **Speculation Contract**：约束 Policy、控制面与 Runtime 的可观察语义，使能力要求和执行结果可以核对。

支撑模型的完整权威描述见 [设计模型](design-model.md) §3；各模型的细节分别见 [Policy Decisions 设计](design/policy-decisions.md)、[效果管理设计](design/effect-management.md)、[Speculation Contract 设计](design/speculation-contract.md) 与 [control plane 设计](design/control-plane.md)。

## 4. 系统结构

### 4.1 责任边界

- **Agent 接入层（Instrumentation）**接入 Agent 的执行点，管理 Agent 会话，报告真实调用和执行事实，并落实接入侧的控制命令。
- **控制面（Control Plane）**拥有投机树，编排策略决策，检查分支转换和提交条件。每棵树顺序处理事件，耗时工作异步返回。
- **运行时（Runtime）**承载动作，管理 Environment、隔离、资源和效果，并报告操作结果。

组件、通信和部署边界见 [架构](architecture.md)。

### 4.2 核心对象与所有权

一个 Session 对应一棵 Speculative Tree，多轮 Task 在同一树中继续。Task 是 Agent 的一轮工作，Agent 完成本轮工作并开始等待用户输入时结束执行。系统确认物化成功后报告 Task 成功。

Branch 是 Tree 中的单个分支节点，拥有自身的状态。涵盖嵌套后代时称为“Branch 及其子树”。Authority 始终指当前权威执行主线。Branch 与运行时的关系为 `Branch -> Option<Environment>`。Branch 可以先登记，待 Runtime 返回 Environment 身份后再绑定。控制面拥有树与绑定关系，Runtime 拥有环境及其资源。

分支裁定淘汰后立即进入 `Discarded`，资源释放另有清理状态。任务物化须等待相关写入和清理收敛。完整状态与资源依赖见 [Branch 语义设计](design/branch-semantics.md)。

用户始终通过同一主对话操作当前有效的权威主线，也可只读观察候选。候选内容和主对话分开展示。接受操作负责保留相应的会话和状态，外层权威切换才改变用户的输入输出路由。

状态交接正确是机制必须保证的条件，不能仅以路由切换或历史整理代替。最终保留单一权威 session，表示经过验证、用真实结果整理后的执行历史；它不再要求准确复原候选当时收到的预测输入。因此，原始运行上下文与从整理后历史恢复的上下文可能不同。历史整理不决定权威，也不直接替换运行中的上下文；具体语义见 [Agent 接入设计](design/agent-integration.md) §3。

已正常结束的对话可以按原 run id 打开权威会话。control plane 从当前工作区为接下来的执行建立新根环境和空 Tree。下一条 prompt 开始新 task，照常经过投机准入。策略默认沿用上一轮启动时记录的名称和参数。具体入口见 [control plane](design/control-plane.md) 和 [续聊实现](development/recovery.md)。

浏览器 UI 与 TUI 共享观察事实和操作接口。用户从当前 Session 的树选择分支进行只读观察。界面、事件和记录的边界见 [Agent 接入设计](design/agent-integration.md) 和 [控制面设计](design/control-plane.md)。

## 相关文档

- 问题与目标的完整论证见 [问题与目标](problems-and-goals.md)
- 抽象概念模型见 [设计模型](design-model.md)，逐条决策的权威出处见 [设计决策](design/decisions.md)、[投机执行底座设计决策](design/speculation-decisions.md) 与 [Branch 语义设计](design/branch-semantics.md)
- 系统结构见 [架构](architecture.md)
- 术语表见 [术语](design/glossary.md)。
