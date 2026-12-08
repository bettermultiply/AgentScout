# AScout 架构

本文定义 AScout 的系统一级分层、三侧责任边界与控制闭环。具体语义细则见对应子文档，本文不重复展开各侧内部规则。

## 1. 架构总览

AScout 由 **Instrumentation**、**control plane** 与 **Runtime** 三侧协同构成：

- **Instrumentation**：位于 Branch 隔离环境外的可信宿主，由 Runtime 负责启动、监视与回收。它接入具体 Agent 产品，维护本地执行上下文与 Branch 映射，按无状态静态过滤表拦截并按需上报执行边界，报告 action 生命周期与元事件，落实控制命令并经独立连接向 Runtime 发起工具执行。
- **control plane**：拥有每个 Session 的 Speculative Tree，统一维护分支进度、求值全部九类 Policy Decision、执行合法状态转换并记录运行事实。Gateway、UI Projection、Policy Engine、Speculation Coordinator 与 Ledger 均属于 control plane；Gateway 与 UI 由 control plane 统一启停，但不强制同进程。
- **Runtime**：完整的动作承载与效果管理系统，包含 **runtime proxy** 接入边界、**backend registry**、**base runtime**、**agent supervisor** 与 **External Effect Coordinator**。它为 Branch 提供独占的 `Environment`、状态派生、进程/文件系统隔离、外部效果暂存模拟以及任务结束时的 Authority 物化。

### 跨侧架构边界

- **严守调用路径与状态所有权**：跨侧只传输受契约约束的请求、命令、结果与事件，不共享跨侧可变状态，不以“命令已发出”或本地状态修改冒充对端已完成。
- **能力校验与降级**：control plane 依据 runtime proxy 呈现的能力声明与实测结果校验 Policy；能力不匹配时拒绝或明确降级，绝不放宽核心语义。
- **特权收敛于 Runtime**：OS 隔离所需特权仅保留在 Runtime 一侧，Instrumentation、control plane 与 runtime proxy 均不持有系统特权。

## 2. 控制闭环与独立执行路径

环境生命周期与裁决控制由 **Instrumentation ↔ control plane ↔ Runtime** 形成闭环；工具执行则由 control plane 授权交付执行访问信息后，由 Instrumentation 经独立连接直接请求 Runtime 执行，control plane 不中转工具正文：

```mermaid
sequenceDiagram
    participant A as Instrumentation
    participant C as control plane
    participant R as Runtime

    C-->>A: 编译后的无状态静态过滤表
    opt 执行边界需要控制面裁决或结算
        A->>C: before_action_request
        C->>C: 校验 Tree 状态并异步求值适用 Decision
        C-->>A: 控制命令
    end
    C->>R: 经 runtime proxy 创建或管理 Environment
    R-->>C: 环境结果 / 执行访问信息
    C-->>A: 控制命令 / 授权后的执行访问信息
    A->>R: 独立执行连接：通用环境操作 / backend 声明工具
    R-->>A: 增量输出 / 终态 / 取消确认
    A->>C: 真实 action 结果与 evidence
```

- **环境控制闭环**：Environment 按 Branch 独占建立、派生与清理；执行端点通过 generation 与共同准入边界协调 Branch 取消与新请求，防止已取消分支的延迟请求复活。
- **独立工具执行**：Product Integration 将产品工具参数与格式适配为一次完整 Runtime 操作（`read_file`、`write_file`、`replace_text`、`list_directory`、`exec` 及 backend 声明工具）；Runtime 在目标环境原生执行，不加载 Agent SDK。
- **外部效果协同**：External Effect Coordinator 在本机暂存需跨网的外部 API 请求，可模拟时返回标记临时结果，否则在效果边界阻塞该 Branch 直至成为全局权威或被丢弃。

具体细节分别见 [Instrumentation 设计](design/agent-integration.md)、[control plane 设计](design/control-plane.md) 与 [Runtime 设计](design/runtime.md)。

## 3. 责任与状态边界

| 侧面 | 核心组件 | 拥有状态与职责 |
|---|---|---|
| **Instrumentation** | 通用宿主引擎（Interposer、ASC-Proxy）、Product Integration | 执行上下文与等待点、静态过滤、执行事实采集、控制命令落实、原生 session 持久化与权威历史汇总 |
| **control plane** | Gateway、UI Projection、Policy Engine、Speculation Coordinator、Ledger | Session 的 Speculative Tree 和分支进度、Policy 编译及九类 Decision 求值、调度与裁决、只读观察缓存和旁路运行记录 |
| **Runtime** | runtime proxy、backend registry、base runtime、agent supervisor、External Effect Coordinator | Environment 与 Backend 实例关联、隔离承载、能力验证、外部效果暂存释放与物化落实 |

## 4. 相关文档

- [Instrumentation 设计](design/agent-integration.md)：接入组件、执行切缝、交互接口与权威历史整理
- [control plane 设计](design/control-plane.md)：Gateway、Policy Engine、Coordinator、Ledger 与观察接口
- [Runtime 设计](design/runtime.md)：Environment 身份、物化条件与可插拔能力
- [runtime proxy 契约设计](design/runtime-adapter-contract.md)：control plane 与 Runtime 之间的线上契约
- [设计决策](design/decisions.md)：核心取舍与理由速查
