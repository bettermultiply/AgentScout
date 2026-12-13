//! Non-BPF fallback write tracker (L1 serial upperdir snapshot diff).
//!
//! Used only when eBPF LSM is unavailable (`bpf.is_none() && operation == "exec"`).
//! Instead of maintaining recursive `unsafe` inotify watches over OverlayFS upperdirs
//! (which suffer from watch limits, subdirectory creation races, and queue overflows),
//! this module takes a bounded before/after metadata snapshot of each mount's `upperdir`
//! and computes the net filesystem delta.
//!
//! Soundness guarantee:
//!   `!writes.truncated ==> W_true(A) subseteq writes.paths`
//!
//! Same-tick same-size in-place overwrite protection:
//!   Linux coarse filesystem timestamps (`ctime`) have 1–4ms granularity. If an entry's
//!   `ctime` falls within `[before_captured_at - CLOCK_TICK_MARGIN, +inf)` and its
//!   `ino/size/mode/ctime` appear unchanged, we compare its SHA-256 content hash for
//!   files `<= HASH_GUARD_MAX_BYTES`, or conservatively mark it written otherwise.
//!   Clock regression (`after.captured_at < before.captured_at`), overlapping commands,
//!   or entry counts exceeding `MAX_SCAN_ENTRIES` degrade fail-closed to `truncated: true`.

use serde::Serialize;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{self, Read};
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const MAX_SCAN_ENTRIES: usize = 20_000;
const CLOCK_TICK_MARGIN: Duration = Duration::from_millis(20);
const HASH_GUARD_MAX_BYTES: u64 = 1024 * 1024; // 1 MiB

#[derive(Default, Serialize, Clone, Debug, PartialEq, Eq)]
pub(super) struct Writes {
    pub(super) paths: BTreeSet<String>,
    pub(super) truncated: bool,
}

impl Writes {
    pub(super) fn incomplete() -> Self {
        Self {
            paths: BTreeSet::new(),
            truncated: true,
        }
    }

    fn insert(&mut self, path: &Path) {
        let Some(path) = path.to_str() else {
            self.truncated = true;
            return;
        };
        self.paths.insert(path.to_owned());
    }

    fn merge(&mut self, other: &Self) {
        self.paths.extend(other.paths.iter().cloned());
        self.truncated |= other.truncated;
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct FileMeta {
    ino: u64,
    size: u64,
    mode: u32,
    ctime_ns: i128,
    is_regular: bool,
    is_dir: bool,
    is_whiteout: bool,
    /// Optional content digest captured only for small regular files whose `ctime`
    /// is close enough to the snapshot start to risk a same-tick same-size overwrite.
    content_hash: Option<[u8; 32]>,
}

impl FileMeta {
    fn from_path(path: &Path, meta: &fs::Metadata, hash_if_recent: bool, cutoff_ns: i128) -> Self {
        let ft = meta.file_type();
        let is_regular = ft.is_file();
        let is_dir = ft.is_dir();
        // OverlayFS whiteout: char device 0:0
        let is_whiteout = ft.is_char_device() && meta.rdev() == 0;
        let ctime_ns = (meta.ctime() as i128) * 1_000_000_000 + (meta.ctime_nsec() as i128);
        let content_hash =
            if hash_if_recent && is_regular && meta.len() <= HASH_GUARD_MAX_BYTES && ctime_ns >= cutoff_ns {
                sha256_file(path).ok()
            } else {
                None
            };
        Self {
            ino: meta.ino(),
            size: meta.len(),
            mode: meta.mode(),
            ctime_ns,
            is_regular,
            is_dir,
            is_whiteout,
            content_hash,
        }
    }

    fn meta_unchanged(&self, other: &Self) -> bool {
        if self.is_dir && other.is_dir {
            // Directory ctime/size changes whenever children are added or removed;
            // child entries are tracked directly, so only treat directory-level
            // identity/mode changes as writes to the directory itself.
            return self.ino == other.ino
                && self.mode == other.mode
                && self.is_whiteout == other.is_whiteout;
        }
        self.ino == other.ino
            && self.size == other.size
            && self.mode == other.mode
            && self.ctime_ns == other.ctime_ns
            && self.is_dir == other.is_dir
            && self.is_whiteout == other.is_whiteout
    }
}

fn sha256_file(path: &Path) -> io::Result<[u8; 32]> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 8192];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize().into())
}

