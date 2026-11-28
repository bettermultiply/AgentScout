# Policy Decisions

Policy Decision 是 Policy 针对投机执行作出的可替换选择。Edge 是描述投机如何进行的抽象模型，九类 decision 的语义定义在它之上；运行时它们作用于被接纳的投机机会 Chance，Branch 承载某次具体执行。单个 Chance 上的局部决策、跨 Chance 的启动选择与运行调整共同构成以下九类 decision：

```text
S = (admit, select, rebalance, extent, predict, launch, effect, match, dispose)
```

`select` 面向整棵树的待选 Chance，`rebalance` 面向正在运行或暂停的投机工作，两者位于 Policy 顶层。其余七类 Decision 位于按顺序声明的 `rules` 中。每组有一个非空、Policy 内唯一的 `name`。一个操作至多创建一个 Chance，由第一个通过 `admit` 的规则组决定。Chance 保存该组的 `rule_name`，后续局部决策使用该组对应的函数、参数与输入投影。同一分支上的规则组可共享 `history`、`policy_state`，也可引用同一个 Python 函数。

Decision 作用的状态对象区分 Chance 与 Branch。Chance 使用 `ChanceStage`（Pending、Running、Resolving、Accepted(proposal_id)、Discarded(reason)，抛弃原因取 MatchRejected、NotSelected、AncestorInvalidated、BudgetExhausted、Failed），其真实结果的取得状态由并行的 `AuthorityState`（NotRequested、Fetching、Arrived、Unavailable）表达。Branch 使用 `BranchStatus`（Running、Blocked(reason)、Finished、Promoting、Promoted、Discarded），清理进度独立记录在 `CleanupState` 中，`Discarded` 立即退出策略选择，`Promoting` 保护晋级期间的调用与写入边界。Blocked 原因取 ExtentReached、Rebalanced 或 EffectGate。`extent`、`effect` 与 `rebalance` 可以暂时把 Branch 置为 Blocked，并在放行后回到 Running；`launch` 只决定是否及何时取得真实结果，不取消 Chance 上已经产生的 Proposal 和 Branch。

| Decision | Policy 决定什么 | 主要阶段 |
|---|---|---|
| `admit` | 该操作是否值得作为投机入口并进入待选集合（同一决策内的两级判断） | 待选准入 |
| `select` | 在当前全部待选机会之间权衡，现在启动哪些机会 | 启动选择 |
| `rebalance` | 在已经运行或暂停的投机工作之间决定暂停、恢复或抢占 | 过程执行 |
| `extent` | 已开启的投机执行在内部推进到哪里，以及暂停等待裁决的时机 | 过程执行 |
| `predict` | 预测对象与 Proposal 生成数量与方式 | 预测生成 |
| `launch` | 是否取得这条 Chance 的真实结果以及何时取得 | 启动选择、真实调用放行 |
| `effect` | 投机过程中产生的外部效果采用的处理纪律 | 过程执行、处置与提交 |
| `match` | Proposal 与验证依据被视为兼容或可接受的时机 | 验证 |
| `dispose` | 命中、未命中、取消或停止后投机工作的处置 | 处置与提交 |

Policy 允许这些 decision 依赖任务、执行上下文、当前状态、资源条件、预期收益和 Runtime 能力。依赖关系应显式表达，不能通过隐含的 Runtime 行为改变 decision 的含义。

Policy 作者可以在 YAML 中分别为各 Decision 函数指定算法参数，系统只将参数传给相应函数；不设置供多个函数共享或继承的全局算法参数。算法参数与系统提供的运行时事实及机制授权分开。

Policy 可以选择顺序执行；启用 AScout 不表示每步都创建 Branch，也不构成对 workload 的必然加速承诺。

## 2. 九类 Decision

### 2.1 `admit` - 是否进入待选集合

Instrumentation 在存在待决结果的执行边界按声明顺序检查局部规则组。通过准入的机会进入待选集合，由 `select` 判断何时启动。

每组的本地初筛是 `include.some(match) && !exclude.some(match)`。`include` 为空时本组拒绝全部。省略 `exclude` 等价于空列表，命中任意排除项优先否决本组。条目内部各字段须同时满足，空条目 `{}` 匹配任意待决边界。

| 字段 | 匹配方式 |
|---|---|
| `kind` | 匹配 `op.kind`，如 `model_inference` 或具体工具类别。`tool` 匹配任意工具执行。 |
| `name` 或 `names` | 匹配 `op.name`。两种写法均接受一个字符串或字符串列表。 |
| `max_depth` | 匹配 `state.assumption_depth < max_depth`。省略时不限制深度。`0` 禁止投机，`1` 仅匹配权威主线，`2` 允许在一层候选上再投机。 |

初筛通过且未配置 `admit.check` 时，本组直接准入。配置 `check` 时，Python 函数读入 `op`、`state`、`contract_context` 和 `policy_config`。返回 `true` 时本组准入，返回 `false` 时继续尝试下一组。各组均未通过时按普通执行继续。参数内容和已完成步数等运行事实可由 `check` 判断。等待期间由 AScout 维护已准入机会的有效性，跨机会的排序和调度由 `select` 决定。

