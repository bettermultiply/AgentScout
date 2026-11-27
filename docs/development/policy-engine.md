# Policy Engine 原型

本文记录当前代码，不替代 [Policy Engine 目标语义](../design/control-plane/policy-engine.md)。

当前首版范围：一个 session 对应一个 AScoutAgent 和一棵树，同一 session 加载的 Policy 固定，多轮 task 使用同一份 Policy，不实现运行期间修改或切换。端侧交付、异步求值及保存／恢复必须保持该 Policy 一致；本轮仅收敛文档，不宣称代码已全部对齐。

长期设计保留 Policy 修改能力；切换时机及活动 Chance 如何使用旧／新 Policy 留到后续支持该能力时确定，不再作为首版待定或阻塞项。已有编译产物、留档与恢复验证不证明运行期间修改已支持。

## 1. 已实现的路径

### 求值进程

控制面每个 Policy Engine 复用一个 Python 进程。编译固定来源文件并检查语法、入口及函数签名。启动时加载模块，后续调用普通同步函数。Instrumentation 在本地匹配 `admit.opportunity_pass.rules`，其余三个端侧 Decision 使用同一份 Python runner，在 Agent 宿主上复用一个进程，由 Pi 的 `packages/pi-integration/src/policy-worker.ts` 管理。

宿主在标准输入发送逐行 JSON，Python 通过独立的协议输出返回带长度前缀的 JSON 帧。请求 ID 区分各求值和能力往返。Python 为普通求值和有模型授权的求值分别保留 4 与 16 个线程，各最多接收 32 个未完成请求。模型等待在后台线程进行，普通决策可以同时完成。函数输入和配置为每次调用独有的数据，禁止通过模块全局变量跨请求保存状态。

### Django 原仓离线回放

同一份 `run-S90Enb` 归档 Policy、prompt 和工具参数，在干净 Django 基线、原 Python 3.9 环境、真实 Pi 工具和 FilesystemBackend 上，用回环假模型交错运行优化前／最终 release，各 3 轮。Chance 3/4 合并的 `Chance start → candidate action_started` 中位数为 113 → 30 ms（范围 111–115 → 29–69 ms），到假 provider HTTP 接收为 115.9 → 32.9 ms（113.4–118.0 → 31.1–71.4 ms）。六轮各有两次 Promote，两条目标命令各通过 501 个测试，工作区 diff 与归档一致；真实外部模型请求为 0。

原在线账本的 309/310 ms 未复现：`branch_ready → model action_started` 原为 231–234 ms，离线基线为 41–43 ms、最终为 0 ms（账本毫秒精度）。因此不能用本次 A/B 解释旧运行中该段多出的约 190 ms。小 fixture 的空闲后中位数 104 → 23 ms 则是独立样本，不是 Django 数据。逐次事件、校验、环境和复现脚本见 `/var/tmp/ascout-django-ab.niPBkd/`；复跑：`bash /var/tmp/ascout-django-ab.niPBkd/run-pairs.sh rerun-$(date +%s)`。

### 候选会话与环境

`select`、`predict` 与 `launch` 只在控制面求值。控制面创建 Proposal 和候选后立即发送 `StartCandidate`；候选到达第一个需要环境的工具时等待 `bind_environment`。选中的工具机会在放行父工具前记录一次只读增量标记，候选从该标记建立环境。候选没有调用工具时，可直接丢弃、移交通知或在 Full 接受时继承父环境。

### Instrumentation predictor 事实与准入顺序修复（2026-11-16）

依据 `docs/design/policy-decisions.md` §2.1，`has_predictor` 是粗筛之前已有的“对该结果可用的预测手段”事实，粗筛本身不做预测。`CompiledPolicy` 要求十个函数绑定完整。所有 `predict` 均由 control plane 求值。当前没有另一个按操作类别声明 predictor 的注册表或配置。

因此 `Interposer.hasPredictor(branch)` 只读取 control plane 已交付的 `has_predictor` 事实，不调用任何 Decision，不依赖 `op` 或 `admit` 的结果；模型和工具 Hook 都先由该事实填充 `op.has_predictor`，再执行既有 `beforeAction`。工具入口同时保留原本查询时已有的 `authority` 事实，传入真正的准入输入。`admit` 仍决定当前具体操作是否值得作为入口；`predict` 仍决定当前输入能否产生 Proposal，允许空集合后走权威路径。可调用入口不承诺非空预测或预测正确性，不能把当前完整 Policy 总有 predict 绑定误解为对所有操作强制投机。未来若需按操作声明更细的预测能力，应先确认设计，不能在此修复中添加配置或工具白名单。

原实现通过 `admit.opportunity_pass` 计算 `has_predictor`，构成循环依赖；模型首次请求和工具首次调用都可复现。修复没有改示例 Policy、预测算法、默认配置、control plane 裁决、single-winner 或 commit/discard，没有捕获并转换 Policy 异常。已交付 Policy 的继承、恢复和清理直接决定该事实，无额外缓存。

