# 模型输出记录与回放工具

运行使用 Node 26 直接执行 TypeScript，局部 `package.json` 明确采用 ESM，无构建步骤或运行时依赖。独立严格类型检查包含核心与全部验收脚本：

```sh
npm install --prefix tools/replay
npm run check --prefix tools/replay
```

仅开发检查需要 TypeScript 和 Node 类型包；版本与仓库已有 WebUI 开发依赖一致，可复用已安装的依赖。运行回放本身不需要安装它们。

记录是系统原生能力。通用运行入口从指定已有 run 直接读取 `session.jsonl`、`events.jsonl` 并在内存准备回复；正常新 run 仍按通常方式保存自己的原生记录。不会额外生成 recording 缓存。

```sh
node tools/replay/export.ts RUN_DIR OUTPUT/recording.json
node tools/replay/serve.ts OUTPUT/recording.json 18080
node tools/replay/compare.ts SOURCE_RUN REPLAY_RUN [REPLAY_REPORT]
```

通用交互回放由外部工具启动普通 AScout，不需要先导出：

```sh
node tools/replay/run.ts /path/to/source-run ../pi \
  --runtime-config /path/to/runtime.toml --web 127.0.0.1:8080
```

Policy 必须用 `--policy <name>` 从配置目录选择。Runtime 配置及初始环境必须由调用方明确提供，不能从目录布局猜测。回放结束或缺键后 WebUI 保持运行，用户可切到正常配置的 `provider/model` 后继续。

终端命令：`pause` 暂停后续自动输入（在飞轮次继续），`resume` 恢复，`status` 查看进度和错误，`quit` 正常退出两部分。手动输入或切换模型前先 `pause`；工具不检测这些操作。完成时静默停止自动输入，失败报具体原因并停止自动输入；两种情况均继续管理 AScout 和本地服务。AScout 主动退出也关闭工具；SIGINT/SIGTERM 走 AScout 正常 Shutdown。不可捕获的强制杀进程不属于正常退出。

本地服务通过通用 `--models` 追加模型配置，保留 Pi 原配置、认证和扩展；重名 provider 拒绝覆盖。control plane 启动使用配置目录中的 Policy 名称。`GET /api/runs/{run_id}/input-status` 返回已处理输入序号 `sequence`、可输入 `ready`、当前输入错误 `error`；HTTP 202 仅表示排队。工具等待序号推进且权威轮次结束、无待确认 Promote 后才提交下一输入，不要求所有候选结束。

AScout 将追加 provider 配置复制到 run 的 `models.json`。任务正常完成并退出后，可用 `--resume <run-id> --model provider/model` 打开 Pi 权威会话并选择当前可用的模型。

只依赖 Node 26。导出只读源文件，在内存中按 transcript 原生 ID、Candidate/Chance 关系和 applied Promote 还原预测批次后的第一条父边（也可能是 custom、摘要或编辑记录）。events 按文件序处理，不按恢复后会重置的 `t_ms` 排序。不解析命名、不比较正文相似度、不按时间猜测；缺引用、批次不完整或关系歧义直接报错。只处理当前 Pi 记录格式。

上下文按原生父链投影：保留最新 compaction 摘要及其保留区间，应用 context_edit，转换 custom_message 和 branch_summary；不把 authority custom 状态当模型消息。失败 assistant 不进入请求；恢复后的同一待决工具结果保留最后一条。外部扩展未持久化的上下文改写不能从这些文件恢复。

## 键归一化与响应交付顺序规则

`normalize.ts` 供导出、HTTP 回放与等价校验共同使用：

- **尾部键 `key`（`requestKey`）**：取最近 `assistant` 之后的工具结果（按该 `assistant` 发出 `toolCall` 的声明顺序规范化，消除并行工具完成先后抖动），包含工具名、按键排序后的参数与 Pi 文本结果；若同时存在后续 `user`/`custom` 内容也纳入。没有工具结果时取最后 `user` 文本。材料用 SHA-256，原生 ID、时间、`Branch` 名不进入键。
- **完整上下文键 `context_key`（`contextKey`）**：对剔除 `system` 消息后的完整投影历史做同构归一化（合并 `assistant` 文本与剥离 ID 的 `toolCall`，规范化每批并行工具结果顺序）后取 SHA-256。手构造录制可省略 `context_key`。
- **分层匹配与同键顺序（非盲目全局 FIFO）**：
  1. 优先匹配同 `key` 且同 `context_key` 的未消费项，避免不同前置历史的并发分支串线；无精确上下文命中时再退回同 `key` 匹配（兼容跨策略前缀差异或无 `context_key` 录制）。
  2. 同一匹配层级内，**成功回复优先于 `aborted` 项**，各自按录制源顺序（FIFO）消费，防止同键先落盘的取消记录饿死正常请求。
  3. **交付前取消转交／交换**：若持有成功回复的请求在响应写出前被客户端取消，优先将该未交付回复转交给同上下文（或同键回退）正在等待 `aborted` 槽位的并发请求；否则将该未交付回复释放回池（若存在同范围未使用 `aborted` 槽位则同时记为已消费），避免跨策略投机取消误耗尽存活权威分支的录制回复。
  4. **同上下文并发分歧检测**：同一 `(key, context_key)` 存在多条不同成功回复时，串行因果顺序下按 FIFO 确定性交付；若出现并发在飞请求争抢，因运行期零侵入无法区分请求身份，报告将其记入 `ambiguous_keys` 作为前提不满足告警。

