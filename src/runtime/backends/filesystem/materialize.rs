use super::*;
use std::os::fd::AsRawFd;

fn sync_filesystem(path: &Path) -> Result<(), BackendError> {
    let file = fs::File::open(path).map_err(error)?;
    if unsafe { libc::syncfs(file.as_raw_fd()) } != 0 {
        return Err(error(std::io::Error::last_os_error()));
    }
    Ok(())
}

impl FilesystemBackend {
    pub(super) fn materialize_authority(&self, id: &str) -> Result<FilesystemResult, BackendError> {
        let environment = Self::resolve_environment(&*self.lock()?, id)?;
        let mounts = environment
            .mounts
            .values()
            .filter(|mount| !self.config.unpublished_targets.contains(&mount.target));
        for mount in mounts.clone() {
            let package = environment.root.join(format!(
                "publication-{}",
                short_hash(&mount.target.display().to_string())
            ));
            if !package.join("ready").exists() {
                if package.exists() {
                    remove_directory_force(&package)?;
                }
                fs::create_dir(&package).map_err(error)?;
                let mut selected = BTreeMap::<String, bool>::new();
                for layer in mount
                    .lower
                    .iter()
                    .map(|layer| mount.layer_upper(layer))
                    .chain(std::iter::once(mount.upper.clone()))
                {
                    for (path, node) in read_layer_if_exists(&layer)? {
                        // Later copy-ups cannot narrow an earlier opaque/redirect subtree.
                        *selected.entry(path).or_default() |=
                            node.opaque || node.redirect.is_some();
                    }
                }
                let view = package.join("view");
                fs::create_dir(&view).map_err(error)?;
                let mut lowers = self.launch_lowers(mount);
                lowers.push(mount.upper.clone());
                overlay_mount::export(lowers, view, package, selected)?;
            }
        }
        // Export all affected mounts before changing any host lower.
        // Keep receipts so a partial publication can retry.
        for mount in mounts {
            let package = environment.root.join(format!(
                "publication-{}",
                short_hash(&mount.target.display().to_string())
            ));
            let destination = mount.base.as_deref().unwrap_or(&mount.target);
            publish(destination, &package)?;
            sync_filesystem(destination)?;
        }
        // Keep the old uppers and package until the next generation is ready.
        let mut next = environment.clone();
        next.root =
            self.environments_root()
                .join(format!("{}-task-{}", environment.id, now_nanos()));
        next.base_snapshot_id = None;
        next.parent_snapshot_id = None;
        next.marks.clear();
        for mount in next.mounts.values_mut() {
            mount.lower.clear();
            let volume = next.root.join(&mount.layer_key);
            if self.uses_btrfs_storage() {
                let parent = volume.parent().ok_or_else(|| {
                    BackendError::new(format!(
                        "materialized volume has no parent: {}",
                        volume.display()
                    ))
                })?;
                fs::create_dir_all(parent).map_err(error)?;
                self.btrfs_create(&volume)?;
            }
            mount.upper = volume.join("upper");
            mount.work = volume.join("work");
        }
        Self::prepare_mount_dirs(&next.mounts.values().cloned().collect::<Vec<_>>())?;
        // Retain the old generation before installing the next generation. Its receipts
        // let a retry skip exporting the already-modified host.
        let mut state = self.lock()?;
        self.retain_retired_root(&mut state, &environment.root)?;
        state.environments.insert(next.id.clone(), next);
        // GC failure after commit must not trigger publication of a new delta.
        let garbage = self.refresh_references(&mut state)?;
        let referenced = Self::root_referenced(&state, &environment.root);
        drop(state);
        if let Err(failure) = self.schedule_gc(garbage) {
            eprintln!("filesystem: publication succeeded; deferred snapshot cleanup: {failure}");
        } else if !referenced {
            if let Err(failure) = self.retire_path(&environment.root) {
                eprintln!("filesystem: publication succeeded; retained old root: {failure}");
            }
        }
        let mut result = FilesystemResult::default();
        result.confirmation.published = true;
        Ok(result)
    }
}

