#include <linux/bpf.h>
#include <stddef.h>
#include <bpf/bpf_helpers.h>
#include <bpf/bpf_core_read.h>
#include <bpf/bpf_tracing.h>

#define CORE __attribute__((preserve_access_index))
#define ENOENT 2
#define E2BIG 7
#define EACCES 13
#define ENOTDIR 20
#define EINVAL 22
#define SIGKILL 9
#define AT_FDCWD -100
#define MAX_MOUNTS 32
#define MAX_PATH_DEPTH 32
#define PATH_BYTES 512
// Internal file mode from Linux include/linux/fs.h, not a userspace open flag.
#define FMODE_BACKING (1U << 24)
#define MAY_WRITE 2
#define PROT_WRITE 2
#define MAP_TYPE_MASK 0x0f
#define MAP_SHARED 0x01
#define MAP_SHARED_VALIDATE 0x03
#define PIPEFS_MAGIC 0x50495045
#define SOCKFS_MAGIC 0x534f434b
#define ANON_INODE_FS_MAGIC 0x09041934
#define DEVPTS_SUPER_MAGIC 0x1cd1
#define S_IFMT 0170000
#define S_IFCHR 0020000
#define S_IFDIR 0040000
#define S_IFREG 0100000

// ia_valid bits from Linux include/linux/fs.h.
#define ATTR_MODE      (1U << 0)
#define ATTR_UID       (1U << 1)
#define ATTR_GID       (1U << 2)
#define ATTR_SIZE      (1U << 3)
#define ATTR_ATIME_SET (1U << 7)
#define ATTR_MTIME_SET (1U << 8)
#define ATTR_TIMES_SET (1U << 16)
#define ATTR_TOUCH     (1U << 17)

struct dentry;
struct vfsmount { struct dentry *mnt_root; } CORE;
struct mnt_namespace;
struct mount {
    struct vfsmount mnt;
    struct mount *mnt_parent;
    struct dentry *mnt_mountpoint;
    int mnt_id;
    __u64 mnt_id_unique;
    struct mnt_namespace *mnt_ns;
} CORE;
struct qstr { const unsigned char *name; unsigned int len; } CORE;
struct super_block { unsigned long s_magic; } CORE;
struct inode { struct super_block *i_sb; unsigned short i_mode; unsigned int i_rdev; unsigned long i_ino; } CORE;
struct dentry { struct dentry *d_parent; struct qstr d_name; struct inode *d_inode; } CORE;
struct path { struct vfsmount *mnt; struct dentry *dentry; } CORE;
struct file { struct path f_path; unsigned int f_flags, f_mode; } CORE;
struct filename { const char *name; } CORE;
struct open_flags;
struct fs_struct { struct path root, pwd; } CORE;
struct fdtable { unsigned int max_fds; struct file **fd; } CORE;
struct files_struct { struct fdtable *fdt; } CORE;
struct linux_binprm;
struct mnt_idmap;
struct iattr { unsigned int ia_valid; } CORE;
struct inode;
struct cred;
struct task_struct {
    const struct cred *cred, *real_cred;
    struct fs_struct *fs;
    struct files_struct *files;
} CORE;

struct policy { __u64 epoch; __u32 fs_write_mode, pad; __u64 mounts[MAX_MOUNTS]; };
struct cached_path {
    int len;
    char path[PATH_BYTES];
};
struct event {
    __u64 cgroup_id, epoch;
    __u32 kind;
    int len;
    char path[PATH_BYTES];
};
struct path_scratch {
    struct event event;
    // The verifier bounds the variable leaf offset and helper size separately.
    char leaf_slack[PATH_BYTES];
    char rev[PATH_BYTES];
    char rev_slack[PATH_BYTES];
};
struct cmd_state {
    __u32 slot, record_writes, record_reads, wrote, deny_killed, dropped, reads_dropped, outside_denied;
    __u64 cmd_id, first_epoch, block_epoch;
};
struct inode_dedup_key { __u64 cgroup_id, mnt_id, ino; };
struct inode_epoch_key { __u64 cgroup_id, ino; };
struct dentry_create_key { __u64 cgroup_id, dentry_ptr; };
struct miss_dedup_key { __u64 cgroup_id, hash; };

enum {
    EVT_DENY_KILL = 1,
    EVT_FIRST_WRITE,
    EVT_FILE_WRITE,
    EVT_OUTSIDE_DENIED,
    EVT_FILE_READ,
    EVT_DIR_READ,
    EVT_FILE_CREATE,
    EVT_PATH_MISS,
};
enum { BLOCK = 2, DENY = 3 };
enum { MOUNT_CHECK_NONE, MOUNT_CHECK_PATH, MOUNT_CHECK_BACKING };

#define HASH(name, capacity, value_type) \
    struct { __uint(type, BPF_MAP_TYPE_HASH); __uint(max_entries, capacity); \
             __type(key, __u64); __type(value, value_type); } name SEC(".maps")

