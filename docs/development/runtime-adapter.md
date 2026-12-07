# runtime proxy 接入指南

本文面向 Runtime 接入作者，说明能力声明、环境操作实现、Registry 验证与当前原型代码边界；正式线上契约见 [runtime proxy 契约设计](../design/runtime-adapter-contract.md)，整体目标语义见 [Runtime 设计](../design/runtime.md)。

## 节点配置与启动

`ascout-control-plane --runtime-config /path/to/runtime.toml` 选择托管 Runtime 的配置。 Runtime Adapter 默认监听 `127.0.0.1:0`，也可在 Runtime TOML 设置 `listen`。省略时 Adapter 读取 `~/.config/ascout/runtime.toml`；若主文件不存在且没有 Backend 登记，使用内置 `filesystem`。Backend 可在主文件或同级 `backends.d/*.toml` 的 `[[backends]]` 中登记。`service-adapters.d/*.toml` 同理；各自按文件名排序，重复 ID 一律报错。内置参数写在 `[backends.config]`；多个执行 Backend 用 `[policy]` 指定路由。

```toml
allowed_roots = ["/srv/projects"] # 可选；必须是现有绝对目录

[[backends]]
id = "filesystem"
type = "filesystem"

[backends.config]
state_directory = "/var/lib/ascout/fs-state"
```

Runtime Adapter 通过 `--listen <tcp-or-unix-endpoint>` 或主 TOML 的 `listen` 监听连接；`--single-session` 适合控制面托管的短生命周期子进程，Adapter 会先输出 `LISTENING <actual-endpoint>` 再等待连接。控制面托管模式使用 `--runtime-config` 启动本机 Adapter；常驻或远程部署时，Adapter 独立运行，控制面使用 `--runtime-endpoint`、`runtime_endpoint` 或 `ASCOUT_RUNTIME_ENDPOINT` 主动连接。一个进程可同时服务多个 `ControlSession`，每个会话独立拥有 Environment、事件和 Agent Supervisor。

Policy 的 `isolated_paths` 是顶层可选列表，支持字符串和 `{path, target?, publish?}`，`~/` 与 `$HOME` 会在控制面展开。显式 `isolated_paths: []` 只隔离 workspace；部署了 `allowed_roots` 的节点可借此免于请求默认的宿主附加目录。只有 `publish: true` 的挂载会写回宿主。

## 1. 接入边界与能力声明

### 当前接入范围

Runtime 从 TOML 读取启动配置，由 `BackendRegistry` 登记可用 Backend 实现与入口，`BaseRuntime` 按登记项与路由策略管理实例、Environment 关联及生命周期，支持内置文件系统、网络拦截、Firecracker、NLE 与[独立可执行程序](executable-backend.md)。控制握手目前提供能力与 backend 身份供 Policy Engine 核对 `requires`；跨节点发现、热加载、Registry 主动环境验证与通用通信认证仍待实现。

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

- **宿外 Agent 宿主**：Pi 与 Instrumentation 在可信宿主单进程运行，由 `agent supervisor` 管理。`src/runtime/process/` 管理 Runtime 的实例锁、cgroup v2、holder 准入握手和 bpffs 恢复。文件系统执行器通过 holder 启动命令，使用 cgroup v2 冻结和终止进程。缺少 cgroup 时可用进程组信号，不覆盖脱离进程组的后代。
- **文件隔离数据面**：支持 overlay（按挂载点 Chain/Flatten 自适应）与 btrfs 增量/快照副本、`mark_environment`、live mount accept（通过 `openat2` 安全重放），实现与性能详见 [文件系统 Backend 当前实现状态](../fs-backend/current-state.md)。

### Firecracker 实现（`ascout-runtime-adapter` + `ascout-guest-agent`）

- **配置与执行**：在 `[[backends]]` 登记 `type = "firecracker"`，将 `firecracker_path`、`kernel_path`、`rootfs_path`、`guest_access_path` 与 `state_directory` 写到对应的 `[backends.config]`。启动时复制 rootfs 副本并注入 `ascout-guest-agent`，执行通道固定走 vsock（SSH 仅用于诊断）。
- **网络与分支**：建立环境时经免密 sudo 创建独立 netns、网桥、TAP、veth 与双层 NAT；`branch` 短暂暂停父 VM 创建全量 snapshot 与独立磁盘/网络副本。完整测试见 `tests/firecracker_e2e.rs`（需 KVM、免密 `ip`/`iptables` 与 `--test-threads=1`）。

### 通用环境操作与双向二进制帧限制

