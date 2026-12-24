use super::{BranchProgress, Value};
use serde::{Deserialize, Serialize};
use serde_json::{Map, json};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashSet};

const RING_CAP: usize = 32;
const MAX_TOOL_BUCKETS: usize = 32;
const MAX_MODEL_BUCKETS: usize = 16;

pub(crate) fn mount_matches(target: &str, path: &str) -> bool {
    let clean = if path.len() > 1 {
        path.trim_end_matches('/')
    } else {
        path
    };
    if target == "/" {
        clean.starts_with('/')
    } else {
        clean == target
            || (clean.starts_with(target) && clean.as_bytes().get(target.len()) == Some(&b'/'))
    }
}

pub(crate) struct MountResolver<'a> {
    mounts: &'a [super::MountSpec],
}

impl<'a> MountResolver<'a> {
    pub(crate) fn new(mounts: &'a [super::MountSpec]) -> Self {
        Self { mounts }
    }

    fn synthetic_target(path: &str, is_dir_entry: bool) -> String {
        let clean = if path.len() > 1 {
            path.trim_end_matches('/')
        } else {
            path
        };
        match clean.strip_prefix('/') {
            Some(rest) if !rest.is_empty() => match rest.split_once('/') {
                Some((first, _)) => format!("/{first}"),
                None if is_dir_entry => format!("/{rest}"),
                None => "/".to_owned(),
            },
            _ => "/".to_owned(),
        }
    }

    pub(crate) fn publish_for_mount(&self, target: &str) -> bool {
        if let Some(m) = self.mounts.iter().find(|m| m.target == target) {
            return m.publish;
        }
        true
    }

    pub(crate) fn attribute_single(&self, path: &str, default_publish: bool) -> (String, bool) {
        if !self.mounts.is_empty()
            && let Some(m) = self.mounts.iter().find(|m| mount_matches(&m.target, path))
        {
            return (m.target.clone(), m.publish);
        }
        (
            Self::synthetic_target(path, path.ends_with('/')),
            default_publish,
        )
    }

