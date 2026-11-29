# Policy Engine 设计

本文定义 [control plane 设计](../control-plane.md) 中 Policy Engine 的目标语义。Policy Engine 是 Policy 进入 AScout 的唯一固定入口，只承担两项职责：**编译 Policy** 与 **根据规定输入对已编译 Decision 求值**。

## 1. 总体设计

Policy 作者使用 Policy DSL 编写 `PolicyDefinition`；Policy Engine 将其编译为可序列化、跨侧语义一致的执行逻辑，供 control plane 与 Instrumentation 在各自位置求值：

```text
PolicyDefinition
    -> Policy Engine 编译与能力检查
    -> 可执行的 9 类 Policy Decision
        ├── 全局 / 协调类（select / rebalance / predict / launch / match / dispose）→ control plane 求值
        └── 本地拦截类（admit / extent / effect）→ Gateway 下发 Instrumentation 求值
```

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
- 无法形成合法逻辑或违反组合约束的 `PolicyDefinition` 禁止进入运行期。
- 运行期直接对编译结果求值，不再重新解析 DSL；静态编译检查不替代运行期动态事实校验和 Fidelity 审计。

### 2.3 编译产物与运行记录

编译结果包含九类 Decision 逻辑（按全局绑定或 `rule_name` 查询），支持序列化跨进程交付且不绑定编译期进程内存状态，确保在 control plane 与 Instrumentation 端求值语义一致。

长期设计允许动态修改 Policy（修改后须重新编译与校验）；当前首版一次运行（run）固定加载一份 Policy，run 目录中记录所用策略名、参数、声明式模式与源码路径，供续聊沿用。

## 3. 作出本次 Policy Decision

### 3.1 受控求值与授权边界

control plane 或 Instrumentation 按各 Decision 约定构造只读输入快照交由 Policy Engine 求值，不向策略源码暴露控制面内部对象或可变引用：

- **外部模型授权（`policy_model_grant`）**：Policy 声明所需的模型使用范围，宿主在加载时采纳，并在每次求值中按 Decision、模型白名单、请求额度与超时校验每个 `capabilities.model_complete(request)` 调用。求值结束、取消或超时后授权立即撤销，凭证始终由宿主持有。
- **执行隔离约定**：同一宿主的 Python 求值共享常驻多线程进程，模型能力等待与本地求值独立分配线程，禁止用模块全局变量承载跨请求策略状态。
- **分支策略便签（`policy_state`）**：Speculative Tree 为每条分支托管可继承的 JSON 便签；control plane 以快照形式传入 `policy_state`，并在求值依赖的状态版本仍有效时校验并写回返回的 `policy_state_patch`。

### 3.2 决策落实

Policy Engine 仅返回策略意图；状态拥有组件（如 Speculation Coordinator 或 Interposer）负责在当前事实、硬约束与权限复核通过后再更新实际状态。

## 4. 跨侧运行与目录边界

### 4.1 声明式捷径与跨侧分工

为减少跨进程调用开销，常见固定模式在编译后由 control plane 或 Instrumentation 直接在内存中执行，仅在配置自定义函数时调用 Python 求值器：

- **control plane 侧**：声明式 `select`（`max_active_candidates` 与 `order`）、`rebalance: false`、`launch` 内建模式（`eager` / `lazy` / `absent`）、`predict.draft`（以及 `predict.defaults` 自动补齐）、`match.exact`（`tool_calls` / `tool_output`）与默认 `dispose: promote_or_discard`。
- **Instrumentation 侧**：经 Gateway 接收规则组名、初筛规则（`include` / `exclude`）、可选 `admit.check`、`extent`（`max_steps` / `stop_at` 边界优先）与 `effect`（工具表 → 函数 → 默认模式）。若整份 Policy 无端侧 Python 函数，Instrumentation 无需启动 Python 进程。

### 4.2 Policy 目录组织

每份 Policy 存放于配置 `policy_dir` 下的独立子目录，包含 `policy.yaml` 与关联源码（如 `decisions.py`）；具体配置路径、CLI 选策与续聊记录格式见 [README](../../../README.md) 与 [Policy Engine 原型](../../development/policy-engine.md)。

## 边界与不变量

- **职责正交**：Policy Engine 只编译与求值，不持有树状态、通信会话或执行裁决权。
- **按需授权**：模型调用凭证与配额归宿主控制，默认拒绝，超出当次求值边界即失效。
- **可信代码假设**：Policy 源码作为部署方加载的可信策略代码运行，不得通过静态检查代替运行期状态机与效果边界。

## 相关文档

- [control plane 设计](../control-plane.md)：control plane 组件与状态边界
- [Policy Decisions](../policy-decisions.md)：九类 Decision 的完整语义与输入输出
- [Speculation Contract](../speculation-contract.md)：Policy 与 Runtime 能力的语义对齐
- [Instrumentation 设计](../agent-integration.md)：本地 Decision 的求值与记录
- [Policy Engine 原型](../../development/policy-engine.md)：当前 YAML/Python 原型接口与限制
