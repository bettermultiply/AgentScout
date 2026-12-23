# AScout

AScout（Agent Scout）是面向 Agent 投机执行的通用底座，位于投机策略与执行机制之间：Policy 只需设计和组合投机策略，不必关心底层实现；Runtime 提供隔离、状态派生与效果边界，不与特定算法耦合。

每个 Session 在控制面对应一棵 Speculative Tree。在 `pending-result boundary` 处，Authority 主线继续执行，Candidate 分支则基于不同 Proposal 提前推进；验证后由持有裁决权限的主体至多接受一个胜者（`Promote` 接替主延续，或 `Salvage` 移交部分成果），其余分支通过 `Discard` 停止并清理。

## 仓库状态

当前仓库提供一个按 control plane 所有权实现的原型，覆盖 **Instrumentation → control plane → runtime proxy → Runtime** 完整控制链路：

- **control plane（Rust）**：持有 Speculative Tree 与 Branch 状态，编排 Policy Engine、Gateway、UI Projection、Ledger 及外部观察，支持前台 TUI 与浏览器 WebUI。
- **Agent 接入（Pi）**：以 Pi 作为首个 Product Integration 原型，经进程内 ASC-Proxy 对接控制与执行双通道，支持工具调用与模型推理投机。
- **Runtime 与 Backend**：提供文件系统 Backend（overlay / btrfs 数据面、namespace holder、cgroup 冻结）及进程隔离，Firecracker 与 NLE 验证 workload 作为独立 Backend 接入。
- **当前边界**：Pi 与 NLE 是首个接入和验证载体，不属于 AScout 核心语义；完整嵌套端到端覆盖、跨组件故障恢复与通用 Agent 产品接入仍在完善中，文件系统测试与环境注意见 [文件系统测试](docs/fs-backend/testing.md)。

## 快速开始（Linux x86_64）

### 1. 一键安装

前置运行依赖：`node`、`python3`、`btrfs-progs`、`util-linux`（无需 Rust 工具链）。

```sh
curl -fsSL https://raw.githubusercontent.com/bettermultiply/AgentScout/main/scripts/install.sh | sh
```

安装脚本会自动下载并校验最新 Release 预编译包，将用户入口 `ascout` 安装至 `~/.local/bin`，将特权 Runtime 组件安装至 `/usr/local/bin` 并配置 `ascout-runtime.service`（自动管理 `/run/ascout` 与 `/var/lib/ascout/fs-state`），同时在 `~/.local/share/ascout/pi` 内置隔离版本的 Pi 运行时。

### 2. 启动与交互

进入目标项目目录后直接运行：

```sh
ascout doctor          # 检查 Runtime 服务、依赖、Pi 与认证状态
ascout                 # 启动前台 TUI（自动连接默认 /run/ascout/runtime.sock）
ascout --web           # 启动并自动打开浏览器 WebUI（默认 127.0.0.1:8080，冲突自动顺延端口）
ascout runs            # 查看历史运行
ascout --resume <id>   # 恢复指定历史运行
```

- **认证与状态隔离**：AScout 将 Pi 的会话、设置与扩展隔离在 `~/.local/share/ascout/pi-agent`；模型认证与列表按 `PI_CODING_AGENT_DIR` → 配置项 `models` 所在目录 → `~/.pi/agent` 顺序复用 `auth.json` 与 `models.json`。`models.json` 只读（可用 `--model <provider>/<model>` 指定模型，`--models <file>` 追加 provider）。在 WebUI 或 TUI 主动执行 `/login` 或 `/logout` 会更新同一目录的 `auth.json`，可能影响其他 Pi 会话；仅在命令打开的密码输入框中填写 API key，不要把 key 附在命令后。
- **WebUI** 显示权威对话、投机树、分支详情与宿主写回冲突。启动（未指定 `--resume`）后停在“新对话”空态，首次发送消息时才创建会话；历史会话从侧栏列表打开，输入草稿按会话各自保留。
- **TUI** 用 `/ascout` 查看 Tree，`/events` 查看事件，`Esc` 返回对话。`Ctrl-C` 中断任务，`Ctrl-D` 请求收尾退出。写回冲突待处理时，用 `/overwrite`、`/skip` 或 `/discard` 作出选择。

### 3. 卸载

```sh
ascout uninstall          # 卸载程序与 systemd 服务（保留配置与历史运行）
ascout uninstall --purge  # 彻底清理配置、日志、历史运行与隔离 Pi 状态（绝不触碰 ~/.pi/agent）
```

