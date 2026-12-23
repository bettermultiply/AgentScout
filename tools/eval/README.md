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
node tools/eval/paired-step.ts cases.json --mock --model mock --max-calls 8 --seed 17 --json
```

Anthropic 兼容服务使用 `--api anthropic` 和该服务的 messages URL。API 凭据从 `EVAL_MODEL_API_KEY` 读取。`--mock` 不发网络请求。任何 `--endpoint` HTTP 请求（包括本机回环地址）都必须提供 `--allow-live-model`、`--max-calls`、`--max-cost-usd`、`--approval-note`，还必须提供正数 `--reserve-cost-usd`（**供应商对一次请求可保证的费用上界**，不是预期费用；无法得到上界就不要运行）。没有返回费用的请求不会释放预留；服务报告超过约定上界会停止，并披露已经发生的超额。工具不会跟随重定向或执行任何工具调用。单步差异不直接等同于整任务净加速。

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

也可选 `serial_vs_candidate` 或 `ablation`。准备命令 `workspace.prepare` 一次性生成起点，再复制给两臂；验收命令应在套件或工作区之外维护，不要让受测命令修改验收脚本。验收用独立退出码，不读取模型自报结论。`command` 或 `ascout` 从 `ASCOUT_EVAL_PROMPT` 取任务，把 `events.jsonl` 写到 `ASCOUT_EVAL_RUN_DIR`。离线命令设 `offline: true`；它们和 `mock` 都不需要真实模型审批。

### 受控真实模型运行

省略 `offline: true` 的命令臂必须显式审批，并在套件里授权上游。在父进程中设置 `api_key_env` 指定的凭据变量，不把真实 key 写入套件。示例中的金额仅用于展示命令语法，不能当作实际供应商报价：

```sh
node tools/eval/paired-e2e.ts run suite.json --out results.json \
  --allow-live-model --max-calls 8 --max-cost-usd 1 \
  --reserve-cost-usd 0.10 --approval-note '批准本次两臂对比'
```

在 `suite.json` 顶层加入类似配置，替换上游地址、模型及其能力参数：

```json
{
  "live_providers": {
    "eval-openai": {
      "api": "openai-completions",
      "base_url": "https://api.openai.com/v1",
      "api_key_env": "EVAL_MODEL_API_KEY",
      "models": [{"id":"YOUR_MODEL","contextWindow":8192,"maxTokens":1024}]
    }
  }
}
```

还支持 `openai-responses` 和 `anthropic-messages`（Anthropic 的 `base_url` 不含 `/v1`）。真实上游必须用 HTTPS；`127.0.0.1` 可用于不带凭据的假服务。`command` 可从 `ASCOUT_EVAL_MODELS` 读取模型配置，或使用 `ASCOUT_EVAL_PROXY_URL`（在其后加 `/提供商ID`）与 `ASCOUT_EVAL_PROXY_TOKEN`。标准 SDK 的 `OPENAI_BASE_URL` / `ANTHROPIC_BASE_URL` 默认指向各自第一个获授权的提供商，API key 是本次本地代理 token。`ascout` 会在 argv 末尾附加 `--models` 与代理配置文件路径；用 `--model 提供商ID/模型ID` 明确选择授权模型（否则用第一个）。若用启动脚本驱动 AScout，需转发附加的参数，并由脚本提交任务和保存账本。

使用 `ascout` 驱动时，`live_providers` 的提供商 ID 不得与 Pi 内置提供商同名（如 `openai` 或 `anthropic`），可用 `eval-openai` 这样的 ID。模型配置中的可选 `cost`（定价）和 `compat`（兼容性设置）会原样传给 Pi；若授权模型中有未配置定价的模型，使用该代理的运行日志账单会标为不完整，即使日志显示 `$0`。

代理对整场 AB/BA 共用一份账本，只转发获授权模型的推理请求，不跟随重定向。每次转发前先预留一次调用和 `--reserve-cost-usd`；无法预留时返回 429、中止在途受测命令并停止后续配对。没报明确费用、响应未完成或分支取消，不退回预留额。**预留额必须是上游对该配置下每笔请求（包括工具或附加费用）的可保证上界**；拿不到这个上界时不要运行。代理无法撤回上游已经收取的费用；供应商报告超出预留额时会立刻停止并披露已知费用。`budget` 是代理侧账本，不以本地估算费用替代上游实报；和运行日志对账结果分别核验。

子进程只收到本地代理配置及隔离的 `HOME`，不继承父进程的供应商凭据。**这不是文件系统或网络沙箱**：只运行受信任的 argv、工作区和运行时配置，确保命令及 Agent 可用工具没有宿主机凭据或其他模型出口。若要执行不可信命令，必须另行限制它能访问的文件和网络，只允许模型请求走此代理。

运行结果保留临时目录中的账单证据。保留这些目录才能复算报告；没有账单的运行单列，不视作零。报告并列展示通过率、成功用时、超时惩罚用时与账单，并披露整对排除；`--bootstrap 0` 关闭重抽样。实验没有内置通过门槛。
