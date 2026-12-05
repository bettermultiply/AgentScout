# runtime proxy 接入指南

本文面向 Runtime 接入作者，说明能力声明、环境操作实现、Registry 验证与当前原型代码边界；正式线上契约见 [runtime proxy 契约设计](../design/runtime-adapter-contract.md)，整体目标语义见 [Runtime 设计](../design/runtime.md)。

## 1. 接入边界与能力声明

### 当前接入范围

`BackendRegistry` 读取启动配置 JSON 登记可用 Backend 实现与入口，`BaseRuntime` 按登记项与路由策略管理实例、Environment 关联及生命周期，支持内置文件系统/Firecracker/NLE 与[独立可执行程序](executable-backend.md)。控制握手目前提供能力与 backend 身份供 Policy Engine 核对 `requires`；跨节点发现、热加载、Registry 主动环境验证与通用通信认证仍待实现。

### 能力声明（`AdapterDeclaration`）与可选强化语义

- **实事求是声明**：声明必须反映当前实例和配置的实际能力，不填写理论上限，也不填写由 Registry 独立生成的 `validation_status` / `validation_evidence`。
- **7 类环境内容隔离属性**：针对 `process`、`workspace`、`memory`、`I/O`、`network`、`resource` 与 `environment-local control surface`，均需明确 `visibility`、`modification`、`interference`（`none`/`scoped`/`full`）、`lifetime`（`preserved`/`reset`）、`cleanup`（`none`/`residual`）与结构化的 `scope` / `limitations`（不支持的条目显式标为 `not_applicable`）。
- **可选强化语义**：如 sibling 绝对不可见、操作前自动拦截、完整进程树 checkpoint/fork、内存强隔离、loser 批量秒杀与 winner 环境提升，均属具体 Backend 可选提供的能力；若 Policy 要求而后端缺失，控制面拒绝执行或明确降级。

## 2. 环境操作与偏差处置

实现六项固定操作与可选 `branch_environment` / `mark_environment` 时须遵守以下完成语义：
- **状态门槛**：环境内操作（`environment_operation` / `invoke_tool`）仅接受 `Available`；`branch` 接受 `Available` 或 `Suspended`；`suspend` 接受 `Available`；`resume` 接受 `Suspended`；`cleanup` 先停止环境内受管操作与进程再回收资源，失败须保留残留信息以供重试。
- **诚实收敛**：多 Backend 组合操作须暴露中间部分失败与回滚情况，禁止以命令发出、本地缓存更新或 `metadata` 修改冒充完成。
- **运行期偏差降级**：runtime proxy 配置运行期不可变；发现实际行为弱于声明时，Registry 收缩 `CapabilityView` 至仍成立的范围，control plane 停止并清理受影响投机分支。

## 3. 当前原型实现与操作限制

### 文件系统与进程宿主（`BaseRuntime` + `FilesystemBackend`）

- **宿外 Agent 宿主**：Pi 与 Instrumentation 在可信宿主单进程运行，由 `agent supervisor` 管理；`src/runtime/process/` 提供 bubblewrap 启动、进程组、`--json-status-fd`、cgroup v2 冻结/解冻/kill（不可用时回退进程组信号，尚不覆盖逃逸进程组的后代）与内层 namespace 句柄。
- **文件隔离数据面**：支持 overlay（按挂载点 Chain/Flatten 自适应）与 btrfs 增量/快照副本、`mark_environment`、live mount accept（通过 `openat2` 安全重放），实现与性能详见 [文件系统 Backend 当前实现状态](../fs-backend/current-state.md)。

### Firecracker 实现（`ascout-runtime-adapter` + `ascout-guest-agent`）

- **配置与执行**：主机通过 `--config <path>` 读取 `control_address`、`adapter_instance`、`firecracker_path`、`kernel_path`、`rootfs_path`、`guest_access_path` 与 `state_directory`。启动时复制 rootfs 副本并注入 `ascout-guest-agent`，执行通道固定走 vsock（SSH 仅用于诊断）。
- **网络与分支**：建立环境时经免密 sudo 创建独立 netns、网桥、TAP、veth 与双层 NAT；`branch` 短暂暂停父 VM 创建全量 snapshot 与独立磁盘/网络副本。完整测试见 `tests/firecracker_e2e.rs`（需 KVM、免密 `ip`/`iptables` 与 `--test-threads=1`）。

### 通用环境操作与双向二进制帧限制