struct policy_array {
    __uint(type, BPF_MAP_TYPE_ARRAY);
    __uint(max_entries, 1);
    __type(key, __u32);
    __type(value, struct policy);
};
struct {
    __uint(type, BPF_MAP_TYPE_ARRAY_OF_MAPS);
    __uint(max_entries, 1024);
    __type(key, __u32);
    __array(values, struct policy_array);
} env_policy_outer_map SEC(".maps");
HASH(cmd_state_map, 4096, struct cmd_state);
HASH(write_epoch_map, 4096, __u32);
HASH(bg_cgroup_map, 1024, __u32);
HASH(trusted_holder_cgroups, 1024, __u8);
HASH(managed_env_cgroups, 1024, __u8);
struct {
    __uint(type, BPF_MAP_TYPE_TASK_STORAGE);
    __uint(map_flags, BPF_F_NO_PREALLOC);
    __type(key, int);
    __type(value, struct path_scratch);
} path_scratch_map SEC(".maps");
struct {
    __uint(type, BPF_MAP_TYPE_LRU_HASH);
    __uint(max_entries, 65536);
    __type(key, struct inode_dedup_key);
    __type(value, __u8);
} read_dedup_map SEC(".maps");
struct {
    __uint(type, BPF_MAP_TYPE_LRU_HASH);
    __uint(max_entries, 65536);
    __type(key, struct miss_dedup_key);
    __type(value, __u8);
} miss_dedup_map SEC(".maps");
struct {
    __uint(type, BPF_MAP_TYPE_LRU_HASH);
    __uint(max_entries, 65536);
    __type(key, struct inode_dedup_key);
    __type(value, __u32);
} write_dedup_map SEC(".maps");
struct {
    __uint(type, BPF_MAP_TYPE_LRU_HASH);
    __uint(max_entries, 8192);
    __type(key, struct inode_dedup_key);
    __type(value, struct cached_path);
} open_path_map SEC(".maps");
struct {
    __uint(type, BPF_MAP_TYPE_LRU_HASH);
    __uint(max_entries, 4096);
    __type(key, struct dentry_create_key);
    __type(value, __u8);
} created_dentry_map SEC(".maps");
struct {
    __uint(type, BPF_MAP_TYPE_LRU_HASH);
    __uint(max_entries, 65536);
    __type(key, struct inode_epoch_key);
    __type(value, __u32);
} recorded_inode_map SEC(".maps");
struct { __uint(type, BPF_MAP_TYPE_RINGBUF); __uint(max_entries, 4 << 20); } events_rb SEC(".maps");

static __always_inline struct mount *path_mount(const struct path *path)
{
    struct vfsmount *mnt = BPF_CORE_READ(path, mnt);
    if (!mnt)
        return NULL;
    return (void *)((char *)mnt - bpf_core_field_offset(struct mount, mnt));
}

static __always_inline int internal_mount(const struct path *path, int mount_check)
{
    struct mount *mount = path_mount(path);
    struct mnt_namespace *ns;
    if (!mount || BPF_CORE_READ_INTO(&ns, mount, mnt_ns))
        return 0;
    // clone_private_mount() sets MNT_NS_INTERNAL to ERR_PTR(-EINVAL).
    // A NULL namespace can also mean a detached mount. Require FMODE_BACKING then.
    return (unsigned long)ns == (unsigned long)-EINVAL ||
           (mount_check == MOUNT_CHECK_BACKING && !ns);
}

static __always_inline __u64 mount_id(const struct path *path)
{
    struct mount *mount = path_mount(path);
    if (!mount)
        return 0;
    if (bpf_core_field_exists(struct mount, mnt_id_unique))
        return BPF_CORE_READ(mount, mnt_id_unique);
    return (__u32)BPF_CORE_READ(mount, mnt_id);
}

static __always_inline int kill_denied(void)
{
    bpf_send_signal(SIGKILL);
    return -EACCES;
}

static __always_inline int isolated_mount(const struct policy *policy, __u64 mount)
{
    for (int i = 0; i < MAX_MOUNTS; i++)
        if (mount && policy->mounts[i] == mount)
            return 1;
    return 0;
}

static __always_inline int isolated(const struct policy *policy, const struct path *path)
{
    return isolated_mount(policy, mount_id(path));
}

static __always_inline int harmless_dentry(const struct dentry *dentry)
{
    if (!dentry)
        return 0;
    struct inode *inode = BPF_CORE_READ(dentry, d_inode);
    if (!inode)
        return 0;
    struct super_block *sb = BPF_CORE_READ(inode, i_sb);
    if (sb) {
        unsigned long magic = BPF_CORE_READ(sb, s_magic);
        if (magic == PIPEFS_MAGIC || magic == SOCKFS_MAGIC ||
            magic == ANON_INODE_FS_MAGIC || magic == DEVPTS_SUPER_MAGIC)
            return 1;
    }
    unsigned int mode = BPF_CORE_READ(inode, i_mode);
    if ((mode & S_IFMT) != S_IFCHR)
        return 0;
    unsigned int rdev = BPF_CORE_READ(inode, i_rdev);
    unsigned int major = rdev >> 20;
    unsigned int minor = rdev & 0xfffff;
    return (major == 1 && (minor == 3 || minor == 5 || minor == 7 || minor == 8 || minor == 9)) ||
           (major == 5 && minor == 0);
}

static __always_inline void read_path(const struct path *path, struct dentry *leaf, struct event *event)
{
    if (!path)
        return;
    int n = bpf_d_path(path, event->path, sizeof(event->path));
    if (n <= 0 || n > PATH_BYTES)
        return;
    event->len = n - 1;
    if (leaf) {
        int root = n == 2 && event->path[0] == '/';
        __u32 start = root ? 1 : n;
        __u32 len = BPF_CORE_READ(leaf, d_name.len);
        const unsigned char *name = BPF_CORE_READ(leaf, d_name.name);
        event->len = -1;
        if (start > 0 && start < PATH_BYTES && len > 0 && len < PATH_BYTES &&
            len < PATH_BYTES - start) {
            if (!root)
                event->path[start - 1] = '/';
            if (!bpf_probe_read_kernel(event->path + start, len, name))
                event->len = start + len;
        }
    }
}

