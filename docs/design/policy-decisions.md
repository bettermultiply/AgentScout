# Policy Decisions

## 1. 决策模型与两层输入契约

Policy Decision 是策略针对投机执行作出的九类可替换选择，定义在抽象投机边上，运行时作用于通过 `admit` 登记的 **Chance** 并由 **Branch** 承载执行：

- **顶层全局调度**：`select`（待选 Chance 选择）与 `rebalance`（运行/暂停候选重调度），以及可选顶层 `effect`（权威分支效果纪律）与可选顶层 `dispose`（跨规则全局协调）。
- **顺序命名规则组（`rules`）**：每个待决边界按声明顺序匹配首个通过 `admit` 的规则组（至多创建一个 Chance）。`predict` / `launch` 使用 Chance 的准入规则；候选的 `extent`、`effect`、`match`、`dispose` 使用 Proposal / Branch 自身的规则，过继不会改变这一归属。

九类 Decision 统一在 control plane 求值（声明式条件与内建模式走控制面内存快路径，自定义函数走受控 Python 求值器）。Instrumentation 仅使用控制面编译下发的无状态静态过滤表跳过无需裁决或结算的执行前往返，真实动作生命周期照常上报。

### 同构输入、指标按需采集与单一事实源

所有 Decision 采用**各决策专属必需对象 + 共享只读 `context`** 的两层输入结构，并在编译期（Python 参数签名校验）与运行期（输入/输出契约校验）双重执行白名单约束：

- **默认轻量上下文**：零采集开销的小对象（如 `user_task`、`branch`、`workspace`、`runtime`、树托管的可继承便签 `policy_state`，以及调度决策的 `scheduling`）按各 Decision 职责默认提供。
- **按需上下文与运行指标（`inputs` / `metrics`）**：存在采集开销、传输体积或跨阶段隔离语义的数据（如按隔离挂载点 `publish` 属性分桶的分支读写集合 `action_writes`/`action_reads`、网络访问 `action_net_accesses`、树级 `tool_latency`/`inference_load`、在途流式推理进度、模型累计用量、尾部 `history`、权威分叉后缀 `authority_suffix`、路径内容比对 `unchanged_overlaps` 及动作级新鲜度 `action_freshness`）仅在策略显式声明或由函数签名推导启用时才采集注入。分支级动作指标只统计当前分支自身创建后已完成的动作，不跨代继承或因接受结果而合并；探针丢失或越界时以 `truncated: true` fail-closed，严禁将空集合当作无写入依据。
- **代码即 Schema**：各 Decision 允许的上下文字段白名单、数据结构与类型定义直接以 `src/control_plane/policy/decision.rs` 与 `policy_lib/ascout_policy/schema.py` 为单一事实源（由契约单测保证两端严格同步），本文不重复罗列具体字段名。

## 2. 九类 Decision 核心语义

### 2.1 `admit` — 待选准入与延迟分叉触发

静态过滤按 `include.some(match) && !exclude.some(match)`（支持 `kind`、`name`/`names`、`max_depth`）筛选后，可选经 `admit` 下直接声明的自定义函数（`function` / `inputs` / `policy_config`）进一步判定：
- **在途推理复查**：对运行中的模型推理可返回 `recheck_after_ms` 非阻塞续约复查；首次准入后不再续约，迟到结果自动丢弃。
- **语句级延迟分叉（Bash `fork_trigger`）**：放行 Bash 时可指定目标语句的 UTF-8 字节偏移 `statement_offset`。一次调用仍为单个 Action，外层 Bash 实际抵达所选语句时，在执行该语句前同步触发一次；支持单行管道和常见重定向。Runtime 的执行中快照不依赖 Bash 触发源，只在 cgroup 确认写入者静止后创建一致快照并生成 Chance。无法唯一定位、语句被跳过或无法确认静止时退化为普通执行。延迟分叉候选若要 `Promote`，权威自快照起的后段写集必须完整且为空；凡依赖读写证据的复用遇到证据缺失或冲突一律拒绝。

### 2.2 `extent` — 候选推进幅度

