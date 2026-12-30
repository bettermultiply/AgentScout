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

## 编排、内环 4 步与外环职责

`diagnose` 汇总已索引语料和本地录像，写 `.state/reviews/diagnosis.json`（当前轮目录存在时也写该轮的 `diagnosis.json`）。报告把无损工具投机（单局工具专用 Tool mask、未掩盖工具耗时大头、额外成本，不依赖跨局 baseline）和有损模型/端到端账（相对 baseline 的中位数加速、通过率、花费、样本数 N 与方差提示）分账列出，并附带超时、启动失败、已知环境错误、相关教训与顶层双目标。

`orchestrate` 驱动内环 4 步；顶层双目标与策略可用 CLI 覆盖并全程透传到 Agent、诊断和偏差报告：

```sh
python3 "$loop" diagnose --focus tool --goal "minimize task completion wall time" --priority "reduce tool wait"
python3 "$loop" orchestrate --max-rounds 3 --focus tool --policy coding --remote 193 \
  --goal "minimize task completion wall time" --priority "improve tool masking rate" \
  --model zai/glm-5.4 --spec-model zai/glm-5.3-flash --max-spend 5
python3 "$loop" orchestrate --max-rounds 1 --focus all --dry-run
```

- **内环第 1 步：分析、收益上限论证、复盘上轮落差、修改代码。** 唤醒 planner，输入顶层双目标、5 张看板、自动诊断、补丁债状态、3 层经验库、上一轮 `deviation.json` 与单题分析汇总；planner 输出 `last_round_gap_analysis`、`findings`（`optimizations`/`bugs`/`new_ideas`）、`design`、`gain_upper_bound`（定量数值与计算依据）和 `decision`，落盘本轮 `plan.json` 并同步写入 `proposal.yaml`。planner 返回 `stop` / `need_human` 时输出交接摘要并干净退出；补丁债要求整理时强制 `kind: general_logic`。随后按方案唤醒 implementer 改代码，保留禁嵌套子代理与边界守门。
- **内环第 2 步：分层静态校验。** 顺序为边界守门（默认禁改 `src/`、`instrumentation/`，显式 `--allow-mechanism` 放行）→ Layer 0 本地单测（`policy_lib` + `tools/policy-loop`）→ Layer 1 `verify --quick` → Layer 2 `verify --round`（按 `--policy` 选择策略目录，默认 `coding`）。任意一层失败（`exit 2` 检查不完整除外）都把该层精简报错喂回 implementer 继续修改，受 `max_fix_attempts` 限制；`exit 2` 直接中断交外环。前置失败退出都会恢复 `cursor`。测试命令可用 `POLICY_LOOP_FRAMEWORK_TEST_CMD` / `POLICY_LOOP_POLICY_TEST_CMD` 覆盖。
- **内环第 3 步：逐题真机 + 流水线并行 + 单题分析/打补丁。** 每题前校验剩余预算与 `--max-spend`。每题完成后先过确定性硬熔断（启动/环境错误含本地日志、超时、预算、纯工具无掩盖超费；`--focus tool` 或 `tool_only` 策略按单局工具掩盖口径，其余策略看通过率/端到端）。通过后若 `orchestrator.pipeline_live` 为真（默认），先并发启动下一题，同时分析当前题并写入本轮 `live_analysis.json`，动作可为 `continue` / `patch` / `early_stop`：`continue` 等待已启动的下一题；`early_stop` 安全收回已启动题并记录其 run_id 与费用后止损；`patch`（受 `live_analysis.max_live_patches` 默认 1 限制）先收回已启动题，唤醒 implementer 打补丁并重过第 2 步校验再继续余下题目。分析节点命令由 `orchestrator.agents.analyzer` 或 `POLICY_LOOP_ANALYZER_CMD` 配置，默认无配置时用确定性摘要；`live_analysis.mode` 支持 `every`（默认）、`on_issue`、`deterministic`、`off`。
- **内环第 4 步：入库与收益上限偏差闭环。** 自动 `record-stop` → `ingest` → `board`（5 张看板），并将第 1 步的 `gain_upper_bound` 与实测工具掩盖/省时、端到端耗时、通过率、花费逐项对比，写本轮 `deviation.json` 与 `.state/reviews/deviation.json`，直接作为下一轮第 1 步的输入。停机原因与每轮摘要写 `.state/orchestrator.json`，停下的轮目录写 `orchestration.json`。
- **外环职责。** 外环决定当期重点（`--priority`）与何时换周期/复审标准，观察 5 张看板与偏差趋势，修订内环脚本和 `standards/v1.yaml`，并在内环停机或 `need_human` 时介入；内环只负责按目标、预算和既定标准稳定推进并留下可审计的结构化记录。Agent 命令模板默认 planner 为 `agy --print --output-format json`，implementer 为 `pi --print --mode json`，可用 `POLICY_LOOP_PLANNER_CMD` / `POLICY_LOOP_IMPLEMENTER_CMD` / `POLICY_LOOP_ANALYZER_CMD` 或 `orchestrator.agents` 覆盖。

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

