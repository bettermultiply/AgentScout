# 模型输出记录与回放

本文说明外部模型回放工具（[`tools/replay/`](../../tools/replay/README.md)）的设计边界、请求匹配规则与实测限制；观察接口与记录来源见 [control plane 观察接口](observation.md)。

## 1. 目标与系统外边界

- **职责分离**：Replay 仅在独立验证运行中读取已有 `session.jsonl` 与 `events.jsonl`，在内存中构造本地 OpenAI SSE 模型服务（通过普通 `--models` 追加配置并由 `--policy NAME`、`--runtime` 显式启动正常 AScout），**不进入运行期代码或改变 control plane 机制**，也不生成额外的 recording 缓存文件。
- **只读与交互接管**：源目录保持只读。回放结束、缺键或耗尽时系统不退出，可在工具终端执行 `pause` 后通过 WebUI 手动切换配置模型继续交互（`resume` / `status` / `quit` 正常协同 `Shutdown`）。
- **非性能/非策略评价声明**：回放仅检验系统对固定序列刺激的响应行为，不证明真实模型质量或加速收益；“投机逻辑不变下的执行逻辑一致判定范围”及“顺序响应交付规则（尚未确定全局 FIFO）”仍在 [Discussion](../../Discussion.md) 待决。

## 2. 记录还原与请求匹配

- **原生父链还原（`tools/replay/recording.ts`）**：正常运行不计算或持久化任何回放专用键。导出与加载完全在内存中按原生 `id`、`candidate_created`（`parent`/`chance`）、`chance_created`（`operation_id`）及 applied `Promote` 将预测批次后的首条后续记录（支持 `custom`、`compaction`、`context_edit`、`custom_message`）接回批次尾部，还原真实请求上下文（跳过失败 assistant，仅按 `message.role=user` 纯文本顺序送入 `POST /api/request`）。
- **请求键构造（`normalize.ts`）**：
  - **工具调用投机**：取最近 assistant 之后的待决工具名称、规范化键序的 JSON 参数与 Pi 文本结果（附带后续 user/custom）。
  - **模型调用投机**：取最后一条 user 消息文本（不含跨运行 ID、时间戳、Branch 名或完整历史）。
  - 兼容 Pi 纯工具调用格式（assistant `content: null` 且带非空有效 `tool_calls`）；非法消息直接返回 HTTP 400（不进请求匹配）。
- **同键消费与取消项**：同键多条录制按源顺序依次返回，成功项延迟 500ms 后以 SSE 输出；明确 `stopReason=aborted` 的取消项命中后不回传内容，等待 AScout 取消 HTTP 连接（默认 30s 超时返回 HTTP 504 `replay_cancel_timeout`）。缺失或耗尽立即返回 HTTP 400（**建议回放测试配置关闭 Pi 重试与自动 compaction，防止误消费下一条录制**）。

## 3. NLE 与 Pi 端点实测限制

- **NLE 初始化与轨迹复现边界**：`NleBackend` 必须通过 `env.unwrapped.seed(seed)` 初始化且保持 `lgen=None`（禁用独立地图 RNG），才可在短序列下匹配 `before/after`；不同日期触发的固定欢迎消息、`disp` 随机与共享单世界延迟仍可能导致长轨迹偏离。候选与父分支共享单世界且在 `effect` 闸门阻塞，不发生游戏进程 fork。
- **Pi 消息转换与重现限制**：Pi `convertMessages` 会合并文本块、处理 `thinking` 与失败消息，扩展在内存中未持久化的上下文改写无法还原；并发到达次序或长分支同键碰撞仍可能改变同键消费序列。
- **当前验证覆盖与缺口**：`tools/replay/verify/b1.ts`、`native.ts`、`b1-pi.ts` 与单元测试覆盖基本导出、取消延迟、UTF-8 分块与双工具解析；**完整 Runtime 环境自动重建、非文本用户输入、活跃祖先 Discard 嵌套链路及跨组件取消时序**仍有端到端缺口。