也可通过 `curl -fsSL https://raw.githubusercontent.com/bettermultiply/AgentScout/main/scripts/install.sh | sh -s -- --uninstall [--purge]` 执行卸载。存在活跃 `run.lock` 时会拒绝卸载。

## 配置与从源码构建

默认配置文件为 `~/.config/ascout/config.toml`（也可从 `config.example.toml` 复制）：

```toml
policy_dir = "~/.local/share/ascout/policies"
runs_dir = "~/.local/share/ascout/runs"
default_policy = "coding"
log_path = "~/.local/share/ascout/ascout.log"
```

- **从源码构建**：需要 Rust、Node.js 22+ 与 Python 3；编译 eBPF 还需要支持 BPF 目标的 `clang`、`libbpf-dev`、`libelf-dev` 和 `zlib1g-dev`（包名以 Debian/Ubuntu 为例，其他发行版请安装对应的开发包）。执行 `make` 与 `PI_ROOT=/path/to/pi make install`（源码安装卸载使用 `make uninstall` / `make purge`）。
- **无 systemd 时手动启动本地沙箱服务**：它负责隔离 AScout 使用的文件和进程。在将要运行 `ascout` 的普通用户终端执行，并让它在这个终端保持运行：
  ```sh
  sudo ~/.local/bin/ascout-runtime-adapter
  ```
  如果使用一键安装，把命令中的路径换成 `/usr/local/bin/ascout-runtime-adapter`。
- **连接远程或自定义 Runtime**：通过 `--runtime-endpoint <addr>`、`ASCOUT_RUNTIME_ENDPOINT` 或 `config.toml` 中的 `runtime_endpoint` 指定；其他 Backend 可通过 `--runtime-config` 托管运行。
- **离线检查策略**（需要支持用户命名空间的 Bubblewrap、系统 Python 3 和 `libseccomp.so.2`）：
  ```sh
  ascout policy compile assets/policy/coding/policy.yaml /tmp/policy.json
  printf '%s\n' '{"progress":{"steps_completed":12,"phase":"model_inference"},"context":{"result_facts":{},"semantic_facts":{}}}' \
    | ascout policy evaluate /tmp/policy.json model_explore/extent -
  ascout policy calibrate /path/to/run --decision all
  ascout policy compare /path/to/run --candidate /path/to/policy.yaml --decision all --holdout --json
  ascout policy check assets/policy/coding/policy.yaml
  ```
  `calibrate` 检查历史策略裁决能否复现，并定位首个差异。两条命令的 `--decision` 都接受 `all`、`admit`、`extent`、`effect`、`match`、`dispose`；不指定时，`calibrate` 检查全部，`compare` 仍比较 Dispose 批次。`compare --baseline <policy.yaml>` 可替换原策略作为基线，`--rule <name>` 可缩小范围。留出集使用 `--holdout`，只输出统计。复现不一致或证据不完整的样本单列为诊断。

  `check` 无需模型，检查安全底线和等价变体，把敏感性变化单独报告；可用 `--evidence <run_dir|evidence_dir>` 在已校准的历史样本上追加探针。留证默认开启，保存在运行目录下的 `policy_evidence/`；其中可能含会话内容与工具结果。不需要留证时使用 `--no-policy-evidence`，或在配置中指定 `policy_evidence = false`。
- **会话回放**：
  ```sh
  node tools/replay/run.ts /path/to/source-run ../pi --policy coding --runtime-config /path/to/runtime.toml --web 127.0.0.1:8080
  ```
  详见 [回放工具](tools/replay/README.md)、[OpenTelemetry 追踪](docs/usage/tracing.md) 与 [NLE 试用指南](docs/usage/try-speculation.md)。

## 文档导航

文档以 [心智模型](docs/mental-model.md) 为唯一概念根文档，其余仅保留高层设计与使用命令（具体实现以源码为准）：

- [心智模型](docs/mental-model.md)：项目定位、抽象分层、工作模型与跨领域不变量
- [一级架构](docs/architecture.md)：三侧责任边界与控制闭环
- [Branch 语义设计](docs/design/branch-semantics.md)：树结构、状态机、过继与裁决语义
- [Policy Decisions](docs/design/policy-decisions.md)：九类策略决策与结算管道
- [设计决策](docs/design/decisions.md)：关键架构取舍与理由
