# 文件系统 Backend 测试、基准与环境注意

## 测试与基准复跑

```bash
# 1. 无特权核心单元测试（btrfs 特权用例会安全跳过）
TMPDIR=/var/tmp ASCOUT_PRIV_TESTS=0 cargo test --offline --lib \
  runtime::backends::filesystem::tests:: -- --test-threads=1 --nocapture

# 2. 性能基准（通过 ASCOUT_PRIV_STATE_DIR 指定异盘挂载基目录测试非重叠场景）
TMPDIR=/var/tmp ASCOUT_BENCH_CASES=reflink-lower \
  ASCOUT_BENCH_ITERS=1 ASCOUT_BENCH_SIZES=100 \
  cargo run --offline --release --example fs_bench

# 3. 读写风暴与 action_reads 消融基准（需要 root + BPF LSM + cgroup v2）
sudo cargo run --offline --release --example fs_read_storm_bench

# 4. 完整特权 btrfs + 冻结回归（普通用户运行，脚本内部按需 sudo；支持 ASCOUT_PRIV_STATE_DIR / ASCOUT_PRIV_WORKSPACE_DIR）
./scripts/priv-check.sh
```

## 运行与测试环境注意

- **状态目录隔离**：`filesystem.state_directory`（如 `/var/lib/ascout/fs-state`）必须位于被隔离挂载点之外（启动核查 `state_directory_overlaps_mount == []`）。
- **可执行 `TMPDIR`**：若 `/tmp` 为 `noexec`，将 `TMPDIR` 设在可执行挂载且同样远离 `state_directory`（如 `/var/tmp`）。
- **并发限制**：涉及额外挂载或 btrfs 快照的测试保留 `--test-threads=1`。

## 关键阈值标定依据与已知边界

- **阈值 `256`**：在 Linux 7.2 / Ryzen 7 5800H / btrfs 的 `fs_bench` 实测中，`N=256` 时 Flatten 的 `diff+accept` 首次比 Chain 高出超 10ms（~12.3ms），且处于 reflink 与 btrfs 快照冷启动交叉点（200–300 项），故默认 `<256` 走 Flatten、`>=256` 走 Chain。
- **已知边界**：live mount `accept` 与宿主物化在写回窗口非原子（失败保留回执可幂等重试）；无 cgroup v2 时 `/proc` 扫描回退路径非原子；内核 `redirect`/`metacopy` 复杂属性组合及完整 ACL/特殊文件物化仍待扩展验收；新版写拦截钩子加载、cgroup 止损与晋升交付需特权验收。
