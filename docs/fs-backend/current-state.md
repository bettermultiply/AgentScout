# 文件系统 Backend 当前实现状态

本文记录 `FilesystemBackend` 与环境进程实现的当前工程现状、已知偏差及复跑入口。设计契约见 [Runtime 设计](../design/runtime.md)、[Authority 物化](materialize-proposal.md)和[文件系统执行期拦截与观测](fs-intercept.md)。

## 1. 已实现能力

### 逐挂载 Overlay 与自适应 Fork 布局
- **挂载发现与遮蔽**：`establish` 读取 `/proc/self/mountinfo`，过滤伪文件系统及不支持的文件系统后，以原生 `ascout-fs-holder --overlay` 单进程批量探测建立 `MountUnit`（覆盖工作区、`/tmp`、`/var/tmp`、`$HOME` 及嵌套可写子挂载）；嵌套只读子挂载在父 overlay 后以 `RoBind` 重挂以免被遮蔽；`isolated_paths` 支持 `{path, target, publish}` 映射（如 `/app`）并支持跳过不发布的临时挂载。状态目录在沙箱内经原生 `tmpfs` + `mount_setattr(MOUNT_ATTR_RDONLY)` 遮蔽。
- **状态目录重叠默认拒绝**：启动前检测状态目录是否落在被隔离挂载点内，重叠则立即拒绝并返回修复提示（仅内部测试开关 `allow_overlapping_state_directory=true` 允许退回强制 Flatten）。
- **空 upper 跳过与自适应生产者**：`O(1)` 跳过未写入的挂载；非空挂载按条目数自适应选择复制策略：
  1. **方案 A（btrfs 增量）**：仅在 `incremental_diff=true` 探测通过时启用，利用 `btrfs send -p | receive --dump` 构建精准增量视图；
  2. **方案 2 + btrfs 快照副本**：条目数 `>= SNAPSHOT_CLONE_ENTRY_LIMIT (256)` 且所在卷为 btrfs 子卷时采用 `O(1)` 只读快照（`fast_delete` 仅影响后台回收复杂度，不阻止启用）；
  3. **reflink (`FICLONE`)** → **逐文件普通复制**（`< 256` 条目优先）。
- **逐挂载 Chain / Flatten 抉择**：
  - `upper_entry_count < DEFAULT_FORK_FLATTEN_ENTRY_LIMIT (256)` 选 **Flatten**（复制父 upper 到子 upper，不加深 lower 链）；
  - `>= 256` 选 **Chain**（将父快照层 `S` 追加到子 `lower`，子 upper 为空，`diff/accept` 保持 `O(增量)`）；
  - Chain 深度硬上限 **`MAX_LOWER_DEPTH = 96`**（为 `mount(2)` 4 KiB `lowerdir` 选项页留足余量），超限在创建任何目录前直接报错；
  - `SnapshotRecord.lower` 统一记录 `父 lower + S`，保障 Flatten 与 Chain 混合场景下三方基线视图正确。
- **btrfs 同子卷布局**：每个挂载采用 `mounts/<hash>/volume/{upper,work}` 结构确保 `work → upper` copy-up 原子 `rename` 不报 `EXDEV`；启动与恢复校验结构及 `st_dev`，不兼容布局保留旧数据并报错。

### 执行宿主、冻结与 Live Mount Accept
- **常驻 `ascout-fs-holder`**：每个环境由专用 holder 在独立 user/mount/PID namespace 内原生完成 `O_PATH` 预打开、`mount(2)`/`pivot_root` 装配。宿主通过继承的匿名控制套接字传入独立请求描述符。启动状态包含宿主可见 PID、mount namespace inode 和可写 overlay 实例的挂载 ID。
- **Freeze / Thaw**：优先使用 cgroup v2 `cgroup.freeze`（支持 `clone3(CLONE_INTO_CGROUP)`），不可用时回退进程组 `SIGSTOP`/`SIGCONT` 并扫描该分支 mount namespace 内进程；fork/mark/accept 操作窗口内冻结活跃写者并报告 `writers_quiesced`。
- **增量 `diff` 与可回滚 `accept`**：Part 执行路径级三方冲突检查。Full 吸收候选相对分叉基线的增量，保留权威环境独有的改动。回放可直接写未挂载的 upper，或用 `/proc/<holder_pid>/root` 和 `openat2(RESOLVE_IN_ROOT | RESOLVE_NO_MAGICLINKS)` 更新 live mount。`state/replay-journal/` 支持失败后逆序回滚。
- **Full 的层选择**：支持 reflink 或 Btrfs 快照的存储上，普通文件增量达到 16 MiB 或 256 个文件时，用 reflink 准备新 upper，并将旧 upper 保留为 lower。当前挂载已有 4 个 lower 时，将可合并的层和本次增量写入一个新 upper，保留分叉基线所需的前缀。仍在使用旧层的分支继续持有相应引用。小写入、copy 存储、有活跃后代进程的 holder、复杂 overlay 增量或 reflink 失败时走原目标回放。可切换的 live holder 在暂停状态下重挂载。
- **信号驱动后台清理与幂等持久化**：Discard 热路径通过 `O(1)` rename 至 trash，常驻后台线程信号驱动异步删除（启动时自动回收崩溃残留）；环境/快照元数据与操作记录经同文件系统临时文件原子发布，损坏的 `operations.json` 隔离为 `.corrupt-<pid>` 并失败关闭。

