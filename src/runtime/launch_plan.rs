use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Default)]
pub struct LaunchFragment {
    pub mounts: Vec<MountEntry>,
    pub chdir: Option<PathBuf>,
    pub env: BTreeMap<String, String>,
    pub holder_directory: Option<PathBuf>,
    pub identity: Option<(u32, u32)>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub enum MountEntry {
    RoBind {
        source: PathBuf,
        target: PathBuf,
    },
    Bind {
        source: PathBuf,
        target: PathBuf,
    },
    Overlay {
        /// Bottom to top.
        lowers: Vec<PathBuf>,
        upper: PathBuf,
        work: PathBuf,
        target: PathBuf,
    },
    Proc {
        target: PathBuf,
    },
    Dev {
        target: PathBuf,
    },
    Tmpfs {
        target: PathBuf,
    },
    MaskFile {
        target: PathBuf,
    },
}

impl MountEntry {
    pub fn target(&self) -> Option<&Path> {
        match self {
            MountEntry::RoBind { target, .. }
            | MountEntry::Bind { target, .. }
            | MountEntry::Overlay { target, .. }
            | MountEntry::Proc { target }
            | MountEntry::Dev { target }
            | MountEntry::Tmpfs { target }
            | MountEntry::MaskFile { target } => Some(target),
        }
    }
}

pub fn base_mount_entries() -> Vec<MountEntry> {
    vec![
        MountEntry::RoBind {
            source: PathBuf::from("/sys"),
            target: PathBuf::from("/sys"),
        },
        MountEntry::Proc {
            target: PathBuf::from("/proc"),
        },
        MountEntry::Dev {
            target: PathBuf::from("/dev"),
        },
    ]
}

pub(crate) fn unprivileged_identity(
    launch: &crate::protocol::contract::AgentLaunch,
) -> Result<(u32, u32), crate::runtime::backend::BackendError> {
    let (current_uid, current_gid) = unsafe { (libc::geteuid(), libc::getegid()) };
    let (uid, gid) = (launch.uid.unwrap_or(current_uid), launch.gid.unwrap_or(current_gid));
    if uid == 0 || gid == 0 || uid == u32::MAX || gid == u32::MAX {
        return Err(crate::runtime::backend::BackendError::new("a non-root caller UID and GID are required"));
    }
    Ok((uid, gid))
}
