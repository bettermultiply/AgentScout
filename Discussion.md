# 待讨论事项

本文件仅记录尚未收敛、需要继续讨论或裁决的问题。已经确定的设计语义归 `docs/design/`，实现现状与测试缺口归 `docs/development/`，选型理由归决策记录。

- **协作约定**：每次讨论收敛一个问题；模型使用偏好（仅当获准使用 subagent 时）：Sol 使用 `medium`（不选 `max`）。
- **既定前提**：单 winner、无通用 merge、同级 Branch 默认不协作、候选仅支持只读观察、端用户只操作权威主线；Agent 主动控制接口暂不在当前范围；树形可视化以仓库现有 WebUI 为准。

## 未决设计问题清单

> 编号仅用于本清单定位，不作为设计决策编号；“待复核”表示已有部分代码或文档更新，但契约边界仍待最终拍板。

| 编号 | 主题 | 仍需讨论或收敛的问题 | 相关文档 |
|---|---|---|---|
| 8 | 原型闭环验收 | 剩余候选数量与嵌套端到端覆盖、跨组件取消/超时及可重复演示验收标准。 | [首要验证 Workload](docs/development/reference-workload.md) |
| 15 | runtime proxy 部署与配置 | runtime proxy 的部署方式与配置文件组织形式。 | [runtime proxy 契约](docs/design/runtime-adapter-contract.md#1-契约边界)、[Runtime 接入](docs/development/runtime-adapter.md) |
| 16 | Runtime 按需组合 | 多 Backend 的包含关系与层次顺序是否固定、在何处检查、如何发现并按需组合。 | [Runtime 设计](docs/design/runtime.md)、[Runtime 接入](docs/development/runtime-adapter.md) |
| 18 | Authority 物化 | 候选环境承接、task 完成信号与 Runtime 物化失败的完整组合核查；文件系统属性扩展范围（首版仅权限位）。 | [物化提案](docs/fs-backend/materialize-proposal.md) |
| 19 | Runtime 嵌套与压平 | 深度嵌套 Promote 保留后代时，Firecracker 快照/COW 层的压平时机，以及 FS 复杂 overlay 增量的压平范围（与第 18 项联动核对）。 | [Policy 实现](docs/development/policy-engine.md)、[FS 现状](docs/fs-backend/current-state.md) |
| 20 | FS 执行覆盖 | 嵌套挂载、进程组后备冻结路径对逃逸后代的覆盖，以及 cgroup 冻结的独立环境验证。 | [FS 现状](docs/fs-backend/current-state.md)、[Runtime 接入](docs/development/runtime-adapter.md) |
| 21 | 原子转换与失败 | Execution、Workspace、Input、Effect、Outcome 的可观察原子性、可见性与失败收敛契约。 | [runtime proxy 契约](docs/design/runtime-adapter-contract.md) |
| 22 | Control session 与 Workspace 身份 | 跨重启幂等、完整事件顺序，以及 Workspace revision / object identity 与并发写线性化。 | [Runtime 生命周期](docs/development/runtime-lifecycle.md)、[runtime proxy 契约](docs/design/runtime-adapter-contract.md) |
| 23 | Branch 执行上下文 | 复核当前 Branch 状态机中的能力、约束与 Runtime 对齐契约是否充分。 | [Branch 语义](docs/design/branch-semantics.md) |
| 24 | 信息与约束传播 | 用户/Parent 向 descendants 传播、Child 向 Parent 提交 summary 及同级隔离边界细则。 | [Branch 语义](docs/design/branch-semantics.md) |
| 25 | Resolution 与策略组合 | winner、旧 Parent 与接受前提的边界；Policy、自定义操作与 Adapter 证明责任的组合契约。 | [Branch 语义](docs/design/branch-semantics.md)、[Policy Decisions](docs/design/policy-decisions.md) |
| 26 | Chance 模型边界 | 流式输入未产完时的部分消费、L3/Bypass 无真实结果时的契约措辞、sibling command reuse 与 Chance 关系。 | [设计模型](docs/design-model.md) |
| 27 | Agent 接入完整性 | 非标准上下文复制/恢复、Pi 原生字段外工具元数据、sub-agent 启动前 Hook 接入方案。 | [Agent 接入实现](docs/development/agent-access.md)、[首要验证 Workload](docs/development/reference-workload.md) |
| 28 | Policy 长期接口与缺口 | 摆脱 YAML/Python 原型的长期 Policy 表示与编译执行方案，以及能力授权、score、执行隔离、取消与效果插件补齐。 | [Policy 实现](docs/development/policy-engine.md)、[Runtime 接入](docs/development/runtime-adapter.md) |
| 30 | 退出、异常清理与接受竞态 | 启动握手期信号、故障注入与异常退出后残余受管进程清理边界；Promote 在途时的并发请求竞态。 | [首要验证 Workload](docs/development/reference-workload.md)、[Runtime 生命周期](docs/development/runtime-lifecycle.md) |
| 33 | 嵌套端到端覆盖 | 活跃祖先 Candidate 被 Discard 后的嵌套 Chance 端到端行为、自然重复键与消费顺序。 | [模型输出记录与回放](docs/development/replay.md) |
| 35 | 观察与性能统计 | 未命中额外延迟与校验耗时度量、长运行树图折叠/内存成本、历史列表回看设计。 | [观察接口](docs/development/observation.md)、[WebUI](docs/development/web-ui.md) |
| 36 | 原生插件接入妥协 | 普通插件不支持并行候选、待决工具恢复与续跑而保留 SDK 宿主的长期接入演进方案（暂不展开）。 | [Agent 接入实现](docs/development/agent-access.md) |

## 其他待收敛专题

- **模型投机的列表匹配与代价模型**：调用列表的规范化/语义相似口径、多模型成本权衡与失败回退规则（原第 40 项）。
- **多步投机与脱离 AScout 续作**：区分“候选执行多步”与“一个 Proposal 由多步组成”；验证外部工具、环境与资源在脱离 AScout 后的完整交接。
- **Replay 执行逻辑一致判定范围**：明确在投机逻辑与策略不变的前提下，“执行逻辑一致”的判定依据、环境时序前提及顺序响应交付规则（尚未确定全局 FIFO）。
- **WebUI / TUI 按 session 动态切换 Policy 与 Backend**：明确切换时机与在飞操作归属，避免把状态管理写死在单次运行启动期。
- **长耗时上游请求的重试控制**：明确模型请求失败或上游 524 超时时的重试次数、退避、用户取消入口与记录边界，避免固化为机制限制。