回归 `tests/predictor-fact.mjs` 覆盖已交付的 predictor 事实、查表准入、Python 可行性判断，以及继承、恢复和清理。交付的端侧 runner 只绑定 `admit.feasibility_pass`、`extent` 和 `effect`。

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

### 正常运行的 Policy 留档（2026-11-13）

control plane 在启动 Adapter 前保存 run 内 `policy.json`，复用 `CompiledPolicy` artifact。它包含同次编译读取的原 YAML 文本、原来源绝对路径、`files` 声明的完整 UTF-8 源码/资源、所有 Decision 绑定和配置、Python 标识、digest，以及 Runtime 引用按启动工作目录解析的路径。不是加载完成后重新读取外部文件；`files` 中的包与相对 import 继续由既有内嵌 source loader 解析。源码在编译期间逐个读取，不承诺外部多文件编辑的事务快照。

保存使用同目录私有临时文件、sync 和不覆盖发布；失败明确返回错误，不启动 Adapter。已有 `policy.json` 的普通启动拒绝覆盖。保存成功但后续基础设施启动失败会留下完整 artifact，不自动删除运行资料。`CompiledPolicy::load` 校验既有 executable digest，Tree 的原生 Policy binding 另外绑定 artifact 字节 SHA-256；YAML/来源元数据不改变原 Decision digest 算法。

普通启动也拒绝含原生 session/events、recovery 或 Agent socket 的已有运行目录。恢复的完整文件摘要校验和反序列化使用同一份字节，不二次读取产物。写入／发布失败不留下半份目标文件；发布后目录同步失败时完整文件可能已经存在，仍报告失败，不启动 Adapter。示例 compile 的输出文件必须尚不存在，重新编译使用新输出路径；仅含 basename 的输出路径仍可使用。

`--resume` 无 Policy 参数时读取 run 内 artifact，不重新编译外部源。有显式 Policy 参数时先编译核对 digest，仍使用留档版本；artifact 存在但损坏或绑定不符直接失败。artifact 缺失时要求显式提供 YAML，原 digest 与 Runtime 路径/内容检查通过才保存补充的 artifact，不回退默认策略。现有无 `policy_model_grant` 的产物仍可按原摘要加载。

Runtime 环境变量仍是显式覆盖入口；恢复未指定时使用保存的 Runtime binding，照旧校验路径、内容和能力。普通启动的 Policy Runtime 相对路径仍按启动 cwd 解析，artifact 中另存解析路径，避免误改为 run 目录或 YAML 目录。Runtime 配置文件及环境仍需保留；本轮不复制完整 Runtime。自包含范围为 YAML 与已声明文件，不包括 Python 可执行文件、标准库、动态库、第三方服务或未声明动态依赖。

验证：`cargo check --all-targets`、`cargo build --bins --example policy`、当时的 Policy 集成检查（1/1）、Policy 模块已有测试（3/3）、`node --test tests/recovery-active.mjs`（4/4）通过，无真实模型请求。手构造 `/tmp/opencode/check-policy-record.py` 验证原 YAML/源码逐字一致、声明包相对导入、源删除后求值、已有 artifact 不覆盖及临时文件清理；删除 `/tmp/opencode/recovery-active-owpWLQ/policy` 后不传 Policy/Runtime 覆盖，真实恢复并再次保存通过；追加验证 artifact 篡改、缺失、显式策略 digest 变化、已有运行保护与源码缺失时不发布 artifact/不启动基础设施均通过，最终证据 `/tmp/opencode/policy-record-o7sd7v9d`。该脚本前两轮在恢复握手完成前请求 Shutdown 超时，最终等待本轮 recovery_loaded 后通过；不据此声称启动期退出竞态已修复。

接续独立验证：`cargo test --lib control_plane` 首次 25/26，一项手构造 `CompiledPolicy` fixture 缺少新必需字段；只补齐三个字段后 26/26，无新增测试或兼容默认值。当时的 Policy 集成检查 1/1；`node --test tests/recovery-active.mjs tests/recovery-filesystem.mjs` 5/5（真实 Pi/NLE/FS 与本地假模型）。`python3 /tmp/opencode/policy-save-check.py` 在首个隔离进程调用时（作者文件已读取、编译尚未返回）刻意改写原 YAML 与包脚本，保存内容仍逐字等于实际加载版本；删除整个源码目录后求值、十个绑定、来源、相对 Runtime 解析、basename 输出、重复保存不覆盖、发布失败清理、缺少文件和损坏摘要拒绝均通过，证据 `/tmp/opencode/policy-save-check-79vgyts5`。第一次该手工检查漏传现有必需的 `hook_count` 而失败，补齐输入后通过，未修改生产输入校验。

`python3 /tmp/opencode/policy-cli-check.py` 通过真实正常启动→主动保存→删除外部 Policy 目录→不传 Policy 默认恢复；完整文件绑定摘要、已有 run 保护、显式不同 Policy 拒绝、缺失 artifact 明确报错及显式补充、篡改拒绝、进程退出均通过，证据 `/tmp/opencode/policy-cli-check-4zcbwh9l`。此检查只配置不可连接的本地假模型端点，不发送 prompt 或模型请求；不代表完整交互回放已实现。

