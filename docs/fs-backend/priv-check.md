# 高权限验证：`scripts/priv-check.sh`

## 1. 运行方式与环境变量

以**普通用户**身份运行（不要直接 `sudo ./scripts/priv-check.sh`，以免 `target/` 留下 root 属主产物；脚本内部按需调用 `sudo` 执行特权步骤）：

```bash
cd /path/to/AgentScout-suit/AgentScout
./scripts/priv-check.sh
```

可选环境变量（省略时脚本自动寻找位于 btrfs 且与被隔离挂载不重叠的目录，找不到合法布局则打印 `NO_VALID_STATE_LAYOUT` / `NO_VALID_WORKSPACE_MOUNT` 并失败退出）：
- `ASCOUT_PRIV_STATE_DIR`：btrfs 上已存在的基目录（要求在会被 overlay 的挂载之外，如根挂载 `/` 下）。
- `ASCOUT_PRIV_WORKSPACE_DIR`：另一可写挂载上的基目录（未指定时依次探测 `/var/tmp`、`/tmp`、`/home`、`/srv`）。

```bash
# 带日志留档复跑示例
(set -o pipefail; ./scripts/priv-check.sh 2>&1 | tee priv-check.log)
```

## 2. 检查清单与预期

脚本结束打印覆盖汇总表，**任何一项缺失、失败或输出 `SKIP` 均视为整套失败**（成功输出 `SUMMARY: ALL PRIVILEGED CHECKS PASSED`）：

1. **环境与布局**：核对 `btrfs-progs`、`bubblewrap`、`sudo` 及非重叠布局（通过 `state_overlap_mounts()` 复核）。
2. **btrfs 原始能力**：创建子卷、只读快照（不递归 `chown`）、`btrfs send -p | receive --dump` 与严格子卷删除。
3. **初始 userns 直接 `lower=/`**：以 `sudo unshare --mount --propagation private` 验证特权 `lower=/` overlay。
4. **进程冻结测试（4 项）**：验证 `runtime::process::tests::` 与 `runtime::backends::filesystem::tests::process::`（自动 `cgroup` 或显式 `process_group` 回退），不得出现 `none` 或跳过。
5. **特权 Rust 测试（3 项）**（`ASCOUT_PRIV_TESTS=1`，`--test-threads=1`）：
   - `priv_btrfs_chain_layout`（`fork_flatten_entry_limit=0`）：验证 Chain 布局、真实读写删精确 diff（含 copy-up 祖先目录）、accept 视图与 discard 清理。
   - `priv_btrfs_flatten_layout`（`fork_flatten_entry_limit=usize::MAX`）：验证 Flatten 布局与 `btrfs_delta` 路径。
   - `priv_btrfs_mixed_generations`（阈值 32）：验证跨代 Chain → Flatten 混合派生、grandchild 视图及 accept 回退隔离。

## 3. 诊断清理与无特权脚本回归

- **自动清理**：脚本在 `/var/tmp/ascout-priv-check.XXXXXXXX` 暂存日志，无论成功、失败或收到 `INT`/`TERM`/`HUP` 均只清理本次创建的临时目录（拒绝清理符号链接或挂载点）。
- **无特权脚本回归**：`python3 scripts/test-priv-check.py`（加 `--reproduce` 可查看全场景调用记录）使用假命令与真实 `rustc --test` 交错输出验证脚本 24 项故障判别逻辑，无需 root 或 btrfs。

## 已知边界

- `priv_*` 测试中的 accept 使用 `target_mount_pid=None`（直接写目标 upper 后再启动进程确认），不替代运行中 `live target` 的重放测试。
- 当前未覆盖全套内核原生 `redirect`/`opaque`/`metacopy` 组合、ACL/特殊文件及无 sudo 环境下的非重叠根配置。
