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

const ENTRY_PATH: u8 = 1 << 0;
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

#[derive(Clone, Default)]
struct TrieNode {
    children: BTreeMap<String, usize>,
    parent: usize,
    flags: u8,
    depth: usize,
    subtree_count: usize,
}

#[derive(Clone)]
struct PathTrie {
    nodes: Vec<TrieNode>,
    active_entries: usize,
    bytes: usize,
    max_entries: usize,
    max_bytes: usize,
    truncated: bool,
}

impl Default for PathTrie {
    fn default() -> Self {
        Self::with_limits(MAX_RECORDED_PATHS, PATH_BYTES_LIMIT)
    }
}

impl PathTrie {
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

    fn paths(&self) -> Vec<String> {
        let mut out = Vec::new();
        self.collect_paths(0, "", &mut out);
        out
    }

    fn dir_listings(&self) -> Vec<String> {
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
        if node.flags & ENTRY_PATH != 0 {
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

    fn parse_segments(path: &Path) -> Option<Vec<String>> {
        let mut segments = Vec::new();
        for component in path.components() {
            match component {
                Component::RootDir => {}
                Component::Normal(seg) => {
                    segments.push(seg.to_str()?.to_owned());
                }
                _ => return None,
            }
        }
        Some(segments)
    }

    fn contains_or_covered(&self, path: &Path, flag: u8) -> bool {
        let mut curr = 0usize;
        for component in path.components() {
            if self.nodes[curr].flags & FOLDED_SUBTREE != 0 {
                return true;
            }
            match component {
                Component::RootDir => {}
                Component::Normal(seg) => {
                    let Some(s) = seg.to_str() else {
                        return false;
                    };
                    let Some(&child) = self.nodes[curr].children.get(s) else {
                        return false;
                    };
                    curr = child;
                }
                _ => return false,
            }
        }
        self.nodes[curr].flags & (FOLDED_SUBTREE | flag) != 0
    }

    fn insert_path(&mut self, path: &Path, flag: u8) -> bool {
        let Some(segments) = Self::parse_segments(path) else {
            self.truncated = true;
            return false;
        };

        let mut probe = 0usize;
        let mut matched = 0usize;
        for seg in &segments {
            if self.nodes[probe].flags & FOLDED_SUBTREE != 0 {
                return false;
            }
            if let Some(&child) = self.nodes[probe].children.get(seg) {
                probe = child;
                matched += 1;
            } else {
                break;
            }
        }
        if matched == segments.len() && self.nodes[probe].flags & (FOLDED_SUBTREE | flag) != 0 {
            return false;
        }
        let added_bytes: usize = segments[matched..].iter().map(|s| s.len() + 1).sum();

        while self.active_entries + 1 > self.max_entries
            || self.bytes + added_bytes > self.max_bytes
        {
            let need_entries = self.active_entries + 1 > self.max_entries;
            if !self.fold_for_capacity(need_entries) {
                self.truncated = true;
                return false;
            }
        }

        let mut curr = 0usize;
        let mut ancestors = Vec::with_capacity(segments.len() + 1);
        ancestors.push(0);
        for seg in segments {
            if self.nodes[curr].flags & FOLDED_SUBTREE != 0 {
                return false;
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
            return false;
        }
        self.nodes[curr].flags |= flag;
        self.active_entries += 1;
        for &anc in &ancestors {
            self.nodes[anc].subtree_count += 1;
        }
        true
    }

    fn insert_folded_prefix(&mut self, path: &Path) {
        let Some(segments) = Self::parse_segments(path) else {
            self.truncated = true;
            return;
        };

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
        if matched == segments.len() && self.nodes[probe].flags & FOLDED_SUBTREE != 0 {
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
        }

        if self.nodes[curr].flags & FOLDED_SUBTREE != 0 {
            return;
        }
        self.fold_node(curr);
    }

    fn remove_exact(&mut self, path: &Path, flag: u8) -> bool {
        let Some(segments) = Self::parse_segments(path) else {
            return false;
        };
        let mut curr = 0usize;
        for seg in &segments {
            if self.nodes[curr].flags & FOLDED_SUBTREE != 0 {
                return false;
            }
            let Some(&child) = self.nodes[curr].children.get(seg) else {
                return false;
            };
            curr = child;
        }
        if self.nodes[curr].flags & FOLDED_SUBTREE != 0 || self.nodes[curr].flags & flag == 0 {
            return false;
        }
        self.nodes[curr].flags &= !flag;
        self.active_entries = self.active_entries.saturating_sub(1);
        self.nodes[curr].subtree_count = self.nodes[curr].subtree_count.saturating_sub(1);
        self.decrement_ancestors(curr, 1);

        let mut node_idx = curr;
        for seg in segments.into_iter().rev() {
            if node_idx == 0
                || self.nodes[node_idx].flags != 0
                || !self.nodes[node_idx].children.is_empty()
            {
                break;
            }
            let parent = self.nodes[node_idx].parent;
            if self.nodes[parent].children.remove(&seg).is_some() {
                self.bytes = self.bytes.saturating_sub(seg.len() + 1);
            }
            node_idx = parent;
        }
        true
    }

    fn merge_from(&mut self, other: &PathTrie) {
        self.truncated |= other.truncated;
        let mut prefix = PathBuf::from("/");
        self.merge_node(other, 0, &mut prefix);
    }

    fn merge_node(&mut self, other: &PathTrie, idx: usize, prefix: &mut PathBuf) {
        let node = &other.nodes[idx];
        if node.flags & FOLDED_SUBTREE != 0 {
            self.insert_folded_prefix(prefix);
            return;
        }
        if node.flags & ENTRY_PATH != 0 {
            self.insert_path(prefix, ENTRY_PATH);
        }
        if node.flags & DIR_LISTED != 0 {
            self.insert_path(prefix, DIR_LISTED);
        }
        for (seg, &child) in &node.children {
            prefix.push(seg);
            self.merge_node(other, child, prefix);
            prefix.pop();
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

        self.fold_node(target);
        true
    }

    fn fold_node(&mut self, target: usize) {
        let (removed_entries, removed_bytes) = self.clear_descendants(target);
        let had_existing_flags =
            (self.nodes[target].flags & (ENTRY_PATH | DIR_LISTED)).count_ones() as usize;
        self.nodes[target].flags = FOLDED_SUBTREE;

        let total_removed = removed_entries + had_existing_flags;
        self.active_entries = self.active_entries.saturating_sub(total_removed) + 1;
        self.bytes = self.bytes.saturating_sub(removed_bytes);

        self.nodes[target].subtree_count = 1;
        if total_removed > 1 {
            self.decrement_ancestors(target, total_removed - 1);
        } else if total_removed == 0 {
            self.increment_ancestors(target, 1);
        }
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
            entries += (node.flags & (ENTRY_PATH | DIR_LISTED | FOLDED_SUBTREE)).count_ones() as usize;
            node.flags = 0;
            node.subtree_count = 0;
        }
        (entries, bytes)
    }

    fn increment_ancestors(&mut self, mut curr: usize, delta: usize) {
        while curr != 0 {
            curr = self.nodes[curr].parent;
            self.nodes[curr].subtree_count += delta;
        }
    }

    fn decrement_ancestors(&mut self, mut curr: usize, delta: usize) {
        while curr != 0 {
            curr = self.nodes[curr].parent;
            self.nodes[curr].subtree_count =
                self.nodes[curr].subtree_count.saturating_sub(delta);
        }
    }
}

#[derive(Default)]
pub(super) struct CommandWrites {
    pre_paths: Option<PathTrie>,
    pre_truncated: bool,
    paths: PathTrie,
    created_fresh: BTreeSet<PathBuf>,
    pub truncated: bool,
}

impl CommandWrites {
    pub fn total(&self) -> (Vec<String>, bool) {
        if let Some(pre) = &self.pre_paths {
            let mut merged = pre.clone();
            merged.merge_from(&self.paths);
            (
                merged.paths(),
                self.pre_truncated || self.truncated || merged.truncated,
            )
        } else {
            (self.paths.paths(), self.truncated || self.paths.truncated)
        }
    }

    pub fn post_fork(&self) -> Option<(Vec<String>, bool)> {
        self.pre_paths
            .as_ref()
            .map(|_| (self.paths.paths(), self.truncated || self.paths.truncated))
    }

    pub fn rotate_epoch(&mut self, dropped_so_far: bool) {
        self.created_fresh.clear();
        let prev = std::mem::take(&mut self.paths);
        let prev_trunc =
            std::mem::replace(&mut self.truncated, false) || dropped_so_far || prev.truncated;
        if let Some(existing) = &mut self.pre_paths {
            existing.merge_from(&prev);
            self.pre_truncated |= prev_trunc || existing.truncated;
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
        let in_pre = self
            .pre_paths
            .as_ref()
            .is_some_and(|pre| pre.contains_or_covered(&path, ENTRY_PATH));
        let is_new = self.paths.insert_path(&path, ENTRY_PATH) && !in_pre;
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
                self.paths.remove_exact(path, ENTRY_PATH);
            }
        }
    }
}

#[derive(Default)]
pub(super) struct CommandReads {
    trie: PathTrie,
}

impl CommandReads {
    pub fn truncated(&self) -> bool {
        self.trie.truncated
    }

    pub fn paths(&self) -> Vec<String> {
        self.trie.paths()
    }

    pub fn dir_listings(&self) -> Vec<String> {
        self.trie.dir_listings()
    }

    pub fn record(&mut self, event: Event) {
        let Some(path) = event.path() else {
            self.trie.truncated = true;
            return;
        };
        let flag = if event.kind == EVT_DIR_READ {
            DIR_LISTED
        } else {
            ENTRY_PATH
        };
        self.trie.insert_path(&path, flag);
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
                        self.trie.truncated = true;
                    }
                }
                None => self.trie.truncated = true,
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
                        self.trie.truncated = true;
                        return;
                    };
                    queue.push_back(s.to_owned());
                }
                Component::Prefix(_) => {
                    self.trie.truncated = true;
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
                self.trie.truncated = true;
                return;
            };
            if rel.as_os_str().is_empty() {
                cur.push(seg);
                continue;
            }
            let Some(rel_str) = rel.to_str() else {
                self.trie.truncated = true;
                return;
            };

            match resolve_path_in_environment(mount, rel_str) {
                Ok(Some(node)) => match node.kind {
                    NodeKind::Symlink(target) => {
                        self.trie.insert_path(&candidate, ENTRY_PATH);
                        symlinks += 1;
                        if symlinks > MAX_SYMLINKS {
                            self.trie.truncated = true;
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
                                        self.trie.truncated = true;
                                        return;
                                    };
                                    expanded.push(s.to_owned());
                                }
                                Component::Prefix(_) => {
                                    self.trie.truncated = true;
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
                        self.trie.insert_path(&candidate, ENTRY_PATH);
                        break;
                    }
                },
                Ok(None) => {
                    self.trie.insert_path(&candidate, ENTRY_PATH);
                    break;
                }
                Err(_) => {
                    self.trie.truncated = true;
                    return;
                }
            }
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