```rust
use std::path::Path;
use ascout::control_plane::policy::{Decision, PolicyEngine};
use serde_json::json;

let engine = PolicyEngine::default();
let policy = engine.compile(Path::new("assets/policy/policy/policy.yaml"))?;
let result = engine.evaluate(&policy, Decision::Extent, &json!({
    "process_state": {"steps_completed": 5, "hook_count": 5, "phase": "reasoning"}
}))?;
assert_eq!(result, "stop");
# Ok::<(), std::io::Error>(())
```

可运行示例（输出目录请自行选择）：

```sh
cargo run --example policy -- compile assets/policy/policy/policy.yaml /tmp/opencode/policy.json
printf '%s\n' '{"process_state":{"steps_completed":5,"hook_count":5,"phase":"reasoning"}}' | cargo run --example policy -- evaluate /tmp/opencode/policy.json extent -
```

`evaluate` 的输入文件参数可以写成 `-`，此时从标准输入读取一份不超过 1 MiB 的 JSON；供 Pi 等接入进程直接传递本次 Decision 数据，不必先落临时文件。

第一条命令输出内容摘要并写入编译产物；第二条命令应输出 `"stop"`。将 YAML 中 `max_steps` 改成 `6` 后重新编译，同一输入会返回 `"continue"`。仅修改原始源码、没有重新编译，不会影响已生成产物。

## 2. 首版 YAML 与调用约定

本地默认策略见 `assets/policy/policy/policy.yaml` 和 `assets/policy/policy/decisions.py`。顶层必需字段是 `version: 1`、`language: python`、`files`、`fidelity: Best-effort`、`decisions`。可选顶层字段 `runtime` 指定该 Policy 使用的 Runtime 配置路径，路径按 control plane 当前工作目录解析；control plane 优先使用 `ASCOUT_RUNTIME_CONFIG` 覆盖。默认 `select` 的 `max_chances: 0` 不选择任何待选 Chance，保持普通执行。

### 本地策略目录（2026-11-14）

一份策略一个独立目录：`assets/policy/policy/`、`assets/policy/nle/`、`assets/policy/pi-tool/` 各自包含声明 `policy.yaml` 和算法 `decisions.py`。目录组织同时适用于示例和未来正式内置策略，当前三份策略均不成熟，整个 `assets/policy/` 暂不纳入 Git，克隆仓库后需另行准备本地文件，依赖它们的示例及现有测试也需要这些文件。

单个 `decisions.py` 是当前简单策略的组织方式，不限制 Engine 的多文件声明、包与相对导入能力。NLE 的观测预测与验证、Pi 工具示例的准入和抽样分别位于自己的算法文件；默认策略保留配置驱动的抽样分支及不选择 Chance 的行为。YAML 的声明文件仍相对 YAML 目录读取，Runtime 引用仍相对启动 cwd 解析。

现有默认声明的 `predict` 缺少算法要求的 `enum_values`，`match` 缺少 `value_type`；直接调用相应非空结果路径会报错，不能仅把 `max_chances` 改成正数就认为投机配置完整。默认输入样例也尚缺 `extent` 声明要求的 `hook_count`。本次仅整理目录与分离算法，保留声明内容和这些既有限制。

本轮验证：三份声明逐字迁移、三份策略均经真实 Engine 编译，NLE／Pi Runtime 路径仍绑定启动 cwd；301 组手构造输入比较拆分前后适用分支的输出及异常一致。现有候选顺序测试 1/1、Policy 集成测试 1/1、control plane 测试 26/26、恢复测试 5/5 通过，`cargo check --all-targets` 与 `cargo build --bins --example policy` 通过。恢复测试显式组合抽样预测与 NLE verifier，使用本地伪模型，无真实模型请求；测试与示例依赖本地未跟踪策略，不构成干净克隆后的自包含交付。

每个函数绑定使用 `file`、`function`，可选 `policy_config` 和 `inputs`：

```yaml
extent:
  file: decisions.py
  function: extent
  policy_config:
    max_steps: 5
  inputs: [process_state.active_time]
```

```python
def extent(data, *, policy_config, capabilities):
    return "stop" if data["process_state"]["steps_completed"] >= policy_config["max_steps"] else "continue"
```