fn system_time_ns(t: SystemTime) -> i128 {
    match t.duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_nanos() as i128,
        Err(e) => -(e.duration().as_nanos() as i128),
    }
}

#[derive(Debug)]
struct Snapshot {
    captured_at: SystemTime,
    entries: BTreeMap<PathBuf, (PathBuf, FileMeta)>,
    truncated: bool,
}

impl Snapshot {
    fn capture(scopes: &[(PathBuf, PathBuf)], capture_initial_hashes: bool, max_entries: usize) -> Self {
        let captured_at = SystemTime::now();
        let cutoff_ns = system_time_ns(captured_at) - (CLOCK_TICK_MARGIN.as_nanos() as i128);
        let mut entries = BTreeMap::new();
        let mut truncated = false;

        for (upper_root, target_root) in scopes {
            if truncated {
                break;
            }
            scan_upperdir(
                upper_root,
                target_root,
                PathBuf::new(),
                capture_initial_hashes,
                cutoff_ns,
                max_entries,
                &mut entries,
                &mut truncated,
            );
        }

        Self {
            captured_at,
            entries,
            truncated,
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn scan_upperdir(
    upper_root: &Path,
    target_root: &Path,
    rel_dir: PathBuf,
    capture_initial_hashes: bool,
    cutoff_ns: i128,
    max_entries: usize,
    entries: &mut BTreeMap<PathBuf, (PathBuf, FileMeta)>,
    truncated: &mut bool,
) {
    let dir_path = if rel_dir.as_os_str().is_empty() {
        upper_root.to_path_buf()
    } else {
        upper_root.join(&rel_dir)
    };
    let read_dir = match fs::read_dir(&dir_path) {
        Ok(rd) => rd,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return,
        Err(_) => {
            *truncated = true;
            return;
        }
    };

    for entry in read_dir {
        if *truncated {
            return;
        }
        let Ok(entry) = entry else {
            *truncated = true;
            return;
        };
        let rel = if rel_dir.as_os_str().is_empty() {
            PathBuf::from(entry.file_name())
        } else {
            rel_dir.join(entry.file_name())
        };
        let host_path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&host_path) else {
            // Entry vanished mid-scan; treat as truncated so we never under-report.
            *truncated = true;
            return;
        };
        if entries.len() >= max_entries {
            *truncated = true;
            return;
        }
        let target_path = target_root.join(&rel);
        let file_meta = FileMeta::from_path(&host_path, &meta, capture_initial_hashes, cutoff_ns);
        let is_dir = meta.file_type().is_dir();
        entries.insert(target_path, (host_path, file_meta));
        if is_dir {
            scan_upperdir(
                upper_root,
                target_root,
                rel,
                capture_initial_hashes,
                cutoff_ns,
                max_entries,
                entries,
                truncated,
            );
        }
    }
}

fn diff_snapshots(before: &Snapshot, after: &Snapshot) -> Writes {
    if before.truncated || after.truncated || after.captured_at < before.captured_at {
        return Writes::incomplete();
    }

    let before_cutoff_ns =
        system_time_ns(before.captured_at) - (CLOCK_TICK_MARGIN.as_nanos() as i128);
    let mut result = Writes::default();

    for (target_path, (after_host, after_meta)) in &after.entries {
        match before.entries.get(target_path) {
            None => {
                // Newly created file, directory, symlink, or whiteout in upperdir.
                result.insert(target_path);
            }
            Some((_, before_meta)) => {
                if !before_meta.meta_unchanged(after_meta) {
                    result.insert(target_path);
                } else if after_meta.is_regular && after_meta.ctime_ns >= before_cutoff_ns {
                    // Same coarse clock tick window: verify content hash for small files,
                    // otherwise conservatively treat as modified.
                    let unchanged = match before_meta.content_hash {
                        Some(before_hash) if after_meta.size <= HASH_GUARD_MAX_BYTES => {
                            sha256_file(after_host)
                                .map(|after_hash| after_hash == before_hash)
                                .unwrap_or(false)
                        }
                        _ => false,
                    };
                    if !unchanged {
                        result.insert(target_path);
                    }
                }
            }
        }
    }

    // Entries present in `before` upperdir that vanished in `after` were deleted/moved.
    for target_path in before.entries.keys() {
        if !after.entries.contains_key(target_path) {
            result.insert(target_path);
        }
    }

    result
}

pub(super) struct Watch {
    scopes: Vec<(PathBuf, PathBuf)>,
    before: Option<Snapshot>,
    pre_writes: Option<Writes>,
    active: usize,
    overlap: bool,
    max_entries: usize,
}

impl Watch {
    pub(super) fn new() -> Self {
        Self::with_max_entries(MAX_SCAN_ENTRIES)
    }

    fn with_max_entries(max_entries: usize) -> Self {
        Self {
            scopes: Vec::new(),
            before: None,
            pre_writes: None,
            active: 0,
            overlap: false,
            max_entries,
        }
    }

    pub(super) fn begin(&mut self, scopes: Vec<(PathBuf, PathBuf)>) {
        if self.active == 0 {
            self.overlap = false;
            self.pre_writes = None;
            self.scopes = scopes;
            self.before = (!self.scopes.is_empty())
                .then(|| Snapshot::capture(&self.scopes, true, self.max_entries));
        } else {
            self.overlap = true;
            self.before = None;
        }
        self.active += 1;
    }

    /// Splits the current command's writes at a mid-action lazy-fork barrier.
    /// Captures a fresh baseline snapshot at the fork point so that pre-fork and
    /// post-fork writes are attributed accurately—including when the same path
    /// is written both before and after the fork.
    pub(super) fn rotate_write_epoch(&mut self) {
        let pre = if self.overlap {
            self.before = None;
            Writes::incomplete()
        } else if let Some(before) = self.before.take() {
            let mid = Snapshot::capture(&self.scopes, true, self.max_entries);
            let diff = diff_snapshots(&before, &mid);
            self.before = (!mid.truncated).then_some(mid);
            diff
        } else {
            Writes::incomplete()
        };

        if let Some(existing) = &mut self.pre_writes {
            existing.merge(&pre);
        } else {
            self.pre_writes = Some(pre);
        }
    }

    pub(super) fn finish_epochs(&mut self) -> (Writes, Option<Writes>) {
        self.active -= 1;
        let current = if self.overlap {
            self.before = None;
            Writes::incomplete()
        } else if let Some(before) = self.before.take() {
            let after = Snapshot::capture(&self.scopes, false, self.max_entries);
            diff_snapshots(&before, &after)
        } else {
            Writes::incomplete()
        };

        if let Some(mut pre) = self.pre_writes.take() {
            pre.merge(&current);
            (pre, Some(current))
        } else {
            (current, None)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_create_modify_and_delete() {
        let upper = tempfile::TempDir::new().unwrap();
        let existing = upper.path().join("existing.txt");
        let removed = upper.path().join("removed.txt");
        fs::write(&existing, b"v1").unwrap();
        fs::write(&removed, b"bye").unwrap();

        let mut watch = Watch::new();
        watch.begin(vec![(upper.path().to_path_buf(), PathBuf::from("/workspace"))]);

        fs::write(upper.path().join("created.txt"), b"new").unwrap();
        fs::write(&existing, b"v2-longer").unwrap();
        fs::remove_file(&removed).unwrap();

        let (writes, post) = watch.finish_epochs();
        assert!(post.is_none());
        assert!(!writes.truncated);
        assert!(writes.paths.contains("/workspace/created.txt"));
        assert!(writes.paths.contains("/workspace/existing.txt"));
        assert!(writes.paths.contains("/workspace/removed.txt"));
    }

    #[test]
    fn detects_same_tick_same_size_inplace_overwrite() {
        let upper = tempfile::TempDir::new().unwrap();
        let target = upper.path().join("data.bin");
        fs::write(&target, b"AAAA").unwrap();

        let mut watch = Watch::new();
        watch.begin(vec![(upper.path().to_path_buf(), PathBuf::from("/workspace"))]);

        // Overwrite with identical byte length immediately (within the same coarse tick).
        fs::write(&target, b"BBBB").unwrap();

        let (writes, _) = watch.finish_epochs();
        assert!(!writes.truncated);
        assert!(writes.paths.contains("/workspace/data.bin"));
    }

    #[test]
    fn untouched_recent_file_is_not_false_positive() {
        let upper = tempfile::TempDir::new().unwrap();
        let target = upper.path().join("untouched.txt");
        fs::write(&target, b"stable").unwrap();

        let mut watch = Watch::new();
        watch.begin(vec![(upper.path().to_path_buf(), PathBuf::from("/workspace"))]);

        let (writes, _) = watch.finish_epochs();
        assert!(!writes.truncated);
        assert!(writes.paths.is_empty());
    }

    #[test]
    fn transient_file_created_and_deleted_in_same_command_is_omitted() {
        let upper = tempfile::TempDir::new().unwrap();
        let sub = upper.path().join("sub");
        fs::create_dir(&sub).unwrap();
        let tmp = sub.join("ephemeral.tmp");

        let mut watch = Watch::new();
        watch.begin(vec![(upper.path().to_path_buf(), PathBuf::from("/workspace"))]);

        fs::write(&tmp, b"temp").unwrap();
        fs::remove_file(&tmp).unwrap();

        let (writes, _) = watch.finish_epochs();
        assert!(!writes.truncated);
        assert!(writes.paths.is_empty());
    }

    #[test]
    fn overlapping_commands_degrade_to_truncated() {
        let upper = tempfile::TempDir::new().unwrap();
        let scopes = vec![(upper.path().to_path_buf(), PathBuf::from("/workspace"))];

        let mut watch = Watch::new();
        watch.begin(scopes.clone());
        watch.begin(scopes);
        watch.rotate_write_epoch();
        let (total1, post1) = watch.finish_epochs();
        let (total2, _) = watch.finish_epochs();
        assert!(total1.truncated);
        assert!(post1.expect("post_fork present").truncated);
        assert!(total2.truncated);
    }

    #[test]
    fn exceeding_max_entries_degrades_to_truncated() {
        let upper = tempfile::TempDir::new().unwrap();
        for i in 0..5 {
            fs::write(upper.path().join(format!("f{i}.txt")), b"x").unwrap();
        }

        let mut watch = Watch::with_max_entries(3);
        watch.begin(vec![(upper.path().to_path_buf(), PathBuf::from("/workspace"))]);
        let (writes, _) = watch.finish_epochs();
        assert!(writes.truncated);
    }

    #[test]
    fn watch_rotate_write_epoch_splits_pre_and_post_including_same_path() {
        let upper = tempfile::TempDir::new().unwrap();
        let app = upper.path().join("app.py");
        let pre_only = upper.path().join("pre_only.py");
        let post_only = upper.path().join("post_only.py");

        let mut watch = Watch::new();
        watch.begin(vec![(upper.path().to_path_buf(), PathBuf::from("/workspace"))]);

        fs::write(&app, b"v1").unwrap();
        fs::write(&pre_only, b"pre").unwrap();
        watch.rotate_write_epoch();

        fs::write(&app, b"v2").unwrap();
        fs::write(&post_only, b"post").unwrap();

        let (total, post) = watch.finish_epochs();
        let post = post.expect("post_fork writes present");
        assert!(!total.truncated);
        assert!(!post.truncated);
        assert!(total.paths.contains("/workspace/app.py"));
        assert!(total.paths.contains("/workspace/pre_only.py"));
        assert!(total.paths.contains("/workspace/post_only.py"));
        assert!(post.paths.contains("/workspace/app.py"));
        assert!(post.paths.contains("/workspace/post_only.py"));
        assert!(!post.paths.contains("/workspace/pre_only.py"));
    }
}
