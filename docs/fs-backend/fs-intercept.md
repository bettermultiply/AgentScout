# 文件系统执行期拦截与观测

本文规定 `FilesystemBackend` 的执行期文件拦截、命令观测和规则发布。效果与晋升语义见[效果管理设计](../design/effect-management.md)，实现进度见[文件系统 Backend 当前实现状态](current-state.md)。

## 1. 能力声明

`FilesystemBackend` 对 `exec` 和结构化文件工具执行 `DomainEffectRules` 中的 `fs_read` 与 `fs_write` 规则。裁决覆盖环境可达的文件系统路径，普通文件系统写入只允许发生在本环境的隔离挂载实例中。`exec` 的文件访问由内核裁决，高频访问无需等待用户态响应。

文件拦截要求 eBPF LSM、cgroup v2、bpffs，以及内核允许所有已挂接的路径钩子调用 `bpf_d_path`。上游 Linux 5.14 缺少多个 `path_*` 钩子的 helper 许可，当前原型无法在该版本完整挂接。后端在完整的 LSM 程序加载并挂接成功后声明 `fs_intercept = true`。能力不可用时声明 `false`，由 `Suspend(EffectGate)` 门控受限调用，此时不提供执行期区外拒写或文件域自动重跑。`BaseRuntime` 校验实际承接环境文件工具与 `exec` 路由的强制执行参与者。

## 2. 规则与挂载归属

holder 装配挂载后，用 `statx` 采集可写隔离挂载的实例 ID。Linux 6.8 及以上优先用 `STATX_MNT_ID_UNIQUE`，其余受支持的内核使用 `STATX_MNT_ID`。BPF 通过 CO-RE 读取对应的 `struct mount` 字段。普通文件系统写入要求挂载 ID 在快照的 `isolated_mnt_ids` 内。同源 bind mount 和嵌套挂载按各自实例裁决。环境建立及重建完成后即绑定快照，初始空规则允许隔离挂载内的访问，区外写入默认拒绝。

Rust 规则编译器、holder 和 BPF 采用相同的路径匹配语义。前缀以 `/` 开头，折叠重复分隔符与 `.`，移除非根路径末尾的 `/`，拒绝 `..` 和超过 255 字节的前缀。路径须与前缀相等，或在前缀后紧跟 `/`。空前缀与根路径匹配全部路径。`bpf_d_path` 返回长度扣除末尾 NUL，根目录和叶名拼接时只保留一个 `/`。路径超长或无法解析时，有路径条件的域返回 `-EACCES`，无条件 `allow` 仍须通过相应挂载归属检查。

规则编译器把前缀补零到 256 字节，并写入标记有效字节的掩码。BPF 用独立子程序完成 32 次 8 字节比较，同时检查末尾 NUL 或 `/` 边界。路径暂存在当前任务的 BPF 存储中，成功解析后把有效路径末尾至缓冲区末尾清零。

匹配规则按 `allow ⊑ simulate ⊑ block ⊑ deny` 取最严格的动作，未命中默认 `allow`。文件后端将 `simulate` 编译为 `block`。需要同时裁决多个域或路径时取最严格的结果。每域最多 32 条规则，每环境最多 32 个隔离挂载，每实例最多 1024 个环境和 4096 条在途命令。达到容量上限后，新增登记或发布返回 `BackendError`。

## 3. 内核裁决

LSM 钩子保留前序钩子的非零返回值。按当前 cgroup ID 依次识别前台命令、托管后台进程和可信 holder。宿主普通进程沿用前序裁决。位于受管环境内且未登记的进程返回 `-EACCES`。通过 cgroup 和策略快照检查后，BPF 在当前任务的 `cred` 与 `real_cred` 不同时跳过本次钩子的规则裁决。OverlayFS 在替换凭证下执行的内部 copy-up 因此不会单独登记。`path_*` 钩子跳过内核以 `MNT_NS_INTERNAL` 标记的挂载。`file_open` 对内核标记为 `FMODE_BACKING` 的文件跳过此类挂载及无挂载命名空间的挂载。外层操作仍按其钩子能够提供的信息裁决。