### 按动作记录工作区写入
- Policy 启用 `action_writes` 时，Linux 文件系统后端在沙箱外用 `inotify` 监听工作区所在 OverlayFS 挂载的 `upper`，不需要为监听增加 root 权限。关闭时不创建 `inotify` 实例或 watch。`exec`、`write_file` 和 `replace_text` 分别排空自己的事件窗口；新出现的目录补加 watch 并限量补扫。写入路径去重排序，原子写入同一动作中创建再重命名的临时源只报目标。
- 监听限制为每个环境 1024 个目录，补扫和事件读取也有上限。队列溢出、目录来不及补扫、并行写入无法区分归属、或没有可用的 `upper` 时标为 `truncated`。不扫描 lower 或整个工作区，不包含其它挂载；动作之外的后台写入不是可靠的动作证据，动作内新目录中的瞬时文件也可能在补扫前消失。

### Authority 增量物化
- 任务完成、取消或中止时排空受管写者并停止旧 holder，按 Authority 相对基准的增量最终视图（展开 `opaque`/`redirect`）经只读 overlay 内核视图导出受影响子树并逐路径写回宿主（通过 `O_PATH|O_NOFOLLOW` 固定目录 inode，不沿符号链接写越界）；首版属性变更支持权限位（保留普通文件既有 owner、xattr 与时间戳），失败保留已成功路径回执以支持幂等重试，成功后重建新 generation holder。

## 2. 已知偏差与未实现边界

- **执行期文件拦截与观测**：`FilesystemBackend` 持有实例锁，按 cgroup、BPF pin、锁文件的顺序清理；启动时按同样顺序回收可取得旧锁的实例。全部 15 个钩子挂接、pin 和事件处理启动成功后才声明 `fs_intercept = true`；加载失败时保留原有执行路径及 `inotify` 写入记录。holder 装配或重建后，用新挂载 ID 发布 BPF 规则并同步 holder；结构化工具仍由 holder 执行规则。启用拦截时，`exec` 在进程凭据握手放行前登记命令状态，消费 BPF 事件并每 20 ms 兜底检查阻断，确认命令 cgroup 清空后才交付输出。`ASCOUT_ACTION_WRITES=1` 时，`exec` 的写入明细由 BPF 事件提供。[执行期规格](fs-intercept.md)
- **Runtime 对接**：全局 `fs_intercept` 握手不再合并为跨后端的 OR；`BaseRuntime::fs_intercept_for` 可核验环境实际文件与 `exec` 路由的全部参与者。命令登记捕获规则绑定的分支及逻辑动作和尝试 ID，首次写经 Runtime 控制连接送达控制面，按环境与尝试去重并写入观测记录。`exec` 二进制输入单次请求上限为 32 MiB，终态输出仍由 Proxy 保留到 `Confirm`。
- **执行期阻断与重跑**：启用文件拦截的 `exec` 在首次获准修改前命中 `block` 时，终止并清理旧尝试，丢弃其输出后报告阻断。Policy 可通过 `effect.fs_retry` 配置 `max_retries` 与 `timeout_ms`。全量晋升并完成规则绑定后，控制面按报告的路径或域全局上界复演。允许时登记新尝试，仍阻断时继续等待，拒绝、取消、淘汰或预算用尽时结束。Runtime 保留最多 32 MiB 的原始二进制 `stdin`，目标环境接管后仍可从偏移 0 通过只读描述符重放。普通退出可附 `policy_deny`。
- **特权环境验证**：本机以 root 运行 `priv_fs_intercept_loads_and_enforces_production_hooks`，确认全部 15 个生产 eBPF LSM 钩子通过内核 verifier 并成功挂接，后端报告 `fs_intercept = true`。实测区外写入触发 `DENY`，隔离内受限写入触发 `BLOCK`。
- **待验证的拦截路径**：命令 cgroup 清理和晋升重跑的完整链路仍需在特权环境验证。首次写事件已进入观测记录，Policy 直接消费该事件仍待接入。