- 参数只传给对应函数；省略 `policy_config` 时传空映射。不支持全局参数、继承或覆盖。
- `inputs` 选择该类允许的可选输入；声明后调用方必须提供，未声明的数据被拒绝。
- `capabilities.model_complete(request)` 仅在宿主为本次 Decision 授权时可用。普通启动依据所选 Policy 的 `policy_model_grant` 构造该授权。声明 `requirements`、`outputs` 等尚未实现的 DSL 字段仍会报错。
- 九类行为都必须显式绑定；不补系统默认函数。入口必须是模块顶层、未装饰的普通同步函数，能按上述形式调用；生成器和异步函数被拒绝。
- YAML 拒绝重复键（包括参数内部）、锚点、别名、tag、指令、merge key、多文档、非字符串键及非有限数值。只按 YAML 1.2 规则识别布尔值，不将 `yes`／`on` 当成布尔值。
- YAML 和全部声明源码分别限 1 MiB，文件最多 128 个，数据嵌套最多 32 层，整数限有符号 64 位。文件采用 UTF-8 文本；二进制资源尚不支持。
- 文件路径是 YAML 目录内规范化的相对路径，不接受绝对路径、`..`、`.`、空路径段、反斜线或 NUL。Python 模块路径必须是 ASCII 标识符，各级包的 `__init__.py` 必须显式列出。不允许覆盖标准库模块。声明文件逐级以目录 fd 和 `O_NOFOLLOW` 打开，拒绝符号链接和非普通文件；YAML 文件本身也不接受符号链接。传入的 YAML 上级目录属于调用方选择的根，不要求其全部祖先目录都不是符号链接。
- 本地 Python 模块按正常 import 和相对 import 规则加载。声明的文本资源可经包的 `pkgutil.get_data` 读取；不支持直接打开 `/policy/...` 或 `importlib.resources`。未声明文件不会回到作者工作区寻找。

## 3. 输入与输出范围

调用方负责准备已经授权、符合任务领域 schema 的事实快照，不能直接传 control plane 内部对象或未筛选的上下文。原型检查顶层字段、JSON 类型、必要进度事实、机会事实和选择成员资格等，不具备完整的领域 schema 注册与校验；这部分接入责任尚未自动化，不能声称任意嵌套 JSON 都是已授权的事实。

| 入口 | 必需顶层字段 | 可声明的可选字段 | 当前接受的输出 |
|---|---|---|---|
| `admit.opportunity_pass` | `op` | 无 | 布尔值 |
| `admit.feasibility_pass` | `op`、`state`、`contract_context` | 无 | 布尔值 |
| `select` | `frontier_view`、`scheduling_context` | 无 | 输入 Chance ID（字段名 `chance_id`） 的无重复有序子集 |
| `rebalance` | `active_view`、`paused_view`、`scheduling_context` | 无 | 输入 Branch 的 `pause`／`resume`／`preempt` 动作，每 Branch 最多一次 |
| `extent` | `process_state` | `process_state.hook_count`、`process_state.active_time`、`process_state.resource_counters`、`process_state.result_facts`、`process_state.semantic_facts` | `stop`／`continue` |
| `predict` | `chance_context`、`process_context`、`assumption_set`、`capability_context` | `history` | 显式 `abstain` 或非空 batch；可省略 `payload` 让候选自行推理 |
| `launch` | `chance_context`、`authority_state`、`candidate_view` | `scheduling_context` | 布尔值 |
| `effect` | `effect_descriptor`、`context` | 无 | `allow`、`deny`、`block`、`default`、`stage`、`simulate`，可附 `reason` |
| `match` | `proposal`、`evidence`、`match_context` | `outcome` | 四类 `verdict`，可附数字 `score` 和对象 `details` |
| `dispose` | `branch`、`resolution`、`context` | 无 | `Promote`、`Salvage`（未接受时须加 `Discard`）、`Yield` 或 `Discard`。`indeterminate`／`error`／`extent_reached` 可返回空动作列表 |

`op` 包含 `kind`、`produces_result`、`result_pending`、`has_predictor`；后三者是布尔值。`process_state` 至少包含非负整数 `steps_completed` 和字符串 `phase`。`frontier_view` 每项有 `chance_id`；active／paused 视图每项有 `branch_id`，集合不得重叠。`assumption_set` 是无重复的 `(chance_id, proposal_id)` 引用数组。

增量预测及外部效果协调器尚未接入。`stage`／`simulate` 在效果边界暂停并记录原因。引擎验证处置契约，控制面复核分支生命周期、等待点和 single-winner，Runtime 检查文件冲突后交付。`Salvage` 可以从验证裁决、范围暂停或抢占进入。任务级中断直接取消尚未提交的工作。

## 4. 执行与失败边界

默认使用 `/usr/bin/python3` 和 5 秒求值期限。可用 `ASCOUT_POLICY_PYTHON` 或 `PolicyEngine::new` 选择可信的 Python 解释器。Python 以清空的环境启动并拥有宿主账号的文件和网络权限。只加载可信的 Policy 源码。授权边界控制宿主提供的模型通道，Runtime 的 Branch 环境隔离独立配置。

每条 Policy 解释器 IPC 消息上限为 8 MiB，Policy 源码总大小上限仍为 1 MiB。失败、超时或取消撤销本次请求的授权，并解除等待能力响应的 Python 线程。其他请求继续执行。运行中的任意同步 Python 代码无法安全强制中断，持续占用线程会消耗执行容量。解释器退出后，下一次调用会重新建立进程。控制面关闭时回收自己的解释器。

