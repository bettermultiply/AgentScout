# Policy Engine 设计

本文展开 [control plane 设计](../control-plane.md) 中 Policy Engine 的目标语义。Policy Engine 只有两项职责：编译 Policy，以及根据规定输入作出本次 Policy Decision。具体编译产物和运行方式属于开发选择，不在本文固定。

## 1. 总体设计

Policy Engine 是 Policy 进入 AScout 的固定入口。Policy 作者使用 Policy DSL 编写 `PolicyDefinition`；Policy Engine 将其编译成可执行的 Policy Decision，并根据规定输入作出本次 Policy Decision、返回规定输出。

完整路径如下：

```text
PolicyDefinition
    -> Policy Engine 编译
    -> 可执行的 Policy Decision
        -> control plane 内由 Policy Engine 求值
        -> control plane 查询后交付给 Instrumentation，由 Instrumentation 求值
```

Policy Engine 不决定 Decision 在哪里运行，也不负责向 Instrumentation 交付编译结果。它不拥有 Speculative Tree、Branch 生命周期、效果状态或 Runtime 状态，也不把 Policy Decision 应用到这些对象。

## 2. 编译 Policy

长期设计允许修改 Policy，变更后的 Policy 同样须通过编译与契约校验；这不改变 Policy Engine 只负责编译和求值的职责。该能力不属于当前首版；同一 session 加载的 Policy 固定、不实现修改或切换的开发范围见 [Policy 开发说明](../../development/policy-engine.md)。后续支持修改时再确定切换规则，不从编译产物内容固定推导出长期禁止修改。

编译职责是把 `PolicyDefinition` 转换为 AScout 可以直接运行的 Policy Decision。它以 Policy DSL 为输入，以经过检查的可执行逻辑为输出。

### 2.1 输入

Policy DSL 是 `PolicyDefinition` 的唯一入口。它规定九类 Policy Decision 各自的输入与输出、可读取事实、可使用能力和组合约束。每类 Decision 都按规定的输入作出规定的输出，快捷写法只是其简化表达。

`PolicyDefinition` 由声明部分和其引用的独立算法源码共同组成。声明部分以顶层 `select`、`rebalance` 描述全局调度，并以有序的命名 `rules` 描述局部行为、配置和源码引用；算法在系统规定的输入范围内计算并返回对应结果。算法可复用成熟语言，不要求重新设计通用计算语法，也不局限于选择内置算法。被引用源码属于同一 PolicyDefinition，不构成绕过 Policy DSL 的独立加载入口。

九类 Decision 的具体语义由 [Policy Decisions](../policy-decisions.md) 定义，不由 Policy Engine 另行解释。

### 2.2 编译过程

Policy Engine 解析 Policy DSL，展开快捷写法，并检查生成的九类 Decision 是否符合 Policy DSL、Speculation Contract 和当前可用能力的约束。不能形成合法执行逻辑的 `PolicyDefinition` 不得进入运行期；无法满足的能力要求必须被拒绝或按 Policy 已声明的方式明确降级。

源码引用在编译时解析并固定所用代码，受支持的依赖也须明确。编译结果必须包含执行相关 Decision 所需的逻辑，不能只保留作者机器上的源码路径并在求值时重新读取。引用解析和接口检查属于编译过程，不代替动态输入、输出和当前执行条件的运行期检查，也不能证明任意算法的正确性或 Fidelity。

这些解析、展开和检查都是编译过程的组成部分，不构成 Policy Engine 的额外职责。运行期对已经编译的 Decision 求值时，不再重新解析或静态检查 Policy DSL。

### 2.3 编译结果

编译结果由九类 Decision 的决策逻辑组成。control plane 按 Decision 查询全局绑定，按 Chance 保存的 `rule_name` 和 Decision 查询局部绑定；查询只取得已经编译的逻辑，不重新解释或修改 `PolicyDefinition`。

编译结果必须可序列化和反序列化，使 control plane 能够跨进程或部署边界交付单个 Decision。它不能包含 control plane 内存对象、进程内函数引用或其他只在编译进程中有效的状态；相同结果在 control plane 和 Instrumentation 求值时必须具有相同语义。

run 目录记录实际使用的策略名、各全局 Decision 和各规则组内 Decision 的参数及可选源码路径。续聊时按记录的策略名从配置目录加载当前源码，沿用记录的参数。显式 `--policy` 选用指定策略及其当前配置。

具体编译产物属于实现选择，当前选择见 [开发决策](../../development/decisions.md)。

## 3. 作出本次 Policy Decision

第二项职责是根据调用方提供的规定输入对已编译的 Policy Decision 求值，作出本次 Policy Decision 并返回规定输出。它只作出 Policy Decision，不把决定应用到任何对象上。

### 3.1 作出决定

在 control plane 内，持有状态的组件形成 Decision 输入，Policy Engine 对对应的编译结果求值：

```text
control plane 组件提供 Decision 输入
    -> Policy Engine 对已编译 Decision 求值
    -> Policy Engine 返回本次 Policy Decision
```

求值按照 Policy 定义的算法执行，不附加另一套策略，也不自行读取调用方拥有的状态。

系统按每类 Decision 的输入约定提供允许读取的数据值或快照，而不是 control plane 内部对象、可变系统引用或任意查询入口。算法可以修改自己的输入副本和中间结果，但不能因此修改系统真实状态；如需模型等外部能力，也只能在明确授权范围内使用。控制面的输入投影和模型授权由宿主落实。部署者只加载可信的 Python 策略。

