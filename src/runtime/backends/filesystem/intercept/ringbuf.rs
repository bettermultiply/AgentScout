use std::collections::{BTreeMap, BTreeSet, VecDeque};
use crate::runtime::backends::filesystem::layer::{NodeKind, resolve_path_in_environment};
use crate::runtime::backends::filesystem::state::MountUnit;
use std::ffi::{c_int, c_void};
use std::io;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};
use std::ptr::{NonNull, null};


pub(super) const EVT_DENY_KILL: u32 = 1;
pub(super) const EVT_FIRST_WRITE: u32 = 2;
pub(super) const EVT_FILE_WRITE: u32 = 3;
pub(super) const EVT_OUTSIDE_DENIED: u32 = 4;
pub(super) const EVT_FILE_READ: u32 = 5;
pub(super) const EVT_DIR_READ: u32 = 6;
pub(super) const EVT_FILE_CREATE: u32 = 7;
pub(super) const EVT_PATH_MISS: u32 = 8;
const PATH_BYTES: usize = 512;
const MAX_RECORDED_PATHS: usize = 4096;
const PATH_BYTES_LIMIT: usize = 96 * 1024;

const FILE_READ: u8 = 1 << 0;
const DIR_LISTED: u8 = 1 << 1;
const FOLDED_SUBTREE: u8 = 1 << 2;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Event {
    pub cgroup_id: u64,
    pub epoch: u64,
    pub kind: u32,
    len: i32,
    path: [u8; PATH_BYTES],
}

impl Event {
    pub fn raw_path(&self) -> Option<&Path> {
        let length = usize::try_from(self.len).ok()?;
        if length == 0 {
            return None;
        }
        let bytes = self.path.get(..length)?;
        let path = Path::new(std::ffi::OsStr::from_bytes(bytes));
        if !path.is_absolute() || path.to_str().is_none() {
            return None;
        }
        Some(path)
    }

    pub fn path(&self) -> Option<PathBuf> {
        self.raw_path().map(normalize_lexical)
    }

    pub fn truncated_dir_prefix(&self) -> Option<&Path> {
        if self.len >= 0 || self.path.first().copied() != Some(b'/') {
            return None;
        }
        let end = self.path.iter().position(|&b| b == 0).unwrap_or(PATH_BYTES);
        let slice = &self.path[..end];
        let slash = slice.iter().rposition(|&b| b == b'/')?;
        let dir_bytes = if slash == 0 { &slice[..1] } else { &slice[..slash] };
        let s = std::str::from_utf8(dir_bytes).ok()?;
        let path = Path::new(s);
        if path.components().any(|c| matches!(c, Component::ParentDir)) {
            return None;
        }
        Some(path)
    }
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::RootDir => out.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
                if out.as_os_str().is_empty() {
                    out.push("/");
                }
            }
            Component::Normal(seg) => out.push(seg),
            Component::Prefix(_) => out.push(component.as_os_str()),
        }
    }
    out
}

#[derive(Default)]
pub(super) struct CommandWrites {
    pre_paths: Option<BTreeSet<PathBuf>>,
    pre_truncated: bool,
    paths: BTreeSet<PathBuf>,
    created_fresh: BTreeSet<PathBuf>,
    pub truncated: bool,
}

impl CommandWrites {
    pub fn total_paths(&self) -> Vec<&Path> {
        if let Some(pre) = &self.pre_paths {
            pre.union(&self.paths).map(PathBuf::as_path).collect()
        } else {
            self.paths.iter().map(PathBuf::as_path).collect()
        }
    }

    pub fn total_truncated(&self) -> bool {
        self.pre_truncated || self.truncated
    }

    pub fn post_fork(&self) -> Option<(Vec<&Path>, bool)> {
        self.pre_paths
            .as_ref()
            .map(|_| (self.paths.iter().map(PathBuf::as_path).collect(), self.truncated))
    }

    pub fn rotate_epoch(&mut self, dropped_so_far: bool) {
        self.created_fresh.clear();
        let prev = std::mem::take(&mut self.paths);
        let prev_trunc = std::mem::replace(&mut self.truncated, false) || dropped_so_far;
        if let Some(existing) = &mut self.pre_paths {
            existing.extend(prev);
            self.pre_truncated |= prev_trunc;
        } else {
            self.pre_paths = Some(prev);
            self.pre_truncated = prev_trunc;
        }
    }

