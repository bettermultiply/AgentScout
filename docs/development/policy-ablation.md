# Coding policy ablation runs

本文记录 `assets/policy/coding/policy.yaml` 的消融开关、成对对照实验方法、遥测统计口径与已观测到的阶段边界。

## 1. 消融开关与运行方式

所有开关均在 `policy.yaml` 配置（全部设为 `false` 时退化为历史基线策略）：
- `model_explore`：通过 `admit.include`（`max_depth: 1`）准入权威模型推理。
- `candidate_thinking` / `extent.max_steps`：分别独立配置候选思考档位与完成轮次硬上限。
- `partial_accept_salvage` / `partial_accept_discard`：控制独立验证结果的 `Salvage` 及其后的 `Discard`。
- `partial_accept_unverified_workspace`：配合 `require_authority_review` 与 `partial_accept_salvage`，允许已改动工作区但缺少有效验证证据的候选仅移交工作区 `Salvage + Discard` 通知（不开放直接 `Promote`）。
- `skip_authority_after_independent_verification`：对已识别且成功完成的非外部工作区验证命令，令 `launch` 返回 `false` 跳过冗余权威调用。

**成对实验规范**：每个对比组复制至独立临时目录修改参数并通过 `--policy "$root/policy.yaml"` 启动，固定任务、seed、fake-model/模型与顺序交替运行多轮；本地离线验证入口为 `python3 -m py_compile assets/policy/coding/decisions.py`、`cargo check`、`node --test tests/coding-policy-e2e.mjs` 与 `tests/policy-ablation-fixture.mjs`。

## 2. 遥测统计与当前实验边界

- **测量指标**：依据事件日志与 OpenTelemetry spans 统计中位数与 P25/P75（总耗时、模型耗时、等待耗时、取消数、`ascout.authority.skipped` 跳过数、token 与费用），将夹具失败或日志不完整样本单独剔除统计。候选/权威等待时长当前需从原始时间戳衍生，尚无专用聚合字段。
- **阶段边界与 `guided-explore` 默认策略**：
  - 早期 Django（sessions 16–18）与 Sphinx（session 20）实测冻结策略并未获得稳定加速或任务通过（Sphinx 相比串行基线耗时与成本均升高）。
  - 针对 `sphinx-doc__sphinx-9461` 演进出的 `guided-explore` 默认策略采用 `deepseek/deepseek-flash`（`thinking: low`）进行只读探索、改后测试与基线验证，单条通知上限 12,000 字符、批次上限 24,000 字符（初始实验初步显现加速与减费趋势，但样本极小且仍受超时与异常边界影响，见 [测试筛选与复跑](test-discussion.md)）。