static __always_inline __u32 current_write_epoch(__u64 cgroup_id)
{
    __u32 *ep = bpf_map_lookup_elem(&write_epoch_map, &cgroup_id);
    return ep ? *ep : 0;
}

static __always_inline void mark_inode_recorded(__u64 cgroup_id, const struct path *path, struct dentry *leaf)
{
    struct dentry *d = leaf ? leaf : (path ? BPF_CORE_READ(path, dentry) : NULL);
    struct inode *inode = d ? BPF_CORE_READ(d, d_inode) : NULL;
    if (!inode)
        return;
    struct inode_epoch_key key = {
        .cgroup_id = cgroup_id,
        .ino = BPF_CORE_READ(inode, i_ino),
    };
    __u32 cur_epoch = current_write_epoch(cgroup_id);
    bpf_map_update_elem(&recorded_inode_map, &key, &cur_epoch, BPF_ANY);
}

static __always_inline int inode_already_recorded(__u64 cgroup_id, struct dentry *d)
{
    struct inode *inode = d ? BPF_CORE_READ(d, d_inode) : NULL;
    if (!inode)
        return 0;
    struct inode_epoch_key key = {
        .cgroup_id = cgroup_id,
        .ino = BPF_CORE_READ(inode, i_ino),
    };
    __u32 *seen = bpf_map_lookup_elem(&recorded_inode_map, &key);
    return seen && *seen == current_write_epoch(cgroup_id);
}

static __always_inline int write_paths(const struct path *path, struct dentry *leaf,
                                       const struct path *other, struct dentry *other_leaf,
                                       int mount_check, int allow_d_path, __u32 record_kind)
{
    __u64 id = bpf_get_current_cgroup_id();
    struct cmd_state *cmd = bpf_map_lookup_elem(&cmd_state_map, &id);
    __u32 slot;
    if (cmd) {
        if (cmd->deny_killed)
            return kill_denied();
        slot = cmd->slot;
    } else {
        __u32 *background = bpf_map_lookup_elem(&bg_cgroup_map, &id);
        if (background) {
            slot = *background;
        } else {
            if (bpf_map_lookup_elem(&trusted_holder_cgroups, &id))
                return 0;
            for (int level = 0; level < 32; level++) {
                __u64 ancestor = bpf_get_current_ancestor_cgroup_id(level);
                if (!ancestor)
                    break;
                if (bpf_map_lookup_elem(&managed_env_cgroups, &ancestor))
                    return -EACCES;
            }
            return 0;
        }
    }
    __u32 zero = 0;
    void *inner = bpf_map_lookup_elem(&env_policy_outer_map, &slot);
    if (!inner)
        return -EACCES;
    struct policy *policy = bpf_map_lookup_elem(inner, &zero);
    if (!policy)
        return -EACCES;
    // OverlayFS uses overridden credentials for backing filesystem operations.
    // Attribute those operations to the outer VFS hooks and its visible path.
    struct task_struct *task = bpf_get_current_task_btf();
    const struct cred *cred = BPF_CORE_READ(task, cred);
    const struct cred *real_cred = BPF_CORE_READ(task, real_cred);
    if (cred && real_cred && cred != real_cred)
        return 0;
    if (mount_check != MOUNT_CHECK_NONE && internal_mount(path, mount_check) &&
        (!other || internal_mount(other, mount_check)))
        return 0;
    // Pathless inode hooks run after VFS has acquired write access to the
    // mount. The sandbox mounts all non-isolated filesystem trees read-only.
    int outside = path && !isolated(policy, path);
    if (!outside && other && !isolated(policy, other)) {
        outside = 1;
        path = other;
        leaf = other_leaf;
    }
    __u32 kind = 0;
    int emit_first_write = 0;
    if (outside) {
        if (!cmd || __sync_val_compare_and_swap(&cmd->outside_denied, 0, 1))
            return -EACCES;
        kind = EVT_OUTSIDE_DENIED;
    } else if (policy->fs_write_mode == DENY) {
        if (!cmd || __sync_val_compare_and_swap(&cmd->deny_killed, 0, 1))
            return kill_denied();
        kind = EVT_DENY_KILL;
    } else {
        if (!cmd)
            return 0;
        if (policy->fs_write_mode == BLOCK)
            __sync_val_compare_and_swap(&cmd->block_epoch, 0, policy->epoch);
        if (__sync_val_compare_and_swap(&cmd->wrote, 0, 1) == 0) {
            cmd->first_epoch = policy->epoch;
            emit_first_write = 1;
        }
        if (cmd->record_writes && record_kind != 0) {
            kind = record_kind;
        } else if (!emit_first_write) {
            return 0;
        }
    }
    int record = cmd->record_writes && record_kind != 0 &&
                 kind != EVT_DENY_KILL && kind != EVT_OUTSIDE_DENIED;
    struct path_scratch *scratch = bpf_task_storage_get(&path_scratch_map, task, NULL, BPF_LOCAL_STORAGE_GET_F_CREATE);
    if (scratch) {
        struct event *event = &scratch->event;
        if (emit_first_write) {
            __builtin_memset(event, 0, sizeof(*event));
            event->cgroup_id = id;
            event->epoch = policy->epoch;
            event->kind = EVT_FIRST_WRITE;
            event->len = -1;
            if (allow_d_path)
                read_path(path, leaf, event);
            bpf_ringbuf_output(&events_rb, event, sizeof(*event), 0);
        }
        if (kind != 0) {
            __builtin_memset(event, 0, sizeof(*event));
            event->cgroup_id = id;
            event->epoch = policy->epoch;
            event->kind = kind;
            event->len = -1;
            if (allow_d_path && (record || kind == EVT_OUTSIDE_DENIED))
                read_path(path, leaf, event);
            if (bpf_ringbuf_output(&events_rb, event, sizeof(*event), 0) && record) {
                __sync_fetch_and_add(&cmd->dropped, 1);
            } else if (allow_d_path && record && event->len > 0) {
                mark_inode_recorded(id, path, leaf);
            }
            if (allow_d_path && record && other) {
                event->kind = EVT_FILE_WRITE;
                event->len = -1;
                read_path(other, other_leaf, event);
                if (bpf_ringbuf_output(&events_rb, event, sizeof(*event), 0)) {
                    __sync_fetch_and_add(&cmd->dropped, 1);
                } else if (event->len > 0) {
                    mark_inode_recorded(id, other, other_leaf);
                }
            }
        }
    } else if (record) {
        __sync_fetch_and_add(&cmd->dropped, 1);
    }
    if (kind == EVT_DENY_KILL)
        return kill_denied();
    return outside ? -EACCES : 0;
}

