# AScout FAQ

本文回答关于 AScout 核心机制与当前仓库状态的常见问题，具体设计细节请查阅对应设计文档。

## Branch 是 Snapshot 吗？

不是。**Branch** 是投机树中的活计算延续节点；底层 Backend 可以使用文件快照或 VM snapshot，但 Snapshot 只是内部实现手段，不是 AScout 的语义概念。

## 创建候选 Branch 后，Parent 还能继续运行吗？

可以。树结构关系与执行活跃状态相互正交。在 `eager` 模式下，Parent 可立即继续执行真实操作并取得结果；仅当尚存待裁决候选时，Parent 会在进入下一轮模型推理前短暂停等裁决收敛。

## Parent 的内存修改会自动进入 Child 吗？

不会。独立环境建立后，Parent 的进程内存与 Agent 上下文与 Child 严格隔离；文件系统状态（如工作区）、输入广播、Outcome 与外部副作用分别遵循各自的可见性与传播规则。

## Parent 和 Child 的后续文件写入如何排序？

对于工作区等覆盖型本地状态，当前 Branch 与祖先之间采用 **latest-visible-write**：祖先的更新与后代的更新按可见顺序互相覆盖，而同级（sibling）之间保持绝对隔离，互不可见。

## AScout 需要理解每个系统调用（syscall）吗？

不需要。文件操作纳入 Branch 工作区视图管理，tool/shell 调用作为操作、Outcome 与复用的语义粒度；未适配的普通命令仍可在隔离环境中安全执行，但不盲目对其结果去重复用。

## 可以复用同级（sibling）分支的命令结果吗？

只有当命令契约与输入上下文经验证等效时才通过受控通道复用（如 Coding Policy 中只读结果的 `Yield` 去重或 `Salvage` 移交）。不兼容或有副作用的命令不会直接共享结果。

## Commit 或 Accept 会把多个分支的状态“合并（merge）”吗？

不会。AScout 采用 **Single winner** 模型，不支持通用多路状态 merge：
- **Full（`Promote`）**：保留胜者会话与增量状态接替父延续，淘汰同级其余分支；
- **Part（`Salvage`）**：只把选中的已验证成果（含通过冲突检查的文件增量）移交给父分支，随后丢弃候选。

## Child 可以自行决定成为赢家吗？

不能。裁决权（`resolver capability`）由控制面（或未来显式授权的直接父分支）掌握；Runtime 能力边界与控制面状态机校验构成不可绕过的强制门禁。

## 未被接受（Discard）的分支进程、文件和外部副作用怎么处理？

- **本地进程与文件**：Runtime 负责按环境停止受管进程树并回收隔离挂载与临时目录；
- **外部副作用**：在外部效果边界被 `block` 或暂存（`stage`）的外部 API 请求，在分支淘汰时直接取消，不会发往真实外部世界（仅服务声明的可观察范围之内提供此保证）。

## 默认 Runtime 会防备恶意代码（对抗性沙箱）吗？

不会。默认 Runtime 面向可信 Agent，优先追求轻量与高效同级隔离（如 mount namespace + OverlayFS）；如运行不可信负载，需要部署方另行配置强化沙箱（hardened Runtime，如独立 VM）。

## 当前仓库有可运行的真实实现吗？

有。仓库已实现 Rust control plane（含 WebUI/TUI）、Pi 接入原型、`runtime proxy` 以及 OverlayFS / Btrfs / Firecracker / NLE Backend 原型，可运行真实模型与伪模型测试；完整通用 ABI、多产品接入及 Registry 主动隔离验证仍在推进中（详见 [README](../../README.md) 与 [首要验证 Workload](../development/reference-workload.md)）。
