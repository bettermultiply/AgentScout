# 开发决策记录

本文件按主题以“结论 + 为什么”记录已接受的工程架构选择、选型权衡与废弃护栏（薄历史体例）。目标语义以 `docs/design/` 为准；本文件不替代正式设计文档，也不逐条保留历史单次测试日志。

## 1. 控制面、运行模型与协议

### 前台单 run 生命周期与三侧 Gateway
- **结论**：当前入口为前台单 run 进程，Gateway 与 WebUI 均由控制面统一启停，三侧通信归入 `src/control_plane/gateway/`。
- **为什么**：集中管理关闭顺序与信号收敛，避免独立部署多套网关进程或由 UI 持有第二份树状态；保留未来多 run 扩展接口边界。

### 控制状态归 `SpeculativeTree` 与消息驱动
- **结论**：全部运行期投机状态集中保存在 `SpeculativeTree`，`SpeculationCoordinator` 仅负责编排求值与外部操作，按事件与到期时间顺序处理每棵树。
- **为什么**：消除旧主循环 100ms 轮询开销与两套状态不一致问题；异步操作返回后统一经树版本复核，避免过期结果覆盖新状态。

### 通用 Agent 事实协议与分离释放
- **结论**：以 `ActionStarted` / `ActionFinished` / `SpeculativeAdmissionRequest` 统一表达执行事实与准入边界；`AgentSessionReleased` 与 `BranchReleased` 分离，且与 Runtime 环境清理独立记录。
- **为什么**：防止以“命令发送”或“会话停止”冒充环境已清理或动作已发生，确保 `model_usage` 仅使用源侧真实计时与 `action_id`（无法配对时填 `null`，不伪造也不静默丢弃）。

### 工具投机的裁决栅栏（方案 R2）
- **结论**：Parent 取得真实工具结果后照常接收，仅在尚存待裁决候选时于下一轮模型推理前等待裁决收敛。
- **为什么**：避免 Parent 抢跑下一轮推理导致本可提交的候选在相容检查中被拒，同时避免在不确定等待点多发一次昂贵的权威模型请求。

### 中断、退出与仅续聊已结束会话
- **结论**：移除活动 Tree 暂停保存与恢复路径，`--resume` 仅沿用 run id 打开已正常结束的权威会话并基于当前工作区重建空 Tree 与新根环境；`Ctrl-C` / `SIGINT` 终止当前 task 并等待写入与物化后保留会话留在对话中，`SIGTERM` / `Ctrl-D` 退出进程。
- **为什么**：省去跨组件的活动 Tree/环境序列化与一致性校验负担，保留原生会话续聊体验，同时把“中断本轮工作”与“退出程序”清晰分开。

### Ledger 只追加与归档容错
- **结论**：运行记录统一交由只追加 Ledger，观察事件以 `message: "observation"` 区分并由 `UI Projection` 消费；已退出树分支归档首次失败时安全修复行尾并重试一次，终败则记入系统运行日志报警后释放。
- **为什么**：保障写盘不阻塞并发读取，避免内存缓存冒充落盘成功或未归档分支永久泄漏。

### 异步反馈有界窗口与 `/ascout`
- **结论**：控制与执行连接均采用连续序号 + 有界指纹窗口实现连接内至少一次接收确认与单次终态保护；TUI 固定以 `/ascout` 打开当前树只读观察，`/events` 查看原始事件。
- **为什么**：防止重传引起重复执行或冲突覆写状态，同时保持观察命令不入侵 Agent 提示词空间。

## 2. Agent 接入与执行隔离

### 单一 Pi 宿主 + 每 Branch 独占 namespace-holder + 单工作目录
- **结论**：Pi 在 Branch 隔离环境外以单一宿主进程托管全部会话，文件系统分支使用轻量 `ascout-fs-holder` 持有 mount namespace；整个 run 共用同一个工作目录路径，凭据继续沿用宿主默认配置目录（优先 `PI_CODING_AGENT_DIR` / `models` / `~/.pi/agent`）。
- **为什么**：早期每个 Branch 独立目录导致系统提示中的绝对路径变化，使 LLM 前缀缓存全部失效（实测 87% 花费来自整段重读）；宿外单宿主 + 单工作目录保持提示前缀稳定命中，而将目录隔离下沉给 holder 映射与 overlay。

### 通用 Runtime 操作替代 SDK 复用注入
- **结论**：Product Integration 独立适配参数/schema，一次工具调用经 ASC-Proxy 直连对应环境端点执行完整 `read_file`、`write_file`、`replace_text`、`list_directory`、`exec` 或声明工具，control plane 不代执行。
- **为什么**：避免在 Runtime 内加载 Node/Pi SDK 或逐工具启动沙箱进程，确保路径规范化与写队列发生在目标隔离环境内部。

### 真实结果整理权威历史与原生持久化
- **结论**：运行期分枝使用独立原生 `SessionManager` 持久化（保留 `compaction` 与 `custom`），结束时汇总为单一最终权威 session 文件（保留预测输入节点，将首条后续记录 `parentId` 改接真实结果 ID）；通知文本仅在 Policy 明确构造时非触发追加。
- **为什么**：保证原生格式兼容与恢复能力，同时不要求强行合并旧 Parent 任意上下文或复原失效预测上下文。

### 外部回放工具分离至 `tools/replay`
- **结论**：将系统外模型输出回放逻辑与 TypeScript 实现移出控制面核心，通过普通 `--models` 与 HTTP 接口驱动真实 AScout（废除控制面内置 `--replay` 与运行期录制专用 `requestKey`）。
- **为什么**：保持运行期路径零测试入侵，且让回放能以真实 Runtime 和 Policy 验证系统反应。

