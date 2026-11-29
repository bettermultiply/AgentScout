# NLE Runtime 地图可视化（原型）

WebUI 的 `/map` 路由提供独立于主对话和投机树的 NLE 地图历史浏览视图，以动作历史游标逐前缀重建玩家视野与地图状态（纯前端回看，不额外调用 control plane 或 NLE）。

## 实现与接入边界

- **公开观察与回退**：优先读取 `state-event-set` 与后续 SSE 中的 `nle_map_action` 事件（由控制面提取 NLE `invoke` 公开的 `evidence.before/after` 中的 `chars`、`blstats` 与 `message` 生成，不转发隐藏地图或内部状态）；无真实动作事件时显示明确标注的演示序列。
- **权威窗口连续轨迹**：按 Ledger `sequence` 合并同一 `task_id` 的权威动作（包含 `Promote` 接替分支的动作，排除未采纳候选；缺失或乱序事件标为“不完整”但不伪造）。回看历史时游标保持不动，停在末尾时随 SSE 自动跟随更新。
- **坐标约定**：`examples/nle-runtime-bridge.py` 原样保留 `chars` 行与 `blstats[0..2]` 玩家绝对坐标，`assets/policy/nle/decisions.py` 约定北为 `dy=-1`、南为 `dy=+1`，因此页面以固定 `(x, y)` 世界网格绘制（屏幕行向下增大对应向南）。

## 运行

```sh
# 开发模式（访问 Vite 地址的 /map）
cd webui && npm ci && npm run dev

# 或生产构建嵌入控制面二进制后访问 <web-url>/map
make
```
