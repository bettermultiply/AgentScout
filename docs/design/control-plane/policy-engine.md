# Policy Engine 设计

本文定义 [control plane 设计](../control-plane.md) 中 Policy Engine 的目标语义。Policy Engine 是 Policy 进入 AScout 的唯一固定入口，只承担两项职责：**编译 Policy** 与 **根据规定输入对已编译 Decision 求值**。

## 1. 总体设计

Policy Engine 将 `PolicyDefinition` 编译为 control plane 使用的九类 Decision 绑定，以及 Instrumentation 用于筛选上报的无状态静态过滤表。所有 Decision 在 control plane 求值。

Policy Engine 不拥有 Speculative Tree、Branch、效果或 Runtime 状态，不负责决策下发传输，也不把返回的 Decision 结果直接应用到系统对象上。

## 2. 编译 Policy

### 2.1 输入（Policy DSL）

Policy DSL 是 `PolicyDefinition` 的唯一入口，规定九类 Decision 的输入输出、可读事实、可用能力与组合约束（完整语义见 [Policy Decisions](../policy-decisions.md)）：

- **全局调度**：顶层 `select`、`rebalance`。
- **局部规则组**：按顺序声明的命名 `rules`，整合 `admit`、`extent`、`effect`、`predict`、`launch`、`match`、`dispose` 及其参数与独立算法源码引用；引用的源码属于同一 `PolicyDefinition`，不构成绕过 DSL 的入口。
- **能力声明**：顶层 `requires` 声明所需的模型与 Runtime 特性。

### 2.2 编译与能力校验

编译阶段解析 DSL、展开快捷写法、固定引用源码依赖，并联合 Speculation Contract 与 Runtime 在启动握手中声明的能力检查合法性：
- `requires.runtime_features` 与 `requires.models` 在加载期对照检查，缺失必需能力时拒绝启动或按策略声明降级。
- 无法形成合法逻辑或违反组合约束的 `PolicyDefinition` 禁止进入运行期；编译期同时校验规则内决策绑定与规则间顺序的静态自洽（例如排除依赖缺失权威结果的匹配、操作类型与精确匹配错配、静态不可晋升预测与默认晋升处置冲突，以及无条件兜底规则遮蔽后续规则）。
- 运行期直接对编译结果求值，不再重新解析 DSL；静态编译检查不替代运行期动态事实校验。

### 2.3 编译产物与运行记录

九类 Decision 按全局绑定或 `rule_name` 查询。控制面保管 Decision 绑定、源码和模型授权。Gateway 只向 Instrumentation 交付包含策略摘要的无状态静态过滤表。

长期设计允许动态修改 Policy（修改后须重新编译与校验）；当前首版一次运行（run）固定加载一份 Policy，run 目录中记录所用策略名、参数、声明式模式与源码路径，供续聊沿用。

## 3. 作出本次 Policy Decision

### 3.1 受控求值与授权边界

Speculative Tree 统一维护分支进度。Speculation Coordinator 按各 Decision 约定从树中构造只读输入快照，异步交由 Policy Engine 求值。策略源码只访问规范输入和当次授权能力。

- **外部模型授权（`policy_model_grant`）**：Policy 声明所需的模型使用范围，控制面在每次求值中按 Decision、模型白名单、请求额度与超时校验每个 `capabilities.model_complete(request)` 调用。求值结束、取消或超时后授权立即撤销，凭证由模型提供方进程持有。
- **执行隔离约定**：控制面的 Python 求值共享常驻多线程进程，模型能力等待与普通求值独立分配线程，禁止用模块全局变量承载跨请求策略状态。
- **分支策略便签（`policy_state`）**：Speculative Tree 为每条分支托管可继承的 JSON 便签；control plane 以快照形式传入 `policy_state`，并在求值依赖的状态版本仍有效时校验并写回返回的 `policy_state_patch`。

### 3.2 决策落实

Policy Engine 返回策略意图。Speculation Coordinator 将求值结果交回 Speculative Tree，由树根据当前事实与硬约束更新状态并生成控制命令，Interposer 在实际执行边界落实命令。

## 4. 跨侧运行与目录边界

### 4.1 声明式捷径与跨侧分工

声明式条件和内建模式由控制面在内存中处理，包括 `admit` 的完整匹配条件、`extent` 的推进上限与停止边界、`effect` 工具表以及调度、预测、放行、匹配和处置的内建模式。配置自定义函数时按需调用 Python 求值器。

Instrumentation 的静态表只用于判断一次执行前往返是否必要。表中包含准入的操作种类和名称条件、候选推进检查标记及静态允许的隔离工具。需要控制面处理时，`before_action_request` 合并适用的 `extent`、`effect` 和 `admit` 检查。

### 4.2 Policy 目录组织

每份 Policy 存放于配置 `policy_dir` 下的独立子目录，包含 `policy.yaml` 与关联源码（如 `decisions.py`）；具体配置路径、CLI 选策与续聊记录格式见 [README](../../../README.md) 与 [Policy Engine 原型](../../development/policy-engine.md)。

## 跨任务记录与结束回调

Policy 可通过顶层 `record: true`（或 `record: {dir: ...}`）授权受管跨任务 JSON 记录。记录默认位于 Policy 目录 `.state/records.json`；自定义 `dir` 的相对路径以 Policy 目录为基准，控制面以原子写回和锁串行化；Policy 只能经 `capabilities.record_read/write/delete/list` 访问，Branch 丢弃不影响记录。

可选的 `on_task_end: {file, function, policy_config}` 在任务终态后异步求值，接收任务、权威动作、推测结算和场景元信息；它不参与 Speculative Tree 更新。`policy_model_grant.decisions` 可授权 `on_task_end` 使用模型能力。

Python Policy 标准库 `ascout_policy.embedding` 提供本地确定性向量、OpenAI 兼容 embedding、余弦相似度与按后端隔离的 Top-K 检索。

## 边界与不变量

- **职责正交**：Policy Engine 只编译与求值，不持有树状态、通信会话或执行裁决权。
- **按需授权**：模型调用凭证与配额归宿主控制，默认拒绝，超出当次求值边界即失效。
- **可信代码假设**：Policy 源码作为部署方加载的可信策略代码运行，不得通过静态检查代替运行期状态机与效果边界。

## 相关文档

- [control plane 设计](../control-plane.md)：control plane 组件与状态边界
- [Policy Decisions](../policy-decisions.md)：九类 Decision 的完整语义与输入输出
- [Speculation Contract](../speculation-contract.md)：Policy 与 Runtime 能力的语义对齐
- [Instrumentation 设计](../agent-integration.md)：静态过滤、执行前请求与命令落实
- [Policy Engine 原型](../../development/policy-engine.md)：当前 YAML/Python 原型接口与限制
