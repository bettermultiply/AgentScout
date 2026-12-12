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

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
struct ActionPaths {
    by_action: Vec<PathRecord>,
    paths: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    dir_listings: BTreeSet<String>,
    truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct PathRecord {
    action_id: String,
    paths: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    dir_listings: BTreeSet<String>,
    truncated: bool,
}

impl ActionPaths {
    fn record(&mut self, action_id: &str, evidence: Option<&Value>, allow_trailing_slash: bool) {
        let mut truncated = evidence
            .and_then(|v| v["truncated"].as_bool())
            .unwrap_or(true);
        let mut paths = BTreeSet::new();
        if let Some(entries) = evidence.and_then(|v| v["paths"].as_array()) {
            for entry in entries {
                if let Some(path) = entry
                    .as_str()
                    .filter(|path| valid_path(path, allow_trailing_slash))
                {
                    paths.insert(path.to_owned());
                } else {
                    truncated = true;
                }
            }
        } else {
            truncated = true;
        }
        let mut dir_listings = BTreeSet::new();
        if allow_trailing_slash
            && let Some(entries) = evidence.and_then(|v| v["dir_listings"].as_array())
        {
            for entry in entries {
                if let Some(dir) = entry.as_str().filter(|path| valid_path(path, false)) {
                    dir_listings.insert(dir.to_owned());
                } else {
                    truncated = true;
                }
            }
        }
        self.paths.extend(paths.iter().cloned());
        self.dir_listings.extend(dir_listings.iter().cloned());
        self.truncated |= truncated;
        self.by_action.push(PathRecord {
            action_id: action_id.to_owned(),
            paths,
            dir_listings,
            truncated,
        });
    }

    fn slice_for_actions(&self, action_ids: &std::collections::HashSet<&str>) -> Value {
        let mut filtered = Vec::new();
        let mut paths = BTreeSet::new();
        let mut truncated = false;
        for record in &self.by_action {
            if action_ids.contains(record.action_id.as_str()) {
                paths.extend(record.paths.iter().cloned());
                truncated |= record.truncated;
                filtered.push(record);
            }
        }
        json!({
            "by_action": filtered,
            "paths": paths,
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
    pub(super) fn record(&mut self, action_id: &str, semantics: &[ActionSemantic], evidence: Option<&Value>) {
        let writes = evidence.and_then(|e| e.get("action_writes"));
        if writes.is_some() || semantics.contains(&ActionSemantic::Write) || semantics.contains(&ActionSemantic::Exec) {
            self.0.record(action_id, writes, false);
        }
    }

    pub(crate) fn untruncated_paths(&self, action_id: &str) -> Option<&BTreeSet<String>> {
        self.0
            .by_action
            .iter()
            .find(|entry| entry.action_id == action_id && !entry.truncated)
            .map(|entry| &entry.paths)
    }

    pub(crate) fn slice_for_actions(&self, action_ids: &std::collections::HashSet<&str>) -> Value {
        self.0.slice_for_actions(action_ids)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub(super) struct ActionReads(ActionPaths);

impl ActionReads {
    pub(super) fn record(&mut self, action_id: &str, semantics: &[ActionSemantic], evidence: Option<&Value>) {
        let reads = evidence.and_then(|e| e.get("action_reads"));
        if reads.is_some() || semantics.contains(&ActionSemantic::Read) || semantics.contains(&ActionSemantic::Exec) {
            self.0.record(action_id, reads, true);
        }
    }

    pub(crate) fn paths(&self) -> &BTreeSet<String> {
        &self.0.paths
    }

    pub(crate) fn dir_listings(&self) -> &BTreeSet<String> {
        &self.0.dir_listings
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

    pub(crate) fn action_write_paths(
        &self,
        action_id: &str,
    ) -> Option<&std::collections::BTreeSet<String>> {
        self.action_writes.as_deref()?.untruncated_paths(action_id)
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
    ) -> BTreeSet<String> {
        let Some(writes) = self.action_writes.as_deref() else {
            return BTreeSet::new();
        };
        let mut unclosed = BTreeSet::new();
        for record in &writes.0.by_action {
            match (cutoff_ms, facts.get(&record.action_id)) {
                // Finished before fork: visible in child lowerdir; unclosed if never yielded.
                (Some(cutoff), Some(fact)) if fact.timestamp_ms <= cutoff => {
                    unclosed.extend(record.paths.iter().filter(|p| !yielded_files.contains(*p)).cloned());
                }
                // Started after fork: invisible to child; unclosed if yielded to authority.
                (Some(cutoff), Some(fact)) if fact.started_at_ms.is_some_and(|s| s > cutoff) => {
                    unclosed.extend(record.paths.iter().filter(|p| yielded_files.contains(*p)).cloned());
                }
                // Straddles fork (started <= cutoff < finished) or unknown timing: unconditionally unclosed.
                _ => unclosed.extend(record.paths.iter().cloned()),
            }
        }
        unclosed
    }

    pub(crate) fn action_reads(&self) -> Option<(&BTreeSet<String>, &BTreeSet<String>)> {
        self.action_reads
            .as_deref()
            .map(|r| (r.paths(), r.dir_listings()))
    }

    pub(crate) fn write_summary(&self) -> Option<(&BTreeSet<String>, bool)> {
        self.action_writes
            .as_deref()
            .filter(|w| !w.0.paths.is_empty() || w.0.truncated)
            .map(|w| (&w.0.paths, w.0.truncated))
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
                    || paths_overlap(&rec.paths, write_paths)
                    || dir_listings_overlap(&rec.dir_listings, write_paths)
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
