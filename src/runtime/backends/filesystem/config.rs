
use std::path::PathBuf;

#[derive(Debug, Clone)]
pub struct FilesystemConfig {
    pub state_directory: PathBuf,
    pub btrfs_path: PathBuf,
    pub fork_flatten_entry_limit: usize,
    #[doc(hidden)]
    pub action_reads_no_dedup: bool,
}

impl FilesystemConfig {
    pub fn new(state_directory: impl Into<PathBuf>) -> Self {
        Self {
            state_directory: state_directory.into(),
            btrfs_path: PathBuf::from("btrfs"),
            fork_flatten_entry_limit: super::DEFAULT_FORK_FLATTEN_ENTRY_LIMIT,
            action_reads_no_dedup: false,
        }
    }


}
