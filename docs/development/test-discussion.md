# 测试筛选与复跑

## 筛选标准

- 原型阶段默认不新增测试。遇到可稳定复现、且可能再次发生的故障时，先让回归测试复现，再修复。
- 端到端测试从实际 CLI、协议或工具入口检查调用方可见的结果。确定性模拟用手工事件、替身或故障注入验证状态转换、取消、重试和恢复。
- 删除重复断言和只检查内部字段或布局的用例。仅在保留关键断言和独立故障覆盖时合并启动流程。发布重试与续聊、Pi 通知交付与协议重传、Firecracker 的 SSH 与 vsock 各覆盖不同故障边界。

## 执行约束

普通测试的工作目录由本次运行独占，默认通过或失败均清理临时产物。本机日志无需写入文档。用手工事件或本地伪模型验证，真实模型调用须单独授权。

`tests/` 下的 `pi-history-regressions.mjs`、`pi-notification.mjs`、`pi-session-history.mjs`、`pi-standalone-continuation.mjs` 当前在 `/var/tmp` 创建独立目录，将 `PI_CODING_AGENT_DIR` 指向各自的 `agent` 子目录，禁用 Jiti 磁盘缓存，并在 `finally` 清理。Authority 和续聊夹具保留运行目录作为证据。

## E 组只读接力与 Bash 验证

`coding-specagent` 的首次推理由权威模型执行。权威分支的 `steps_completed` 为 `1` 时，下一次推理前根据最近动作的工具名和参数判断是否启动快模型的只读接力。首轮的所有工具动作都必须可确认为只读。候选晋升后沿用自身轮数，因此同一任务可能再次触发接力。三种端到端场景分别覆盖只读 Bash、Bash 重定向写入和结构化 `write`。

E 组的验证投机从权威发出 Bash 验证请求后开始。`coding` 的改后验证预跑仍由本地假模型端到端覆盖，包括等待在途验证后晋升和结果交付。

对权威已经请求的 Bash 验证，`coding` 和 `coding-specagent` 对源码和测试文件的修改采用相同的验证策略。无未验证修改时只预测通过。有未验证修改时，开启 `adaptive_dual_tool_speculation` 就同时预测通过与失败。候选修改文件后运行验证，只有工具结果支持失败结论时才会把命令和输出作为 `Reference` 交付。若管道掩盖验证命令的退出码，策略需要子命令记录确认失败。

## 多仓库对照跑测准备

第 2 轮保留 Sphinx-8593、Pylint-6528、Pytest-8399 和 SymPy-19040。Django 选用此前未实跑的 Verified 题 Django-15375，覆盖 SQLite 下带默认值的聚合故障。官方测试在基线上复现该故障，95 个原有用例通过。应用官方修复后，新增用例和原有用例均通过。

Pytest-8399 沿用锁定的 `setuptools==70.3.0`。已在按跑测流程生成的干净工作区中断网验证 `pkg_resources` 可导入，原有测试 59 通过、9 跳过。A/B/D/E 按题轮换顺序串行，每个组合一次。仅当同题两趟均通过验收且权威模型输出速率均 ≥22 token/s 时，才以 A 为基准计算加速比。

## 故障实例与复跑入口