Policy 可通过顶层 `requires` 声明依赖的模型及 Runtime 能力。加载时由宿主按 Speculation Contract 确认所需能力，缺失时拒绝启动或按 Policy 已明确声明的方式降级。

### 2.2 `extent` - 单个过程推进幅度

```
extent(process_state) -> stop | continue
```

`extent` 由一组停止条件和可选的自定义函数组成。规则可声明正整数 `max_steps` 作为单个候选已完成轮次的硬上限，也可用 `stop_at` 在指定动作开始前停止。端侧先检查声明边界，任一命中即返回 `stop`；未命中才调用自定义函数。省略函数时，未命中即返回 `continue`。`process_state` 由 AScout 提供，不包含任何主观条件。

- 过程进度：至少包括已完成的轮数和过程当前所处的语义阶段；
- 已实现目标：已经产生的输出、已完成的目标项、已消耗的明确预算或资源计数；
- 过程语义：由任务或 Policy 定义的状态，例如必要信息是否齐全、当前阶段是否完成。

当前层确定的规范字段如下。它们是 `process_state` 的语义字段，不等同于某种具体 API 格式：

| 字段 | 是否必需 | 含义 |
|---|---:|---|
| `steps_completed` | 是 | 当前投机过程已经完成的轮数，从 0 开始计数 |
| `phase` | 是 | 当前过程所处的稳定语义阶段，例如 reasoning、input-wait、tool-call、result-processing |
| `active_time` | 否 | 实际执行时间，不包含等待用户输入或外部结果的暂停时间 |
| `resource_counters` | 否 | 已实际消耗的可计量资源，例如 token 数、工具调用次数、字节数；只记录事实，不计算成本 |
| `result_facts` | 否 | 已产生的输出、观测结果和已完成工作项 |
| `semantic_facts` | 否 | 由任务或 Policy 定义的语义状态，例如必要信息是否齐全、当前阶段是否完成 |

除 `steps_completed` 和 `phase` 外，字段可以按领域扩展，但必须保持为可观察事实；具体事件格式由下层接口文档定义。

`extent` 与嵌套深度不同，`extent` 仅约束当前 Chance 对应的单个投机过程已经推进多少，每个嵌套 Chance 的子过程拥有独立的轮次计数。一次轮次包含一次模型推理和该推理发出的所有工具调用。纯文本推理单独完成一轮，`predicted_tool_calls` 注入的工具批次也单独计一轮。同一轮的工具之间计数保持不变，下一次模型推理执行 `extent` 前结清已完成的上一轮。

`extent` 的停止条件收敛为三类 Policy 可动态评估的谓词：

```text
progress_stop(process_state) -> true | false  # 根据已观察的推进事实判断
utility_stop(process_state) -> true | false  # 根据已实现且可观察的目标或效用事实判断
semantic_stop(process_state) -> true | false  # 根据任务或过程语义判断
```

三类条件可以组合；任一已声明条件成立，即表示 Policy 期望当前 `extent` 已到达：
`extent_reached = progress_stop OR utility_stop OR semantic_stop`

`extent` 属于次级指标，当运行被 effect、Runtime、control plane 等阻塞时则不再检查，即使停止条件均未到底。而达到 `extent` 边界通常意味着暂停并等待验证或其他裁决，不意味着自动 discard。过程是否继续、转为权威、清理或采用其他路径，由后续验证和 `dispose` 决定。

### 2.3 `predict` - 生成哪些 Proposal

```text
predict(predict_input) -> ProposalSet
```

`predict` 将当前 Chance 和执行上下文中的事实映射为一个或多个 Proposal。`predict_input` 当前层确定包括以下输入类别：

| 输入 | 是否必需 | 含义 |
|---|---:|---|
| `chance_context` | 是 | 当前 Chance 的 pending-result boundary、被预测结果的类型/结构，以及后续依赖点的基本描述 |
| `process_context` | 是 | 当前 Agent 过程可见的状态，包括上下文、当前阶段、已有输入和已完成结果 |
| `assumption_set` | 是 | 当前 Branch 已携带的未决 `(chance_id, proposal_id)` 引用集合；预测不能假装这些 Proposal 已经被确认 |
| `history` | 否 | 当前 Agent 或同类过程已经产生的历史轨迹、观测和结果 |
| `policy_config` | 是 | 只传给 `predict` 函数的模型、规则、阈值、候选数量限制等算法参数；其他函数只接收各自的参数 |
| `capability_context` | 是 | Contract/Runtime 已声明的可用能力和约束，例如相关效果是否可处理、可用预算或最大候选数 |

`chance_context` 确定要预测哪个边界结果；`process_context` 和 `history` 提供生成候选所需的事实；`assumption_set` 保持未验证前提的可见性；`capability_context` 说明候选是否具备安全执行和验证的条件。来源可以是模型、规则、历史轨迹、外部系统或其他 Policy 组件，但来源不改变 Proposal 的语义。

