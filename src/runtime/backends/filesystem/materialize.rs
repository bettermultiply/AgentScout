use super::*;

#[cfg(test)]
mod tests;
use crate::protocol::contract::{MaterializationConflict, MaterializationResolution};
use rustix::fs::{self as at, AtFlags, Dir, FileType, Mode, OFlags, ResolveFlags, Stat};
use rustix::io::Errno;
use rustix::process::{Gid, Uid};
use std::borrow::Cow;
use std::ffi::{OsStr, OsString};
use std::io::{self, BufRead, BufReader};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::sync::atomic::AtomicBool;

const PIN_DIR: OFlags = OFlags::PATH.union(OFlags::DIRECTORY).union(OFlags::CLOEXEC);
const WITHIN_MOUNT: ResolveFlags = ResolveFlags::NO_SYMLINKS.union(ResolveFlags::NO_XDEV);

type Timestamp = (i64, i64);

pub(super) fn generation_start() -> Result<Timestamp, BackendError> {
    fn now() -> Result<Timestamp, BackendError> {
        let mut time = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        sys_mount::check(unsafe { libc::clock_gettime(libc::CLOCK_REALTIME_COARSE, &mut time) })
            .map_err(error)?;
        Ok((time.tv_sec, time.tv_nsec))
    }
    let start = now()?;
    loop {
        let current = now()?;
        if current > start {
            return Ok(current);
        }
        thread::sleep(std::time::Duration::from_micros(250));
    }
}

impl FilesystemBackend {
    pub(super) fn materialize_authority(
        &self,
        id: &str,
        resolution: MaterializationResolution,
    ) -> Result<FilesystemResult, BackendError> {
        let _writeback = self.writeback.lock().map_err(error)?;
        let environment = {
            let mut state = self.lock()?;
            let environment = state
                .environments
                .get_mut(id)
                .ok_or_else(|| BackendError::new("unknown filesystem environment"))?;
            environment.writeback_pending = true;
            environment.clone()
        };
        let mut result = FilesystemResult::default();
        if resolution != MaterializationResolution::Discard {
            // Mount the read-only authority views in a dedicated thread. The live host
            // remains visible at the original paths in this namespace.
            let view_root = tempfile::tempdir_in(&self.config.state_directory).map_err(error)?;
            result.materialization_conflicts = thread::scope(|scope| {
                scope
                    .spawn(|| self.writeback(&environment, view_root.path(), resolution))
                    .join()
                    .map_err(|_| BackendError::new("writeback thread panicked"))?
            })?;
            if !result.materialization_conflicts.is_empty() {
                return Ok(result);
            }
        }
        let mut next = environment.clone();
        next.root =
            self.environments_root()
                .join(format!("{}-task-{}", environment.id, now_nanos()));
        next.base_snapshot_id = None;
        next.writeback_pending = false;
        next.parent_snapshot_id = None;
        next.marks.clear();
        let prepared = (|| {
            for mount in next.mounts.values_mut() {
                mount.lower.clear();
                let volume = next.root.join(&mount.layer_key);
                fs::create_dir_all(volume.parent().unwrap()).map_err(error)?;
                self.btrfs_create(&volume)?;
                mount.upper = volume.join("upper");
                mount.work = volume.join("work");
                let host = fs::metadata(&mount.target).map_err(error)?;
                mount.root_permissions = (host.mode(), host.uid(), host.gid());
            }
            Self::prepare_mount_dirs(&next.mounts.values().cloned().collect::<Vec<_>>())?;
            next.t0 = generation_start()?;
            Ok::<_, BackendError>(())
        })();
        if let Err(failure) = prepared {
            let _ = self.retire_path(&next.root);
            return Err(failure);
        }
        let mut state = self.lock()?;
        self.retain_retired_root(&mut state, &environment.root)?;
        state.environments.insert(next.id.clone(), next);
        let garbage = self.refresh_references(&mut state)?;
        let referenced = Self::root_referenced(&state, &environment.root);
        drop(state);
        if let Err(failure) = self.schedule_gc(garbage) {
            eprintln!("filesystem: deferred generation cleanup: {failure}");
        } else if !referenced && let Err(failure) = self.retire_path(&environment.root) {
            eprintln!("filesystem: retained old generation: {failure}");
        }
        result.confirmation.published = resolution != MaterializationResolution::Discard;
        result.materialization_discarded = resolution == MaterializationResolution::Discard;
        Ok(result)
    }

    fn writeback(
        &self,
        environment: &Environment,
        views: &Path,
        resolution: MaterializationResolution,
    ) -> Result<Vec<MaterializationConflict>, BackendError> {
        sys_mount::enter_mount_ns().map_err(error)?;
        let mut plans = Vec::new();
        let mut conflicts = Vec::new();
        for (index, mount) in environment.mounts.values().enumerate() {
            let lowers = self.launch_lowers(mount);
            let mut layer_paths = Vec::new();
            let mut layers = Vec::new();
            for path in lowers[1..].iter().chain(std::iter::once(&mount.upper)) {
                if path.try_exists().map_err(error)? {
                    layers.push(scan_layer(path, &overlay_attr)?);
                    layer_paths.push(path);
                }
            }
            let upper = fs::metadata(&mount.upper).map_err(error)?;
            let root_changed = (upper.mode(), upper.uid(), upper.gid()) != mount.root_permissions;
            if !root_changed && layers.iter().all(BTreeMap::is_empty) {
                continue;
            }
            let target = views.join(index.to_string());
            fs::create_dir(&target).map_err(error)?;
            // The OverlayFS view has its own superblock, even when its data is on Btrfs.
            let mut backing_layers = layer_paths
                .iter()
                .rev()
                .map(|path| sys_mount::open_dir_fd(path).map_err(error))
                .collect::<Result<Vec<_>, _>>()?;
            backing_layers.push(sys_mount::open_dir_fd(&mount.target).map_err(error)?);
            sys_mount::mount_overlay_fds(&backing_layers, None, &target).map_err(error)?;
            backing_layers.pop(); // Never clone from the live host lower layer.
            backing_layers.reverse(); // Match the scan order.
            let mut plan = Plan {
                root: open_root(&mount.target)?,
                authority: open_root(&target)?,
                backing_layers,
                reflink_enabled: AtomicBool::new(true),
                target: mount.target.clone(),
                entries: BTreeMap::new(),
                redirects: Vec::new(),
                conflicts: BTreeMap::new(),
                t0: environment.t0,
                directories: Mutex::default(),
                links: Mutex::default(),
            };
            if root_changed {
                plan.select(Path::new("."), false, None)?;
            }
            plan.select_layers(&layers)?;
            plan.check()?;
            conflicts.extend(plan.conflicts.iter().map(|(path, (reason, overwritable))| {
                MaterializationConflict {
                    path: plan.target.join(path).display().to_string(),
                    reason: reason.clone(),
                    overwritable: *overwritable,
                }
            }));
            plans.push(plan);
        }
        if !conflicts.is_empty()
            && (resolution == MaterializationResolution::Check
                || resolution == MaterializationResolution::Overwrite
                    && conflicts.iter().any(|conflict| !conflict.overwritable))
        {
            return Ok(conflicts);
        }
        for mut plan in plans {
            if resolution == MaterializationResolution::Skip {
                plan.skip_conflicts();
            }
            plan.apply()?;
        }
        Ok(Vec::new())
    }
}