#define write_path(path, leaf, allow_d_path, record_kind) \
    write_paths(path, leaf, NULL, NULL, MOUNT_CHECK_PATH, allow_d_path, record_kind)

static __always_inline int write_inode(struct dentry *d)
{
    __u64 id = bpf_get_current_cgroup_id();
    __u32 record_kind = inode_already_recorded(id, d) ? 0 : EVT_FILE_WRITE;
    return write_paths(NULL, NULL, NULL, NULL, MOUNT_CHECK_NONE, 0, record_kind);
}

static __always_inline int record_read(struct file *file, struct dentry *dentry)
{
    __u64 id = bpf_get_current_cgroup_id();
    struct cmd_state *cmd = bpf_map_lookup_elem(&cmd_state_map, &id);
    if (!cmd || !cmd->record_reads)
        return 0;
    __u32 slot = cmd->slot;
    __u32 zero = 0;
    void *inner = bpf_map_lookup_elem(&env_policy_outer_map, &slot);
    if (!inner)
        return 0;
    struct policy *policy = bpf_map_lookup_elem(inner, &zero);
    if (!policy)
        return 0;
    struct task_struct *task = bpf_get_current_task_btf();
    const struct cred *cred = BPF_CORE_READ(task, cred);
    const struct cred *real_cred = BPF_CORE_READ(task, real_cred);
    if (cred && real_cred && cred != real_cred)
        return 0;
    const struct path *path = __builtin_preserve_access_index(&file->f_path);
    int mount_check = BPF_CORE_READ(file, f_mode) & FMODE_BACKING ? MOUNT_CHECK_BACKING : MOUNT_CHECK_PATH;
    if (internal_mount(path, mount_check))
        return 0;
    __u64 mnt = mount_id(path);
    if (!isolated_mount(policy, mnt))
        return 0;
    struct inode *inode = dentry ? BPF_CORE_READ(dentry, d_inode) : NULL;
    if (!inode)
        return 0;
    __u64 ino = BPF_CORE_READ(inode, i_ino);
    unsigned short mode = BPF_CORE_READ(inode, i_mode);
    struct inode_dedup_key key = { .cgroup_id = id, .mnt_id = mnt, .ino = ino };
    if (cmd->record_reads == 1 && bpf_map_lookup_elem(&read_dedup_map, &key))
        return 0;
    struct path_scratch *scratch = bpf_task_storage_get(&path_scratch_map, task, NULL, BPF_LOCAL_STORAGE_GET_F_CREATE);
    if (!scratch) {
        __sync_fetch_and_add(&cmd->reads_dropped, 1);
        return 0;
    }
    struct event *event = &scratch->event;
    __builtin_memset(event, 0, sizeof(*event));
    event->cgroup_id = id;
    event->epoch = policy->epoch;
    event->kind = ((mode & S_IFMT) == S_IFDIR) ? EVT_DIR_READ : EVT_FILE_READ;
    event->len = -1;
    read_path(path, NULL, event);
    if (bpf_ringbuf_output(&events_rb, event, sizeof(*event), 0)) {
        __sync_fetch_and_add(&cmd->reads_dropped, 1);
    } else if (cmd->record_reads == 1) {
        __u8 one = 1;
        bpf_map_update_elem(&read_dedup_map, &key, &one, BPF_ANY);
    }
    return 0;
}