use rustix::fs::{
    self as at, AtFlags, Dir, FileType, Mode, OFlags, ResolveFlags, Stat, Timestamps,
};
use rustix::io::Errno;
use rustix::process::{Gid, Uid};
use serde::{Deserialize, Serialize};
use std::collections::HashMap as DirectoryMap;
use std::ffi::{CStr, OsStr, OsString};
use std::io::{self, BufRead, BufReader, Write};
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt;

const PIN_DIR: OFlags = OFlags::PATH.union(OFlags::DIRECTORY).union(OFlags::CLOEXEC);
const WITHIN_MOUNT: ResolveFlags = ResolveFlags::NO_SYMLINKS.union(ResolveFlags::NO_XDEV);

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Node {
    Absent,
    Directory { mode: u32, subtree: bool },
    File { mode: u32, data: String },
    Symlink { link: OsString },
}

#[derive(Serialize, Deserialize)]
struct RootMode {
    mode: u32,
}

fn validate_path(path: &str) -> Result<(), BackendError> {
    if path
        .split('/')
        .any(|component| matches!(component, "" | "." | ".."))
    {
        return Err(BackendError::new(format!(
            "invalid relative publication path: {path}"
        )));
    }
    Ok(())
}

fn proc_fd(fd: &OwnedFd) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", fd.as_raw_fd()))
}

fn list(dir: &OwnedFd) -> Result<Vec<OsString>, BackendError> {
    let mut names = Vec::new();
    let readable = at::openat(
        dir,
        ".",
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(error)?;
    for entry in Dir::new(readable).map_err(error)? {
        let entry = entry.map_err(error)?;
        let name = entry.file_name().to_bytes();
        if name != b"." && name != b".." {
            names.push(OsStr::from_bytes(name).to_owned());
        }
    }
    names.sort_unstable();
    Ok(names)
}

fn stat(dir: &OwnedFd, name: &OsStr) -> Result<Option<Stat>, BackendError> {
    match at::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) => Ok(Some(stat)),
        Err(Errno::NOENT) => Ok(None),
        Err(failure) => Err(error(failure)),
    }
}

pub(super) fn export(
    root: &Path,
    package: &Path,
    selection: BTreeMap<String, bool>,
) -> Result<(), BackendError> {
    let root = at::open(root, PIN_DIR | OFlags::NOFOLLOW, Mode::empty()).map_err(error)?;
    let data = package.join("data");
    fs::create_dir(&data).map_err(error)?;
    let mut nodes = BTreeMap::new();
    for (path, subtree) in selection {
        validate_path(&path)?;
        let (parent, name) = path.rsplit_once('/').unwrap_or((".", &path));
        let dir = match at::openat2(&root, parent, PIN_DIR, Mode::empty(), WITHIN_MOUNT) {
            Ok(dir) => dir,
            // A higher layer can replace an ancestor of an earlier delta with a symlink or file.
            Err(Errno::NOENT | Errno::NOTDIR | Errno::LOOP) => continue,
            Err(failure) => return Err(error(failure)),
        };
        export_node(&dir, OsStr::new(name), &path, subtree, &data, &mut nodes)?;
    }
    let root_mode = RootMode {
        mode: at::fstat(&root).map_err(error)?.st_mode & 0o7777,
    };
    save(package, "nodes.json", &nodes)?;
    save(package, "root.json", &root_mode)?;
    save(package, "ready", &true)
}

