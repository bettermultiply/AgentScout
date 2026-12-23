# 设计决策记录

本文件只记录关键设计取舍的“结论 + 为什么”，不重复展开详细规则（目标语义见 `docs/design/` 各正式文档，实现细节以代码为准）。

## 1. Speculative Tree、Branch 与裁决

- **Branch 覆盖完整 Agent 进程树**：只复制主进程会丢失子进程关系与在途子任务，无法表示完整候选世界。
- **Outcome-guided continuation branching**：从共同执行基础按预测结果推进候选，把需同步的步骤结果建模为可验证事件，避免多进程内存跨分支 merge。
- **Single winner & Full / Part 双模式**：单次裁决至多接受一个直接子树，避免不可控的多路状态 merge；Full 接替主延续，Part 仅提交获准成果后丢弃候选，避免把策略锁死在单一接替形态。
- **允许提交包含活跃 descendants 的 subtree，并重新挂载后代**：是否等待后代属于 Policy 而非机制限制；父前提确认后后代在各自隔离环境中继续推进，只需更新控制面树结构与 `AssumptionSet`。
- **Branch 隔离与显式通信**：覆盖型状态采用 latest-visible-write，祖先输入直接 fan-out 到后代（各自独立读位置）；分支本地状态严格隔离，跨分支交互须显式进行，且禁止跨 Speculative Tree 操作。
- **Live-child discard & 前提变更直接剪枝**：真实结果到达或前提变化时立即丢弃依赖失效的分支而不尝试修复，保持信息流与提交正确性；已披露知识不可撤销。
- **树关系与执行活动状态正交，使用短暂原子 barrier**：Speculative Tree 表达所有权与派生关系，不泄漏后端进程调度状态；Branch barrier 与 Resolution barrier 提供一致分叉基线与 single-winner 转换，不把旧原型阻塞固化为语义。
- **未决依赖用 `AssumptionSet` 表达，嵌套投机成本为速率界**：显式追踪未决依赖统一支持级联取消、剪枝与权威隔离；深度与树形属 Policy，系统最多领先固定步数。
- **父分支边界静止结算与全路径必经 `Match`**：父分支在途期间绝不抢跑触发 `match` / `dispose`；一切候选（含 `extent_reached`、`preempted`、`yielded` 收尾）统一在父分支落定于动作边界时先由二值 `match` 审计兼容性与可交付资产上限，再沿 `rule.match >= rule.dispose >= global.dispose` 单调管道及控制面物理冲突裁剪（Single-Winner、WAW/RAW、`target_action_id` 唯一性）收敛，使策略语义协调与底层物理安全彻底正交。

## 2. Policy、Mechanism 与成本

- **底座只固化正确性机制，策略填决策**：Policy 在固定正确性边界内做 best-effort 优化；若机制被迫内置策略规则，说明抽象漏掉了决策维度。
- **待选机会暂存由 AScout 持有，由 `select` / `rebalance` 控制调度**：避免单 Chance 独立决策导致全局竞争不可表达，且不把固定排序固化进 Speculation Coordinator；`authority` 决策槽并入 `launch`。
- **移除四档 Fidelity 硬校验，Speculation Contract 双向协商**：机制负责隔离、假设追踪、效果边界与策略自洽，业务级接受标准由 `launch`/`match`/`dispose`/`effect` 表达，等价性与退化归位离线 shadow/replay 评估；Contract 双向校验消除策略与后端能力脱节。
- **真实效果管理与声明式 Observation surface**：不止步于只读白名单；效果保证限定在声明的观察面与期限内，文件域用全局 `fs_write`，`net_access` 命中多条规则取最严，工具许可不覆盖域约束；不静默伪造返回值，必须模拟时走 `simulate` 并纳入 `AssumptionSet`。
- **单层 orchestration plane，不涉推理引擎内部**：外部 API 模型无法控制 KV cache，聚焦 Agent Boundary 与 Isolation Boundary；shadow/replay 共用同一套外部回放基础设施（`tools/replay`），保持运行期零测试入侵。
- **单 Ledger + 同步预算计数 + 统一三分记账**：预算须在决策前同步检查归 Coordinator，事后成本分类（必花 / 纯浪费 / 部分成本）异步归 Ledger，避免各策略自记账无法横向对比。
- **读取结果按实际输出去重并先更新权威历史**：仅比对命令会重复交付或掩盖不同输出，先更新权威历史才能让后续候选继承完整已见内容。
- **历史切片须复现原决策才纳入正式 Policy 对比**：必须用原运行所用的策略忠实复现当时的决策。证据不足以核实或复现结果不一致的切片仅用于诊断，不计入正式对比，避免把还原误差当成策略差异。

## 3. Runtime 与文件系统隔离

- **自研 Runtime，控制面经 runtime proxy 接入，OS 特权留在 Runtime 侧**：通用沙箱缺少廉价 COW 分叉、批量快删与增量提升；proxy 隔离传输协议与语义，特权不泄漏到控制面或 Agent。
- **Branch 独占 Environment，Runtime 内部组合 Backend instance**。Control plane 审计资源归属，Runtime 分配环境及其隔离边界。
- **原生 Linux 文件系统隔离**。特权 Runtime 使用 loop 挂载的稀疏 btrfs 镜像保存覆盖层，在宿主数据挂载的原路径使用 OverlayFS。执行进程使用调用者身份，让跨目录操作与文件权限遵循宿主 Linux 语义。
- **全盘增量物化**。在任何宿主写入前，用任务起点 `T0` 检查 Authority 改写路径和目录重定向源子树。用户显式选择如何处理冲突。通过预检后，Runtime 直接并行写回，在各目标提交前复查宿主状态。

## 4. Agent 接入与交互边界

- **接入、控制、执行三侧分责；执行端点下发、命令由 Instrumentation 直发**：control plane 不代执行工具，控制消息直接携带 Branch 身份，面向 Agent 的控制面保持最小且不暴露内部标识。
- **单宿主 + 单工作目录 + 每 Branch 独占 namespace-holder**：早期每 Branch 独立路径导致系统提示前缀缓存失效（实测 87% 花费来自重读）；宿外单宿主配合单工作目录稳定命中前缀缓存，隔离下沉给 holder。
- **Agent 业务逻辑不感知被投机；端用户只操作当前权威主线**：候选仅只读观察；暂停期间普通消息先排队，仅 `/continue` 解除暂停；`--resume` 仅续聊已正常结束的权威会话（省去活动树跨组件序列化负担），`Ctrl-C` 中断当前 task 保留会话、`Ctrl-D` 退出。