static __always_inline void cache_open_path(struct file *file, struct dentry *dentry)
{
    __u64 id = bpf_get_current_cgroup_id();
    struct cmd_state *cmd = bpf_map_lookup_elem(&cmd_state_map, &id);
    if (!cmd || !cmd->record_writes)
        return;
    __u32 slot = cmd->slot;
    __u32 zero = 0;
    void *inner = bpf_map_lookup_elem(&env_policy_outer_map, &slot);
    if (!inner)
        return;
    struct policy *policy = bpf_map_lookup_elem(inner, &zero);
    if (!policy)
        return;
    struct task_struct *task = bpf_get_current_task_btf();
    const struct cred *cred = BPF_CORE_READ(task, cred);
    const struct cred *real_cred = BPF_CORE_READ(task, real_cred);
    if (cred && real_cred && cred != real_cred)
        return;
    const struct path *path = __builtin_preserve_access_index(&file->f_path);
    int mount_check = BPF_CORE_READ(file, f_mode) & FMODE_BACKING ? MOUNT_CHECK_BACKING : MOUNT_CHECK_PATH;
    if (internal_mount(path, mount_check))
        return;
    __u64 mnt = mount_id(path);
    if (!isolated_mount(policy, mnt))
        return;
    struct inode *inode = dentry ? BPF_CORE_READ(dentry, d_inode) : NULL;
    if (!inode)
        return;
    __u64 ino = BPF_CORE_READ(inode, i_ino);
    struct path_scratch *scratch = bpf_task_storage_get(&path_scratch_map, task, NULL, BPF_LOCAL_STORAGE_GET_F_CREATE);
    if (!scratch)
        return;
    struct event *event = &scratch->event;
    __builtin_memset(event, 0, sizeof(*event));
    event->len = -1;
    read_path(path, NULL, event);
    if (event->len <= 0)
        return;
    struct inode_dedup_key key = { .cgroup_id = id, .mnt_id = mnt, .ino = ino };
    bpf_map_update_elem(&open_path_map, &key, &event->len, BPF_ANY);
}

static __always_inline int record_write_file(struct file *file, int allow_d_path)
{
    __u64 id = bpf_get_current_cgroup_id();
    struct cmd_state *cmd = bpf_map_lookup_elem(&cmd_state_map, &id);
    if (!cmd || !cmd->record_writes)
        return 0;
    struct dentry *dentry = BPF_CORE_READ(&file->f_path, dentry);
    if (harmless_dentry(dentry))
        return 0;
    __u32 slot = cmd->slot;
    __u32 zero = 0;
    void *inner = bpf_map_lookup_elem(&env_policy_outer_map, &slot);
    if (!inner)
        return 0;
    struct policy *policy = bpf_map_lookup_elem(inner, &zero);
    if (!policy)
        return 0;
    struct task_struct *task = bpf_get_current_task_btf();
    const struct cred *cred = BPF_CORE_READ(task, cred);
    const struct cred *real_cred = BPF_CORE_READ(task, real_cred);
    if (cred && real_cred && cred != real_cred)
        return 0;
    const struct path *path = __builtin_preserve_access_index(&file->f_path);
    int mount_check = BPF_CORE_READ(file, f_mode) & FMODE_BACKING ? MOUNT_CHECK_BACKING : MOUNT_CHECK_PATH;
    if (internal_mount(path, mount_check))
        return 0;
    __u64 mnt = mount_id(path);
    if (!isolated_mount(policy, mnt))
        return 0;
    struct inode *inode = dentry ? BPF_CORE_READ(dentry, d_inode) : NULL;
    if (!inode)
        return 0;
    __u64 ino = BPF_CORE_READ(inode, i_ino);
    __u32 cur_epoch = current_write_epoch(id);
    struct inode_dedup_key key = { .cgroup_id = id, .mnt_id = mnt, .ino = ino };
    __u32 *seen_epoch = bpf_map_lookup_elem(&write_dedup_map, &key);
    if (seen_epoch && *seen_epoch == cur_epoch)
        return 0;
    struct path_scratch *scratch = bpf_task_storage_get(&path_scratch_map, task, NULL, BPF_LOCAL_STORAGE_GET_F_CREATE);
    if (!scratch) {
        __sync_fetch_and_add(&cmd->dropped, 1);
        return 0;
    }
    struct event *event = &scratch->event;
    __builtin_memset(event, 0, sizeof(*event));
    event->cgroup_id = id;
    event->epoch = policy->epoch;
    event->kind = EVT_FILE_WRITE;
    event->len = -1;
    if (allow_d_path) {
        read_path(path, NULL, event);
    } else {
        struct cached_path *cached = bpf_map_lookup_elem(&open_path_map, &key);
        if (cached && cached->len > 0 && cached->len <= PATH_BYTES) {
            event->len = cached->len;
            __builtin_memcpy(event->path, cached->path, PATH_BYTES);
        }
    }
    if (bpf_ringbuf_output(&events_rb, event, sizeof(*event), 0)) {
        __sync_fetch_and_add(&cmd->dropped, 1);
    } else {
        bpf_map_update_elem(&write_dedup_map, &key, &cur_epoch, BPF_ANY);
        if (event->len > 0) {
            struct inode_epoch_key ikey = { .cgroup_id = id, .ino = ino };
            bpf_map_update_elem(&recorded_inode_map, &ikey, &cur_epoch, BPF_ANY);
        }
    }
    return 0;
}

#define HOOK(name, ...) SEC("lsm/" #name) int BPF_PROG(name, __VA_ARGS__)
#define CHAIN if (ret != 0) return ret