fn open_root(path: &Path) -> Result<OwnedFd, BackendError> {
    at::openat2(
        at::CWD,
        path,
        PIN_DIR,
        Mode::empty(),
        ResolveFlags::NO_SYMLINKS,
    )
    .map_err(error)
}

fn open_relative(
    root: &OwnedFd,
    path: &Path,
    flags: OFlags,
) -> Result<Option<OwnedFd>, BackendError> {
    match at::openat2(
        root,
        path,
        flags | OFlags::CLOEXEC,
        Mode::empty(),
        WITHIN_MOUNT,
    ) {
        Ok(fd) => Ok(Some(fd)),
        Err(Errno::NOENT | Errno::NOTDIR | Errno::LOOP) => Ok(None),
        Err(failure) => Err(error(failure)),
    }
}

fn parent_path(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

fn parent(root: &OwnedFd, path: &Path) -> Result<Option<OwnedFd>, BackendError> {
    open_relative(root, parent_path(path), PIN_DIR)
}

fn name(path: &Path) -> &OsStr {
    path.file_name().unwrap_or(OsStr::new("."))
}

fn stat_at(dir: &OwnedFd, name: &OsStr) -> Result<Option<Stat>, BackendError> {
    match at::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) => Ok(Some(stat)),
        Err(Errno::NOENT) => Ok(None),
        Err(failure) => Err(error(failure)),
    }
}

fn stat(root: &OwnedFd, path: &Path) -> Result<Option<Stat>, BackendError> {
    parent(root, path)?.map_or(Ok(None), |dir| stat_at(&dir, name(path)))
}

fn children(root: &OwnedFd, path: &Path) -> Result<Vec<OsString>, BackendError> {
    let Some(fd) = open_relative(
        root,
        path,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOATIME,
    )?
    else {
        return Err(BackendError::new(format!(
            "directory changed during writeback scan: {}",
            path.display()
        )));
    };
    let mut names = Vec::new();
    for entry in Dir::new(fd).map_err(error)? {
        let entry = entry.map_err(error)?;
        let bytes = entry.file_name().to_bytes();
        if bytes != b"." && bytes != b".." {
            names.push(OsStr::from_bytes(bytes).to_owned());
        }
    }
    Ok(names)
}

fn kind(info: &Stat) -> FileType {
    FileType::from_raw_mode(info.st_mode)
}

fn ctime(info: &Stat) -> Timestamp {
    (info.st_ctime as i64, info.st_ctime_nsec as i64)
}

fn fingerprint(info: &Stat) -> (u64, u64, Timestamp) {
    (info.st_dev as u64, info.st_ino as u64, ctime(info))
}

fn is_dir(info: &Stat) -> bool {
    kind(info) == FileType::Directory
}

struct LayerEntry {
    kind: FileType,
    origin: Option<Vec<u8>>,
    whiteout: bool,
    opaque: bool,
    redirect: Option<PathBuf>,
}

type Layer = BTreeMap<PathBuf, LayerEntry>;

fn overlay_attr(path: &Path, attr: &str) -> Result<Option<Vec<u8>>, BackendError> {
    let attr = format!("trusted.overlay.{attr}");
    match at::lgetxattr_query(path, attr.as_str()) {
        Ok(length) => {
            let mut value = vec![0; length];
            let length = at::lgetxattr(path, attr.as_str(), value.as_mut_slice()).map_err(error)?;
            value.truncate(length);
            Ok(Some(value))
        }
        Err(Errno::NODATA | Errno::NOTSUP) => Ok(None),
        Err(failure) => Err(error(failure)),
    }
}

fn scan_layer(
    root: &Path,
    attr: &impl Fn(&Path, &str) -> Result<Option<Vec<u8>>, BackendError>,
) -> Result<Layer, BackendError> {
    fn walk(
        root: &Path,
        path: &Path,
        layer: &mut Layer,
        attr: &impl Fn(&Path, &str) -> Result<Option<Vec<u8>>, BackendError>,
    ) -> Result<(), BackendError> {
        for entry in fs::read_dir(root.join(path)).map_err(error)? {
            let entry = entry.map_err(error)?;
            let path = path.join(entry.file_name());
            let absolute = entry.path();
            let ty = entry.file_type().map_err(error)?;
            let kind = if ty.is_dir() {
                FileType::Directory
            } else if ty.is_file() {
                FileType::RegularFile
            } else if ty.is_symlink() {
                FileType::Symlink
            } else {
                FileType::from_raw_mode(entry.metadata().map_err(error)?.mode())
            };
            let whiteout = (ty.is_char_device() && entry.metadata().map_err(error)?.rdev() == 0)
                || (ty.is_file() && attr(&absolute, "whiteout")?.is_some());
            let opaque = ty.is_dir() && attr(&absolute, "opaque")?.as_deref() == Some(b"y");
            let redirect = if ty.is_dir() {
                attr(&absolute, "redirect")?
                    .map(|value| {
                        let redirect = PathBuf::from(OsString::from_vec(value));
                        let relative = redirect.strip_prefix("/").unwrap_or(&redirect);
                        if relative.as_os_str().is_empty()
                            || relative
                                .components()
                                .any(|part| !matches!(part, std::path::Component::Normal(_)))
                            || relative.as_os_str().as_bytes().contains(&0)
                            || (!redirect.is_absolute() && relative.components().count() != 1)
                        {
                            return Err(BackendError::new(format!(
                                "invalid OverlayFS redirect at {}",
                                absolute.display()
                            )));
                        }
                        Ok(redirect)
                    })
                    .transpose()?
            } else {
                None
            };
            layer.insert(
                path.clone(),
                LayerEntry {
                    kind,
                    origin: if whiteout {
                        None
                    } else {
                        attr(&absolute, "origin")?
                    },
                    whiteout,
                    opaque,
                    redirect,
                },
            );
            if ty.is_dir() {
                walk(root, &path, layer, attr)?;
            }
        }
        Ok(())
    }

    let mut layer = Layer::new();
    walk(root, Path::new(""), &mut layer, attr)?;
    Ok(layer)
}

