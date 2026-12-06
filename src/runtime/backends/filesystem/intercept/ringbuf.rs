use std::collections::BTreeSet;
use std::ffi::{c_int, c_void};
use std::io;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::ptr::{NonNull, null};

pub(super) const EVT_DENY_KILL: u32 = 1;
pub(super) const EVT_FIRST_WRITE: u32 = 2;
pub(super) const EVT_FILE_WRITE: u32 = 3;
pub(super) const EVT_OUTSIDE_DENIED: u32 = 4;
const MAX_RECORDED_PATHS: usize = 4096;
const PATH_BYTES_LIMIT: usize = 96 * 1024;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Event {
    pub cgroup_id: u64,
    pub epoch: u64,
    pub kind: u32,
    len: i32,
    path: [u8; 256],
}

impl Event {
    pub fn path(&self) -> Option<PathBuf> {
        let length = usize::try_from(self.len).ok()?;
        let bytes = self.path.get(..length)?;
        let path = Path::new(std::ffi::OsStr::from_bytes(bytes));
        if !path.is_absolute() || path.to_str().is_none() {
            return None;
        }
        Some(path.components().collect())
    }
}

#[derive(Default)]
pub(super) struct CommandWrites {
    paths: BTreeSet<PathBuf>,
    bytes: usize,
    pub truncated: bool,
}

impl CommandWrites {
    pub fn paths(&self) -> impl Iterator<Item = &Path> {
        self.paths.iter().map(PathBuf::as_path)
    }

    pub fn record(&mut self, event: Event) {
        if let Some(path) = event.path() {
            if self.paths.contains(&path) {
                return;
            }
            let bytes = path.as_os_str().len() + 1;
            if self.paths.len() < MAX_RECORDED_PATHS && self.bytes + bytes <= PATH_BYTES_LIMIT {
                self.bytes += bytes;
                self.paths.insert(path);
                return;
            }
        }
        self.truncated = true;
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