fn export_node(
    dir: &OwnedFd,
    name: &OsStr,
    path: &str,
    subtree: bool,
    data: &Path,
    nodes: &mut BTreeMap<String, Node>,
) -> Result<(), BackendError> {
    if let Some(node) = nodes.get(path) {
        if !matches!(node, Node::Directory { subtree: false, .. }) || !subtree {
            return Ok(());
        }
    }
    let node = match stat(dir, name)? {
        None => Node::Absent,
        Some(info) => {
            let mode = info.st_mode & 0o7777;
            match FileType::from_raw_mode(info.st_mode) {
                FileType::Directory => Node::Directory { mode, subtree },
                FileType::RegularFile if info.st_nlink == 1 => {
                    let fd = at::openat2(
                        dir,
                        name,
                        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NONBLOCK,
                        Mode::empty(),
                        WITHIN_MOUNT,
                    )
                    .map_err(error)?;
                    let mut file = fs::File::from(fd);
                    let info = file.metadata().map_err(error)?;
                    if !info.is_file() || info.nlink() != 1 {
                        return Err(limitation("changed source type or link count", path));
                    }
                    let index = nodes.len().to_string();
                    io::copy(
                        &mut file,
                        &mut fs::File::create(data.join(&index)).map_err(error)?,
                    )
                    .map_err(error)?;
                    Node::File { mode, data: index }
                }
                FileType::RegularFile => return Err(limitation("hard-linked source", path)),
                FileType::Symlink => Node::Symlink {
                    link: OsStr::from_bytes(
                        at::readlinkat(dir, name, Vec::new())
                            .map_err(error)?
                            .to_bytes(),
                    )
                    .to_owned(),
                },
                _ => return Err(limitation("special file", path)),
            }
        }
    };
    let recurse = matches!(node, Node::Directory { subtree: true, .. });
    nodes.insert(path.to_owned(), node);
    if recurse {
        let child = at::openat2(dir, name, PIN_DIR, Mode::empty(), WITHIN_MOUNT).map_err(error)?;
        for name in list(&child)? {
            let relative = name
                .to_str()
                .ok_or_else(|| limitation("non-UTF-8 directory entry in source", path))?;
            export_node(
                &child,
                &name,
                &format!("{path}/{relative}"),
                true,
                data,
                nodes,
            )?;
        }
    }
    Ok(())
}

fn save(package: &Path, name: &str, value: &impl Serialize) -> Result<(), BackendError> {
    let mut temporary = tempfile::NamedTempFile::new_in(package).map_err(error)?;
    serde_json::to_writer(temporary.as_file_mut(), value).map_err(error)?;
    temporary.persist(package.join(name)).map_err(error)?;
    Ok(())
}

fn load<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T, BackendError> {
    let file = fs::File::open(path).map_err(error)?;
    serde_json::from_reader(BufReader::new(file)).map_err(error)
}

fn limitation(reason: &str, path: &str) -> BackendError {
    BackendError::new(format!(
        "materialization capability limitation: {reason} {path}"
    ))
}

