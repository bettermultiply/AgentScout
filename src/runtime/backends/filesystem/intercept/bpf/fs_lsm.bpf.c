#include <linux/bpf.h>
#include <stddef.h>
#include <bpf/bpf_helpers.h>
#include <bpf/bpf_core_read.h>
#include <bpf/bpf_tracing.h>

#define CORE __attribute__((preserve_access_index))
#define EACCES 13
#define EINVAL 22
#define SIGKILL 9
#define MAX_RULES 32
#define MAX_MOUNTS 32
#define PATH_BYTES 256
// Internal file mode from Linux include/linux/fs.h, not a userspace open flag.
#define FMODE_BACKING (1U << 24)

// ia_valid bits from Linux include/linux/fs.h.
#define ATTR_MODE      (1U << 0)
#define ATTR_UID       (1U << 1)
#define ATTR_GID       (1U << 2)
#define ATTR_SIZE      (1U << 3)
#define ATTR_ATIME_SET (1U << 7)
#define ATTR_MTIME_SET (1U << 8)
#define ATTR_TIMES_SET (1U << 16)
#define ATTR_TOUCH     (1U << 17)

struct vfsmount {} CORE;
struct mnt_namespace;
struct mount {
    struct vfsmount mnt;
    int mnt_id;
    __u64 mnt_id_unique;
    struct mnt_namespace *mnt_ns;
} CORE;
struct qstr { const unsigned char *name; unsigned int len; } CORE;
struct dentry { struct qstr d_name; } CORE;
struct path { struct vfsmount *mnt; struct dentry *dentry; } CORE;
struct file { struct path f_path; unsigned int f_flags, f_mode; } CORE;
struct linux_binprm { struct file *file; } CORE;
struct mnt_idmap;
struct iattr { unsigned int ia_valid; } CORE;
struct inode;
struct cred;
struct task_struct { const struct cred *cred, *real_cred; } CORE;

union path_bytes {
    char bytes[PATH_BYTES];
    __u64 words[PATH_BYTES / sizeof(__u64)];
};
struct path_rule { __u32 mode, len; union path_bytes prefix, mask; };
struct domain { __u32 count, upper; struct path_rule rules[MAX_RULES]; };
struct policy { __u64 epoch; __u64 mounts[MAX_MOUNTS]; struct domain read, write; };
struct event {
    __u64 cmd_id, epoch;
    __u32 kind, domain;
    __u16 global, hook_id;
    int len;
    union path_bytes path;
};
struct cmd_state { __u32 phase, slot, record_writes, dropped; __u64 cmd_id; struct event first; };
struct deny_state { __u32 claimed; struct event first; };
struct path_scratch {
    struct event event;
    // Bound the variable leaf offset and helper write size independently.
    char leaf_slack[PATH_BYTES];
};

enum { PHASE_CLEAN, PHASE_BLOCK_CLAIMING, PHASE_BLOCKED, PHASE_WRITE_CLAIMING, PHASE_WRITTEN };
enum { EVT_BLOCKED = 1, EVT_FIRST_WRITE, EVT_FILE_WRITE };
enum { HOOK_FILE_OPEN = 1, HOOK_PATH_MKNOD, HOOK_INODE_SETATTR, HOOK_INODE_SETXATTR, HOOK_INODE_REMOVEXATTR };
enum { ALLOW = 0, BLOCK = 2, DENY = 3 };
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
HASH(policy_deny_state, 4096, struct deny_state);
HASH(bg_cgroup_map, 1024, __u32);
HASH(trusted_holder_cgroups, 1024, __u8);
HASH(managed_env_cgroups, 1024, __u8);
struct {
    __uint(type, BPF_MAP_TYPE_TASK_STORAGE);
    __uint(map_flags, BPF_F_NO_PREALLOC);
    __type(key, int);
    __type(value, struct path_scratch);
} path_scratch_map SEC(".maps");
struct { __uint(type, BPF_MAP_TYPE_RINGBUF); __uint(max_entries, 1 << 20); } events_rb SEC(".maps");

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

// Keep LLVM from lowering a sign mask to a conditional BPF jump.
static __always_inline __u64 sign_mask(__u64 value)
{
    asm("%0 s>>= 63" : "+r"(value));
    return value;
}

static __always_inline __u64 word_mask(__u32 len, __u32 offset)
{
    // Select the first len bytes in memory order. The shift handles the partial
    // word, and the two subtraction masks handle full and empty words.
    __u64 full = sign_mask((__u64)offset + 7 - len);
    __u64 present = sign_mask((__u64)offset - len);
    __u32 bits = ((len - offset) & 7) * 8;
    __u64 mask = (full | (((__u64)1 << bits) - 1)) & present;
#if __BYTE_ORDER__ == __ORDER_BIG_ENDIAN__
    return __builtin_bswap64(mask);
#else
    return mask;
#endif
}