显式路径规则未命中 `deny` 或 `block` 时，允许使用匿名管道、套接字和匿名 inode，以及 `/dev/null`、`/dev/zero`、`/dev/full`、`/dev/random`、`/dev/urandom` 和未连到宿主外部终端的 tty 或 devpts。`/dev/shm`、`/proc`、`/sys` 按普通规则裁决。`fs_read` 未配置规则时可直接放行只读探测。

| 操作 | 钩子与裁决范围 |
|---|---|
| 文件或目录打开、可执行加载 | `file_open` 与 `bprm_check_security`。黑盒 `stat`、`readlink`、`getxattr` 不在 `fs_read` 覆盖范围。 |
| `O_CREAT`、`mknod` | `path_mknod` 从 `dir->mnt` 读取挂载 ID，禁止区外创建，按 `fs_write` 全局上界裁决。该钩子不调用 `bpf_d_path`。`file_open` 补充打开阶段的精确路径裁决。对未缓存的目录项，内核可能在查明目标是否存在之前调用 `path_mknod`，因此现有文件的 `O_CREAT` 打开也可能先得到全局裁决。创建阶段无法证明路径条件满足时须保守裁决，后续打开失败不能消除已经获准的创建。 |
| `O_TMPFILE` 与发布 | `file_open` 可得到 `<dir>/#<ino> (deleted)` 及挂载 ID。`path_link` 裁决发布目标目录项。 |
| `mkdir`、`rmdir`、`unlink`、`symlink`、`link`、`rename` | 对应 `path_*` 钩子。`rename` 同时检查源、目标和被覆盖项。 |
| 权限、所有权、截断、时间戳和扩展属性 | `chmod`/`fchmod` 走 `path_chmod`，`chown`/`fchown` 走 `path_chown`，按路径截断走 `path_truncate`。`ftruncate` 仅触发 `inode_setattr`，`utimensat` 也由该钩子覆盖。`inode_setattr` 只对权限、所有权、大小或显式时间戳变更触发写裁决，自动时间戳更新不计入写入。扩展属性修改走 `inode_setxattr` 与 `inode_removexattr`。`inode_*` 以全局 `fs_write` 上界保守裁决，获准时计入命令写状态。 |
| `io_uring` | 使用相同 VFS 钩子，要求 `io-wq` 保留单次命令的 cgroup 归属。无法满足时通过 seccomp 禁用 `io_uring_setup`。 |
| 继承的文件描述符 | holder 将 `stdin` 暂存文件以 `O_RDONLY` 重新打开。子进程仅继承只读 `stdin`、输出管道和 `BashObservation` 的 `memfd`。这些通道不计首次文件写。规则更新不撤销已打开的描述符。 |

### 命令写状态与阻断

每次 `exec` 尝试在 `cmd_state_map` 中绑定一个 32 位原子状态 `cmd_phase`。首次获准修改与整条命令阻断竞争同一个初始状态 `PHASE_CLEAN`。

| 当前状态 | 裁决 | 转换与结果 |
|---|---|---|
| `PHASE_CLEAN` | `block` | CAS 进入 `PHASE_BLOCK_CLAIMING`，写入域、规则版本、匹配范围与路径，再以 Release 发布 `PHASE_BLOCKED` 并发 `EVT_BLOCKED`。返回 `-EACCES` 并发送 `SIGKILL`。 |
| `PHASE_BLOCK_CLAIMING` 或 `PHASE_BLOCKED` | 任意 | 返回 `-EACCES` 并发送 `SIGKILL`。 |
| `PHASE_CLEAN` | 获准修改 | CAS 进入 `PHASE_WRITE_CLAIMING`，登记首次写路径，再以 Release 发布 `PHASE_WRITTEN` 并发 `EVT_FIRST_WRITE`。CAS 失败时按最新状态重判。 |
| `PHASE_WRITE_CLAIMING` 或 `PHASE_WRITTEN` | `block` | 按 `deny` 处理。工具结果附上策略拒绝说明，命令仍按常规终结。 |
| 任意非阻断态 | `deny` | 原子登记首次策略拒绝的域与路径，返回 `-EACCES`。 |
| 任意非阻断态 | 其余 `allow` | 放行。开启写入记录时为获准修改发送 `EVT_FILE_WRITE`，队列满时累加 `dropped_write_events`。 |

