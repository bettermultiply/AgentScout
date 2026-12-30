use super::*;
use crate::control_plane::speculative_tree::evidence::SettlementSnapshot;
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, OpenOptions},
    io::{BufRead, BufReader, Read, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
    thread,
    time::Duration,
};

const FORMAT: u32 = 1;
const MAX_OBJECT: usize = 16 * 1024 * 1024;
const MAX_PENDING: usize = 8;
const MAX_OMITTED: usize = 256;
const DRAIN_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Default)]
struct Omitted {
    records: Vec<(String, &'static str)>,
    overflow: usize,
}

fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}
fn hash(value: &Value) -> Result<String, Error> {
    Ok(digest(&serde_json::to_vec(value)?))
}

enum BlobOrder {
    ChildrenFirst,
    ParentFirst,
}

fn visit_branch_blobs(
    branch: &mut Value,
    visit: &mut impl FnMut(&mut Value) -> Result<(), Error>,
) -> Result<(), Error> {
    for path in ["/progress/action_reads", "/progress/action_writes"] {
        if let Some(paths) = branch.pointer_mut(path).and_then(Value::as_object_mut) {
            if let Some(mounts) = paths.get_mut("mounts") {
                visit(mounts)?;
            }
            if let Some(actions) = paths.get_mut("by_action").and_then(Value::as_array_mut) {
                for action in actions {
                    visit(action)?;
                }
            }
        }
    }
    Ok(())
}