`predict` 可以使用这些输入作出推断或规则判断，但不负责验证 Proposal 是否正确，也不负责决定 Proposal 最终能否提交。固定候选可用 `predict.draft` 声明：至少提供 `model`、`thinking` 或 `candidate_guidance` 中一项，也可提供 `allow_promote`、`environment_base` 和 `provenance`。控制面直接生成一条不含 `payload` 的 Proposal，不调用 Python；未指定 `provenance.source` 时补为 `draft_model`。

`ProposalSet` 统一表示输出：

```text
ProposalSet = {
    generation: batch,
    proposals: [Proposal, ...]  # 至少一项
} | { abstain: true, reason?: string }
```

显式 `abstain` 将 Chance 收尾为 `Discarded(NotSelected)`，随后真实操作照常执行。批量预测缺少 Proposal 属于 `policy_error`。

每个 `Proposal` 只允许以下字段：

```text
Proposal = {
    payload?: non-null JSON,
    provenance?: {source?: nonblank string, label?: nonblank string, confidence?: number in [0, 1], extra?: JSON object},
    model?: nonblank string | null,
    thinking?: "off" | "minimal" | "low" | "medium" | "high" | "xhigh" | null,
    candidate_guidance?: nonblank string | null,
    allow_promote?: boolean = true,
    environment_base?: "parent" | "initial" = "parent"
}
```

给定 `payload` 时，候选把它当作被拦截动作的假定输出，跳过该动作。省略 `payload` 时，Proposal 与规则组默认值合起来必须至少指定一个候选推理字段，也可以显式用 `null` 指定继承。候选自行推理，`match` 从其首个已完成的模型动作读取实际输出，不回填 Proposal。`provenance` 只允许来源 `source`、策略内标签 `label`、置信度 `confidence` 与策略私有字段对象 `extra`。候选从创建起就携带自己的 `(chance_id, proposal_id)` 假设。

`allow_promote: false` 的候选不参与 `Promote`、不阻塞父分支结果裁决，也不占用赢家名额。它仍可通过 `Yield` 或 `Salvage` 交付成果。`initial` 表示从本轮开始时的工作区派生，必须同时设置 `allow_promote: false`；这类候选只移交通知，不移交文件。

`model`、`thinking`、`candidate_guidance` 配置该候选的推理。自定义 `predict` 可通过 `predict.defaults` 为这三个字段设置规则组默认值。每条 Proposal 中省略的字段从该组默认值补齐，显式值覆盖默认值，显式 `null` 取消该字段的默认值并按未设置处理。未设置的模型与思考档位继承父分支，未设置的候选指引不注入文本。`Promote` 后恢复权威模型和思考档位，后续推理移除候选指引。

同一个 Chance 可以有多个 Proposal，每个 Proposal 可以派生出一个候选 Branch。Policy 可以根据自己的配置和已观察事实选择固定或动态的数量，但候选 Branch 仍必须遵守隔离、AssumptionSet 和 single-winner 约束。候选数量决定了投机的宽度 breadth；breadth 是 `predict` 的取值结果。每个已发出的 Proposal 必须不可变；如果 Policy 无法生成有效候选，应回退到普通/权威路径或结束本次投机入口。

预测对象不局限于某种 Agent 行为。它可以是 action、observation、工具调用、命令、远程请求、用户输入或它们组成的计划，只要后续工作可以暂时依赖该 Proposal，并且存在验证或接受它的依据。

### 2.4 `launch` - 是否取得真实结果

Proposal 的不可变性不保证其运行内 id 跨运行稳定。外部回放可以按操作特征与候选输入匹配，但不得因此改变 Proposal、Promote／Salvage／Discard 或 single-winner 的语义；具体键与碰撞限制留在开发说明。

`launch` 决定 Chance 是否以及何时启动真实调用，不改变真实结果的来源，也不取消已有 Proposal 或候选 Branch。真实调用由 Instrumentation 执行；没有真实结果时，`match` 只能依据 validator 或策略声明的其他可接受性判断。

| 规则组声明 | 行为 |
|---|---|
| `launch: eager`（默认） | 一旦选中，立即放行真实调用，不等待 `predict`。 |
| `launch: lazy` | 候选先行；没有候选或候选全部被放弃后，放行原真实调用一次。 |
| `launch: absent` | 不放行原真实调用，不提供真实结果回退。没有可用候选时结束等待，不执行原调用。 |

内建模式由控制面直接执行。自定义 `launch(input) -> bool` 可按运行事实决定是否放行；返回 `false` 只表示暂不放行，并不等同于 `absent`。`launch: absent` 无法提供逐步权威执行所需的真实依据，与 `Trajectory-equivalent` 不兼容，必须在加载时拒绝这一组合。

真实调用能否被“启动”取决于其来源形态。来源是系统内的可发起路径（更强的 target、主生成流、可重跑的真实执行）时，Eager 意味着并行启动、Lazy 意味着稍后补启；来源是系统外的天然输入（用户、环境）时没有可“启动”的路径，Eager/Lazy 只表达“照常等待”还是“必要时才等待”。

