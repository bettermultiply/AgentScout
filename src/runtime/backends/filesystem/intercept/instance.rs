use super::{cgroup, lsm, ringbuf, rules::CompiledPolicy};
use crate::runtime::backend::{BackendError, CancelHandle};
use crate::runtime::execution_wire::Message;
use serde_json::json;
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, BorrowedFd};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const MAX_ENVS: usize = 1024;
const MAX_CMDS: usize = 4096;
const INTERVAL: Duration = Duration::from_millis(20);
const CLEANUP_TIMEOUT: Duration = Duration::from_secs(2);
const PINS: &str = "/sys/fs/bpf/ascout";

pub type FirstWriteSink = Arc<dyn Fn(FirstWriteSignal) + Send + Sync>;

#[derive(Clone, Debug)]
pub struct FirstWriteSignal {
    pub environment_id: String,
    pub identity: Option<crate::protocol::contract::ExecutionIdentity>,
    pub cmd_id: u64,
    pub rule_epoch: u64,
    pub path: Option<PathBuf>,
}

pub(in super::super) struct Instance {
    owner: Owner,
    active: Option<Active>,
}

struct Owner {
    _lock: File,
    lock_path: PathBuf,
    root: Option<PathBuf>,
    pins: PathBuf,
    pin_intent: bool,
}

fn locked(file: &File) -> io::Result<()> {
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn absent(result: io::Result<()>) -> io::Result<()> {
    result.or_else(|err| {
        if err.kind() == io::ErrorKind::NotFound {
            Ok(())
        } else {
            Err(err)
        }
    })
}

fn unpin(path: &Path) -> io::Result<()> {
    absent(fs::remove_dir_all(path))
}

impl Owner {
    fn new(state: &Path) -> io::Result<Self> {
        let directory = state.join("instances");
        fs::create_dir_all(&directory)?;
        if !fs::symlink_metadata(&directory)?.is_dir() {
            return Err(io::Error::other(
                "invalid filesystem instance lock directory",
            ));
        }
        let delegated = cgroup::delegated_root();
        for entry in fs::read_dir(&directory)? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(id) = name.to_str().and_then(|s| s.strip_suffix(".lock")) else {
                continue;
            };
            if id.len() != 32
                || !id.bytes().all(|b| b.is_ascii_hexdigit())
                || !entry.file_type()?.is_file()
            {
                continue;
            }
            let recover = || -> io::Result<()> {
                let mut lock = OpenOptions::new()
                    .read(true)
                    .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                    .open(entry.path())?;
                match locked(&lock) {
                    Err(err) if err.kind() == io::ErrorKind::WouldBlock => return Ok(()),
                    result => result?,
                }
                let mut recorded = String::new();
                (&mut lock).take(4096).read_to_string(&mut recorded)?;
                let (parent, pin_intent) = recorded.split_once('\n').unwrap_or((&recorded, ""));
                if !parent.is_empty() {
                    if let Some(parent) = cgroup::verified_root(Path::new(parent))? {
                        let group = parent.join(format!("ascout-inst-{id}"));
                        match cgroup::remove_tree(&group) {
                            Err(err)
                                if err.kind() == io::ErrorKind::NotFound
                                    && pin_intent.is_empty() =>
                            {
                                absent(fs::remove_dir(group))?
                            }
                            result => result?,
                        }
                    }
                }
                if !pin_intent.is_empty() {
                    unpin(&Path::new(PINS).join(format!("inst-{id}")))?;
                }
                absent(fs::remove_file(entry.path()))
            };
            if let Err(err) = recover() {
                tracing::warn!(%id, %err, "filesystem instance recovery deferred");
            }
        }
        let mut random = [0_u8; 16];
        File::open("/dev/urandom")?.read_exact(&mut random)?;
        let id: String = random.iter().map(|b| format!("{b:02x}")).collect();
        let lock_path = directory.join(format!("{id}.lock"));
        let mut lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&lock_path)?;
        locked(&lock)?;
        let mut owner = Self {
            _lock: lock.try_clone()?,
            lock_path,
            root: None,
            pins: Path::new(PINS).join(format!("inst-{id}")),
            pin_intent: false,
        };
        if let Some(parent) = delegated {
            let candidate = parent.join(format!("ascout-inst-{id}"));
            lock.write_all(parent.as_os_str().as_encoded_bytes())?;
            lock.sync_data()?;
            if fs::create_dir(&candidate).is_ok() {
                owner.root = Some(candidate);
            } else {
                lock.set_len(0)?;
            }
        }
        Ok(owner)
    }

    fn prepare_pins(&mut self) -> io::Result<()> {
        fs::create_dir_all(self.pins.parent().unwrap())?;
        (&self._lock).write_all(b"\npins")?;
        self._lock.sync_data()?;
        self.pin_intent = true;
        fs::create_dir(&self.pins)
    }

    fn quiesce(&self) -> io::Result<()> {
        if let Some(root) = &self.root {
            if root.join("cgroup.kill").exists() {
                cgroup::remove_tree(root)?;
            } else {
                absent(fs::remove_dir(root))?;
            }
        }
        Ok(())
    }
}