    fn attribute_entry(
        &self,
        path: &str,
        is_read: bool,
        is_dir_entry: bool,
    ) -> Result<Vec<(String, bool, String)>, ()> {
        if !self.mounts.is_empty() {
            if let Some(m) = self.mounts.iter().find(|m| mount_matches(&m.target, path)) {
                return Ok(vec![(m.target.clone(), m.publish, path.to_owned())]);
            }
            if path.ends_with('/') {
                let covered: Vec<_> = self
                    .mounts
                    .iter()
                    .filter(|m| path == "/" || m.target.starts_with(path))
                    .map(|m| {
                        let projected = if m.target == "/" {
                            "/".to_owned()
                        } else {
                            format!("{}/", m.target)
                        };
                        (m.target.clone(), m.publish, projected)
                    })
                    .collect();
                if is_read || !covered.is_empty() {
                    return Ok(covered);
                }
                return Err(());
            }
            if is_read {
                return Ok(Vec::new());
            }
            return Err(());
        }

        Ok(vec![(
            Self::synthetic_target(path, is_dir_entry),
            true,
            path.to_owned(),
        )])
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct MountSummaryBucket {
    pub publish: bool,
    pub paths: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub dir_listings: BTreeSet<String>,
}

impl MountSummaryBucket {
    fn is_empty(&self) -> bool {
        self.paths.is_empty() && self.dir_listings.is_empty()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct MountActionBucket {
    pub paths: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub dir_listings: BTreeSet<String>,
}

impl MountActionBucket {
    fn is_empty(&self) -> bool {
        self.paths.is_empty() && self.dir_listings.is_empty()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
struct ActionPaths {
    #[serde(default)]
    mounts: BTreeMap<String, MountSummaryBucket>,
    #[serde(default)]
    by_action: Vec<PathRecord>,
    #[serde(default)]
    truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct PathRecord {
    action_id: String,
    #[serde(default)]
    mounts: BTreeMap<String, MountActionBucket>,
    #[serde(default)]
    truncated: bool,
}

impl ActionPaths {
    fn insert_path(
        summary: &mut BTreeMap<String, MountSummaryBucket>,
        per_action: &mut BTreeMap<String, MountActionBucket>,
        target: String,
        publish: bool,
        path: String,
    ) {
        per_action.entry(target.clone()).or_default().paths.insert(path.clone());
        summary
            .entry(target)
            .or_insert_with(|| MountSummaryBucket {
                publish,
                paths: BTreeSet::new(),
                dir_listings: BTreeSet::new(),
            })
            .paths
            .insert(path);
    }

    fn insert_dir_listing(
        summary: &mut BTreeMap<String, MountSummaryBucket>,
        per_action: &mut BTreeMap<String, MountActionBucket>,
        target: String,
        publish: bool,
        dir: String,
    ) {
        per_action
            .entry(target.clone())
            .or_default()
            .dir_listings
            .insert(dir.clone());
        summary
            .entry(target)
            .or_insert_with(|| MountSummaryBucket {
                publish,
                paths: BTreeSet::new(),
                dir_listings: BTreeSet::new(),
            })
            .dir_listings
            .insert(dir);
    }

    fn record(
        &mut self,
        action_id: &str,
        evidence: Option<&Value>,
        is_read: bool,
        resolver: &MountResolver<'_>,
    ) {
        let mut truncated = evidence
            .and_then(|v| v["truncated"].as_bool())
            .unwrap_or(true);
        let mut action_mounts: BTreeMap<String, MountActionBucket> = BTreeMap::new();

        if let Some(entries) = evidence.and_then(|v| v["paths"].as_array()) {
            for entry in entries {
                if let Some(path) = entry.as_str().filter(|path| valid_path(path, true)) {
                    match resolver.attribute_entry(path, is_read, path.ends_with('/')) {
                        Ok(attributed) => {
                            for (target, publish, resolved_path) in attributed {
                                Self::insert_path(
                                    &mut self.mounts,
                                    &mut action_mounts,
                                    target,
                                    publish,
                                    resolved_path,
                                );
                            }
                        }
                        Err(()) => truncated = true,
                    }
                } else {
                    truncated = true;
                }
            }
            if is_read
                && let Some(dir_entries) = evidence.and_then(|v| v["dir_listings"].as_array())
            {
                for entry in dir_entries {
                    if let Some(dir) = entry.as_str().filter(|path| valid_path(path, false)) {
                        match resolver.attribute_entry(dir, true, true) {
                            Ok(attributed) => {
                                for (target, publish, resolved_dir) in attributed {
                                    Self::insert_dir_listing(
                                        &mut self.mounts,
                                        &mut action_mounts,
                                        target,
                                        publish,
                                        resolved_dir,
                                    );
                                }
                            }
                            Err(()) => truncated = true,
                        }
                    } else {
                        truncated = true;
                    }
                }
            }
        } else {
            truncated = true;
        }

        action_mounts.retain(|_, b| !b.is_empty());
        self.mounts.retain(|_, b| !b.is_empty());
        self.truncated |= truncated;
        self.by_action.push(PathRecord {
            action_id: action_id.to_owned(),
            mounts: action_mounts,
            truncated,
        });
    }

    fn prepend(&mut self, ancestor: &Self) {
        let mut combined = ancestor.by_action.clone();
        let existing: std::collections::HashSet<&str> =
            combined.iter().map(|r| r.action_id.as_str()).collect();
        let suffix: Vec<_> = self
            .by_action
            .iter()
            .filter(|r| !existing.contains(r.action_id.as_str()))
            .cloned()
            .collect();
        combined.extend(suffix);
        self.by_action = combined;
        for (target, bucket) in &ancestor.mounts {
            let entry = self
                .mounts
                .entry(target.clone())
                .or_insert_with(|| MountSummaryBucket {
                    publish: bucket.publish,
                    paths: BTreeSet::new(),
                    dir_listings: BTreeSet::new(),
                });
            entry.paths.extend(bucket.paths.iter().cloned());
            entry.dir_listings.extend(bucket.dir_listings.iter().cloned());
        }
        self.truncated |= ancestor.truncated;
    }

    fn all_paths(&self) -> BTreeSet<String> {
        self.mounts
            .values()
            .flat_map(|b| b.paths.iter().cloned())
            .collect()
    }

    fn all_dir_listings(&self) -> BTreeSet<String> {
        self.mounts
            .values()
            .flat_map(|b| b.dir_listings.iter().cloned())
            .collect()
    }

    fn to_entries(&self) -> Vec<super::conflict::ActionPathEntry> {
        self.by_action
            .iter()
            .map(|rec| {
                let mut paths = BTreeSet::new();
                let mut published_paths = BTreeSet::new();
                let mut dir_listings = BTreeSet::new();
                for (target, bucket) in &rec.mounts {
                    let publish = self.mounts.get(target).is_none_or(|m| m.publish);
                    paths.extend(bucket.paths.iter().cloned());
                    if publish {
                        published_paths.extend(bucket.paths.iter().cloned());
                    }
                    dir_listings.extend(bucket.dir_listings.iter().cloned());
                }
                super::conflict::ActionPathEntry {
                    action_id: rec.action_id.clone(),
                    paths,
                    published_paths,
                    dir_listings,
                    truncated: rec.truncated,
                }
            })
            .collect()
    }

    fn summary_for_actions(
        &self,
        action_ids: &std::collections::HashSet<&str>,
        replacement: Option<(&str, &BTreeSet<String>, bool)>,
    ) -> super::conflict::AuthorityWriteSummary {
        let mut paths = BTreeSet::new();
        let mut truncated = false;
        for record in &self.by_action {
            if replacement.is_some_and(|(id, _, _)| id == record.action_id) {
                continue;
            }
            if action_ids.contains(record.action_id.as_str()) {
                for bucket in record.mounts.values() {
                    paths.extend(bucket.paths.iter().cloned());
                }
                truncated |= record.truncated;
            }
        }
        if let Some((_, rep_paths, rep_truncated)) = replacement {
            paths.extend(rep_paths.iter().cloned());
            truncated |= rep_truncated;
        }
        super::conflict::AuthorityWriteSummary {
            available: true,
            paths,
            truncated,
        }
    }

    fn slice_for_actions(&self, action_ids: &std::collections::HashSet<&str>, replacement: Option<(&Self, &str)>) -> Value {
        let mut filtered = Vec::new();
        let mut mounts: BTreeMap<String, MountSummaryBucket> = BTreeMap::new();
        let mut truncated = false;
        let records = self.by_action.iter().filter(|r| replacement.is_none_or(|(_, id)| id != r.action_id))
            .map(|r| (r, &self.mounts))
            .chain(replacement.into_iter().flat_map(|(paths, _)| paths.by_action.iter().map(|r| (r, &paths.mounts))));
        for (record, summaries) in records {
            if action_ids.contains(record.action_id.as_str()) || replacement.is_some_and(|(_, id)| id == record.action_id) {
                for (target, bucket) in &record.mounts {
                    if bucket.is_empty() {
                        continue;
                    }
                    let publish = summaries.get(target).is_none_or(|m| m.publish);
                    let entry = mounts.entry(target.clone()).or_insert_with(|| MountSummaryBucket {
                        publish,
                        paths: BTreeSet::new(),
                        dir_listings: BTreeSet::new(),
                    });
                    entry.paths.extend(bucket.paths.iter().cloned());
                    entry.dir_listings.extend(bucket.dir_listings.iter().cloned());
                }
                truncated |= record.truncated;
                filtered.push(record);
            }
        }
        mounts.retain(|_, b| !b.is_empty());
        json!({
            "mounts": mounts,
            "by_action": filtered,
            "truncated": truncated,
        })
    }
}

pub(super) fn valid_path(path: &str, allow_trailing_slash: bool) -> bool {
    let Some(relative) = path.strip_prefix('/') else {
        return false;
    };
    let body = if allow_trailing_slash {
        relative.strip_suffix('/').unwrap_or(relative)
    } else {
        relative
    };
    relative.is_empty()
        || (!body.contains('\0') && body.split('/').all(|part| !matches!(part, "" | "." | "..")))
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub(super) struct ActionWrites(ActionPaths);

impl ActionWrites {
    pub(super) fn record(
        &mut self,
        action_id: &str,
        evidence: Option<&Value>,
        resolver: &MountResolver<'_>,
    ) {
        let writes = evidence.and_then(|e| e.get("action_writes"));
        if writes.is_some() {
            self.0.record(action_id, writes, false, resolver);
        }
    }

    pub(crate) fn selection_for_action(
        &self,
        action_id: &str,
    ) -> Option<Result<(BTreeSet<String>, BTreeSet<String>), &'static str>> {
        let entry = self
            .0
            .by_action
            .iter()
            .rfind(|entry| entry.action_id == action_id)?;
        if entry.truncated {
            return Some(Err("action write tracking was truncated"));
        }
        let mut published = BTreeSet::new();
        let mut all = BTreeSet::new();
        for (target, bucket) in &entry.mounts {
            let is_published = self.0.mounts.get(target).is_none_or(|m| m.publish);
            if is_published {
                if bucket.paths.iter().any(|p| p.ends_with('/')) {
                    return Some(Err("action write tracking contains folded directory prefix"));
                }
                published.extend(bucket.paths.iter().cloned());
            }
            all.extend(bucket.paths.iter().filter(|p| !p.ends_with('/')).cloned());
        }
        Some(Ok((published, all)))
    }

}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub(super) struct ActionReads(ActionPaths);

impl ActionReads {
    pub(super) fn record(
        &mut self,
        action_id: &str,
        evidence: Option<&Value>,
        resolver: &MountResolver<'_>,
    ) {
        let reads = evidence.and_then(|e| e.get("action_reads"));
        if reads.is_some() {
            self.0.record(action_id, reads, true, resolver);
        }
    }

    pub(crate) fn is_truncated(&self) -> bool {
        self.0.truncated
    }

    pub(crate) fn all_paths_and_dirs(&self) -> (BTreeSet<String>, BTreeSet<String>) {
        (self.0.all_paths(), self.0.all_dir_listings())
    }

    pub(crate) fn overlaps_writes(&self, write_paths: &BTreeSet<String>) -> bool {
        if write_paths.is_empty() {
            return false;
        }
        self.0.mounts.values().any(|bucket| {
            super::conflict::paths_overlap(&bucket.paths, write_paths)
                || super::conflict::dir_listings_overlap(&bucket.dir_listings, write_paths)
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct NetAccess {
    host: String,
    port: u16,
    method: Option<String>,
    simulated: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub(super) struct ActionNetAccesses {
    by_action: Vec<NetAccessRecord>,
    accesses: BTreeSet<NetAccess>,
    truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct NetAccessRecord {
    action_id: String,
    accesses: BTreeSet<NetAccess>,
    truncated: bool,
}

impl ActionNetAccesses {
    pub(super) fn record(&mut self, action_id: &str, evidence: Option<&Value>) {
        let mut truncated = evidence
            .and_then(|value| value["truncated"].as_bool())
            .unwrap_or(true);
        let mut accesses = BTreeSet::new();
        if let Some(entries) = evidence.and_then(|value| value["accesses"].as_array()) {
            for entry in entries {
                match NetAccess::deserialize(entry) {
                    Ok(access) => {
                        accesses.insert(access);
                    }
                    Err(_) => truncated = true,
                }
            }
        } else {
            truncated = true;
        }
        self.accesses.extend(accesses.iter().cloned());
        self.truncated |= truncated;
        self.by_action.push(NetAccessRecord {
            action_id: action_id.into(),
            accesses,
            truncated,
        });
    }
}

#[derive(Debug, Default)]
struct CachedJson(RefCell<Option<(u64, Value)>>);

impl Clone for CachedJson {
    fn clone(&self) -> Self {
        Self::default()
    }
}

impl PartialEq for CachedJson {
    fn eq(&self, _other: &Self) -> bool {
        true
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct LatencyRing {
    samples: [u32; RING_CAP],
    len: u8,
    head: u8,
    last_ms: u32,
    total_count: u32,
}

impl Default for LatencyRing {
    fn default() -> Self {
        Self {
            samples: [0; RING_CAP],
            len: 0,
            head: 0,
            last_ms: 0,
            total_count: 0,
        }
    }
}

impl LatencyRing {
    fn push(&mut self, duration_ms: u64) {
        let ms = u32::try_from(duration_ms).unwrap_or(u32::MAX);
        self.samples[usize::from(self.head)] = ms;
        self.head = (self.head + 1) & (RING_CAP as u8 - 1);
        if usize::from(self.len) < RING_CAP {
            self.len += 1;
        }
        self.last_ms = ms;
        self.total_count = self.total_count.saturating_add(1);
    }

    fn percentiles(&self) -> (u32, u32) {
        let n = usize::from(self.len);
        if n == 0 {
            return (0, 0);
        }
        let mut buf = self.samples;
        let slice = &mut buf[..n];
        let p50_idx = (n - 1) / 2;
        let p90_idx = ((n - 1) * 9) / 10;
        let (_, p50, right) = slice.select_nth_unstable(p50_idx);
        let p50 = *p50;
        let p90 = if p90_idx == p50_idx {
            p50
        } else {
            *right.select_nth_unstable(p90_idx - p50_idx - 1).1
        };
        (p50, p90)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ToolBucket {
    key: String,
    last_seq: u32,
    latency: LatencyRing,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub(super) struct ToolLatencyMetrics {
    buckets: Vec<ToolBucket>,
    seq: u32,
    revision: u64,
    #[serde(skip)]
    cache: CachedJson,
}

impl ToolLatencyMetrics {
    pub(super) fn record_tool(&mut self, tool_name: &str, duration_ms: u64) {
        self.record_key(tool_name, duration_ms);
    }

    fn record_key(&mut self, key: &str, duration_ms: u64) {
        self.seq = self.seq.wrapping_add(1);
        self.revision = self.revision.wrapping_add(1);
        let seq = self.seq;
        if let Some(bucket) = self.buckets.iter_mut().find(|bucket| bucket.key == key) {
            bucket.last_seq = seq;
            bucket.latency.push(duration_ms);
            return;
        }
        let mut latency = LatencyRing::default();
        latency.push(duration_ms);
        let entry = ToolBucket {
            key: key.to_owned(),
            last_seq: seq,
            latency,
        };
        if self.buckets.len() < MAX_TOOL_BUCKETS {
            self.buckets.push(entry);
        } else if let Some(victim) = self
            .buckets
            .iter_mut()
            .max_by_key(|bucket| seq.wrapping_sub(bucket.last_seq))
        {
            *victim = entry;
        }
    }

    pub(super) fn to_json(&self) -> Value {
        if let Some((rev, value)) = self.cache.0.borrow().as_ref()
            && *rev == self.revision
        {
            return value.clone();
        }
        let mut map = Map::with_capacity(self.buckets.len());
        for bucket in &self.buckets {
            let (p50_ms, p90_ms) = bucket.latency.percentiles();
            map.insert(
                bucket.key.clone(),
                json!({
                    "count": bucket.latency.total_count,
                    "p50_ms": p50_ms,
                    "p90_ms": p90_ms,
                    "last_ms": bucket.latency.last_ms,
                }),
            );
        }
        let value = Value::Object(map);
        *self.cache.0.borrow_mut() = Some((self.revision, value.clone()));
        value
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ModelBucket {
    model: String,
    last_seq: u32,
    latency: LatencyRing,
    recent_failures: u32,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub(super) struct InferenceLoadMetrics {
    buckets: Vec<ModelBucket>,
    seq: u32,
}

impl InferenceLoadMetrics {
    fn bucket_mut(&mut self, model: &str) -> &mut ModelBucket {
        self.seq = self.seq.wrapping_add(1);
        let seq = self.seq;
        if let Some(index) = self.buckets.iter().position(|b| b.model == model) {
            let bucket = &mut self.buckets[index];
            bucket.last_seq = seq;
            return bucket;
        }
        let entry = ModelBucket {
            model: model.to_owned(),
            last_seq: seq,
            latency: LatencyRing::default(),
            recent_failures: 0,
        };
        if self.buckets.len() < MAX_MODEL_BUCKETS {
            self.buckets.push(entry);
            self.buckets.last_mut().unwrap()
        } else {
            let victim_idx = self
                .buckets
                .iter()
                .enumerate()
                .max_by_key(|(_, b)| seq.wrapping_sub(b.last_seq))
                .map(|(i, _)| i)
                .unwrap_or(0);
            self.buckets[victim_idx] = entry;
            &mut self.buckets[victim_idx]
        }
    }

    pub(super) fn record_usage(&mut self, model: &str, duration_ms: u64) {
        self.bucket_mut(model).latency.push(duration_ms);
    }

    pub(super) fn record_failure(&mut self, model: &str) {
        let bucket = self.bucket_mut(model);
        bucket.recent_failures = bucket.recent_failures.saturating_add(1);
    }

    pub(super) fn to_json<'a>(
        &self,
        active_models: impl Iterator<Item = (&'a str, Option<u64>)>,
        now_ms: u64,
    ) -> Value {
        let mut total_in_flight: usize = 0;
        let mut in_flight_by_model: BTreeMap<&str, (usize, Option<u64>)> = BTreeMap::new();
        for (model, started_at_ms) in active_models {
            total_in_flight += 1;
            let entry = in_flight_by_model.entry(model).or_insert((0, None));
            entry.0 += 1;
            if let Some(started) = started_at_ms {
                entry.1 = Some(entry.1.map_or(started, |min| min.min(started)));
            }
        }
        let mut by_model = Map::new();
        for bucket in &self.buckets {
            let (in_flight, min_started) = in_flight_by_model
                .remove(bucket.model.as_str())
                .unwrap_or((0, None));
            let max_in_flight_ms = min_started.map_or(0, |start| now_ms.saturating_sub(start));
            let has_samples = bucket.latency.len > 0;
            let (p50, p90) = if has_samples {
                let (p50, p90) = bucket.latency.percentiles();
                (json!(p50), json!(p90))
            } else {
                (Value::Null, Value::Null)
            };
            by_model.insert(
                bucket.model.clone(),
                json!({
                    "in_flight": in_flight,
                    "max_in_flight_ms": max_in_flight_ms,
                    "recent_count": bucket.latency.total_count,
                    "recent_failures": bucket.recent_failures,
                    "p50_ms": p50,
                    "p90_ms": p90,
                    "last_ms": if has_samples { json!(bucket.latency.last_ms) } else { Value::Null },
                }),
            );
        }
        for (model, (in_flight, min_started)) in in_flight_by_model {
            let max_in_flight_ms = min_started.map_or(0, |start| now_ms.saturating_sub(start));
            by_model.insert(
                model.to_owned(),
                json!({
                    "in_flight": in_flight,
                    "max_in_flight_ms": max_in_flight_ms,
                    "recent_count": 0,
                    "recent_failures": 0,
                    "p50_ms": Value::Null,
                    "p90_ms": Value::Null,
                    "last_ms": Value::Null,
                }),
            );
        }
        json!({
            "total_in_flight": total_in_flight,
            "by_model": by_model,
        })
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub(super) struct RuntimeMetrics {
    #[serde(default)]
    pub(super) tool_latency: ToolLatencyMetrics,
    #[serde(default)]
    pub(super) inference_load: InferenceLoadMetrics,
}

impl RuntimeMetrics {
    pub(super) fn is_empty(&self) -> bool {
        self.tool_latency.buckets.is_empty() && self.inference_load.buckets.is_empty()
    }
}


impl BranchProgress {
    pub(crate) fn inherit_authority_io(&mut self, previous: &BranchProgress) {
        if let Some(prev) = &previous.action_writes {
            let target = self
                .action_writes
                .get_or_insert_with(|| Box::new(ActionWrites::default()));
            target.0.prepend(&prev.0);
        }
        if let Some(prev) = &previous.action_reads {
            let target = self
                .action_reads
                .get_or_insert_with(|| Box::new(ActionReads::default()));
            target.0.prepend(&prev.0);
        }
    }

    pub(crate) fn action_io_json(
        &self,
        writes: bool,
        action_ids: Option<&std::collections::HashSet<&str>>,
    ) -> Value {
        let paths = if writes {
            self.action_writes.as_deref().map(|w| &w.0)
        } else {
            self.action_reads.as_deref().map(|r| &r.0)
        };
        match (paths, action_ids) {
            (Some(paths), Some(ids)) => paths.slice_for_actions(ids, None),
            (Some(paths), None) => json!(paths),
            (None, _) => json!(ActionPaths::default()),
        }
    }

    pub(crate) fn action_write_selection(
        &self,
        action_id: &str,
    ) -> Option<Result<(BTreeSet<String>, BTreeSet<String>), &'static str>> {
        self.action_writes
            .as_deref()?
            .selection_for_action(action_id)
    }

    pub(crate) fn action_writes_for_actions(
        &self,
        action_ids: &std::collections::HashSet<&str>,
        post: Option<(&str, Value)>,
        resolver: &MountResolver<'_>,
    ) -> Option<Value> {
        if self.action_writes.is_none() && post.is_none() { return None; }
        let mut replacement = ActionPaths::default();
        let replace = post.as_ref().map(|(id, evidence)| {
            replacement.record(id, Some(evidence), false, resolver);
            (&replacement, *id)
        });
        let original = self.action_writes.as_deref().map(|w| &w.0);
        Some(original.unwrap_or(&ActionPaths::default()).slice_for_actions(action_ids, replace))
    }

    pub(crate) fn unclosed_writes_at(
        &self,
        cutoff_ms: Option<u64>,
        facts: &std::collections::BTreeMap<String, super::ActionFinishedFact>,
        yielded_files: &BTreeSet<String>,
    ) -> super::UnclosedAncestorWrites {
        let Some(writes) = self.action_writes.as_deref() else {
            return super::UnclosedAncestorWrites::default();
        };
        let mut unclosed = super::UnclosedAncestorWrites::default();
        for record in &writes.0.by_action {
            let started_after_fork = match (cutoff_ms, facts.get(&record.action_id)) {
                (Some(cutoff), Some(fact)) => fact.started_at_ms.is_some_and(|s| s > cutoff),
                _ => false,
            };
            if record.truncated && !started_after_fork {
                unclosed.truncated = true;
            }
            for (target, bucket) in &record.mounts {
                let publish = writes.0.mounts.get(target).is_none_or(|m| m.publish);
                let dest = if publish {
                    &mut unclosed.published
                } else {
                    &mut unclosed.ephemeral
                };
                match (cutoff_ms, facts.get(&record.action_id)) {
                    // Finished before fork: visible in child lowerdir; unclosed if never yielded.
                    (Some(cutoff), Some(fact)) if fact.timestamp_ms <= cutoff => {
                        dest.extend(
                            bucket
                                .paths
                                .iter()
                                .filter(|p| p.ends_with('/') || !yielded_files.contains(*p))
                                .cloned(),
                        );
                    }
                    // Started after fork: invisible to child; unclosed if yielded to authority.
                    (Some(cutoff), Some(fact))
                        if fact.started_at_ms.is_some_and(|s| s > cutoff) =>
                    {
                        dest.extend(
                            bucket
                                .paths
                                .iter()
                                .filter(|p| super::conflict::path_overlaps_set(p, yielded_files))
                                .cloned(),
                        );
                    }
                    // Straddles fork (started <= cutoff < finished) or unknown timing: unconditionally unclosed.
                    _ => dest.extend(bucket.paths.iter().cloned()),
                }
            }
        }
        unclosed
    }

    pub(crate) fn action_reads(&self) -> Option<(BTreeSet<String>, BTreeSet<String>)> {
        self.action_reads
            .as_deref()
            .map(ActionReads::all_paths_and_dirs)
    }

    pub(crate) fn action_read_entries(&self) -> Vec<super::conflict::ActionPathEntry> {
        self.action_reads
            .as_deref()
            .map(|r| r.0.to_entries())
            .unwrap_or_default()
    }

    pub(crate) fn action_write_entries(&self) -> Vec<super::conflict::ActionPathEntry> {
        self.action_writes
            .as_deref()
            .map(|w| w.0.to_entries())
            .unwrap_or_default()
    }

    pub(crate) fn action_writes_summary_for_actions(
        &self,
        action_ids: &std::collections::HashSet<&str>,
        replacement: Option<(&str, &BTreeSet<String>, bool)>,
    ) -> Option<super::conflict::AuthorityWriteSummary> {
        self.action_writes
            .as_deref()
            .map(|w| w.0.summary_for_actions(action_ids, replacement))
    }

    pub(crate) fn write_summary(&self) -> Option<(BTreeSet<String>, bool)> {
        self.action_writes.as_deref().and_then(|w| {
            let paths = w.0.all_paths();
            (!paths.is_empty() || w.0.truncated).then_some((paths, w.0.truncated))
        })
    }

    pub(crate) fn actions_conflicting_with_writes(
        &self,
        write_paths: &BTreeSet<String>,
        writes_truncated: bool,
    ) -> Vec<String> {
        if write_paths.is_empty() && !writes_truncated {
            return Vec::new();
        }
        let mut conflicted = BTreeSet::new();
        if let Some(reads) = self.action_reads.as_deref() {
            for rec in &reads.0.by_action {
                if writes_truncated
                    || rec.truncated
                    || rec.mounts.values().any(|bucket| {
                        super::conflict::paths_overlap(&bucket.paths, write_paths)
                            || super::conflict::dir_listings_overlap(&bucket.dir_listings, write_paths)
                    })
                {
                    conflicted.insert(rec.action_id.clone());
                }
            }
        }
        if let Some(writes) = self.action_writes.as_deref() {
            for rec in &writes.0.by_action {
                if writes_truncated
                    || rec.truncated
                    || rec.mounts.values().any(|bucket| {
                        super::conflict::paths_overlap(&bucket.paths, write_paths)
                    })
                {
                    conflicted.insert(rec.action_id.clone());
                }
            }
        }
        conflicted.into_iter().collect()
    }

    pub(super) fn io_disjoint_from(&self, w_post: &BTreeSet<String>, ignore_globs: &[String]) -> bool {
        use super::conflict::{dir_listings_overlap, filter_ignored_paths, paths_overlap};

        if self.tool_executions == 0 {
            return true;
        }
        let (Some(reads), Some(writes)) = (self.action_reads.as_deref(), self.action_writes.as_deref()) else {
            return false;
        };
        if reads.0.truncated || writes.0.truncated || self.completed_tools.len() != self.tool_executions {
            return false;
        }
        let complete_actions = |records: &ActionPaths| {
            let ids: HashSet<_> = records.by_action.iter().filter(|r| !r.truncated)
                .map(|r| r.action_id.as_str()).collect();
            self.completed_tools.iter().all(|tool| tool["action_id"].as_str().is_some_and(|id| ids.contains(id)))
        };
        if !complete_actions(&reads.0) || !complete_actions(&writes.0) {
            return false;
        }
        let (mut read_paths, mut read_dirs) = reads.all_paths_and_dirs();
        let mut write_paths = writes.0.all_paths();
        for paths in [&mut read_paths, &mut read_dirs, &mut write_paths] {
            filter_ignored_paths(paths, ignore_globs);
        }
        !paths_overlap(&read_paths, w_post)
            && !dir_listings_overlap(&read_dirs, w_post)
            && !paths_overlap(&write_paths, w_post)
    }

    pub(crate) fn deferred_reuse(
        &self,
        w_post: &BTreeSet<String>,
        complete_post: bool,
    ) -> (BTreeSet<String>, bool) {
        let reads: BTreeMap<_, _> = self.action_reads.iter()
            .flat_map(|r| &r.0.by_action).map(|r| (r.action_id.as_str(), r)).collect();
        let writes: BTreeMap<_, _> = self.action_writes.iter()
            .flat_map(|w| &w.0.by_action).map(|w| (w.action_id.as_str(), w)).collect();
        let mut conflicts = w_post.clone();
        let mut complete = complete_post;
        let mut blocked = BTreeSet::new();
        // completed_tools is appended in event order, including same-ms completions.
        for tool in &self.completed_tools {
            let Some(id) = tool["action_id"].as_str() else { continue };
            let write = writes.get(id);
            complete &= write.is_some_and(|w| !w.truncated);
            if !complete || write.is_some_and(|w| !w.mounts.is_empty())
                || reads.get(id).is_none_or(|r| r.truncated || r.mounts.values().any(|bucket| {
                    super::conflict::paths_overlap(&bucket.paths, &conflicts)
                        || super::conflict::dir_listings_overlap(&bucket.dir_listings, &conflicts)
                }))
            {
                blocked.insert(id.to_owned());
            }
            if let Some(write) = write {
                for bucket in write.mounts.values() {
                    conflicts.extend(bucket.paths.iter().cloned());
                }
            }
        }
        let model_safe = complete && blocked.is_empty() && self.completed_tools.len() == self.tool_executions;
        (blocked, model_safe)
    }

    pub(crate) fn action_net_accesses_json(&self) -> Value {
        json!(
            self.action_net_accesses
                .as_deref()
                .unwrap_or(&ActionNetAccesses::default())
        )
    }
}
