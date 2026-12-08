# 文件系统执行期拦截与观测

## 写入规则

Runtime 按内核挂载实例 ID 判定写操作是否落在当前环境的隔离挂载中。区外写入失败，命令可自行处理错误。隔离区内统一使用 Policy 的 `fs_write`。

| 模式 | 隔离区内写入 | 结果交付 |
|---|---|---|
| `allow` | 写入分支 OverlayFS，立即报告首次写信号 | 命令结束后正常交付 |
| `block` | 写入分支 OverlayFS，立即报告首次写信号 | 纯只读命令正常交付。写命令跑完后暂存结果并暂停分支。全量晋升合入改动并直接交付该结果。淘汰丢弃结果。 |
| `deny` | 返回 `-EACCES`，向触发进程发送 `SIGKILL`，宿主通过 `cgroup.kill` 终止同一命令的其他进程 | Agent 收到说明当前文件策略禁止写盘的拒绝结果 |

文件域将 `simulate` 作为 `block` 执行。只读访问按 Linux 原有权限运行。

## 操作覆盖

| 分类 | 钩子 | 裁决与观测 |
|---|---|---|
| 文件内容写 | `file_open`、`path_truncate`、`inode_setattr` | 检查写打开和截断。可写描述符在打开时裁决。`ftruncate` 由大小变更属性位覆盖。 |
| 目录项写 | `path_mknod`、`path_mkdir`、`path_rmdir`、`path_unlink`、`path_symlink`、`path_link`、`path_rename` | 按操作所在挂载裁决。重命名同时校验并记录源和目标。 |
| 属性与元数据写 | `path_chmod`、`path_chown`、`inode_setattr`、`inode_setxattr`、`inode_removexattr` | 检查权限、所有权、显式时间戳和扩展属性变更。自动时间戳更新不计入写入。inode 钩子依赖 VFS 的挂载写权限检查，区外挂载以只读方式提供。 |
| 运行时边界 | `bprm_check_security` | 策略拒绝已触发时阻止后续程序加载。宿主同时清空命令 cgroup。 |

OverlayFS 的 backing 文件访问和内核内部代理由外层 VFS 操作代表。拦截器通过 `MNT_NS_INTERNAL`、`FMODE_BACKING` 与内核代理凭据识别内部操作。

## 只读规则表与命令生命周期

每个环境的只读规则表保存发布版本 `epoch`、一个 `fs_write_mode` 及至多 32 个隔离挂载实例 ID，共 272 字节。用户态写入并冻结新的 inner map，再通过 `ARRAY_OF_MAPS` 一次替换。holder 重建后刷新挂载 ID。较新内核使用 `mnt_id_unique`，旧内核使用 `mnt_id`。

实例由 `flock` 保护并将 BPF 对象固定在 bpffs。托管环境分为 `holder`、`cmds` 和 `bg` cgroup。命令启动前，holder 通过匿名 `control_fd` 请求放行，宿主通过 `SO_PASSCRED` 得到真实 PID，先登记命令状态并将 PID 放入独立命令 cgroup，再回复允许执行。holder 用互斥 reaper 管理进程退出，`stdin` 通过只读描述符传入。

同一命令首次获准写入时置 `wrote` 并发送 `EVT_FIRST_WRITE`。隔离区内首次策略拒绝置 `deny_killed` 并发送 `EVT_DENY_KILL`。宿主消费事件，并通过命令状态轮询兜底。普通退出时清理命令 cgroup，存活的后台进程迁入 `bg` 并读取环境的当前规则。

启用实时拦截需要 BPF LSM、cgroup v2、bpffs，以及内核向生产路径钩子开放 `bpf_d_path`。挂载 ID 兼容路径适用于 Linux 5.14 起的内核，完整挂接仍取决于 helper 支持。15 个生产钩子全部加载、挂接、固定并启动事件处理后，后端才声明 `fs_intercept = true`。能力不可用时，控制面通过 `EffectGate` 门控要求实时文件限制的调用。

## 结果与已读写文件路径

命令输出全量缓冲。`block` 下，已写入的终态带 `effect_write_held { domain, rule_epoch }`。Instrumentation 暂存输出和终态，并向控制面报告分支暂停。控制面确认全量晋升后释放原结果，命令只执行一次。淘汰丢弃结果。`deny` 下，Runtime 返回 `policy_deny`，Runtime Proxy 以 `permission_denied` 交付。区外拒写可附 `filesystem_boundary` 及首次拒绝路径。

首次写信号以环境和动作 ID 去重，表示内核授予首次写许可。实际文件变化和持久化状态通过后续结果确认。启用 `action_writes` 时，`EVT_FILE_WRITE` 和首次写事件中的路径按命令聚合，输出沙箱内规范化绝对路径，例如 `/app/effect.txt.bak`。结果包含各隔离挂载的路径并排序去重。路径无法取得、事件丢失或超过容量时标记 `truncated`。

启用 `action_reads` 时，`file_open` 的只读分支先经 `isolated()` 过滤非隔离挂载（跳过 `/usr`、`/lib` 等只读系统目录），再以 `(cgroup_id, mnt_id, ino)` 经 `BPF_MAP_TYPE_LRU_HASH`（65536 项）在内核去重，经 4 MiB ringbuf 上报 `EVT_FILE_READ` 与 `EVT_DIR_READ`。用户态 `CommandReads` 对目录与折叠前缀统一保留尾部 `/`（根目录为 `"/"`），单目录达到 64 条或在容量压力下按最深满足阈值的非根目录自动折叠，防止大树遍历截断。未启用 BPF 时，`exec` 的 `action_reads` 保守回退为 `{"paths": [], "truncated": true}`。

结构化工具在 holder 内以同一规则表检查实际写入目标。`block` 下成功发生写入时标记暂存结果，例如 `replace_text` 产生改动。结构化工具直接记录修改后的目标路径，并在启用 `action_reads` 时记录 `read_file`、`list_directory`、`stat_path` 和 `resolve_path` 的规范化路径（目录附尾部 `/`）。未启用 BPF 时，`exec` 的已写文件路径可通过 `inotify` 观察隔离挂载的 OverlayFS upper 获得。
