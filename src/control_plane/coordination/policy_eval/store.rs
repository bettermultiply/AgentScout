use super::*;
use crate::control_plane::speculative_tree::evidence::SettlementSnapshot;
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, OpenOptions},
    io::{BufRead, BufReader, Read, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
};

const FORMAT: u32 = 1;
const MAX_OBJECT: usize = 16 * 1024 * 1024;
const MAX_PENDING: usize = 8;

fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}
fn hash(value: &Value) -> Result<String, Error> {
    Ok(digest(&serde_json::to_vec(value)?))
}

pub(in crate::control_plane::coordination) struct Capture {
    record_id: String,
    run_id: String,
    task_id: String,
    work_id: u64,
    at_ms: u64,
    settlement: Settlement,
    tree: Option<SpeculativeTree>,
    permit: Option<Permit>,
}

impl Capture {
    pub(in crate::control_plane::coordination) fn has_scene(&self) -> bool {
        self.tree.is_some()
    }
}

struct Permit(Arc<AtomicUsize>);
impl Drop for Permit {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

pub(in crate::control_plane::coordination) struct EvidenceWriter {
    sender: Option<mpsc::SyncSender<(Capture, SettlementTrace)>>,
    worker: Option<JoinHandle<()>>,
    pending: Arc<AtomicUsize>,
    omitted: Arc<AtomicUsize>,
    matches: BTreeMap<String, String>,
}

impl EvidenceWriter {
    pub(in crate::control_plane::coordination) fn start(
        run_dir: &Path,
        policy: &CompiledPolicy,
        enabled: bool,
        incomplete: impl Fn(&str) + Send + 'static,
    ) -> io::Result<Option<Self>> {
        if !enabled {
            return Ok(None);
        }
        let policy = policy.clone();
        let dir = run_dir.join("policy_evidence");
        let (sender, queue) = mpsc::sync_channel::<(Capture, SettlementTrace)>(MAX_PENDING * 2);
        let omitted = Arc::new(AtomicUsize::new(0));
        let dropped = Arc::clone(&omitted);
        let worker = thread::Builder::new()
            .name("policy-evidence".into())
            .spawn(move || {
                let mut sink = Sink::open(dir, policy)
                    .inspect_err(|error| {
                        incomplete(&format!("cannot initialize capture: {error}"));
                    })
                    .ok();
                while let Ok((capture, trace)) = queue.recv() {
                    if let Some(sink) = &mut sink {
                        sink.omitted(dropped.swap(0, Ordering::Relaxed), &incomplete);
                        if let Err(error) = sink.record(capture, trace) {
                            incomplete(&format!("cannot persist record: {error}"));
                        }
                    }
                }
                if let Some(sink) = &mut sink {
                    sink.omitted(dropped.swap(0, Ordering::Relaxed), incomplete);
                }
            })?;
        Ok(Some(Self {
            sender: Some(sender),
            worker: Some(worker),
            pending: Arc::default(),
            omitted,
            matches: BTreeMap::new(),
        }))
    }

    pub(in crate::control_plane::coordination) fn capture(
        &self,
        tree: &SpeculativeTree,
        work: &ControlOperation,
        work_id: u64,
        at_ms: u64,
    ) -> Option<Capture> {
        let links = |branch: &str| {
            let chance = tree.branches.get(branch).and_then(|b| b.chance_id.clone());
            let rule = chance
                .as_ref()
                .and_then(|id| tree.chances.get(id))
                .and_then(|c| c.rule_name.clone());
            (chance, rule)
        };
        let settlement = match work {
            ControlOperation::Match(branch) => {
                let (chance, rule) = links(branch);
                Settlement::Match {
                    branch: branch.clone(),
                    chance,
                    rule,
                }
            }
            ControlOperation::Dispose(parent, entries) => Settlement::Dispose {
                parent: parent.clone(),
                candidates: entries
                    .iter()
                    .map(|branch| {
                        let (chance, rule) = links(branch);
                        Candidate {
                            branch: branch.clone(),
                            chance,
                            rule,
                            match_record: self.matches.get(branch).cloned(),
                        }
                    })
                    .collect(),
            },
            _ => return None,
        };
        let pending = self.pending.fetch_add(1, Ordering::Relaxed);
        let reservation = Permit(Arc::clone(&self.pending));
        let permit = (pending < MAX_PENDING).then_some(reservation);
        let task_id = tree.execution_id().to_owned();
        Some(Capture {
            record_id: format!("{task_id}/{work_id}"),
            run_id: tree.run_id().to_owned(),
            task_id,
            work_id,
            at_ms,
            settlement,
            tree: permit.as_ref().map(|_| tree.clone()),
            permit,
        })
    }

