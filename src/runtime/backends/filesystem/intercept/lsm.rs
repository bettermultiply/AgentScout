use std::ffi::{c_char, c_int, c_long, c_void};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::ptr::{NonNull, null, null_mut};

unsafe extern "C" {
    fn bpf_object__open_mem(
        data: *const c_void,
        size: usize,
        options: *const c_void,
    ) -> *mut c_void;
    fn bpf_object__load(object: *mut c_void) -> c_int;
    fn bpf_object__close(object: *mut c_void);
    fn bpf_object__next_program(object: *const c_void, previous: *mut c_void) -> *mut c_void;
    fn bpf_program__attach_lsm(program: *const c_void) -> *mut c_void;
    fn bpf_program__attach_cgroup(program: *const c_void, cgroup_fd: c_int) -> *mut c_void;
    fn bpf_map_lookup_and_delete_elem(fd: c_int, key: *const c_void, value: *mut c_void) -> c_int;
    fn bpf_link__destroy(link: *mut c_void) -> c_int;
    fn libbpf_get_error(pointer: *const c_void) -> c_long;
    fn bpf_object__find_map_fd_by_name(object: *const c_void, name: *const c_char) -> c_int;
    fn bpf_map_create(
        kind: c_int,
        name: *const c_char,
        key_size: u32,
        value_size: u32,
        entries: u32,
        options: *const c_void,
    ) -> c_int;
    fn bpf_map_update_elem(
        fd: c_int,
        key: *const c_void,
        value: *const c_void,
        flags: u64,
    ) -> c_int;
    fn bpf_map_freeze(fd: c_int) -> c_int;
    fn bpf_object__pin_maps(object: *mut c_void, path: *const c_char) -> c_int;
    fn bpf_link__pin(link: *mut c_void, path: *const c_char) -> c_int;
    fn bpf_map_lookup_elem(fd: c_int, key: *const c_void, value: *mut c_void) -> c_int;
    fn bpf_map_delete_elem(fd: c_int, key: *const c_void) -> c_int;
}

pub struct Lsm {
    object: NonNull<c_void>,
    links: Vec<NonNull<c_void>>,
}

fn check(code: c_int) -> io::Result<c_int> {
    if code < 0 {
        Err(io::Error::from_raw_os_error(-code))
    } else {
        Ok(code)
    }
}

fn checked_pointer(pointer: *mut c_void) -> io::Result<NonNull<c_void>> {
    check(unsafe { libbpf_get_error(pointer) } as c_int)?;
    NonNull::new(pointer).ok_or_else(io::Error::last_os_error)
}

// libbpf object and links have a single owner; worker threads use only map fds.
unsafe impl Send for Lsm {}

impl Lsm {
    pub fn pin(&self, directory: &std::path::Path) -> io::Result<()> {
        use std::os::unix::ffi::OsStrExt;
        let path = std::ffi::CString::new(directory.as_os_str().as_bytes())?;
        check(unsafe { bpf_object__pin_maps(self.object.as_ptr(), path.as_ptr()) })?;
        for (index, link) in self.links.iter().enumerate() {
            let path = directory.join(format!("link-{index}"));
            let path = std::ffi::CString::new(path.as_os_str().as_bytes())?;
            check(unsafe { bpf_link__pin(link.as_ptr(), path.as_ptr()) })?;
        }
        Ok(())
    }
    pub fn attach() -> io::Result<Self> {
        Self::attach_programs(super::LSM_OBJECT, 15, |program| unsafe {
            bpf_program__attach_lsm(program)
        })
    }

    pub(crate) fn attach_cgroup(bytes: &[u8], cgroup: &std::fs::File, programs: usize) -> io::Result<Self> {
        Self::attach_programs(bytes, programs, |program| unsafe {
            bpf_program__attach_cgroup(program, cgroup.as_raw_fd())
        })
    }

    fn attach_programs(bytes: &[u8], programs: usize, attach: impl Fn(*const c_void) -> *mut c_void) -> io::Result<Self> {
        let object = checked_pointer(unsafe {
            bpf_object__open_mem(bytes.as_ptr().cast(), bytes.len(), null())
        })?;
        let mut lsm = Self {
            object,
            links: Vec::new(),
        };
        check(unsafe { bpf_object__load(object.as_ptr()) })?;
        let mut previous = null_mut();
        loop {
            let program = unsafe { bpf_object__next_program(object.as_ptr(), previous) };
            if program.is_null() {
                break;
            }
            lsm.links.push(checked_pointer(attach(program))?);
            previous = program;
        }
        if lsm.links.len() != programs {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "incomplete BPF object",
            ));
        }
        Ok(lsm)
    }

    pub fn publish(
        &self,
        slot: u32,
        epoch: u64,
        policy: &super::rules::CompiledPolicy,
    ) -> io::Result<()> {
        let outer = self.map_fd(c"env_policy_outer_map")?;
        let value = policy.kernel_policy(epoch);
        let size = std::mem::size_of_val(&value) as u32;
        // BPF_MAP_TYPE_ARRAY. The inner template in the object uses this layout.
        let fd = check(unsafe { bpf_map_create(2, c"fs_policy".as_ptr(), 4, size, 1, null()) })?;
        let inner = unsafe { OwnedFd::from_raw_fd(fd) };
        let zero = 0_u32;
        check(unsafe {
            bpf_map_update_elem(
                inner.as_raw_fd(),
                (&raw const zero).cast(),
                (&raw const value).cast(),
                0,
            )
        })?;
        check(unsafe { bpf_map_freeze(inner.as_raw_fd()) })?;
        check(unsafe {
            bpf_map_update_elem(outer, (&raw const slot).cast(), (&raw const fd).cast(), 0)
        })?;
        Ok(())
    }

    pub fn map_fd(&self, name: &std::ffi::CStr) -> io::Result<c_int> {
        check(unsafe { bpf_object__find_map_fd_by_name(self.object.as_ptr(), name.as_ptr()) })
    }
}

pub(crate) fn update<K, V>(fd: c_int, key: &K, value: &V, flags: u64) -> io::Result<()> {
    check(unsafe {
        bpf_map_update_elem(
            fd,
            (key as *const K).cast(),
            (value as *const V).cast(),
            flags,
        )
    })?;
    Ok(())
}

// Callers supply the exact key and value ABI of the selected map.
pub(crate) unsafe fn lookup<K, V>(fd: c_int, key: &K) -> io::Result<V> {
    let mut value = std::mem::MaybeUninit::<V>::uninit();
    check(unsafe { bpf_map_lookup_elem(fd, (key as *const K).cast(), value.as_mut_ptr().cast()) })?;
    Ok(unsafe { value.assume_init() })
}

// The key and value must match the selected map's ABI.
pub(crate) unsafe fn take<K, V>(fd: c_int, key: &K) -> io::Result<V> {
    let mut value = std::mem::MaybeUninit::<V>::uninit();
    check(unsafe { bpf_map_lookup_and_delete_elem(fd, (key as *const K).cast(), value.as_mut_ptr().cast()) })?;
    Ok(unsafe { value.assume_init() })
}

pub(crate) fn delete<K>(fd: c_int, key: &K) -> io::Result<()> {
    match check(unsafe { bpf_map_delete_elem(fd, (key as *const K).cast()) }) {
        Ok(_) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

impl Drop for Lsm {
    fn drop(&mut self) {
        for link in self.links.drain(..).rev() {
            unsafe { bpf_link__destroy(link.as_ptr()) };
        }
        unsafe { bpf_object__close(self.object.as_ptr()) };
    }
}
