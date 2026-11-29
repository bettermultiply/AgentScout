# Policy Engine 原型

本文记录当前代码，不替代 [Policy Engine 目标语义](../design/control-plane/policy-engine.md)。

每次启动建立一个 Session 和一棵树，运行进程内多个 task 使用同一份 Policy。续聊时按运行记录选择 Policy，也可在 CLI 指定。

长期设计保留 Policy 修改能力；切换时机及活动 Chance 如何使用旧／新 Policy 留到后续支持该能力时确定，不再作为首版待定或阻塞项。已有编译产物、留档与恢复验证不证明运行期间修改已支持。

## 1. 已实现的路径

### 求值进程

控制面每个 Policy Engine 复用一个 Python 进程。编译固定来源文件并检查语法、入口及函数签名。启动时加载模块，后续调用普通同步函数。Instrumentation 本地匹配各组的 `admit.include` 和 `admit.exclude`。端侧的 Python `admit.check`、自定义 `extent` 与自定义 `effect` 使用同一份 Python runner，由 Pi 的 `packages/pi-integration/src/policy-worker.ts` 在首次求值时启动并复用。编译结果没有端侧 Python 绑定时，交付的脚本为空，端侧各决策直接在内存求值。

宿主在标准输入发送逐行 JSON，Python 通过独立的协议输出返回带长度前缀的 JSON 帧。请求 ID 区分各求值和能力往返。Python 为普通求值和有模型授权的求值分别保留 4 与 16 个线程，各最多接收 32 个未完成请求。模型等待在后台线程进行，普通决策可以同时完成。函数输入和配置为每次调用独有的数据，禁止通过模块全局变量跨请求保存状态。

### Django 原仓离线回放

同一份 `run-S90Enb` 归档 Policy、prompt 和工具参数，在干净 Django 基线、原 Python 3.9 环境、真实 Pi 工具和 FilesystemBackend 上，用回环假模型交错运行优化前／最终 release，各 3 轮。Chance 3/4 合并的 `Chance start → candidate action_started` 中位数为 113 → 30 ms（范围 111–115 → 29–69 ms），到假 provider HTTP 接收为 115.9 → 32.9 ms（113.4–118.0 → 31.1–71.4 ms）。六轮各有两次 Promote，两条目标命令各通过 501 个测试，工作区 diff 与归档一致；真实外部模型请求为 0。

原在线账本的 309/310 ms 未复现：`branch_ready → model action_started` 原为 231–234 ms，离线基线为 41–43 ms、最终为 0 ms（账本毫秒精度）。因此不能用本次 A/B 解释旧运行中该段多出的约 190 ms。小 fixture 的空闲后中位数 104 → 23 ms 则是独立样本，不是 Django 数据。逐次事件、校验、环境和复现脚本见 `/var/tmp/ascout-django-ab.niPBkd/`；复跑：`bash /var/tmp/ascout-django-ab.niPBkd/run-pairs.sh rerun-$(date +%s)`。

### 候选会话与环境

`select`、`predict` 与 `launch` 只在控制面求值。控制面创建 Proposal 和候选后立即发送 `StartCandidate`；候选到达第一个需要环境的工具时等待 `bind_environment`。选中的工具机会在放行父工具前记录一次只读增量标记，候选从该标记建立环境。候选没有调用工具时，可直接丢弃、移交通知或在 Full 接受时继承父环境。

### 规则组路由

`LocalPolicy` 交付按顺序编译的规则组和声明的 Decision 输入。包含端侧函数时，它还提供共用的 Python 脚本。`SpeculativeAdmissionRequest` 携带 Policy 摘要和首个通过准入的 `rule_name`。控制面校验已交付摘要与规则名，将规则名记录在 Chance 及创建观察事件中，随 `StartCandidate` 发给 Instrumentation。局部 Python 入口使用 `<rule_name>/<decision>` 定位，模型授权仍按 Decision 类型检查。嵌套 Full 接受后的延续承接父分支外层 Chance 的规则。全局决定继续使用顶层 `select` 和 `rebalance`。

### Policy 模型授权

在 Policy YAML 顶层按需声明：

```yaml
policy_model_grant:
  decisions: [predict, match, extent]
  models: [provider/model]
  max_requests: 2
  timeout_ms: 10000
```

`decisions` 必须非空且互不重复。`models` 必须非空，每个条目由非空的 provider 和 model 组成，以 `/` 分隔，禁止空白字符。`max_requests` 的范围为 `1..=16`，`timeout_ms` 的范围为 `100..=300_000`，额度和超时均按单次求值生效。编译和产物加载检查授权结构，产物加载也验证摘要。