- **操作集与 cwd**：支持 `resolve_path`、`stat_path`、`read_file`、`list_directory`、`write_file`、`replace_text`、`delete_file`、`move_file`、`exec` 与 backend 声明工具。相对路径与默认 cwd 按目标环境解释（FS 使用映射 `/app` 等，VM 默认 `/root`），`bound_cwd` 由环境绑定决定。`replace_text` 默认只接受唯一匹配，验证所有替换后原子发布。同环境受管修改按规范路径加锁，写入、编辑和删除支持版本守卫，移动同时锁住源和目标并返回源删除状态。硬链接、`exec` 内的写入和外部符号链接替换可以绕过这些锁。
- **协议帧与资源边界**：首行 JSON 上限 1 MiB，后接大端 4 字节分帧二进制流（每帧 ≤ 64 KiB，零帧结束）。`read_file` 行模式上限 32 MiB（Pi 默认 2000 行 / 50 KiB），支持标准图片签名自动回退为二进制；输出事件写入每操作匿名重放文件与 tmpfs/磁盘暂存（无固定单文件体积上限或按 Branch 磁盘配额）。
- **取消与终态**：单操作取消尽力终止操作进程组，终态包括 `succeeded`、`failed`、`cancelled`、`timed_out`，细分错误包括 `invalid_input`、`not_found`、`not_directory`、`not_regular_file`、`already_exists`、`permission_denied`、`timed_out`、`io_error` 和 `backend_error`。回归见 `tests/runtime_relative_endpoint.rs`、`tests/pi-filesystem-tools.mjs` 与 `tests/pi-asc-proxy.mjs`。

## 4. 外部效果能力差距

Runtime 握手声明 `effect_protection`，并提供 `bind_effect_rules`。文件系统后端只有在内核拦截加载成功后才支持 `fs_intercept`；全局握手保守核验可能的执行路由，`BaseRuntime::fs_intercept_for` 可核验环境实际文件工具和 `exec` 路由的参与者。网络实时拦截和效果模拟仍未接入。缺少相应能力时，由 `EffectGate` 门控受限调用。[效果管理设计](../design/effect-management.md)

### 执行期文件拦截

- `action_id` 对应逻辑操作，以现有 `operation_id` 执行取消和 `Confirm`。`attempt_id` 标记输出和终态；首次写事件携带命令登记时所属的环境、分支和双 ID，控制面按环境和尝试去重，在观测记录中可见。首次写表示获准修改，不证明文件变化成功或持久化，且独立于 `action_writes`。
- `exec` 单次请求最多接受 32 MiB 二进制 `stdin`。已交付输出保留至 `Confirm`。`effect_blocked` 中加入双 ID 和原有的 `rule_epoch`、`domain`、`path`、`match_kind`、`retryable`；阻断尝试不交付输出。普通 `policy_deny` 保留退出状态和输出，并在工具结果中注明受限域和路径。
- `effect.fs_retry` 接受 `max_retries` 和 `timeout_ms`。可在全局 Policy 配置，也可由分支的规则覆盖。省略配置或把 `max_retries` 设为 `0` 时，阻断作为工具失败结束。`timeout_ms` 从逻辑操作首次提交起计，包含等待晋升的时间，也受原 `exec` 超时约束。
- 清理后的 `effect_blocked` 可由 Instrumentation 上报并挂起工具调用。全量晋升完成规则绑定后，控制面在同一轮事件处理内检查动作和预算，按接收位置规则复演报告的路径或域全局上界。`Allow` 登记新的 `attempt_id`，`Block` 继续等待，`Deny` 返回策略拒绝。取消或淘汰结束等待并作废逻辑动作。
- 挂起期间暂缓 `Confirm`。运行时保留初次尝试的匿名二进制 `stdin` 暂存文件，接收位置更换环境时也沿用该文件内容。holder 为每次尝试独立打开只读描述符，从偏移 0 读取。逻辑动作终结时 `Confirm` 释放资源。
- 特权 BPF 真机上的完整晋升重跑路径仍待验证。Policy 对首次写事件的直接消费仍待接入。[执行期规格](../fs-backend/fs-intercept.md)

## 相关文档

- [runtime proxy 契约设计](../design/runtime-adapter-contract.md)：正式接入契约
- [Runtime 设计](../design/runtime.md#runtime-的组件职责)：Registry 与 Runtime 组件职责
- [Runtime 生命周期协议](runtime-lifecycle.md)：多 Backend 组合、状态聚合与 accept 协议
- [接入独立可执行的 backend](executable-backend.md)：独立进程接口规范
