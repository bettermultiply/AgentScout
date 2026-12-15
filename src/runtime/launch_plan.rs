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
    RemountRo {
        target: PathBuf,
    },
    Dir {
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
            | MountEntry::RemountRo { target }
            | MountEntry::Dir { target } => Some(target),
        }
    }
}

/// A tmpfs root with read-only host binds allows mount targets absent from the host root.
pub fn sandbox_root_needs_assembly(entries: &[MountEntry]) -> bool {
    entries
        .iter()
        .filter_map(MountEntry::target)
        .any(|target| !target.exists())
}

pub fn base_mount_entries() -> Vec<MountEntry> {
    vec![
        MountEntry::RoBind {
            source: PathBuf::from("/"),
            target: PathBuf::from("/"),
        },
        MountEntry::Proc {
            target: PathBuf::from("/proc"),
        },
        MountEntry::Dev {
            target: PathBuf::from("/dev"),
        },
    ]
}
