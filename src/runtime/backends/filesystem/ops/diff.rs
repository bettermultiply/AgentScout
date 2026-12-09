
use super::*;

impl FilesystemBackend {
    pub fn diff(
        &self,
        base: &str,
        source: &str,
        scope: &[PathScope],
    ) -> Result<FilesystemResult, BackendError> {
        let scopes = normalize_scopes(scope)?;
        let (base_record, source_environment) = {
            let state = self.lock()?;
            let base = Self::resolve_snapshot(&state, base)?;
            let source = Self::resolve_environment(&state, source)?;
            (base, source)
        };
        let mounts = source_environment.selected_mounts(&scopes)?;
        let mut changes = Vec::new();
        for mount in &mounts {
            let in_lower = mount.lower.iter().any(|layer| layer == &base_record.path);
            let mount_changes = if in_lower {
                let (delta, redirects) =
                    self.delta_since(&source_environment, mount, &base_record.path)?;
                changes_from_delta(&delta, &redirects)
            } else if self.mechanism == FilesystemMechanism::Overlay {
                // A mark is a detached upper copy, so diff cost depends only on upper entries.
                let current = read_layer(&mount.upper)?;
                let mark = read_layer_if_exists(&mount.layer_upper(&base_record.path))?;
                changes_from_upper_copy(&current, &mark)
            } else if path_exists(&mount.layer_upper(&base_record.path)) {
                let (_delta, _redirects, raw) =
                    self.btrfs_delta(&source_environment, mount, &base_record.path)?;
                raw
            } else {
                let current = read_layer(&mount.upper)?;
                changes_from_upper_copy(&current, &View::new())
            };
            changes.extend(
                mount_changes
                    .into_iter()
                    .map(|change| prefix_change(&mount.target, change)),
            );
        }
        changes.sort_by(|left, right| left.path.cmp(&right.path));
        changes.dedup_by(|left, right| left.path == right.path && left.kind == right.kind);
        let document = DiffDocument {
            base: base.to_string(),
            source: source.to_string(),
            changes,
        };
        let path = self.diffs_root().join(format!(
            "diff-{}-{}-{}.json",
            std::process::id(),
            self.token(),
            now_nanos()
        ));
        let mut artifact = tempfile::NamedTempFile::new_in(self.diffs_root()).map_err(error)?;
        serde_json::to_writer_pretty(artifact.as_file_mut(), &document).map_err(error)?;
        artifact.persist(&path).map_err(error)?;
        let mut result = FilesystemResult::default();
        result.snapshot_id = Some(source_environment.snapshot_id);
        result.diff_ref = Some(path.display().to_string());
        result.confirmation.metadata_durable = true;
        Ok(result)
    }
}

fn direct_dir_entries(
    layers: &[PathBuf],
    mount: &MountUnit,
    rel_path: &str,
) -> Result<Option<BTreeSet<String>>, BackendError> {
    let mut names = BTreeSet::new();
    let mut exists = false;
    let host_base = mount.base.as_deref().unwrap_or(&mount.target);
    let mut stack: Vec<PathBuf> = Vec::with_capacity(layers.len() + 1);
    stack.push(host_base.to_path_buf());
    stack.extend(layers.iter().cloned());

    'layers: for (idx, layer_root) in stack.iter().enumerate() {
        if idx > 0 && !rel_path.is_empty() {
            for anc in ancestors(rel_path) {
                if let Some(anc_node) = layer_node_at(layer_root, &anc)? {
                    if anc_node.redirect.is_some() {
                        return Ok(None);
                    }
                    if anc_node.is_whiteout() || anc_node.kind != NodeKind::Dir {
                        names.clear();
                        exists = false;
                        continue 'layers;
                    }
                    if anc_node.opaque {
                        names.clear();
                        exists = false;
                    }
                }
            }
        }
        let dir = if rel_path.is_empty() {
            layer_root.clone()
        } else {
            layer_root.join(rel_path)
        };
        let meta = match fs::symlink_metadata(&dir) {
            Ok(meta) => meta,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(error(e)),
        };
        let node = node_from_metadata(&dir, &meta)?;
        if node.is_whiteout() {
            names.clear();
            exists = false;
            continue;
        }
        if node.kind != NodeKind::Dir || node.redirect.is_some() {
            return Ok(None);
        }
        if idx > 0 && node.opaque {
            names.clear();
        }
        exists = true;
        for entry in fs::read_dir(&dir).map_err(error)? {
            let entry = entry.map_err(error)?;
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                return Ok(None);
            };
            let entry_meta = fs::symlink_metadata(entry.path()).map_err(error)?;
            let entry_node = node_from_metadata(&entry.path(), &entry_meta)?;
            if entry_node.is_whiteout() {
                names.remove(&name);
            } else {
                names.insert(name);
            }
        }
    }
    Ok(exists.then_some(names))
}

