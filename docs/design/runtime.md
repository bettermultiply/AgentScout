# Runtime 设计

Runtime 是 AScout 承载 Agent 一步动作（模型推理或工具调用）的受约束执行系统。它不仅运行命令，还为动作提供隔离环境、状态派生、进程资源边界、外部效果协调与结果物化能力，使投机活动不污染权威主线或真实世界。

默认 Runtime 面向可信 workload，优先高效 sibling isolation；对抗性 containment 由部署方选用 hardened Runtime 提供，不改变上层生命周期语义。

## 部署与配置

目标支持本机托管拉起、本机常驻及远程服务。Runtime 监听，control plane 主动连接；同一服务可以并发处理多个 `ControlSession`，各会话独立管理环境、Agent 与清理生命周期。

节点主配置为 `~/.config/ascout/runtime.toml`，可用 `--config` 指定。同级 `backends.d/*.toml` 和 `service-adapters.d/*.toml` 分别登记 Backend 和 EEC Service Adapter，各自按文件名字典序加载；同类 ID 重复时拒绝启动。未显式指定配置且默认主文件与 Backend 登记均缺失时，使用内置 `filesystem`。

内置 `filesystem` 由特权 Runtime 管理。部署时用 `sudo` 从 control plane 所属账号启动 Adapter，并显式监听 `unix://` 端点。Control plane 与 Agent 宿主使用该账号运行。Runtime 按 Unix 对端身份接入会话，在 holder 完成挂载后切换到调用者 UID/GID，清除补充组并设置 `no_new_privs`。普通命令沿用 holder 的身份与宿主文件权限。

若 `state_directory` 本身是 root 拥有的独立可写 Btrfs 挂载点，Runtime 直接在其中管理子卷，并独占该目录直至退出。部署时可在工作区所在 Btrfs 文件系统上为状态目录单独挂载一个子卷；独立挂载让 Runtime 能把状态目录排除在宿主 OverlayFS 挂载之外。其他配置沿用 `discard=async` 的稀疏 Btrfs loop 镜像。退出时先停止 holder 和回收线程，仅卸载和分离 Runtime 自行创建的挂载和 loop 设备。状态目录和（若有）镜像在环境内部由只读空挂载覆盖。Runtime 按宿主挂载拓扑，在根及各可写数据文件系统的相同路径挂载 OverlayFS，并启用目录重定向。工作区位于所属文件系统的 overlay 内，同一挂载中的目录重命名和链接沿用内核语义。只读宿主挂载保持只读。`/dev`、`/dev/shm`、`/dev/pts` 提供独立设备环境，`/proc` 使用隔离 PID 命名空间，`/sys` 绑定宿主挂载，沿用宿主挂载属性和调用者权限。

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

- **环境接受**：状态移交时，`BaseRuntime` 关闭来源和目标的准入并排空在飞动作，再按能力执行合并或接替。合并前暂停目标父环境并等待来源候选环境余下的写者收敛。仅通知的 Part 接受只协调目标。Full 合并后使用目标父环境或由来源候选环境直接接替，源依赖释放后清理；Part 仅移交获准结果所需状态。
- **物化触发与规则**：Task 正常完成（等待用户输入）、被取消（`Ctrl-C` / 退出）或失败终止时，须在无存活候选、已淘汰分支资源收敛且任务相关写入完成后执行物化；control plane 必须等待 Runtime 报告物化成功后方能宣告任务成功，物化失败等同操作失败。
- **任务起点**：初始建立和物化后的新代次都等到 `CLOCK_REALTIME_COARSE` 推进，再记录新的 `T0`。在发布前，Runtime 读取 Authority 覆盖层中的受影响路径，并把宿主 `ctime >= T0` 视为并发变更。宿主目标缺失时，只有存在指向宿主原路径的 OverlayFS origin 才报删除或移动冲突；同目录其他路径的增删不会构成新建目标的预检冲突。宿主已具有相同的文件内容和类型时可跳过写入。
- **目录重定向**：目录重命名可能引用仍在宿主上的源子树。源目录仍存在时，用户可以覆盖源子树的变更冲突。写回会将宿主当前源目录的内容与沙箱改动合并到目标路径，再移除源路径。源目录缺失或已变为其他类型时，只能跳过或舍弃。通过预检后，源子树再次发生变化会使写回失败。
- **冲突与直接写回**：任何预检冲突都在修改宿主前返回并保留 Authority，等待用户选择覆盖、跳过或舍弃。通过预检后，多个 worker 直接写回宿主。同一 Btrfs 文件系统上的常规文件可与 Authority 底层覆盖层共享数据块（写时复制）；不能安全共享时，包括跨文件系统和目录重定向，仍从只读 Authority 视图复制。提交前重新核对宿主目标及相关目录。新建目标以不覆盖的方式发布；对于无宿主来源的目标，若父目录本身未纳入写回，同目录其他路径的增删不阻止提交，但父目录仍须是同一目录。常规文件的原子替换需要目标文件系统支持 `O_TMPFILE`。宿主保持运行，预检后发生的竞争可导致显式的部分写回失败。

## 可插拔能力与能力协商

Runtime 允许按需组合进程、OverlayFS、Btrfs、容器、Firecracker VM 及外部效果插件等能力，不预先绑定某种固定形态（例如 VM 已提供完整文件隔离时无需叠加 Overlay）。

在满足正确性与非干扰约束的前提下，状态应优先以低成本方式（共享、写时复制、按需创建）承载；若当前配置无法提供某项保证，必须通过 [runtime proxy 契约](runtime-adapter-contract.md) 如实声明，由 control plane 拒绝不兼容策略或执行明确降级，绝不将未隔离状态声称为已隔离。

## 边界与不变量

- **状态主权**：Runtime 管理环境、资源与效果执行状态；Tree 与全局裁决归 control plane，Session 内部管理归 Instrumentation，三者不互相冒充完成。
- **诚实汇报**：能力自报与接口解析不等于环境保证已验证；未完成清理或部分写回失败必须如实报告剩余状态与原因。

## 相关文档

- [架构](../architecture.md)：三侧责任边界与全局控制闭环
- [runtime proxy 契约设计](runtime-adapter-contract.md)：线上操作、身份与隔离声明契约
- [效果管理设计](effect-management.md)：状态域分类与外部效果处理纪律
- [Instrumentation 设计](agent-integration.md)：Session 宿外宿主与独立执行连接
- [Branch 语义设计](branch-semantics.md)：Accept、Discard 与状态可见性语义