impl Drop for Owner {
    fn drop(&mut self) {
        if let Err(err) = self
            .quiesce()
            .and_then(|()| {
                if self.pin_intent {
                    unpin(&self.pins)
                } else {
                    Ok(())
                }
            })
            .and_then(|()| absent(fs::remove_file(&self.lock_path)))
        {
            tracing::warn!(%err, "filesystem instance cleanup deferred");
        }
    }
}

impl Instance {
    pub fn new(state: &Path, usable: bool) -> io::Result<Self> {
        let mut owner = Owner::new(state)?;
        let active = if usable
            && owner.root.as_ref().is_some_and(|path| {
                path.join("cgroup.kill").exists()
                    && path.join("cgroup.freeze").exists()
                    && cgroup::id(path).is_ok()
            }) {
            Active::new(&mut owner)
                .inspect_err(|err| {
                    tracing::debug!(%err, "filesystem interception unavailable");
                    if owner.pin_intent {
                        let _ = unpin(&owner.pins);
                    }
                })
                .ok()
        } else {
            None
        };
        Ok(Self { owner, active })
    }

    pub fn root(&self) -> Option<PathBuf> {
        self.owner.root.clone()
    }
    pub fn enabled(&self) -> bool {
        self.active.is_some()
    }
    pub fn set_sink(&self, sink: Option<FirstWriteSink>) {
        if let Some(active) = &self.active {
            *active.sink.lock().unwrap() = sink;
        }
    }

    pub fn report_first_write(&self, signal: FirstWriteSignal) {
        if let Some(active) = &self.active {
            let _ = active.tx.as_ref().unwrap().send(signal);
        }
    }

    pub fn reserve(&self, id: &str) -> io::Result<()> {
        if let Some(active) = &self.active {
            active.envs.lock().unwrap().reserve(id)?;
        }
        Ok(())
    }

    pub fn publish(
        &self,
        name: &str,
        group: Option<&Path>,
        epoch: u64,
        policy: &CompiledPolicy,
    ) -> io::Result<()> {
        let Some(active) = &self.active else {
            return Ok(());
        };
        let mut envs = active.envs.lock().unwrap();
        let slot = envs.reserve(name)?;
        let lsm = active.lsm.lock().unwrap();
        lsm.publish(slot, epoch, policy)?;
        if let Some(group) = group {
            let ids = [
                cgroup::id(group)?,
                cgroup::id(&group.join("holder"))?,
                cgroup::id(&group.join("bg"))?,
            ];
            let entry = envs.entries.get_mut(name).unwrap();
            if entry.groups != Some(ids) {
                if let Some(old) = entry.groups {
                    active.maps.remove_groups(old)?;
                }
                entry.groups = Some(ids);
                let [env, holder, bg] = ids;
                let maps = active.maps;
                lsm::update(maps.holder, &holder, &1_u8, 0)?;
                lsm::update(maps.bg, &bg, &slot, 0)?;
                lsm::update(maps.managed, &env, &1_u8, 0)?;
            }
        }
        Ok(())
    }

    // Called only after the environment cgroup is empty and removed.
    pub fn release(&self, name: &str, free: bool) -> io::Result<()> {
        let Some(active) = &self.active else {
            return Ok(());
        };
        let mut envs = active.envs.lock().unwrap();
        if let Some(entry) = envs.entries.get_mut(name) {
            let mut commands = active.commands.lock().unwrap();
            commands.retain(|key, command| {
                if command.environment != name {
                    return true;
                }
                // Keep failed entries so a subsequent cleanup can retry.
                if let Ok(state) = active.maps.state(*key) {
                    if state.wrote != 0 {
                        active.notify(command, state.first_epoch, None);
                    }
                }
                active.maps.remove_command(*key).is_err()
            });
            if commands.values().any(|command| command.environment == name) {
                return Err(io::Error::other(
                    "could not remove environment command state",
                ));
            }
            if let Some(ids) = entry.groups {
                active.maps.remove_groups(ids)?;
                entry.groups = None;
            }
            if free {
                lsm::delete(active.maps.outer, &entry.slot)?;
                let slot = entry.slot as usize;
                envs.entries.remove(name);
                envs.used[slot] = false;
            }
        }
        Ok(())
    }

