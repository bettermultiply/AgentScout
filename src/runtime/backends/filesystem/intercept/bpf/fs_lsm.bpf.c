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
#define OVERLAYFS_SUPER_MAGIC 0x794c7630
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
struct inode { struct super_block *i_sb; unsigned short i_mode; unsigned int i_rdev; unsigned long i_ino; unsigned int i_nlink; } CORE;
struct dentry { struct super_block *d_sb; struct dentry *d_parent; struct qstr d_name; struct inode *d_inode; } CORE;
struct path { struct vfsmount *mnt; struct dentry *dentry; } CORE;
struct file { struct path f_path; unsigned int f_flags, f_mode; } CORE;
struct filename { const char *name; } CORE;
struct nameidata { struct filename *name; int dfd; } CORE;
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
    __u8 utimes_active;
};
struct cmd_state {
    __u32 slot, record_writes, record_reads, wrote, deny_killed, dropped, reads_dropped, pad;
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
    EVT_FILE_READ = 5,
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
    // The inner template must not depend on complete key/value types in BTF.
    __uint(key_size, sizeof(__u32));
    __uint(value_size, sizeof(struct policy));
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
    __uint(max_entries, 16384);
    __type(key, struct dentry_create_key);
    __type(value, __u32);
} recorded_dentry_map SEC(".maps");
struct {
    __uint(type, BPF_MAP_TYPE_LRU_HASH);
    __uint(max_entries, 65536);
    __type(key, struct inode_epoch_key);
    __type(value, __u32);
} recorded_inode_map SEC(".maps");
struct { __uint(type, BPF_MAP_TYPE_RINGBUF); __uint(max_entries, 4 << 20); } events_rb SEC(".maps");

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

static __always_inline struct mount *path_mount(const struct path *path)
{
    return vfsmount_to_mount(BPF_CORE_READ(path, mnt));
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
    if (!d)
        return;
    __u32 cur_epoch = current_write_epoch(cgroup_id);
    struct inode *inode = BPF_CORE_READ(d, d_inode);
    if (!inode) {
        // Pre-instantiation path hooks (mkdir/symlink/link) run while d_inode is still NULL.
        // Track the dentry pointer so a follow-up inode_setattr/setxattr can promote it once instantiated.
        struct dentry_create_key dkey = {
            .cgroup_id = cgroup_id,
            .dentry_ptr = (__u64)d,
        };
        bpf_map_update_elem(&recorded_dentry_map, &dkey, &cur_epoch, BPF_ANY);
        return;
    }
    struct inode_epoch_key key = {
        .cgroup_id = cgroup_id,
        .ino = BPF_CORE_READ(inode, i_ino),
    };
    bpf_map_update_elem(&recorded_inode_map, &key, &cur_epoch, BPF_ANY);
}

static __always_inline void forget_recorded_dentry(__u64 cgroup_id, struct dentry *d)
{
    if (!d)
        return;
    struct dentry_create_key dkey = {
        .cgroup_id = cgroup_id,
        .dentry_ptr = (__u64)d,
    };
    bpf_map_delete_elem(&recorded_dentry_map, &dkey);
}

static __always_inline int inode_already_recorded(__u64 cgroup_id, struct dentry *d)
{
    if (!d)
        return 0;
    __u32 cur_epoch = current_write_epoch(cgroup_id);
    struct inode *inode = BPF_CORE_READ(d, d_inode);
    if (inode) {
        struct inode_epoch_key key = {
            .cgroup_id = cgroup_id,
            .ino = BPF_CORE_READ(inode, i_ino),
        };
        __u32 *seen = bpf_map_lookup_elem(&recorded_inode_map, &key);
        if (seen && *seen == cur_epoch)
            return 1;
    }
    struct dentry_create_key dkey = {
        .cgroup_id = cgroup_id,
        .dentry_ptr = (__u64)d,
    };
    __u32 *dseen = bpf_map_lookup_elem(&recorded_dentry_map, &dkey);
    if (dseen && *dseen == cur_epoch) {
        bpf_map_delete_elem(&recorded_dentry_map, &dkey);
        if (inode) {
            struct inode_epoch_key key = {
                .cgroup_id = cgroup_id,
                .ino = BPF_CORE_READ(inode, i_ino),
            };
            bpf_map_update_elem(&recorded_inode_map, &key, &cur_epoch, BPF_ANY);
        }
        return 1;
    }
    return 0;
}