HOOK(inode_create, struct inode *dir, struct dentry *dentry, unsigned short mode, int ret)
{
    CHAIN;
    if (!dentry)
        return 0;
    __u64 id = bpf_get_current_cgroup_id();
    struct cmd_state *cmd = bpf_map_lookup_elem(&cmd_state_map, &id);
    if (!cmd || !cmd->record_writes)
        return 0;
    struct task_struct *task = bpf_get_current_task_btf();
    const struct cred *cred = BPF_CORE_READ(task, cred);
    const struct cred *real_cred = BPF_CORE_READ(task, real_cred);
    if (cred && real_cred && cred != real_cred)
        return 0;
    struct dentry_create_key key = { .cgroup_id = id, .dentry_ptr = (__u64)dentry };
    __u8 one = 1;
    bpf_map_update_elem(&created_dentry_map, &key, &one, BPF_ANY);
    return 0;
}
HOOK(file_open, struct file *file, int ret)
{
    CHAIN;
    struct dentry *dentry = BPF_CORE_READ(&file->f_path, dentry);
    if (harmless_dentry(dentry))
        return 0;
    int is_fresh_create = 0;
    if (dentry) {
        struct dentry_create_key ckey = {
            .cgroup_id = bpf_get_current_cgroup_id(),
            .dentry_ptr = (__u64)dentry,
        };
        if (bpf_map_lookup_elem(&created_dentry_map, &ckey)) {
            bpf_map_delete_elem(&created_dentry_map, &ckey);
            is_fresh_create = 1;
        }
    }
    unsigned int flags = BPF_CORE_READ(file, f_flags);
    unsigned int acc = flags & 3;
    int is_trunc = (flags & 01000) != 0;
    if (acc == 0 && !is_trunc && !is_fresh_create)
        return record_read(file, dentry);
    if (acc == 2)
        record_read(file, dentry);
    int mount_check = BPF_CORE_READ(file, f_mode) & FMODE_BACKING ? MOUNT_CHECK_BACKING : MOUNT_CHECK_PATH;
    __u32 record_kind = is_fresh_create ? EVT_FILE_CREATE : (is_trunc ? EVT_FILE_WRITE : 0);
    int rc = write_paths(__builtin_preserve_access_index(&file->f_path), NULL, NULL, NULL,
                         mount_check, 1, record_kind);
    if (rc == 0 && acc != 0)
        cache_open_path(file, dentry);
    return rc;
}
HOOK(file_permission, struct file *file, int mask, int ret)
{
    CHAIN;
    if (!(mask & MAY_WRITE))
        return 0;
    return record_write_file(file, 0);
}
HOOK(mmap_file, struct file *file, unsigned long reqprot, unsigned long prot, unsigned long flags, int ret)
{
    CHAIN;
    unsigned long map_type = flags & MAP_TYPE_MASK;
    if (!file || !(prot & PROT_WRITE) || (map_type != MAP_SHARED && map_type != MAP_SHARED_VALIDATE))
        return 0;
    return record_write_file(file, 1);
}
HOOK(path_mknod, const struct path *dir, struct dentry *d, unsigned short mode, unsigned int dev, int ret)
{
    CHAIN;
    // Regular file creation via open(O_CREAT) proceeds to inode_create + file_open,
    // which emits EVT_FILE_CREATE with a full bpf_d_path. Keep enforcement here without
    // emitting a pathless write event that would force truncated=true on every new file.
    unsigned int ftype = mode & S_IFMT;
    __u32 record_kind = (ftype == 0 || ftype == S_IFREG) ? 0 : EVT_FILE_WRITE;
    return write_path(dir, d, 0, record_kind);
}
HOOK(path_mkdir, const struct path *dir, struct dentry *d, unsigned short mode, int ret)
{ CHAIN; return write_path(dir, d, 1, EVT_FILE_WRITE); }
HOOK(path_rmdir, const struct path *dir, struct dentry *d, int ret)
{ CHAIN; return write_path(dir, d, 1, EVT_FILE_WRITE); }
HOOK(path_unlink, const struct path *dir, struct dentry *d, int ret)
{ CHAIN; return write_path(dir, d, 1, EVT_FILE_WRITE); }
HOOK(path_symlink, const struct path *dir, struct dentry *d, const char *name, int ret)
{ CHAIN; return write_path(dir, d, 1, EVT_FILE_CREATE); }
HOOK(path_link, struct dentry *old, const struct path *dir, struct dentry *d, int ret)
{ CHAIN; return write_path(dir, d, 1, EVT_FILE_CREATE); }
HOOK(path_rename, const struct path *old_dir, struct dentry *old, const struct path *dir,
     struct dentry *d, unsigned int flags, int ret)
{
    CHAIN;
    return write_paths(old_dir, old, dir, d, MOUNT_CHECK_PATH, 1, EVT_FILE_WRITE);
}
HOOK(path_truncate, const struct path *path, int ret)
{ CHAIN; return write_path(path, NULL, 1, EVT_FILE_WRITE); }
HOOK(path_chmod, const struct path *path, unsigned short mode, int ret)
{ CHAIN; return write_path(path, NULL, 1, EVT_FILE_WRITE); }
HOOK(path_chown, const struct path *path, __u32 uid, __u32 gid, int ret)
{ CHAIN; return write_path(path, NULL, 1, EVT_FILE_WRITE); }
HOOK(inode_setattr, struct mnt_idmap *idmap, struct dentry *d, struct iattr *attr, int ret)
{
    CHAIN;
    unsigned int valid;
    if (bpf_core_read(&valid, sizeof(valid), &attr->ia_valid) == 0 &&
        !(valid & (ATTR_MODE | ATTR_UID | ATTR_GID | ATTR_SIZE | ATTR_ATIME_SET |
                   ATTR_MTIME_SET | ATTR_TIMES_SET | ATTR_TOUCH)))
        return 0;
    return write_inode(d);
}
HOOK(inode_setxattr, struct mnt_idmap *idmap, struct dentry *d, const char *name,
     const void *value, unsigned long size, int flags, int ret)
{ CHAIN; return write_inode(d); }
HOOK(inode_removexattr, struct mnt_idmap *idmap, struct dentry *d, const char *name, int ret)
{ CHAIN; return write_inode(d); }
HOOK(bprm_check_security, struct linux_binprm *bprm, int ret)
{
    CHAIN;
    __u64 id = bpf_get_current_cgroup_id();
    struct cmd_state *cmd = bpf_map_lookup_elem(&cmd_state_map, &id);
    return cmd && cmd->deny_killed ? kill_denied() : 0;
}