static __noinline void clear_path_tail(struct event *event, __u32 len)
{
    // bpf_d_path can leave bytes from its backward fill past the NUL.
    // Keep this loop rolled so the LLVM BPF backend does not spill the masks.
#pragma clang loop unroll(disable)
    for (int i = 0; i < PATH_BYTES / sizeof(__u64); i++)
        event->path.words[i] &= word_mask(len, i * sizeof(__u64));
}

static __always_inline __u64 is_zero(__u64 value)
{
    return 1 & ~sign_mask(value | (0 - value));
}

// Global visibility lets the verifier check each matcher once per program.
__noinline __u32 matching_mode(const struct path_rule *rule, const struct event *event)
{
    if (!rule || !event)
        return DENY;
    __u32 len = rule->len;
    __u64 diff = 0;
    // Straight-line word comparisons give the verifier a single path through
    // each rule. The policy compiler supplies the byte mask and zero padding.
#pragma clang loop unroll(full)
    for (int i = 0; i < PATH_BYTES / sizeof(__u64); i++)
        diff |= (event->path.words[i] & rule->mask.words[i]) ^ rule->prefix.words[i];

    unsigned char boundary = event->path.bytes[len & (PATH_BYTES - 1)];
    __u64 at_boundary = is_zero(boundary) | is_zero(boundary ^ '/');
    __u64 path_len = (__u32)event->len;
    __u64 too_short = sign_mask(path_len - len);
    __u64 root = is_zero((len ^ 1) | (rule->prefix.bytes[0] ^ '/'));
    __u64 match = (is_zero(diff | too_short) & at_boundary) | root | is_zero(len);
    __u64 invalid = (sign_mask((__u64)(PATH_BYTES - 1) - len) & 1) |
                    ((path_len >> 31) & (1 ^ is_zero(len)));
    return (rule->mode & (0 - match)) | (DENY & (0 - invalid));
}

__noinline __u32 path_mode(const struct domain *domain, const struct event *event)
{
    if (!domain || !event)
        return DENY;
    __u32 mode = ALLOW;
    // Kernel rules use 0, 2 and 3, so OR selects the most restrictive mode
    // without splitting verifier states between successive rules.
    for (__u32 i = 0; i < MAX_RULES && i < domain->count; i++)
        mode |= matching_mode(&domain->rules[i], event);
    return mode;
}

static __always_inline int kill_blocked(void)
{
    bpf_send_signal(SIGKILL);
    return -EACCES;
}

static __noinline int resolve(struct cmd_state *cmd, struct event *event, __u32 mode, int write)
{
    if (!cmd) {
        if (mode == BLOCK)
            return kill_blocked();
        return mode == DENY ? -EACCES : 0;
    }
    __u32 phase = *(volatile __u32 *)&cmd->phase;
    if (phase == PHASE_CLEAN && mode == BLOCK) {
        phase = __sync_val_compare_and_swap(&cmd->phase, PHASE_CLEAN, PHASE_BLOCK_CLAIMING);
        if (phase == PHASE_CLEAN) {
            event->kind = EVT_BLOCKED;
            __builtin_memcpy(&cmd->first, event, sizeof(*event));
            __sync_val_compare_and_swap(&cmd->phase, PHASE_BLOCK_CLAIMING, PHASE_BLOCKED);
            bpf_ringbuf_output(&events_rb, event, sizeof(*event), 0);
            return kill_blocked();
        }
    }
    if (phase == PHASE_CLEAN && mode == ALLOW && write) {
        phase = __sync_val_compare_and_swap(&cmd->phase, PHASE_CLEAN, PHASE_WRITE_CLAIMING);
        if (phase == PHASE_CLEAN) {
            event->kind = EVT_FIRST_WRITE;
            __builtin_memcpy(&cmd->first, event, sizeof(*event));
            __sync_val_compare_and_swap(&cmd->phase, PHASE_WRITE_CLAIMING, PHASE_WRITTEN);
            bpf_ringbuf_output(&events_rb, event, sizeof(*event), 0);
        }
    }
    if (phase == PHASE_BLOCK_CLAIMING || phase == PHASE_BLOCKED)
        return kill_blocked();
    if (mode >= BLOCK) {
        struct deny_state *deny = bpf_map_lookup_elem(&policy_deny_state, &event->cmd_id);
        if (deny && __sync_val_compare_and_swap(&deny->claimed, 0, 1) == 0) {
            __builtin_memcpy(&deny->first, event, sizeof(*event));
            __sync_val_compare_and_swap(&deny->claimed, 1, 2);
        }
        return -EACCES;
    }
    if (write && cmd->record_writes) {
        event->kind = EVT_FILE_WRITE;
        if (bpf_ringbuf_output(&events_rb, event, sizeof(*event), 0))
            __sync_fetch_and_add(&cmd->dropped, 1);
    }
    return 0;
}