### 2.5 `effect` - 管理投机效果

`effect` 决定投机过程中每个 step 产生的外部效果如何纳入管理，以及允许采用哪些处理纪律。一次投机执行可能包含多个 step，并涉及不同的 `StateDomain` 与 `EffectClass`。

`effect` 可以省略（默认 `block`），也可以用 `allow`、`deny`、`block`、`stage`、`simulate` 的单值简写。结构化配置可同时声明 `tools`（工具名到模式的映射）、`file` 与 `function`、以及 `default`。Instrumentation 先查工具名，命中即采用该模式；未命中且绑定了函数时，使用函数的返回值；其余情况采用 `default`，省略时为 `block`。函数路径以外的两条路径都在端侧内存执行。

自定义 `effect` 对每个已识别的效果返回处理计划：

```text
effect(effect_descriptor, context) -> EffectPlan
```

处理计划的模式包括：

| 模式 | 含义 |
|---|---|
| `default` | 采用服务 Adapter/Contract 声明的默认方案；未声明默认方案时不能静默放行 |
| `simulate` | 先暂存真实请求、不让其离开本机，在此基础上返回明确标记来源的临时模拟结果，让 Branch 继续 |
| `transform` | 将原操作转换为 dry-run、staging 或其他等价的非变异形式 |
| `stage` | 暂存真实效果，满足提交条件后再释放 |
| `mediate` | 通过受管代理或 broker 执行 |
| `block` | 在效果边界暂停当前 Branch，等待后续裁决 |
| `allow` | 在声明范围内直接执行真实请求 |
| `deny` | 直接拒绝该效果或拒绝相关投机环节 |

`simulate` 建立在 `stage` 暂存之上，不是与暂存互斥的替代路径。Branch 被接受后才处理暂存的真实请求，丢弃或前提失效则取消；模拟结果不会自动变成真实调用。Runtime 未提供外部效果协调器时，`stage` 和 `simulate` 在 `EffectGate` 阻塞分支并记录原因。Instrumentation 本地求值并落实 `effect`，将模拟操作交给 Runtime 内的 External Effect Coordinator，由它判断能否模拟。不能模拟时，真实请求继续暂存在本机，不离开本机；当前 Branch 不获得模拟结果，在效果边界阻塞并保留已完成进展，不因此直接拒绝整个投机。该 Branch 成为权威后才发出真实请求并继续，丢弃或前提失效则取消请求。可模拟时才返回明确标记来源的临时结果。模拟响应不是真实结果，必须明确标记为模拟结果、记录生成来源并作为未验证假设处理；后续仍需通过真实结果、validator 或其他明确规则验证。这即正式语义所称的**伪装执行**，其约束与保证见 [效果管理设计](effect-management.md)。`EffectClass` 描述效果可采用的处理纪律，`StateDomain` 描述效果作用的状态域，二者保持正交；Policy 选择的模式必须经过 Effect Management、Contract 和 Runtime capability 校验。

Policy 可以选择暂存、代理、延迟释放、阻塞、补偿或其他合法处理方式，但不能把效果排除在 AScout 的最低纳管范围之外。Effect Management 必须检查 Runtime 声明的后端能力是否足以落实所选纪律。

如果某个效果暂时无法安全提前处理，系统可以在该效果边界阻塞当前 Branch，同时保留已经安全完成的前置进展；验证接受后继续，验证拒绝或过程取消后清理、补偿或回收。只有无法安全阻塞、无法在接受后继续、也无法在淘汰后清理时，才应拒绝相关投机环节或明确降级。

### 2.6 `match` - 判断兼容或可接受

`match: {exact: tool_calls}` 在控制面比较权威推理的工具调用列表与候选列表。Proposal 有 `payload` 时取其中预测的调用，否则取候选首个已完成的模型动作。按列表顺序比较工具名和 JSON 参数，忽略调用 ID 和 JSON 对象的键顺序。`match: {exact: tool_output}` 将 Proposal 的 `payload` 与真实工具输出比较，优先使用 `evidence.payload`，其次使用 `outcome.payload` 或 `outcome`。两种精确匹配都在 Rust 内存中计算，有错误结果时给出 `incompatible`，缺少比较依据时给出 `indeterminate`，其余按是否完全相等给出 `compatible` 或 `incompatible`。

自定义 Python `match` 支持语义和领域验证，接收 Proposal、验证依据和比较上下文：

```text
match(proposal, evidence, match_context) -> MatchResult
```

`evidence` 可以是 真实结果，也可以是 validator 提供的可接受性判断。没有真实结果时，`match` 判断的是 Proposal 是否满足明确的验收条件，而不是假设存在一个可比较的真实值。

`MatchResult` 至少区分以下结果：

```text
MatchResult = {
    verdict: compatible | incompatible | indeterminate | error,
    score?: MatchScore,
    details?: object
}
```

