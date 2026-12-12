use serde::Serialize;
use std::collections::{BTreeSet, HashMap};
use std::ffi::{CString, OsStr};
use std::fs::{self, File};
use std::io::{self, Read};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::{ffi::OsStrExt, fs::MetadataExt};
use std::path::{Path, PathBuf};

use super::util::is_cache_noise_path;


const CHANGES: u32 = libc::IN_CREATE
    | libc::IN_CLOSE_WRITE
    | libc::IN_MODIFY
    | libc::IN_MOVED_TO
    | libc::IN_MOVED_FROM
    | libc::IN_DELETE;

#[derive(Debug, Default, Serialize)]
pub(super) struct Writes {
    paths: BTreeSet<String>,
    truncated: bool,
}

impl Writes {
    pub(super) fn incomplete() -> Self {
        Self {
            truncated: true,
            ..Self::default()
        }
    }

    fn insert(&mut self, path: &Path) {
        let Some(path) = path.to_str() else {
            self.truncated = true;
            return;
        };
        self.paths.insert(path.to_owned());
    }
}

pub(super) struct Watch {
    scopes: Vec<(PathBuf, PathBuf)>,
    readers: Vec<Reader>,
    active: usize,
    overlap: bool,
    pre_writes: Option<Writes>,
}

impl Watch {
    pub(super) fn new() -> Self {
        Self {
            scopes: Vec::new(),
            readers: Vec::new(),
            active: 0,
            overlap: false,
            pre_writes: None,
        }
    }

    pub(super) fn begin(&mut self, scopes: Vec<(PathBuf, PathBuf)>) {
        if self.active == 0 {
            self.overlap = false;
            self.pre_writes = None;
            let root_changed = self.readers.iter().any(|reader| {
                fs::metadata(&reader.path)
                    .ok()
                    .zip(reader.root.metadata().ok())
                    .is_none_or(|(path, fd)| (path.dev(), path.ino()) != (fd.dev(), fd.ino()))
            });
            if self.scopes != scopes || root_changed || self.readers.len() != scopes.len() {
                self.readers = scopes
                    .iter()
                    .filter_map(|(upper, target)| Reader::new(upper, target).ok())
                    .collect();
                self.scopes = scopes;
            }
            for reader in &mut self.readers {
                // Idle events are useful for maintaining watches, not for attribution.
                reader.drain();
            }
        } else {
            self.overlap = true;
        }
        self.active += 1;
    }

    fn drain_current(&mut self) -> Writes {
        if self.overlap || self.readers.is_empty() {
            return Writes::incomplete();
        }
        let mut result = Writes::default();
        result.truncated = self.readers.len() != self.scopes.len();
        for reader in &mut self.readers {
            let writes = reader.drain();
            result.truncated |= writes.truncated;
            for path in writes.paths {
                result.insert(Path::new(&path));
            }
        }
        result
    }

    pub(super) fn rotate_write_epoch(&mut self) {
        // Drains inotify readers without mutating self.active or self.overlap.
        let drained = self.drain_current();
        if let Some(existing) = &mut self.pre_writes {
            existing.truncated |= drained.truncated;
            existing.paths.extend(drained.paths);
        } else {
            self.pre_writes = Some(drained);
        }
    }

    pub(super) fn finish_epochs(&mut self) -> (Writes, Option<Writes>) {
        self.active -= 1;
        let current = self.drain_current();
        let Some(pre) = self.pre_writes.take() else {
            return (current, None);
        };
        if self.overlap || self.readers.is_empty() {
            return (Writes::incomplete(), Some(Writes::incomplete()));
        }
        let mut total = Writes {
            paths: pre.paths,
            truncated: pre.truncated || current.truncated,
        };
        total.paths.extend(current.paths.iter().cloned());
        (total, Some(current))
    }

    #[allow(dead_code)]
    pub(super) fn finish(&mut self) -> Writes {
        self.finish_epochs().0
    }
}

struct Reader {
    path: PathBuf,
    target: PathBuf,
    root: File,
    queue: File,
    directories: HashMap<i32, PathBuf>,
    incomplete: bool,
}

impl Reader {
    fn new(path: &Path, target: &Path) -> io::Result<Self> {
        let root = File::open(path)?;
        let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let mut reader = Self {
            path: path.into(),
            target: target.into(),
            root,
            queue: unsafe { File::from_raw_fd(fd) },
            directories: HashMap::new(),
            incomplete: false,
        };
        let mut baseline = Writes::default();
        reader.scan(PathBuf::new(), &mut baseline);
        reader.incomplete |= baseline.truncated;
        Ok(reader)
    }

