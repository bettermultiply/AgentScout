use crate::protocol::contract::{DomainEffectRules, EffectMode};
use serde::{Deserialize, Serialize};
use std::{io, path::Path};

const MAX_MOUNTS: usize = 32;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompiledPolicy {
    pub fs_write: EffectMode,
    pub isolated_mnt_ids: Vec<u64>,
    shm_device: u32,
}

#[repr(C)]
pub(super) struct KernelPolicy {
    epoch: u64,
    fs_write_mode: u32,
    shm_device: u32,
    mounts: [u64; MAX_MOUNTS],
}

impl CompiledPolicy {
    pub fn compile(
        rules: &DomainEffectRules,
        (isolated_mnt_ids, shm_device): (Vec<u64>, u32),
    ) -> Result<Self, String> {
        if isolated_mnt_ids.len() > MAX_MOUNTS {
            return Err("too many isolated mounts".into());
        }
        let fs_write = match rules.fs_write.unwrap_or(EffectMode::Allow) {
            EffectMode::Simulate => EffectMode::Block,
            mode => mode,
        };
        Ok(Self {
            fs_write,
            isolated_mnt_ids,
            shm_device,
        })
    }

    pub(super) fn kernel_policy(&self, epoch: u64) -> KernelPolicy {
        let mut mounts = [0; MAX_MOUNTS];
        mounts[..self.isolated_mnt_ids.len()].copy_from_slice(&self.isolated_mnt_ids);
        let fs_write_mode = match self.fs_write {
            EffectMode::Allow => 0,
            EffectMode::Block | EffectMode::Simulate => 2,
            EffectMode::Deny => 3,
        };
        KernelPolicy {
            epoch,
            fs_write_mode,
            shm_device: self.shm_device,
            mounts,
        }
    }
}

pub fn mount_id(path: &Path) -> io::Result<u64> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(path.as_os_str().as_bytes())?;
    const MNT_ID_UNIQUE: u32 = 0x4000;
    for mask in [MNT_ID_UNIQUE, libc::STATX_MNT_ID] {
        let mut stat: libc::statx = unsafe { std::mem::zeroed() };
        let status = unsafe { libc::statx(libc::AT_FDCWD, path.as_ptr(), 0, mask, &mut stat) };
        if status == 0 && stat.stx_mask & mask != 0 {
            return Ok(stat.stx_mnt_id);
        }
        if status < 0 {
            let error = io::Error::last_os_error();
            if mask == libc::STATX_MNT_ID || error.raw_os_error() != Some(libc::EINVAL) {
                return Err(error);
            }
        }
    }
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "statx did not report a mount ID",
    ))
}
