# Policy iteration loop

本目录实现 [#202](https://github.com/bettermultiply/AgentScout/issues/202) 的离线起步流程。需要 Linux、Python 3.10+、PyYAML、`bwrap`、`libseccomp.so.2` 和现成的 `ascout-control-plane`。脚本不启动真机，也不调用模型。`standards/` 管硬标准，`knowledge/` 管长期经验和补丁债，`.state/` 保存本 worktree 的本地索引、状态和报告，不入 Git。

从仓库根目录运行：

```sh
loop=tools/policy-loop/scripts/loop.py
python3 "$loop" ingest
python3 "$loop" ledger --for-pr
python3 "$loop" board
python3 "$loop" verify --base-rev HEAD --candidate-rev WORKTREE \
  --ascout-bin /path/to/target/release/ascout-control-plane \
  --instance pydata__xarray-4629 --jobs 2
python3 -m unittest discover -s tools/policy-loop/tests -v
```

- `ingest --help` 可覆盖本地目录。只索引录制文件；序列基线不必有可回放的策略证据。没有策略证据和实验元数据的个人历史只记数量，不纳入核验或基准池。
- `verify` 输出退出码 `0`（通过）、`1`（红线失败）、`2`（证据不足或工具异常）。带筛选的抽样不能过整库闸门。回放比较的是录制决策点上的候选准入及最终处置，不是重新执行整个任务：`candidate_starts` 在离线报告里是立即准入数，延迟准入单列；上下文实耗与回放通知输出分开记录。不同录制格式或未覆盖的路径会返回 `2`，可先检查报告里的样例。
- `board` 生成 `.state/reviews/` 的五份 JSON 和对应 Markdown。时间账本按模型、评测环境、运行驱动和思考档位分池；旧轨迹没有明确环境标签时可查账，不作为档位 B 通过的依据。对齐环境后，用 `board --main-policy-version VERSION` 指定上一版 `main` 的录制策略版本。改前/改后以首次观测到的权威工作区写入结束为界，录制缺失时不推断；命中/候选是事件比，重复处置或复用可使其超过 1。

要推进一轮，先用 `init-round --direction ...` 并填写模板，再用不带筛选的 `verify --round`。通过后，在外部运行真机并检查首遍轨迹：用 `record-stop continue --reason ... --run-id ...` 记录续跑；补跑结束时再加 `--finish --expected-gain yes|no` 及本轮全部运行 ID。早停用 `record-stop early_stop`，同样需要运行 ID、原因和收益判断。最后用 `ingest` 将已录制实际值入库，用 `board` 查偏差与外环信号，再用 `status --resume`（换班后用 `status --new-cycle`）继续。不带 `--round` 的核验与单独生成看板不推进状态。
