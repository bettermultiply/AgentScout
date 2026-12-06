pub mod cgroup;
pub mod handshake;
pub mod lsm;
pub mod ringbuf;
pub mod rules;

mod instance;
pub(super) use instance::Instance;
pub use instance::{FirstWriteSignal, FirstWriteSink};

#[cfg(target_os = "linux")]
pub static LSM_OBJECT: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/fs_lsm.bpf.o"));