- **非原子重放**：live mount `accept` 与宿主物化均支持分步重放或回滚，但在写回窗口期并发读者可能观测到中间态；宿主物化失败保留已写部分供重试，不自动回滚宿主文件。
- **非 cgroup 回退路径非原子**：无 cgroup v2 时，`freeze`/`thaw`/`stop` 回退到进程组信号并扫描该分支 mount namespace 内进程（可覆盖脱离进程组或新建 session 的后代），但 `/proc` 扫描本身非原子，极端竞态下不如 cgroup v2 `cgroup.freeze`/`cgroup.kill` 严格。
- **特权路径与扩展属性**：已由原生 `ascout-fs-holder` 取代 `bubblewrap` 并支持被隔离路径下的嵌套可写/只读子挂载；`btrfs send` 在无特权下自动降级为 overlay；内核原生 `redirect`/`metacopy` 的复杂属性组合及完整 ACL/特殊文件物化仍待扩展验收。
- **live-target 偶发超时**：早期 live mount 重放测试曾出现原因未明的偶发超时（status pipe 首行仍为阻塞读取）。

## 3. 关键性能实测与复杂度摘要

在本机 Linux 7.2 / Ryzen 7 5800H / btrfs（`N=100 / 10k / 100k` 文件，每次改动 10 个文件，状态与工作区分离挂载）上的 `fs_bench` 实测结论：

| 操作 | 方案 A (btrfs 增量) | 方案 2 + btrfs 快照 (Chain) | 方案 2 + reflink (Chain) | Flatten (各后端) |
|---|---|---|---|---|
| `fork` | O(1) 快照 | 空跳过；100k 约 **53.3 ms** p50（首轮事务 ~0.2–0.5s） | O(条目数)，100k 约 6.62 s | 复制整个 upper（reflink 100k ~21.3s；btrfs 快照 ~81.8ms） |
| `mark` | O(1) 快照 | 空跳过；100k 约 **8.5 ms** p50 | O(条目数) | O(upper) |
| `diff` / `accept` | O(增量 + send) | **O(增量)**：100k 约 **3.8 ms / 6.9 ms** p50 | **O(增量)**：约 4–6 ms p50 | O(upper)：100k 达 **2.9–4.3 s** |
| `discard` 热路径 | O(1) rename | O(1) rename + 后台异步删除（~4.6 ms p50） | O(1) rename（~0.4 ms） | O(1) rename |

- **阈值 `256` 标定依据**：`fork_flatten_entry_limit` 在 `N=256` 时 Flatten 的 `diff+accept` 首次比 Chain 高出超过 10ms（~12.3ms），故默认 `<256` 用 Flatten 防链增长、`>=256` 用 Chain 维持 O(增量)；`SNAPSHOT_CLONE_ENTRY_LIMIT=256` 对应 reflink 与 btrfs 快照冷启动交叉点（200–300 项）。
- **逐挂载开销**：本机约 13 个可写挂载时，单次 `mount+umount` 约 3.2 ms，overlay `stat` 较直连增约 34%（不影响单层下按文件数扩张）。
- **一致性对比**：`authority_surface_comparison` 验证了 cwd、`/tmp`、`/var/tmp`、`~/.cache`、目录 mv、hardlink/symlink、`O_TMPFILE`/`mmap`/`flock`/xattr/inotify 在沙箱内与宿主行为一致（`stat`/`statfs` 因 overlayfs 机制差异按预期不同）。

## 测试与基准复跑

```bash
# 1. 无特权核心单元测试（btrfs 特权用例会安全跳过）
TMPDIR=/var/tmp ASCOUT_PRIV_TESTS=0 cargo test --offline --lib \
  runtime::backends::filesystem::tests:: -- --test-threads=1 --nocapture

# 2. 性能基准（通过 ASCOUT_PRIV_STATE_DIR 指定异盘挂载基目录测试非重叠场景）
TMPDIR=/var/tmp ASCOUT_BENCH_CASES=reflink-lower \
  ASCOUT_BENCH_ITERS=1 ASCOUT_BENCH_SIZES=100 \
  cargo run --offline --release --example fs_bench

# 3. 完整特权 btrfs + 冻结回归（详见 priv-check.md）
./scripts/priv-check.sh
```

> 注：并发执行涉及额外挂载或 btrfs 快照的测试偶尔出现 `Device or resource busy`，建议保留 `--test-threads=1`。部署挂载规划见 [部署建议](deployment.md)。