    pub fn command(
        &self,
        environment: &str,
        identity: Option<crate::protocol::contract::ExecutionIdentity>,
        cmd_id: u64,
        path: PathBuf,
        bg: PathBuf,
        record: bool,
        cancel: CancelHandle,
        deadline: Option<Instant>,
    ) -> io::Result<Command<'_>> {
        let register = || -> io::Result<Command<'_>> {
            let active = self
                .active
                .as_ref()
                .ok_or_else(|| io::Error::other("filesystem interception inactive"))?;
            let envs = active.envs.lock().unwrap();
            let env = envs
                .entries
                .get(environment)
                .filter(|entry| entry.groups.is_some())
                .ok_or_else(|| io::Error::other("filesystem environment policy not installed"))?;
            let key = cgroup::id(&path)?;
            let mut commands = active.commands.lock().unwrap();
            if commands.len() >= MAX_CMDS {
                return Err(io::Error::other(
                    "filesystem command capacity (4096) reached",
                ));
            }
            let mut state: CmdState = unsafe { std::mem::zeroed() };
            state.cmd_id = cmd_id;
            state.slot = env.slot;
            state.record_writes = u32::from(record);
            lsm::update(active.maps.command, &key, &state, 1)?;
            commands.insert(
                key,
                RunningCommand {
                    environment: environment.into(),
                    identity,
                    cmd_id,
                    path: path.clone(),
                    cancel,
                    deadline,
                    timed_out: false,
                    notified: false,
                    killed: false,
                    writes: Default::default(),
                    outside_path: None,
                    record,
                },
            );
            Ok(Command {
                active,
                key,
                path: path.clone(),
                bg,
                record,
            })
        };
        let saved = path.clone();
        register().inspect_err(|_| {
            let _ = cgroup::remove_tree(&saved);
        })
    }
}

impl Drop for Instance {
    fn drop(&mut self) {
        // Pinned links survive a failed cleanup, for crash recovery to retry.
        if let Err(err) = self.owner.quiesce() {
            tracing::warn!(%err, "could not quiesce filesystem instance");
        }
        self.active.take();
    }
}

struct Env {
    slot: u32,
    groups: Option<[u64; 3]>,
}
struct Envs {
    used: [bool; MAX_ENVS],
    entries: HashMap<String, Env>,
}
impl Envs {
    fn reserve(&mut self, name: &str) -> io::Result<u32> {
        if let Some(entry) = self.entries.get(name) {
            return Ok(entry.slot);
        }
        let index =
            self.used.iter().position(|used| !used).ok_or_else(|| {
                io::Error::other("filesystem environment capacity (1024) reached")
            })?;
        self.used[index] = true;
        self.entries.insert(
            name.into(),
            Env {
                slot: index as u32,
                groups: None,
            },
        );
        Ok(index as u32)
    }
}

#[repr(C)]
struct CmdState {
    slot: u32,
    record_writes: u32,
    wrote: u32,
    deny_killed: u32,
    dropped: u32,
    outside_denied: u32,
    cmd_id: u64,
    first_epoch: u64,
    block_epoch: u64,
}

#[derive(Clone, Copy)]
struct Maps {
    command: i32,
    holder: i32,
    bg: i32,
    managed: i32,
    outer: i32,
}
impl Maps {
    fn state(self, key: u64) -> io::Result<CmdState> {
        unsafe { lsm::lookup(self.command, &key) }
    }
    fn remove_command(self, key: u64) -> io::Result<()> {
        lsm::delete(self.command, &key)
    }
    fn remove_groups(self, [env, holder, bg]: [u64; 3]) -> io::Result<()> {
        lsm::delete(self.managed, &env)?;
        lsm::delete(self.holder, &holder)?;
        lsm::delete(self.bg, &bg)
    }
}