    pub fn record(&mut self, event: Event) {
        let Some(path) = event.path() else {
            self.truncated = true;
            return;
        };
        let in_pre = self.pre_paths.as_ref().is_some_and(|pre| pre.contains(&path));
        let is_new = self.paths.insert(path.clone()) && !in_pre;
        if is_new && event.kind == EVT_FILE_CREATE {
            self.created_fresh.insert(path);
        }
    }

    pub fn prune_transient(&mut self, scopes: &[(PathBuf, PathBuf)]) {
        if self.created_fresh.is_empty() || scopes.is_empty() {
            return;
        }
        for path in &self.created_fresh {
            // Prefer the most specific mount target prefix when nested mounts exist.
            let matched = scopes
                .iter()
                .filter_map(|(upper, target)| {
                    path.strip_prefix(target)
                        .ok()
                        .map(|rel| (target.as_os_str().len(), upper, rel))
                })
                .max_by_key(|(len, _, _)| *len);
            if let Some((_, upper, rel)) = matched
                && let Err(err) = std::fs::symlink_metadata(upper.join(rel))
                && err.kind() == io::ErrorKind::NotFound
            {
                self.paths.remove(path);
            }
        }
    }
}

#[derive(Default)]
struct TrieNode {
    children: BTreeMap<String, usize>,
    parent: usize,
    flags: u8,
    depth: usize,
    subtree_count: usize,
}

pub(super) struct CommandReads {
    nodes: Vec<TrieNode>,
    active_entries: usize,
    bytes: usize,
    max_entries: usize,
    max_bytes: usize,
    pub truncated: bool,
}

impl Default for CommandReads {
    fn default() -> Self {
        Self::with_limits(MAX_RECORDED_PATHS, PATH_BYTES_LIMIT)
    }
}

impl CommandReads {
    fn with_limits(max_entries: usize, max_bytes: usize) -> Self {
        Self {
            nodes: vec![TrieNode::default()],
            active_entries: 0,
            bytes: 0,
            max_entries,
            max_bytes,
            truncated: false,
        }
    }

    pub fn paths(&self) -> Vec<String> {
        let mut out = Vec::new();
        self.collect_paths(0, "", &mut out);
        out
    }

    pub fn dir_listings(&self) -> Vec<String> {
        let mut out = Vec::new();
        self.collect_dir_listings(0, "", &mut out);
        out
    }

    fn collect_paths(&self, idx: usize, prefix: &str, out: &mut Vec<String>) {
        let node = &self.nodes[idx];
        if node.flags & FOLDED_SUBTREE != 0 {
            if prefix.is_empty() {
                out.push("/".to_owned());
            } else {
                out.push(format!("{prefix}/"));
            }
            return;
        }
        if node.flags & FILE_READ != 0 {
            out.push(if prefix.is_empty() {
                "/".to_owned()
            } else {
                prefix.to_owned()
            });
        }
        for (seg, &child) in &node.children {
            let next = if prefix.is_empty() {
                format!("/{seg}")
            } else {
                format!("{prefix}/{seg}")
            };
            self.collect_paths(child, &next, out);
        }
    }

    fn collect_dir_listings(&self, idx: usize, prefix: &str, out: &mut Vec<String>) {
        let node = &self.nodes[idx];
        if node.flags & FOLDED_SUBTREE != 0 {
            return;
        }
        if node.flags & DIR_LISTED != 0 {
            out.push(if prefix.is_empty() {
                "/".to_owned()
            } else {
                prefix.to_owned()
            });
        }
        for (seg, &child) in &node.children {
            let next = if prefix.is_empty() {
                format!("/{seg}")
            } else {
                format!("{prefix}/{seg}")
            };
            self.collect_dir_listings(child, &next, out);
        }
    }

    pub fn record(&mut self, event: Event) {
        let Some(path) = event.path() else {
            self.truncated = true;
            return;
        };
        let flag = if event.kind == EVT_DIR_READ {
            DIR_LISTED
        } else {
            FILE_READ
        };
        self.record_normalized_path(&path, flag);
    }

