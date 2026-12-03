# Agent 接入状态

本文说明当前已经可用与仍在规划中的 Agent 接入范围；目标架构见 [Instrumentation 设计](../design/agent-integration.md)，Pi 接入实现细节见 [Instrumentation 通用层](../development/agent-access.md)。

## 1. 当前可用能力

- **原型闭环**：Rust control plane、Pi Product Integration（含进程内 **ASC-Proxy**）、`runtime proxy` 以及文件系统（overlay / btrfs）/ 进程 / NLE / Firecracker Backend 原型均可构建并运行。
- **dsh 主分支**：`ascout --agent dsh --policy serial-baseline` 启动原生 dsh base profile，支持文本对话与中断。安装发现和当前接入范围见 [Instrumentation 通用层](../development/agent-access.md)。
- **工具与模型投机**：已支持 `read_file`、`write_file`、`replace_text`、`list_directory`、`exec` 与后端声明工具的独立执行通道，以及 Pi 工具执行前、模型推理前等待点投机与 `confirm`/`select`/`input`/`editor` 交互提示。
- **恢复与历史管理**：支持 `ascout runs` 查看历史、`ascout --resume <run-id>` 打开已正常结束的 Pi 权威会话（从当前工作区新建根环境并保留策略参数继续新 task）。

## 2. 尚在规划或待完善的能力

- **显式 Agent-facing 操作**：未来面向协作型 Agent 暴露的 `context`、`children`、`branch`、`commit`、`accept`、`discard` 与 `event wait` 目前仅保留语义设计位置（见 [Branch 语义设计](../design/branch-semantics.md) §6），暂未定义稳定命令语法、Rust/C ABI 或对外 SDK。
- **通用无修改接入**：当前的执行前 Hook 与 SDK 接缝由 Pi 提供；通用 launcher、embedded adapter、Command+Skill 入口以及跨进程通用双向认证授权与 Registry 主动隔离验证均仍在演进中。

> 本页仅列出已有代码及验证支撑的能力；目标语义或版本规划中的能力需在完成实现与验证后方列入可用清单。