托管后台进程读取环境最新规则。`deny` 返回 `-EACCES`，`block` 同时向触发进程发送 `SIGKILL`。后台进程的裁决不触发前台命令重跑。

## 4. 执行与资源所有权

每个 Runtime 实例独占 cgroup 根 `<cgroup_root>/ascout-inst-<id>/`、bpffs 目录 `/sys/fs/bpf/ascout/inst-<id>/` 和 `<state_dir>/instances/<id>.lock`。实例持有排他 `flock`。退出时先用 `cgroup.kill` 清空进程并确认 `populated 0`，再移除 bpffs pin，最后释放锁。启动恢复仅接管能取得排他锁的旧实例，并按同一顺序幂等回收。

环境用 `holder/` 放置常驻 holder、`cmds/cmd-<cmd_id>/` 放置单次前台命令、`bg/` 托管后台进程。宿主用 `name_to_handle_at` 获取命令 cgroup ID，在允许命令执行前登记状态。holder 通过继承的匿名 `control_fd` 收请求，每次请求经 `SCM_RIGHTS` 传递独立 `req_fd`。接收描述符使用 `MSG_CMSG_CLOEXEC`。

启动命令时，宿主额外建立启用 `SO_PASSCRED` 的匿名 socketpair。子进程在 `pre_exec` 用异步信号安全的系统调用发出一个字节并等待确认。宿主从 `SCM_CREDENTIALS` 获取宿主侧 PID，将其写入命令 cgroup 的 `cgroup.procs` 后确认。超时或取消时宿主关闭预执行通道，子进程收到 EOF 后退出，holder 回收子进程。holder 的 `writers` 锁同时保护 `spawning` 和 PID 登记。后台 reaper 只在同一临界区内确认 `spawning == 0` 后以 `waitpid(WNOHANG)` 清理孤儿。

### 输出与终结

所有分支的 `exec` 输出均写入 `spool_directory` 下的临时文件。`stdout` 和 `stderr` 在尝试终结前均不外发。达到单命令截断上限后继续读取管道并丢弃超出的字节。总配额耗尽或写盘失败时中止尝试并返回 `BackendError`，丢弃部分输出。已交付输出保留至 `Confirm`。

宿主独立监听事件队列和取消信号，并按 20 ms 轮询活跃命令状态及总时限。阻断、取消或超时时直接执行 `cgroup.kill`。前台正常退出后限时收尾输出，将仍由后台持有的管道交给后台丢弃线程，并将剩余 PID 迁入环境 `bg/`，直至命令 cgroup 为空。终结器确认 `populated 0` 后读取最终状态、投递观测、删除 Map 条目并移除命令 cgroup。

| 终态 | 结果与清理 |
|---|---|
| 正常退出 | 返回 `exit_code`、输出与启用的 `action_writes`。若有策略拒绝，附受限域和路径的说明。 |
| 执行期阻断 | 终止整条命令并丢弃缓冲，清理完成后返回 `effect_blocked`。若未启用自动重跑，控制面可直接结束逻辑动作并允许 `Confirm`。 |
| 取消、超时或缓冲失败 | 取消优先于并发阻断。丢弃缓冲，清空命令 cgroup 后返回对应终态，已登记的首次写仍须投递。 |
| 清理超时或 holder 断连 | 返回带残留信息的 `BackendError`，丢弃缓冲，保留必要的命令状态直到环境销毁或实例恢复完成清理。 |

