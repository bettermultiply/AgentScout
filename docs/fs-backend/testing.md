# 文件系统 Backend 验证

先以普通用户构建，再从同一账号通过 `sudo` 运行文件系统基准。宿主需要 OverlayFS、loop、btrfs、`btrfs-progs` 与可写的挂载环境。验证实时写拦截还需要 BPF LSM 与 cgroup v2。

```bash
cargo build --workspace --examples
sudo env ASCOUT_BENCH_ITERS=1 ASCOUT_BENCH_SIZES=100 target/debug/examples/fs_bench
sudo target/debug/examples/fs_holder_bench
sudo target/debug/examples/fs_read_storm_bench
```

在专用测试宿主上启动特权 Adapter 后，用 `findmnt` 确认 `state_directory` 的类型为 Btrfs。使用 loop 镜像时检查 `discard=async`，并用 `losetup -j` 确认镜像与 loop 的关联；使用独立 Btrfs 状态挂载时不应新增镜像或 loop，停止 Adapter 后原挂载应保持不变。环境内应能读写 `/dev/shm` 并打开常用设备，`/proc` 只包含隔离的进程，`/sys` 沿用宿主挂载属性和调用者权限，状态目录及（若有）镜像的覆盖挂载只读。用 `id` 与 `/proc/self/status` 核对调用者的 UID/GID 及 `NoNewPrivs`。

物化验证使用普通用户可写的临时目录。让 Authority 修改多个挂载上的文件，并在宿主另行修改同一文件、删除待写路径、修改待重命名源目录下的文件并新增和删除文件。先确认预检返回相应冲突且未发布任何数据，再验证覆盖、跳过与舍弃。覆盖目录重定向时，确认目标保留宿主修改和新增的文件，反映宿主删除，并应用沙箱改动。移走源目录或将它替换为文件时，确认预检禁止覆盖。停止 Adapter 后重新检查挂载和 loop 关联。