## 3. 文件系统与 Backend 选型

### 首选路线 A（挂载命名空间 + 现有 COW）而非路线 B（FUSE）
- **结论**：第一版文件系统隔离采用 Linux 挂载命名空间 + OverlayFS / btrfs COW（路线 A），暂不采用用户态 FUSE 自有存储（路线 B）。
- **为什么**：路线 A 无需修改任意 Agent 或工具即可利用内核页缓存、文件锁与原生路径语义，O(1) 级派生与废弃成本可控；FUSE 须自行实现和验证 `rename`、`mmap`、锁、符号链接等全套 POSIX 语义且存在用户态穿透开销，留待未来需要强粒度记录或无原生 COW 环境时再评估。

### 状态目录不重叠与自适应 Chain / Flatten 布局
- **结论**：状态目录必须位于被隔离挂载点之外（默认重叠即拒绝启动）；每次 fork 按挂载 upper 条目数自动选择布局（`< 256` 走 Flatten，`>= 256` 走 Chain，链深上限 `MAX_LOWER_DEPTH = 96`），btrfs 存储采用 `volume/{upper,work}` 同子卷布局。
- **为什么**：避免 `Overlay directories may not overlap`、跨子卷 `EXDEV` 与超过 bwrap fd 上限；自适应阈值 `256` 兼顾小规模修改避免层数膨胀与大规模下 `O(增量)` accept 性能。

### Authority 增量直接覆盖物化与首版权限位
- **结论**：物化按 Authority 相对基准的增量最终视图直接覆盖宿主受影响路径（首版属性变更仅支持权限位，不破坏未改属性与符号链接），不做宿主三方冲突合并或全量挂载复制；正常完成或中断终止均须等待写入与物化确认。
- **为什么**：运行期不编辑宿主目录是约定前提；增量覆盖避免扫描整个工作区并保证任务结束结果确定落地。

### NLE 共享世界动作边界暂存
- **结论**：外部验证 workload NLE 不允许修改或 `os.fork()` 复制游戏进程，保持单世界引用 + 动作前固定延迟 + 候选调用在效果闸门暂存，仅 `Promote` 后放行。
- **为什么**：防止测试脚手架侵入核心或出现多进程孤儿回放与单世界状态污染。

## 4. Policy Engine、编码规范与 WebUI

### 常驻多线程 Python 求值与内存声明式捷径
- **结论**：`select`、`launch`、`predict.draft`、`match.exact`、`dispose: promote_or_discard` 与 `admit` 初筛等高频路径直接在 Rust / Node 内存中求值；自定义函数复用按 Policy digest 共享的常驻多线程 Python worker 与宿主授权的模型通道（`policy_model_grant`），并由 Tree 托管可继承的 `policy_state` 分支便签。
- **为什么**：消灭逐次冷启动 `bwrap + python3` 的 IPC 延迟，同时将凭证保留在宿外并防止策略持有隐藏全局可变状态。

### 确立 AScout 编码哲学
- **结论**：制定 [AScout 编码哲学](coding-philosophy.md)（性能优先但避免过早优化、深模块、消特例、同构对称、控制面核心纯内存推进、不铺高密度断言），取代照搬完整 TigerStyle / Plan 9。
- **为什么**：匹配原型快速演进与核心正确性需求，靠清晰状态机边界而非高密度防御样板保证可靠性。

### WebUI 几何以 Branch 树为唯一依据与本地构建嵌入
- **结论**：投机树放弃以当前权威居中或按绝对时间线性展开，改为以 `parentBranchId`、调用开始时间对数映射、逐截随机行走及直接构造光滑连接为准（`Promote` 仅改样式不移动既有几何）；调参只保存于同源 `localStorage`；前端产物在本地 `make` 构建后嵌入二进制且不入库。
- **为什么**：保证历史前缀视觉稳定性，避免仓库被压缩静态资源污染，并维持 `make` 单入口构造顺序。

## 5. 历史实现决策归档（`D-0xx-I`）

以下早期决策与废弃护栏浓缩保留，语义以正式设计文档为准：

- **`D-015-I`**：首个真实验证场景采用 Delayed-Choice Coding（废弃 `ascout codex` 与显式 Command+Skill 路线）。
- **`D-016-I`**：默认 Runtime 面向可信 Agent 优先高效隔离，对抗性沙箱由另行选择的 hardened Runtime 提供。
- **`D-017-I` / `D-024-I` / `D-025-I`**：新 Rust 实现不继承旧原型代码；模块组织服从三侧职责与依赖边界（不机械等价于 crate 数量）；项目正式统一命名为 **AScout**。
- **`D-029-I` / `D-030-I` / `D-033-I`**：废除单 Edge 立即启动及固定排序公式，改由 `select` 全局择优、`rebalance` 调度运行分支，并将 Scheduler 吸收进 Speculation Coordinator。
- **`D-031-I` / `D-032-I`**：端用户只操作主对话权威线（候选仅只读观察，不参与用户裁决）；前提被用户输入改变的分支一律剪枝不修复。
- **`D-034-I`**：`spec-exec-abstraction.md` 收敛为研究文献证据，不再承担目标语义定义。
- **`D-035-I` / `D-036-I` / `D-047-I`**：先建控制面最小闭环与问题驱动回归（不预写大批测试）；首版 Policy DSL 暂用 YAML + Python 验证契约（不固化为长期格式）；废除控制面状态放在 Pi 侧的旧原型，由控制面拥有树与状态。