- **操作集与 cwd**：支持 `resolve_path`、`stat_path`、`read_file`、`list_directory`、`write_file`、`replace_text`、`delete_file`、`move_file`、`exec` 与 backend 声明工具。相对路径与默认 cwd 按目标环境解释（FS 使用映射 `/app` 等，VM 默认 `/root`），`bound_cwd` 由环境绑定决定。`replace_text` 默认只接受唯一匹配，验证所有替换后原子发布。同环境受管修改按规范路径加锁，写入、编辑和删除支持版本守卫，移动同时锁住源和目标并返回源删除状态。硬链接、`exec` 内的写入和外部符号链接替换可以绕过这些锁。
- **协议帧与资源边界**：首行 JSON 上限 1 MiB，后接大端 4 字节分帧二进制流（每帧 ≤ 64 KiB，零帧结束）。`read_file` 行模式上限 32 MiB（Pi 默认 2000 行 / 50 KiB），支持标准图片签名自动回退为二进制；输出事件写入每操作匿名重放文件与 tmpfs/磁盘暂存（无固定单文件体积上限或按 Branch 磁盘配额）。
- **取消与终态**：单操作取消尽力终止操作进程组，终态包括 `succeeded`、`failed`、`cancelled`、`timed_out`，细分错误包括 `invalid_input`、`not_found`、`not_directory`、`not_regular_file`、`already_exists`、`permission_denied`、`timed_out`、`io_error` 和 `backend_error`。回归见 `tests/runtime_relative_endpoint.rs`、`tests/pi-filesystem-tools.mjs` 与 `tests/pi-asc-proxy.mjs`。

## 4. 外部效果能力差距

Runtime 握手声明 `effect_protection`，并提供 `bind_effect_rules`。全局握手保守核验所有可达执行路由的文件和网络拦截能力。执行期网络拦截覆盖接入 cgroup 准入的 holder `exec`。注册 Service Adapter 后，Runtime 声明 `eec: true`；网络拦截仍需要独立的 `net_intercept` 能力。[效果管理设计](../design/effect-management.md)

### Service Adapter 配置

使用主配置的 `[[service_adapters]]`，或放在同级 `service-adapters.d/10-orders.toml`：

```toml
[[service_adapters]]
id = "orders"
command = "python3"
args = ["/opt/ascout/orders.py"]
timeout_ms = 1000
```

每个进程使用标准输入和输出交换一行一个 JSON-RPC 2.0 请求及响应。Linux 进程以清空的环境（仅设置 `PATH`）启动，禁止创建 socket。配置的程序仍须是可信本地代码，不得读入或保存真实凭证。工具实参直接传给模拟器，不应包含凭证；使用宿主工具的认证配置。HTTP 常见认证头仅保存在 Runtime 内，不发给模拟器。

| 方法 | `params` | `result` |
|---|---|---|
| `describe` | `{}` | `{tools: [...], network: [{domain, method, path, read_only?}]}` |
| `fork` | `{parent_state, child_state}`，根环境的 `parent_state` 为 `null` | `null` |
| `simulate` | `{state, op_id, invocation}` | 工具结果，或 HTTP `{status, headers, body}` |
| `commit` | `{state}` | `{commit_ops: [...]}`，仅列出须真实执行的请求 |
| `discard` | `{state}` | `null` |

HTTP 路径规则匹配不含查询串的路径；请求仍保留查询串。HTTP 头是键值对数组；请求头的值及响应体用字节数组表示，响应头的值为字符串。只有声明 `read_only` 的 `GET`/`HEAD` 可以复用未变更状态上的相同模拟结果。超时、进程退出或无效响应使模拟失败，不自动重启 Adapter，不重试真实请求。

### 执行期文件拦截

- `operation_id` 标识执行、取消和 `Confirm`。首次写事件附所属环境、分支和动作 ID，控制面按环境和动作去重。可选的 `action_writes` 记录已写文件路径，采用沙箱内规范化绝对路径。
- `exec` 接受最多 32 MiB 的二进制 `stdin`，使用只读描述符。命令输出全量缓冲。Runtime Proxy 保留终态至 `Confirm`。
- `effect_write_held` 携带 `domain` 和 `rule_epoch`。Instrumentation 暂存已经完成的工具结果并上报暂停。控制面确认全量晋升后通知 Instrumentation 直接交付，取消或淘汰时丢弃。
- `policy_deny` 表示文件策略拒绝。Runtime Proxy 返回 `permission_denied`，说明命令因禁止写盘而被终止。区外拒写可附 `filesystem_boundary` 诊断，命令仍可自行处理失败。[执行期规格](../fs-backend/fs-intercept.md)

### 执行期网络拦截

- `NetworkBackend` 与文件系统执行器共享 cgroup 所有权。代理以四元组关联原始目标与受管进程，并按环境规则执行 TCP 观测、放行、模拟或拒绝。
- `NetworkBackend` 声明支持 `branch_environment`。当文件系统后端也支持环境分支时，两个后端组合后的 Runtime 握手会声明该能力。
- 网络挂起或拒绝终态由 Runtime 记录。ASC-Proxy 按动作及执行代次等待 Policy 交付裁决。`action_net_accesses` 是可选 Policy 指标。详见[执行期网络拦截与观测](../net-backend/net-intercept.md)。

## 相关文档

- [runtime proxy 契约设计](../design/runtime-adapter-contract.md)：正式接入契约
- [Runtime 设计](../design/runtime.md#runtime-的组件职责)：Registry 与 Runtime 组件职责
- [Runtime 生命周期协议](runtime-lifecycle.md)：多 Backend 组合、状态聚合与 accept 协议
- [接入独立可执行的 backend](executable-backend.md)：独立进程接口规范