struct RunningCommand {
    environment: String,
    identity: Option<crate::protocol::contract::ExecutionIdentity>,
    cmd_id: u64,
    path: PathBuf,
    cancel: CancelHandle,
    deadline: Option<Instant>,
    timed_out: bool,
    notified: bool,
    killed: bool,
    writes: ringbuf::CommandWrites,
    outside_path: Option<PathBuf>,
    record: bool,
}
impl RunningCommand {
    fn kill(&mut self) {
        if !self.killed {
            self.killed = cgroup::kill(&self.path).is_ok();
        }
    }
    fn notify(&mut self, tx: &mpsc::Sender<FirstWriteSignal>, epoch: u64, path: Option<PathBuf>) {
        if !self.notified {
            self.notified = true;
            let _ = tx.send(FirstWriteSignal {
                environment_id: self.environment.clone(),
                identity: self.identity.clone(),
                cmd_id: self.cmd_id,
                rule_epoch: epoch,
                path,
            });
        }
    }
}

type RunningCommands = Arc<Mutex<HashMap<u64, RunningCommand>>>;
struct Active {
    lsm: Mutex<lsm::Lsm>,
    maps: Maps,
    ring: Arc<Mutex<ringbuf::RingBuffer>>,
    commands: RunningCommands,
    envs: Mutex<Envs>,
    sink: Arc<Mutex<Option<FirstWriteSink>>>,
    tx: Option<mpsc::Sender<FirstWriteSignal>>,
    workers: Vec<JoinHandle<()>>,
    dispatcher: Option<JoinHandle<()>>,
    stop: Arc<std::sync::atomic::AtomicBool>,
}

impl Active {
    fn new(owner: &mut Owner) -> io::Result<Self> {
        let lsm = lsm::Lsm::attach()?;
        let fd = |name| lsm.map_fd(name);
        let maps = Maps {
            command: fd(c"cmd_state_map")?,
            holder: fd(c"trusted_holder_cgroups")?,
            bg: fd(c"bg_cgroup_map")?,
            managed: fd(c"managed_env_cgroups")?,
            outer: fd(c"env_policy_outer_map")?,
        };
        let commands: RunningCommands = Arc::default();
        let (tx, rx) = mpsc::channel::<FirstWriteSignal>();
        let ring = {
            let commands = commands.clone();
            let tx = tx.clone();
            let fd = unsafe { BorrowedFd::borrow_raw(fd(c"events_rb")?) }.try_clone_to_owned()?;
            ringbuf::RingBuffer::new(fd, move |event| {
                if let Some(command) = commands.lock().unwrap().get_mut(&event.cgroup_id) {
                    match event.kind {
                        ringbuf::EVT_DENY_KILL => command.kill(),
                        ringbuf::EVT_FIRST_WRITE => {
                            command.notify(&tx, event.epoch, event.path());
                            if command.record {
                                command.writes.record(event);
                            }
                        }
                        ringbuf::EVT_OUTSIDE_DENIED => command.outside_path = event.path(),
                        ringbuf::EVT_FILE_WRITE => command.writes.record(event),
                        _ => (),
                    }
                }
            })?
        };
        owner.prepare_pins()?;
        lsm.pin(&owner.pins)?;
        let mut active = Self {
            lsm: Mutex::new(lsm),
            maps,
            ring: Arc::new(Mutex::new(ring)),
            commands,
            envs: Mutex::new(Envs {
                used: [false; MAX_ENVS],
                entries: HashMap::new(),
            }),
            sink: Arc::default(),
            tx: Some(tx),
            workers: Vec::new(),
            dispatcher: None,
            stop: Arc::default(),
        };
        let sink = active.sink.clone();
        active.dispatcher = Some(
            thread::Builder::new()
                .name("ascout-fs-first-write".into())
                .spawn(move || {
                    while let Ok(signal) = rx.recv() {
                        let callback = sink.lock().unwrap().clone();
                        if let Some(callback) = callback {
                            callback(signal);
                        }
                    }
                })?,
        );
        let ring = active.ring.clone();
        active.worker("ascout-fs-ring", move || {
            if let Err(err) = ring.lock().unwrap().consume() {
                tracing::warn!(%err, "filesystem ring buffer read failed");
            }
        })?;
        let commands = active.commands.clone();
        active.worker("ascout-fs-monitor", move || {
            for (key, command) in commands.lock().unwrap().iter_mut() {
                command.timed_out |= command
                    .deadline
                    .is_some_and(|deadline| Instant::now() >= deadline);
                if command.timed_out
                    || command.cancel.is_cancelled()
                    || maps.state(*key).is_ok_and(|state| state.deny_killed != 0)
                {
                    command.kill();
                }
            }
        })?;
        Ok(active)
    }

