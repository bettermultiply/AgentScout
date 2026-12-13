use super::{ActionKind, ActionSemantic, BranchProgress, Value};
use serde::{Deserialize, Serialize};
use serde_json::{Map, json};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};

const RING_CAP: usize = 32;
const MAX_TOOL_BUCKETS: usize = 32;
const MAX_MODEL_BUCKETS: usize = 16;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub(super) struct ActionCounts {
    total: usize,
    read: usize,
    write: usize,
    exec: usize,
    other: usize,
    model_inference: usize,
}

impl ActionCounts {
    pub(super) fn record(&mut self, kind: ActionKind, semantics: &[ActionSemantic]) {
        use ActionSemantic::*;
        self.total += 1;
        let mut add = |category| {
            *match category {
                Read => &mut self.read,
                Write => &mut self.write,
                Exec => &mut self.exec,
                Other => &mut self.other,
                ModelInference => &mut self.model_inference,
            } += 1;
        };
        if kind == ActionKind::ModelInference {
            add(ModelInference);
        } else if semantics.is_empty() {
            add(Other);
        } else {
            for &category in semantics {
                add(category);
            }
        }
    }
}

pub(crate) fn normalize_mount_target(path: &str) -> Option<String> {
    if !valid_path(path, true) {
        return None;
    }
    if path == "/" {
        Some("/".to_owned())
    } else {
        Some(path.trim_end_matches('/').to_owned())
    }
}

pub(crate) fn mount_specificity_key(target: &str) -> (bool, usize, usize) {
    (target != "/", target.matches('/').count(), target.len())
}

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
    default_workspace: String,
}

impl<'a> MountResolver<'a> {
    pub(crate) fn new(mounts: &'a [super::MountSpec], workspace: &std::path::Path) -> Self {
        let default_workspace = workspace
            .to_str()
            .and_then(normalize_mount_target)
            .unwrap_or_default();
        Self {
            mounts,
            default_workspace,
        }
    }

    fn default_mounts(&self) -> Vec<(&str, bool)> {
        let mut defaults = Vec::with_capacity(2);
        if !self.default_workspace.is_empty() && self.default_workspace != "/tmp" {
            defaults.push((self.default_workspace.as_str(), true));
        }
        defaults.push((
            "/tmp",
            self.default_workspace == "/tmp",
        ));
        defaults.sort_by(|a, b| mount_specificity_key(b.0).cmp(&mount_specificity_key(a.0)));
        defaults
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
        for (default_target, publish) in self.default_mounts() {
            if default_target == target {
                return publish;
            }
        }
        target != "/tmp"
    }

