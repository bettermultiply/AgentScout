# AScout 文档导航

AScout 文档以 [心智模型](mental-model.md) 为唯一概念根文档，按概念架构、设计契约、使用指南、开发实现与文献调研组织。待决设计问题与演进事项统一通过 GitHub Issues 追踪。

## 顶层概念与架构

- [心智模型](mental-model.md)：定位与动机、工作模型与支撑模型鸟瞰、系统结构所有权
- [设计模型](design-model.md)：Policy / Mechanism / Runtime 抽象分层、7 阶段过程与跨领域约束
- [架构](architecture.md)：三侧系统边界、控制闭环、`src/` 模块结构与依赖方向

## 设计文档（目标语义与契约）

1. [Branch 语义设计](design/branch-semantics.md)：Speculative Tree、Branch/Chance 状态机、隔离、传播与裁决语义
2. [Policy Decisions 设计](design/policy-decisions.md)：9 类 Decision、阶段依赖、嵌套与 Mechanism 边界
3. [效果管理设计](design/effect-management.md)：状态域分类、`EffectClass × StateDomain` 交叉纪律与外部效果协调
4. [Speculation Contract 设计](design/speculation-contract.md)：Policy、control plane 与 Runtime 的语义对齐契约
5. [Runtime 设计](design/runtime.md)：动作承载、Environment 身份、物化条件与可插拔能力
6. [runtime proxy 契约设计](design/runtime-adapter-contract.md)：control plane 与 Runtime 之间的线上契约与校验
7. [Instrumentation 设计](design/agent-integration.md)：Product Integration、Interposer、ASC-Proxy、交互接口与历史整理
8. [control plane 设计](design/control-plane.md)：Gateway、Coordinator、Ledger、UI Projection 与只读观察
   - [Policy Engine 设计](design/control-plane/policy-engine.md)：Policy DSL、编译、求值与跨侧边界
9. [术语表](design/glossary.md)：标准术语定义与出处
10. [设计决策](design/decisions.md) · [投机执行底座设计决策](design/speculation-decisions.md)：关键设计取舍与理由速查

## 使用文档

1. [Agent 接入状态](usage/agent-guide.md)：当前可用范围、恢复运行与计划边界
2. [试一次 AScout 投机执行（NLE）](usage/try-speculation.md)：环境准备、启动与交互说明
3. [FAQ](usage/faq.md)：核心概念与语义常见问答
4. [OpenTelemetry 追踪](usage/tracing.md)：接收端部署、Trace 查看与本地模拟验证

## 开发与实现文档

### 规范与规划
- [版本规划](development/roadmap.md)：v0.1.0 至 v1.0.0 阶段目标与验收重点
- [编码哲学](development/coding-philosophy.md)：新增与修改代码的准绳与审查清单
- [开发决策](development/decisions.md)：已确认的工程架构选择与取舍理由

### 控制面、Policy 与接入实现
- [Policy Engine 原型](development/policy-engine.md)：YAML DSL、Python 求值接口与当前限制
- [Policy ablation runs](development/policy-ablation.md)：Coding 策略消融实验与配置开关
- [Instrumentation 通用层](development/agent-access.md)：`instrumentation/core`、Pi 接入、交互与续聊实现
- [Gateway 实现核查](development/gateway.md)：Gateway 通信边界、接收确认窗口与启停核查
- [control plane 观察接口](development/observation.md)：观察事件、`events.jsonl`、UI Projection 与结算口径
- [control plane WebUI](development/web-ui.md)：React + React Flow 界面、开发构建与缺口
- [投机树绘制参数](development/tree-parameters.md)：树形几何参数、直接连接构造与退化边界

### Runtime 与文件系统 Backend
- [runtime proxy 接入指南](development/runtime-adapter.md)：Backend 接入边界、能力声明与当前实现限制
- [Runtime 生命周期协议](development/runtime-lifecycle.md)：Environment 身份、多 Backend 组合与 accept 协议
- [接入独立可执行的 backend](development/executable-backend.md)：独立可执行程序接口规范
- [文件系统 Backend 当前实现状态](fs-backend/current-state.md)：Overlay/Btrfs 数据面、性能实测与复跑命令
- [文件系统执行期拦截与观测](fs-backend/fs-intercept.md)：文件写入规则、写入观测与结果交付
- [网络执行期拦截与观测](net-backend/net-intercept.md)：TCP 引流、UDP 策略、TLS、模拟与动作交付
- [文件系统 Backend 部署建议](fs-backend/deployment.md)：状态目录挂载要求、布局选择与验证
- [Authority 物化](fs-backend/materialize-proposal.md)：增量写回、路径安全与权限位支持边界
- [高权限验证](fs-backend/priv-check.md)：`scripts/priv-check.sh` 特权检查说明

### 验证与文献调研
- [首要验证 Workload](development/reference-workload.md)：Coding / NLE 场景、运行范围与基线摘要
- [测试筛选与复跑](development/test-discussion.md)：故障驱动回归与复跑命令表
- [模型输出记录与回放](development/replay.md)：外部回放工具边界、匹配规则与验证现状
- [NLE Runtime 地图可视化](development/nle-map.md)：NLE 地图投影原型
- [Agent 投机执行调研](survey/Speculative-sur.md) · [投机执行论文证据札记](development/spec-exec-abstraction.md) · [树形绘制参考](survey/tree-rendering-references.md)