Policy 可在自身定义的 `policy_model_grant` 中声明外部模型使用范围。宿主加载选定 Policy 时采纳该声明，并在每次求值中按该 Decision、模型允许列表、请求上限和超时检查每个 `capabilities.model_complete(request)` 请求。宿主将能力消息与求值结果分别处理，并校验自己生成的当前请求 ID。求值结束、取消或超时后，授权立即失效，取消须传播到宿主 provider。凭证始终由宿主持有。部署与隔离实现见 [开发说明](../../development/policy-engine.md)。

求值结果须按该 Decision 的输出约定进行检查。相关状态的拥有组件仍须根据当前事实复核并落实决定，不能把算法返回的选择当成已经发生的状态变化。

同一宿主的 Python 求值共享常驻多线程进程。模型能力等待与本地求值分别分配线程。宿主限制消息大小、请求数量和等待期限，并按请求撤销授权。模块全局变量不得承载跨请求策略状态。

分支策略便签是 Speculative Tree 托管的 JSON 对象。控制面将相关分支便签的快照作为 `policy_state` 传入。Decision 可在输出中附带 `policy_state_patch`，由控制面验证，并且只在求值所依赖的状态版本仍有效时写入。分支创建时复制父分支的便签，丢弃或归档时清理。便签更新不改变提交与丢弃资格，也不替代可见的交付回执。

### 3.2 决定的落实

Policy Engine 返回的只是本次 Policy Decision，不是已经完成的状态变化。把 Policy Decision 应用到 Branch、Speculative Tree、外部效果或 Runtime 不属于 Policy Engine，而由相应状态的拥有组件完成。

例如，声明式 `select` 在控制面内存中计算，不进入 Python 求值器；配置了函数的 `select` 由 Policy Engine 求值，先校验返回的有序子集，再按声明的容量上限截取。所选 Chance 是否仍然有效、能否启动以及启动后的状态变化，均由 Speculation Coordinator 处理。

## 4. 跨侧运行与组件边界

control plane 求值 `select`、`rebalance`、`predict`、`launch`、`match` 和 `dispose`。规则组的 `launch` 默认为 `eager`，也可声明 `lazy` 或 `absent`；内建模式由控制面状态机执行，不调用 Python。自定义 `launch` 绑定由 Policy Engine 求值。`predict.draft` 由控制面直接生成 Proposal。`rebalance: false` 跳过运行中工作调度及输入序列化。`match.exact` 由控制面在内存中比较工具调用或工具输出。`dispose: promote_or_discard`（可省略）在 `extent_reached` 等待、在 `accepted` 晋升、其余裁决丢弃。这些路径都不调用 Python。自定义 `predict` 返回的每条 Proposal 在控制面按本组 `predict.defaults` 补齐省略的候选推理字段，显式 `null` 取消对应默认值。控制面经 Gateway 将每组的规则名、`admit.include`、`admit.exclude`、可选 `admit.check`、`extent`、`effect` 的编译结果、输入声明及适用的模型授权交付给 Instrumentation。初筛在端侧内存完成，声明式 `extent` 边界也在端侧检查，命中时不调用 Python；只有未命中且绑定了自定义函数时才求值 Python `extent`。`effect` 优先查声明的工具表，未命中时调用已配置的 Python 函数，无函数时使用声明的默认模式。端侧 Python 决策按需启动并共享求值器。整份 Policy 无端侧 Python 决策时，交付内容无需附带 runner，Instrumentation 无需启动 Python 进程。Instrumentation 将首个通过准入的规则名随请求交回控制面。候选启动时携带其 Chance 所属的规则名，供后续端侧决策使用。

各组件围绕这两项职责与 Policy Engine 协作：

- **Speculation Coordinator** 为相关 Decision 提供输入，并落实本次 Policy Decision。
- **Runtime** 在 hello 声明 backend 身份与能力。Policy 加载时，宿主一次性将 `requires.runtime_features` 与该声明对照，并检查 `requires.models` 中的模型是否已配置。缺失能力时拒绝启动，或按 Policy 声明降级。Policy 引用的 Runtime 配置也须满足 backend 身份检查。
- **Instrumentation** 本地求值并落实 `effect`，将模拟操作交给 External Effect Coordinator，后者判断能否模拟并明确反馈。
- **Gateway** 交付编译结果、端侧 Decision 结果和执行记录；Policy Engine 不拥有通信会话或传输状态。
- **Instrumentation** 对 control plane 交付的 Decision 以相同语义求值，并返回结果和执行记录。

## 相关文档

- [control plane 设计](../control-plane.md)：control plane 组件与状态边界
- [Policy Decisions](../policy-decisions.md)：九类 Decision 的目标语义
- [Speculation Contract](../speculation-contract.md)：Policy 与 runtime proxy 能力的语义对齐
- [Instrumentation 设计](../agent-integration.md)：本地 Decision 的求值与记录
- [开发决策](../../development/decisions.md)：当前编译产物与实现限制

## Policy 与 session 的目录

Policy Engine 管理固定根目录中的多份 Policy，每份是含 `policy.yaml` 与 `decisions.py` 的独立子目录。配置文件为 `~/.config/ascout/config.toml`，支持 `policy_dir`、`runs_dir`、`default_policy` 与 `log_path` 四个键，缺省分别为 `~/.local/share/ascout/policies`、`~/.local/share/ascout/runs`、`policy` 与 `~/.local/share/ascout/ascout.log`；`log_path` 只配置系统运行日志的路径，格式及进程归属固定，启动时打不开即拒绝启动，不轮转。

交互终端启动前列出 Policy 并询问，允许改选；空输入使用当前默认选择。非交互启动使用显式 Policy 名字，否则使用默认。一次运行内 Policy 固定。系统在运行根目录下创建运行记录目录，以 run id 标识运行，结束时返回该 id；运行列表列出已有 run id，续聊按 id 找到目录，不以路径作为 execution id。