`score` 是可选的。严格相等或确定性 predicate 可以直接产生 `verdict`，不需要分数；模糊匹配、相似度匹配或带容差的语义判断可以返回分数，再依据 Policy 声明的阈值得出 `verdict`。分数的含义、计算函数、范围、方向和阈值全部由用户/Policy 定义，AScout 只提供承载、记录和在同一 Chance 的相同匹配规则上下文内进行比较的机制。分数不是 AScout 推断的正确概率，也不在不同 matcher、版本或 scale 之间比较。

匹配关系至少应明确以下内容：

- 比较的是 Proposal 本身、其输出，还是对后续行为的影响；
- 该关系需要真实结果，还是只要 validator 的可接受性判断（真实结果不可得或 `launch: absent` 时）；
- 判断失败、不确定或 validator 出错时如何处理；
- 该关系允许的 Fidelity 上界。

放宽匹配关系可能使结果不再与串行执行完全一致，不能对声明为严格 trajectory-equivalent 的策略静默采用。`indeterminate` 和 `error` 不能被静默当成 `compatible`；后续如何暂停、重试、降级、重新执行或丢弃，由 `dispose` 和运行控制处理。分数只能支持兼容判断或同一 Chance 内的候选排序，不能绕过 Fidelity、效果边界或 single-winner 约束。

### 2.7 `dispose` - 处置投机工作

`dispose` 根据投机过程进入处置阶段的原因和当前上下文，返回一个可组合的处置计划：

```text
dispose(branch, resolution, context) -> DispositionPlan
```

省略 `dispose` 或声明 `dispose: promote_or_discard` 时，控制面在内存中执行默认处置。`extent_reached` 返回空动作，等待真实结果到达后再裁决。`accepted` 返回 `Promote`，其余裁决返回 `Discard`。可用 `file`、`function` 和可选 `policy_config` 绑定自定义函数以覆盖默认处置。

`notification` 是 `Promote`、`Salvage` 或 `Yield` 随动作交付的可选文本。按结果交付的 `Salvage` 和 `Yield` 项用 `notification` 携带对应结果的文字。

`context.match` 原样提供比较结果（包括 `details`），`context.authority_outcome` 提供对应 Chance／operation 的真实返回值。`match.proposal`、`branch.proposal` 与 `context.candidate_proposal` 提供同一份 `{id, payload, provenance}`。

`Promote` 仅接受可选 `notification`。`Salvage` 选择 `results: [{id, notification, files}, ...]` 或 `scopes: [path, ...]`，后者可附 `notification`。结果项可以指定精确文件列表，`files: []` 表示只交付输出。控制面验证结果身份，Runtime 检查文件冲突。具名 scope 在全部冲突检查通过后统一合入。反馈只覆盖实际移交的成果。Full `Promote` 的同路径覆盖属于机制层，Runtime 只应用候选相对分叉基线的增量。

`Salvage` 可追加 `reuse_tool_result` 列表。每条映射指定已完成的 `source_action_id` 和 Authority 挂起批次中的 `target_action_id`。整条复用直接返回候选结果，包含失败状态。部分复用同时指定剩余调用的 `arguments` 和候选输出位置 `output_position`（`before` 或 `after`）。若新执行的前置段失败，直接返回其结果。按 `results` 转移时，源动作必须在接受回执中出现。控制面在提交前复核动作身份和 Authority 等待点，Policy 决定参数与效果是否匹配。

`resolution` 表示为什么进入处置，而不是具体怎么处置：
`resolution =[accepted, rejected, indeterminate, error, cancelled, preempted, extent_reached, failed]`

`DispositionPlan` 可以包含一个或多个处置意图：

- **Promote**：仅适用于 `accepted`。全量合入环境并采用候选分支的会话延续。
- **Salvage**：移交所选部分成果，保留父会话并丢弃候选。`accepted` 要求成功动作结果或合法范围，完成后标记 Chance 为 `Accepted` 并清理同级候选，可附 `Discard`。其他裁决须与 `Discard` 组合，可用 `files: []` 附带失败验证通知，无赢家。Policy 可选择工具成果或成功模型推理的输出，模型输出必须使用 `files: []`。已离开分叉点的 不可晋升的候选可在停止后向原 Authority 移交选中的成果，文件仍须通过三方冲突检查且 Chance 无新赢家。祖先假设须已确认。
- **Yield**：整体未接受时，可以单独返回 `{"intent": "Yield", "results": [...]}`。每项指定已完成工具或成功模型推理的 `id`、空 `files` 和非空 `notification`。空 `results` 允许父分支继续，并把通知留待下一次结算。父分支离开分叉点后，候选以 不可晋升的状态继续交付，未完成的调用可独立完成。父分支开始下一轮模型推理前批量结算，无论该轮是否准入投机。提前停止的候选保留已完成结果至该轮结算。此动作不组合 `Discard`。