// Translate a pathname for the next older layer. Relative redirects replace
// one component; an absolute redirect replaces the entire prefix.
fn lower_path<'a>(layer: &Layer, path: &'a Path) -> Option<Cow<'a, Path>> {
    let mut rewritten = None;
    let mut absolute = false;
    for prefix in path.ancestors().filter(|p| !p.as_os_str().is_empty()) {
        let Some(entry) = layer.get(prefix) else {
            continue;
        };
        if entry.whiteout || entry.opaque || (prefix != path && entry.kind != FileType::Directory) {
            return None;
        }
        if !absolute && let Some(redirect) = &entry.redirect {
            let suffix = rewritten
                .as_deref()
                .unwrap_or(path)
                .strip_prefix(prefix)
                .unwrap();
            let mut target = if let Ok(target) = redirect.strip_prefix("/") {
                absolute = true;
                target.to_owned()
            } else {
                prefix.parent().unwrap_or(Path::new("")).join(redirect)
            };
            if !suffix.as_os_str().is_empty() {
                target.push(suffix);
            }
            rewritten = Some(target);
        }
    }
    Some(rewritten.map_or(Cow::Borrowed(path), Cow::Owned))
}

enum LayerLookup<'a> {
    Sandbox(usize, PathBuf, &'a LayerEntry),
    Host(PathBuf),
    Hidden,
}

fn lookup_layers<'a>(layers: &'a [Layer], path: Cow<'_, Path>) -> LayerLookup<'a> {
    let mut path = path;
    for (index, layer) in layers.iter().enumerate().rev() {
        if let Some(entry) = layer.get(path.as_ref()) {
            return if entry.whiteout {
                LayerLookup::Hidden
            } else {
                LayerLookup::Sandbox(index, path.into_owned(), entry)
            };
        }
        let Some(lower) = lower_path(layer, &path) else {
            return LayerLookup::Hidden;
        };
        if let Cow::Owned(lower) = lower {
            path = Cow::Owned(lower);
        }
    }
    LayerLookup::Host(path.into_owned())
}

// An origin describes a copy-up from the next visible lower entry, not
// necessarily from the host. Never carry a handle through a replacement or
// a whiteout. Directories can also inherit a lower directory's redirect.
fn host_source<'a>(
    layers: &'a [Layer],
    index: usize,
    path: &Path,
    entry: &'a LayerEntry,
) -> Option<(PathBuf, Option<&'a [u8]>)> {
    let directory = entry.kind == FileType::Directory;
    if !directory && entry.origin.is_none() {
        return None;
    }
    let lower = lower_path(&layers[index], path)?;
    match lookup_layers(&layers[..index], lower) {
        LayerLookup::Sandbox(index, path, lower) if lower.kind == entry.kind => {
            let (source, origin) = host_source(layers, index, &path, lower)?;
            // A merged directory can inherit a different lower pathname even
            // without its own origin. This does not imply inode identity.
            if entry.origin.is_some() || entry.redirect.is_some() {
                Some((source, origin))
            } else {
                (directory && source != path).then_some((source, None))
            }
        }
        LayerLookup::Host(path) if entry.origin.is_some() || entry.redirect.is_some() => {
            Some((path, entry.origin.as_deref()))
        }
        _ => None,
    }
}

struct Entry {
    desired: Option<Stat>,
    observed: Option<Stat>,
    origin: Option<Vec<u8>>,
    backing_layer: Option<usize>,
    identical: bool,
}

struct Redirect {
    source: PathBuf,
    destination: PathBuf,
    observed: Vec<(PathBuf, Stat)>,
}

struct Plan {
    root: OwnedFd,
    authority: OwnedFd,
    backing_layers: Vec<OwnedFd>,
    reflink_enabled: AtomicBool,
    target: PathBuf,
    entries: BTreeMap<PathBuf, Entry>,
    redirects: Vec<Redirect>,
    conflicts: BTreeMap<PathBuf, (String, bool)>,
    t0: Timestamp,
    directories: Mutex<BTreeMap<PathBuf, Stat>>,
    links: Mutex<HashMap<(u64, u64), (Timestamp, Stat)>>,
}

impl Plan {
    fn select_layers(&mut self, layers: &[Layer]) -> Result<(), BackendError> {
        // Include hidden paths in the delta: they may have to be removed from
        // the host. Take existence and contents from the kernel's merged view.
        let mut paths = BTreeMap::new();
        for layer in layers {
            for (path, entry) in layer {
                // A lower barrier may still mask host children after a newer
                // layer recreates the directory; select both sides of that subtree.
                *paths.entry(path).or_insert(false) |=
                    entry.kind != FileType::Directory || entry.opaque || entry.redirect.is_some();
            }
        }
        for (path, mut subtree) in paths {
            let mut origin = None;
            let mut backing = None;
            if let LayerLookup::Sandbox(index, lookup, entry) =
                lookup_layers(layers, Cow::Borrowed(path))
            {
                backing = (lookup == *path).then_some(index);
                if let Some((source, handle)) = host_source(layers, index, &lookup, entry) {
                    if source == *path {
                        origin = handle.map(<[u8]>::to_vec);
                    } else if entry.kind == FileType::Directory {
                        if !self.redirects.iter().any(|redirect| {
                            path.strip_prefix(&redirect.destination)
                                .ok()
                                .is_some_and(|suffix| redirect.source.join(suffix) == source)
                        }) {
                            subtree = true;
                            self.redirects.push(Redirect {
                                source,
                                destination: path.clone(),
                                observed: Vec::new(),
                            });
                        }
                    }
                }
            }
            self.select(path, subtree, origin)?;
            if let Some(entry) = self.entries.get_mut(path) {
                entry.backing_layer = backing;
            }
        }
        Ok(())
    }