impl FilesystemBackend {
    pub fn compare_paths(
        &self,
        source: &str,
        target: &str,
        files: &[String],
        dirs: &[String],
    ) -> Result<crate::protocol::contract::PathComparison, BackendError> {
        let mut comparison = crate::protocol::contract::PathComparison::default();
        if files.is_empty() && dirs.is_empty() {
            return Ok(comparison);
        }
        let (base_record, source_env, target_env) = {
            let state = self.lock()?;
            let source_env = Self::resolve_environment(&state, source)?;
            let target_env = Self::resolve_environment(&state, target)?;
            let Some(base_id) = source_env.base_snapshot_id.as_deref() else {
                return Ok(comparison);
            };
            let base = Self::resolve_snapshot(&state, base_id)?;
            (base, source_env, target_env)
        };

        for file in files {
            let path = Path::new(file);
            let Some(source_mount) = source_env.mount_for_path(path) else {
                continue;
            };
            let Some(target_mount) = target_env.mount_by_target(&source_mount.target) else {
                continue;
            };
            let Ok(rel) = path.strip_prefix(&source_mount.target) else {
                continue;
            };
            let Some(rel_str) = rel.to_str() else {
                continue;
            };
            if rel_str.is_empty() {
                continue;
            }
            let base_layers = Self::snapshot_mount_layers(&base_record, source_mount);
            let Ok(base_node) = resolve_path_in_layers(&base_layers, source_mount, rel_str) else {
                continue;
            };
            let Ok(target_node) = resolve_path_in_environment(target_mount, rel_str) else {
                continue;
            };
            if equivalent(base_node.as_ref(), target_node.as_ref()) {
                comparison.unchanged_files.push(file.clone());
            }
        }

        for dir in dirs {
            let path = Path::new(dir);
            let Some(source_mount) = source_env.mount_for_path(path) else {
                continue;
            };
            let Some(target_mount) = target_env.mount_by_target(&source_mount.target) else {
                continue;
            };
            let Ok(rel) = path.strip_prefix(&source_mount.target) else {
                continue;
            };
            let Some(rel_str) = rel.to_str() else {
                continue;
            };
            let base_layers: Vec<PathBuf> = Self::snapshot_mount_layers(&base_record, source_mount)
                .iter()
                .map(|layer| source_mount.layer_upper(layer))
                .collect();
            let mut target_layers: Vec<PathBuf> = target_mount
                .lower
                .iter()
                .map(|layer| target_mount.layer_upper(layer))
                .collect();
            target_layers.push(target_mount.upper.clone());

            let Ok(Some(base_entries)) = direct_dir_entries(&base_layers, source_mount, rel_str) else {
                continue;
            };
            let Ok(Some(target_entries)) = direct_dir_entries(&target_layers, target_mount, rel_str) else {
                continue;
            };
            if base_entries == target_entries {
                comparison.unchanged_dirs.push(dir.clone());
            }
        }

        Ok(comparison)
    }
}

#[cfg(test)]
mod compare_tests {
    use super::direct_dir_entries;
    use crate::runtime::backends::filesystem::state::MountUnit;
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn direct_dir_entries_ignores_file_edits_but_detects_adds() {
        let root = tempdir().unwrap();
        let base_dir = root.path().join("base");
        let layer1 = root.path().join("layer1");
        let layer2 = root.path().join("layer2");
        fs::create_dir_all(base_dir.join("src")).unwrap();
        fs::create_dir_all(layer1.join("src")).unwrap();
        fs::create_dir_all(layer2.join("src")).unwrap();
        fs::write(base_dir.join("src/a.py"), b"v1").unwrap();
        // layer1 modifies existing file a.py only -> direct entries unchanged
        fs::write(layer1.join("src/a.py"), b"v2").unwrap();
        // layer2 adds a new file b.py -> direct entries changed
        fs::write(layer2.join("src/b.py"), b"new").unwrap();

        let mount = MountUnit {
            target: root.path().join("ws"),
            base: Some(base_dir),
            publish: false,
            upper: layer1.clone(),
            work: root.path().join("work"),
            lower: vec![],
            layer_key: "k".into(),
            volume_is_subvolume: false,
        };

        let base_entries = direct_dir_entries(&[], &mount, "src").unwrap().unwrap();
        let edited_entries = direct_dir_entries(&[layer1], &mount, "src").unwrap().unwrap();
        let added_entries = direct_dir_entries(&[layer2], &mount, "src").unwrap().unwrap();

        assert_eq!(base_entries, edited_entries);
        assert_ne!(base_entries, added_entries);
        assert!(added_entries.contains("b.py"));
    }
}