Authority 完成本轮全部工具后，控制面汇集当时各候选已完成的结果。适配器将新增通知写入权威历史，随后基于该历史建立新候选。候选分支与动作标识作为交付来源保留在结构化事件或非模型元数据中，通知正文不附加这些标识。在途的旧调用继续执行，之后完成的结果进入下一轮。去重依据实际工具请求和输出，覆盖 Authority 历史及已交付的候选结果。能确认相同的内容可扣除；复合调用中来源清楚的新增部分可单独交付，无须再次执行读取。如果候选和 Authority 可核对的文件原文在同一路径、同一行号出现不同文本，不交付该候选在本批次对该文件的任何内容。其他文件可独立交付；复合输出不能可靠拆分且可能包含该文件内容时，不交付这条输出。已交付的候选参考可用于去重。候选参考结果只提供候选环境中的观察，不授予文件接受权、验证通过状态或整体匹配。

Authority 与候选的 Bash 结果使用同一观察粒度。以实际执行的 `;`、`&&`、`||` 子命令为单位核对输出，管道保留为一个单元。适配器在同一次 Bash 调用中记录哪些命令执行、输出边界和退出状态；策略库解释命令、条件和输出来源，并按可核对的实际内容去重。Shell 本身执行目录变更、引号、重定向、管道和短路。候选执行脚本等产生的观察可连同原命令、实际输出作为参考交付。实验通知按执行顺序保留原命令及其工具结果，结构化编辑保留原请求与结果。缺少足够证据的输出只能作为整条调用的观察，不能据命令推断文件内容。

- **Discard**：丢弃候选工作及其未确认产物；
- **Compensate**：对已发生且可补偿的效果执行反向处理；

这些意图可以组合。例如，`Salvage + Discard` 表示先移交可保留的部分进展，再丢弃剩余候选工作；`Compensate + Discard` 表示先处理已发生效果，再清理分支。`Promote` 表示身份转换后继续执行，接受裁决下的 `Salvage` 也会清理同级候选。`dispose` 不重新判断 `match`，也不决定过程是否还能继续推进；它只根据已有裁决选择后续处置。

这些是 Policy 的处置意图，不是对 Runtime 生命周期的直接调用。实际的 Branch 转换、状态回收、效果清理、资源释放和 commit/discard 由 Mechanism 编排，并由 Runtime 的实际操作结果确认。未命中的候选路径不能通过逐个修补绕过其携带的错误前提；依赖被否定时，相关子图应整体进入回收或丢弃流程。

### 2.8 `select` - 从待选集合中选择启动机会

```text
select(frontier_view, scheduling_context) -> ordered subset[ChanceId]
```

顶层 `select` 必须显式声明。控制面可直接执行声明式配置：`max_active_candidates` 是非负整数，`0` 不启动任何机会；`order` 默认 `shallowest_first`，按 `assumption_depth` 递增且同层先到先选；`fifo` 只按进入待选集合的先后顺序。每轮最多选取 `max_active_candidates` 减去当前活跃候选数所得的非负数量，不调用 Python。

也可用配对的 `file`、`function` 及可选 `policy_config` 替换内建选择逻辑。此时 `frontier_view` 是 AScout 当前维护的、同一 Session 中已通过 `admit` 且仍有效的全部待选 Chance 快照；每项包含 `chance_id`、`assumption_depth` 和命中的 `rule_name` 等事实。`scheduling_context` 提供可观察的预算、资源压力、机会等待时间、依赖与成本事实。函数返回现在希望启动的有序、无重复的 Chance 子集。若同时声明 `max_active_candidates`，机制校验整个结果后，只保留不超出当前可用名额的前缀；未声明则不施加这项配置上限。自定义逻辑自行排序，不配置声明式 `order`。

未被选择的机会继续留在待选集合，之后可以随新的资源和执行事实再次参与选择。AScout 拥有并维护该集合，而 Policy 不拥有可变队列状态。等待期间，如果 pending result 已到达、所属任务结束、祖先依赖被否定或其他必要前提失效，AScout 将机会移出集合；启动前 Speculation Coordinator 还必须复核机会有效性、Contract 与资源硬约束。

Speculation Coordinator 落实 Policy 的选择，但不另行使用固定价值公式改写机会顺序。硬约束暂时不允许启动时，Coordinator 可以延后所选机会；这表示执行条件尚未满足，不构成新的 Policy 精判。

`select` 只选择尚未启动的机会，不决定已经运行工作的暂停、恢复或抢占。

### 2.9 `rebalance` - 调整已经启动的投机工作

`rebalance: false` 关闭运行中工作调度，控制面跳过调度视图构造和 Python 求值。启用时，顶层 `rebalance` 必须绑定自定义 Python 的 `file` 和 `function`，并可提供 `policy_config`。

```text
rebalance(active_view, paused_view, scheduling_context)
    -> ordered actions[(BranchId, pause | resume | preempt)]
```

`rebalance` 面向同一 Session 中已经运行或暂停的投机 Branch。Policy 可以要求暂时停止某项工作并保留其执行状态（`pause`）、恢复此前暂停的工作（`resume`），或者终止不再值得继续占用资源的工作（`preempt`）。它不接收尚未启动的机会，也不代替 `select`。