## 5. 分支策略便签

控制面向每次 Policy 求值传入顶层 `data["policy_state"]` 对象。Select 和 Rebalance 使用 Authority 的便签，Predict 和 Launch 使用 Chance 所属分支的便签，Match 和 Dispose 使用正在结算的 Chance 父分支的便签。端侧 Decision 使用原有输入。

可返回 `{"result": <通常的结果>, "policy_state_patch": {"key": <JSON 值>}}`。控制面验证结果和补丁后，在工作结果有效时对目标分支按键写入。`null` 是普通值。便签的实际变更推进分支版本；基于旧版本的结果及其补丁一同被拒绝，即使便签已改回原值。Coding 的初始基线预测写入当前 task 标识，避免并发机会重复启动同一基线。分支创建时复制父分支便签，丢弃或归档时清理，`/pause` 随 Tree 保存并在恢复时加载。

异步任务只登记与该任务有关的整数版本。验证记录 Authority 身份以及候选、父分支和 Chance 的版本；等待新事实的裁决复用同一组版本。Select、Rebalance 分别按 Chance 或分支过滤过期条目，保留未变更条目。Predict 允许真实动作并行推进：检查 Authority 身份、Runtime 能力和发起分支的角色、假设与便签版本，并要求 Chance 仍处于运行阶段。纯调度标记（例如 Launch 的尝试轮次）不推进 Chance 版本。

`dispose` 的 `authority_observations` 保留权威自身的完整 `read`／`bash` 结果；相同动作不再重复进入 `authority_history`。Coding 策略按动作完成时间合并两项输入来识别权威修改和验证；带 `source_branch_id` 的候选观测不算作权威自身执行的动作。

`delivered_results` 由控制面维护，记录 Yield 已排入交付和 Part 已应用回执的 Bash 结果，每分支保留最近 32 条。Coding 策略根据结构化命令、执行时间和退出码判断测试覆盖，通知标题只用于呈现。验证启动早于最新编辑时，不能覆盖该编辑。独立的候选实验继续以参考消息交付。

旧 Python `opportunity_pass` 需迁为 YAML `rules`，空列表拒绝全部。每条规则的字段须全部相等，任一规则命中即通过。允许的字段为 `kind`、`name`、`authority`、`produces_result`、`result_pending`、`has_predictor`。更复杂的判断写在 `feasibility_pass`。旧 AST 格式的 `policy.json` 与当前编译产物不兼容，旧快照无法直接跨此版本恢复。

## Chance id 的当前实现

`select.scheduling_context` 提供只读调度事实。`active_candidate_count` 和 `active_branches` 包含仍参与投机的候选，`blocked_candidate_count` 是其中处于 `Blocked` 状态的数量。`pending_chance_count` 是处于 `Pending` 状态的 Chance 数量。`active_branches` 每项包含 `branch_id`、`chance_id`、`assumption_depth`、`status`、布尔值 `yield_only`、可为空的 `speculation_kind` 和 `proposal_provenance`，以及 `active_tools` 数组。每个在途工具项包含 `tool_name` 和 `arguments`，与 `authority_active_tools` 同构。`frontier_view` 每个机会也包含 `speculation_kind`，例如 `model_inference` 或 `tool_execution`。

`launch.authority_state` 只包含 `branch_id`、`status`、`assumption_depth` 和 `turn_active`，父分支缺失时为 `{}`。`launch.candidate_view` 使用与 `select` 的 `active_branches` 相同的候选摘要。

`admit` 通过时 Tree 创建 Chance 并生成 `chance-<n>` 不透明 id；`select` 的 `frontier_view`、`predict` 的 `assumption_set`、`launch`/`predict` 的 `chance_context` 以及观察事件中的 `chance_id` 都使用这个 id。`branch_created` 携带 Branch 所属 Chance；初始权威 Branch 为 null。control plane 不再用 operation id 冒充 Chance id。

`extent` 与 `effect` 由 Instrumentation 的通用层在真实执行边界按同一编译 Policy 求值，并通过 `branch_suspended` 的原因让 control plane 记录 Blocked；`rebalance` 由 control plane 在 Tree 版本变化后求值并下发 pause/resume/preempt。control plane 不重复求值 extent/effect，因此没有其它接入形式的实现时，这两类 Decision 不会在 control plane 侧单独生效。

`extent` 仅在候选分支执行模型或工具前求值。`steps_completed` 从候选创建时的 0 开始，按完成的轮次递增。一轮包含一次模型推理及其所有工具调用，纯文本推理和注入的 `predicted_tool_calls` 批次各自单独计一轮。下一次模型推理求值前结清上一轮，同一轮内的工具之间计数保持不变。`phase` 表示下一动作类型。只有声明了相应 `inputs` 才提供进入边界的次数 `hook_count`、自创建以来的秒数 `active_time`、分类完成计数 `resource_counters`、最近完成动作摘要 `result_facts` 和 `semantic_facts` 中的下一动作类型、名称、参数及布尔值 `yield_only`。已准入动作重连沿用原计数。全局晋升释放 `extent` 等待，权威分支跳过 `extent`。停止时分支报告 `extent_reached`，`resolve_pending` 或取消也可结束等待。

