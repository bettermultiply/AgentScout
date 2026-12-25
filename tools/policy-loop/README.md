# Policy iteration loop

本目录实现 [#202 v1.1](https://github.com/bettermultiply/AgentScout/issues/202)。`standards/` 存核验标准与基准题单，`scripts/` 存执行脚本，`knowledge/` 存长期经验、机制缺口和补丁账本，`.state/` 存本 worktree 的索引、进度、报告和缓存，不入 Git。

离线流程需要 Linux、Python 3.10+、PyYAML、`bwrap`、`libseccomp.so.2` 和已编译的 `ascout-control-plane`。从仓库根目录运行：

```sh
loop=tools/policy-loop/scripts/loop.py
python3 "$loop" ingest
python3 "$loop" verify --quick --base-rev HEAD --candidate-rev WORKTREE
python3 "$loop" board
python3 -m unittest discover -s tools/policy-loop/tests -v
```

- `ingest --help` 可覆盖录制目录。索引不复制原始录制。`replay_full` 供默认全库核验；`diagnostic_only` 是截断或旧格式录制，仅在 `verify --include-diagnostic` 时加入。`live_benchmark` 按终态与推理判定，可与前两池重叠，供时间账本使用；`invalid` 不进核验和基准统计。旧索引需重新 `ingest`。
- `verify --quick` 只取矩阵每题最新一份完整录制；它和带筛选的核验都不能推进轮次。正式核验用 `verify --round`，退出码 `0` 通过、`1` 红线失败、`2` 核验不完整。基线提交的 `policy check` 与反事实结果缓存于 `.state/cache/verify/`；报告列出耗时与命中情况。回放只比较已录决策点，不会重跑整个任务或调用模型。
- `board` 写 `.state/reviews/`。时间账本按模型、环境、驱动与思考档位分组，旧录制缺环境标签时不算档位 B 通过；可用 `--main-policy-version` 指定上一版 `main` 的录制版本。效率看板同时展示阶段时间、离线工具耗时和真机费用。阶段时间包括等待，正式核验前的开发及快速核验计入提出阶段；旧轮没有计时时显示 `—`。
- 补丁债只按未清偿临时补丁笔数、同模块连续轮次及提 PR 前清偿判断。用 `ledger --for-pr` 检查清偿情况。`status` 和成功的 `status --resume` 同时列出待提交的机制、框架、策略文件，并提示 `knowledge/` 是否有改动。

推进一轮：`init-round --direction ...` 后填逐题预测，运行 `verify --round`；通过后才在外部执行真机。`run_live.py --help` 说明单题真机脚本用法，它需要已运行的 adapter，且会调用模型；只做离线核验时不要执行它。查首遍录制后用 `record-stop continue --reason ... --run-id ...` 记录续跑，最后用相同决定加 `--finish --expected-gain yes|no`；早停用 `record-stop early_stop --expected-gain no` 并提供原因与运行 ID。`ingest` 入库并刷新看板，逐题偏差只对比已测题目；离线通过但实际早停无收益或显著反减速时会提示 `false_negative`。巡检后用 `status --resume`，换周期用 `status --new-cycle`。