    pub(super) fn record_miss(&mut self, event: &Event, mounts: &[MountUnit]) {
        const MAX_SYMLINKS: usize = 40;
        if mounts.is_empty() {
            return;
        }
        let Some(raw) = event.raw_path() else {
            match event.truncated_dir_prefix() {
                Some(prefix) => {
                    if mounts
                        .iter()
                        .any(|m| prefix.starts_with(&m.target) || m.target.starts_with(prefix))
                    {
                        self.truncated = true;
                    }
                }
                None => self.truncated = true,
            }
            return;
        };

        let mut queue = VecDeque::new();
        for component in raw.components() {
            match component {
                Component::RootDir | Component::CurDir => {}
                Component::ParentDir => queue.push_back("..".to_owned()),
                Component::Normal(seg) => {
                    let Some(s) = seg.to_str() else {
                        self.truncated = true;
                        return;
                    };
                    queue.push_back(s.to_owned());
                }
                Component::Prefix(_) => {
                    self.truncated = true;
                    return;
                }
            }
        }

        let mut cur: Vec<String> = Vec::new();
        let mut symlinks = 0usize;
        while let Some(seg) = queue.pop_front() {
            if seg == ".." {
                cur.pop();
                continue;
            }
            let mut candidate = PathBuf::from("/");
            for part in &cur {
                candidate.push(part);
            }
            candidate.push(&seg);

            let matched_mount = mounts
                .iter()
                .filter(|m| candidate.starts_with(&m.target))
                .max_by_key(|m| m.target.as_os_str().len());

            let Some(mount) = matched_mount else {
                cur.push(seg);
                continue;
            };

            let Ok(rel) = candidate.strip_prefix(&mount.target) else {
                self.truncated = true;
                return;
            };
            if rel.as_os_str().is_empty() {
                cur.push(seg);
                continue;
            }
            let Some(rel_str) = rel.to_str() else {
                self.truncated = true;
                return;
            };

            match resolve_path_in_environment(mount, rel_str) {
                Ok(Some(node)) => match node.kind {
                    NodeKind::Symlink(target) => {
                        self.record_normalized_path(&candidate, FILE_READ);
                        symlinks += 1;
                        if symlinks > MAX_SYMLINKS {
                            self.truncated = true;
                            return;
                        }
                        if target.is_absolute() {
                            cur.clear();
                        }
                        let mut expanded = Vec::new();
                        for comp in target.components() {
                            match comp {
                                Component::RootDir | Component::CurDir => {}
                                Component::ParentDir => expanded.push("..".to_owned()),
                                Component::Normal(s) => {
                                    let Some(s) = s.to_str() else {
                                        self.truncated = true;
                                        return;
                                    };
                                    expanded.push(s.to_owned());
                                }
                                Component::Prefix(_) => {
                                    self.truncated = true;
                                    return;
                                }
                            }
                        }
                        for item in expanded.into_iter().rev() {
                            queue.push_front(item);
                        }
                    }
                    NodeKind::Dir => {
                        cur.push(seg);
                    }
                    _ => {
                        self.record_normalized_path(&candidate, FILE_READ);
                        break;
                    }
                },
                Ok(None) => {
                    self.record_normalized_path(&candidate, FILE_READ);
                    break;
                }
                Err(_) => {
                    self.truncated = true;
                    return;
                }
            }
        }
    }