struct path_walk_ctx {
    struct dentry *d;
    struct mount *mnt;
    struct dentry *root_d;
    struct mount *root_mnt;
    struct dentry *mnt_root;
    struct path_scratch *scratch;
    __u32 pos;
    int reached_root;
    int failed;
};

static long walk_path_cb(__u32 index, void *data)
{
    struct path_walk_ctx *ctx = data;
    struct dentry *d = ctx->d;
    struct mount *mnt = ctx->mnt;
    (void)index;
    if (d == ctx->root_d && mnt == ctx->root_mnt) {
        ctx->reached_root = 1;
        return 1;
    }
    if (d == ctx->mnt_root) {
        struct mount *parent_mnt = BPF_CORE_READ(mnt, mnt_parent);
        if (!parent_mnt || parent_mnt == mnt) {
            ctx->reached_root = 1;
            return 1;
        }
        d = BPF_CORE_READ(mnt, mnt_mountpoint);
        ctx->mnt = parent_mnt;
        ctx->mnt_root = BPF_CORE_READ(parent_mnt, mnt.mnt_root);
        ctx->d = d;
        if (!d) {
            ctx->failed = 1;
            return 1;
        }
        return 0;
    }
    struct dentry *parent = BPF_CORE_READ(d, d_parent);
    if (!parent || parent == d) {
        ctx->reached_root = 1;
        return 1;
    }
    __u32 dlen = BPF_CORE_READ(d, d_name.len);
    const unsigned char *dname = BPF_CORE_READ(d, d_name.name);
    __u32 pos = ctx->pos;
    if (dlen == 0 || dlen >= PATH_BYTES || pos > PATH_BYTES || dlen + 1 > pos) {
        ctx->failed = 1;
        return 1;
    }
    pos -= dlen;
    __u32 write_off = pos & (PATH_BYTES - 1);
    __u32 copy_len = dlen & (PATH_BYTES - 1);
    if (copy_len == 0 || bpf_probe_read_kernel(ctx->scratch->rev + write_off, copy_len, dname)) {
        ctx->failed = 1;
        return 1;
    }
    pos -= 1;
    ctx->scratch->rev[pos & (PATH_BYTES - 1)] = '/';
    ctx->pos = pos;
    ctx->d = parent;
    return 0;
}

static __always_inline int walk_resolved_path(struct mount *mnt, struct dentry *dentry,
                                              struct task_struct *task,
                                              struct path_scratch *scratch)
{
    if (!mnt || !dentry)
        return -1;
    struct fs_struct *fs = BPF_CORE_READ(task, fs);
    if (!fs)
        return -1;
    struct path_walk_ctx ctx = {
        .d = dentry,
        .mnt = mnt,
        .root_d = BPF_CORE_READ(fs, root.dentry),
        .root_mnt = vfsmount_to_mount(BPF_CORE_READ(fs, root.mnt)),
        .mnt_root = BPF_CORE_READ(mnt, mnt.mnt_root),
        .scratch = scratch,
        .pos = PATH_BYTES,
        .reached_root = 0,
        .failed = 0,
    };

    bpf_loop(MAX_PATH_DEPTH, walk_path_cb, &ctx, 0);