    fn select(
        &mut self,
        path: &Path,
        subtree: bool,
        origin: Option<Vec<u8>>,
    ) -> Result<(), BackendError> {
        let desired = stat(&self.authority, path)?;
        if desired
            .as_ref()
            .is_some_and(|info| matches!(kind(info), FileType::Socket | FileType::Fifo))
        {
            return Ok(());
        }
        let observed = stat(&self.root, path)?;
        let desired_dir = desired.as_ref().is_some_and(is_dir);
        let observed_dir = observed.as_ref().is_some_and(is_dir);
        self.entries.insert(
            path.to_owned(),
            Entry {
                desired,
                observed,
                origin,
                backing_layer: None,
                identical: false,
            },
        );
        if (subtree || !desired_dir) && observed_dir || subtree && desired_dir {
            let mut paths = BTreeSet::new();
            if observed_dir {
                paths.extend(children(&self.root, path)?);
            }
            if desired_dir {
                paths.extend(children(&self.authority, path)?);
            }
            for child in paths {
                self.select(&path.join(child), true, None)?;
            }
        }
        Ok(())
    }

    fn check(&mut self) -> Result<(), BackendError> {
        let directories = self.directories.get_mut().map_err(error)?;
        for (path, entry) in &mut self.entries {
            let parent = parent(&self.root, path)?
                .map(|dir| at::fstat(dir).map_err(error))
                .transpose()?;
            if let Some(info) = parent {
                directories
                    .entry(parent_path(path).to_owned())
                    .or_insert(info);
            }
            if let Some(info) = &entry.observed {
                let changed = ctime(info) >= self.t0;
                entry.identical = if changed {
                    identical_contents(&self.root, &self.authority, path, entry)?
                } else if is_dir(info) {
                    identical_directory(&self.root, &self.authority, path, entry)?
                } else {
                    false
                };
                if changed && !entry.identical {
                    self.conflicts.insert(
                        path.clone(),
                        ("host path changed since the task began".into(), true),
                    );
                }
            } else if entry.desired.is_some() {
                if entry.origin.is_some() {
                    self.conflicts.insert(
                        path.clone(),
                        ("host deleted or moved the original path".into(), true),
                    );
                } else if parent.is_some_and(|info| ctime(&info) >= self.t0) {
                    self.conflicts.insert(path.clone(), ("host parent changed since the task began and the destination is absent".into(), true));
                }
            } else {
                entry.identical = true;
            }
        }
        for redirect in &mut self.redirects {
            let source = &redirect.source;
            let Some(info) = stat(&self.root, source)?.filter(is_dir) else {
                self.conflicts.insert(
                    source.clone(),
                    (
                        "redirect source disappeared or is no longer a directory".into(),
                        false,
                    ),
                );
                continue;
            };
            Self::observe_redirect(&self.root, source, info, &mut redirect.observed)?;
            if redirect
                .observed
                .iter()
                .any(|(_, info)| ctime(info) >= self.t0)
                && self
                    .conflicts
                    .get(source)
                    .is_none_or(|(_, overwritable)| *overwritable)
            {
                let reason = format!(
                    "redirect source changed since the task began. Overwrite will move the host's current directory from {} to {} and overlay sandbox changes",
                    self.target.join(source).display(),
                    self.target.join(&redirect.destination).display(),
                );
                self.conflicts.insert(source.clone(), (reason, true));
            }
        }
        Ok(())
    }

    fn observe_redirect(
        root: &OwnedFd,
        path: &Path,
        info: Stat,
        observed: &mut Vec<(PathBuf, Stat)>,
    ) -> Result<(), BackendError> {
        observed.push((path.to_owned(), info));
        if is_dir(&info) {
            for name in children(root, path)? {
                let child = path.join(name);
                let info = stat(root, &child)?.ok_or_else(|| {
                    BackendError::new(format!(
                        "redirect source changed during preflight: {}",
                        child.display()
                    ))
                })?;
                Self::observe_redirect(root, &child, info, observed)?;
            }
        }
        Ok(())
    }

    fn skip_conflicts(&mut self) {
        let mut skipped: BTreeSet<_> = self.conflicts.keys().cloned().collect();
        for redirect in &self.redirects {
            if skipped.iter().any(|path| {
                path.starts_with(&redirect.source) || path.starts_with(&redirect.destination)
            }) {
                skipped.extend([redirect.source.clone(), redirect.destination.clone()]);
            }
        }
        self.entries.retain(|path, entry| {
            !skipped.iter().any(|skip| {
                (*skip == Path::new(".") || path.starts_with(skip))
                    || skip.starts_with(path)
                        && entry.observed.as_ref().is_some_and(is_dir)
                        && !entry.desired.as_ref().is_some_and(is_dir)
            })
        });
        self.redirects
            .retain(|redirect| self.entries.contains_key(&redirect.destination));
    }