`rebalance` 与 `extent` 回答不同问题：`extent` 决定单个投机过程基于自身进展应推进到哪里并等待裁决；`rebalance` 在多个已经启动的工作之间，根据当前资源和相对价值重新分配运行机会。暂停和恢复必须在 runtime proxy 声明支持的安全边界上执行。

`preempt` 只决定终止运行；它使目标 Branch 以 `resolution = preempted` 进入现有 `dispose`，由 `dispose` 决定丢弃、残值回收、补偿和清理。Policy 不能通过 `rebalance` 绕过 Branch 生命周期、single-winner、效果纪律或资源硬约束，Speculation Coordinator 负责复核并执行这些动作。

## 3. 阶段映射与决策依赖

下表将决策面映射到典型投机执行阶段。它不是固定调用顺序，也不是完整的决策清单。

| 阶段 | 代表性 Decision | 说明 |
|---|---|---|
| 机会发现 | `admit` | admit 判断该操作是否可能成为投机入口（粗筛），Mechanism 识别并规范化 operation 及其结果未到达的等待边界。 |
| 待选准入 | `admit` | 首个通过初筛与可选 `check` 的规则组生成 Chance，进入 AScout 维护的待选集合 |
| 启动选择 | `select`、`launch` | select 在全部待选机会间决定现在启动哪些；launch 决定相应 Chance 的真实结果是否取得、何时取得 |
| 预测生成 | `predict` | 生成一个或多个 Proposal |
| 过程执行 | `extent`、`effect`、`rebalance` | 限制单个过程推进、管理每个 step 的外部效果，并在多个已启动工作之间暂停、恢复或抢占 |
| 验证 | `match` | 获得验证依据并判断 Proposal 是否兼容或可接受；真实结果是否可取由 launch 决定 |
| 处置与提交 | `dispose` | Salvage、继续、Promote、重执行、清理、回收或补偿 |

一个 decision 可以跨越多个阶段。例如，`effect` 的处理会影响过程执行和最终处置，`launch` 同时影响启动和验证依据的可用时间，`rebalance` 的抢占结果会进入 `dispose`。阶段映射用于说明责任，不应被解释为把九类 decision 串成不可替换的固定流程。

## 4. 组合与嵌套

### 4.1 组合

同一 Chance 上的多个 Proposal/Branch 是并行候选关系，主要由 `predict` 的候选数量、Branch 隔离和 single-winner 约束决定，不引入额外的组合语义：

```text
Chance E
├── Proposal p1 -> Branch B1
├── Proposal p2 -> Branch B2
└── Proposal p3 -> Branch B3
```

组合候选共享同一个 pending-result boundary 和 execution base，但彼此默认不直接协作。候选数量是 breadth 的取值结果，最终至多一个 Branch 成为 winner。

### 4.2 嵌套

候选 Branch 被创建后会像普通执行一样继续运行，因此也可能遇到新的 pending-result boundary。嵌套是某个 Branch 在继续执行时遇到新的 Chance，并再次调用 `admit`；通过后，该 Chance 与其他已准入机会共同等待 `select`：

```text
Chance E1
└── Proposal p1 -> Branch B1
    └── Chance E2
        └── Proposal p2 -> Branch B2
```

```text
AssumptionSet(B1) = {(E1, p1)}
AssumptionSet(B2) = {(E1, p1), (E2, p2)}
```

长期设计允许修改 Policy，修改后仍须遵守既有 Decision、Contract 和生命周期约束；该能力不属于当前首版，同一 session 加载的 Policy 固定、不实现修改或切换的范围见 [Policy 开发说明](../development/policy-engine.md)。新 Chance 具有自己的 Proposal、Branch、未决 Proposal 依赖和过程状态；子 Chance 的 `extent` 和 step 计数独立于父 Chance。

每个候选 Branch 携带其路径上的未决 Proposal 引用集合：`AssumptionSet = frozenset[(chance_id, proposal_id)]`

`AssumptionSet == ∅` 表示工作单元没有未决 Proposal 依赖。确认 Proposal 只解除对应引用的义务。向全局权威状态提交要求祖先依赖全部确认。嵌套 Chance 可以在其直接父级内接受，通过父级自身的结果或获准的等待点验证，且父级须携带相同的未决祖先引用。Full 保留内层胜者及其独立后代，胜者承接外层 Chance。Part 保留原父级，只交付实际接受的结果并丢弃内层子树。任一祖先 Proposal 被否定时，仍依赖它的延续和后代均失效。control plane 向受影响的 Branch 发送取消命令，各 Branch 独立完成停止和清理。只有父 Branch 进入 `Salvage` 时，后代 Branch 的部分进展才可作为该父 Branch salvage 的输入。

组合与嵌套通过四类连接共同实现：树结构归属、假设依赖、用户输入传播和生命周期控制。