#[derive(Default, Deserialize)]
struct Receipts {
    paths: BTreeSet<String>,
    modes: BTreeSet<String>,
    published: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ReceiptKind {
    Path,
    Mode,
    Published,
}

fn read_receipts(package: &Path) -> Result<(Receipts, fs::File), BackendError> {
    let legacy = package.join("receipts.json");
    let mut receipts = if legacy.try_exists().map_err(error)? {
        load(&legacy)?
    } else {
        Receipts::default()
    };
    let log = fs::OpenOptions::new()
        .read(true)
        .append(true)
        .create(true)
        .open(package.join("receipts.jsonl"))
        .map_err(error)?;
    let mut reader = BufReader::new(&log);
    let mut line = Vec::new();
    let mut offset = 0;
    while reader.read_until(b'\n', &mut line).map_err(error)? != 0 {
        if line.last() != Some(&b'\n') {
            log.set_len(offset).map_err(error)?;
            break;
        }
        let record: (ReceiptKind, Option<String>) = serde_json::from_slice(&line).map_err(error)?;
        match record {
            (ReceiptKind::Path, Some(path)) => {
                receipts.paths.insert(path);
            }
            (ReceiptKind::Mode, Some(path)) => {
                receipts.modes.insert(path);
            }
            (ReceiptKind::Published, None) => receipts.published = true,
            _ => return Err(BackendError::new("invalid publication receipt")),
        }
        offset += line.len() as u64;
        line.clear();
    }
    Ok((receipts, log))
}

fn record(log: &mut fs::File, kind: ReceiptKind, path: Option<&str>) -> Result<(), BackendError> {
    let mut line = serde_json::to_vec(&(kind, path)).map_err(error)?;
    line.push(b'\n');
    log.write_all(&line).map_err(error)
}

pub(super) fn publish(root: &Path, package: &Path) -> Result<(), BackendError> {
    let (receipts, mut log) = read_receipts(package)?;
    if receipts.published {
        return Ok(());
    }
    let nodes: BTreeMap<String, Node> = load(&package.join("nodes.json"))?;
    let mode: RootMode = load(&package.join("root.json"))?;
    let mut ordered: Vec<_> = nodes.iter().collect();
    ordered.sort_by_key(|(path, _)| (path.bytes().filter(|byte| *byte == b'/').count(), *path));
    for (path, _) in &ordered {
        validate_path(path)?;
    }
    // O_PATH permits using searchable directories with no read permission. All paths below the
    // root are resolved without following symlinks or crossing into nested mounts.
    let root = at::openat2(
        at::CWD,
        root,
        PIN_DIR,
        Mode::empty(),
        ResolveFlags::NO_SYMLINKS,
    )
    .map_err(error)?;
    let mut publication = HostPublication {
        directories: DirectoryMap::new(),
    };
    let applied = (|| {
        for &(path, node) in &ordered {
            if receipts.paths.contains(path) {
                continue;
            }
            let (dir, name) = publication.parent(&root, path, true)?;
            publication.apply(&dir, name, path, node, &nodes, package)?;
            record(&mut log, ReceiptKind::Path, Some(path))?;
        }
        Ok::<_, BackendError>(())
    })();
    let restored = publication.restore_times();
    applied?;
    restored?;
    ordered.sort_by_key(|(path, _)| {
        (
            std::cmp::Reverse(path.bytes().filter(|byte| *byte == b'/').count()),
            *path,
        )
    });
    for (path, node) in ordered {
        if let Node::Directory { mode, .. } = node
            && !receipts.modes.contains(path)
        {
            let target = at::openat2(&root, path.as_str(), PIN_DIR, Mode::empty(), WITHIN_MOUNT)
                .map_err(error)?;
            at::chmod(proc_fd(&target), Mode::from_raw_mode(*mode)).map_err(error)?;
            record(&mut log, ReceiptKind::Mode, Some(path))?;
        }
    }
    if !receipts.modes.contains("") {
        at::chmod(proc_fd(&root), Mode::from_raw_mode(mode.mode)).map_err(error)?;
        record(&mut log, ReceiptKind::Mode, Some(""))?;
    }
    record(&mut log, ReceiptKind::Published, None)
}

struct HostPublication {
    directories: DirectoryMap<(u64, u64), (OwnedFd, Timestamps)>,
}

impl HostPublication {
    fn remember(&mut self, dir: &OwnedFd) -> Result<(), BackendError> {
        let info = at::fstat(dir).map_err(error)?;
        if let std::collections::hash_map::Entry::Vacant(entry) =
            self.directories.entry((info.st_dev, info.st_ino))
        {
            entry.insert((dir.try_clone().map_err(error)?, timestamps(&info)));
        }
        Ok(())
    }

    fn restore_times(&mut self) -> Result<(), BackendError> {
        let mut result = Ok(());
        for (_, (fd, times)) in self.directories.drain() {
            if let Err(failure) = at::utimensat(at::CWD, proc_fd(&fd), &times, AtFlags::empty()) {
                result = Err(error(failure));
            }
        }
        result
    }