`model_complete` 通过 capability IPC 请求宿主。control plane 通过 `ModelProviderProcess` 启动 `instrumentation/pi/policy-provider.ts`，并将 `ASCOUT_PI_ROOT` 和可选 `--models` 交给桥接进程。Pi 端侧只收到本地 Decision 的授权和声明输入。`evaluatePolicyArtifact` 的第五参数携带授权 Decision、允许模型、请求额度、可选 `timeoutMs` 和宿主完成函数。未授权求值拒绝模型调用。两侧宿主检查当前请求 ID、Decision、模型、额度、大小及超时。两侧使用 Pi 的模型与凭证配置，`piModelComplete` 禁用自动重试。端侧结束求值时取消 provider 请求，Rust 端超时、取消或失败时终止并回收桥接进程及异常 worker。

真实请求的既有证据 `/tmp/ascout-real.log` 仍可查阅。本轮未运行该脚本，剩余真实请求额度为 0。当时的脚本手工构造 runner 且返回 `{ok:true}`，只证明调用链 smoke，不证明正常 Effect schema 或完整 E2E。

`tests/policy_provider.rs` 覆盖正常 YAML 编译、Python runner、Rust 进程 IPC、Pi provider 桥及 fake Models。`tests/policy-decision-e2e.mjs` 通过真实 control plane、Pi 与 Filesystem Runtime，使用 loopback OpenAI-compatible SSE 验证两侧授权和 Decision 输入。

离线回归通过 `cargo check --all-targets`、`cargo build --bins`、当时的 Rust 测试集 和项目的 Node 离线测试集。Rust 使用 `RUST_TEST_THREADS=1` 串行运行涉及挂载的测试。端到端回归使用本机假模型，其中一笔 `predict` 请求延迟超过 5 秒，以验证声明的超时生效。真实模型请求次数为 0。

### 运行策略记录

run 目录的 `policy.json` 记录 `name`、`parameters`、可选的 `source` 和声明式模式。模式记录含 `launch_modes`、`rebalance_disabled`、`effects`、`exact_matches` 和 `dispose_modes`，局部模式按规则名记录。`predict_defaults` 按规则名保存自定义预测的候选默认值。`effects` 记录工具映射、默认模式与是否绑定端侧函数。`parameters` 用 Decision 名保存全局参数，用 `<rule_name>/<decision>` 保存局部参数。声明的 `predict.draft` 和 `extent` 边界也保存在对应局部参数中，续跑时沿用。control plane 在 Agent 连接后用同目录临时文件发布记录，之后才接受本轮输入。

续聊按上次记录的名称从当前策略目录编译，并应用记录的参数及声明式模式。旧记录缺少对应模式时使用当前 YAML 的绑定。声明式 `select` 记录有效的 `max_active_candidates` 和 `order`（包括默认值）；自定义 `select` 配置上限时，记录该上限并将函数参数放在同一项的 `policy_config` 下。迁移到声明式策略时，旧记录中的 `max_chances` 也可作为上限读取；未记录顺序时使用当前 YAML 的顺序。显式 `--policy` 使用所选策略的当前参数。旧格式仍可提取名称、来源和参数；缺少记录的运行使用正常的策略选择。

独立 `policy` 示例的显式编译与求值接口如下。

```rust
use std::path::Path;
use ascout::control_plane::policy::{Decision, PolicyEngine};
use serde_json::json;

let engine = PolicyEngine::default();
let policy = engine.compile(Path::new("assets/policy/coding/policy.yaml"))?;
let result = engine.evaluate(&policy, Decision::Extent, Some("model_explore"), &json!({
    "process_state": {"steps_completed": 12, "phase": "model_inference", "result_facts": {}, "semantic_facts": {}}
}))?;
assert_eq!(result, "stop");
# Ok::<(), std::io::Error>(())
```

可运行示例（输出目录请自行选择）：

```sh
cargo run --example policy -- compile assets/policy/coding/policy.yaml /tmp/opencode/policy.json
printf '%s\n' '{"process_state":{"steps_completed":12,"phase":"model_inference","result_facts":{},"semantic_facts":{}}}' | cargo run --example policy -- evaluate /tmp/opencode/policy.json model_explore/extent -
```

`evaluate` 的输入文件参数可以写成 `-`，此时从标准输入读取一份不超过 1 MiB 的 JSON；供 Pi 等接入进程直接传递本次 Decision 数据，不必先落临时文件。

第一条命令输出内容摘要并写入编译产物；第二条命令应输出 `"stop"`。将 `model_explore` 中的 `max_steps` 改成 `13` 后重新编译，同一输入会返回 `"continue"`。仅修改原始源码、没有重新编译，不会影响已生成产物。

## 2. 首版 YAML 与调用约定

顶层必需字段为 `version: 1`、`language: python`、`files`、`fidelity: Best-effort`、`select`、`rebalance` 和 `rules`。可选 `runtime` 相对于启动 cwd 解析，可由 `ASCOUT_RUNTIME_CONFIG` 选择实际使用的 Runtime 配置。`requires` 和 `policy_model_grant` 均可省略。

`rules` 是有序列表。每项声明 Policy 内唯一的 `name`、`admit.include`、可选 `admit.exclude` 和 `admit.check`，以及 `predict`、`extent`、`match` 的绑定和可选的 `launch`、`effect`、`dispose`。用 `rules: []` 表达全程串行。单个初筛条目支持 `kind`、`name` 或 `names`，以及非负整数 `max_depth`。规则组可通过绑定同一 Python 入口复用算法，各组配置独立。