`admit` 的 `op` 提供动作标识、参数、结果是否待定，以及预测和权威状态。`admit.feasibility_pass` 还接收 `is_candidate`、`assumption_depth`、`steps_completed`、按工具名统计的成功与失败次数 `tool_counts`、最近最多 16 条已完成动作 `recent_actions`。候选继承父分支的工具统计与最近动作，自己的步数从 0 开始。保存与恢复保留这些值、未结清的轮次和 `yield_only` 状态。

`predict` 只在声明 `history` 时接收有界历史摘要，条数由声明中的 `max_entries` 限制。`match` 只在声明 `outcome` 时接收顶层实际结果。`dispose` 的 `candidate_results` 保留已经报告的工具标识、参数和详情。`effect` 仅在候选工具边界求值，隔离能力与 Policy 同时允许时才执行工具。`block` 挂起至放行、丢弃或清理。`rebalance` 按 Policy 返回的分支标识执行 pause、resume、preempt。

嵌套 Chance 使用它所属父 Branch 的真实执行和等待点来验证。内层 Full 可把候选状态合入仍处于投机的父环境，保留胜者 session 及其后代，并让胜者承接原父 Branch 的外层 Chance。Part 只把回执确认的结果交给原父 session，并抛弃内层候选及后代。两者都保留祖先未决 Proposal，且祖先否定仍会丢弃相应的投机延续。文件级结果依赖、暂停顺序和后端限制见 [Runtime 生命周期](runtime-lifecycle.md#full-与-part-接受)。

## 实现差距

每次求值新建 namespace 已被否定，替代机制未选，现有 bubblewrap 路径仍是未替换的原型。
control plane 入口仍内嵌 Pi 启动参数；目标是入口不内嵌产品启动参数，由 UI 提供，通道尚未实现。
读取阶段的轮次级权威历史更新、候选继承和旧候选取消时序尚未完成完整端到端验证。当前已验证 Policy 对伪造工具事件按 Authority 请求、Authority 实际输出和候选已见内容去重，并按文件范围裁剪部分重合读取。Coding 策略已删除字符数和结果项数限制。

## 配置目录与启动检查

control plane 从 `~/.config/ascout/config.toml` 读取 `policy_dir`、`runs_dir`、`default_policy` 与 `log_path`，默认分别为 `~/.local/share/ascout/policies`、`~/.local/share/ascout/runs`、`policy` 与 `~/.local/share/ascout/ascout.log`。仓库开发配置须显式指向本仓库 `assets/policy`。Policy 文件结构保持不变。

入口为 `ascout-control-plane <pi-root> [--policy <name>]`，交互终端启动前允许改选；非交互不等待。新运行使用 tempfile 的操作系统随机目录名（`run-` 前缀），同一名字用作 run id 和 execution identity；在 `runs_dir` 下原子创建，不接受调用方传入运行目录。结束输出 run id；`runs` 列出已有目录名，`--resume <run-id>` 恢复并检查保存的身份。

Policy 不新增 backend 列表。`PolicyEngine::confirm_backends` 读取该 Policy 已引用的 Runtime 配置，以单个 `backend` 或 `backends` 数组中各项的 `id` 对照 Runtime hello 的 `capabilities.backends`；没有引用 Runtime 或配置未声明 backend 时不检查。此检查不改变 Policy 摘要或编译产物结构。失败走既有 Adapter teardown。接口解析仍属于 Runtime，不构成环境保证验证。

调用方迁移：主入口、回放入口和五份本地 fixture 已切换到配置/session 路径，fixture 使用私有 HOME 配置、不写用户主目录。fixture 在启动 Runtime 前同步复制 workspace，消除 stderr 通知后的复制竞态。恢复中的 `launch evaluation: Broken pipe` 根因是缓存 worker 的 `--die-with-parent` 随创建线程退出杀死进程；由 Worker 的 Drop 负责清理后，新增线程退出回归测试通过（原实现先复现失败，日志 `/tmp/ascout-worker-before.log`）。最终 `cargo check --all-targets`、当时的 Rust 测试集 通过；`node --test tests/recovery-active.mjs tests/recovery-filesystem.mjs` 6/6 通过，日志 `/tmp/ascout-recovery-final.log`。回放新 session 必须选 `--policy NAME`，不加载源 session artifact；下游外部脚本仍需按新接口核查。

`predict.chance_context` 携带工具参数，`process_context` 携带工作区路径 `workspace`、`observation`、`steps_completed`、`authority_active_tools` 和与 `select.scheduling_context.active_branches` 同构的 `active_branches`。策略可用 `history: {mode: transcript_tail, max_entries: 30}` 声明历史投影，或用 `match.outcome: tool_output` 声明真实输出。历史保留自定义消息的 `custom_type`，供 Policy 区分已交付的通知与普通消息。声明历史后，`dispose` 可读取有界的 `authority_history`，以及来自工具完成事实和已交付候选结果的 `authority_observations`；`match` 只判定裁决事实，不接收这两项历史。`authority_observations` 保留请求与输出，供 Policy 比较内容；`source_branch_id` 和 `action_id` 保存已交付候选结果的来源，仅供 Policy 和事件追溯，`notification` 是当时交付的文字。候选实验以 `Reference` 开头，按顺序重复 `Command` 和 `Output`，保留原 Bash 调用（含 heredoc 和过滤管道）及工具返回文本，结构化编辑显示原请求字段及结果。旧记录可能只有整个管道的输出，不能从聚合状态判断哪次写入成功，也不能恢复没有记录的文件差异。候选实验不进入权威验证。`rebalance` 的分支视图另提供 `started_at_ms`（毫秒整数）与 `speculation_kind`（`model_inference` 或 `tool_execution`）。`scheduling_context.authority_recent_actions` 复用有界的最近已完成动作摘要，包含 `timestamp_ms`、已知时的 `started_at_ms`、`tool_name`、`arguments` 和 `status`。`authority_active_tools` 仅列出正在运行的工具及其 `tool_name` 和 `arguments`。阶段识别和是否抢占由 Policy 决定。工具完成会刷新调度事实，即使分支状态没有变化。

`match` 和 `dispose` 的 `candidate_results` 为已完成动作提供 `action_id`、`action_kind`、`status`、`timestamp_ms` 和 `result`，已知时也包含 `started_at_ms`。工具项另提供工具名称、参数和相关详情，模型推理项的 `result.content` 可包含文本和思考内容。Policy 可用 `Salvage` 或 `Yield` 选择交付工具结果和成功的模型推理输出。模型项必须显式传入 `files: []`，`Yield` 的所有项均使用空文件列表。文件级 `Salvage` 仅交付 Runtime 回执确认的结果，即使原 Chance 已结束也可向原 Authority 结算停止的 `yield_only` 候选，且无需改变 Chance 的赢家。

未被 `Select` 选中的 Chance 在 Authority 取值期间保持 `Pending`，`Fetching` 时仍计入可选前沿。`rebalance` 因此能看到等待的 Chance，并按策略抢占占用容量的 `yield_only` 候选。容量释放后，`Select` 会重新评估等待的 Chance。调度状态未变化时只运行一次 `Select`，已经开始的 Authority 操作也只执行一次。如果 Authority 模型先完成且 Chance 没有候选，Chance 以 `Discarded(NotSelected)` 结算。模型和工具的结果裁决只等待仍可替换结果的候选；最后一个这样的候选退出后立即放行，不等待 `yield_only` 候选或清理回执。

### Coding 策略的三阶段循环

`explore` 默认启动快模型候选，沿用 Authority 的 session 历史进行推理。活跃的探索候选会使同类预测弃权。进入 `yield_only` 后，候选继续执行本轮剩余工具，在下一次模型推理前由 `extent` 停下。Authority 的下一轮可同时启动新的探索候选。运行中的候选仍可在下一次 Authority 模型边界或任务收尾时批量交付。`yield_only` 候选达到 `extent_reached` 或结束当轮后，有待交付结果时可直接求值 `dispose`，不必等 Authority 进入下一轮；通知本身不放行仍有候选可替换结果的裁决。工具失败阈值、工作区进展和容量仍由 `rebalance` 处理。抢占后的 `dispose` 求值若因分支状态变化而过期，控制面用最新状态重新评估 `rebalance`。

`modify_early` 与 `modify_ready` 都可以在工作区有未验证修改时启动改后测试。默认 `predict` 把近期对话、工具动作及其输出片段和已知验证命令交给授权的辅助模型。只有模型明确预测下一步是验证并返回可解析的具体工作区命令时，才会预跑。也可通过 Policy 的 `predict.function` 选择 `predict_from_history`，直接使用历史中选定的工作区验证命令，选命令时无需调用模型。两种策略共用执行、匹配和交付。模型还可以判断剩余修改足够简单，允许快模型候选继续编辑。静态历史策略在没有启动测试且允许快模型修改时，只询问剩余修改的判断。同类候选或 Authority 验证在途时不重复启动。示例策略每次求值授权一笔 `deepseek/deepseek-flash` 请求，求值期限 10 秒，单笔模型请求期限 3.5 秒。`speculate_early_modify` 控制是否采纳快模型对剩余修改的判断，`early_modify_candidate_model` 和 `early_modify_candidate_thinking` 可覆盖候选设置。

Coding Policy 可追加 `yield_only: true`、`workspace_base: "initial"` 的 Proposal。它从触发机会分叉并自行选择验证命令，按需派生环境，不复制整仓。`extent` 使用 Proposal 的来源及步数决定何时停止，`dispose` 筛选已完成的 bash 输出，以通知形式交付，不能接受文件或晋升。

预测当前工作区的验证命令时，Policy 按时间顺序提供助手文本和最近一次已知验证之后的变更。历史命令即使掩盖了退出码，也可用于识别已知验证；裁决通过或失败则只接受可靠的退出码 0 或 1。无法识别为只读或验证的已结束 bash 调用保守地视为源文件变更。

Coding Policy 的 `launch` 恒为 `True`，控制面可在 `predict` 等待辅助模型时启动 Authority。当 `launch` 无需等待本次候选列表时，策略可用 `launch.independent: true` 声明允许并行。预测弃权或失败后，控制面仍会释放已启动 Authority 的结果等待点。

基线分支独立选择验证命令并在完成验证后停止，Authority 的候选仍按原路径执行预测命令并停在下一次模型推理前。候选只有一个验证工具请求，且 Authority 实际发出的整批请求与之完全相同（包括命令、目录及环境准备、工具超时），才可通过完整接受转移原始工具结果和 Runtime 支持的文件效果。控制面在匹配前检查原等待点仍符合接受条件，并在提交时复查。匹配时测试仍在运行，Authority 等待其结果。验收失败时 Authority 运行自己的请求。探索候选若唯一的后续动作是相同的验证调用，且其模型输出只包含该调用，也能使用这条路径。

最后一次修改后的工作区验证覆盖当前命令或主验证命令时，无论测试通过还是失败，Authority 接下来的只读排查都回到 `explore`。调用错误不算完成验证。阶段识别也读取历史记录中旧版已经交付的验证通知。

Coding Policy 可在 Authority 的模型结果仍被挂起时，通过 `Salvage` 复用批次中的一项或多项已完成工具结果。Policy 根据候选已完成、正在执行的工具事实和 Authority 自己的 `tool_calls` 配对。直接 pytest 调用按原参数匹配，并且只能复用批次开头在候选中已执行的连续调用。结构化写入要求完全匹配，并检查同批读取的路径是否重叠，随后只合入所选文件。Authority 可以等待已经开始的匹配工具。

`ascout_policy.shell_observations` 只为可确认无副作用的字面 `&&` 列表提供部分复用。候选命中失败的前置段时直接返回失败结果。前置段成功时执行剩余段并在候选输出后拼接结果。命中末段时先执行前置段，成功才拼接候选输出。Pi 按 Policy 指定的参数执行并拼接。原型只识别有限的字面只读命令。

Runtime 在两端停放后执行文件合并。它先检查所有选中 scope 的冲突，通过后使用同一回滚日志发布。按结果指定的文件依赖使用精确文件列表。控制面按接受回执确认可交付的映射，Pi 使用 Authority 的调用 ID 返回结果。Runtime 明确拒绝或成功回滚时，Authority 继续原批次。发布结果不确定时，控制面停止交付。

`ascout_policy.verification` 识别测试、编译和类型检查命令，也支持 `-k`、单测、可静态确认的 `pytest.main` 和执行 pytest 的 `subprocess` 内联包装。阶段识别可用底层检查和目标范围判断历史命令是否覆盖当前工作，并识别已知的展示、缓存和临时目录包装。接管原始工具结果时使用实际调用参数进行精确匹配。验证命令的退出码被掩盖时，历史识别仍可提取其中的检查命令，但结果不参与验证匹配或已完成验证的判定。其余结果只接受数字退出码 `0` 或 `1`，其他值不计为已完成验证。

Policy 逐步解析验证命令的 `cd`，识别工作区绝对根路径及其可见子目录。策略对进入隐藏目录或离开工作区的比较验证弃权，原命令继续由 Authority 执行。`extent` 从 `process_state.semantic_facts.workspace` 读取工作区路径。结构化 `read` 的行比较统一使用工作区内的规范化路径。

工作区验证的候选可继续推理和修改。`Fail` 的预测工具结果本身说明命令失败，要求候选不要重跑该命令，并检查自己认为可能导致测试失败的源码。默认 `fail_candidate_guidance` 使用同一措辞。若从未修改文件，或最后一次修改之后已有成功的工作区验证，`extent` 会在新的验证命令前停止。修改后尚未通过验证的候选可以运行工作区测试。范围上限默认是 12 个完整轮次。

使用 Authority 模型的候选在 `accepted` 裁决下仍可 `Promote`。验证结果命中时，Pi 使用原生工具结果替换候选会话中的占位。快模型候选的 `Yield` 和 `Salvage` 使用 `files: []`，只交付适用的只读结果或诊断。

候选参考信息交付前，Policy 用 Authority 的历史建立只读索引。结构化 `read` 以文件路径和行号去重，可裁剪重叠区间。如果同一行原文冲突，候选批次中该文件的所有结构化读取都不交付。判断冲突时只用 Authority 自己在当前文件版本取得的读取。Authority 的历史保持原样。

Pi 原样执行 Bash 命令。Policy 用整条命令和完整输出去重。含未请求验证且无法安全分离的候选输出留在候选历史。候选修改后的实验仍走 `Reference` 交付。Policy 的文本过滤会跳过可识别的环境变量倾倒和凭证变量查询。
