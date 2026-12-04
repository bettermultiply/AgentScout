# control plane WebUI

control plane WebUI 是 `--web` 模式下的正式浏览器界面，随 control plane 由 Gateway 统一启停。它仅消费 [观察接口](observation.md) 与按 Branch 对话接口，输入统一走 `POST /api/runs/{run_id}/request`。

## 1. 技术栈、构建与目录

- **技术组成**：React 19 + TypeScript + React Flow + Zustand + `react-markdown`/`remark-gfm` + `highlight.js` + `lucide-react`，源码位于 `webui/`，由 Vite 构建至 `webui/dist/`（不入库），再经 `src/bin/ascout-control-plane.rs` 用 `include_bytes!` 嵌入二进制。
- **统一构建**：根目录执行 `make`（依次安装依赖、`npm run build`、再 `cargo build`；直接 `cargo build` 缺少 `dist/` 会失败且不更新前端）。
- **本地开发代理**：
  ```sh
  cargo run --bin ascout-control-plane -- ../pi --web 127.0.0.1:8080
  cd webui && npm ci && npm run dev   # 代理 /api 到 127.0.0.1:8080，可通过 ASCOUT_WEB_TARGET 覆盖
  ```

```text
webui/src/
  main.tsx / App.tsx / styles.css   挂载、页面骨架与主题布局
  api.ts / store.ts / fold.ts       API/SSE 客户端、纯事件折叠 foldEvents 与全局观察状态
  types.ts / format.ts / icons.tsx  线上事件/对话类型、格式化与图标
  stats.ts / useConversation.ts     实测/估计分离统计、按需 Branch 对话读取
  usePanelResize.ts / useTreeTuning.ts  分隔线拖宽与 localStorage 调参持久化
  tree/                             参数元数据(tuning.ts)、树图折叠(folding.ts)、几何布局(geometry.ts/widthProfile.ts/stemPlacement.ts)
  geometry/connection.ts            直接三次曲线连接构造
  components/                       权威/分支窗口、HistoryDrawer、AgentPrompt、BranchNode、详情、统计、调参面板
```

## 2. 界面行为与交互

- **主对话与分支窗口**：左侧默认显示随权威演进的“权威窗口”（允许输入）；也可切换至任意 Branch 的只读窗口，连续渲染 `inherited` + 自身消息。右侧可隐藏面板展示投机树，点击枝干、空芽、叶茎、叶片或 Chance 圆环进入对应只读详情。
- **多会话列表、并发执行与历史接续**：顶栏左侧提供**会话**入口，展开可折叠会话侧边栏（窄屏 `≤ 1020px` 为覆盖抽屉），展示所有持久化运行与任务子项、运行中/活跃/休眠状态、时间、工作区与分支/命中摘要（超过 4 条时提供关键词筛选），顶部提供**新建**按钮创建独立新会话。点击任意历史运行即可完整还原权威对话、分支对话、投机树（含折叠与详情）与统计结算；只要该运行具备完整 `session.jsonl`，可直接在输入框发送消息就地唤醒并接续对话，切换会话时不中断其他正在后台执行的 Run（仅缺失有效 session 的损坏运行降级为只读提示）。
- **历史子树折叠**：投机树工具栏支持一键**折叠已结束**（收起所有已结束的非权威旁支子树）与**全部展开**；也支持在树上右键点击任意非权威候选分支或单候选 Chance 圆环进行局部折叠，折叠后在父枝 Chance 处显示实心小圆点，左键点击即可原地展开。已折叠分支会跳过几何布局与 React Flow 节点渲染，减少同屏元素并突出活跃分支。
- **面板宽度调整**：桌面端通过 8px 分隔线拖动或键盘方向键（`Tab` + `←/→`，`Shift` 步进 50px）调整投机面板宽度（`410px` 起，保障主面板 ≥ `480px`，保存在内存）；`≤ 1020px` 切换为抽屉模式。
- **交互接口与展示范围**：`AgentPrompt.tsx` 接入 `confirm`/`select`/`input`/`editor`（取消按 `false` / `undefined`，不支持 `custom`），输入 `/` 筛选启动缓存的命令清单；Agent 消息与流式输出采用 GFM Markdown 与常见语言代码高亮渲染（带一键复制、思考与工具调用折叠条），不做图片上传或远程文件浏览器。
- **统计结算展示**：`settlement.time_ms` 与 `money` 的实测与估计严格分开累加和展示，缺测显示“暂无数据”。

## 3. 投机树几何、缓存与调参

### 树形布局语义
- **时间与粗细**：纵向位置按相邻调用 `started_at_ms` 差值对数映射 `60 × ln(1 + Δt/10000)` 逐截累加（缺失 `started_at_ms` 报错）；Branch 随后续剩余工作量平滑收细。
- **分叉、随机行走与叶茎/叶片**：子枝从父枝中心线按准入请求源时间戳定位分出，方向由基于调用 ID 稳定哈希的逐截随机行走决定（后续事件不改变已画前缀）；每次模型调用绘为叶茎，其工具调用绘为末端叶片（按耗时映射长度与状态配色：权威暖灰、候选灰绿、弃用 40% 透明灰、失败暖红、取消空心灰、超时空心琥珀）。
- **父枝截断与根部直接连接**：子枝被接受后，父枝绘制截断至对应 Proposal 的 `match` 验证完成时刻（`proposal_validated`）并绘短横线；根部连接采用 `geometry/connection.ts` 直接三次曲线构造（公式见 [投机树绘制参数](tree-parameters.md)）。
- **悬停与缩放**：悬停 SVG 绘制区（非矩形边框）时将当前枝及其子树置顶并把其余枝淡化至 20%；初始适配留白（上限 1×，手动缩放上限 4×）。

### 几何缓存、内存控制与调参原则
- **多级局部增量几何缓存**：观察 store 在树隐藏期间同样后台增量维护 `treeGraph`：
  1. **分支级独立命中**：移除全树级 `globalKey` 失活后，每条分支仅按自身调用、直接子枝与父侧连接签名缓存，未受影响的子树与已结束旁支直接命中复用。
  2. **单枝随机行走前缀增量复用**：当单枝在尾部追加新调用时，复用已缓存的随机行走前缀采样点与末端朝向，仅对新增段执行步进计算，并将距离/宽度采样查找优化为 $O(\log N)$ 二分查找。
  3. **折叠即时裁剪**：折叠后的子树跳过布局计算并立即从布局缓存 `entries` 释放，仅保留当前可见分支的最新一条布局缓存。
- **长运行事件折叠内存控制**：`fold.ts` 仅保留绘图与统计所需的 `callEvents`（`model_usage` / `tool_finished`）与 `lastModelFinished`，不再在每条分支上无限累积高频 `conversation_updated` 或大载荷 `nle_map_action` 事件；`resync`/`stop` 时同步清理过期的对话版本表与折叠状态。
- **临时调参（`?tune=1`）**：面板调整参数保存于同源 `localStorage`（`ascout-tree-tuning`），加载时清理 URL 调参键；绝大多数参数仅作开发调试使用，日常保持隐藏或默认。

## 4. 当前已知缺口

- 不提供通用时间轴逐帧回放界面（历史运行以完整状态还原，并支持继续发送消息接续）。
- 密集落点圆环与叶簇目前仅做角度区间避让，不做全局面积碰撞检测，极端密处仍可能遮挡。
- 模型投机目前无生产路径入口，界面按事件驱动兼容展示。