| 故障与应保留的检查 | 仓库入口 |
| --- | --- |
| 第 2 轮 Django-15375 的 E 组误晋升了已自行结束的快模型候选，任务随之以空补丁结束。离线回归覆盖已有成功只读结果的候选在 `finished` 时被丢弃，以及在 `extent_reached` 或 `effect_gate` 拦停时仍可晋升。 | `python3 -m unittest tests/policy-info-match.py` |
| 大文件写入曾因命令参数过长报 `E2BIG`。保留大内容读写、隔离视图和有序编辑检查。常驻 holder 允许命令并发，直接 shell 退出后可返回，后台工作归环境管理。 | `node --test tests/pi-filesystem-tools.mjs`，`cargo test --offline --lib namespace_holder_runs_concurrent_commands_in_each_branch_mount_namespace` |
| 物化曾误用工作区 `PATH` 中的 Python。回归检查污染 `PATH` 时仍能发布文件。 | `cargo test --offline --lib materialization_ignores_workspace_python` |
| 覆盖规则顺序、排除优先、最大深度、可选 Python 细筛、缺少模型或 Runtime 能力时拒绝启动，以及 Promote 后的在途等待点。 | `node --test tests/predictor-fact.mjs tests/predictor-fact-e2e.mjs` |
| Django Run 3 中，PyYAML 将未加引号的 `off` 读成 `False`，而验证命令的启动错误被当作测试失败。保留 YAML 配置和布尔回退检查，以及启动错误拒绝和真实断言失败匹配检查。 | `python3 -m unittest tests/policy-info-match.py`，`node --test tests/coding-policy-e2e.mjs` |
| `spx-p2-7` 中，工具结果候选重复执行了会修改工作区的测试命令，并消耗了额外推理。回归保留只读检查，阻止非只读工具和第二次推理。预测工具调用执行真实验证后停在推理前。端到端检查覆盖验证运行中和暂停后的 Promote，以及先空 Yield、再交付验证输出并在物化前清理的路径。 | `python3 -m unittest tests/policy-info-match.py`，`node --test tests/coding-policy-e2e.mjs` |
| `r-1125-083258` 的候选 5 在第三次只读工具完成后被丢弃。Pi 回归用并行工具与 FIFO 固定完成顺序，检查停止候选的输出、跨候选重复内容、权威慢工具完成后的持久化和分叉，以及旧模型或工具在下一轮交付。对原运行复合命令的重放保留第二、第三次读取输出，第三条的尾部 `grep` 失败。第一条混合执行 Python，当前只读识别无法证明整条输出来自只读操作。 | `node --test tests/coding-policy-e2e.mjs`，`python3 -m unittest tests/policy-info-match.py` |
| `r-1125-083258` 的候选 7 在 Sphinx 基线 `939c7bb7` 上改写 `tests/roots/test-ext-autodoc/target/properties.py`，并向 `tests/test_ext_autodoc_autoproperty.py` 追加两项断言。独立临时副本重跑结果为 1 通过、2 失败。`test_class_properties` 第 6 项为空，预期是 `.. py:property:: Foo.class_prop`。`test_class_property` 第 3 项为空，预期是 `:classmethod:`，实际另有 11 项。保留候选命令和断言差异供参考。候选 18 的 `no tests ran` 即便由管道返回成功，也不计入验证。 | `python -m pytest tests/test_ext_autodoc_autoproperty.py -q -vv --tb=short`，`python3 -m unittest tests/policy-info-match.py` |
| `sphinx-doc__sphinx-9461` 的复合读取曾因 `python -V` 和带子目录的花括号路径被当成源码修改。保留三条原命令的分类和 `_mutation()` 检查，以及执行代码、命令替换、写入和展开出选项的反例。 | `python3 -m unittest tests/policy-info-match.py` |
| `dj-s3-3` 与 `spx-s3-4` 中，模型 Chance 弃权后等候 Yield 才放行，Pi 又等待不会到来的 `continue`。即时与延迟放行都在 Chance 已终止或不存在时发送 `speculation_skipped` 并结清投机等待，不影响实际动作结果。回归检查 Pi 收到后续写工具调用、写入物化且任务完成。 | `cargo test --offline --lib abstaining_model_chance_releases_authority_after_yield`，`cargo test --offline --lib held_authority_prediction_failure_or_abstention_releases_tool_and_model_once`，`node --test tests/coding-policy-e2e.mjs` |
| Pylint 第 2 轮 D/E 中，Runtime 接受超过 30 秒，目标恢复后原请求的终态回执已到达。回归检查按原请求 ID 取回迟到回执，以及回执错误时关闭候选分支并完成物化，覆盖 Full 和 Part。 | `cargo test --offline --lib late_acceptance_result_is_recovered_after_resume`，`cargo test --offline --lib acceptance_receipt_error_drains_promoting_candidate_before_materialization` |
| 已结束的 run 曾在继承历史送完前报告 `ready`。回归扣住首条历史消息，检查输入保持关闭，并在首次就绪时核对完整历史。 | `node --test tests/resume-ended.mjs` |
| 纯通知 Part 接受曾被源环境的在途工具命令阻塞。回归检查目标暂停后可以先收到通知结果 ID，并检查 Full、按范围选择及带文件的 Part 仍需要源环境执行准入。 | `cargo test --offline --lib notification_only_part_accepts_while_source_command_is_running` |

## 待核实与覆盖缺口

- Authority 发布失败后的公开状态曾读 Ledger 报 `missing field timestamp_ms` 并断开连接，会话续聊也曾遇到同一错误。回归保留公开 API 断言。
- btrfs snapshot-copy 的 overlay 挂载曾报 `Device or resource busy`，单项复跑通过，稳定性仍待确认。见 [文件系统测试与基准复跑](../fs-backend/current-state.md#测试与基准复跑)。
- 真实 NLE 多步验收已在修复 Promote 等待点后补验通过。纯 Filesystem 的真实短任务覆盖隔离、物化和 Discard，仍缺仓库内持久入口及 Promote 后续跑覆盖。实验统计见 [参考负载](reference-workload.md)。

Django #13195 的投机与串行对照数据仅见于本页。两组各一次真实会话，使用同一 release 二进制，宿主两阶段验收均通过。投机组耗时 71.004 秒，权威物化 239 ms。两次 Promote 分别复用 881 ms 和 923 ms 的候选推理。三次 Discard 中有一次因只读 `/tmp` 无法写入重定向日志，测试未启动。串行组关闭投机准入，耗时 115.332 秒，比投机组长 62.43%。
