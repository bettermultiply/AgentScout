# 文件系统 Backend 部署建议

## 1. 状态目录必须位于被隔离挂载点之外

`FilesystemBackend` 在状态目录维护 `environments`、`layers`、`snapshots` 与 `replay-journal`。若状态目录落入会被 Agent overlay 覆盖的挂载点内，OverlayFS 会因快照层同时作为 `lowerdir` 而拒绝挂载（`Overlay directories may not overlap`）。

- **默认拒绝启动**：`establish` 与 `launch_fragment` 在建根之前检测到重叠即报错并指出冲突挂载点，不留半成品（内部测试开关 `allow_overlapping_state_directory=true` 不开放到外部配置）。
- **推荐配置**：将状态目录放在独立挂载点（如独立 btrfs subvolume、tmpfs 或专用磁盘，远离 `/home`、`/tmp`、`/var/tmp`、`/srv`；沙箱内自动以 `--tmpfs` + `--remount-ro` 遮蔽）：

```json
{
  "filesystem": {
    "state_directory": "/var/lib/ascout/fs-state"
  }
}
```

> **容器与 `noexec /tmp` 环境提示**：若宿主或容器将 `/tmp` 以 `noexec` 挂载，请将 `TMPDIR` 设为可执行挂载上的独立目录，同时确保 `state_directory` 位于被隔离挂载点（含该 `TMPDIR` 所在挂载）之外，避免触发 `state_directory_overlaps_mount`。

> 状态目录所在文件系统优先支持 reflink（btrfs / XFS）或 btrfs 快照以获得 `O(1)` 派生与备份，否则退化为逐文件复制。

## 2. 布局选择与副本生产者优先级

- **副本生产者选择顺序**：
  1. **方案 A**：btrfs volume 子卷 + 特权增量 `btrfs send -p | receive --dump`。
  2. **方案 2 + btrfs 快照**：探测创建、只读快照、overlay lower 与 btrfs 递归删除成功即启用（`fast_delete` 仅影响后台删盘速度，不阻止启用）。
  3. **方案 2 + reflink (`FICLONE`)** → **方案 2 + 逐文件 copy**。
- **逐挂载 Chain / Flatten 策略**：非重叠布局下，fork 按各挂载当前 `upper` 条目数自动选择——`< 256`（`DEFAULT_FORK_FLATTEN_ENTRY_LIMIT`）走 **Flatten** 保持层深不增；`>= 256` 走 **Chain** 保持 `diff/accept` 为 `O(增量)`。达到链深硬上限 `MAX_LOWER_DEPTH = 96` 时直接拒绝 fork。

## 3. btrfs `upper/work` 同子卷要求与验证

- **同子卷约束**：每个挂载使用 `mounts/<hash>/volume/{upper,work}`（`upper` 与 `work` 为同子卷下普通子目录），确保 OverlayFS copy-up 时 `work → upper` 的原子 `rename` 不触发 `EXDEV`。恢复检测到旧的不兼容布局会保留数据并拒绝启动，需清理旧状态后在新目录重建。
- **启动核查**：确认能力字段 `"state_directory_overlaps_mount": []`；性能实测与阈值说明见 [文件系统 Backend 当前实现状态](current-state.md)。
