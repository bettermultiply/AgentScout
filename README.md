# AScout

AScout（Agent Scout）是面向 Agent 投机执行的通用底座，位于投机策略与执行机制之间：Policy 只需设计和组合投机策略，不必关心底层实现；Runtime 提供隔离、状态派生与效果边界，不与特定算法耦合。

每个 Session 在控制面对应一棵 Speculative Tree。在 `pending-result boundary` 处，Authority 主线继续执行，Candidate 分支则基于不同 Proposal 提前推进；验证后由持有裁决权限的主体至多接受一个胜者（`Promote` 接替主延续，或 `Salvage` 移交部分成果），其余分支通过 `Discard` 停止并清理。

## 仓库状态

当前仓库提供一个按 control plane 所有权实现的原型，覆盖 **Instrumentation → control plane → runtime proxy → Runtime** 完整控制链路：

- **control plane（Rust）**：持有 Speculative Tree 与 Branch 状态，编排 Policy Engine、Gateway、UI Projection、Ledger 及外部观察，支持前台 TUI 与浏览器 WebUI。
- **Agent 接入（Pi）**：以 Pi 作为首个 Product Integration 原型，经进程内 ASC-Proxy 对接控制与执行双通道，支持工具调用与模型推理投机。
- **Runtime 与 Backend**：提供文件系统 Backend（overlay / btrfs 数据面、namespace holder、cgroup 冻结）及进程隔离，Firecracker 与 NLE 验证 workload 作为独立 Backend 接入。
- **当前边界**：Pi 与 NLE 是首个接入和验证载体，不属于 AScout 核心语义；完整嵌套端到端覆盖、跨组件故障恢复与通用 Agent 产品接入仍在完善中，具体见 [首要验证 Workload](docs/development/reference-workload.md) 与 [文件系统 Backend 状态](docs/fs-backend/current-state.md)。

## 快速开始

### 1. 构建与安装

```sh
make
PI_ROOT=/path/to/pi make install
```

`make install` 会把安装配置写入 Pi 根目录，并在 `~/.config/ascout/config.toml` 生成默认配置与仓库自带 Policy。卸载使用 `make uninstall`，彻底清理配置与运行记录使用 `make purge`（均会拒绝清理被 `run.lock` 锁定的活跃运行）。

### 2. 配置

默认配置文件为 `~/.config/ascout/config.toml`（也可从 `config.example.toml` 复制）：

```toml
policy_dir = "~/.local/share/ascout/policies"
runs_dir = "~/.local/share/ascout/runs"
default_policy = "coding"
log_path = "~/.local/share/ascout/ascout.log"
```

- **仓库内调试策略**：可将 `policy_dir` 设为本仓库 `assets/policy` 的绝对路径；每份 Policy 为包含 `policy.yaml` 和 `decisions.py` 的子目录（求值依赖 Linux 与 Python 3）。
- **模型配置**：通过 `--model <provider>/<model>` 指定模型，认证复用 Pi 配置目录（查找顺序：`PI_CODING_AGENT_DIR` → 配置项 `models` 所在目录 → `~/.pi/agent`；`--models <file>` 可追加 provider）。
- **系统运行日志**：`log_path` 写入固定格式 UTF-8 逐行日志，启动时无法打开即拒绝启动，不做轮转。

### 3. 运行与交互

```sh
# 在当前项目目录启动并开启浏览器 Web UI（只绑定 loopback）
ascout --web

# 指定工作区、Web 地址、Policy 或手动 Runtime 配置
ascout --cwd /path/to/project --web 127.0.0.1:8080 --policy coding
ascout /path/to/pi --runtime-config /path/to/runtime.toml --policy pi-tool

# 连接已独立运行的本机或远程 Runtime
ascout /path/to/pi --runtime-endpoint 127.0.0.1:4321 --policy pi-tool

# 查看历史运行或续聊已结束的权威会话
ascout runs
ascout --resume <run-id>
```

> Runtime 托管模式由 control plane 启动本机 Adapter；常驻或远程模式由 Adapter 监听 `--listen`（或 TOML 的 `listen`），control plane 使用 `--runtime-endpoint`、`runtime_endpoint` 或 `ASCOUT_RUNTIME_ENDPOINT` 主动连接。`--single-session` 仅用于托管的短生命周期 Adapter。

> 也可通过 `PI_ROOT`、`ASCOUT_PI_ROOT` 或 `ASCOUT_RUNTIME_CONFIG` 指定路径；日常使用普通 `filesystem` 后端时无需手写 `runtime.toml`。

- **WebUI**：左侧为主对话权威窗口，右侧为可隐藏的只读投机树与分支详情面板，详见 [control plane WebUI](docs/development/web-ui.md)。
- **TUI 快捷键**：`/ascout` 查看当前 Tree 与分支详情，`/events` 查看事件记录，`Esc` 返回主对话，`↑/↓` 滚动；`Ctrl-C` 中断当前 task 并保留会话，`Ctrl-D` 请求收尾退出。

### 4. Policy 独立编译与回放验收

```sh
# 独立编译与求值 Policy
cargo run --example policy -- compile assets/policy/coding/policy.yaml /tmp/opencode/policy.json
printf '%s\n' '{"process_state":{"steps_completed":12,"phase":"model_inference","result_facts":{},"semantic_facts":{}}}' \
  | cargo run --example policy -- evaluate /tmp/opencode/policy.json model_explore/extent -

# 从已有运行读取模型输出进行系统外回放（不调用真实模型）
node tools/replay/run.ts /path/to/source-run ../pi --runtime-config /path/to/runtime.toml --web 127.0.0.1:8080
node tools/replay/verify/b1.ts
node tools/replay/verify/b1-pi.ts
```

详见 [回放工具](tools/replay/README.md)、[OpenTelemetry 追踪](docs/usage/tracing.md) 与 [NLE 试用指南](docs/usage/try-speculation.md)。

## 文档导航

文档以 [心智模型](docs/mental-model.md) 为唯一概念根文档，完整索引见 [文档导航](docs/index.md)：

- [心智模型](docs/mental-model.md)：项目定位、核心动机、工作与支撑模型鸟瞰
- [设计模型](docs/design-model.md)：Policy / Mechanism / Runtime 抽象分层与跨领域约束
- [一级架构](docs/architecture.md)：三侧责任边界、控制闭环与代码模块结构
- [Branch 语义设计](docs/design/branch-semantics.md)：树结构、状态机与裁决语义
- [术语表](docs/design/glossary.md)：标准术语定义与出处
- [开发决策](docs/development/decisions.md)