仓库自带 `coding`、`nle`、`pi-tool`、`policy` 和 `serial-baseline` 五份策略，均位于 `assets/policy/<name>/`。其中 `coding` 的 `model_explore` 在主线模型推理处直接准入，`bash_verification` 进一步用 Python 检查命令。`policy` 与 `serial-baseline` 使用空规则列表。

顶层 `select` 不可省略。声明式写法为 `select: {max_active_candidates: 6, order: shallowest_first}`；上限须为非负整数，`0` 不选任何 Chance，`order` 可省略也可设为 `fifo`。控制面按待选集合入队顺序处理 FIFO，浅层优先时同层仍为 FIFO；求值不调用 Python。自定义写法为 `select: {file: decisions.py, function: select}`，可加 `policy_config` 或 `max_active_candidates`，但不能同时声明 `order`。配置上限时，每轮返回的 Chance ID 数量不得超过剩余候选名额。名额检查在选择阶段按 Chance 计数，不改变后续 `predict` 对一个 Chance 可返回多个 Proposal 的契约。

每个 Python 函数绑定使用 `file`、`function`，可选 `policy_config` 和 `inputs`。固定草稿和只按轮次停止的规则可以直接声明：

```yaml
predict:
  draft: {model: provider/model, thinking: low}
extent: {max_steps: 5}
```

自定义 `predict` 可声明 `defaults: {model: provider/model, thinking: low, candidate_guidance: 'Inspect the relevant files.'}`。Rust 在验证 Proposal 时使用这些值补齐省略字段。显式字段优先，显式 `null` 清除该字段，沿用父分支模型或思考档位，或不添加指引。策略状态更新与预测结果一起返回时同样适用。

`dispose` 默认为 `promote_or_discard`，也可显式声明该值。Rust 直接在 `extent_reached` 返回空动作，在 `accepted` 返回 `Promote`，其他裁决返回 `Discard`。自定义 Python 绑定可按需选择部分交付或附带 `notification`。`notification` 是随 `Promote`、`Salvage` 或 `Yield` 交付的文本。`Compensate` 仍是目标设计，当前执行器尚不支持。

`predict.draft` 由控制面生成单条 Proposal，不调用 Python。`extent` 在端侧检查 `max_steps`（正的 JavaScript 安全整数）和 `stop_at`（`model_inference` 或 `tool_execution`）；任一命中就停止，不调用 Python。可只声明其中一个边界。需要按运行事实判断时，可加自定义函数：

```yaml
extent:
  max_steps: 5
  file: decisions.py
  function: extent
  inputs: [process_state.active_time]
```

```python
def extent(data, *, policy_config, capabilities):
    return "stop" if data["process_state"]["active_time"] >= 30 else "continue"
```

- 参数只传给对应函数；省略 `policy_config` 时传空映射。不支持全局参数、继承或覆盖。
- `inputs` 选择该类允许的可选输入；声明后调用方必须提供，未声明的数据被拒绝。
- `capabilities.model_complete(request)` 仅在宿主为本次 Decision 授权时可用。普通启动依据所选 Policy 的 `policy_model_grant` 构造该授权。声明 `requirements`、`outputs` 等尚未实现的 DSL 字段仍会报错。
- 顶层 `rebalance: false` 跳过控制面调度和输入构造。启用时配置 `file`、`function` 和可选的 `policy_config`。内置 `coding` 使用自定义函数，其余四份内置策略关闭。
- 局部 `effect` 可简写为一个模式（`block`、`allow`、`deny`、`stage`、`simulate`）或使用 `{tools: {tool_name: mode}, file: decisions.py, function: effect, default: block}`，其中 `file` 与 `function` 一起出现，其余字段可独立省略。Instrumentation 按工具映射、函数、默认模式的顺序查找。省略 `effect` 或 `default` 时使用 `block`。`allow` 仍受执行边界的 Runtime 隔离校验。
- 局部 `match` 接受 `{exact: tool_calls}`、`{exact: tool_output}` 或自定义 Python 绑定。精确匹配采用现有的真实结果及候选动作事实，不生成 Python 请求。自定义 `match.outcome: tool_output` 仍用于声明需要完整工具结果的 Python `match` 输入。
- Python 入口必须是模块顶层、未装饰的普通同步函数，能按上述形式调用；生成器和异步函数被拒绝。
- YAML 拒绝重复键（包括参数内部）、锚点、别名、tag、指令、merge key、多文档、非字符串键及非有限数值。只按 YAML 1.2 规则识别布尔值，不将 `yes`／`on` 当成布尔值。
- YAML 和全部声明源码分别限 1 MiB，文件最多 128 个，数据嵌套最多 32 层，整数限有符号 64 位。文件采用 UTF-8 文本；二进制资源尚不支持。
- 文件路径是 YAML 目录内规范化的相对路径，不接受绝对路径、`..`、`.`、空路径段、反斜线或 NUL。Python 模块路径必须是 ASCII 标识符，各级包的 `__init__.py` 必须显式列出。不允许覆盖标准库模块。声明文件逐级以目录 fd 和 `O_NOFOLLOW` 打开，拒绝符号链接和非普通文件；YAML 文件本身也不接受符号链接。传入的 YAML 上级目录属于调用方选择的根，不要求其全部祖先目录都不是符号链接。
- 本地 Python 模块按正常 import 和相对 import 规则加载。声明的文本资源可经包的 `pkgutil.get_data` 读取；不支持直接打开 `/policy/...` 或 `importlib.resources`。未声明文件不会回到作者工作区寻找。