`run-live` 不带 `--smoke-no-model` 会调用模型并产生费用。每题使用独立微虚机；启动前删除其他题目目录和 `meta.json`，检查有残留时中止。Pi 凭据经 SSH 直接进入微虚机的 `/run`，不写入镜像或服务器磁盘。微虚机需要支持 cgroup v2 的 `cgroup.kill`；只有确认模型、控制面及 adapter 已退出，且凭据已清除，才从服务器 `swebench-meta/<instance>/meta.json`（缺失时回退到客户端题库）送入验收数据并在断网环境验分。完整录制写入远端语料；本地输出包括指标、运行事件 `events.jsonl` 和策略决策记录 `policy_evidence/records.jsonl`（默认 `.state/live/`，可用 `--out-dir` 覆盖）。这些记录可能包含完整消息和工具输入输出，不要分享未脱敏文件。验分或收集失败也会尝试销毁微虚机。零模型冒烟测试使用假凭据并执行官方基线检查，确认传输后删除模拟语料。

```sh
python3 tools/policy-loop/scripts/run_serial_baselines.py --remote 193 \
  --models zai/glm-5.4:high --modes native ascout \
  --instances pydata__xarray-4629 astropy__astropy-14995 \
  --repeats 1 --parallel 2 --timeout 900 --seed 1 \
  --out-dir .state/serial-baselines
```

`run_serial_baselines.py --dry-run` writes the same deterministic manifest without starting guests. Native mode uses `/opt/ascout-suit/pi` directly with `--print --mode json`; AScout mode uses the existing control plane and adapter. Both modes isolate tool egress from the external internet: AScout wraps tool processes with `tool-network.sh`, while native mode enforces equivalent outbound blocking via a per-UID kernel firewall (`nobody` restricted to loopback) paired with a root-owned loopback model-gateway reverse proxy pinned to the active provider's `baseUrl`. Native artifacts are `native_pi.log` and `native_pi.jsonl`, and both modes write the comparable metrics fields.


推进一轮：`init-round --direction ...` 后填逐题预测，运行 `verify --round`；通过后才在外部执行真机。`run_live.py --help` 说明单题真机脚本用法，它需要已运行的 adapter，且会调用模型；只做离线核验时不要执行它。查首遍录制后用 `record-stop continue --reason ... --run-id ...` 记录续跑，最后用相同决定加 `--finish --expected-gain yes|no`；早停用 `record-stop early_stop --expected-gain no` 并提供原因与运行 ID。`ingest` 入库并刷新看板，逐题偏差只对比已测题目；离线通过但实际早停无收益或显著反减速时会提示 `false_negative`。巡检后用 `status --resume`，换周期用 `status --new-cycle`。
