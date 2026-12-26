# Policy iteration loop

本目录实现 [#202 v1.2](https://github.com/bettermultiply/AgentScout/issues/202)。`standards/` 存核验标准与基准题单，`scripts/` 存执行脚本，`knowledge/` 存长期经验、机制缺口和补丁账本，`.state/` 存本 worktree 的索引、进度、报告和缓存，不入 Git。

离线流程需要 Linux、Python 3.10+、PyYAML、`bwrap`、`libseccomp.so.2` 和已编译的 `ascout-control-plane`。从仓库根目录运行：

```sh
loop=tools/policy-loop/scripts/loop.py
python3 "$loop" ingest
python3 "$loop" verify --quick --base-rev HEAD --candidate-rev WORKTREE
python3 "$loop" board
python3 -m unittest discover -s tools/policy-loop/tests -v
```

- `ingest --help` 可覆盖录制目录。索引不复制原始录制。`replay_full` 供默认全库核验；`diagnostic_only` 是截断或旧格式录制，仅在 `verify --include-diagnostic` 时加入。`live_benchmark` 按终态与推理判定，可与前两池重叠，供时间账本使用；`invalid` 不进核验和基准统计。旧索引需重新 `ingest`，才能显示新增的时间指标。
- `verify --quick` 只取矩阵每题最新一份完整录制；它和带筛选的核验都不能推进轮次。正式核验用 `verify --round`，退出码 `0` 通过、`1` 新增错误超限、`2` 核验不完整。通知总量、单批通知长度和候选启动数超限只记入 `advisories`，不阻塞推进。反事实报告同时列出错过窗口的验证次数和估计节省时间；错过窗口不计收益。基线提交的 `policy check` 与反事实结果缓存于 `.state/cache/verify/`；报告列出耗时与命中情况。回放只比较已录决策点，不会重跑整个任务或调用模型。
- `board` 写 `.state/reviews/`。`01-time.md` 保留 `Tool s`（主分支工具等待），并列出 `Tool mask`（先按运行计算，再取均值：分子是工具节省时间加上晋升前已执行的模型推理时间，分母是主分支工具等待时间加上工具节省时间；分母为零时不计）和 `Est saved s`（工具与模型节省时间减去关键路径策略开销，允许为负）。时间账本按模型、环境、驱动与思考档位分组，旧录制缺环境标签时不算档位 B 通过；可用 `--main-policy-version` 指定上一版 `main` 的录制版本。效率看板分列入库费用和中止／作废运行的沉没费用，并展示总实花及剩余预算。用 `record-aborted-spend RUN_ID COST` 记录不计入轮次的已知费用，再运行 `board` 刷新；同一运行不会重复扣费。阶段时间包括等待，正式核验前的开发及快速核验计入提出阶段；旧轮没有计时时显示 `—`。
- 补丁债只按未清偿临时补丁笔数、同模块连续轮次及提 PR 前清偿判断。用 `ledger --for-pr` 检查清偿情况。`status` 和成功的 `status --resume` 同时列出待提交的机制、框架、策略文件，并提示 `knowledge/` 是否有改动。

## 在服务器 193 上运行

先确认 `overstand remote show` 中有 `193`，且 `overstand remote doctor -H 193 --template ascout` 通过。从当前 worktree 的仓库根目录运行：

```sh
loop=tools/policy-loop/scripts/loop.py
python3 "$loop" remote-build --remote 193
python3 "$loop" verify --remote 193 --base-rev HEAD --candidate-rev WORKTREE --jobs 32
python3 "$loop" ingest --remote 193
python3 "$loop" board
python3 "$loop" run-live --remote 193 --smoke-no-model \
  pydata__xarray-4629 astropy__astropy-14995 --parallel 2
```

构建按源码内容复用服务器上的二进制。远端核验离线运行，直接读取只读挂载的服务器语料，仅上传两版策略及核验文件；报告仍写回本地 `.state/`，支持 `--quick` 和 `--round`。远端 `ingest` 只取回索引，不复制录制。

`run-live` 不带 `--smoke-no-model` 会调用模型并产生费用。每题使用独立微虚机；启动前删除其他题目目录和 `meta.json`，检查有残留时中止。Pi 凭据经 SSH 直接进入微虚机的 `/run`，不写入镜像或服务器磁盘。微虚机需要支持 cgroup v2 的 `cgroup.kill`；只有确认模型、控制面及 adapter 已退出，且凭据已清除，才从服务器 `swebench-meta/<instance>/meta.json`（缺失时回退到客户端题库）送入验收数据并在断网环境验分。正式录制写入远端语料；轻量结果写入本地 `.state/live/`，可用 `--out-dir` 覆盖。验分或收集失败也会尝试销毁微虚机。零模型冒烟测试使用假凭据并执行官方基线检查，确认传输后删除模拟语料。

正式录制时，工具命令只能访问同一评测环境内的回环地址（如 `127.0.0.1`），外网连接会立即失败。Pi 和控制面仍使用微虚机的网络访问模型网关。微虚机需要提供 `unshare` 和 `ip` 来建立工具命令的网络隔离。

推进一轮：`init-round --direction ...` 后填逐题预测，运行 `verify --round`；通过后才在外部执行真机。`run_live.py --help` 说明单题真机脚本用法，它需要已运行的 adapter，且会调用模型；只做离线核验时不要执行它。查首遍录制后用 `record-stop continue --reason ... --run-id ...` 记录续跑，最后用相同决定加 `--finish --expected-gain yes|no`；早停用 `record-stop early_stop --expected-gain no` 并提供原因与运行 ID。`ingest` 入库并刷新看板，逐题偏差只对比已测题目；离线通过但实际早停无收益或显著反减速时会提示 `false_negative`。巡检后用 `status --resume`，换周期用 `status --new-cycle`。