    if (ctx.failed || !ctx.reached_root || ctx.pos > PATH_BYTES)
        return -1;
    __u32 pos = ctx.pos;
    __u32 len = PATH_BYTES - pos;
    struct event *event = &scratch->event;
    if (len == 0) {
        event->path[0] = '/';
        event->len = 1;
        return 0;
    }
    if (len >= PATH_BYTES)
        return -1;
    __u32 safe_len = len & (PATH_BYTES - 1);
    __u32 safe_pos = pos & (PATH_BYTES - 1);
    if (safe_len == 0 || bpf_probe_read_kernel(event->path, safe_len, scratch->rev + safe_pos))
        return -1;
    event->len = (int)safe_len;
    return 0;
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
    if ((path && !isolated(policy, path)) || (other && !isolated(policy, other)))
        return 0;
    __u32 kind = 0;
    int emit_first_write = 0;
    if (policy->fs_write_mode == DENY) {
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
    int record = cmd->record_writes && record_kind != 0 && kind != EVT_DENY_KILL;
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
            if (allow_d_path && record)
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
    return 0;
}

#define write_path(path, leaf, allow_d_path, record_kind) \
    write_paths(path, leaf, NULL, NULL, MOUNT_CHECK_PATH, allow_d_path, record_kind)

static __always_inline int unlinked_reg_inode(struct inode *inode)
{
    if (!inode)
        return 0;
    unsigned short mode = BPF_CORE_READ(inode, i_mode);
    return (mode & S_IFMT) == S_IFREG && BPF_CORE_READ(inode, i_nlink) == 0;
}

static __always_inline int unlinked_reg_dentry(const struct dentry *dentry)
{
    if (!dentry)
        return 0;
    return unlinked_reg_inode(BPF_CORE_READ(dentry, d_inode));
}

static __always_inline int write_inode(struct dentry *d)
{
    // Inode hooks have no mount ID. Apply the policy only to OverlayFS dentries.
    if (BPF_CORE_READ(d, d_sb, s_magic) != OVERLAYFS_SUPER_MAGIC || harmless_dentry(d))
        return 0;
    __u64 id = bpf_get_current_cgroup_id();
    __u32 record_kind = (unlinked_reg_dentry(d) || inode_already_recorded(id, d)) ? 0 : EVT_FILE_WRITE;
    return write_paths(NULL, d, NULL, NULL, MOUNT_CHECK_NONE, 0, record_kind);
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
    if (!inode || unlinked_reg_inode(inode))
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
    if (!inode || unlinked_reg_inode(inode))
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
        } else {
            walk_resolved_path(path_mount(path), dentry, task, scratch);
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
    __u32 record_kind = unlinked_reg_dentry(dentry) ? 0
                      : (is_fresh_create ? EVT_FILE_CREATE : (is_trunc ? EVT_FILE_WRITE : 0));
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
{
    CHAIN;
    forget_recorded_dentry(bpf_get_current_cgroup_id(), d);
    return write_path(dir, d, 1, EVT_FILE_WRITE);
}
HOOK(path_unlink, const struct path *dir, struct dentry *d, int ret)
{
    CHAIN;
    forget_recorded_dentry(bpf_get_current_cgroup_id(), d);
    return write_path(dir, d, 1, EVT_FILE_WRITE);
}
HOOK(path_symlink, const struct path *dir, struct dentry *d, const char *name, int ret)
{ CHAIN; return write_path(dir, d, 1, EVT_FILE_CREATE); }
HOOK(path_link, struct dentry *old, const struct path *dir, struct dentry *d, int ret)
{ CHAIN; return write_path(dir, d, 1, EVT_FILE_CREATE); }
HOOK(path_rename, const struct path *old_dir, struct dentry *old, const struct path *dir,
     struct dentry *d, unsigned int flags, int ret)
{
    CHAIN;
    forget_recorded_dentry(bpf_get_current_cgroup_id(), old);
    return write_paths(old_dir, old, dir, d, MOUNT_CHECK_PATH, 1, EVT_FILE_WRITE);
}
HOOK(path_truncate, const struct path *path, int ret)
{ CHAIN; return write_path(path, NULL, 1, EVT_FILE_WRITE); }
HOOK(file_truncate, struct file *file, int ret)
{
    CHAIN;
    return record_write_file(file, 0);
}
HOOK(path_chmod, const struct path *path, unsigned short mode, int ret)
{ CHAIN; return write_path(path, NULL, 1, EVT_FILE_WRITE); }
HOOK(path_chown, const struct path *path, __u32 uid, __u32 gid, int ret)
{ CHAIN; return write_path(path, NULL, 1, EVT_FILE_WRITE); }
static __always_inline int check_inode_setattr(struct dentry *d, struct iattr *attr, int ret)
{
    CHAIN;
    unsigned int valid;
    if (bpf_core_read(&valid, sizeof(valid), &attr->ia_valid) == 0 &&
        !(valid & (ATTR_MODE | ATTR_UID | ATTR_GID | ATTR_SIZE | ATTR_ATIME_SET |
                   ATTR_MTIME_SET | ATTR_TIMES_SET | ATTR_TOUCH)))
        return 0;
    return write_inode(d);
}
HOOK(inode_setattr, struct mnt_idmap *idmap, struct dentry *d, struct iattr *attr, int ret)
{ return check_inode_setattr(d, attr, ret); }
SEC("lsm/inode_setattr")
int BPF_PROG(inode_setattr_legacy, struct dentry *d, struct iattr *attr, int ret)
{ return check_inode_setattr(d, attr, ret); }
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
    struct dentry *base_dentry = base->dentry;
    struct mount *base_mnt = base->mnt;
    if (!base_dentry || !base_mnt)
        return -1;
    struct path_walk_ctx ctx = {
        .d = base_dentry,
        .mnt = base_mnt,
        .root_d = fs_root->dentry,
        .root_mnt = fs_root->mnt,
        .mnt_root = BPF_CORE_READ(base_mnt, mnt.mnt_root),
        .scratch = scratch,
        .pos = PATH_BYTES,
        .reached_root = 0,
        .failed = 0,
    };

    bpf_loop(MAX_PATH_DEPTH, walk_path_cb, &ctx, 0);

    if (ctx.failed || !ctx.reached_root || ctx.pos > PATH_BYTES)
        return -1;
    __u32 pos = ctx.pos;
    __u32 base_len = PATH_BYTES - pos;
    struct event *event = &scratch->event;

    if (base_len == 0) {
        event->path[0] = '/';
        if (!overlong && rel_len > 0 && rel_len < PATH_BYTES) {
            // Keep the helper size mask visible to the BPF verifier.
            __u32 safe_rel = rel_len;
            asm volatile("" : "+r"(safe_rel));
            safe_rel &= (PATH_BYTES - 1);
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
    __u32 safe_base = base_len;
    asm volatile("" : "+r"(safe_base));
    safe_base &= (PATH_BYTES - 1);
    __u32 safe_pos = pos & (PATH_BYTES - 1);
    if (safe_base == 0 || bpf_probe_read_kernel(event->path, safe_base, scratch->rev + safe_pos))
        return -1;
    event->path[safe_base] = '/';

    if (!overlong && rel_len > 0 && rel_len < PATH_BYTES && safe_base + 1 + rel_len <= PATH_BYTES) {
        __u32 safe_rel = rel_len;
        asm volatile("" : "+r"(safe_rel));
        safe_rel &= (PATH_BYTES - 1);
        if (safe_rel == 0 || bpf_probe_read_kernel(event->path + safe_base + 1, safe_rel, scratch->leaf_slack))
            return -1;
        event->len = (int)(safe_base + 1 + safe_rel);
        return 0;
    }

    __u32 rem = PATH_BYTES - 1 - safe_base;
    asm volatile("" : "+r"(rem));
    rem &= (PATH_BYTES - 1);
    if (rem > 0 && rem < PATH_BYTES && bpf_probe_read_kernel(event->path + safe_base + 1, rem, name_ptr))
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

static __always_inline void record_resolved_write(struct mount *mnt, struct dentry *dentry)
{
    if (!mnt || !dentry || harmless_dentry(dentry))
        return;
    __u64 id = bpf_get_current_cgroup_id();
    struct cmd_state *cmd = bpf_map_lookup_elem(&cmd_state_map, &id);
    if (!cmd || !cmd->record_writes)
        return;
    if (inode_already_recorded(id, dentry))
        return;
    __u32 slot = cmd->slot;
    __u32 zero = 0;
    void *inner = bpf_map_lookup_elem(&env_policy_outer_map, &slot);
    if (!inner)
        return;
    struct policy *policy = bpf_map_lookup_elem(inner, &zero);
    if (!policy || policy->fs_write_mode == DENY)
        return;
    struct task_struct *task = bpf_get_current_task_btf();
    const struct cred *cred = BPF_CORE_READ(task, cred);
    const struct cred *real_cred = BPF_CORE_READ(task, real_cred);
    if (cred && real_cred && cred != real_cred)
        return;
    struct mnt_namespace *ns;
    if (BPF_CORE_READ_INTO(&ns, mnt, mnt_ns) || (unsigned long)ns == (unsigned long)-EINVAL)
        return;
    if (!isolated_mount(policy, mount_unique_id(mnt)))
        return;
    struct path_scratch *scratch = bpf_task_storage_get(&path_scratch_map, task, NULL, BPF_LOCAL_STORAGE_GET_F_CREATE);
    if (!scratch)
        return;
    struct event *event = &scratch->event;
    __builtin_memset(event, 0, sizeof(*event));
    event->cgroup_id = id;
    event->epoch = policy->epoch;
    event->kind = EVT_FILE_WRITE;
    event->len = -1;
    if (walk_resolved_path(mnt, dentry, task, scratch) != 0 || event->len <= 0)
        return;
    if (bpf_ringbuf_output(&events_rb, event, sizeof(*event), 0)) {
        __sync_fetch_and_add(&cmd->dropped, 1);
    } else {
        struct inode *inode = BPF_CORE_READ(dentry, d_inode);
        if (inode) {
            struct inode_epoch_key ikey = {
                .cgroup_id = id,
                .ino = BPF_CORE_READ(inode, i_ino),
            };
            __u32 cur_epoch = current_write_epoch(id);
            bpf_map_update_elem(&recorded_inode_map, &ikey, &cur_epoch, BPF_ANY);
        }
    }
}

SEC("fentry/do_utimes")
int BPF_PROG(fentry_do_utimes, int dfd, const char *filename, void *times, int flags)
{
    __u64 id = bpf_get_current_cgroup_id();
    struct cmd_state *cmd = bpf_map_lookup_elem(&cmd_state_map, &id);
    if (!cmd || !cmd->record_writes)
        return 0;
    struct task_struct *task = bpf_get_current_task_btf();
    const struct cred *cred = BPF_CORE_READ(task, cred);
    const struct cred *real_cred = BPF_CORE_READ(task, real_cred);
    if (cred && real_cred && cred != real_cred)
        return 0;
    if (!filename && dfd != AT_FDCWD) {
        struct resolved_path base = {}, fs_root = {};
        if (resolve_dfd_path(task, dfd, &base, &fs_root) == 0)
            record_resolved_write(base.mnt, base.dentry);
        return 0;
    }
    struct path_scratch *scratch = bpf_task_storage_get(&path_scratch_map, task, NULL, BPF_LOCAL_STORAGE_GET_F_CREATE);
    if (scratch)
        scratch->utimes_active = 1;
    return 0;
}

SEC("fexit/do_utimes")
int BPF_PROG(fexit_do_utimes, int dfd, const char *filename, void *times, int flags, long ret)
{
    struct task_struct *task = bpf_get_current_task_btf();
    struct path_scratch *scratch = bpf_task_storage_get(&path_scratch_map, task, NULL, 0);
    if (scratch)
        scratch->utimes_active = 0;
    return 0;
}

SEC("fexit/filename_lookup")
int BPF_PROG(fexit_filename_lookup, int dfd, struct filename *name, unsigned int flags,
             struct path *path, const struct path *root, int ret)
{
    if (ret == 0 && path) {
        struct task_struct *task = bpf_get_current_task_btf();
        struct path_scratch *scratch = bpf_task_storage_get(&path_scratch_map, task, NULL, 0);
        if (scratch && scratch->utimes_active) {
            const struct cred *cred = BPF_CORE_READ(task, cred);
            const struct cred *real_cred = BPF_CORE_READ(task, real_cred);
            if (!cred || !real_cred || cred == real_cred) {
                scratch->utimes_active = 0;
                struct mount *mnt = path_mount(path);
                struct dentry *dentry = BPF_CORE_READ(path, dentry);
                record_resolved_write(mnt, dentry);
            }
        }
        return 0;
    }
    return record_miss(dfd, name, ret);
}

SEC("fexit/path_openat")
int BPF_PROG(fexit_path_openat, struct nameidata *nd, const struct open_flags *op,
             unsigned int flags, struct file *ret)
{
    if (!nd)
        return 0;
    int dfd = BPF_CORE_READ(nd, dfd);
    struct filename *pathname = BPF_CORE_READ(nd, name);
    return record_miss(dfd, pathname, (long)ret);
}

char LICENSE[] SEC("license") = "GPL";