struct resolved_path {
    struct mount *mnt;
    struct dentry *dentry;
};

static __always_inline struct mount *vfsmount_to_mount(struct vfsmount *mnt)
{
    if (!mnt)
        return NULL;
    return (void *)((char *)mnt - bpf_core_field_offset(struct mount, mnt));
}

static __always_inline __u64 mount_unique_id(struct mount *mount)
{
    if (!mount)
        return 0;
    if (bpf_core_field_exists(struct mount, mnt_id_unique))
        return BPF_CORE_READ(mount, mnt_id_unique);
    return (__u32)BPF_CORE_READ(mount, mnt_id);
}

static __always_inline int resolve_dfd_path(struct task_struct *task, int dfd,
                                            struct resolved_path *out,
                                            struct resolved_path *fs_root)
{
    struct fs_struct *fs = BPF_CORE_READ(task, fs);
    if (!fs)
        return -1;
    fs_root->mnt = vfsmount_to_mount(BPF_CORE_READ(fs, root.mnt));
    fs_root->dentry = BPF_CORE_READ(fs, root.dentry);
    if (dfd == AT_FDCWD) {
        out->mnt = vfsmount_to_mount(BPF_CORE_READ(fs, pwd.mnt));
        out->dentry = BPF_CORE_READ(fs, pwd.dentry);
        return (out->mnt && out->dentry) ? 0 : -1;
    }
    if (dfd < 0)
        return -1;
    struct files_struct *files = BPF_CORE_READ(task, files);
    struct fdtable *fdt = files ? BPF_CORE_READ(files, fdt) : NULL;
    if (!fdt)
        return -1;
    unsigned int max_fds = BPF_CORE_READ(fdt, max_fds);
    if ((unsigned int)dfd >= max_fds)
        return -1;
    struct file **fd_array = BPF_CORE_READ(fdt, fd);
    if (!fd_array)
        return -1;
    struct file *f = NULL;
    if (bpf_probe_read_kernel(&f, sizeof(f), fd_array + (unsigned int)dfd) || !f)
        return -1;
    out->mnt = vfsmount_to_mount(BPF_CORE_READ(f, f_path.mnt));
    out->dentry = BPF_CORE_READ(f, f_path.dentry);
    return (out->mnt && out->dentry) ? 0 : -1;
}

static __always_inline int build_relative_miss_path(const struct resolved_path *base,
                                                    const struct resolved_path *fs_root,
                                                    struct path_scratch *scratch,
                                                    const char *name_ptr,
                                                    __u32 rel_len,
                                                    int overlong)
{
    struct dentry *d = base->dentry;
    struct mount *mnt = base->mnt;
    struct dentry *root_d = fs_root->dentry;
    struct mount *root_mnt = fs_root->mnt;
    if (!d || !mnt)
        return -1;
    struct dentry *mnt_root = BPF_CORE_READ(mnt, mnt.mnt_root);
    __u32 pos = PATH_BYTES;
    int reached_root = 0;

    for (int i = 0; i < MAX_PATH_DEPTH; i++) {
        if (d == root_d && mnt == root_mnt) {
            reached_root = 1;
            break;
        }
        if (d == mnt_root) {
            struct mount *parent_mnt = BPF_CORE_READ(mnt, mnt_parent);
            if (!parent_mnt || parent_mnt == mnt) {
                reached_root = 1;
                break;
            }
            d = BPF_CORE_READ(mnt, mnt_mountpoint);
            mnt = parent_mnt;
            mnt_root = BPF_CORE_READ(mnt, mnt.mnt_root);
            if (!d)
                return -1;
            continue;
        }
        struct dentry *parent = BPF_CORE_READ(d, d_parent);
        if (!parent || parent == d) {
            reached_root = 1;
            break;
        }
        __u32 dlen = BPF_CORE_READ(d, d_name.len);
        const unsigned char *dname = BPF_CORE_READ(d, d_name.name);
        if (dlen == 0 || dlen >= PATH_BYTES || dlen + 1 > pos)
            return -1;
        pos -= dlen;
        __u32 write_off = pos & (PATH_BYTES - 1);
        __u32 copy_len = dlen & (PATH_BYTES - 1);
        if (copy_len == 0 || bpf_probe_read_kernel(scratch->rev + write_off, copy_len, dname))
            return -1;
        pos -= 1;
        scratch->rev[pos & (PATH_BYTES - 1)] = '/';
        d = parent;
    }

    if (!reached_root)
        return -1;
    __u32 base_len = PATH_BYTES - pos;
    struct event *event = &scratch->event;

    if (base_len == 0) {
        event->path[0] = '/';
        if (!overlong && rel_len > 0 && rel_len < PATH_BYTES) {
            __u32 safe_rel = rel_len & (PATH_BYTES - 1);
            if (safe_rel == 0 || bpf_probe_read_kernel(event->path + 1, safe_rel, scratch->leaf_slack))
                return -1;
            event->len = 1 + (int)safe_rel;
            return 0;
        }
        if (bpf_probe_read_kernel(event->path + 1, PATH_BYTES - 1, name_ptr))
            event->path[0] = 0;
        return -1;
    }

    if (base_len >= PATH_BYTES)
        return -1;
    __u32 safe_base = base_len & (PATH_BYTES - 1);
    __u32 safe_pos = pos & (PATH_BYTES - 1);
    if (safe_base == 0 || bpf_probe_read_kernel(event->path, safe_base, scratch->rev + safe_pos))
        return -1;
    event->path[safe_base] = '/';

    if (!overlong && rel_len > 0 && rel_len < PATH_BYTES && safe_base + 1 + rel_len <= PATH_BYTES) {
        __u32 safe_rel = rel_len & (PATH_BYTES - 1);
        if (safe_rel == 0 || bpf_probe_read_kernel(event->path + safe_base + 1, safe_rel, scratch->leaf_slack))
            return -1;
        event->len = (int)(safe_base + 1 + safe_rel);
        return 0;
    }

    __u32 rem = (PATH_BYTES - 1 - safe_base) & (PATH_BYTES - 1);
    if (rem > 0 && bpf_probe_read_kernel(event->path + safe_base + 1, rem, name_ptr))
        event->path[0] = 0;
    return -1;
}

