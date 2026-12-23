# AScout 配对评估

需要 Node 26。运行工具不需要安装依赖；开发检查用 `npm ci --prefix tools/eval`，然后运行 `npm run check --prefix tools/eval` 和 `npm test --prefix tools/eval`。测试只用本地假 HTTP 服务、手工事件和离线命令。

## 对账

```sh
node tools/eval/reconcile.ts RUN_DIR [OTHER_RUN_DIR ...] --json
```

工具只读运行事件及其引用的原生会话。旧记录若没有可关联的命令、原生条目或请求证据，则对应链路不可核实；会话中出现通知不代表已经随请求发送。请求里的字符数是可核实的上下文体量，不是估算 token 数；未记录的上下文 token 单列。也不要把没有显式引用解释成通知无用。

费用以可识别调用为单位。费用缺失时已知小计不是总额；如果驱动根本未记录某次调用，工具也无法补记它。Settlement 的 `measured` 与 `estimated` 单列，仅用于诊断。

## 纯通知单步实验

用 `ASCOUT_CAPTURE_MODEL_REQUESTS=1` 启动 Pi 驱动的 AScout，才会在 `events.jsonl` 记录模型调用点的冻结上下文和可识别通知来源。**日志会包含完整消息及工具输入输出；只在受控目录开启，不要上传或分享未脱敏日志。** 它记录驱动的逻辑请求，不可观测的供应商内部重试不会被当成已验证请求。旧日志及未携带来源标识的消息不能沿用文本猜测替代；含状态资产或不支持无损转换的内容应改用端到端实验。

`cases.json` 是数组，每项选一个 `run_dir`（相对此文件）、`command_id`、`source_action_id`、主线 `branch_id` 和 `request_id`，例如：

```json
[{"run_dir":"./recorded-run","command_id":"command-9-resolve","source_action_id":"asset-1","branch_id":"authority","request_id":"request-4","repeats":4}]
```

```sh
node tools/eval/paired-step.ts cases.json --model mock --endpoint http://127.0.0.1:18080/v1/chat/completions --max-calls 8 --max-cost-usd 0 --seed 17 --json
```

Anthropic 兼容服务使用 `--api anthropic` 和该服务的 messages URL。API 凭据从 `EVAL_MODEL_API_KEY` 读取。远程必须提供 `--allow-live-model`、`--max-calls`、`--max-cost-usd`、`--approval-note`，还必须提供正数 `--reserve-cost-usd`（**供应商对一次请求可保证的费用上界**，不是预期费用；无法得到上界就不要运行）。没有返回费用的请求不会释放预留；服务报告超过约定上界会停止，并披露已经发生的超额。工具不会跟随重定向或执行任何工具调用。单步差异不直接等同于整任务净加速。

## 端到端实验

```sh
node tools/eval/paired-e2e.ts run suite.json --seed 17 --out results.json
node tools/eval/paired-e2e.ts report results.json --seed 17 --bootstrap 10000
```

示例（`./template` 是本地目录；运行命令和验收命令都用 argv 数组）：

```json
{
  "comparison": "formal_vs_candidate",
  "repeats": 2,
  "exclude_interrupted": true,
  "control": {"name":"formal","driver":"mock","mock":{"files":{"answer":"ok"}}},
  "treatment": {"name":"candidate","driver":"mock","mock":{"files":{"answer":"incorrect"}}},
  "tasks": [{"task_id":"t1","family":"fixture","weight":1,"timeout_s":10,
    "workspace":{"template":"./template"},"prompt":"Write the expected answer",
    "verifier":["grep","-qx","ok","answer"]}]
}
```

也可选 `serial_vs_candidate` 或 `ablation`。准备命令 `workspace.prepare` 一次性生成起点，再复制给两臂；验收命令应在套件或工作区之外维护，不要让受测命令修改验收脚本。验收用独立退出码，不读取模型自报结论。`command` 或 `ascout` 接受受信任的离线 argv（显式设 `offline: true`）；从 `ASCOUT_EVAL_PROMPT` 取任务，把运行日志写到 `ASCOUT_EVAL_RUN_DIR`。临时工作区不共享，但这不是隔离不可信命令的安全沙箱。**目前命令驱动没有一个覆盖全部模型请求的硬预算边界，不能启动真实模型实验；加授权参数也不会放行。**

运行结果保留临时目录中的账单证据。保留这些目录才能复算报告；没有账单的运行单列，不视作零。报告并列展示通过率、成功用时、超时惩罚用时与账单，并披露整对排除；`--bootstrap 0` 关闭重抽样。实验没有内置通过门槛。