    fn parent<'a>(
        &mut self,
        root: &OwnedFd,
        path: &'a str,
        create: bool,
    ) -> Result<(OwnedFd, &'a OsStr), BackendError> {
        let (parent, name) = path.rsplit_once('/').unwrap_or(("", path));
        let mut dir = root.try_clone().map_err(error)?;
        for component in parent.split('/').filter(|component| !component.is_empty()) {
            dir = match at::openat2(&dir, component, PIN_DIR, Mode::empty(), WITHIN_MOUNT) {
                Ok(child) => child,
                Err(Errno::NOENT | Errno::NOTDIR | Errno::LOOP) if create => {
                    self.remove(&dir, OsStr::new(component))?;
                    self.remember(&dir)?;
                    at::mkdirat(&dir, component, Mode::from_raw_mode(0o777)).map_err(error)?;
                    at::openat2(&dir, component, PIN_DIR, Mode::empty(), WITHIN_MOUNT)
                        .map_err(error)?
                }
                Err(failure) => return Err(error(failure)),
            };
        }
        Ok((dir, OsStr::new(name)))
    }

    fn remove(&mut self, dir: &OwnedFd, name: &OsStr) -> Result<(), BackendError> {
        let Some(info) = stat(dir, name)? else {
            return Ok(());
        };
        self.remember(dir)?;
        let flags = if FileType::from_raw_mode(info.st_mode) == FileType::Directory {
            let child =
                at::openat2(dir, name, PIN_DIR, Mode::empty(), WITHIN_MOUNT).map_err(error)?;
            for entry in list(&child)? {
                self.remove(&child, &entry)?;
            }
            AtFlags::REMOVEDIR
        } else {
            AtFlags::empty()
        };
        at::unlinkat(dir, name, flags).map_err(error)
    }

    fn apply(
        &mut self,
        dir: &OwnedFd,
        name: &OsStr,
        path: &str,
        node: &Node,
        nodes: &BTreeMap<String, Node>,
        package: &Path,
    ) -> Result<(), BackendError> {
        let old = stat(dir, name)?;
        let kind = old
            .as_ref()
            .map(|info| FileType::from_raw_mode(info.st_mode));
        match node {
            Node::Absent => self.remove(dir, name)?,
            Node::Directory { subtree, .. } => {
                if kind != Some(FileType::Directory) {
                    self.remove(dir, name)?;
                    self.remember(dir)?;
                    at::mkdirat(dir, name, Mode::from_raw_mode(0o700)).map_err(error)?;
                }
                if *subtree {
                    let child = at::openat2(dir, name, PIN_DIR, Mode::empty(), WITHIN_MOUNT)
                        .map_err(error)?;
                    for entry in list(&child)? {
                        if !entry
                            .to_str()
                            .is_some_and(|name| nodes.contains_key(&format!("{path}/{name}")))
                        {
                            self.remove(&child, &entry)?;
                        }
                    }
                }
            }
            Node::Symlink { link } => {
                if kind == Some(FileType::Symlink) {
                    if at::readlinkat(dir, name, Vec::new())
                        .map_err(error)?
                        .to_bytes()
                        != link.as_bytes()
                    {
                        return Err(limitation("replacing existing symlink attributes", path));
                    }
                } else {
                    self.remove(dir, name)?;
                    self.remember(dir)?;
                    at::symlinkat(link, dir, name).map_err(error)?;
                }
            }
            Node::File { mode, data } => {
                if Path::new(data).file_name() != Some(OsStr::new(data)) {
                    return Err(limitation("invalid publication data name", path));
                }
                let source = package.join("data").join(data);
                self.write_file(
                    dir,
                    name,
                    path,
                    old.filter(|_| kind == Some(FileType::RegularFile)),
                    &source,
                    *mode,
                )?;
            }
        }
        Ok(())
    }