控制面先检查规则声明的硬上限（如已完成轮次 `max_steps` 或停止动作 `stop_at`），未命中再调用自定义 `extent`。已处于 `Blocked` 的分支不重复检查。到达 `extent` 仅将候选置为 `Blocked(ExtentReached)` 暂停等待裁决，不等同于 `Discard`。

### 2.3 `predict` — 生成不可变 Proposal

产出非空 `Proposal` 批次，或显式 `abstain`（使 Chance 以 `Discarded(NotSelected)` 收尾；非弃权返回空列表记为 `policy_error`）：
- 携带 `payload` 时，候选将其作为假定输出跳过原动作；省略 `payload` 时使用候选模型/思考强度/`candidate_guidance` 自行推理（`Promote` 后自动恢复权威模型配置并剥离 `candidate_guidance`）。
- `base_chance_id` 省略时默认从父分支当前分叉点派生，设为 `"initial"` 时从任务初始工作区派生（物理上是否允许 `Promote` 或移交文件受环境派生关系与冲突规则约束）。

### 2.4 `launch` — 真实调用放行时机

仅控制父分支原调用何时放行，不取消已生成的 Proposal 或候选分支：
- `eager`（默认）：选中后立即并行放行原调用；
- `lazy`：挂起原调用让候选先行，仅当无候选或候选全部无法满足边界时回退放行原调用一次；
- `absent`：始终不放行原调用；自定义函数返回 `false` 仅表示当前暂缓放行。

### 2.5 `effect` — 外部效果纪律

顶层 `effect` 约束权威分支（工具默认 `allow`），`rule.effect` 约束对应候选分支（工具默认 `block`，文件写入与网络默认 `allow`）。工具名精确表或自定义函数与 `fs_write` / `net_access` 域规则独立生效，**工具许可不覆盖域约束**。执行期语义、模拟重放与缺能力降级见 [效果管理设计](effect-management.md)。

### 2.6 `match` — 父边界静止触发与纯二值兼容审计

所有待结算候选（正常完成、`extent_reached`、`effect_gate`、`preempted`、`yielded` 及 `task_finishing`）统一遵循**父分支边界静止触发（Boundary-Anchored Settlement）**：只要父分支存在在飞动作或正在获取权威结果的非终态 Chance，绝不抢跑结算；一旦父分支静止于动作边界，任何待决候选必先经 `match`，再进 `dispose`。

`match` 支持内存精确匹配（`exact: tool_calls | tool_output`）或自定义函数，严格只承担两项职责：
1. 产出二值前提裁决 `verdict: compatible | incompatible`（界定是否具备 `Promote` 前提资格；函数抛错或返回非法结构时记 `policy_error` 并按空资产 `incompatible` 处理）；
2. 审计并声明允许向父分支移交的资产上限（`salvageable_results` 与 `reusable_tools`）。跨候选比较与处置动作一律归 `dispose`。

### 2.7 `dispose` — 三阶段单调处置与物理冲突裁剪

同一父分支下完成 `match` 的候选按 `gather: immediate`（默认就绪即结算）或 `gather: all`（等待同 Chance 活跃候选全齐后选优）汇聚成批，经**三阶段单调管道**收敛：

1. **阶段一（`rule.dispose` 局部提案与上限校验）**：未配置时默认执行 `promote_or_discard`。控制面逐候选强制校验 `rule.match >= rule.dispose` 及与 `is_finished` 的正交性：`is_finished == true` 严禁返回 `Wait`；`Yield` 允许用于运行中或已停止候选（提取部分内容并维持当前分支状态）；`Promote` 要求 `compatible && !yielded && full_acceptance_eligible`；`Salvage` / `Yield` 移交的结果 ID、文件子集与工具复用对均不得越过 `match` 上限。
2. **阶段二（可选顶层 `global.dispose` 跨规则协调）**：仅在 `policy.yaml` 顶层显式声明 `dispose:` 时启用，接收阶段一的 `local_disposition` 做跨规则择优或通知语义去重，并强制校验 `rule.dispose >= global.dispose`（禁止逆向升级）。
3. **阶段三（控制面物理安全机械裁剪）**：按固定优先级（`Promote` > `Salvage(model_output)` > 带文件写或工具复用的 `Salvage`/`Yield` > 纯通知 `Salvage`/`Yield` > `Wait` > `Discard`，同级按规则声明序与分支代次决胜）兜底物理一致性：
   - **Single-Winner**：存在 `Promote` 赢家时，其余候选的 `Promote`/`Wait`/`model_output`/文件写/工具复用全部裁剪，仅保留与赢家写集无 WAW/RAW 冲突的显式 `files: []` 纯通知（于 `Promote` 生效后投递给新权威）。
   - **Single-Writer 与 WAW/RAW 剥离**：无 `Promote` 时至多一个分支写回文件，其余分支与该写集发生路径或目录列举 WAW/RAW 冲突的动作被精确剥离，无冲突纯通知保留。
   - **`target_action_id` 唯一性**：同一父分支目标工具调用至多接受一条复用映射；映射可引用一个或多个已完成的工具结果。