## 3. 输入与输出范围

调用方负责准备已经授权、符合任务领域 schema 的事实快照，不能直接传 control plane 内部对象或未筛选的上下文。原型检查顶层字段、JSON 类型、必要进度事实、机会事实和选择成员资格等，不具备完整的领域 schema 注册与校验；这部分接入责任尚未自动化，不能声称任意嵌套 JSON 都是已授权的事实。

| 入口 | 必需顶层字段 | 可声明的可选字段 | 当前接受的输出 |
|---|---|---|---|
| `admit.check` | `op`、`state`、`contract_context` | 无 | 布尔值 |
| `select` | `frontier_view`、`scheduling_context` | 无 | 输入 Chance ID（字段名 `chance_id`） 的无重复有序子集 |
| `rebalance` | `active_view`、`paused_view`、`scheduling_context` | 无 | 输入 Branch 的 `pause`／`resume`／`preempt` 动作，每 Branch 最多一次 |
| `extent` | `process_state` | `process_state.hook_count`、`process_state.active_time`、`process_state.resource_counters`、`process_state.result_facts`、`process_state.semantic_facts` | `stop`／`continue` |
| `predict` | `chance_context`、`process_context`、`assumption_set`、`capability_context` | `history` | 显式 `abstain` 或非空 batch；可省略 `payload` 让候选自行推理 |
| `launch` | `chance_context`、`authority_state`、`candidate_view` | `scheduling_context` | 布尔值 |
| `effect` | `effect_descriptor`、`context` | 无 | `allow`、`deny`、`block`、`default`、`stage`、`simulate`，可附 `reason` |
| `match` | `proposal`、`evidence`、`match_context` | `outcome` | 四类 `verdict`，可附数字 `score` 和对象 `details` |
| `dispose` | `branch`、`resolution`、`context` | 无 | `Promote`、`Salvage`（未接受时须加 `Discard`）、`Yield` 或 `Discard`。`indeterminate`／`error`／`extent_reached` 可返回空动作列表 |

`op` 提供 `kind`、操作名称和端侧传入的上下文事实。`process_state` 至少包含非负整数 `steps_completed` 和字符串 `phase`。`frontier_view` 每项有 `chance_id`；active／paused 视图每项有 `branch_id`，集合不得重叠。`assumption_set` 是无重复的 `(chance_id, proposal_id)` 引用数组。

增量预测及外部效果协调器尚未接入。`stage`／`simulate` 在效果边界暂停并记录原因。引擎验证处置契约，控制面复核分支生命周期、等待点和 single-winner，Runtime 检查文件冲突后交付。`Salvage` 可以从验证裁决、范围暂停或抢占进入。任务级中断直接取消尚未提交的工作。

## 4. 执行与失败边界

默认使用 `/usr/bin/python3` 和 5 秒求值期限。可用 `ASCOUT_POLICY_PYTHON` 或 `PolicyEngine::new` 选择可信的 Python 解释器。Python 以清空的环境启动并拥有宿主账号的文件和网络权限。只加载可信的 Policy 源码。授权边界控制宿主提供的模型通道，Runtime 的 Branch 环境隔离独立配置。

每条 Policy 解释器 IPC 消息上限为 8 MiB，Policy 源码总大小上限仍为 1 MiB。失败、超时或取消撤销本次请求的授权，并解除等待能力响应的 Python 线程。其他请求继续执行。运行中的任意同步 Python 代码无法安全强制中断，持续占用线程会消耗执行容量。解释器退出后，下一次调用会重新建立进程。控制面关闭时回收自己的解释器。

## 5. 分支策略便签

控制面向每次 Policy 求值传入顶层 `data["policy_state"]` 对象。Select 和 Rebalance 使用 Authority 的便签，Predict 和 Launch 使用 Chance 所属分支的便签，Match 和 Dispose 使用正在结算的 Chance 父分支的便签。端侧 Decision 使用原有输入。

可返回 `{"result": <通常的结果>, "policy_state_patch": {"key": <JSON 值>}}`。控制面验证结果和补丁后，在工作结果有效时对目标分支按键写入。`null` 是普通值。便签的实际变更推进分支版本；基于旧版本的结果及其补丁一同被拒绝，即使便签已改回原值。Coding 的初始基线预测写入当前 task 标识，避免并发机会重复启动同一基线。分支创建时复制父分支便签，丢弃或归档时清理。