    fn record_normalized_path(&mut self, path: &Path, flag: u8) {
        let mut segments = Vec::new();
        for component in path.components() {
            match component {
                Component::RootDir => {}
                Component::Normal(seg) => {
                    let Some(s) = seg.to_str() else {
                        self.truncated = true;
                        return;
                    };
                    segments.push(s.to_owned());
                }
                _ => {
                    self.truncated = true;
                    return;
                }
            }
        }

        let mut probe = 0usize;
        let mut matched = 0usize;
        for seg in &segments {
            if self.nodes[probe].flags & FOLDED_SUBTREE != 0 {
                return;
            }
            if let Some(&child) = self.nodes[probe].children.get(seg) {
                probe = child;
                matched += 1;
            } else {
                break;
            }
        }
        if matched == segments.len() && self.nodes[probe].flags & (FOLDED_SUBTREE | flag) != 0 {
            return;
        }
        let added_bytes: usize = segments[matched..].iter().map(|s| s.len() + 1).sum();

        while self.active_entries + 1 > self.max_entries
            || self.bytes + added_bytes > self.max_bytes
        {
            let need_entries = self.active_entries + 1 > self.max_entries;
            if !self.fold_for_capacity(need_entries) {
                self.truncated = true;
                return;
            }
        }

        let mut curr = 0usize;
        let mut ancestors = Vec::with_capacity(segments.len() + 1);
        ancestors.push(0);
        for seg in segments {
            if self.nodes[curr].flags & FOLDED_SUBTREE != 0 {
                return;
            }
            if let Some(&child) = self.nodes[curr].children.get(&seg) {
                curr = child;
            } else {
                let depth = self.nodes[curr].depth + 1;
                let new_idx = self.nodes.len();
                self.bytes += seg.len() + 1;
                self.nodes.push(TrieNode {
                    children: BTreeMap::new(),
                    parent: curr,
                    flags: 0,
                    depth,
                    subtree_count: 0,
                });
                self.nodes[curr].children.insert(seg, new_idx);
                curr = new_idx;
            }
            ancestors.push(curr);
        }

        if self.nodes[curr].flags & (FOLDED_SUBTREE | flag) != 0 {
            return;
        }
        self.nodes[curr].flags |= flag;
        self.active_entries += 1;
        for &anc in &ancestors {
            self.nodes[anc].subtree_count += 1;
        }
    }

    fn fold_for_capacity(&mut self, need_entries: bool) -> bool {
        // Prefer deepest directories first; protect root (depth 0) and top-level workspace (depth 1).
        let min_subtree = if need_entries { 2 } else { 1 };
        let candidate = self
            .nodes
            .iter()
            .enumerate()
            .filter(|(_, n)| {
                n.depth >= 2
                    && (n.flags & FOLDED_SUBTREE == 0)
                    && !n.children.is_empty()
                    && n.subtree_count >= min_subtree
            })
            .max_by_key(|(_, n)| (n.depth, n.subtree_count))
            .map(|(idx, _)| idx);

        let Some(target) = candidate else {
            return false;
        };

        let (removed_entries, removed_bytes) = self.clear_descendants(target);
        let had_existing_flags = (self.nodes[target].flags & (FILE_READ | DIR_LISTED)).count_ones() as usize;
        self.nodes[target].flags = FOLDED_SUBTREE;

        let total_removed = removed_entries + had_existing_flags;
        self.active_entries = self.active_entries.saturating_sub(total_removed) + 1;
        self.bytes = self.bytes.saturating_sub(removed_bytes);

        let delta = total_removed.saturating_sub(1);
        self.nodes[target].subtree_count = 1;
        if delta > 0 {
            self.decrement_ancestors(target, delta);
        }
        true
    }

    fn clear_descendants(&mut self, idx: usize) -> (usize, usize) {
        let children = std::mem::take(&mut self.nodes[idx].children);
        let mut entries = 0usize;
        let mut bytes = 0usize;
        for (seg, child) in children {
            bytes += seg.len() + 1;
            let (c_entries, c_bytes) = self.clear_descendants(child);
            entries += c_entries;
            bytes += c_bytes;
            let node = &mut self.nodes[child];
            entries += (node.flags & (FILE_READ | DIR_LISTED | FOLDED_SUBTREE)).count_ones() as usize;
            node.flags = 0;
            node.subtree_count = 0;
        }
        (entries, bytes)
    }

    fn decrement_ancestors(&mut self, mut curr: usize, delta: usize) {
        while curr != 0 {
            curr = self.nodes[curr].parent;
            self.nodes[curr].subtree_count =
                self.nodes[curr].subtree_count.saturating_sub(delta);
        }
    }
}

type Handler = unsafe extern "C" fn(*mut c_void, *mut c_void, usize) -> c_int;
unsafe extern "C" {
    fn ring_buffer__new(
        fd: c_int,
        callback: Handler,
        context: *mut c_void,
        opts: *const c_void,
    ) -> *mut c_void;
    fn ring_buffer__consume(buffer: *mut c_void) -> c_int;
    fn ring_buffer__free(buffer: *mut c_void);
}

type Callback = Box<dyn FnMut(Event) + Send>;

pub(super) struct RingBuffer {
    ring: NonNull<c_void>,
    callback: Box<Callback>,
    _fd: OwnedFd,
}

