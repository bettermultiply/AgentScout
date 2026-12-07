# Runtime 设计

Runtime 是 AScout 承载 Agent 一步动作（模型推理或工具调用）的受约束执行系统。它不仅运行命令，还为动作提供隔离环境、状态派生、进程资源边界、外部效果协调与结果物化能力，使投机活动不污染权威主线或真实世界。

默认 Runtime 面向可信 workload，优先高效 sibling isolation；对抗性 containment 由部署方选用 hardened Runtime 提供，不改变上层生命周期语义。

## 部署与配置

目标支持本机托管拉起、本机常驻及远程服务。Runtime 监听，control plane 主动连接；同一服务可以并发处理多个 `ControlSession`，各会话独立管理环境、Agent 与清理生命周期。

节点主配置为 `~/.config/ascout/runtime.toml`，可用 `--config` 指定。同级 `backends.d/*.toml` 和 `service-adapters.d/*.toml` 分别登记 Backend 和 EEC Service Adapter，各自按文件名字典序加载；同类 ID 重复时拒绝启动。未显式指定配置且默认主文件与 Backend 登记均缺失时，使用内置 `filesystem`。

初始 `EstablishEnvironment` 携带本次 run 的 workspace（可发布）及 Policy 的 `isolated_paths`；只有未声明该字段时才加入 `/tmp` 与安全的 HOME 子目录等不发布附加路径，并避开 run 目录。`filesystem` 将源、挂载目标和发布规则保存在 Environment；空清单兼容后端静态配置。节点可用 `allowed_roots` 限制请求的宿主源目录，Runtime 以规范化后的路径按目录边界检查；不匹配时明确拒绝。省略或空数组不增加限制，`filesystem` 仍拒绝与状态目录重叠。此护栏不是对抗性沙箱，也不限制可信节点静态配置的 `passthrough_rw`。

## Runtime 的组件职责

- **`RuntimeProxy` 与工具 RPC** 是传输接入层。`RuntimeProxy` 经 Gateway 收发控制请求、能力、结果和事件，并按 Environment 排队。工具 RPC 维护请求去重与流式输出重放，收到 `Confirm` 后释放重放内容。环境清理完成后，接入层交付已接收请求的结果并退出该环境的队列线程。
- **`BackendRegistry`** 是本节点常驻的 Backend 目录，登记实现、入口、接口与能力声明，供 `BaseRuntime` 实例化 Backend。Registry 核对标准接口并汇集独立验证结果，分别记录自报声明、接口检查和独立验证的来源。
- **`BaseRuntime`** 按登记项与路由配置管理 Backend 实例，记录 Environment 的实际参与者，协调执行准入、在飞动作及宿主和环境资源的启停顺序，并汇总完成情况与剩余资源。
- **`Backend`** 提供环境与动作的执行接口，落实具体的隔离、状态移交及资源释放。内置和外部 Backend 共用 `BaseRuntime` 的路由和协调规则。
- **agent supervisor** 管理整个 run 唯一的 Agent 与 Instrumentation 可信宿主进程并持有进程锁。Branch 环境切换时宿主继续运行。
- **External Effect Coordinator** 与 network backend 协同管理本机隔离覆盖不到的外部 API 效果，负责请求暂存、受控模拟、权威释放与淘汰取消。见 [效果管理设计](effect-management.md)。

`BaseRuntime` 按 `environment_id` 登记在飞动作及其取消句柄。新的工具执行须携带当前执行代次，执行结束后自动注销。暂停先关闭准入、排空在飞动作，再调用 Backend 暂停环境。清理先关闭准入、取消并排空在飞动作，再终止环境并释放资源。取消环境执行会推进代次、取消并排空在飞动作，再清理 Backend 管理的写者。写者清理失败时保持准入关闭，重试沿用已推进的代次，成功后允许新代次的执行。

传输会话结束时，接入层停止收取新请求并取消本会话的在飞请求。关闭 Runtime 时，`BaseRuntime` 停止受理、通知在飞动作取消并回收宿主，等待已受理操作结束后回收环境资源。

## 状态、身份与物化

### Environment 身份与管理边界

- **独占绑定**：Environment 身份由 Runtime 在建立或派生时创建并返回；control plane 持久化 `Branch -> Option<Environment>` 独占绑定，后续操作一律引用 `environment_id`，不由控制面决定内部 `backend_id` 或组合拓扑。
- **宿外分离**：Agent 与 Instrumentation 留在 Branch 隔离环境之外的可信宿主，模型、内存与控制通信走宿主路径；工作区读写、shell 与受管子程序通过独立执行端点进入对应 Environment。

### 状态移交（Accept）与物化（Materialize）

- **环境接受**：状态移交时，`BaseRuntime` 关闭来源和目标的准入并排空在飞动作，再按能力执行合并或接替。合并前暂停 `AuB` 并等待 `SpB` 余下的写者收敛。仅通知的 Part 接受只协调目标。Full 合并后使用 `AuB` 环境或由 `SpB` 原环境直接接替，源依赖释放后清理；Part 仅移交获准结果所需状态。
- **物化触发与规则**：Task 正常完成（等待用户输入）、被取消（`Ctrl-C` / 退出）或失败终止时，须在无存活候选、已淘汰分支资源收敛且任务相关写入完成后执行物化；control plane 必须等待 Runtime 报告物化成功后方能宣告任务成功，物化失败等同操作失败。
- **文件系统增量物化**：按 Authority 增量最终视图直接覆盖工作区及受管挂载路径上的受影响文件与支持属性（首版权限位），保留未涉及路径，不检测宿主冲突或复制整个挂载；具体保证与部分失败重试语义见 [Authority 物化](../fs-backend/materialize-proposal.md)。

## 可插拔能力与能力协商

Runtime 允许按需组合进程、OverlayFS、Btrfs、容器、Firecracker VM 及外部效果插件等能力，不预先绑定某种固定形态（例如 VM 已提供完整文件隔离时无需叠加 Overlay）。

在满足正确性与非干扰约束的前提下，状态应优先以低成本方式（共享、写时复制、按需创建）承载；若当前配置无法提供某项保证，必须通过 [runtime proxy 契约](runtime-adapter-contract.md) 如实声明，由 control plane 拒绝不兼容策略或执行明确降级，绝不将未隔离状态声称为已隔离。当前原型接入边界与协商进度见 [runtime proxy 接入指南](../development/runtime-adapter.md)。

## 边界与不变量

- **状态主权**：Runtime 管理环境、资源与效果执行状态；Tree 与全局裁决归 control plane，Session 内部管理归 Instrumentation，三者不互相冒充完成。
- **诚实汇报**：能力自报与接口解析不等于环境保证已验证；未完成清理或部分写回失败必须如实报告剩余状态与原因。

## 相关文档

- [架构](../architecture.md)：三侧责任边界与全局控制闭环
- [runtime proxy 契约设计](runtime-adapter-contract.md)：线上操作、身份与隔离声明契约
- [效果管理设计](effect-management.md)：状态域分类与外部效果处理纪律
- [Instrumentation 设计](agent-integration.md)：Session 宿外宿主与独立执行连接
- [Branch 语义设计](branch-semantics.md)：Accept、Discard 与状态可见性语义