    fn worker(&mut self, name: &str, mut tick: impl FnMut() + Send + 'static) -> io::Result<()> {
        use std::sync::atomic::Ordering;
        let stop = self.stop.clone();
        self.workers
            .push(thread::Builder::new().name(name.into()).spawn(move || {
                while !stop.load(Ordering::Acquire) {
                    tick();
                    thread::park_timeout(INTERVAL);
                }
            })?);
        Ok(())
    }

    fn notify(&self, command: &mut RunningCommand, epoch: u64, path: Option<PathBuf>) {
        command.notify(self.tx.as_ref().unwrap(), epoch, path);
    }
}

impl Drop for Active {
    fn drop(&mut self) {
        use std::sync::atomic::Ordering;
        self.stop.store(true, Ordering::Release);
        for worker in self.workers.drain(..) {
            worker.thread().unpark();
            let _ = worker.join();
        }
        *self.ring.lock().unwrap().handler_mut() = Box::new(|_| ());
        self.tx.take();
        if let Some(dispatcher) = self.dispatcher.take() {
            // The callback may itself own the last Backend reference.
            if dispatcher.thread().id() != thread::current().id() {
                let _ = dispatcher.join();
            }
        }
    }
}

pub(in super::super) struct Command<'a> {
    active: &'a Active,
    key: u64,
    path: PathBuf,
    bg: PathBuf,
    record: bool,
}
impl Command<'_> {
    pub fn finish(
        self,
        result: Result<Message, BackendError>,
        cancel: &CancelHandle,
    ) -> Result<Message, BackendError> {
        self.finalize(result, cancel).unwrap_or_else(|err| {
            Err(
                BackendError::new(format!("command cgroup {}: {err}", self.path.display()))
                    .with_remaining(vec![self.path.display().to_string()]),
            )
        })
    }

    fn finalize(
        &self,
        mut result: Result<Message, BackendError>,
        cancel: &CancelHandle,
    ) -> io::Result<Result<Message, BackendError>> {
        let maps = self.active.maps;
        let deadline = Instant::now() + CLEANUP_TIMEOUT;
        let abort = {
            let mut commands = self.active.commands.lock().unwrap();
            let command = commands
                .get_mut(&self.key)
                .ok_or_else(|| io::Error::other("filesystem command state disappeared"))?;
            command.timed_out |= command
                .deadline
                .take()
                .is_some_and(|deadline| Instant::now() >= deadline);
            result.is_err()
                || cancel.is_cancelled()
                || command.timed_out
                || maps.state(self.key)?.deny_killed != 0
        };
        if abort {
            cgroup::kill(&self.path)?;
            cgroup::wait_empty(&self.path, deadline)?;
        } else {
            cgroup::move_residuals(&self.path, &self.bg, deadline)?;
        }
        let state = maps.state(self.key)?;
        let drained = self.active.ring.lock().unwrap().consume().is_ok();
        let mut commands = self.active.commands.lock().unwrap();
        let command = commands
            .get_mut(&self.key)
            .ok_or_else(|| io::Error::other("filesystem command state disappeared"))?;
        if state.wrote != 0 {
            self.active.notify(command, state.first_epoch, None);
        }
        if cancel.is_cancelled() || result.as_ref().is_err_and(|err| err.cancelled) {
            result = Err(BackendError::interrupted());
        } else if state.deny_killed != 0 {
            result = Ok(json!({"policy_deny": {
                "domain": "fs_write", "message": "Command terminated because filesystem policy forbids writes"
            }}).into());
        } else {
            if command.timed_out {
                result = Err(BackendError::operation_error(
                    "command timed out",
                    "timed_out",
                ));
            }
            if state.block_epoch != 0
                && let Err(error) = &result
            {
                result = Ok(
                    json!({"error": error.to_string(), "error_category": error.error_category})
                        .into(),
                );
            }
        }
        if let Ok(message) = &mut result {
            if state.outside_denied != 0 {
                message.meta["filesystem_boundary"] = json!({"path": command.outside_path});
            }
            if state.block_epoch != 0 {
                message.meta["effect_write_held"] =
                    json!({"domain": "fs_write", "rule_epoch": state.block_epoch});
            }
            if self.record {
                message.meta["action_writes"] = json!({"paths": command.writes.paths().collect::<Vec<_>>(), "truncated": command.writes.truncated || state.dropped != 0 || !drained});
            }
        }
        maps.remove_command(self.key)?;
        commands.remove(&self.key);
        fs::remove_dir(&self.path)?;
        Ok(result)
    }
}