// The ring and its callback are used exclusively under the instance ring lock.
unsafe impl Send for RingBuffer {}

unsafe extern "C" fn record(context: *mut c_void, data: *mut c_void, size: usize) -> c_int {
    if size == size_of::<Event>() {
        let event = unsafe { data.cast::<Event>().read_unaligned() };
        let callback = unsafe { &mut *context.cast::<Callback>() };
        callback(event);
    }
    0
}

impl RingBuffer {
    pub fn new(fd: OwnedFd, callback: impl FnMut(Event) + Send + 'static) -> io::Result<Self> {
        let mut callback: Box<Callback> = Box::new(Box::new(callback));
        let context = (&raw mut *callback).cast();
        let ring = unsafe { ring_buffer__new(fd.as_raw_fd(), record, context, null()) };
        let ring = NonNull::new(ring).ok_or_else(io::Error::last_os_error)?;
        Ok(Self {
            ring,
            callback,
            _fd: fd,
        })
    }

    pub fn consume(&mut self) -> io::Result<()> {
        let result = unsafe { ring_buffer__consume(self.ring.as_ptr()) };
        if result < 0 {
            return Err(io::Error::from_raw_os_error(-result));
        }
        Ok(())
    }

    pub fn handler_mut(&mut self) -> &mut Callback {
        &mut self.callback
    }
}