### 命令观测

首次写信号表示某次尝试首次获准执行真实文件修改。该信号异步上报控制面并按 `attempt_id` 去重，即使最终操作失败或没有持久化改动也可成立。事件队列仅用于通知。终结器在删除 Map 条目前依据 `PHASE_WRITTEN` 补发信号。

开启 `action_writes` 时，按命令 cgroup 聚合 BPF ring buffer 的文件写、改、删路径。记录由操作产生，覆盖在命令结束前消失的文件，无需递归监听目录。终结时将记录过滤为工作区相对路径，排序并去重。队列丢失、超过条目上限或路径无法可靠归属时返回 `truncated: true`。

## 5. 结构化工具与规则发布

holder 经 `control_fd` 接收不可变快照，并在 `environment::file_operation` 入口用共享 Rust 规则执行路径与挂载检查。`read_file`、`list_directory`、`stat_path`、`resolve_path` 校验 `fs_read`。`write_file` 校验目标和待建父目录，`replace_text` 校验读写，`delete_file` 校验写，`move_file` 校验源读写和目标写。保留原子临时文件发布、`source_version` 与 `source_failure` 契约。开始首次真实写入后，后续失败不得返回 `effect_blocked`。

`BaseRuntime::bind_effect_rules` 以 `Control::Drain` 排空在飞动作，再更新规则。后端先校验并编译新的 `policy_snapshot`，写入一个新的单元素 inner `ARRAY`，再以单次 `bpf_map_update_elem` 替换 `env_policy_outer_map` 中的 `env_slot`。外层采用 `BPF_MAP_TYPE_ARRAY_OF_MAPS`，内核以 RCU 保护正在读取旧快照的钩子。发布后关闭旧 inner map 的 fd，向在线 holder 同步快照并更新环境元数据。未运行或已冻结的 holder 在启动或 thaw 前加载快照。快照同步完成后才开放相应准入。

环境建立、full accept、物化或恢复导致 holder 重建时，按装配挂载、采集新挂载 ID、发布内核快照、加载 holder 快照、开放准入的顺序执行。

后端的 `intercept/` 管理 BPF 装载、规则编译和发布、cgroup、ring buffer 消费与尝试终结，内核钩子位于 `intercept/bpf/`。`execution.rs` 管理匿名通道、启动握手和输出缓冲，`backend_impl.rs` 负责规则绑定与能力声明。

## 6. 阻断与重跑协议

`action_id` 标识逻辑动作，用于取消、淘汰和 `Confirm`。每次实际运行使用新的 `attempt_id`，用于缓冲归属、首次写去重和丢弃已经终结的尝试的迟到消息。逻辑动作保存配额内的不可变二进制 `stdin`，每次尝试以只读描述符从偏移 `0` 开始读取。

阻断结果为 `effect_blocked { action_id, attempt_id, rule_epoch, domain, path, match_kind, retryable }`。`match_kind` 标识按路径匹配或按全局域上界裁决，控制面按相同范围复演阻断条件。自动重跑仅保证旧尝试在文件域零获准修改且其缓冲输出零外发。旧尝试的非受控网络请求或 IPC 仍可能已经生效。

晋升并绑定接收位置规则后，控制面在同一临界区内检查 `fs_intercept` 与 Policy 自动重跑开关、`max_retries` 和总时限、旧尝试清理完成、逻辑动作未取消或淘汰，以及原阻断条件在新规则下明确转为 `allow`。通过后原子登记新 `attempt_id` 并下发。仍为 `block` 时继续等待，变为 `deny` 时结束等待并返回策略拒绝说明。普通退出、策略拒绝、取消、超时及后端失败均不进入自动重跑。