    fn write_file(
        &mut self,
        dir: &OwnedFd,
        name: &OsStr,
        path: &str,
        old: Option<Stat>,
        source: &Path,
        mode: u32,
    ) -> Result<(), BackendError> {
        let mut input = fs::File::open(source).map_err(error)?;
        let mode = Mode::from_raw_mode(mode);
        let original = if let Some(old) = old {
            if old.st_nlink != 1 {
                return Err(limitation("hard-linked destination", path));
            }
            let fd = at::openat2(
                dir,
                name,
                OFlags::RDONLY | OFlags::NOATIME | OFlags::NONBLOCK | OFlags::CLOEXEC,
                Mode::empty(),
                WITHIN_MOUNT,
            )
            .map_err(error)?;
            let mut file = fs::File::from(fd);
            let info = at::fstat(&file).map_err(error)?;
            if FileType::from_raw_mode(info.st_mode) != FileType::RegularFile || info.st_nlink != 1
            {
                return Err(limitation("changed destination type or link count", path));
            }
            if equal(&mut file, &mut input).map_err(error)? {
                return at::fchmod(&file, mode).map_err(error);
            }
            use std::io::Seek;
            input.rewind().map_err(error)?;
            Some((file, info))
        } else {
            self.remove(dir, name)?;
            None
        };
        self.remember(dir)?;
        let parent = proc_fd(dir);
        let mut output = tempfile::Builder::new()
            .prefix(".ascout-publish-")
            .tempfile_in(&parent)
            .map_err(error)?;
        io::copy(&mut input, &mut output).map_err(error)?;
        if let Some((original, info)) = original {
            copy_attributes(&original, output.as_file(), &info)?;
        }
        at::fchmod(output.as_file(), mode).map_err(error)?;
        output.persist(parent.join(name)).map_err(error)?;
        Ok(())
    }
}

fn equal(left: &mut fs::File, right: &mut fs::File) -> io::Result<bool> {
    if left.metadata()?.len() != right.metadata()?.len() {
        return Ok(false);
    }
    let mut left = BufReader::new(left);
    let mut right = BufReader::new(right);
    loop {
        let lhs = left.fill_buf()?;
        let rhs = right.fill_buf()?;
        let len = lhs.len().min(rhs.len());
        if len == 0 {
            return Ok(lhs.len() == rhs.len());
        }
        if lhs[..len] != rhs[..len] {
            return Ok(false);
        }
        left.consume(len);
        right.consume(len);
    }
}

fn timestamps(info: &Stat) -> Timestamps {
    Timestamps {
        last_access: rustix::fs::Timespec {
            tv_sec: info.st_atime as _,
            tv_nsec: info.st_atime_nsec as _,
        },
        last_modification: rustix::fs::Timespec {
            tv_sec: info.st_mtime as _,
            tv_nsec: info.st_mtime_nsec as _,
        },
    }
}

fn xattr_names(file: &fs::File) -> Result<Vec<u8>, BackendError> {
    let mut names = vec![0; at::flistxattr_query(file).map_err(error)?];
    let length = at::flistxattr(file, names.as_mut_slice()).map_err(error)?;
    names.truncate(length);
    Ok(names)
}

fn copy_attributes(
    original: &fs::File,
    output: &fs::File,
    info: &Stat,
) -> Result<(), BackendError> {
    let current = at::fstat(output).map_err(error)?;
    if (current.st_uid, current.st_gid) != (info.st_uid, info.st_gid) {
        at::fchown(
            output,
            Some(Uid::from_raw(info.st_uid)),
            Some(Gid::from_raw(info.st_gid)),
        )
        .map_err(error)?;
    }
    let old_names = xattr_names(original)?;
    let new_names = xattr_names(output)?;
    let old_names: BTreeSet<_> = old_names.split_inclusive(|byte| *byte == 0).collect();
    for name in new_names.split_inclusive(|byte| *byte == 0) {
        if !old_names.contains(name) {
            at::fremovexattr(output, CStr::from_bytes_with_nul(name).map_err(error)?)
                .map_err(error)?;
        }
    }
    for name in old_names {
        let name = CStr::from_bytes_with_nul(name).map_err(error)?;
        let mut value = vec![0; at::fgetxattr_query(original, name).map_err(error)?];
        let length = at::fgetxattr(original, name, value.as_mut_slice()).map_err(error)?;
        at::fsetxattr(output, name, &value[..length], at::XattrFlags::empty()).map_err(error)?;
    }
    at::futimens(output, &timestamps(info)).map_err(error)
}