static __always_inline __u64 hash_path(const char *buf, int len, __u64 seed)
{
    __u64 h = seed;
    for (int i = 0; i < PATH_BYTES; i++) {
        if (i >= len)
            break;
        h ^= (__u8)buf[i];
        h *= 1099511628211ULL;
    }
    return h;
}

static __always_inline int record_miss(int dfd, struct filename *name, long err)
{
    if (err != -ENOENT && err != -ENOTDIR)
        return 0;
    if (!name || (unsigned long)name >= (unsigned long)-4095UL)
        return 0;
    __u64 id = bpf_get_current_cgroup_id();
    struct cmd_state *cmd = bpf_map_lookup_elem(&cmd_state_map, &id);
    if (!cmd || !cmd->record_reads)
        return 0;
    __u32 slot = cmd->slot;
    __u32 zero = 0;
    void *inner = bpf_map_lookup_elem(&env_policy_outer_map, &slot);
    if (!inner)
        return 0;
    struct policy *policy = bpf_map_lookup_elem(inner, &zero);
    if (!policy)
        return 0;
    struct task_struct *task = bpf_get_current_task_btf();
    const struct cred *cred = BPF_CORE_READ(task, cred);
    const struct cred *real_cred = BPF_CORE_READ(task, real_cred);
    if (cred && real_cred && cred != real_cred)
        return 0;
    struct path_scratch *scratch = bpf_task_storage_get(&path_scratch_map, task, NULL, BPF_LOCAL_STORAGE_GET_F_CREATE);
    if (!scratch) {
        __sync_fetch_and_add(&cmd->reads_dropped, 1);
        return 0;
    }
    const char *name_ptr = BPF_CORE_READ(name, name);
    if (!name_ptr)
        return 0;

    struct event *event = &scratch->event;
    __builtin_memset(event, 0, sizeof(*event));
    event->cgroup_id = id;
    event->epoch = policy->epoch;
    event->kind = EVT_PATH_MISS;
    event->len = -1;

    long rlen = bpf_probe_read_kernel_str(scratch->leaf_slack, PATH_BYTES, name_ptr);
    int overlong = (rlen == -E2BIG);
    if (overlong) {
        if (bpf_probe_read_kernel(scratch->leaf_slack, PATH_BYTES, name_ptr))
            return 0;
    } else if (rlen <= 1) {
        return 0;
    }
    __u32 rel_len = overlong ? 0 : (__u32)(rlen - 1);

    if (scratch->leaf_slack[0] == '/') {
        __builtin_memcpy(event->path, scratch->leaf_slack, PATH_BYTES);
        if (!overlong && rel_len < PATH_BYTES)
            event->len = (int)rel_len;
    } else {
        struct resolved_path base = {}, fs_root = {};
        if (resolve_dfd_path(task, dfd, &base, &fs_root) == 0) {
            int base_isolated = isolated_mount(policy, mount_unique_id(base.mnt));
            if (build_relative_miss_path(&base, &fs_root, scratch, name_ptr, rel_len, overlong) != 0 &&
                !base_isolated && event->path[0] != '/')
                return 0;
        } else {
            return 0;
        }
    }

    int has_dedup_bytes = event->len > 0 || event->path[0] == '/';
    if (has_dedup_bytes && cmd->record_reads == 1) {
        int hlen = event->len > 0 ? event->len : PATH_BYTES;
        __u64 seed = event->len > 0 ? 14695981039346656037ULL : 14695981039346656039ULL;
        struct miss_dedup_key mkey = {
            .cgroup_id = id,
            .hash = hash_path(event->path, hlen, seed),
        };
        if (bpf_map_lookup_elem(&miss_dedup_map, &mkey))
            return 0;
        if (bpf_ringbuf_output(&events_rb, event, sizeof(*event), 0)) {
            __sync_fetch_and_add(&cmd->reads_dropped, 1);
        } else {
            __u8 one = 1;
            bpf_map_update_elem(&miss_dedup_map, &mkey, &one, BPF_ANY);
        }
        return 0;
    }

    if (bpf_ringbuf_output(&events_rb, event, sizeof(*event), 0))
        __sync_fetch_and_add(&cmd->reads_dropped, 1);
    return 0;
}

SEC("fexit/filename_lookup")
int BPF_PROG(fexit_filename_lookup, int dfd, struct filename *name, unsigned int flags,
             struct path *path, struct path *root, int ret)
{
    return record_miss(dfd, name, ret);
}

SEC("fexit/do_filp_open")
int BPF_PROG(fexit_do_filp_open, int dfd, struct filename *pathname,
             const struct open_flags *op, struct file *ret)
{
    return record_miss(dfd, pathname, (long)ret);
}

char LICENSE[] SEC("license") = "GPL";