    pub(crate) fn attribute_single(&self, path: &str, default_publish: bool) -> (String, bool) {
        if !self.mounts.is_empty()
            && let Some(m) = self.mounts.iter().find(|m| mount_matches(&m.target, path))
        {
            return (m.target.clone(), m.publish);
        }
        for (target, publish) in self.default_mounts() {
            if mount_matches(target, path) {
                return (target.to_owned(), publish);
            }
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
            if is_read && path.ends_with('/') {
                let covered = self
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
                return Ok(covered);
            }
            if is_read {
                return Ok(Vec::new());
            }
            return Err(());
        }

        for (target, publish) in self.default_mounts() {
            if mount_matches(target, path) {
                return Ok(vec![(target.to_owned(), publish, path.to_owned())]);
            }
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
        allow_trailing_slash: bool,
        resolver: &MountResolver<'_>,
    ) {
        let mut truncated = evidence
            .and_then(|v| v["truncated"].as_bool())
            .unwrap_or(true);
        let mut action_mounts: BTreeMap<String, MountActionBucket> = BTreeMap::new();

        if let Some(mounts_obj) = evidence.and_then(|v| v.get("mounts")).and_then(Value::as_object) {
            for (raw_target, bucket) in mounts_obj {
                let Some(target) = normalize_mount_target(raw_target) else {
                    truncated = true;
                    continue;
                };
                let publish = bucket
                    .get("publish")
                    .and_then(Value::as_bool)
                    .unwrap_or_else(|| resolver.publish_for_mount(&target));
                if let Some(entries) = bucket.get("paths").and_then(Value::as_array) {
                    for entry in entries {
                        if let Some(path) = entry
                            .as_str()
                            .filter(|p| valid_path(p, allow_trailing_slash) && mount_matches(&target, p))
                        {
                            Self::insert_path(
                                &mut self.mounts,
                                &mut action_mounts,
                                target.clone(),
                                publish,
                                path.to_owned(),
                            );
                        } else {
                            truncated = true;
                        }
                    }
                } else {
                    truncated = true;
                }
                if allow_trailing_slash
                    && let Some(entries) = bucket.get("dir_listings").and_then(Value::as_array)
                {
                    for entry in entries {
                        if let Some(dir) = entry
                            .as_str()
                            .filter(|p| valid_path(p, false) && mount_matches(&target, p))
                        {
                            Self::insert_dir_listing(
                                &mut self.mounts,
                                &mut action_mounts,
                                target.clone(),
                                publish,
                                dir.to_owned(),
                            );
                        } else {
                            truncated = true;
                        }
                    }
                }
            }
        } else if let Some(entries) = evidence.and_then(|v| v["paths"].as_array()) {
            for entry in entries {
                if let Some(path) = entry
                    .as_str()
                    .filter(|path| valid_path(path, allow_trailing_slash))
                {
                    match resolver.attribute_entry(path, allow_trailing_slash, path.ends_with('/')) {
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
            if allow_trailing_slash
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

    fn slice_for_actions(&self, action_ids: &std::collections::HashSet<&str>) -> Value {
        let mut filtered = Vec::new();
        let mut mounts: BTreeMap<String, MountSummaryBucket> = BTreeMap::new();
        let mut truncated = false;
        for record in &self.by_action {
            if action_ids.contains(record.action_id.as_str()) {
                for (target, bucket) in &record.mounts {
                    if bucket.is_empty() {
                        continue;
                    }
                    let publish = self.mounts.get(target).is_none_or(|m| m.publish);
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

fn valid_path(path: &str, allow_trailing_slash: bool) -> bool {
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
        semantics: &[ActionSemantic],
        evidence: Option<&Value>,
        resolver: &MountResolver<'_>,
    ) {
        let writes = evidence.and_then(|e| e.get("action_writes"));
        if writes.is_some()
            || semantics.contains(&ActionSemantic::Write)
            || semantics.contains(&ActionSemantic::Exec)
        {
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
                published.extend(bucket.paths.iter().cloned());
            }
            all.extend(bucket.paths.iter().cloned());
        }
        Some(Ok((published, all)))
    }

    pub(crate) fn slice_for_actions(&self, action_ids: &std::collections::HashSet<&str>) -> Value {
        self.0.slice_for_actions(action_ids)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub(super) struct ActionReads(ActionPaths);

impl ActionReads {
    pub(super) fn record(
        &mut self,
        action_id: &str,
        semantics: &[ActionSemantic],
        evidence: Option<&Value>,
        resolver: &MountResolver<'_>,
    ) {
        let reads = evidence.and_then(|e| e.get("action_reads"));
        if reads.is_some()
            || semantics.contains(&ActionSemantic::Read)
            || semantics.contains(&ActionSemantic::Exec)
        {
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
            paths_overlap(&bucket.paths, write_paths)
                || dir_listings_overlap(&bucket.dir_listings, write_paths)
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
    pub(super) fn record_tool(
        &mut self,
        tool_name: &str,
        args: Option<&Value>,
        result: &Value,
        duration_ms: u64,
    ) {
        self.record_key(tool_name, duration_ms);
        let subcommands = result
            .get("details")
            .and_then(|details| details.get("subcommands"))
            .or_else(|| result.get("subcommands"))
            .and_then(Value::as_array);
        if let Some(entries) = subcommands {
            for entry in entries {
                if let (Some(cmd), Some(ms)) = (
                    entry.get("command").and_then(Value::as_str),
                    entry.get("duration_ms").and_then(Value::as_u64),
                ) && let Some(key) = command_key(tool_name, cmd)
                {
                    self.record_key(&key, ms);
                }
            }
        } else if let Some(cmd) = args.and_then(|a| a.get("command")).and_then(Value::as_str)
            && !cmd.contains([';', '|', '\n'])
            && !cmd.contains("&&")
            && let Some(key) = command_key(tool_name, cmd)
        {
            self.record_key(&key, duration_ms);
        }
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

fn is_env_assignment(token: &str) -> bool {
    let Some((name, _)) = token.split_once('=') else {
        return false;
    };
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn command_key(tool_name: &str, command: &str) -> Option<String> {
    let token = command
        .split_whitespace()
        .find(|tok| !is_env_assignment(tok))?;
    let base = token.rsplit('/').next().unwrap_or(token);
    if base.is_empty()
        || base.len() > 32
        || !base
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
    {
        return None;
    }
    Some(format!("{tool_name}:{base}"))
}

impl BranchProgress {
    pub(crate) fn action_counts_json(&self) -> Value {
        json!(self.action_counts.as_deref().unwrap_or(&ActionCounts::default()))
    }

    pub(crate) fn action_writes_json(&self) -> Value {
        json!(self.action_writes.as_deref().unwrap_or(&ActionWrites::default()))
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
    ) -> Option<Value> {
        self.action_writes
            .as_deref()
            .map(|writes| writes.slice_for_actions(action_ids))
    }

    pub(crate) fn action_reads_json(&self) -> Value {
        json!(self.action_reads.as_deref().unwrap_or(&ActionReads::default()))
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
                                .filter(|p| !yielded_files.contains(*p))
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
                                .filter(|p| yielded_files.contains(*p))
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
        let Some(reads) = self.action_reads.as_deref() else {
            return Vec::new();
        };
        if write_paths.is_empty() && !writes_truncated {
            return Vec::new();
        }
        reads
            .0
            .by_action
            .iter()
            .filter(|rec| {
                writes_truncated
                    || rec.truncated
                    || rec.mounts.values().any(|bucket| {
                        paths_overlap(&bucket.paths, write_paths)
                            || dir_listings_overlap(&bucket.dir_listings, write_paths)
                    })
            })
            .map(|rec| rec.action_id.clone())
            .collect()
    }

    /// Returns the set of candidate tool action IDs that CANNOT be salvaged under
    /// a mid-action deferred fork with post-fork authority write set `(w_post, complete_post)`.
    /// Enforces Invariant 3:
    /// `CanSalvageTool(c, j) => IsReadOnly(j) && complete_post && (R_{c,j} ∩ W_post = ∅) && (R_{c,j} ∩ W_{c,<j} = ∅)`.
    pub(crate) fn deferred_unsalvageable_actions(
        &self,
        w_post: &BTreeSet<String>,
        complete_post: bool,
        ordered_actions: &[(String, ActionKind)],
    ) -> BTreeSet<String> {
        let mut unsalvageable = BTreeSet::new();
        if !complete_post {
            for (id, _) in ordered_actions {
                unsalvageable.insert(id.clone());
            }
            return unsalvageable;
        }
        let reads_by_action: BTreeMap<&str, &PathRecord> = self
            .action_reads
            .as_deref()
            .map(|r| r.0.by_action.iter().map(|rec| (rec.action_id.as_str(), rec)).collect())
            .unwrap_or_default();
        let writes_by_action: BTreeMap<&str, &PathRecord> = self
            .action_writes
            .as_deref()
            .map(|w| w.0.by_action.iter().map(|rec| (rec.action_id.as_str(), rec)).collect())
            .unwrap_or_default();

        let mut own_writes_before = BTreeSet::new();
        let mut own_writes_truncated = false;

        for (action_id, kind) in ordered_actions {
            let write_rec = writes_by_action.get(action_id.as_str()).copied();
            if *kind != ActionKind::ToolExecution {
                // Non-tool actions (e.g. model inference) are governed by Invariant 4, not Invariant 3.
                if !self.deferred_model_output_safe(w_post, complete_post) {
                    unsalvageable.insert(action_id.clone());
                }
                continue;
            }
            let is_read_only = match write_rec {
                None => true,
                Some(rec) => !rec.truncated && rec.paths.is_empty(),
            };
            let reads_safe = if !is_read_only {
                false
            } else {
                let any_writes = !w_post.is_empty() || own_writes_truncated || !own_writes_before.is_empty();
                match reads_by_action.get(action_id.as_str()).copied() {
                    None => !any_writes,
                    Some(read_rec) => {
                        if !any_writes {
                            true
                        } else if read_rec.truncated || own_writes_truncated {
                            false
                        } else {
                            let conflicts_post = paths_overlap(&read_rec.paths, w_post)
                                || dir_listings_overlap(&read_rec.dir_listings, w_post);
                            let conflicts_own = paths_overlap(&read_rec.paths, &own_writes_before)
                                || dir_listings_overlap(&read_rec.dir_listings, &own_writes_before);
                            !conflicts_post && !conflicts_own
                        }
                    }
                }
            };
            if !reads_safe {
                unsalvageable.insert(action_id.clone());
            }
            if let Some(rec) = write_rec {
                if rec.truncated {
                    own_writes_truncated = true;
                } else {
                    own_writes_before.extend(rec.paths.iter().cloned());
                }
            }
        }
        unsalvageable
    }

    /// Enforces Invariant 4:
    /// `CanSalvageModelOutput(c) => complete_post && (⋃_i W_{c,i} = ∅) && (⋃_i R_{c,i} ∩ W_post = ∅)`.
    pub(crate) fn deferred_model_output_safe(
        &self,
        w_post: &BTreeSet<String>,
        complete_post: bool,
    ) -> bool {
        if !complete_post {
            return false;
        }
        if let Some(writes) = self.action_writes.as_deref()
            && (writes.0.truncated || !writes.0.paths.is_empty())
        {
            return false;
        }
        if w_post.is_empty() {
            return true;
        }
        if let Some(reads) = self.action_reads.as_deref() {
            if reads.0.truncated {
                return false;
            }
            if paths_overlap(&reads.0.paths, w_post)
                || dir_listings_overlap(&reads.0.dir_listings, w_post)
            {
                return false;
            }
        }
        true
    }

    pub(crate) fn action_net_accesses_json(&self) -> Value {
        json!(
            self.action_net_accesses
                .as_deref()
                .unwrap_or(&ActionNetAccesses::default())
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_latency_evicts_least_recently_used_and_buckets_subcommands() {
        let mut metrics = ToolLatencyMetrics::default();
        for i in 0..(MAX_TOOL_BUCKETS + 4) {
            metrics.record_tool(&format!("tool_{i}"), None, &Value::Null, (i as u64 + 1) * 10);
        }
        assert_eq!(metrics.buckets.len(), MAX_TOOL_BUCKETS);
        let json = metrics.to_json();
        assert!(json.get("tool_0").is_none());
        assert!(json.get(&format!("tool_{}", MAX_TOOL_BUCKETS + 3)).is_some());

        let mut bash_metrics = ToolLatencyMetrics::default();
        let result = json!({
            "details": {
                "subcommands": [
                    {"command": "RUST_LOG=debug /usr/bin/cargo test", "exit_code": 0, "pipestatus": [0], "duration_ms": 1200},
                    {"command": "git status", "exit_code": 0, "pipestatus": [0], "duration_ms": 15}
                ]
            }
        });
        bash_metrics.record_tool(
            "bash",
            Some(&json!({"command": "RUST_LOG=debug /usr/bin/cargo test && git status"})),
            &result,
            1220,
        );
        let out = bash_metrics.to_json();
        assert_eq!(out["bash"]["last_ms"], 1220);
        assert_eq!(out["bash:cargo"]["last_ms"], 1200);
        assert_eq!(out["bash:git"]["last_ms"], 15);
    }

    #[test]
    fn latency_ring_computes_percentiles_accurately() {
        let mut ring = LatencyRing::default();
        for ms in [500, 100, 900, 300, 700, 200, 800, 400, 600, 1000] {
            ring.push(ms);
        }
        let (p50, p90) = ring.percentiles();
        assert_eq!(p50, 500);
        assert_eq!(p90, 900);
    }

    #[test]
    fn inference_load_merges_in_flight_and_historical_usage() {
        let mut load = InferenceLoadMetrics::default();
        load.record_usage("anthropic/claude", 1000);
        load.record_usage("anthropic/claude", 3000);
        load.record_failure("anthropic/claude");
        let active = [
            ("anthropic/claude", Some(10_000)),
            ("openai/gpt", Some(12_000)),
        ];
        let out = load.to_json(active.into_iter(), 15_000);
        assert_eq!(out["total_in_flight"], 2);
        assert_eq!(out["by_model"]["anthropic/claude"]["in_flight"], 1);
        assert_eq!(out["by_model"]["anthropic/claude"]["max_in_flight_ms"], 5000);
        assert_eq!(out["by_model"]["anthropic/claude"]["recent_count"], 2);
        assert_eq!(out["by_model"]["anthropic/claude"]["recent_failures"], 1);
        assert_eq!(out["by_model"]["anthropic/claude"]["p50_ms"], 1000);
        assert_eq!(out["by_model"]["anthropic/claude"]["p90_ms"], 1000);
        assert_eq!(out["by_model"]["openai/gpt"]["in_flight"], 1);
        assert_eq!(out["by_model"]["openai/gpt"]["max_in_flight_ms"], 3000);
        assert!(out["by_model"]["openai/gpt"]["p50_ms"].is_null());
    }
}

fn paths_overlap(read_paths: &BTreeSet<String>, write_paths: &BTreeSet<String>) -> bool {
    if read_paths.is_empty() || write_paths.is_empty() {
        return false;
    }
    for read in read_paths {
        if let Some(bare) = read.strip_suffix('/') {
            if bare.is_empty() {
                return true;
            }
            if write_paths
                .iter()
                .any(|w| w == bare || w.starts_with(read.as_str()))
            {
                return true;
            }
        } else if write_paths.contains(read) {
            return true;
        }
    }
    false
}

fn dir_listings_overlap(dir_listings: &BTreeSet<String>, write_paths: &BTreeSet<String>) -> bool {
    if dir_listings.is_empty() || write_paths.is_empty() {
        return false;
    }
    for write in write_paths {
        let trimmed = write.trim_end_matches('/');
        if trimmed.is_empty() {
            continue;
        }
        let parent = match trimmed.rfind('/') {
            Some(0) => "/",
            Some(idx) => &trimmed[..idx],
            None => ".",
        };
        if dir_listings.contains(parent) {
            return true;
        }
    }
    false
}
