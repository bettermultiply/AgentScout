use std::path::PathBuf;

use super::layer::*;

pub(crate) fn source_content_source(maps: &[View], path: &str) -> Option<PathBuf> {
    for map in maps.iter().rev() {
        if let Some(node) = map.get(path) {
            if node.is_whiteout() {
                return None;
            }
            if node.metacopy {
                continue;
            }
            return node.source.clone();
        }
    }
    None
}