impl Drop for RingBuffer {
    fn drop(&mut self) {
        unsafe { ring_buffer__free(self.ring.as_ptr()) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_event(kind: u32, path: &str) -> Event {
        let mut buf = [0u8; PATH_BYTES];
        let bytes = path.as_bytes();
        buf[..bytes.len()].copy_from_slice(bytes);
        Event {
            cgroup_id: 1,
            epoch: 1,
            kind,
            len: bytes.len() as i32,
            path: buf,
        }
    }

    #[test]
    fn dir_read_does_not_fold_child_file_reads() {
        let mut reads = CommandReads::default();
        reads.record(make_event(EVT_DIR_READ, "/workspace"));
        reads.record(make_event(EVT_DIR_READ, "/workspace/src"));
        reads.record(make_event(EVT_FILE_READ, "/workspace/src/main.rs"));
        reads.record(make_event(EVT_FILE_READ, "/workspace/src/lib.rs"));

        assert_eq!(
            reads.paths(),
            vec!["/workspace/src/lib.rs", "/workspace/src/main.rs"]
        );
        assert_eq!(reads.dir_listings(), vec!["/workspace", "/workspace/src"]);
        assert!(!reads.truncated);
    }

    #[test]
    fn no_premature_folding_above_64_files_until_global_limit() {
        let mut reads = CommandReads::default();
        for i in 0..80 {
            reads.record(make_event(
                EVT_FILE_READ,
                &format!("/workspace/src/f{i:02}.rs"),
            ));
        }
        assert_eq!(reads.paths().len(), 80);
        assert!(!reads.truncated);
    }

    #[test]
    fn capacity_folding_prefers_deepest_dir_and_protects_workspace_root() {
        let mut reads = CommandReads::with_limits(5, PATH_BYTES_LIMIT);
        reads.record(make_event(EVT_FILE_READ, "/workspace/a.rs"));
        reads.record(make_event(EVT_DIR_READ, "/workspace/pkg/deep"));
        reads.record(make_event(EVT_FILE_READ, "/workspace/pkg/deep/1.rs"));
        reads.record(make_event(EVT_FILE_READ, "/workspace/pkg/deep/2.rs"));
        reads.record(make_event(EVT_FILE_READ, "/workspace/pkg/deep/3.rs"));
        reads.record(make_event(EVT_FILE_READ, "/workspace/pkg/deep/4.rs"));

        assert!(!reads.truncated);
        assert_eq!(
            reads.paths(),
            vec!["/workspace/a.rs", "/workspace/pkg/deep/"]
        );
        // Folded subtree subsumes DIR_LISTED so it is not duplicated in dir_listings.
        assert!(reads.dir_listings().is_empty());
    }

    #[test]
    fn records_all_physical_paths_including_caches_and_git_objects() {
        let mut reads = CommandReads::default();
        reads.record(make_event(EVT_FILE_READ, "/workspace/__pycache__/a.pyc"));
        reads.record(make_event(EVT_FILE_READ, "/workspace/.pytest_cache/v/cache"));
        reads.record(make_event(EVT_FILE_READ, "/workspace/.git/objects/ab/cd"));
        reads.record(make_event(EVT_FILE_READ, "/workspace/.git/HEAD"));
        reads.record(make_event(EVT_FILE_READ, "/workspace/.git/index"));

        assert_eq!(
            reads.paths(),
            vec![
                "/workspace/.git/HEAD",
                "/workspace/.git/index",
                "/workspace/.git/objects/ab/cd",
                "/workspace/.pytest_cache/v/cache",
                "/workspace/__pycache__/a.pyc",
            ]
        );

        let mut writes = CommandWrites::default();
        writes.record(make_event(EVT_FILE_WRITE, "/workspace/__pycache__/a.pyc"));
        writes.record(make_event(EVT_FILE_WRITE, "/workspace/.git/objects/ab/cd"));
        let recorded: Vec<&str> = writes.total_paths().into_iter().filter_map(|p| p.to_str()).collect();
        assert_eq!(
            recorded,
            vec![
                "/workspace/.git/objects/ab/cd",
                "/workspace/__pycache__/a.pyc",
            ]
        );
    }

    #[test]
    fn command_writes_rotate_epoch_tracks_same_path_pre_and_post_and_truncation() {
        let mut writes = CommandWrites::default();
        writes.record(make_event(EVT_FILE_WRITE, "/workspace/app.py"));
        writes.record(make_event(EVT_FILE_WRITE, "/workspace/pre_only.py"));
        writes.rotate_epoch(false);
        writes.record(make_event(EVT_FILE_WRITE, "/workspace/app.py"));
        writes.record(make_event(EVT_FILE_WRITE, "/workspace/post_only.py"));

        let total: Vec<_> = writes.total_paths().into_iter().map(|p| p.to_str().unwrap()).collect();
        assert_eq!(total, vec!["/workspace/app.py", "/workspace/post_only.py", "/workspace/pre_only.py"]);
        assert!(!writes.total_truncated());

        let (post, post_trunc) = writes.post_fork().expect("post_fork present");
        let post_strs: Vec<_> = post.into_iter().map(|p| p.to_str().unwrap()).collect();
        assert_eq!(post_strs, vec!["/workspace/app.py", "/workspace/post_only.py"]);
        assert!(!post_trunc);

        // Pre-epoch drop marks total truncated without tainting a clean post-epoch unless post also drops.
        let mut writes2 = CommandWrites::default();
        writes2.rotate_epoch(true);
        assert!(writes2.total_truncated());
        assert_eq!(writes2.post_fork().unwrap().1, false);
        writes2.truncated = true;
        assert_eq!(writes2.post_fork().unwrap().1, true);
    }

    #[test]
    fn prune_transient_drops_only_freshly_created_vanished_files() {
        let upper = tempfile::TempDir::new().unwrap();
        std::fs::write(upper.path().join("kept.txt"), b"ok").unwrap();
        let scopes = vec![(upper.path().to_path_buf(), PathBuf::from("/workspace"))];

        let mut writes = CommandWrites::default();
        // Freshly created and still present -> kept.
        writes.record(make_event(EVT_FILE_CREATE, "/workspace/kept.txt"));
        // Freshly created, written, then unlinked before finish (not in upperdir) -> pruned.
        writes.record(make_event(EVT_FILE_CREATE, "/workspace/tmp.txt"));
        writes.record(make_event(EVT_FILE_WRITE, "/workspace/tmp.txt"));
        // Previously existed (unlinked first), recreated, then unlinked -> NOT created_fresh -> kept!
        writes.record(make_event(EVT_FILE_WRITE, "/workspace/recreated.txt"));
        writes.record(make_event(EVT_FILE_CREATE, "/workspace/recreated.txt"));

        writes.prune_transient(&scopes);
        let kept: Vec<&Path> = writes.total_paths();
        assert_eq!(
            kept,
            vec![Path::new("/workspace/kept.txt"), Path::new("/workspace/recreated.txt")]
        );
    }

    #[test]
    fn path_miss_normalizes_dot_and_parent_components_into_reads() {
        let mut reads = CommandReads::default();
        reads.record(make_event(EVT_PATH_MISS, "/workspace/./local.config"));
        reads.record(make_event(EVT_PATH_MISS, "/workspace/sub/../local.config"));
        reads.record(make_event(EVT_PATH_MISS, "/../../workspace/conf/app.toml"));

        assert!(!reads.truncated);
        assert_eq!(
            reads.paths(),
            vec!["/workspace/conf/app.toml", "/workspace/local.config"]
        );
        assert!(reads.dir_listings().is_empty());
    }

    fn test_mount(base: &Path, upper: &Path, target: &str) -> MountUnit {
        MountUnit {
            target: PathBuf::from(target),
            base: Some(base.to_path_buf()),
            publish: true,
            upper: upper.to_path_buf(),
            work: upper.to_path_buf(),
            lower: Vec::new(),
            layer_key: "k".into(),
            volume_is_subvolume: false,
        }
    }

    fn make_truncated_prefix_event(prefix: &str) -> Event {
        let mut buf = [0u8; PATH_BYTES];
        let bytes = prefix.as_bytes();
        let copy_len = bytes.len().min(PATH_BYTES);
        buf[..copy_len].copy_from_slice(&bytes[..copy_len]);
        Event {
            cgroup_id: 1,
            epoch: 1,
            kind: EVT_PATH_MISS,
            len: -1,
            path: buf,
        }
    }

    #[test]
    fn overlong_out_of_workspace_miss_does_not_truncate_reads() {
        let base = tempfile::TempDir::new().unwrap();
        let upper = tempfile::TempDir::new().unwrap();
        let mounts = vec![test_mount(base.path(), upper.path(), "/workspace")];

        let mut reads = CommandReads::default();
        // >= 512-byte out-of-workspace path (e.g. Nix / toolchain lookup) -> ignored, not truncated.
        let nix_prefix = format!("/nix/store/{}/libfoo.so", "a".repeat(520));
        reads.record_miss(&make_truncated_prefix_event(&nix_prefix), &mounts);
        assert!(!reads.truncated);
        assert!(reads.paths().is_empty());

        // Exact 511-byte out-of-workspace path -> fits in 512 bytes, also ignored and not truncated.
        let exact_511 = format!("/nix/store/{}", "b".repeat(500));
        assert_eq!(exact_511.len(), 511);
        reads.record_miss(&make_event(EVT_PATH_MISS, &exact_511), &mounts);
        assert!(!reads.truncated);
        assert!(reads.paths().is_empty());

        // >= 512-byte IN-workspace path -> must fail closed (truncated = true).
        let ws_prefix = format!("/workspace/{}/cfg.toml", "c".repeat(520));
        reads.record_miss(&make_truncated_prefix_event(&ws_prefix), &mounts);
        assert!(reads.truncated);
    }

    #[test]
    fn path_miss_resolves_dangling_symlinks_and_symlinked_parent_dirs() {
        let base = tempfile::TempDir::new().unwrap();
        let upper = tempfile::TempDir::new().unwrap();
        std::fs::create_dir_all(base.path().join("sub/deep")).unwrap();
        // 2a: Dangling symlink /workspace/cfg.toml -> real.toml
        std::os::unix::fs::symlink("real.toml", base.path().join("cfg.toml")).unwrap();
        // 2b: Directory symlink /workspace/link -> sub/deep, probed via /workspace/link/../a.cfg
        std::os::unix::fs::symlink("sub/deep", base.path().join("link")).unwrap();

        let mounts = vec![test_mount(base.path(), upper.path(), "/workspace")];
        let mut reads = CommandReads::default();

        reads.record_miss(&make_event(EVT_PATH_MISS, "/workspace/cfg.toml"), &mounts);
        reads.record_miss(&make_event(EVT_PATH_MISS, "/workspace/link/../a.cfg"), &mounts);
        // Missing intermediate dir followed by .. stops at the missing dir just like VFS.
        reads.record_miss(&make_event(EVT_PATH_MISS, "/workspace/no_such_dir/../x.cfg"), &mounts);

        assert!(!reads.truncated);
        assert_eq!(
            reads.paths(),
            vec![
                "/workspace/cfg.toml",
                "/workspace/link",
                "/workspace/no_such_dir",
                "/workspace/real.toml",
                "/workspace/sub/a.cfg",
            ]
        );
    }
}