    fn apply(mut self) -> Result<(), BackendError> {
        let mut ordered: Vec<_> = self.entries.keys().cloned().collect();
        ordered.sort_by_key(|path| path.components().count());
        // Fail closed on late changes before structural mutations start. Mutating
        // a directory's children legitimately changes the directory's own ctime.
        for path in &ordered {
            let entry = &self.entries[path];
            self.verify(path, entry.observed.as_ref())?;
        }
        // Pin all regular data under redirects before replacing any source pathname.
        let mut pinned = BTreeMap::new();
        for path in &ordered {
            if self
                .redirects
                .iter()
                .any(|redirect| path.starts_with(&redirect.destination))
                && self.entries[path]
                    .desired
                    .as_ref()
                    .is_some_and(|info| kind(info) == FileType::RegularFile)
            {
                pinned.insert(path.clone(), read_file(&self.authority, path)?);
            }
        }
        // Directory ctime also detects additions to the source since preflight.
        for redirect in &self.redirects {
            if redirect.observed.is_empty() {
                return Err(self.raced(&redirect.source));
            }
            for (path, info) in &redirect.observed {
                self.verify(path, Some(info))?;
            }
        }
        for path in &ordered {
            let entry = &self.entries[path];
            if entry.desired.as_ref().is_some_and(is_dir)
                && !entry.observed.as_ref().is_some_and(is_dir)
            {
                let observed = self.commit(path, entry.observed.as_ref(), |dir| {
                    if entry.observed.is_some() {
                        at::unlinkat(dir, name(path), AtFlags::empty()).map_err(error)?;
                    }
                    at::mkdirat(dir, name(path), Mode::from_raw_mode(0o700)).map_err(error)?;
                    stat_at(dir, name(path))
                })?;
                if let Some(info) = observed {
                    self.directories
                        .get_mut()
                        .map_err(error)?
                        .insert(path.clone(), info);
                }
                self.entries.get_mut(path).unwrap().observed = observed;
            }
        }
        // A directory changing type must be removed bottom-up before its replacement.
        // Ordinary whiteouts wait until all redirect readers have finished.
        let mut removed = BTreeSet::new();
        for path in ordered.iter().rev() {
            let entry = &self.entries[path];
            if entry.observed.is_some()
                && (entry.observed.as_ref().is_some_and(is_dir)
                    && entry.desired.as_ref().is_some_and(|info| !is_dir(info))
                    || path.ancestors().skip(1).any(|ancestor| {
                        self.entries.get(ancestor).is_some_and(|entry| {
                            entry.desired.as_ref().is_some_and(|info| !is_dir(info))
                        })
                    }))
            {
                self.unlink(path, entry.observed.as_ref().unwrap())?;
                removed.insert(path.clone());
            }
        }
        for path in &removed {
            self.entries.get_mut(path).unwrap().observed = None;
        }
        let mut groups = BTreeMap::<(u64, u64), Vec<&Path>>::new();
        let mut work = Vec::new();
        for path in &ordered {
            let entry = &self.entries[path];
            if let Some(info) = entry.desired.as_ref().filter(|info| !is_dir(info)) {
                if kind(info) == FileType::RegularFile && info.st_nlink > 1 {
                    groups
                        .entry((info.st_dev as u64, info.st_ino as u64))
                        .or_default()
                        .push(path);
                } else if !entry.identical {
                    work.push(vec![path.as_path()]);
                }
            }
        }
        work.extend(groups.into_values());
        let workers = thread::available_parallelism()
            .map_or(1, |value| value.get())
            .min(16)
            .min(work.len());
        let work = Mutex::new(work.into_iter());
        thread::scope(|scope| {
            let handles: Vec<_> = (0..workers)
                .map(|_| {
                    scope.spawn(|| {
                        loop {
                            let Some(group) = work.lock().map_err(error)?.next() else {
                                break;
                            };
                            let first = group[0];
                            let entry = &self.entries[first];
                            if !entry.identical {
                                self.write(first, entry, pinned.get(first))?;
                            }
                            for path in &group[1..] {
                                self.link(first, path, &self.entries[*path])?;
                            }
                        }
                        Ok::<_, BackendError>(())
                    })
                })
                .collect();
            let mut result = Ok(());
            for handle in handles {
                if let Err(failure) = handle
                    .join()
                    .map_err(|_| BackendError::new("writeback worker panicked"))
                    .and_then(|result| result)
                {
                    result = Err(failure);
                }
            }
            result
        })?;
        // Directory attributes can still come from the redirect's lower tree.
        // Keep source whiteouts and their ancestors until those reads finish.
        let mut source_whiteouts = Vec::new();
        for path in ordered.iter().rev() {
            let entry = &self.entries[path];
            match (&entry.desired, &entry.observed) {
                (None, Some(old)) => {
                    if self.redirects.iter().any(|redirect| {
                        path.starts_with(&redirect.source) || redirect.source.starts_with(path)
                    }) {
                        source_whiteouts.push((path, old));
                    } else {
                        self.unlink(path, old)?;
                    }
                }
                (Some(info), observed) if is_dir(info) && !entry.identical => {
                    self.commit(path, observed.as_ref(), |dir| {
                        let fd = open_relative(
                            dir,
                            Path::new(name(path)),
                            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOATIME,
                        )?
                        .ok_or_else(|| self.raced(path))?;
                        let source = open_relative(
                            &self.authority,
                            path,
                            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOATIME,
                        )?
                        .ok_or_else(|| self.raced(path))?;
                        copy_attributes(&source, &fs::File::from(fd), info)
                    })?;
                }
                _ => (),
            }
        }
        for (path, old) in source_whiteouts {
            self.unlink(path, old)?;
        }
        Ok(())
    }

    fn raced(&self, path: &Path) -> BackendError {
        BackendError::new(format!(
            "host changed during writeback at {}; earlier writes may already have completed",
            self.target.join(path).display()
        ))
    }

    fn target_parent(&self, path: &Path) -> Result<OwnedFd, BackendError> {
        parent(&self.root, path)?.ok_or_else(|| self.raced(path))
    }

    fn verify(&self, path: &Path, before: Option<&Stat>) -> Result<(), BackendError> {
        let now = stat(&self.root, path)?;
        self.verify_stat(path, now.as_ref(), before)
    }

    fn verify_stat(
        &self,
        path: &Path,
        now: Option<&Stat>,
        before: Option<&Stat>,
    ) -> Result<(), BackendError> {
        let linked = if let Some(before) = before.filter(|info| !is_dir(info)) {
            self.links
                .lock()
                .map_err(error)?
                .get(&(before.st_dev as u64, before.st_ino as u64))
                .filter(|(original, _)| *original == ctime(before))
                .map(|(_, info)| fingerprint(info))
        } else {
            None
        };
        if now.map(fingerprint) == before.map(fingerprint)
            || linked.is_some() && now.map(fingerprint) == linked
        {
            Ok(())
        } else {
            Err(self.raced(path))
        }
    }