    fn open(&self, path: &Path) -> io::Result<File> {
        let name = CString::new(if path.as_os_str().is_empty() {
            b"."
        } else {
            path.as_os_str().as_bytes()
        })?;
        // Resolve inside the trusted upper even if an observed directory was replaced by a symlink.
        let how = [
            (libc::O_DIRECTORY | libc::O_CLOEXEC | libc::O_PATH) as u64,
            0,
            0x08 | 0x04,
        ];
        let fd = unsafe {
            libc::syscall(
                libc::SYS_openat2,
                self.root.as_raw_fd(),
                name.as_ptr(),
                &how,
                std::mem::size_of_val(&how),
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(unsafe { File::from_raw_fd(fd as i32) })
    }

    fn scan(&mut self, relative: PathBuf, output: &mut Writes) {
        let mut pending = vec![relative];
        while let Some(path) = pending.pop() {
            if is_cache_noise_path(&path) {
                continue;
            }
            let Ok(directory) = self.open(&path) else {
                output.truncated = true;
                continue;
            };
            let name = CString::new(format!("/proc/self/fd/{}", directory.as_raw_fd())).unwrap();
            let wd = unsafe {
                libc::inotify_add_watch(
                    self.queue.as_raw_fd(),
                    name.as_ptr(),
                    CHANGES | libc::IN_ONLYDIR | libc::IN_DELETE_SELF | libc::IN_MOVE_SELF,
                )
            };
            if wd < 0 {
                self.incomplete = true;
                continue;
            }
            if self.directories.insert(wd, path.clone()).as_ref() == Some(&path) {
                continue;
            }
            let Ok(entries) = fs::read_dir(name.to_str().unwrap()) else {
                self.incomplete = true;
                continue;
            };
            for entry in entries {
                let Ok((entry, kind)) =
                    entry.and_then(|entry| entry.file_type().map(|kind| (entry, kind)))
                else {
                    output.truncated = true;
                    continue;
                };
                let child = path.join(entry.file_name());
                if kind.is_dir() {
                    pending.push(child);
                } else {
                    self.record(&child, output);
                }
            }
        }
    }

    fn record(&self, path: &Path, output: &mut Writes) {
        if is_cache_noise_path(path) {
            return;
        }
        output.insert(&self.target.join(path));
    }

    fn drain(&mut self) -> Writes {
        let mut result = Writes::default();
        let mut created = BTreeSet::new();
        let mut moved = HashMap::new();
        let mut buffer = [0_u8; 16 * 1024];
        loop {
            let count = match self.queue.read(&mut buffer) {
                Ok(count) => count,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    result.truncated |= self.incomplete;
                    return result;
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            };
            let mut bytes = &buffer[..count];
            while let Some(header) = bytes.get(..16) {
                let word = |start| u32::from_ne_bytes(header[start..start + 4].try_into().unwrap());
                let (wd, mask, cookie, length) =
                    (word(0) as i32, word(4), word(8), word(12) as usize);
                let Some(name) = bytes.get(16..16 + length) else {
                    break;
                };
                bytes = &bytes[16 + length..];
                if mask & libc::IN_Q_OVERFLOW != 0 {
                    self.incomplete = true;
                } else if mask & libc::IN_IGNORED != 0 {
                    self.directories.remove(&wd);
                } else if let Some(dir) = self.directories.get(&wd) {
                    if mask & (libc::IN_DELETE_SELF | libc::IN_MOVE_SELF) != 0
                        && dir.as_os_str().is_empty()
                    {
                        self.incomplete = true;
                    }
                    let name = name.split(|byte| *byte == 0).next().unwrap_or_default();
                    if name.is_empty() {
                        continue;
                    }
                    let path = dir.join(OsStr::from_bytes(name));
                    if mask & libc::IN_ISDIR != 0 {
                        if mask & (libc::IN_DELETE | libc::IN_MOVED_FROM) != 0 {
                            // Descendants can have moved outside the mount or lost their names.
                            result.truncated = true;
                            self.directories.retain(|wd, dir| {
                                if !dir.starts_with(&path) {
                                    return true;
                                }
                                unsafe { libc::inotify_rm_watch(self.queue.as_raw_fd(), *wd) };
                                false
                            });
                        }
                        if mask & (libc::IN_CREATE | libc::IN_MOVED_TO) != 0 {
                            self.scan(path, &mut result);
                        }
                    } else {
                        self.record(&path, &mut result);
                        if mask & libc::IN_CREATE != 0 {
                            created.insert(path.clone());
                        }
                        if mask & libc::IN_MOVED_FROM != 0 && created.remove(&path) {
                            moved.insert(cookie, path);
                        }
                        if mask & libc::IN_MOVED_TO != 0
                            && let Some(old) = moved.remove(&cookie)
                        {
                            if let Some(old) = self.target.join(old).to_str() {
                                result.paths.remove(old);
                            }
                        }
                    }
                }
            }
        }
        self.incomplete = true;
        result.truncated = true;
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn watch_rotate_write_epoch_splits_pre_and_post_including_same_path() {
        let dir = tempfile::tempdir().unwrap();
        let upper = dir.path().join("upper");
        fs::create_dir_all(&upper).unwrap();
        let mut watch = Watch::new();
        watch.begin(vec![(upper.clone(), PathBuf::from("/workspace"))]);

        fs::write(upper.join("app.py"), "v1").unwrap();
        fs::write(upper.join("pre.txt"), "a").unwrap();
        watch.rotate_write_epoch();

        fs::write(upper.join("app.py"), "v2").unwrap();
        fs::write(upper.join("post.txt"), "b").unwrap();

        let (total, post) = watch.finish_epochs();
        assert!(!total.truncated);
        assert!(total.paths.contains("/workspace/app.py"));
        assert!(total.paths.contains("/workspace/pre.txt"));
        assert!(total.paths.contains("/workspace/post.txt"));

        let post = post.expect("post_fork writes");
        assert!(!post.truncated);
        assert!(post.paths.contains("/workspace/app.py"));
        assert!(post.paths.contains("/workspace/post.txt"));
        assert!(!post.paths.contains("/workspace/pre.txt"));
    }

    #[test]
    fn watch_overlap_marks_post_epoch_incomplete_fail_closed() {
        let dir = tempfile::tempdir().unwrap();
        let upper = dir.path().join("upper");
        fs::create_dir_all(&upper).unwrap();
        let mut watch = Watch::new();
        watch.begin(vec![(upper.clone(), PathBuf::from("/workspace"))]);
        watch.rotate_write_epoch();
        watch.begin(vec![(upper.clone(), PathBuf::from("/workspace"))]);
        let (total, post) = watch.finish_epochs();
        assert!(total.truncated);
        assert!(post.expect("post_fork").truncated);
    }
}