端点只接受 `POST /v1/chat/completions`，成功项在输出任何响应前等待一次 500ms（可通过 `replyDelayMs` 覆盖），再以 SSE 返回全部内容。取消期间清理定时器，停止写入连接。缺键或耗尽返回 HTTP 400，不回退真实模型。独立 `serve.ts` 可直接接收源 run，也可供低层检查接收显式导出文件；原生 run 模式默认不写报告，显式 `REPLAY_REPORT` 可指定验收报告，`REPLAY_REQUEST_LOG` 可记录请求；通用入口也支持这两个选项。`missing_keys` 统计缺键／耗尽，`unconsumed_keys` 统计剩余项，`delivered` 统计实际写出 HTTP 200 的回复数，`ambiguous_keys` 统计同上下文并发分歧次数。端口可省略，自动选择并打印 URL。Pi 配置见 `models.json`，dummy key 仅用于本地服务。

消息边界接受 Pi 的纯工具调用格式：assistant 的 `content:null` 必须伴随非空、通过既有字段校验的 `tool_calls`；其他角色的 null、非法正文和非法工具调用字段仍返回 HTTP 400。此兼容不改变匹配键、消费顺序或取消行为。

独立 `serve.ts` 的文件输入保持只读：文件名恰为 `recording.json` 时默认报告为同目录 `report.json`；其他文件名在完整路径后追加 `.report.json`，例如 `capture.json.report.json`、`report.json.report.json`。显式 `REPLAY_REPORT` 或默认报告若指向源文件本身（包括符号链接、硬链接），启动时拒绝。

导出项按 session 文件序保存成功和明确 `stopReason=aborted` 的 assistant；成功 reply 保留 text/toolCall 和原 toolCall ID，取消项只保留取消状态及匹配信息。其他 error 或带 errorMessage 的失败项跳过，stderr 分别报告数量。成功与取消项均要求 transcript 原生引用。取消项命中后不返回回答，等待 AScout 取消 HTTP 请求；30 秒仍未取消则返回 HTTP 504 `replay_cancel_timeout` 并通知自动输入失败。`createReplayServer` 的 `cancelTimeoutMs` 可供验证调整有界超时。报告的 `pending`、`delivered`、`cancelled`、`cancel_timeouts` 分别表示等待、已交付、客户端取消、取消超时数量；`hits` 和 `consumed` 包括取消项。

## 执行逻辑等价判定与前提条件

`compare.ts`（`compareRuns(sourceRun, replayRun, reportPath?)`）用于判定两次运行是否“执行逻辑一致”：

- **判定范围（权威终态规范轨迹）**：沿 `session.jsonl` 最新 `customType=authority` 标记（无标记时取最后一条 `message`）回溯权威父链，忽略内部投机晋升桥接消息（`customType=notification`）、`system` 消息、随机 ID／时间戳／分支名、未晋升的丢弃分支、以及同一轮并行工具结果的完成先后顺序；要求最终权威序列中的每条 `user` 输入、`assistant` 文本与工具调用（名称与规范化参数）以及工具输出结果一一等价。
- **前提条件（传入 `REPLAY_REPORT` 时校验）**：
  - `misses === 0`、`exhausted === 0`（外部工具输出与初始环境须保持确定性，非确定性环境漂移表现为缺键／耗尽而非执行逻辑分歧）；
  - `cancel_timeouts === 0`、`pending === 0`；
  - `ambiguous_keys` 为空（无同上下文并发分歧回复竞态）。
- **允许的合法差异（不判不等价）**：未消费录制项（`unconsumed > 0`）、客户端取消次数变化（`cancelled` 波动）、投机分支数量与晋升时机差异、以及耗时与性能差异。

## 验收

```sh
node tools/replay/verify/b1.ts
node tools/replay/verify/native.ts
node tools/replay/verify/b1-pi.ts EXISTING_B1_PI_RUN
```

B1 从手构造的运行记录执行导出与 HTTP 回放，检查顺序消费、缺失、耗尽和报告。B1-PI 支持从已有 B1-PI run 开始，省略参数则使用手构造原生记录，验证真实 Pi provider 对并行工具调用及后续回放请求的解析。所有路径均不调用真实模型。
