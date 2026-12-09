use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, BufRead, BufReader};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Node {
    pub(crate) mode: u32,
    pub(crate) size: u64,
    pub(crate) mtime_sec: i64,
    pub(crate) mtime_nsec: i64,
    pub(crate) inode: u64,
    pub(crate) kind: NodeKind,
    pub(crate) source: Option<PathBuf>,
    pub(crate) opaque: bool,
    pub(crate) redirect: Option<String>,
    pub(crate) metacopy: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum NodeKind {
    Dir,
    File,
    Symlink(PathBuf),
    Whiteout,
    Other(u32),
}

impl Node {
    pub(crate) fn is_whiteout(&self) -> bool {
        matches!(self.kind, NodeKind::Whiteout)
    }
}

pub(crate) type View = BTreeMap<String, Node>;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct FilesystemChange {
    pub(crate) path: String,
    pub(crate) kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) old_path: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct DiffDocument {
    pub(crate) base: String,
    pub(crate) source: String,
    pub(crate) changes: Vec<FilesystemChange>,
}

pub(crate) fn same_file_bytes(left: &Path, right: &Path) -> io::Result<bool> {
    if left == right {
        return Ok(true);
    }
    let mut left = BufReader::new(File::open(left)?);
    let mut right = BufReader::new(File::open(right)?);
    loop {
        let a = left.fill_buf()?;
        let b = right.fill_buf()?;
        let count = a.len().min(b.len());
        if count == 0 {
            return Ok(a.is_empty() && b.is_empty());
        }
        if a[..count] != b[..count] {
            return Ok(false);
        }
        left.consume(count);
        right.consume(count);
    }
}

pub(crate) fn equivalent(left: Option<&Node>, right: Option<&Node>) -> bool {
    match (left, right) {
        (None, None) => true,
        (Some(left), Some(right)) => {
            if left.mode != right.mode
                || left.kind != right.kind
                || left.opaque != right.opaque
                || left.redirect != right.redirect
                || left.metacopy != right.metacopy
            {
                return false;
            }
            // Child changes already have their own paths. Ignore parent size and mtime.
            if left.kind == NodeKind::Dir {
                return true;
            }
            if left.size != right.size {
                return false;
            }
            if left.mtime_sec == right.mtime_sec && left.mtime_nsec == right.mtime_nsec {
                return true;
            }
            // Overlayfs metacopy files carry metadata only without data blocks.
            if left.kind == NodeKind::File
                && !left.metacopy
                && let (Some(left_source), Some(right_source)) = (&left.source, &right.source)
            {
                return same_file_bytes(left_source, right_source).unwrap_or(false);
            }
            false
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    fn file_node(path: &Path, size: u64, mtime_sec: i64, metacopy: bool) -> Node {
        Node {
            mode: 0o644,
            size,
            mtime_sec,
            mtime_nsec: 0,
            inode: 1,
            kind: NodeKind::File,
            source: Some(path.to_path_buf()),
            opaque: false,
            redirect: None,
            metacopy,
        }
    }

    #[test]
    fn equivalent_compares_bytes_when_mtime_differs() {
        let dir = tempdir().unwrap();
        let a = dir.path().join("a.txt");
        let b = dir.path().join("b.txt");
        let c = dir.path().join("c.txt");
        fs::write(&a, b"hello world").unwrap();
        fs::write(&b, b"hello world").unwrap();
        fs::write(&c, b"hello worl!").unwrap();

        let na = file_node(&a, 11, 100, false);
        let nb = file_node(&b, 11, 200, false);
        let nc = file_node(&c, 11, 200, false);

        assert!(equivalent(Some(&na), Some(&nb)));
        assert!(!equivalent(Some(&na), Some(&nc)));

        let ma = file_node(&a, 11, 100, true);
        let mb = file_node(&b, 11, 200, true);
        assert!(!equivalent(Some(&ma), Some(&mb)));
    }
}