用户输入包括普通输入和用户中断；它们都由当前有效的权威执行主线接收，再传播给当时仍在运行的全部 descendants。普通输入作为新的输入事实进入各 Branch；中断虽然同样来自用户输入，但会触发各 Branch 自己的停止/取消处理。输入和中断不通过 `AssumptionSet` 传播。传播只改变 Branch 获得的输入事实，不使投机 Branch 获得主对话输出或独立交互通道。独立的只读候选观察可以展示候选内容，候选内容与主对话分开并随 Branch 的角色与状态显示其投机身份，但不将内容反馈给其他 Branch，也不改变提交或接受条件。

用户阻止当前操作会改变所有依赖该操作继续发生或依赖其原结果的 Proposal 前提。现阶段 AScout 不为前提变更定义兼容、修复或重新对齐路径：一旦识别出前提已经变化，相关 Proposal 按否定处理，所有依赖它的 Branch 及其后续子树进入 discard、取消与清理。该规则只作用于依赖已变更前提的部分，不把每一条无关用户输入都解释为全局失效。

## 5. Fidelity 是导出契约

Fidelity 不是独立的 Policy Decision，而是由决策组合、Runtime 能力和 Policy 声明共同形成的契约。它至少受到以下因素影响：

- `launch` 是否取得真实结果（`absent` 放弃真实依据，只能按可接受性裁决）；
- Chance 的真实结果来源本身是否定义正确性（固有事实，Policy 不能改变）；
- `match` 采用的等价或可接受关系；
- `effect` 是否在验证前释放外部效果；
- `dispose` 是否允许重执行、补偿或其他有损处置；
- predictor 或 Agent 本身是否存在声明之外的退化行为。

control plane 应先根据这些选择推导可达到的 Fidelity 上界，再将上界与开发者声明进行比较。声明超过上界时，必须拒绝加载或明确降级。运行期间还应通过 shadow 或其他审计手段检查声明是否实际达成；静态检查只能证明上界，不能证明运行结果。

常用的契约等级包括：

| 等级 | 含义 |
|---|---|
| **Trajectory-equivalent** | 最终执行轨迹与对应的权威执行保持规定的逐步等价 |
| **Outcome-equivalent** | 端到端结果在规定范围内等价，但单次轨迹可能不同 |
| **Bounded-degradation** | 明确允许有损，但退化受到声明的边界约束 |
| **Best-effort** | 不提供严格的等价或退化保证 |

具体的 Fidelity 字段、Contract 校验和运行期校验见 [runtime proxy 契约设计](runtime-adapter-contract.md)。

## 6. Policy 与 Mechanism 的边界

每类 decision 只允许读取系统按该类输入约定提供的数据，并在明确授权范围内使用外部能力，不获得任意访问系统状态的入口。算法可以对允许的数据使用自定义计算逻辑，但不能通过共享算法、内部对象或可变引用扩大数据可见范围和权限。数据的提供、求值与结果检查见 [Policy Engine 设计](control-plane/policy-engine.md)。

Policy 可以实现或组合九类 decision，但不能拥有待选集合、运行队列或后端 mutable state，也不能把策略意图伪造成已经完成的后端操作。以下内容必须由 Mechanism 或经验证的 Runtime 后端能力落实：

- candidate Branch 的创建、隔离、暂停、恢复、接受、丢弃和清理；
- 待选机会的暂存、有效性维护，以及 `select`、`rebalance` 结果的硬约束复核与执行；
- `AssumptionSet` 的传播、确认/否定和非空假设数据的信息流约束；
- single-winner、共享验证依据、commit barrier 和效果阻塞；
- 资源所有权、预算执行、抢占、取消和运行期成本记账；
- Policy 声明与 runtime proxy 呈现的后端能力之间的 Speculation Contract 校验，以及 Fidelity 的加载期检查和运行期校验。

Policy 决定“希望采用哪种策略”，Mechanism 保证该策略在正确性、隔离、资源、副作用和清理约束内执行。能力不足不能静默改变语义，只能拒绝、明确降级或选择其他合法路径。

尽管 control plane 为 Policy 的设计保留了最大的灵活性，仍有无法被绕过的边界：以下内容是 Policy Decision 的设计边界，不允许交由 Policy 自定义。

- Branch 生命周期与候选状态转换；
- Proposal 依赖与 `AssumptionSet`；
- single-winner 与候选之间的隔离和受控信息流；
- 效果阻塞、commit barrier 与 obligation 边界；
- 待选机会的有效性、资源硬约束、预算执行与取消；
- 非空 `AssumptionSet` 的数据不得进入权威上下文。

这些边界在运行期由 control plane（Mechanism）校验并强制落实。

## 7. 扩展规则

九类 decision 是当前完整的基础决策面。后续如需增加决策，必须说明：

- 它解决的独立策略问题；
- 所属阶段、输入和输出；
- 与现有九类 decision 的依赖或区别；
- 对 Chance、Proposal、Branch、未决 Proposal 依赖、single-winner、commit/discard/accept、obligation 和 cleanup 语义的影响。

如果新增内容只是某一 decision 的取值、实现方式或运行时优化，不应新增为独立 decision。`breadth`、嵌套 `depth` 和 Fidelity 已属于这种情况。