    fn record_inode(&self, before: &Stat, after: Stat) -> Result<(), BackendError> {
        let key = (before.st_dev as u64, before.st_ino as u64);
        let mut links = self.links.lock().map_err(error)?;
        let first = links.get(&key).map_or(ctime(before), |(first, _)| *first);
        links.insert(key, (first, after));
        Ok(())
    }

    fn commit<T>(
        &self,
        path: &Path,
        observed: Option<&Stat>,
        apply: impl FnOnce(&OwnedFd) -> Result<T, BackendError>,
    ) -> Result<T, BackendError> {
        // File data copies run in parallel. Serialize the short pathname changes so
        // the expected parent ctime accounts for our own mkdir, unlink and rename.
        let mut directories = self.directories.lock().map_err(error)?;
        let dir = self.target_parent(path)?;
        let parent = parent_path(path);
        let now = at::fstat(&dir).map_err(error)?;
        if let Some(expected) = directories.get(parent) {
            self.verify_stat(parent, Some(&now), Some(expected))?;
        }
        let expected = if observed.is_some_and(is_dir) {
            directories.get(path).or(observed)
        } else {
            observed
        };
        self.verify_stat(path, stat_at(&dir, name(path))?.as_ref(), expected)?;
        let pinned = if observed.is_some_and(|info| !is_dir(info) && info.st_nlink > 1) {
            Some(
                at::openat2(
                    &dir,
                    name(path),
                    OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                    Mode::empty(),
                    WITHIN_MOUNT,
                )
                .map_err(error)?,
            )
        } else {
            None
        };
        let value = apply(&dir)?;
        if let (Some(pinned), Some(observed)) = (pinned, observed) {
            self.record_inode(observed, at::fstat(pinned).map_err(error)?)?;
        }
        directories.insert(parent.to_owned(), at::fstat(&dir).map_err(error)?);
        Ok(value)
    }

    fn unlink(&self, path: &Path, observed: &Stat) -> Result<(), BackendError> {
        self.commit(path, Some(observed), |dir| {
            let flags = if is_dir(observed) {
                AtFlags::REMOVEDIR
            } else {
                AtFlags::empty()
            };
            at::unlinkat(dir, name(path), flags).map_err(error)
        })
    }

    fn clone_or_copy(
        &self,
        path: &Path,
        backing_layer: Option<usize>,
        before: &Stat,
        input: &mut fs::File,
        output: &mut fs::File,
    ) -> Result<(), BackendError> {
        let data_attributes = |info: &Stat| {
            (
                info.st_size,
                info.st_mode,
                info.st_uid,
                info.st_gid,
                info.st_mtime,
                info.st_mtime_nsec,
            )
        };
        if let Some(index) = backing_layer
            && self.reflink_enabled.load(Ordering::Relaxed)
            && before.st_size > 0
            && let Ok(Some(backing)) = open_relative(
                &self.backing_layers[index],
                path,
                OFlags::PATH | OFlags::NOFOLLOW,
            )
            && let Ok(real) = at::fstat(&backing)
            && data_attributes(&real) == data_attributes(before)
            && let Ok(source) = at::open(
                proc_fd(&backing),
                OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOATIME,
                Mode::empty(),
            )
        {
            match at::ioctl_ficlone(&*output, source) {
                Ok(()) => return Ok(()),
                Err(Errno::XDEV | Errno::OPNOTSUPP | Errno::NOSYS) => {
                    self.reflink_enabled.store(false, Ordering::Relaxed);
                }
                Err(_) => (),
            }
        }
        copy_data(input, output).map_err(error)
    }