异步任务只登记与该任务有关的整数版本。验证记录 Authority 身份以及候选、父分支和 Chance 的版本；等待新事实的裁决复用同一组版本。Select、Rebalance 分别按 Chance 或分支过滤过期条目，保留未变更条目。Predict 允许真实动作并行推进：检查 Authority 身份、Runtime 能力和发起分支的角色、假设与便签版本，并要求 Chance 仍处于运行阶段。纯调度标记（例如 Launch 的尝试轮次）不推进 Chance 版本。

`dispose` 的 `authority_observations` 保留权威自身的完整 `read`／`bash` 结果；相同动作不再重复进入 `authority_history`。Coding 策略按动作完成时间合并两项输入来识别权威修改和验证；带 `source_branch_id` 的候选观测不算作权威自身执行的动作。

`delivered_results` 由控制面维护，记录 Yield 已排入交付和 Part 已应用回执的 Bash 结果，每分支保留最近 32 条。Coding 策略根据结构化命令、执行时间和退出码判断测试覆盖，通知标题只用于呈现。验证启动早于最新编辑时，不能覆盖该编辑。独立的候选实验继续以参考消息交付。

## Chance id 的当前实现

`select.scheduling_context` 提供只读调度事实。`active_candidate_count` 和 `active_branches` 包含仍参与投机的候选，`blocked_candidate_count` 是其中处于 `Blocked` 状态的数量。`pending_chance_count` 是处于 `Pending` 状态的 Chance 数量。`active_branches` 每项包含 `branch_id`、`chance_id`、`assumption_depth`、`status`、布尔值 `allow_promote`、可为空的 `speculation_kind` 和 `proposal_provenance`，以及 `active_tools` 数组。每个在途工具项包含 `tool_name` 和 `arguments`，与 `authority_active_tools` 同构。`frontier_view` 每个机会包含 `chance_id`、`assumption_depth`、命中的 `rule_name` 和 `speculation_kind`，后者例如 `model_inference` 或 `tool_execution`。

`launch.authority_state` 只包含 `branch_id`、`status`、`assumption_depth` 和 `turn_active`，父分支缺失时为 `{}`。`launch.candidate_view` 使用与 `select` 的 `active_branches` 相同的候选摘要。

`admit` 通过时 Tree 创建 Chance 并生成 `chance-<n>` 不透明 id；`select` 的 `frontier_view`、`predict` 的 `assumption_set`、`launch`/`predict` 的 `chance_context` 以及观察事件中的 `chance_id` 都使用这个 id。`branch_created` 携带 Branch 所属 Chance；初始权威 Branch 为 null。control plane 不再用 operation id 冒充 Chance id。

`extent` 与 `effect` 由 Instrumentation 的通用层在真实执行边界按同一编译 Policy 求值，并通过 `branch_suspended` 的原因让 control plane 记录 Blocked；自定义 `rebalance` 由 control plane 在 Tree 版本变化后求值并下发 pause/resume/preempt。control plane 不重复求值 extent/effect，因此没有其它接入形式的实现时，这两类 Decision 不会在 control plane 侧单独生效。

`extent` 仅在候选分支执行模型或工具前求值。`steps_completed` 从候选创建时的 0 开始，按完成的轮次递增。一轮包含一次模型推理及其所有工具调用，纯文本推理和注入的 `predicted_tool_calls` 批次各自单独计一轮。下一次模型推理求值前结清上一轮，同一轮内的工具之间计数保持不变。`phase` 表示下一动作类型。只有声明了相应 `inputs` 才提供进入边界的次数 `hook_count`、自创建以来的秒数 `active_time`、分类完成计数 `resource_counters`、最近完成动作摘要 `result_facts` 和 `semantic_facts` 中的下一动作类型、名称、参数及布尔值 `allow_promote`。全局晋升释放 `extent` 等待，权威分支跳过 `extent`。停止时分支报告 `extent_reached`，`resolve_pending` 或取消也可结束等待。

`admit` 的 `op` 提供动作标识、参数以及预测和权威状态。`admit.check` 还接收 `is_candidate`、`assumption_depth`、`steps_completed`、按工具名统计的成功与失败次数 `tool_counts`、最近最多 16 条已完成动作 `recent_actions`。工具执行摘要包含原调用 `arguments`，并用 `name` 和 `tool_name` 提供同一工具名。候选继承父分支的工具统计与最近动作，自己的步数从 0 开始。

`predict` 只在声明 `history` 时接收有界历史摘要，条数由声明中的 `max_entries` 限制。Python `match` 只在声明 `outcome` 时接收顶层实际结果。`dispose` 的 `candidate_results` 保留已经报告的工具标识、参数和详情。`effect` 仅在候选工具边界求值，隔离能力与 Policy 同时允许时才执行工具。`block` 挂起至放行、丢弃或清理。`rebalance` 按 Policy 返回的分支标识执行 pause、resume、preempt。