static __always_inline __u32 write_mode(const struct policy *policy, const struct path *path,
                                         const struct event *event, int global)
{
    __u32 mode = global ? policy->write.upper : path_mode(&policy->write, event);
    if (!path)
        return mode;
    __u64 mount = mount_id(path);
    for (int i = 0; i < MAX_MOUNTS; i++)
        if (mount && policy->mounts[i] == mount)
            return mode;
    return DENY;
}

static __always_inline void read_path(const struct path *path, struct dentry *leaf, struct event *event)
{
    __builtin_memset(&event->path, 0, sizeof(event->path));
    if (!path)
        return;
    int n = bpf_d_path(path, event->path.bytes, sizeof(event->path.bytes));
    if (n <= 0 || n > PATH_BYTES)
        return;
    event->len = n - 1;
    if (leaf) {
        int root = n == 2 && event->path.bytes[0] == '/';
        __u32 start = root ? 1 : n;
        __u32 len = BPF_CORE_READ(leaf, d_name.len);
        const unsigned char *name = BPF_CORE_READ(leaf, d_name.name);
        event->len = -1;
        if (start > 0 && start < PATH_BYTES && len > 0 && len < PATH_BYTES &&
            len < PATH_BYTES - start) {
            if (!root)
                event->path.bytes[start - 1] = '/';
            if (!bpf_probe_read_kernel(event->path.bytes + start, len, name))
                event->len = start + len;
        }
    }
    if (event->len >= 0)
        clear_path_tail(event, event->len);
}