fn visit_scene_blobs(
    scene: &mut Value,
    order: BlobOrder,
    mut visit: impl FnMut(&mut Value) -> Result<(), Error>,
) -> Result<(), Error> {
    for path in ["/branches", "/tree/branches", "/tree/chances"] {
        if let Some(entries) = scene.pointer_mut(path).and_then(Value::as_object_mut) {
            for entry in entries.values_mut() {
                if path == "/tree/branches" && matches!(order, BlobOrder::ChildrenFirst) {
                    visit_branch_blobs(entry, &mut visit)?;
                }
                visit(entry)?;
                if path == "/tree/branches" && matches!(order, BlobOrder::ParentFirst) {
                    visit_branch_blobs(entry, &mut visit)?;
                }
            }
        }
    }
    if let Some(transcripts) = scene
        .pointer_mut("/tree/transcripts")
        .and_then(Value::as_object_mut)
    {
        for transcript in transcripts.values_mut() {
            let entries = transcript
                .get_mut("entries")
                .ok_or("missing transcript entries")?;
            visit(entries)?;
        }
    }
    Ok(())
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
    pub(in crate::control_plane::coordination) fn trace_enabled(&self) -> bool {
        self.tree.is_some() || matches!(self.settlement, Settlement::Action { .. })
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
    drained: mpsc::Receiver<()>,
    pending: Arc<AtomicUsize>,
    omitted: Arc<Mutex<Omitted>>,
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
        let omitted = Arc::new(Mutex::new(Omitted::default()));
        let dropped = Arc::clone(&omitted);
        let (done, drained) = mpsc::channel();
        thread::Builder::new()
            .name("policy-evidence".into())
            .spawn(move || {
                let mut sink = Sink::open(dir, policy)
                    .inspect_err(|error| {
                        incomplete(&format!("cannot initialize capture: {error}"));
                    })
                    .ok();
                while let Ok((capture, trace)) = queue.recv() {
                    if let Some(sink) = &mut sink {
                        let omitted = std::mem::take(&mut *dropped.lock().unwrap());
                        sink.omitted(omitted, &incomplete);
                        if let Err(error) = sink.record(capture, trace) {
                            incomplete(&format!("cannot persist record: {error}"));
                        }
                    }
                }
                if let Some(sink) = &mut sink {
                    let omitted = std::mem::take(&mut *dropped.lock().unwrap());
                    sink.omitted(omitted, &incomplete);
                }
                let _ = done.send(());
            })?;
        Ok(Some(Self {
            sender: Some(sender),
            drained,
            pending: Arc::default(),
            omitted,
            matches: BTreeMap::new(),
        }))
    }

    pub(in crate::control_plane::coordination) fn capture(
        &self,
        tree: &SpeculativeTree,
        work: &ControlOperation,
        capabilities: &RuntimeCapabilities,
        work_id: u64,
        at_ms: u64,
    ) -> Option<Capture> {
        let links = |branch: &str| {
            let chance = tree.branches.get(branch).and_then(|b| b.chance_id.clone());
            let rule = tree.branch_rule_name(branch).map(str::to_owned);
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
            ControlOperation::EvaluateBeforeAction(request)
            | ControlOperation::EvaluateMidInferenceAdmit(request, ..) => {
                let branch = tree.branches.get(&request.branch_id)?;
                Settlement::Action {
                    boundary: ActionDecision::Admit,
                    request: Box::new(request.clone()),
                    capabilities: Box::new(capabilities.clone()),
                    role: branch.role,
                    depth: branch.assumption_set.len(),
                    rule: links(&request.branch_id).1,
                    is_recheck: matches!(work, ControlOperation::EvaluateMidInferenceAdmit(..)),
                    prior_state: BTreeMap::new(),
                }
            }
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

    pub(in crate::control_plane::coordination) fn record_applied(
        &mut self,
        capture: Capture,
        mut trace: SettlementTrace,
        tree: &SpeculativeTree,
        actions: &crate::control_plane::speculative_tree::ControlActions,
    ) {
        if !(actions.settlement_applied
            || actions.settlement_partial
            || actions.action_policy_applied)
        {
            return;
        }
        if !actions.admit_policy_applied {
            trace
                .actions
                .retain(|action| action.decision != ActionDecision::Admit);
        }
        if actions.settlement_partial {
            trace.stage(
                "settlement_not_fully_applied",
                json!("candidate eligibility or available assets changed before application"),
            );
        }
        self.record(capture, trace, tree);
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
        if let Err(error) = self.sender.as_ref().unwrap().try_send((capture, trace)) {
            let (mpsc::TrySendError::Full((capture, trace))
            | mpsc::TrySendError::Disconnected((capture, trace))) = error;
            let mut omitted = self.omitted.lock().unwrap();
            let mut omit = |id, boundary| {
                if omitted.records.len() < MAX_OMITTED {
                    omitted.records.push((id, boundary));
                } else {
                    omitted.overflow += 1;
                }
            };
            if matches!(capture.settlement, Settlement::Action { .. }) {
                for action in trace.actions {
                    let boundary = action.decision.name();
                    omit(format!("{}/{boundary}", capture.record_id), boundary);
                }
            } else {
                omit(capture.record_id, capture.settlement.decision());
            }
        }
    }
}

impl Drop for EvidenceWriter {
    fn drop(&mut self) {
        self.sender.take();
        if let Err(error) = self.drained.recv_timeout(DRAIN_TIMEOUT) {
            eprintln!("Policy evidence incomplete: writer did not finish draining ({error})");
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
    rollback_to: Option<u64>,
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

fn read_bytes(path: &Path) -> Result<Vec<u8>, Error> {
    let mut data = Vec::new();
    File::open(path)?
        .take((MAX_OBJECT + 1) as u64)
        .read_to_end(&mut data)?;
    if data.len() > MAX_OBJECT {
        return Err("policy evidence object exceeds size limit".into());
    }
    Ok(data)
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T, Error> {
    Ok(serde_json::from_slice(&read_bytes(path)?)?)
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
            rollback_to: None,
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

    fn scene(&self, mut scene: Value) -> Result<String, Error> {
        visit_scene_blobs(&mut scene, BlobOrder::ChildrenFirst, |entry| {
            *entry = Value::String(self.blob(entry)?);
            Ok(())
        })?;
        self.blob(&scene)
    }

    fn append(&mut self, mut bytes: Vec<u8>) -> io::Result<()> {
        bytes.push(b'\n');
        append_record(
            &mut self.records,
            &mut self.rollback_to,
            &bytes,
            File::write_all,
        )
    }

    fn omitted(&mut self, omitted: Omitted, incomplete: impl Fn(&str)) {
        let mut failed = 0;
        for (record_id, boundary) in omitted.records {
            if self.append(json!({"state":"incomplete","reason":"evidence queue full","record_id":record_id,"boundary":boundary})
                .to_string().into_bytes()).is_err()
            {
                failed += 1;
            }
        }
        if omitted.overflow > 0 && self.append(json!({"state":"incomplete","reason":"evidence queue omissions exceeded metadata capacity","count":omitted.overflow})
            .to_string().into_bytes()).is_err()
        {
            failed += omitted.overflow;
        }
        if failed > 0 {
            incomplete(&format!("{failed} queue omissions could not be saved"));
        }
    }

    fn record(&mut self, capture: Capture, trace: SettlementTrace) -> Result<(), Error> {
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
        if let Settlement::Dispose { candidates, .. } = &mut settlement
            && let Some((stage, order)) = trace.answers.first()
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
        let is_action = matches!(settlement, Settlement::Action { .. });
        if is_action && trace.actions.is_empty() {
            return Ok(());
        }
        let scene = (|| -> Result<String, Error> {
            let tree = tree.ok_or("evidence capture capacity reached")?;
            self.scene(serde_json::to_value(SettlementSnapshot::capture(tree))?)
        })()
        .map_err(|error| error.to_string());
        let record = |record_id, settlement, comparisons, answers| Record {
            record_id,
            run_id: run_id.clone(),
            task_id: task_id.clone(),
            work_id,
            at_ms,
            settlement,
            bundle: self.bundle.clone(),
            status: match &scene {
                Ok(scene) => RecordStatus::Complete {
                    scene: scene.clone(),
                    comparisons,
                    answers,
                },
                Err(reason) => RecordStatus::Incomplete {
                    reason: reason.clone(),
                },
            },
        };
        if !is_action {
            let record = record(record_id, settlement, trace.comparisons, trace.answers);
            return self.append_evidence(record);
        }
        let records = trace
            .actions
            .into_iter()
            .map(|action| {
                let mut metadata = settlement.clone();
                if let Settlement::Action {
                    boundary: decision,
                    prior_state,
                    ..
                } = &mut metadata
                {
                    *decision = action.decision;
                    *prior_state = action.prior_state;
                }
                record(
                    format!("{record_id}/{}", action.decision.name()),
                    metadata,
                    BTreeMap::new(),
                    action.answers,
                )
            })
            .collect::<Vec<_>>();
        for record in records {
            self.append_evidence(record)?;
        }
        Ok(())
    }

    fn append_evidence(&mut self, mut record: Record) -> Result<(), Error> {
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

// Keep the failed append offset until rollback succeeds, including across retries.
fn append_record(
    file: &mut File,
    rollback_to: &mut Option<u64>,
    bytes: &[u8],
    write: impl FnOnce(&mut File, &[u8]) -> io::Result<()>,
) -> io::Result<()> {
    if let Some(offset) = *rollback_to {
        file.set_len(offset)?;
    }
    *rollback_to = Some(file.metadata()?.len());
    write(file, bytes)?;
    *rollback_to = None;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_queue_reports_each_omission_with_bounded_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let policy = PolicyEngine::offline()
            .compile(
                &Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/policy/coding/policy.yaml"),
            )
            .unwrap();
        let mut sink = Sink::open(dir.path().join("policy_evidence"), policy).unwrap();
        let (sender, _queue) = mpsc::sync_channel(0);
        let (done, drained) = mpsc::channel();
        let mut writer = EvidenceWriter {
            sender: Some(sender),
            drained,
            pending: Arc::default(),
            omitted: Arc::default(),
            matches: BTreeMap::new(),
        };
        let tree = SpeculativeTree::new("agent".into());
        let work = ControlOperation::Match("candidate".into());
        for id in 0..MAX_OMITTED + 20 {
            let capture = writer
                .capture(&tree, &work, &RuntimeCapabilities::default(), id as u64, 0)
                .unwrap();
            writer.record(capture, SettlementTrace::default(), &tree);
        }
        let omitted = std::mem::take(&mut *writer.omitted.lock().unwrap());
        assert_eq!(omitted.records.len(), MAX_OMITTED);
        assert_eq!(omitted.overflow, 20);
        sink.omitted(omitted, |error| panic!("{error}"));
        done.send(()).unwrap();
        let report = calibrate(dir.path()).unwrap();
        assert_eq!(report["diagnostic_count"], MAX_OMITTED + 20);
        assert_eq!(report["diagnostic"][0]["boundary"], "match");
        assert!(report["diagnostic"][0]["record_id"].is_string());
    }

    #[test]
    fn failed_append_rolls_back_partial_line_before_retry() {
        let mut file = tempfile::NamedTempFile::new_in(std::env::temp_dir()).unwrap();
        file.write_all(b"{}\n").unwrap();
        let mut records = OpenOptions::new().append(true).open(file.path()).unwrap();
        let mut rollback = None;
        assert!(
            append_record(&mut records, &mut rollback, b"", |file, _| {
                file.write_all(b"{\"record_id\":")?;
                Err(io::Error::other("injected partial write"))
            })
            .is_err()
        );
        append_record(
            &mut records,
            &mut rollback,
            b"{\"state\":\"incomplete\"}\n",
            File::write_all,
        )
        .unwrap();
        assert_eq!(
            fs::read_to_string(file.path()).unwrap(),
            "{}\n{\"state\":\"incomplete\"}\n"
        );
    }

    #[test]
    fn drop_does_not_wait_for_stalled_writer() {
        let (sender, queue) = mpsc::sync_channel(0);
        let (done, drained) = mpsc::channel();
        let (resume, blocked) = mpsc::channel();
        let worker = thread::spawn(move || {
            assert!(queue.recv().is_err());
            blocked.recv().unwrap();
            let _ = done.send(());
        });
        let writer = EvidenceWriter {
            sender: Some(sender),
            drained,
            pending: Arc::default(),
            omitted: Arc::default(),
            matches: BTreeMap::new(),
        };
        let (returned, wait) = mpsc::channel();
        let dropper = thread::spawn(move || {
            drop(writer);
            returned.send(()).unwrap();
        });
        let result = wait.recv_timeout(DRAIN_TIMEOUT + Duration::from_secs(1));
        resume.send(()).unwrap();
        worker.join().unwrap();
        dropper.join().unwrap();
        assert!(result.is_ok(), "drop blocked on the worker");
    }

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

    #[test]
    fn large_scenes_share_unchanged_blobs_and_verify_child_digests() {
        use super::super::tests::{add_candidate, fixture_policy, settle, tree};

        let dir = tempfile::tempdir().unwrap();
        let engine = PolicyEngine::offline();
        let policy_path = fixture_policy(dir.path(), 1, "'/ignored/**'", "small", "discard");
        let policy = engine.compile(&policy_path).unwrap();
        let mut tree = tree();
        let branch = add_candidate(&mut tree, "a");
        add_candidate(&mut tree, "b");
        add_candidate(&mut tree, "c");
        add_candidate(&mut tree, "d");
        let chance_id = tree.branches[&branch].chance_id.clone().unwrap();
        // The three unrelated Chances exceed the scene limit together, but not individually.
        let payload_size = 6 * 1024 * 1024;
        for (id, chance) in &mut tree.chances {
            if *id != chance_id {
                chance.authority_evidence = Some(json!({"payload": "x".repeat(payload_size)}));
            }
        }
        let (result, trace) = settle(
            &policy,
            &engine,
            SpeculationCoordinator::prepare_match_work(&tree, &policy, &branch, 200).unwrap(),
        );
        result.unwrap();
        let root = dir.path().join("policy_evidence");
        let mut sink = Sink::open(root.clone(), policy).unwrap();
        let settlement = Settlement::Match {
            chance: Some(chance_id),
            rule: Some("test".into()),
            branch,
        };
        for id in 1..=2 {
            sink.record(
                Capture {
                    record_id: format!("test/{id}"),
                    run_id: "test".into(),
                    task_id: "test".into(),
                    at_ms: 200,
                    work_id: id,
                    settlement: settlement.clone(),
                    tree: Some(tree.clone()),
                    permit: None,
                },
                trace.clone(),
            )
            .unwrap();
            tree.metrics.clear();
        }

        let report = calibrate(dir.path()).unwrap();
        assert_eq!(report["calibrated_count"], 2, "{report:#}");
        assert_eq!(report["diagnostic_count"], 0);

        let evidence = Evidence::open(dir.path()).unwrap();
        let scenes: Vec<_> = evidence
            .records
            .values()
            .map(|record| match &record.status {
                RecordStatus::Complete { scene, .. } => evidence.blob(scene).unwrap(),
                RecordStatus::Incomplete { reason } => panic!("{reason}"),
            })
            .collect();
        assert_ne!(scenes[0], scenes[1]);
        for path in ["/branches", "/tree/branches", "/tree/chances"] {
            let entries = scenes[0].pointer(path).unwrap().as_object().unwrap();
            assert!(entries.values().all(Value::is_string), "{path}");
            assert_eq!(scenes[0].pointer(path), scenes[1].pointer(path), "{path}");
        }
        let blobs = root.join("blobs");
        let large_blobs = fs::read_dir(&blobs)
            .unwrap()
            .map(|file| file.unwrap())
            .filter(|file| file.metadata().unwrap().len() > payload_size as u64)
            .count();
        assert_eq!(large_blobs, 3, "both records share three large Chance blobs");

        let id = scenes[0]["tree"]["chances"]
            .as_object()
            .unwrap()
            .values()
            .next()
            .unwrap()
            .as_str()
            .unwrap();
        fs::write(blobs.join(format!("{id}.json")), b"{}").unwrap();
        let report = calibrate(dir.path()).unwrap();
        assert_eq!(report["calibrated_count"], 0);
        assert_eq!(report["diagnostic_count"], 2);
        for row in report["diagnostic"].as_array().unwrap() {
            assert_eq!(row["first_difference"]["stage"], "evidence");
            assert_eq!(
                row["first_difference"]["reason"],
                format!("blob digest mismatch: {id}")
            );
        }
    }

    #[test]
    fn growing_action_history_shares_blobs_and_loads_older_scenes() {
        let dir = tempfile::tempdir().unwrap();
        let policy = PolicyEngine::offline()
            .compile(
                &Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/policy/coding/policy.yaml"),
            )
            .unwrap();
        let root = dir.path().join("policy_evidence");
        let sink = Sink::open(root.clone(), policy).unwrap();
        let evidence = Evidence::open(dir.path()).unwrap();
        let mut snapshot = json!({"tree": {"branches": {"authority": {"progress": {
            "action_reads": {"mounts": {}, "by_action": []},
            "action_writes": {"mounts": {}, "by_action": []},
        }}}}});
        let paths = ["action_reads", "action_writes"];
        let branch = "/tree/branches/authority";
        let mut scenes = Vec::new();
        let mut history = [Vec::new(), Vec::new()];
        for action in 0..3 {
            for (field, history) in paths.into_iter().zip(&mut history) {
                let row = json!({"action_id": format!("action-{action}"), "mounts": {
                    "workspace": {"paths": [format!("/{field}/{}", "x".repeat(256 * 1024))]},
                }});
                history.push(hash(&row).unwrap());
                snapshot.pointer_mut(branch).unwrap()["progress"][field]["by_action"]
                    .as_array_mut()
                    .unwrap()
                    .push(row);
            }
            let scene = sink.scene(snapshot.clone()).unwrap();
            let stored = evidence.blob(&scene).unwrap();
            let stored_branch = evidence
                .blob(stored.pointer(branch).unwrap().as_str().unwrap())
                .unwrap();
            for (field, history) in paths.into_iter().zip(&history) {
                assert!(stored_branch["progress"][field]["mounts"].is_string());
                assert!(
                    stored_branch["progress"][field]["by_action"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(Value::as_str)
                        .eq(history.iter().map(|id| Some(id.as_str())))
                );
            }
            assert_eq!(evidence.snapshot(&scene).unwrap(), snapshot);
            scenes.push(scene);
        }

        let inline = sink.blob(&snapshot).unwrap();
        let mut parent_only = snapshot.clone();
        *parent_only.pointer_mut(branch).unwrap() =
            json!(sink.blob(snapshot.pointer(branch).unwrap()).unwrap());
        let parent_only = sink.blob(&parent_only).unwrap();

        let id = &history[0][0];
        fs::write(root.join("blobs").join(format!("{id}.json")), b"{}").unwrap();
        for scene in scenes {
            assert_eq!(
                evidence.snapshot(&scene).unwrap_err().to_string(),
                format!("blob digest mismatch: {id}")
            );
        }
        for scene in [inline, parent_only] {
            assert_eq!(evidence.snapshot(&scene).unwrap(), snapshot);
        }
    }

    #[test]
    fn blob_verification_accepts_non_roundtrip_float_costs() {
        let dir = tempfile::tempdir().unwrap();
        let policy = PolicyEngine::offline()
            .compile(
                &Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/policy/coding/policy.yaml"),
            )
            .unwrap();
        let root = dir.path().join("policy_evidence");
        let sink = Sink::open(root, policy).unwrap();
        let id = sink
            .blob(&json!({ "cost_usd": 0.0011849599999999999_f64 }))
            .unwrap();
        let evidence = Evidence::open(dir.path()).unwrap();
        evidence.blob(&id).unwrap();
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
        let bytes = read_bytes(&self.dir.join("blobs").join(format!("{id}.json")))?;
        if digest(&bytes) != id {
            return Err(format!("blob digest mismatch: {id}").into());
        }
        Ok(serde_json::from_slice(&bytes)?)
    }

    fn snapshot(&self, scene: &str) -> Result<Value, Error> {
        let mut snapshot = self.blob(scene)?;
        visit_scene_blobs(&mut snapshot, BlobOrder::ParentFirst, |entry| {
            // Older scenes can keep any of these objects inline.
            if let Value::String(id) = entry {
                *entry = self.blob(id)?;
            }
            Ok(())
        })?;
        Ok(snapshot)
    }

    pub(super) fn scene(&self, record: &Record) -> Result<SpeculativeTree, Error> {
        let RecordStatus::Complete { scene, .. } = &record.status else {
            return Err("incomplete settlement evidence".into());
        };
        Ok(serde_json::from_value::<SettlementSnapshot>(self.snapshot(scene)?)?.restore()?)
    }
}