嵌套 Chance 使用它所属父 Branch 的真实执行和等待点来验证。内层 Full 可把候选状态合入仍处于投机的父环境，保留胜者 session 及其后代，并让胜者承接原父 Branch 的外层 Chance。Part 只把回执确认的结果交给原父 session，并抛弃内层候选及后代。两者都保留祖先未决 Proposal，且祖先否定仍会丢弃相应的投机延续。文件级结果依赖、暂停顺序和后端限制见 [Runtime 生命周期](runtime-lifecycle.md#full-与-part-接受)。

## 实现差距

每次求值新建 namespace 已被否定，替代机制未选，现有 bubblewrap 路径仍是未替换的原型。
control plane 入口仍内嵌 Pi 启动参数；目标是入口不内嵌产品启动参数，由 UI 提供，通道尚未实现。
读取阶段的轮次级权威历史更新、候选继承和旧候选取消时序尚未完成完整端到端验证。当前已验证 Policy 对伪造工具事件按 Authority 请求、Authority 实际输出和候选已见内容去重，并按文件范围裁剪部分重合读取。Coding 策略已删除字符数和结果项数限制。

## 配置目录与启动检查

control plane 从 `~/.config/ascout/config.toml` 读取 `policy_dir`、`runs_dir`、`default_policy` 与 `log_path`，默认分别为 `~/.local/share/ascout/policies`、`~/.local/share/ascout/runs`、`policy` 与 `~/.local/share/ascout/ascout.log`。仓库开发配置须显式指向本仓库 `assets/policy`。

入口为 `ascout-control-plane <pi-root> [--policy <name>]`，交互终端启动前允许改选；非交互不等待。新运行使用 tempfile 的操作系统随机目录名（`run-` 前缀），同一名字用作 run id 和 execution identity；在 `runs_dir` 下原子创建，不接受调用方传入运行目录。结束输出 run id；`runs` 列出已有目录名，`--resume <run-id>` 打开已完成运行的权威会话。

control plane 在 Runtime hello 后、启动 Agent 前做一次 Contract 检查。`requires.runtime_features` 对照 Runtime 的 `capabilities.features` 及既有 `branch_environment` 能力。模型以 `provider/model` 查询 Pi 的本地模型注册表，沿用 Agent 与 Policy provider 的配置目录和 `--models` 追加文件。宿主只查询模型定义，不发出推理或模型目录网络请求。缺少任一项时启动报错，当前原型统一采用严格要求。`runtime` 引用的 backend 身份仍与 `capabilities.backends` 对照。失败走既有 Adapter teardown。

主入口、回放入口和本地 fixture 均使用配置目录与 run id。回放通过 `--policy NAME` 选择执行策略。

`predict.chance_context` 携带工具参数，`process_context` 携带工作区路径 `workspace`、`observation`、`steps_completed`、`authority_active_tools` 和与 `select.scheduling_context.active_branches` 同构的 `active_branches`。策略可用 `history: {mode: transcript_tail, max_entries: 30}` 声明历史投影，或用 `match.outcome: tool_output` 声明真实输出。历史保留自定义消息的 `custom_type`，供 Policy 区分已交付的通知与普通消息。声明历史后，`dispose` 可读取有界的 `authority_history`，以及来自工具完成事实和已交付候选结果的 `authority_observations`；`match` 只判定裁决事实，不接收这两项历史。`authority_observations` 保留请求与输出，供 Policy 比较内容；`source_branch_id` 和 `action_id` 保存已交付候选结果的来源，仅供 Policy 和事件追溯，`notification` 是当时交付的文字。候选实验以 `Reference` 开头，按顺序重复 `Command` 和 `Output`，保留原 Bash 调用（含 heredoc 和过滤管道）及工具返回文本，结构化编辑显示原请求字段及结果。旧记录可能只有整个管道的输出，不能从聚合状态判断哪次写入成功，也不能恢复没有记录的文件差异。候选实验不进入权威验证。`rebalance` 的分支视图另提供 `started_at_ms`（毫秒整数）与 `speculation_kind`（`model_inference` 或 `tool_execution`）。`scheduling_context.authority_recent_actions` 复用有界的最近已完成动作摘要，包含 `timestamp_ms`、已知时的 `started_at_ms`、`tool_name`、`arguments` 和 `status`。`authority_active_tools` 仅列出正在运行的工具及其 `tool_name` 和 `arguments`。阶段识别和是否抢占由 Policy 决定。工具完成会刷新调度事实，即使分支状态没有变化。

`match` 和 `dispose` 的 `candidate_results` 为已完成动作提供 `action_id`、`action_kind`、`status`、`timestamp_ms` 和 `result`，已知时也包含 `started_at_ms`。工具项另提供工具名称、参数和相关详情，模型推理项的 `result.content` 可包含文本和思考内容。Policy 可用 `Salvage` 或 `Yield` 选择交付工具结果和成功的模型推理输出。模型项必须显式传入 `files: []`，`Yield` 的所有项均使用空文件列表。文件级 `Salvage` 仅交付 Runtime 回执确认的结果，即使原 Chance 已结束也可向原 Authority 结算停止的 不可晋升的候选，且无需改变 Chance 的赢家。

未被 `Select` 选中的 Chance 在 Authority 取值期间保持 `Pending`，`Fetching` 时仍计入可选前沿。`rebalance` 因此能看到等待的 Chance，并按策略抢占占用容量的 不可晋升的候选。容量释放后，`Select` 会重新评估等待的 Chance。调度状态未变化时只运行一次 `Select`，已经开始的 Authority 操作也只执行一次。如果 Authority 模型先完成且 Chance 没有候选，Chance 以 `Discarded(NotSelected)` 结算。模型和工具的结果裁决只等待仍可替换结果的候选；最后一个这样的候选退出后立即放行，不等待 不可晋升的候选或清理回执。

### Coding 策略的三阶段循环

`explore` 默认启动快模型候选，沿用 Authority 的 session 历史进行推理。活跃的探索候选会使同类预测弃权。失去晋升资格后，候选继续执行本轮剩余工具，在下一次模型推理前由 `extent` 停下。Authority 的下一轮可同时启动新的探索候选。运行中的候选仍可在下一次 Authority 模型边界或任务收尾时批量交付。不可晋升的候选达到 `extent_reached` 或结束当轮后，有待交付结果时可直接求值 `dispose`，不必等 Authority 进入下一轮；通知本身不放行仍有候选可替换结果的裁决。工具失败阈值、工作区进展和容量仍由 `rebalance` 处理。抢占后的 `dispose` 求值若因分支状态变化而过期，控制面用最新状态重新评估 `rebalance`。

`modify_early` 与 `modify_ready` 都可以在工作区有未验证修改时启动改后测试。默认 `predict` 把近期对话、工具动作及其输出片段和已知验证命令交给授权的辅助模型。只有模型明确预测下一步是验证并返回可解析的具体工作区命令时，才会预跑。也可通过 Policy 的 `predict.function` 选择 `predict_from_history`，直接使用历史中选定的工作区验证命令，选命令时无需调用模型。两种策略共用执行、匹配和交付。模型还可以判断剩余修改足够简单，允许快模型候选继续编辑。静态历史策略在没有启动测试且允许快模型修改时，只询问剩余修改的判断。同类候选或 Authority 验证在途时不重复启动。示例策略每次求值授权一笔 `deepseek/deepseek-flash` 请求，求值期限 10 秒，单笔模型请求期限 3.5 秒。`speculate_early_modify` 控制是否采纳快模型对剩余修改的判断，`early_modify_candidate_model` 和 `early_modify_candidate_thinking` 可覆盖候选设置。

Coding Policy 可追加 `allow_promote: false`、`environment_base: "initial"` 的 Proposal。它从触发机会分叉并自行选择验证命令，按需派生环境，不复制整仓。`extent` 使用 Proposal 的来源及步数决定何时停止，`dispose` 筛选已完成的 bash 输出，以通知形式交付，不能接受文件或晋升。

预测当前工作区的验证命令时，Policy 按时间顺序提供助手文本和最近一次已知验证之后的变更。历史命令即使掩盖了退出码，也可用于识别已知验证；裁决通过或失败则只接受可靠的退出码 0 或 1。无法识别为只读或验证的已结束 bash 调用保守地视为源文件变更。

局部 `launch` 支持 `eager`（默认）、`lazy`、`absent`。选中后 `eager` 不等 `predict` 就放行原调用；真实工具调用仍需按原流程先标记父环境。`lazy` 让候选先行，预测弃权、失败或无候选，以及候选全部被丢弃时，只放行一次原调用。`absent` 禁止放行；没有候选可用时取消等待的回合。三个模式均不经 Python worker。仍可用 `launch: {file: decisions.py, function: dynamic_launch, independent: true, policy_config: {...}}` 覆盖；`independent` 默认为 `false`，设为 `true` 时可在预测完成前求值。缺少真实依据而返回 `indeterminate` 仍可保留候选等待，不视为明确拒绝。加载时拒绝 `absent` 与 `Trajectory-equivalent` 的组合；当前原型仍只接受 `Best-effort`，完整的保真度推导与运行审计尚未实现。

基线分支独立选择验证命令并在完成验证后停止，Authority 的候选仍按原路径执行预测命令并停在下一次模型推理前。候选只有一个验证工具请求，且 Authority 实际发出的整批请求与之完全相同（包括命令、目录及环境准备、工具超时），才可通过完整接受转移原始工具结果和 Runtime 支持的文件效果。控制面在匹配前检查原等待点仍符合接受条件，并在提交时复查。匹配时测试仍在运行，Authority 等待其结果。验收失败时 Authority 运行自己的请求。探索候选若唯一的后续动作是相同的验证调用，且其模型输出只包含该调用，也能使用这条路径。

最后一次修改后的工作区验证覆盖当前命令或主验证命令时，无论测试通过还是失败，Authority 接下来的只读排查都回到 `explore`。调用错误不算完成验证。阶段识别也读取历史记录中旧版已经交付的验证通知。

Coding Policy 可在 Authority 的模型结果仍被挂起时，通过 `Salvage` 复用批次中的一项或多项已完成工具结果。Policy 根据候选已完成、正在执行的工具事实和 Authority 自己的 `tool_calls` 配对。直接 pytest 调用按原参数匹配，并且只能复用批次开头在候选中已执行的连续调用。结构化写入要求完全匹配，并检查同批读取的路径是否重叠，随后只合入所选文件。Authority 可以等待已经开始的匹配工具。

`ascout_policy.shell_observations` 只为可确认无副作用的字面 `&&` 列表提供部分复用。候选命中失败的前置段时直接返回失败结果。前置段成功时执行剩余段并在候选输出后拼接结果。命中末段时先执行前置段，成功才拼接候选输出。Pi 按 Policy 指定的参数执行并拼接。原型只识别有限的字面只读命令。

Runtime 在两端停放后执行文件合并。它先检查所有选中 scope 的冲突，通过后使用同一回滚日志发布。按结果指定的文件依赖使用精确文件列表。控制面按接受回执确认可交付的映射，Pi 使用 Authority 的调用 ID 返回结果。Runtime 明确拒绝或成功回滚时，Authority 继续原批次。发布结果不确定时，控制面停止交付。

`ascout_policy.verification` 识别测试、编译和类型检查命令，也支持 `-k`、单测、可静态确认的 `pytest.main` 和执行 pytest 的 `subprocess` 内联包装。阶段识别可用底层检查和目标范围判断历史命令是否覆盖当前工作，并识别已知的展示、缓存和临时目录包装。接管原始工具结果时使用实际调用参数进行精确匹配。当顺序命令或管道掩盖退出码时，策略用 `subcommands` 中的实际验证状态裁决。顺序命令读取该条命令的退出码，管道读取上游验证命令的 `PIPESTATUS`，展示命令的状态不计入裁决。所有预期检查都有完整记录且状态均为 `0` 时判为通过，状态仅含 `0` 和 `1` 且含 `1` 时判为失败。记录缺失、截断、出现其他状态或使用可能隐藏验证结果的内联 Python 时保持未知。其余命令继续使用 Bash 返回的数字退出码 `0` 或 `1`。

Policy 逐步解析验证命令的 `cd`，识别工作区绝对根路径及其可见子目录。策略对进入隐藏目录或离开工作区的比较验证弃权，原命令继续由 Authority 执行。`extent` 从 `process_state.semantic_facts.workspace` 读取工作区路径。结构化 `read` 的行比较统一使用工作区内的规范化路径。

工作区验证的候选可继续推理和修改。`Fail` 的预测工具结果本身说明命令失败，要求候选不要重跑该命令，并检查自己认为可能导致测试失败的源码。失败指引在 `bash_verification.predict.defaults.candidate_guidance` 使用同一措辞。`verification_pass` 显式清除模型、思考和候选指引默认值，继承权威推理设置。若从未修改文件，或最后一次修改之后已有成功的工作区验证，`extent` 会在新的验证命令前停止。修改后尚未通过验证的候选可以运行工作区测试。范围上限默认是 12 个完整轮次。

使用 Authority 模型的候选在 `accepted` 裁决下仍可 `Promote`。验证结果命中时，Pi 使用原生工具结果替换候选会话中的占位。快模型候选的 `Yield` 和 `Salvage` 使用 `files: []`，只交付适用的只读结果或诊断。

候选参考信息交付前，Policy 用 Authority 的历史建立只读索引。结构化 `read` 以文件路径和行号去重，可裁剪重叠区间。如果同一行原文冲突，候选批次中该文件的所有结构化读取都不交付。判断冲突时只用 Authority 自己在当前文件版本取得的读取。Authority 的历史保持原样。

Pi 单次执行普通 Bash 调用。对于单工具批次中的权威 Bash 调用，启用 `bash_verification` 时，Pi 可在顶层 `&&`、`;` 或换行处分段。`ascout_policy.verification_split` 只接受可静态确认的简单命令和引用了结束标记的 heredoc。含 shell 状态变更、控制结构、后台任务或其他无法确认语义的调用仍整条执行。

Pi 先经过 effect 检查并执行前段，随后以已更新的工作区为基础，为验证段申请准入。`&&` 前段失败时直接返回。两段共用原调用的超时预算，对模型保留同一个工具调用 ID。候选收到前段真实输出和后段预测结果，权威实际结果含两段输出及 Runtime 提供的子命令记录。准入、裁决和策略历史使用后段参数及其实际结果。

Policy 用整条候选命令和完整输出去重。含未请求验证且无法安全分离的候选输出留在候选历史。候选修改后的实验仍走 `Reference` 交付。Policy 的文本过滤会跳过可识别的环境变量倾倒和凭证变量查询。
