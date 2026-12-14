# 模型输出记录与回放工具

运行使用 Node 26 直接执行 TypeScript（ESM，无构建步骤或运行时依赖）。开发期严格类型检查：

```sh
npm install --prefix tools/replay
npm run check --prefix tools/replay
```

## 常用命令

```sh
# 导出录制、启动独立回放 HTTP 服务、比对两次运行等价性
node tools/replay/export.ts RUN_DIR OUTPUT/recording.json
node tools/replay/serve.ts OUTPUT/recording.json 18080
node tools/replay/compare.ts SOURCE_RUN REPLAY_RUN [REPLAY_REPORT]

# 直接从已有 run 原生记录启动交互回放（无需预先导出文件）
node tools/replay/run.ts /path/to/source-run ../pi \
  --runtime-config /path/to/runtime.toml --policy <name> --web 127.0.0.1:8080
```

- 控制面运行目录 `runs/<run-id>/` 不再包含 `session.jsonl`；`export.ts`、`serve.ts`、`run.ts` 与 `compare.ts` 均通过 `events.jsonl` 中 `agent_ready` / `agent_released` 事件的 `session.file`（及 `session.driver`）定位驱动原生会话文件，同时支持 `tool_execution` / `model_inference` 投机与 `pi` / `dsh` 驱动记录。
- 交互回放支持终端命令 `pause` / `resume` / `status` / `quit`；回放结束或缺键后 WebUI 保持运行，可切换为真实 `--model provider/model`（或退出后通过 `ascout --resume <run-id> --model provider/model`）继续对话。
- `serve.ts` 与 `run.ts` 支持环境变量 `REPLAY_REPORT`（写出命中/缺键/未消费验收报告）和 `REPLAY_REQUEST_LOG`（记录请求明细）；缺键或耗尽直接返回 HTTP 400，绝不静默回退真实模型。

## 键归一化与分层匹配语义

`normalize.ts` 供导出、HTTP 回放与等价校验共用两级 SHA-256 归一化键（剥离原生随机 ID、时间戳与 Branch 名，并按 `assistant` 声明顺序重排同一批并行工具结果以消除完成先后抖动）：

1. **尾部键 `key` + 完整上下文键 `context_key` 分层匹配**：优先匹配 `(key, context_key)` 均一致的未消费项，防止并发分支串线；未命中时回退到同 `key` 匹配（兼容跨策略前缀差异）。
2. **成功优先于取消**：同匹配层内成功回复优先于 `stopReason=aborted` 录制项，各自按源顺序（FIFO）消费，避免先落盘的取消记录饿死正常请求。
3. **交付前取消转交／归池**：若持有成功回复的请求在写出前被客户端取消，优先转交给同上下文等待中的并发请求，否则归还池中（并优先抵扣未消费 `aborted` 槽位），防止投机分支取消耗尽权威主线所需的录制回复。
4. **同上下文并发分歧告警**：同一 `(key, context_key)` 存在多条不同成功回复且发生并发争抢时，记入报告 `ambiguous_keys` 作为确定性前提不满足告警。

## 执行逻辑等价判定（`compare.ts`）

- **判定口径**：通过 `events.jsonl` 的 `session.file` 读取驱动原生会话（或按 `dsh` 分支事件链还原最终权威分支），沿最新权威标记回溯权威父链（忽略投机桥接 `notification`、`system` 消息、随机 ID／时间戳／分支名、已丢弃旁支及同批并行工具完成顺序），要求最终权威轨迹上的每条 `user` 输入、`assistant` 文本与规范化工具调用及工具输出一一等价。
- **有效验收前提（传入 `REPLAY_REPORT` 时校验）**：`misses === 0`、`exhausted === 0`、`cancel_timeouts === 0`、`pending === 0` 且 `ambiguous_keys` 为空；允许 `unconsumed > 0`、`cancelled` 次数波动及投机分支数/耗时差异。

## 自检脚本（零真实模型调用）

```sh
node tools/replay/verify/b1.ts
node tools/replay/verify/native.ts
node tools/replay/verify/b1-pi.ts [EXISTING_B1_PI_RUN]
```