五类处置意图：
- **`Promote`**：全量合入增量环境并接管后续执行（可选附非空白 `notification`）；
- **`Salvage`**：保留父会话，移交获准结果/文件子集（省略 `files` 默认移交 `publish: true` 挂载全部已写路径；`files: []` 为纯通知/纯输出复用）、工具复用或 `model_output`，随后终止并回收候选；
- **`Yield`**：非终止移交部分结果或工具复用并维持候选当前状态——运行中的候选继续后台推进，已停止（如 `ExtentReached` / `EffectGate` / `Finished`）但仍持有未消费可复用工具结果的候选保持停止状态（不计入 `active_candidate_count`），等待后续权威工具边界经 `match -> dispose` 消费，资产全部耗尽或任务收尾时由控制面自动回收（已交付动作 ID 不重复投递）；
- **`Wait`**（仅 `!is_finished`）：父分支驻留当前静止边界等待该候选新进展或停止后重走 `match -> dispose`；
- **`Discard`**：淘汰候选子树并回收资源。

### 2.8 `select` 与 2.9 `rebalance` — 全局并发调度

- **`select`（顶层必选）**：声明式配置（`max_active_candidates` + `shallowest_first | fifo`）由控制面直接计算名额（`active_candidate_count` 仅统计仍在执行/未停止的候选，已停止等待复用的候选不占名额），自定义函数返回有序无重 Chance 子集；Coordinator 仅复核硬约束，不篡改策略排序。
- **`rebalance`（`false` 或自定义函数）**：对运行/暂停候选发出 `pause`、`resume` 或 `preempt`；`preempt` 立即暂停分支并释放并发名额供 `select` 使用，待父分支静止于动作边界时统一经 `match -> dispose`（`is_finished = true`）完成残余价值回收或丢弃。

### 测试结果复用的信任边界

`test_ahead` 优先使用内置适配器。未知运行器可以由调用方显式安装声明式适配器；模型只提供数据，不提供执行代码，也不参与日常匹配。安装要求可信探针在临时仓库副本中实际验证完整复用、只补跑缺失测试、拒绝不安全命令。副本用于避免误写真实工作区，不是执行不可信脚本的安全沙箱。通过验证的规格只在对应工作区和未变更的入口脚本上启用，并继续受原有工具结果复用的工作区及新鲜度检查约束。

## 3. 嵌套 `AssumptionSet` 与机制边界不变量

- **嵌套依赖传播**：候选内再次 `admit` 产生的嵌套 Chance 独立计数 `extent`，并累加祖先未确认的 `(chance_id, proposal_id)` 形成 `AssumptionSet`。向全局权威提交必须 `AssumptionSet == ∅`；内层胜者只能先向携带相同未决假设的直接父级接受，任一祖先假设被证伪或因用户输入变更前提失效时，依赖子树立即整棵剪枝。
- **Policy 与 Mechanism 铁律**：Policy 只读写规范只读投影与当次受控能力，**严禁**绕过或接管以下由 Mechanism 强制落实的不变量：Branch 状态转换与 `AssumptionSet` 隔离、Single-Winner / Single-Writer 冲突边界、外部效果门控屏障、并发预算硬上限及加载期能力契约核验。