    fn write(
        &self,
        path: &Path,
        entry: &Entry,
        pinned: Option<&fs::File>,
    ) -> Result<(), BackendError> {
        let info = entry.desired.as_ref().unwrap();
        match kind(info) {
            FileType::RegularFile => {
                let mut input = pinned.map_or_else(
                    || read_file(&self.authority, path),
                    |file| file.try_clone().map_err(error),
                )?;
                let before = at::fstat(&input).map_err(error)?;
                if fingerprint(&before) != fingerprint(info) {
                    return Err(self.raced(path));
                }
                let dir = self.target_parent(path)?;
                let mut prepare = |output: &mut fs::File| {
                    self.clone_or_copy(path, entry.backing_layer, &before, &mut input, output)?;
                    copy_attributes(&input, output, info)?;
                    if fingerprint(&at::fstat(&input).map_err(error)?) != fingerprint(&before) {
                        return Err(self.raced(path));
                    }
                    Ok(())
                };
                // A native copy-up of an existing hardlink still represents the
                // same host inode. Keep aliases that were outside the upper delta.
                if entry
                    .observed
                    .as_ref()
                    .is_some_and(|old| kind(old) == FileType::RegularFile && old.st_nlink > 1)
                    && entry
                        .origin
                        .as_deref()
                        .is_some_and(|origin| matches_origin(&dir, name(path), origin))
                {
                    return self.commit(path, entry.observed.as_ref(), |dir| {
                        let fd = at::openat2(
                            dir,
                            name(path),
                            OFlags::WRONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
                            Mode::empty(),
                            WITHIN_MOUNT,
                        )
                        .map_err(error)?;
                        let mut output = fs::File::from(fd);
                        self.verify_stat(
                            path,
                            Some(&at::fstat(&output).map_err(error)?),
                            entry.observed.as_ref(),
                        )?;
                        output.set_len(0).map_err(error)?;
                        prepare(&mut output)
                    });
                }
                match at::openat(
                    &dir,
                    ".",
                    OFlags::TMPFILE | OFlags::RDWR | OFlags::CLOEXEC,
                    Mode::from_raw_mode(0o600),
                ) {
                    Ok(fd) => {
                        let mut output = fs::File::from(fd);
                        prepare(&mut output)?;
                        let staging_dir = at::fstat(&dir).map_err(error)?;
                        self.commit(path, entry.observed.as_ref(), |dir| {
                            let current = at::fstat(dir).map_err(error)?;
                            if (current.st_dev, current.st_ino)
                                != (staging_dir.st_dev, staging_dir.st_ino)
                            {
                                return Err(self.raced(path));
                            }
                            // Following our own proc fd also works without CAP_DAC_READ_SEARCH.
                            let fd_path = proc_fd(&output);
                            if entry.observed.is_none() {
                                at::linkat(
                                    at::CWD,
                                    fd_path,
                                    dir,
                                    name(path),
                                    AtFlags::SYMLINK_FOLLOW,
                                )
                                .map_err(error)
                            } else {
                                let temp = staging_directory(dir)?;
                                let staged = temp.path().join("file");
                                at::linkat(
                                    at::CWD,
                                    fd_path,
                                    at::CWD,
                                    &staged,
                                    AtFlags::SYMLINK_FOLLOW,
                                )
                                .map_err(error)?;
                                self.publish_staged(dir, path, entry, &staged)
                            }
                        })?;
                    }
                    Err(Errno::OPNOTSUPP | Errno::ISDIR | Errno::INVAL | Errno::NOENT) => {
                        // Named staging changes the parent ctime. Keep creation,
                        // publication and cleanup inside the parent-checked commit.
                        self.commit(path, entry.observed.as_ref(), |dir| {
                            let temp = staging_directory(dir)?;
                            let staged = temp.path().join("file");
                            let mut output = fs::File::from(
                                at::open(
                                    &staged,
                                    OFlags::CREATE | OFlags::EXCL | OFlags::RDWR | OFlags::CLOEXEC,
                                    Mode::from_raw_mode(0o600),
                                )
                                .map_err(error)?,
                            );
                            prepare(&mut output)?;
                            self.publish_staged(dir, path, entry, &staged)
                        })?;
                    }
                    Err(failure) => {
                        return Err(BackendError::new(format!(
                            "open writeback file at {}: {failure}",
                            self.target.join(path).display()
                        )));
                    }
                }
            }
            FileType::Symlink => {
                let source_parent =
                    parent(&self.authority, path)?.ok_or_else(|| self.raced(path))?;
                let target =
                    at::readlinkat(source_parent, name(path), Vec::new()).map_err(error)?;
                self.commit(path, entry.observed.as_ref(), |dir| {
                    let temp = staging_directory(dir)?;
                    let link = temp.path().join("link");
                    at::symlinkat(target.as_c_str(), at::CWD, &link).map_err(error)?;
                    at::chownat(
                        at::CWD,
                        &link,
                        Some(Uid::from_raw(info.st_uid)),
                        Some(Gid::from_raw(info.st_gid)),
                        AtFlags::SYMLINK_NOFOLLOW,
                    )
                    .map_err(error)?;
                    self.verify_stat(
                        path,
                        stat_at(dir, name(path))?.as_ref(),
                        entry.observed.as_ref(),
                    )?;
                    at::renameat(at::CWD, &link, dir, name(path)).map_err(error)
                })?;
            }
            _ => {
                return Err(BackendError::new(format!(
                    "unsupported writeback file type at {}",
                    self.target.join(path).display()
                )));
            }
        }
        Ok(())
    }

    fn publish_staged(
        &self,
        dir: &OwnedFd,
        path: &Path,
        entry: &Entry,
        staged: &Path,
    ) -> Result<(), BackendError> {
        if entry.observed.is_none() {
            // Don't overwrite a destination that appeared after verification.
            at::linkat(at::CWD, staged, dir, name(path), AtFlags::empty()).map_err(error)
        } else {
            self.verify_stat(
                path,
                stat_at(dir, name(path))?.as_ref(),
                entry.observed.as_ref(),
            )?;
            at::renameat(at::CWD, staged, dir, name(path)).map_err(error)
        }
    }

    fn link(&self, source: &Path, path: &Path, entry: &Entry) -> Result<(), BackendError> {
        let source_dir = self.target_parent(source)?;
        let source_stat = stat_at(&source_dir, name(source))?.ok_or_else(|| self.raced(source))?;
        if stat(&self.root, path)?.is_some_and(|info| {
            (info.st_dev, info.st_ino) == (source_stat.st_dev, source_stat.st_ino)
        }) {
            return Ok(());
        }
        self.commit(path, entry.observed.as_ref(), |dir| {
            let temp = staging_directory(dir)?;
            let link = temp.path().join("link");
            at::linkat(&source_dir, name(source), at::CWD, &link, AtFlags::empty())
                .map_err(error)?;
            let linked = at::statat(at::CWD, &link, AtFlags::SYMLINK_NOFOLLOW).map_err(error)?;
            if (linked.st_dev, linked.st_ino) != (source_stat.st_dev, source_stat.st_ino) {
                return Err(self.raced(source));
            }
            self.verify_stat(
                path,
                stat_at(dir, name(path))?.as_ref(),
                entry.observed.as_ref(),
            )?;
            at::renameat(at::CWD, &link, dir, name(path)).map_err(error)?;
            if let Some(current) = stat_at(&source_dir, name(source))? {
                self.record_inode(&source_stat, current)?;
            }
            Ok(())
        })
    }
}

fn matches_origin(dir: &OwnedFd, name: &OsStr, origin: &[u8]) -> bool {
    // OverlayFS stores the exportfs handle after its 21-byte origin header.
    // A matching handle is required before updating a host inode in place.
    const HEADER: usize = 21;
    let Some(fid) = origin.get(HEADER..) else {
        return false;
    };
    if origin[0] != 0
        || origin[1] != 0xfb
        || origin[2] as usize != origin.len()
        || origin[3] & 4 != 0
        || fid.is_empty()
    {
        return false;
    }
    #[repr(C)]
    struct Handle {
        length: u32,
        kind: libc::c_int,
        bytes: [u8; 128],
    }
    let Ok(name) = std::ffi::CString::new(name.as_bytes()) else {
        return false;
    };
    let mut handle = Handle {
        length: 128,
        kind: 0,
        bytes: [0; 128],
    };
    let mut mount_id = 0;
    let result = unsafe {
        libc::syscall(
            libc::SYS_name_to_handle_at,
            dir.as_raw_fd(),
            name.as_ptr(),
            &mut handle,
            &mut mount_id,
            0,
        )
    };
    result == 0
        && handle.kind == i32::from(origin[4])
        && handle.bytes.get(..handle.length as usize) == Some(fid)
}