static __always_inline int decide_paths(const struct path *path, struct dentry *leaf, int read,
                                        int write, int global, const struct path *other,
                                        struct dentry *other_leaf, int mount_check, __u16 hook_id)
{
    __u64 id = bpf_get_current_cgroup_id();
    struct cmd_state *cmd = bpf_map_lookup_elem(&cmd_state_map, &id);
    __u32 slot;
    if (cmd) {
        __u32 phase = *(volatile __u32 *)&cmd->phase;
        if (phase == PHASE_BLOCK_CLAIMING || phase == PHASE_BLOCKED)
            return kill_blocked();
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
    // Task-local storage keeps another task on this CPU from overwriting the event.
    struct path_scratch *scratch = bpf_task_storage_get(&path_scratch_map,
        task, NULL, BPF_LOCAL_STORAGE_GET_F_CREATE);
    if (!scratch)
        return -EACCES;
    struct event *event = &scratch->event;
    event->cmd_id = id;
    event->epoch = policy->epoch;
    event->kind = 0;
    event->domain = 0;
    event->global = global;
    event->hook_id = hook_id;
    event->len = -1;
    if (!global) {
        read_path(path, leaf, event);
    } else {
        __builtin_memset(&event->path, 0, sizeof(event->path));
        if (leaf) {
            // Capture the leaf for diagnosis without using it for path matching.
            const unsigned char *name = BPF_CORE_READ(leaf, d_name.name);
            int len = bpf_probe_read_kernel_str(event->path.bytes, PATH_BYTES, name);
            if (len > 0)
                event->len = len - 1;
        }
    }
    __u32 mode = read ? path_mode(&policy->read, event) : ALLOW;
    if (write) {
        __u32 next = write_mode(policy, path, event, global);
        if (next >= mode) {
            mode = next;
            event->domain = 1;
        }
    }
    if (other) {
        // Use the same snapshot for both accesses and publish only after both pass.
        int source_len = event->len;
        event->len = -1;
        read_path(other, other_leaf, event);
        __u32 next = write_mode(policy, other, event, 0);
        if (next > mode) {
            mode = next;
            event->domain = 1;
        } else if (mode != ALLOW) {
            event->len = -1;
            read_path(path, leaf, event);
        }
        int result = resolve(cmd, event, mode, write);
        if (result || !cmd || !cmd->record_writes)
            return result;
        event->len = -1;
        if (source_len >= 0)
            read_path(path, leaf, event);
        else
            __builtin_memset(&event->path, 0, sizeof(event->path));
        if (bpf_ringbuf_output(&events_rb, event, sizeof(*event), 0))
            __sync_fetch_and_add(&cmd->dropped, 1);
        return 0;
    }
    return resolve(cmd, event, mode, write);
}

#define decide_path(path, leaf) decide_paths(path, leaf, 0, 1, 0, NULL, NULL, MOUNT_CHECK_PATH, 0)
#define decide_global(hook_id) decide_paths(NULL, NULL, 0, 1, 1, NULL, NULL, MOUNT_CHECK_NONE, hook_id)

#define HOOK(name, ...) SEC("lsm/" #name) int BPF_PROG(name, __VA_ARGS__)
#define CHAIN if (ret != 0) return ret

HOOK(file_open, struct file *file, int ret)
{
    CHAIN;
    unsigned int flags = BPF_CORE_READ(file, f_flags);
    int mount_check = BPF_CORE_READ(file, f_mode) & FMODE_BACKING ? MOUNT_CHECK_BACKING : MOUNT_CHECK_NONE;
    return decide_paths(__builtin_preserve_access_index(&file->f_path), NULL,
                        (flags & 3) != 1, (flags & 3) != 0 || (flags & 01000),
                        0, NULL, NULL, mount_check, HOOK_FILE_OPEN);
}
HOOK(path_mknod, const struct path *dir, struct dentry *d, unsigned short mode, unsigned int dev, int ret)
{
    CHAIN;
    return decide_paths(dir, d, 0, 1, 1, NULL, NULL, MOUNT_CHECK_PATH, HOOK_PATH_MKNOD);
}
HOOK(path_mkdir, const struct path *dir, struct dentry *d, unsigned short mode, int ret)
{ CHAIN; return decide_path(dir, d); }
HOOK(path_rmdir, const struct path *dir, struct dentry *d, int ret)
{ CHAIN; return decide_path(dir, d); }
HOOK(path_unlink, const struct path *dir, struct dentry *d, int ret)
{ CHAIN; return decide_path(dir, d); }
HOOK(path_symlink, const struct path *dir, struct dentry *d, const char *name, int ret)
{ CHAIN; return decide_path(dir, d); }
HOOK(path_link, struct dentry *old, const struct path *dir, struct dentry *d, int ret)
{ CHAIN; return decide_path(dir, d); }
HOOK(path_rename, const struct path *old_dir, struct dentry *old, const struct path *dir,
     struct dentry *d, unsigned int flags, int ret)
{
    CHAIN;
    return decide_paths(old_dir, old, 0, 1, 0, dir, d, MOUNT_CHECK_PATH, 0);
}
HOOK(path_truncate, const struct path *path, int ret)
{ CHAIN; return decide_path(path, NULL); }
HOOK(path_chmod, const struct path *path, unsigned short mode, int ret)
{ CHAIN; return decide_path(path, NULL); }
HOOK(path_chown, const struct path *path, __u32 uid, __u32 gid, int ret)
{ CHAIN; return decide_path(path, NULL); }
HOOK(inode_setattr, struct mnt_idmap *idmap, struct dentry *d, struct iattr *attr, int ret)
{
    CHAIN;
    unsigned int valid;
    if (bpf_core_read(&valid, sizeof(valid), &attr->ia_valid) == 0 &&
        !(valid & (ATTR_MODE | ATTR_UID | ATTR_GID | ATTR_SIZE | ATTR_ATIME_SET |
                   ATTR_MTIME_SET | ATTR_TIMES_SET | ATTR_TOUCH)))
        return 0;
    return decide_global(HOOK_INODE_SETATTR);
}
HOOK(inode_setxattr, struct mnt_idmap *idmap, struct dentry *d, const char *name,
     const void *value, unsigned long size, int flags, int ret)
{ CHAIN; return decide_global(HOOK_INODE_SETXATTR); }
HOOK(inode_removexattr, struct mnt_idmap *idmap, struct dentry *d, const char *name, int ret)
{ CHAIN; return decide_global(HOOK_INODE_REMOVEXATTR); }
HOOK(bprm_check_security, struct linux_binprm *bprm, int ret)
{
    CHAIN;
    // Preserve the verifier's BTF pointer type for the bpf_d_path argument.
    struct file *file = __builtin_preserve_access_index(bprm->file);
    return decide_paths(file ? __builtin_preserve_access_index(&file->f_path) : NULL,
                        NULL, 1, 0, 0, NULL, NULL, MOUNT_CHECK_NONE, 0);
}
char LICENSE[] SEC("license") = "GPL";