    pub(in crate::control_plane::coordination) fn record(
        &mut self,
        capture: Capture,
        trace: SettlementTrace,
        tree: &SpeculativeTree,
    ) {
        // Links are only published at the same effective-work boundary as the records themselves.
        self.matches.retain(|id, _| tree.branches.contains_key(id));
        if let Settlement::Match { branch, .. } = &capture.settlement {
            self.matches
                .insert(branch.clone(), capture.record_id.clone());
        }
        if self
            .sender
            .as_ref()
            .is_none_or(|sender| sender.try_send((capture, trace)).is_err())
        {
            self.omitted.fetch_add(1, Ordering::Relaxed);
        }
    }
}

impl Drop for EvidenceWriter {
    fn drop(&mut self) {
        self.sender.take();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

#[derive(Serialize, Deserialize)]
struct BundleFile {
    format: u32,
    bundles: BTreeMap<String, Value>,
}

struct Sink {
    dir: PathBuf,
    records: File,
    bundle: String,
}

fn atomic(path: &Path, bytes: &[u8], replace: bool) -> io::Result<()> {
    let mut file = tempfile::NamedTempFile::new_in(path.parent().unwrap())?;
    file.write_all(bytes)?;
    if replace {
        file.persist(path).map_err(|error| error.error)?;
    } else if let Err(error) = file.persist_noclobber(path)
        && error.error.kind() != io::ErrorKind::AlreadyExists
    {
        return Err(error.error);
    }
    Ok(())
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T, Error> {
    let mut data = Vec::new();
    File::open(path)?
        .take((MAX_OBJECT + 1) as u64)
        .read_to_end(&mut data)?;
    if data.len() > MAX_OBJECT {
        return Err("policy evidence object exceeds size limit".into());
    }
    Ok(serde_json::from_slice(&data)?)
}

impl Sink {
    fn open(dir: PathBuf, policy: CompiledPolicy) -> Result<Self, Error> {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir.join("blobs"))?;
        let path = dir.join("policy_bundle.json");
        let mut saved: BundleFile = if path.is_file() {
            read_json(&path)?
        } else {
            BundleFile {
                format: FORMAT,
                bundles: BTreeMap::new(),
            }
        };
        if saved.format != FORMAT {
            return Err("unsupported policy evidence version".into());
        }
        // CompiledPolicy includes the original YAML, all declared and embedded built-in sources,
        // and the effective configuration, including ignore_globs and restored parameters.
        let compiled = serde_json::to_value(policy)?;
        let bundle = hash(&compiled)?;
        if !saved.bundles.contains_key(&bundle) {
            saved.bundles.insert(bundle.clone(), compiled);
            let bytes = serde_json::to_vec(&saved)?;
            if bytes.len() > MAX_OBJECT {
                return Err("policy bundle exceeds size limit".into());
            }
            atomic(&path, &bytes, true)?;
        }
        let records = OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(dir.join("records.jsonl"))?;
        Ok(Self {
            dir,
            records,
            bundle,
        })
    }

    fn blob(&self, value: &Value) -> Result<String, Error> {
        let bytes = serde_json::to_vec(value)?;
        if bytes.len() > MAX_OBJECT {
            return Err("policy evidence blob exceeds size limit".into());
        }
        let id = digest(&bytes);
        let path = self.dir.join("blobs").join(format!("{id}.json"));
        if !path.is_file() {
            atomic(&path, &bytes, false)?;
        }
        Ok(id)
    }

    fn append(&mut self, mut bytes: Vec<u8>) -> io::Result<()> {
        bytes.push(b'\n');
        self.records.write_all(&bytes)
    }

    fn omitted(&mut self, count: usize, incomplete: impl FnOnce(&str)) {
        if count > 0
            && let Err(error) = self.append(
                json!({"state":"incomplete","reason":"evidence queue full","count":count})
                    .to_string()
                    .into_bytes(),
            )
        {
            incomplete(&format!(
                "{count} records dropped and diagnostic could not be saved: {error}"
            ));
        }
    }

    fn record(&mut self, capture: Capture, mut trace: SettlementTrace) -> Result<(), Error> {
        let Capture {
            record_id,
            run_id,
            task_id,
            work_id,
            at_ms,
            mut settlement,
            tree,
            permit: _permit,
        } = capture;
        match &mut settlement {
            Settlement::Match { .. } => {
                trace
                    .comparisons
                    .entry("match".into())
                    .or_insert(Comparison::NotCalled);
            }
            Settlement::Dispose { candidates, .. } => {
                if let Some((stage, order)) = trace.answers.first()
                    && stage == "candidate_order"
                    && let Some(order) = order.as_array()
                {
                    let rank: BTreeMap<_, _> = order
                        .iter()
                        .filter_map(Value::as_str)
                        .enumerate()
                        .map(|(i, id)| (id, i))
                        .collect();
                    candidates.sort_by_key(|c| rank.get(c.branch.as_str()).copied());
                }
                for candidate in candidates {
                    trace
                        .comparisons
                        .entry(candidate.branch.clone())
                        .or_insert(Comparison::NotCalled);
                }
            }
        }
        let status = (|| -> Result<RecordStatus, Error> {
            let tree = tree.ok_or("evidence capture capacity reached")?;
            let mut scene = serde_json::to_value(SettlementSnapshot::capture(tree))?;
            if let Some(transcripts) = scene["tree"]["transcripts"].as_object_mut() {
                for branch in transcripts.values_mut() {
                    let id = self.blob(&branch["entries"])?;
                    branch["entries"] = json!(id);
                }
            }
            let scene = self.blob(&scene)?;
            Ok(RecordStatus::Complete {
                scene,
                comparisons: trace.comparisons,
                answers: trace.answers,
            })
        })()
        .unwrap_or_else(|error| RecordStatus::Incomplete {
            reason: error.to_string(),
        });
        let mut record = Record {
            record_id,
            run_id,
            task_id,
            work_id,
            at_ms,
            settlement,
            bundle: self.bundle.clone(),
            status,
        };
        let mut bytes = serde_json::to_vec(&record)?;
        if bytes.len() > MAX_OBJECT {
            record.status = RecordStatus::Incomplete {
                reason: "policy evidence record exceeds size limit".into(),
            };
            bytes = serde_json::to_vec(&record)?;
        }
        if let Err(error) = self.append(bytes) {
            record.status = RecordStatus::Incomplete {
                reason: format!("record append failed: {error}"),
            };
            self.append(serde_json::to_vec(&record)?).map_err(|error| {
                io::Error::new(
                    error.kind(),
                    format!("record {}: {error}", record.record_id),
                )
            })?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_blob_write_remains_an_incomplete_record() {
        let dir = tempfile::tempdir().unwrap();
        let policy = PolicyEngine::offline()
            .compile(
                &Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/policy/coding/policy.yaml"),
            )
            .unwrap();
        let root = dir.path().join("policy_evidence");
        let mut sink = Sink::open(root.clone(), policy).unwrap();
        fs::remove_dir(root.join("blobs")).unwrap();
        fs::write(root.join("blobs"), b"not a directory").unwrap();
        sink.record(
            Capture {
                record_id: "test/1".into(),
                run_id: "test".into(),
                task_id: "test".into(),
                at_ms: 0,
                work_id: 1,
                settlement: Settlement::Match {
                    branch: "candidate".into(),
                    chance: None,
                    rule: None,
                },
                tree: Some(SpeculativeTree::new("agent".into())),
                permit: None,
            },
            SettlementTrace::default(),
        )
        .unwrap();
        let report = calibrate(dir.path()).unwrap();
        assert_eq!(report["calibrated_count"], 0);
        assert_eq!(report["diagnostic_count"], 1);
        assert_eq!(
            report["diagnostic"][0]["first_difference"]["stage"],
            "evidence"
        );
    }
}

pub(super) struct Evidence {
    dir: PathBuf,
    bundles: BTreeMap<String, CompiledPolicy>,
    pub records: BTreeMap<String, Record>,
    pub incomplete: Vec<Value>,
}

impl Evidence {
    pub(super) fn open(path: &Path) -> Result<Self, Error> {
        let dir = if path.join("policy_bundle.json").is_file() {
            path.to_owned()
        } else {
            path.join("policy_evidence")
        };
        let saved: BundleFile = read_json(&dir.join("policy_bundle.json"))?;
        if saved.format != FORMAT {
            return Err("unsupported policy evidence version".into());
        }
        let mut bundles = BTreeMap::new();
        let mut incomplete = Vec::new();
        for (id, policy) in saved.bundles {
            if hash(&policy)? == id {
                bundles.insert(id, serde_json::from_value(policy)?);
            } else {
                incomplete.push(json!({"bundle":id,"state":"incomplete","reason":"policy bundle digest mismatch"}));
            }
        }
        let mut records = BTreeMap::new();
        let mut duplicates = std::collections::BTreeSet::new();
        let mut reader = BufReader::new(File::open(dir.join("records.jsonl"))?);
        let mut line = Vec::new();
        let mut index = 0usize;
        loop {
            line.clear();
            if (&mut reader)
                .take((MAX_OBJECT + 2) as u64)
                .read_until(b'\n', &mut line)?
                == 0
            {
                break;
            }
            index += 1;
            if line.len() > MAX_OBJECT + 1 {
                if line.last() != Some(&b'\n') {
                    reader.skip_until(b'\n')?;
                }
                incomplete.push(
                    json!({"line":index,"state":"incomplete","reason":"record exceeds size limit"}),
                );
                continue;
            }
            match serde_json::from_slice::<Record>(&line) {
                Ok(record) => {
                    let id = record.record_id.clone();
                    if !duplicates.contains(&id) && records.insert(id.clone(), record).is_some() {
                        incomplete.push(json!({"line":index,"record_id":id,"state":"incomplete","reason":"duplicate record ID"}));
                        records.remove(&id);
                        duplicates.insert(id);
                    }
                }
                Err(error) => {
                    let detail = serde_json::from_slice::<Value>(&line)
                        .ok()
                        .filter(|v| v["state"] == "incomplete");
                    incomplete.push(detail.unwrap_or_else(
                        || json!({"line":index,"state":"incomplete","reason":error.to_string()}),
                    ));
                }
            }
        }
        Ok(Self {
            dir,
            bundles,
            records,
            incomplete,
        })
    }

    pub(super) fn bundle(&self, id: &str) -> Result<&CompiledPolicy, Error> {
        self.bundles
            .get(id)
            .ok_or_else(|| format!("missing verified bundle {id}").into())
    }

    fn blob(&self, id: &str) -> Result<Value, Error> {
        if id.len() != 64 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err("invalid policy evidence blob ID".into());
        }
        let value = read_json(&self.dir.join("blobs").join(format!("{id}.json")))?;
        if hash(&value)? != id {
            return Err(format!("blob digest mismatch: {id}").into());
        }
        Ok(value)
    }

    pub(super) fn scene(&self, record: &Record) -> Result<SpeculativeTree, Error> {
        let RecordStatus::Complete { scene, .. } = &record.status else {
            return Err("incomplete settlement evidence".into());
        };
        let mut snapshot = self.blob(scene)?;
        if let Some(transcripts) = snapshot["tree"]["transcripts"].as_object_mut() {
            for branch in transcripts.values_mut() {
                let id = branch["entries"]
                    .as_str()
                    .ok_or("missing transcript blob ID")?;
                branch["entries"] = self.blob(id)?;
            }
        }
        Ok(serde_json::from_value::<SettlementSnapshot>(snapshot)?.restore())
    }
}
