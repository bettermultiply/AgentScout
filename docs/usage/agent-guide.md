# Agent 接入状态

本文说明当前已经可用与仍在规划中的 Agent 接入范围；目标架构见 [Instrumentation 设计](../design/agent-integration.md)，Pi 接入实现细节见 [Instrumentation 通用层](../development/agent-access.md)。

## 1. 当前可用能力

- **原型闭环**：Rust control plane、Pi Product Integration（含进程内 **ASC-Proxy**）、`runtime proxy` 以及文件系统（overlay / btrfs）/ 进程 / NLE / Firecracker Backend 原型均可构建并运行。
- **dsh** 使用 `ascout --agent dsh --policy serial-baseline` 启动。AScout 会根据 `PATH` 上的 `dsh` 命令定位安装目录。找不到命令时，可用 `ASCOUT_DSH_ROOT` 指向已构建的 dsh checkout 或包目录。支持文本对话、中断、隔离环境中的文件与命令工具、工具及模型请求前投机、候选分支晋升与丢弃、斜杠命令清单，以及提问、计划审查和权限确认。候选的提问在其成为 Authority 后显示。首版限顶层会话，`subagent`、`agent-team`、部分接受、复用实际工具结果和恢复已有 dsh 会话仍待接入。配置及运行限制见 [Instrumentation 通用层](../development/agent-access.md)。
- **工具与模型投机**：已支持 `read_file`、`write_file`、`replace_text`、`list_directory`、`exec` 与后端声明工具的独立执行通道，以及 Pi 工具执行前、模型推理前等待点投机与 `confirm`/`select`/`input`/`editor` 交互提示。
- **Policy 模型**：Pi 和 dsh 都能运行需要模型的 Policy（例如 `coding`）。请在所选 Agent 中配置 Policy 声明的模型；控制面在启动 Branch 前校验模型目录，不需要单独配置凭据。
- **恢复与历史管理**：支持 `ascout runs` 查看历史、`ascout --resume <run-id>` 打开已正常结束的 Pi 权威会话（从当前工作区新建根环境并保留策略参数继续新 task）。

## 2. 尚在规划或待完善的能力

- **显式 Agent-facing 操作**：未来面向协作型 Agent 暴露的 `context`、`children`、`branch`、`commit`、`accept`、`discard` 与 `event wait` 目前仅保留语义设计位置（见 [Branch 语义设计](../design/branch-semantics.md) §6），暂未定义稳定命令语法、Rust/C ABI 或对外 SDK。
- **通用无修改接入**：Pi 和 dsh 已接入各自的执行前接口。通用 launcher、embedded adapter、Command+Skill 入口以及跨进程通用双向认证授权与 Registry 主动隔离验证均仍在演进中。

> 本页仅列出已有代码及验证支撑的能力；目标语义或版本规划中的能力需在完成实现与验证后方列入可用清单。
