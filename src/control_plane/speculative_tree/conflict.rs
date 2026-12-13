use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use serde_json::{Value, json};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ActionPathEntry {
    pub action_id: String,
    pub paths: BTreeSet<String>,
    pub published_paths: BTreeSet<String>,
    pub dir_listings: BTreeSet<String>,
    pub truncated: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct AuthorityWriteSummary {
    pub available: bool,
    pub paths: BTreeSet<String>,
    pub truncated: bool,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct FreshnessInputs {
    pub action_ids: Vec<String>,
    pub action_reads: Vec<ActionPathEntry>,
    pub action_writes: Vec<ActionPathEntry>,
    pub authority_writes: AuthorityWriteSummary,
}

pub(crate) fn parent_dir(path: &str) -> Option<&str> {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        return None;
    }
    match trimmed.rfind('/') {
        Some(0) => Some("/"),
        Some(idx) => Some(&trimmed[..idx]),
        None => Some("."),
    }
}

fn prefix_matches_path(prefix: &str, path: &str) -> bool {
    if prefix == "/" {
        return true;
    }
    let bare = &prefix[..prefix.len() - 1];
    path == bare || path.starts_with(prefix)
}

pub(crate) fn paths_overlap(paths_a: &BTreeSet<String>, paths_b: &BTreeSet<String>) -> bool {
    if paths_a.is_empty() || paths_b.is_empty() {
        return false;
    }
    for pa in paths_a {
        if let Some(bare_a) = pa.strip_suffix('/') {
            if bare_a.is_empty()
                || paths_b.iter().any(|pb| {
                    pb == bare_a
                        || pb.starts_with(pa.as_str())
                        || pb
                            .strip_suffix('/')
                            .is_some_and(|bare_b| bare_b.is_empty() || bare_a.starts_with(pb.as_str()))
                })
            {
                return true;
            }
        } else if paths_b.contains(pa)
            || paths_b
                .iter()
                .any(|pb| pb.ends_with('/') && prefix_matches_path(pb, pa))
        {
            return true;
        }
    }
    false
}

pub(crate) fn dir_listings_overlap(
    dir_listings: &BTreeSet<String>,
    write_paths: &BTreeSet<String>,
) -> bool {
    if dir_listings.is_empty() || write_paths.is_empty() {
        return false;
    }
    write_paths
        .iter()
        .any(|w| parent_dir(w).is_some_and(|parent| dir_listings.contains(parent)))
}

pub(crate) fn matching_overlaps(
    read_paths: &BTreeSet<String>,
    dir_listings: &BTreeSet<String>,
    write_paths: &BTreeSet<String>,
) -> (Vec<String>, Vec<String>) {
    let mut files = BTreeSet::new();
    let mut dirs = BTreeSet::new();
    for write in write_paths {
        if !write.ends_with('/') && read_paths.contains(write) {
            files.insert(write.clone());
        }
        if let Some(parent) = parent_dir(write)
            && dir_listings.contains(parent)
        {
            dirs.insert(parent.to_owned());
        }
    }
    (files.into_iter().collect(), dirs.into_iter().collect())
}

pub(crate) fn compute_action_freshness(
    inputs: &FreshnessInputs,
    unchanged_files: &[String],
    unchanged_dirs: &[String],
    ignore_globs: &[String],
) -> Value {
    if !inputs.authority_writes.available {
        return json!({"available": false, "statuses": {}});
    }

    let is_ignored = |path: &str| {
        !ignore_globs.is_empty()
            && crate::control_plane::policy::path_matches_any_glob(path, ignore_globs)
    };
    let auth_writes_paths: BTreeSet<String> = inputs
        .authority_writes
        .paths
        .iter()
        .filter(|p| !is_ignored(p))
        .cloned()
        .collect();
    let auth_writes_truncated = inputs.authority_writes.truncated;

    let unchanged_file_set: HashSet<&str> = unchanged_files.iter().map(String::as_str).collect();
    let unchanged_dir_set: HashSet<&str> = unchanged_dirs.iter().map(String::as_str).collect();
    let effective_auth_file_writes: BTreeSet<String> = auth_writes_paths
        .iter()
        .filter(|p| !unchanged_file_set.contains(p.as_str()))
        .cloned()
        .collect();

    let reads_by_action: HashMap<&str, &ActionPathEntry> = inputs
        .action_reads
        .iter()
        .filter(|rec| !rec.action_id.is_empty())
        .map(|rec| (rec.action_id.as_str(), rec))
        .collect();
    let writes_by_action: HashMap<&str, &ActionPathEntry> = inputs
        .action_writes
        .iter()
        .filter(|rec| !rec.action_id.is_empty())
        .map(|rec| (rec.action_id.as_str(), rec))
        .collect();

    let mut tainted_writes: BTreeSet<String> = BTreeSet::new();
    let mut tainted_writes_truncated = false;
    let mut statuses: BTreeMap<String, &'static str> = BTreeMap::new();
    let mut waw_conflicts: BTreeSet<String> = BTreeSet::new();
    let mut raw_deps: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut waw_deps: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut prior_writers: Vec<(&str, &BTreeSet<String>)> = Vec::new();

    for action_id in &inputs.action_ids {
        if action_id.is_empty() {
            continue;
        }
        let read_rec = reads_by_action.get(action_id.as_str()).copied();
        let write_rec = writes_by_action.get(action_id.as_str()).copied();

        if let Some(w) = write_rec
            && !w.published_paths.is_empty()
            && (auth_writes_truncated
                || paths_overlap(&w.published_paths, &effective_auth_file_writes))
        {
            waw_conflicts.insert(action_id.clone());
        }

        if let Some(r) = read_rec {
            let deps: Vec<String> = prior_writers
                .iter()
                .filter(|(_, prior_paths)| {
                    paths_overlap(&r.paths, prior_paths)
                        || dir_listings_overlap(&r.dir_listings, prior_paths)
                })
                .map(|(prior_id, _)| (*prior_id).to_owned())
                .collect();
            if !deps.is_empty() {
                raw_deps.insert(action_id.clone(), deps);
            }
        }

        if let Some(w) = write_rec
            && !w.published_paths.is_empty()
        {
            let deps: Vec<String> = prior_writers
                .iter()
                .filter(|(_, prior_paths)| paths_overlap(&w.published_paths, prior_paths))
                .map(|(prior_id, _)| (*prior_id).to_owned())
                .collect();
            if !deps.is_empty() {
                waw_deps.insert(action_id.clone(), deps);
            }
        }

        let has_writes = auth_writes_truncated
            || !auth_writes_paths.is_empty()
            || tainted_writes_truncated
            || !tainted_writes.is_empty();
        let status = if !has_writes {
            "fresh"
        } else {
            match read_rec {
                None => "unknown",
                Some(r) if r.truncated => "unknown",
                Some(_) if auth_writes_truncated || tainted_writes_truncated => "tainted",
                Some(r) => {
                    let effective_read_dirs: BTreeSet<String> = r
                        .dir_listings
                        .iter()
                        .filter(|d| !unchanged_dir_set.contains(d.as_str()))
                        .cloned()
                        .collect();
                    let auth_conflict = paths_overlap(&r.paths, &effective_auth_file_writes)
                        || dir_listings_overlap(&effective_read_dirs, &auth_writes_paths);
                    let tainted_conflict = paths_overlap(&r.paths, &tainted_writes)
                        || dir_listings_overlap(&r.dir_listings, &tainted_writes);
                    if auth_conflict || tainted_conflict {
                        "tainted"
                    } else {
                        "fresh"
                    }
                }
            }
        };

        statuses.insert(action_id.clone(), status);
        if matches!(status, "tainted" | "unknown")
            && let Some(w) = write_rec
        {
            if w.truncated {
                tainted_writes_truncated = true;
            } else {
                tainted_writes.extend(w.paths.iter().filter(|p| !is_ignored(p)).cloned());
            }
        }

        if let Some(w) = write_rec
            && !w.published_paths.is_empty()
        {
            prior_writers.push((action_id.as_str(), &w.published_paths));
        }
    }

    json!({
        "available": true,
        "statuses": statuses,
        "waw_conflicts": waw_conflicts,
        "raw_deps": raw_deps,
        "waw_deps": waw_deps,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(items: &[&str]) -> BTreeSet<String> {
        items.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn paths_overlap_is_symmetric_for_trailing_slash_prefixes() {
        assert!(paths_overlap(&set(&["/work/src/"]), &set(&["/work/src/lib.rs"])));
        assert!(paths_overlap(&set(&["/work/src/lib.rs"]), &set(&["/work/src/"])));
        assert!(paths_overlap(&set(&["/work/src/"]), &set(&["/work/src/sub/"])));
        assert!(!paths_overlap(&set(&["/work/src/"]), &set(&["/work/src2/lib.rs"])));
    }

    #[test]
    fn compute_action_freshness_emits_waw_conflicts_and_intra_branch_deps() {
        let inputs = FreshnessInputs {
            action_ids: vec!["a1".into(), "a2".into(), "a3".into()],
            action_reads: vec![
                ActionPathEntry {
                    action_id: "a1".into(),
                    paths: set(&["/work/in.py"]),
                    ..Default::default()
                },
                ActionPathEntry {
                    action_id: "a2".into(),
                    paths: set(&["/work/out.py"]),
                    ..Default::default()
                },
                ActionPathEntry {
                    action_id: "a3".into(),
                    paths: set(&["/work/other.py"]),
                    ..Default::default()
                },
            ],
            action_writes: vec![
                ActionPathEntry {
                    action_id: "a1".into(),
                    paths: set(&["/work/out.py"]),
                    published_paths: set(&["/work/out.py"]),
                    ..Default::default()
                },
                ActionPathEntry {
                    action_id: "a3".into(),
                    paths: set(&["/work/out.py", "/work/auth_hit.py"]),
                    published_paths: set(&["/work/out.py", "/work/auth_hit.py"]),
                    ..Default::default()
                },
            ],
            authority_writes: AuthorityWriteSummary {
                available: true,
                paths: set(&["/work/auth_hit.py"]),
                truncated: false,
            },
        };
        let out = compute_action_freshness(&inputs, &[], &[], &[]);
        assert_eq!(out["statuses"]["a1"], json!("fresh"));
        assert_eq!(out["statuses"]["a2"], json!("fresh"));
        assert_eq!(out["statuses"]["a3"], json!("fresh"));
        assert_eq!(out["waw_conflicts"], json!(["a3"]));
        assert_eq!(out["raw_deps"]["a2"], json!(["a1"]));
        assert_eq!(out["waw_deps"]["a3"], json!(["a1"]));
    }
}
