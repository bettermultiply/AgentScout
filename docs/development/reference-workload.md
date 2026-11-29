# 首要验证 Workload

本文记录 AScout 的主要验证场景（Delayed-Choice Coding、NLE 与合成延迟脚本）、当前可运行范围与验证基线。目标设计语义见 `docs/design/`，接入细节见 [Instrumentation 通用层](agent-access.md)。

## 1. 当前可运行范围与核心机制

- **通用执行前接入**：Pi 作为首个 Product Integration 在可信宿主单进程运行，提供工具执行前 Hook、模型推理前 Hook（`sdk.ts`，不包括 `before_provider_request` 后台预热与 sub-agent 前 Hook）、本地 `admit`/`extent`/`effect` 求值、原生 checkpoint 续跑与 `toolResult` 注入。
- **单工作目录与前缀缓存**：整个 run 共用同一个工作目录路径，文件隔离通过 `FilesystemBackend` 的 `isolated_paths`（如 `/app`）和每 Branch 独占 `ascout-fs-holder` 在独立 mount namespace 中完成，保证 LLM 系统提示恒定命中前缀缓存（早期分 Branch 建目录实测导致 87% 花费花在上下文重读）。
- **四条放行路径与列表匹配**：工具与模型边界均支持 `eager`、`lazy`、`absent`；`match.exact` 在模型投机路径按完整工具调用列表（数量、顺序、名称、参数）比对，工具投机按预测结果比对。`allow_promote: false` 候选可通过 `Yield` / `Salvage` 交付只读观察与验证成果。

## 2. 验证 Workload 与运行入口

### 2.1 Coding Workload（文件系统隔离 + `coding` Policy）

- **配置与入口**：位于 `assets/policy/coding/`（`model_explore` 对主线推理准入探索，`bash_verification` 检查验证命令），配合 `FilesystemBackend` 自动生成运行配置启动：
  ```sh
  ascout --cwd /path/to/repo --policy coding --web
  ```
- **真实模型短任务基线**：已验证纯 FS 正常装配路径下真实模型短任务执行（Authority 读算写回 + 隔离只读候选、天然不匹配 Discard、增量物化与清理）；多步与策略消融研究见 [Policy ablation runs](policy-ablation.md) 与 [测试筛选与复跑](test-discussion.md)。

### 2.2 NLE 游戏验证 Workload（外部共享世界适配）

- **定位**：NLE（NetHack Learning Environment）是外部多步迷雾地图测试载体，不属于 AScout 核心。`examples/nle-runtime-bridge.py` 通过 `NleBackend` 声明 `nle_action`（带可控 `action_delay_seconds` 延迟）与 `nethack_guide` 工具。
- **隔离模型**：NLE 不修改或 `fork()` 游戏进程；多个 Branch 在控制面保持独占 `environment_id`，在 Bridge 内共享单一游戏世界，`Candidate` 工具调用在 `effect` 闸门阻塞直到 `Promote` 才真正作用。环境准备与交互步骤见 [试一次 AScout 投机执行（NLE）](../usage/try-speculation.md) 与 [NLE 任务说明](../../examples/nle-task.md)。
- **地图投影**：WebUI `/map` 读取 `nle_map_action` 公开观测重构权威窗口历史（详见 [NLE Runtime 地图可视化](nle-map.md)）。

### 2.3 本地脚本与伪模型回归场景

- **`examples/random-workload-provider.py` + `pi-tool`**：本地脚本模型搭配真实 `sleep` 命令与随机三选一（`example`/`true`/`false`），用于离线检查双候选竞争、`Promote` 取消旧 Parent 及 `Discard` 回退。
- **`tests/benchmark-task.mjs`**：以本地 scripted SSE provider 驱动完整 `FS + Pi + control plane`，确定性覆盖 `match`、`mismatch`、`authority_first` 与 `fast_failure` 四类场景，并断言物化前宿主机工作区无泄漏写入。

### 2.4 TUI 操作与文字提示

`src/bin/ascout-control-plane/tui.rs` 接入共享 Gateway 连接与 `LedgerReader`：
- `/ascout` 查看当前 Speculative Tree（数字键深入只读 Branch 详情，`Tab` 切换事实视图，`↑/↓` 滚动，`Esc` 返回）；`/events` 查看事件流；`/` 筛选启动时缓存的 Agent 命令清单。
- 当前权威触发 `confirm` / `select` / `input` / `editor` 时接管底部输入栏（候选提示挂起至晋升后展示）；`Ctrl-C` 中断本轮并等待物化后保留会话，`Ctrl-D` 正常退出。

## 3. 已验证基线摘要与已知缺口

| 验证方向 | 已覆盖范围（使用本地伪模型或有限授权实测） | 当前缺口 |
|---|---|---|
| **Control Plane 状态机** | 树事件驱动、Promote 在途模型等待点延续、取消防复活、Ledger 归档重试与断线清理 | 跨进程重启状态恢复、多组件并行取消极端时序组合 |
| **Coding / 工具复用** | 完整 `tool_calls`/`tool_output` 精确匹配、Bash 子命令 `Salvage`/`Yield` 交付、FS 增量物化 | 任意非标准上下文、Tool 专有元数据通用映射、纯 FS 入口进仓长回归 |
| **NLE 闭环** | 真实模型多步移动、墙/空地 `moved`/`blocked` 自然命中与 Discard、Promote 后继续及 `SIGINT`/`SIGTERM` 退出 | 共享游戏世界无法物理回滚已生效的 Parent 动作 |
| **模型投机** | 请求前 Hook 登记 checkpoint、列表中立比较与回退 | 列表语义相似匹配、多模型成本权衡及大规模基准（见 [Discussion 第 40 项](../../Discussion.md)） |