fn proc_fd(fd: &impl AsRawFd) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", fd.as_raw_fd()))
}

fn staging_directory(dir: &OwnedFd) -> Result<tempfile::TempDir, BackendError> {
    tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(proc_fd(dir))
        .map_err(error)
}

fn read_file(root: &OwnedFd, path: &Path) -> Result<fs::File, BackendError> {
    let fd = open_relative(
        root,
        path,
        OFlags::RDONLY | OFlags::NOATIME | OFlags::NONBLOCK,
    )?
    .ok_or_else(|| {
        BackendError::new(format!("writeback source disappeared: {}", path.display()))
    })?;
    if kind(&at::fstat(&fd).map_err(error)?) != FileType::RegularFile {
        return Err(BackendError::new(format!(
            "writeback source changed type: {}",
            path.display()
        )));
    }
    Ok(fd.into())
}

fn identical_directory(
    root: &OwnedFd,
    authority: &OwnedFd,
    path: &Path,
    entry: &Entry,
) -> Result<bool, BackendError> {
    let (Some(old), Some(new)) = (&entry.observed, &entry.desired) else {
        return Ok(false);
    };
    if (old.st_mode, old.st_uid, old.st_gid) != (new.st_mode, new.st_uid, new.st_gid) {
        return Ok(false);
    }
    let attributes = |root| -> Result<_, BackendError> {
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOATIME;
        let fd = open_relative(root, path, flags)?.ok_or_else(|| {
            BackendError::new(format!(
                "directory changed during preflight: {}",
                path.display()
            ))
        })?;
        file_attributes(&fd)
    };
    Ok(attributes(root)? == attributes(authority)?)
}

fn identical_contents(
    root: &OwnedFd,
    authority: &OwnedFd,
    path: &Path,
    entry: &Entry,
) -> Result<bool, BackendError> {
    let (Some(old), Some(new)) = (&entry.observed, &entry.desired) else {
        return Ok(false);
    };
    if kind(old) != kind(new) {
        return Ok(false);
    }
    match kind(old) {
        FileType::Directory => identical_directory(root, authority, path, entry),
        FileType::Symlink => {
            let read = |root| {
                let dir = parent(root, path)?.ok_or_else(|| {
                    BackendError::new("symlink parent changed during conflict check")
                })?;
                at::readlinkat(dir, name(path), Vec::new()).map_err(error)
            };
            Ok(read(root)? == read(authority)?)
        }
        FileType::RegularFile if old.st_size == new.st_size => {
            let mut old = BufReader::new(read_file(root, path)?);
            let mut new = BufReader::new(read_file(authority, path)?);
            loop {
                let left = old.fill_buf().map_err(error)?;
                let right = new.fill_buf().map_err(error)?;
                let count = left.len().min(right.len());
                if count == 0 || left[..count] != right[..count] {
                    return Ok(left == right);
                }
                old.consume(count);
                new.consume(count);
            }
        }
        _ => Ok(false),
    }
}

fn copy_data(input: &mut fs::File, output: &mut fs::File) -> io::Result<()> {
    loop {
        match at::copy_file_range(&*input, None, &*output, None, 16 * 1024 * 1024) {
            Ok(0) => return Ok(()),
            Ok(_) | Err(Errno::INTR) => (),
            Err(failure @ (Errno::XDEV | Errno::INVAL | Errno::NOSYS | Errno::OPNOTSUPP)) => {
                let copied = io::copy(input, output)?;
                if failure == Errno::XDEV && copied >= 256 * 1024 {
                    // The pinned redirect handle, if any, is only read once per path.
                    let _ = at::fadvise(&*input, 0, None, at::Advice::DontNeed);
                }
                return Ok(());
            }
            Err(failure) => return Err(failure.into()),
        }
    }
}

fn file_attributes(
    fd: &impl std::os::fd::AsFd,
) -> Result<BTreeMap<OsString, Vec<u8>>, BackendError> {
    let mut names = vec![0; at::flistxattr_query(fd).map_err(error)?];
    let length = at::flistxattr(fd, names.as_mut_slice()).map_err(error)?;
    let mut attributes = BTreeMap::new();
    for name in names[..length].split(|byte| *byte == 0) {
        if name.is_empty()
            || name.starts_with(b"trusted.overlay.")
            || name.starts_with(b"user.overlay.")
        {
            continue;
        }
        let name = OsStr::from_bytes(name);
        let mut value = vec![0; at::fgetxattr_query(fd, name).map_err(error)?];
        let length = at::fgetxattr(fd, name, value.as_mut_slice()).map_err(error)?;
        value.truncate(length);
        attributes.insert(name.to_owned(), value);
    }
    Ok(attributes)
}

fn copy_attributes(
    source: &impl std::os::fd::AsFd,
    output: &fs::File,
    info: &Stat,
) -> Result<(), BackendError> {
    at::fchown(
        output,
        Some(Uid::from_raw(info.st_uid)),
        Some(Gid::from_raw(info.st_gid)),
    )
    .map_err(error)?;
    let source = file_attributes(source)?;
    let target = file_attributes(output)?;
    for name in target.keys().filter(|name| !source.contains_key(*name)) {
        at::fremovexattr(output, name).map_err(error)?;
    }
    for (name, value) in source {
        if target.get(&name) != Some(&value) {
            at::fsetxattr(output, &name, &value, at::XattrFlags::empty()).map_err(error)?;
        }
    }
    at::fchmod(output, Mode::from_raw_mode(info.st_mode & 0o7777)).map_err(error)?;
    at::futimens(
        output,
        &at::Timestamps {
            last_access: at::Timespec {
                tv_sec: info.st_atime as _,
                tv_nsec: info.st_atime_nsec as _,
            },
            last_modification: at::Timespec {
                tv_sec: info.st_mtime as _,
                tv_nsec: info.st_mtime_nsec as _,
            },
        },
    )
    .map_err(error)
}
