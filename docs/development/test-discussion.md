# 测试筛选与复跑

## 1. 筛选标准与执行约束

- **故障驱动原则**：原型阶段默认不预写大量测试；仅针对实际遇到、可稳定复现且可能再现的故障先写红测试复现再修复。
- **独立边界检查**：端到端测试从 CLI、协议或工具入口验证可观察结果；确定性状态转换、重试与并发竞态使用手工事件与本地替身验证。清理只检查内部字段的脆弱断言。
- **隔离运行**：`tests/` 下的 Pi 回归在 `/var/tmp` 创建独立临时 `PI_CODING_AGENT_DIR`（禁用 Jiti 缓存并在结束清理），使用本地伪模型，真实大模型调用须单独授权。

## 2. 关键故障回归与复跑入口

| 覆盖的故障与核心回归语义 | 仓库复跑命令 |
|---|---|
| 规则顺序/排除优先/深度上限、`model_explore` 与 `bash_verification` 只读/修改识别、YAML 布尔陷阱、误晋升已自行结束候选 | `python3 -m unittest tests/policy-info-match.py` |
| `coding` / `coding-specagent` 只读接力、改后预跑、`Yield` 交付、模型弃权后放行 (`speculation_skipped`) | `node --test tests/coding-policy-e2e.mjs` |
| 准入事实预测、Promote 在途等待点延续及多步 E2E | `node --test tests/predictor-fact.mjs tests/predictor-fact-e2e.mjs` |
| 大文件 E2BIG、常驻 holder 并发与权限/符号链接、物化忽略污染 `PATH` | `node --test tests/pi-filesystem-tools.mjs`、`cargo test --offline --lib namespace_holder_runs_concurrent_commands_in_each_branch_mount_namespace`、`cargo test --offline --lib materialization_ignores_workspace_python` |
| 取消放行、迟到回执恢复、接收回执错误安全排空、`Notification` 纯通知 Part 接受 | `cargo test --offline --lib abstaining_model_chance_releases_authority_after_yield`、`cargo test --offline --lib late_acceptance_result_is_recovered_after_resume`、`cargo test --offline --lib notification_only_part_accepts_while_source_command_is_running` |
| 已结束会话续聊历史送达顺序与就绪门控 | `node --test tests/resume-ended.mjs` |

## 3. 已知覆盖缺口

- 纯 Filesystem 入口尚未沉淀为仓库内持久 E2E 回归（已有真实短会话手动验收，仍缺 Promote 后续跑及恢复覆盖）。
- `btrfs` 快照挂载偶发 `Device or resource busy` 需单线程运行核实（见 [文件系统复跑命令](../fs-backend/current-state.md#测试与基准复跑)）。
- 对照测试（如 `Django` / `Sphinx` / `Pytest` 基准对比）须保证环境干净断网与同题双趟验收通过且模型速率达标（≥ 22 token/s）方纳入加速比统计。
