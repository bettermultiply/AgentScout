use super::*;
use crate::control_plane::{
    gateway::agent::protocol::{ActionKind, ActionStatus, AgentCommand, AgentMessage},
    policy::{Decision, PolicyMetric},
    speculative_tree::{BranchStatus, ControlActions, PendingToolReuse, SessionReusableTool},
};
use std::{fs, path::PathBuf};

fn coding() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/policy/coding/policy.yaml")
}

pub(super) fn fixture_policy(
    dir: &Path,
    history: usize,
    ignore: &str,
    binding: &str,
    dispose: &str,
) -> PathBuf {
    let path = dir.join(format!("{binding}-{dispose}-{history}.yaml"));
    fs::write(dir.join("decisions.py"), r#"
import ascout_policy as ap

def small(history):
    return ap.Match.compatible({'history': len(history)})

def full(history, action_freshness, user_task):
    return ap.Match.compatible({'history': len(history), 'freshness': dict(action_freshness.statuses), 'prompts': list(user_task.prompts)})

def promote(candidates):
    return ap.Dispose({c.branch_id: ap.Promote() for c in candidates})

def discard(candidates):
    return ap.Dispose({c.branch_id: ap.Discard() for c in candidates})

def wait(candidates):
    return ap.Dispose({c.branch_id: ap.Wait() for c in candidates})

def reuse(candidates):
    return ap.Dispose({c.branch_id: ap.Salvage(reuse_tool_result=c.match.reusable_tools) for c in candidates})

def duplicate(candidates):
    return ap.Dispose({c.branch_id: ap.Salvage(reuse_tool_result=c.match.reusable_tools * 2) for c in candidates})
"#).unwrap();
    fs::write(
        &path,
        format!(
            r#"version: 1
language: python
files: [decisions.py]
ignore_globs: [{ignore}]
select: {{max_active_candidates: 4}}
rebalance: false
dispose: {dispose}
rules:
  - name: test
    admit:
      include: [{{kind: model_inference}}]
    launch: eager
    predict:
      draft: {{model: testing/fake}}
    extent: {{max_steps: 4}}
    effect: allow
    match:
      function: {binding}
      history: {{mode: transcript_tail, max_entries: {history}}}
    dispose: {dispose}
"#
        ),
    )
    .unwrap();
    path
}

pub(super) fn tree() -> SpeculativeTree {
    let mut tree = SpeculativeTree::new("agent".into());
    tree.set_execution_id("test-run".into()).unwrap();
    tree.create_authority("root", "prompt").unwrap();
    tree.handle_message(AgentMessage::BranchStarted {
        branch_id: "root".into(),
    })
    .unwrap();
    tree.bind_filesystem_mounts();
    tree.metrics = vec![PolicyMetric::ActionWrites, PolicyMetric::ActionReads];
    for (i, text) in ["first prompt", "second prompt", "third prompt"]
        .into_iter()
        .enumerate()
    {
        tree.handle_message(AgentMessage::Transcript {
            branch_id: "root".into(),
            session_entry_id: None,
            entry: json!({"role":"user","timestamp":i as u64 + 1,"content":text}),
        })
        .unwrap();
    }
    tree
}

pub(super) fn add_candidate(tree: &mut SpeculativeTree, op: &str) -> String {
    let chance = tree
        .admit_chance(
            "root",
            op,
            "model",
            Some("test".into()),
            json!({}),
            None,
            Some(100),
        )
        .unwrap();
    tree.record_authority_outcome(&chance, json!({"model_action_id":op,"tool_calls":[]}), None)
        .unwrap();
    let AgentCommand::StartCandidate { branch_id, .. } = tree
        .create_candidate(&chance, Some("test".into()), &json!({"payload":{"kind":"model_output"}}))
        .unwrap()
    else {
        unreachable!()
    };
    tree.handle_message(AgentMessage::BranchStarted {
        branch_id: branch_id.clone(),
    })
    .unwrap();
    branch_id
}

fn tool(tree: &mut SpeculativeTree, branch: &str, id: &str, evidence: Value) {
    tree.handle_message(AgentMessage::ActionStarted {
        task_id: "test-run".into(),
        branch_id: branch.into(),
        action_id: id.into(),
        action_kind: ActionKind::ToolExecution,
        name: "bash".into(),
        arguments: json!({"command":"cargo test"}),
        parent_action_id: None,
        checkpoint: None,
        timestamp_ms: 110,
    })
    .unwrap();
    tree.handle_message(AgentMessage::ActionFinished {
        task_id: "test-run".into(),
        branch_id: branch.into(),
        action_id: id.into(),
        action_kind: ActionKind::ToolExecution,
        status: ActionStatus::Succeeded,
        result: json!({"tool_name":"bash","exit_code":0}),
        evidence: Some(evidence),
        timestamp_ms: 120,
    })
    .unwrap();
}

pub(super) fn settle(
    policy: &CompiledPolicy,
    engine: &PolicyEngine,
    work: DispatchedOperation,
) -> (Result<ControlResult, String>, SettlementTrace) {
    let coordinator = SpeculationCoordinator::offline();
    let result = coordinator.settle(policy, engine, work, |_, check| Comparison::Answered {
        request: check.into(),
        response: Box::new(
            serde_json::from_value(json!({
                "request_id":"compare", "status":"completed", "can_accept_operations":true,
                "follow_up":[], "resources":[], "remaining":[], "filesystem":{"path_comparison":{}}
            }))
            .unwrap(),
        ),
    });
    let mut trace = coordinator.settlement_trace.into_inner().unwrap();
    trace.finish(&result);
    (result, trace)
}

#[test]
fn round_trip_calibrates_assets_and_candidate_order_and_deduplicates_history() {
    let dir = tempfile::tempdir().unwrap();
    let policy_path = fixture_policy(dir.path(), 1, "'/ignored/**'", "small", "discard");
    let engine = PolicyEngine::offline();
    let policy = engine.compile(&policy_path).unwrap();
    let mut tree = tree();
    let a = add_candidate(&mut tree, "a");
    let b = add_candidate(&mut tree, "b");
    let disabled = EvidenceWriter::start(dir.path(), &policy, false, |_| {
        panic!("disabled capture wrote a diagnostic")
    })
    .unwrap();
    assert!(disabled.is_none());
    assert!(!dir.path().join("policy_evidence").exists());
    let mut writer = EvidenceWriter::start(dir.path(), &policy, true, |_| {})
        .unwrap()
        .unwrap();
    let mut actions = ControlActions::default();
    let stale = ControlOperation::Match(a.clone());
    let mut stale_tree = tree.clone();
    stale_tree.schedule(stale.clone(), &mut actions);
    let stale_id = actions.operations.pop().unwrap().0;
    let stale_scene = writer.capture(&stale_tree, &stale, &RuntimeCapabilities::default(), stale_id, 199).unwrap();
    let (result, _) = settle(
        &policy,
        &engine,
        SpeculationCoordinator::prepare_match_work(&tree, &policy, &a, 199).unwrap(),
    );
    stale_tree.branch_mut(&a).unwrap();
    assert!(
        !stale_tree
            .complete_work(stale_id, result)
            .unwrap()
            .settlement_applied
    );
    drop(stale_scene);
    for branch in [&a, &b] {
        let work = ControlOperation::Match(branch.clone());
        tree.schedule(work.clone(), &mut actions);
        let id = actions.operations.pop().unwrap().0;
        let scene = writer.capture(&tree, &work, &RuntimeCapabilities::default(), id, 200).unwrap();
        let (result, trace) = settle(
            &policy,
            &engine,
            SpeculationCoordinator::prepare_match_work(&tree, &policy, branch, 200).unwrap(),
        );
        assert!(tree.complete_work(id, result).unwrap().settlement_applied);
        writer.record(scene, trace, &tree);
    }
    for id in [&a, &b] {
        assert!(tree.cached_match(id).is_some());
        assert!(tree.candidate_due(id));
    }
    let entries = vec![a.clone(), b.clone()];
    let work = ControlOperation::Dispose("root".into(), entries.clone());
    let measure = |writer: Option<&EvidenceWriter>| {
        let start = std::time::Instant::now();
        for id in 0..1000 {
            std::hint::black_box(
                std::hint::black_box(writer)
                    .and_then(|writer| writer.capture(&tree, &work, &RuntimeCapabilities::default(), id, 200)),
            );
        }
        start.elapsed() / 1000
    };
    eprintln!(
        "two-candidate capture (1000 iterations): disabled {:?}, enabled {:?} per call",
        measure(disabled.as_ref()),
        measure(Some(&writer))
    );
    tree.schedule(work.clone(), &mut actions);
    let id = actions.operations.pop().unwrap().0;
    let scene = writer.capture(&tree, &work, &RuntimeCapabilities::default(), id, 200).unwrap();
    let work =
        SpeculationCoordinator::prepare_dispose(&policy, &tree, "root", &entries, 200, false)
            .unwrap();
    let (result, trace) = settle(
        &policy,
        &engine,
        DispatchedOperation::Dispose(Box::new(work)),
    );
    let mut changed = tree.clone();
    changed.branches.get_mut(&b).unwrap().status = BranchStatus::Discarded;
    // Preserve the dispatch versions to exercise the application-time guard itself.
    let work =
        SpeculationCoordinator::prepare_dispose(&policy, &tree, "root", &entries, 200, false)
            .unwrap();
    let (other_result, _) = settle(
        &policy,
        &engine,
        DispatchedOperation::Dispose(Box::new(work)),
    );
    let completion = changed.complete_work(id, other_result).unwrap();
    assert!(completion.settlement_applied && completion.settlement_partial);
    let completion = tree.complete_work(id, result).unwrap();
    assert!(completion.settlement_applied && !completion.settlement_partial);
    writer.record(scene, trace, &tree);
    drop(writer);

    let root = dir.path().join("policy_evidence");
    let bundles: Value =
        serde_json::from_slice(&fs::read(root.join("policy_bundle.json")).unwrap()).unwrap();
    let policy_bundle = bundles["bundles"]
        .as_object()
        .unwrap()
        .values()
        .next()
        .unwrap();
    assert_eq!(policy_bundle["ignore_globs"], json!(["/ignored/**"]));
    assert!(policy_bundle["files"]["decisions.py"].is_string());
    assert!(
        policy_bundle["definition"]
            .as_str()
            .unwrap()
            .contains("max_entries: 1")
    );
    assert!(
        !policy_bundle["builtin_files"]
            .as_object()
            .unwrap()
            .is_empty()
    );
    let transcript_blobs = fs::read_dir(root.join("blobs"))
        .unwrap()
        .flatten()
        .filter(|file| {
            let v: Value = serde_json::from_slice(&fs::read(file.path()).unwrap()).unwrap();
            v[0]["content"] == "first prompt"
        })
        .count();
    assert_eq!(transcript_blobs, 1);
    let report = calibrate(dir.path()).unwrap();
    assert_eq!(report["calibrated_count"], 3, "{report:#}");
    let report = compare(dir.path(), &policy_path, None, None).unwrap();
    assert_eq!(report["calibrated_count"], 1, "{report:#}");
    assert!(
        report["calibrated"][0]["first_difference"].is_null(),
        "{report:#}"
    );
    let report = compare(dir.path(), &policy_path, None, Some("test")).unwrap();
    assert_eq!(report["calibrated_count"], 1, "{report:#}");

    let decisions = dir.path().join("decisions.py");
    let source = fs::read_to_string(&decisions).unwrap();
    fs::write(&decisions, source.replace("return ap.Match.compatible({'history': len(history)})",
        "return ap.WithState(ap.Match.compatible({'history': len(history)}), {'checked': True})")).unwrap();
    let report = compare(dir.path(), &policy_path, None, None).unwrap();
    assert_eq!(report["calibrated_count"], 1, "{report:#}");
    let row = &report["calibrated"][0];
    assert!(
        row["first_difference"]["actual"][0]
            .as_str()
            .unwrap()
            .starts_with("policy_state_patch/"),
        "{report:#}"
    );
    let without_patches = |side: &Value| {
        side.as_array()
            .unwrap()
            .iter()
            .filter(|stage| {
                !stage[0]
                    .as_str()
                    .unwrap()
                    .starts_with("policy_state_patch/")
            })
            .cloned()
            .collect::<Vec<_>>()
    };
    assert_eq!(
        without_patches(&row["baseline"]),
        without_patches(&row["candidate"])
    );

    let path = root.join("records.jsonl");
    let mut rows: Vec<Value> = fs::read_to_string(&path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    rows[0]["status"]["answers"][0][1]["salvageable_results"] =
        json!([{"id":"a","notification":"tampered"}]);
    fs::write(
        &path,
        rows.iter()
            .map(|row| format!("{row}\n"))
            .collect::<String>(),
    )
    .unwrap();
    let report = calibrate(&root).unwrap();
    assert_eq!(report["diagnostic_count"], 2, "{report:#}");
    assert_eq!(
        report["diagnostic"][0]["first_difference"]["stage"],
        "match"
    );
    rows[0]["status"]["answers"][0][1]
        .as_object_mut()
        .unwrap()
        .remove("salvageable_results");
    rows[2]["settlement"]["candidates"]
        .as_array_mut()
        .unwrap()
        .reverse();
    fs::write(
        &path,
        rows.iter()
            .map(|row| format!("{row}\n"))
            .collect::<String>(),
    )
    .unwrap();
    let report = calibrate(&root).unwrap();
    assert_eq!(report["diagnostic_count"], 1, "{report:#}");
    assert_eq!(
        report["diagnostic"][0]["first_difference"]["stage"],
        "candidate_order"
    );
}

#[test]
fn compare_paths_reuses_only_covered_paths_from_the_same_environments() {
    use super::super::controller::OverlapCheck;
    let check = |source: &str, files: &[&str]| OverlapCheck {
        target_environment_id: "parent".into(),
        source_environment_id: source.into(),
        files: files.iter().map(|p| (*p).to_owned()).collect(),
        dirs: vec!["/dir".into()],
    };
    let request = CompareRequest::from(check("candidate", &["/covered", "/other"]));
    let answer = Comparison::Answered {
        request: request.clone(),
        response: Box::new(serde_json::from_value(json!({
            "request_id":"compare", "status":"completed", "can_accept_operations":true,
            "follow_up":[], "resources":[], "remaining":[], "filesystem":{"path_comparison":{
                "unchanged_files":["/covered", "/other", "/unrequested"], "unchanged_dirs":["/dir"]
            }}
        })).unwrap()),
    };
    let Comparison::Uncovered {
        paths: Some(paths), ..
    } = Comparison::replay(
        Some(&answer),
        check("candidate", &["/covered", "/unrequested"]),
    )
    else {
        panic!("expected incomplete path coverage");
    };
    assert_eq!(paths.unchanged_files, ["/covered"]);
    assert_eq!(paths.unchanged_dirs, ["/dir"]);
    assert!(matches!(
        Comparison::replay(Some(&answer), check("other-env", &["/covered"])),
        Comparison::Uncovered { paths: None, .. }
    ));
    let failed = Comparison::Failed {
        request,
        error: "runtime unavailable".into(),
    };
    assert!(matches!(
        Comparison::replay(Some(&failed), check("candidate", &["/covered"])),
        Comparison::Failed { .. }
    ));
}

#[test]
fn compare_paths_gaps_and_missing_query_evidence_are_diagnostic() {
    let dir = tempfile::tempdir().unwrap();
    let original = fixture_policy(dir.path(), 1, "'/work/extra'", "full", "discard");
    let candidate = dir.path().join("wider.yaml");
    fs::write(
        &candidate,
        fs::read_to_string(&original)
            .unwrap()
            .replace("'/work/extra'", "'/ignored/**'"),
    )
    .unwrap();
    let engine = PolicyEngine::offline();
    let policy = engine.compile(&original).unwrap();
    let mut tree = tree();
    let a = add_candidate(&mut tree, "a");
    tree.branches.get_mut("root").unwrap().environment_id = Some("parent-env".into());
    tree.branches.get_mut(&a).unwrap().environment_id = Some("candidate-env".into());
    tool(
        &mut tree,
        "root",
        "write",
        json!({"action_writes":{"paths":["/work/covered", "/work/extra"],"truncated":false}}),
    );
    tool(
        &mut tree,
        &a,
        "read",
        json!({"action_reads":{"paths":["/work/covered", "/work/extra"],"truncated":false}}),
    );
    let mut writer = EvidenceWriter::start(dir.path(), &policy, true, |_| {})
        .unwrap()
        .unwrap();
    let work = ControlOperation::Match(a.clone());
    let snapshot = writer.capture(&tree, &work, &RuntimeCapabilities::default(), 1, 200).unwrap();
    let (result, mut trace) = settle(
        &policy,
        &engine,
        SpeculationCoordinator::prepare_match_work(&tree, &policy, &a, 200).unwrap(),
    );
    let Comparison::Answered { request, response } = trace.comparisons.get_mut("match").unwrap()
    else {
        panic!("missing query");
    };
    assert_eq!(request.files, ["/work/covered"]);
    // An empty unchanged set is an answer, not a failed or missing query.
    assert_eq!(
        response.filesystem.as_ref().unwrap().path_comparison,
        Some(PathComparison::default())
    );
    let Ok(ControlResult::Match(outcome)) = result else {
        panic!("missing match")
    };
    writer.record(snapshot, trace, &tree);
    tree.cache_match(&a, outcome);
    let entries = vec![a.clone()];
    let snapshot = writer
        .capture(
            &tree,
            &ControlOperation::Dispose("root".into(), entries.clone()),
            &RuntimeCapabilities::default(),
            2,
            200,
        )
        .unwrap();
    let input =
        SpeculationCoordinator::prepare_dispose(&policy, &tree, "root", &entries, 200, false)
            .unwrap();
    let (_, trace) = settle(
        &policy,
        &engine,
        DispatchedOperation::Dispose(Box::new(input)),
    );
    writer.record(snapshot, trace, &tree);
    drop(writer);
    let report = calibrate(dir.path()).unwrap();
    assert_eq!(report["calibrated_count"], 2, "{report:#}");
    let report = compare(dir.path(), &candidate, None, None).unwrap();
    assert_eq!(report["calibrated_count"], 0, "{report:#}");
    assert_eq!(
        report["diagnostic"][0]["compare_paths_uncovered"], true,
        "{report:#}"
    );
    let path = dir.path().join("policy_evidence/records.jsonl");
    let mut rows: Vec<Value> = fs::read_to_string(&path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    rows[0]["status"]["comparisons"]
        .as_object_mut()
        .unwrap()
        .remove("match");
    fs::write(
        path,
        rows.iter()
            .map(|row| format!("{row}\n"))
            .collect::<String>(),
    )
    .unwrap();
    let report = calibrate(dir.path()).unwrap();
    assert_eq!(report["diagnostic_count"], 2, "{report:#}");
    assert_eq!(
        report["diagnostic"][0]["first_difference"]["stage"],
        "compare_paths"
    );
}

#[test]
fn snapshot_reprojects_history_new_fields_and_unfiltered_path_freshness() {
    use crate::control_plane::speculative_tree::evidence::SettlementSnapshot;
    let dir = tempfile::tempdir().unwrap();
    let engine = PolicyEngine::offline();
    let old = engine
        .compile(&fixture_policy(
            dir.path(),
            1,
            "'/work/**'",
            "small",
            "discard",
        ))
        .unwrap();
    let new = engine
        .compile(&fixture_policy(
            dir.path(),
            8,
            "'/ignored/**'",
            "full",
            "discard",
        ))
        .unwrap();
    let mut tree = tree();
    let a = add_candidate(&mut tree, "auth");
    tool(
        &mut tree,
        "root",
        "auth-write",
        json!({"action_writes":{"paths":["/work/test"],"truncated":false},"action_reads":{"paths":[],"truncated":false}}),
    );
    tool(
        &mut tree,
        &a,
        "read",
        json!({"action_writes":{"paths":[],"truncated":false},"action_reads":{"paths":["/work/test"],"truncated":false}}),
    );
    tool(
        &mut tree,
        &a,
        "partial",
        json!({"action_writes":{"paths":[],"truncated":false},"action_reads":{"paths":[],"truncated":true}}),
    );
    let frozen = serde_json::to_value(SettlementSnapshot::capture(tree)).unwrap();
    assert_eq!(frozen["branches"][&a]["action_reads_state"], "truncated");
    let mut corrupt = frozen.clone();
    corrupt["branches"][&a]["action_reads_state"] = json!("unknown");
    let corrupt = serde_json::from_value::<SettlementSnapshot>(corrupt).unwrap();
    assert!(
        corrupt
            .restore()
            .err()
            .unwrap()
            .to_string()
            .contains("action path state mismatch")
    );
    let scene = serde_json::from_value::<SettlementSnapshot>(frozen)
        .unwrap()
        .restore()
        .unwrap();
    let run = |policy| {
        settle(
            policy,
            &engine,
            SpeculationCoordinator::prepare_match_work(&scene, policy, &a, 200).unwrap(),
        )
    };
    let (result, _) = run(&old);
    let Ok(ControlResult::Match(old)) = result else {
        panic!("{}", result.err().unwrap());
    };
    let (result, _) = run(&new);
    let Ok(ControlResult::Match(new)) = result else {
        panic!("{}", result.err().unwrap());
    };
    assert_eq!(old.details["history"], 0); // The last history entry was a separately supplied action observation.
    assert_eq!(new.details["history"], 3);
    assert_eq!(
        new.details["prompts"],
        json!(["first prompt", "second prompt", "third prompt"])
    );
    assert_eq!(
        new.details["freshness"],
        json!({"partial":"unknown","read":"tainted"})
    );
}

#[test]
fn dispose_routes_candidates_under_one_chance_by_their_own_rules() {
    let dir = tempfile::tempdir().unwrap();
    let path = fixture_policy(dir.path(), 1, "'/ignored/**'", "small", "discard");
    let yaml = fs::read_to_string(&path).unwrap();
    let (_, rule) = yaml.split_once("\nrules:\n").unwrap();
    fs::write(&path, format!("{yaml}{}", rule.replacen("name: test", "name: other", 1))).unwrap();
    let engine = PolicyEngine::offline();
    let policy = engine.compile(&path).unwrap();
    let mut tree = tree();
    let a = add_candidate(&mut tree, "model");
    let chance = tree.branches[&a].chance_id.clone().unwrap();
    let AgentCommand::StartCandidate { branch_id: b, rule_name, .. } = tree
        .create_candidate(&chance, Some("other".into()), &json!({"payload":{"kind":"model_output"}}))
        .unwrap()
    else {
        unreachable!()
    };
    assert_eq!(rule_name.as_deref(), Some("other"));
    let entries = [a.clone(), b.clone()];
    for (candidate, rule) in entries.iter().zip(["test", "other"]) {
        assert_eq!(tree.branch_rule_name(candidate), Some(rule));
        assert_eq!(tree.branch_proposal(candidate).unwrap().rule_name.as_deref(), Some(rule));
        let work = SpeculationCoordinator::prepare_match_work(&tree, &policy, candidate, 200).unwrap();
        let (result, _) = settle(&policy, &engine, work);
        let ControlResult::Match(outcome) = result.unwrap() else { unreachable!() };
        tree.cache_match(candidate, outcome);
    }
    let input = SpeculationCoordinator::prepare_dispose(&policy, &tree, "root", &entries, 200, false).unwrap();
    let (result, trace) = settle(&policy, &engine, DispatchedOperation::Dispose(Box::new(input)));
    assert!(result.is_ok(), "{:?}", result.err());
    for (route, candidate) in [("rule.dispose/test", &a), ("rule.dispose/other", &b)] {
        let (_, answer) = trace.answers.iter().find(|(stage, _)| stage == route).unwrap();
        let answer = answer.as_object().unwrap();
        assert_eq!(answer.len(), 1);
        assert_eq!(answer[candidate]["intent"], "Discard");
    }
    let (_, answer) = trace.answers.iter().find(|(stage, _)| stage == "global_dispose").unwrap();
    assert_eq!(answer.as_object().unwrap().len(), 2);
}

#[test]
fn only_one_promote_and_finished_wait_fails_contract() {
    let dir = tempfile::tempdir().unwrap();
    let engine = PolicyEngine::offline();
    let promote = engine
        .compile(&fixture_policy(
            dir.path(),
            1,
            "'/ignored/**'",
            "small",
            "promote",
        ))
        .unwrap();
    let wait = engine
        .compile(&fixture_policy(
            dir.path(),
            1,
            "'/ignored/**'",
            "small",
            "wait",
        ))
        .unwrap();
    let upgrade_path = fixture_policy(dir.path(), 1, "'/ignored/**'", "small", "discard");
    let yaml = fs::read_to_string(&upgrade_path)
        .unwrap()
        .replace("\ndispose: discard", "\ndispose: promote");
    fs::write(&upgrade_path, yaml).unwrap();
    let upgrade = engine.compile(&upgrade_path).unwrap();
    let mut tree = tree();
    let a = add_candidate(&mut tree, "model");
    let b = add_candidate(&mut tree, "model");
    let entries = vec![a.clone(), b.clone()];
    for candidate in &entries {
        let branch = tree.branches.get_mut(candidate).unwrap();
        branch.status = BranchStatus::Finished;
        branch.execution_state.turn_active = false;
        let work =
            SpeculationCoordinator::prepare_match_work(&tree, &promote, candidate, 200).unwrap();
        let (result, _) = settle(&promote, &engine, work);
        let Ok(ControlResult::Match(outcome)) = result else {
            panic!("{}", result.err().unwrap());
        };
        tree.cache_match(candidate, outcome);
    }
    let run = |policy| {
        let input =
            SpeculationCoordinator::prepare_dispose(policy, &tree, "root", &entries, 200, false)
                .unwrap();
        settle(
            policy,
            &engine,
            DispatchedOperation::Dispose(Box::new(input)),
        )
    };
    let (result, trace) = run(&promote);
    assert!(result.is_ok(), "{:?}", result.err());
    let raw = &trace.answers[1].1;
    assert_eq!(raw[&a]["intent"], "Promote");
    assert_eq!(raw[&b]["intent"], "Promote");
    let final_ = &trace
        .answers
        .iter()
        .find(|(stage, _)| stage == "final_disposition")
        .unwrap()
        .1;
    assert!(final_[0]["intent"].get("Promote").is_some(), "{final_}");
    assert_eq!(final_[1]["intent"], "Discard");
    assert_eq!(final_[0]["compatible"], true);
    assert_eq!(final_[1]["compatible"], false);
    let (result, trace) = run(&wait);
    assert!(result.err().unwrap().starts_with("rule.dispose"));
    assert_eq!(trace.answers[1].1[&a]["intent"], "Wait");
    let (result, trace) = run(&upgrade);
    assert!(result.err().unwrap().starts_with("global_dispose"));
    assert_eq!(trace.answers[2].1[&b]["intent"], "Promote");
}

#[test]
fn reuse_claims_across_candidates_are_unique_and_duplicates_within_a_proposal_are_invalid() {
    let dir = tempfile::tempdir().unwrap();
    let engine = PolicyEngine::offline();
    let policy = |dispose| {
        engine
            .compile(&fixture_policy(
                dir.path(),
                1,
                "'/ignored/**'",
                "small",
                dispose,
            ))
            .unwrap()
    };
    let reuse = policy("reuse");
    let duplicate = policy("duplicate");
    let mut tree = tree();
    let a = add_candidate(&mut tree, "model");
    let b = add_candidate(&mut tree, "model");
    let entries = vec![a.clone(), b.clone()];
    for id in &entries {
        let chance_id = tree.branches[id].chance_id.clone().unwrap();
        tree.chances.get_mut(&chance_id).unwrap().speculation_kind =
            Some(ActionKind::ModelInference);
        tree.record_authority_outcome(
            &chance_id,
            json!({"model_action_id":"model","tool_calls":[{"id":"target","name":"read"}]}),
            None,
        )
        .unwrap();
        tree.handle_message(AgentMessage::ActionFinished {
            task_id: "test-run".into(),
            branch_id: id.clone(),
            action_id: "read".into(),
            action_kind: ActionKind::ToolExecution,
            status: ActionStatus::Succeeded,
            result: json!({"tool_name":"read","content":"ready"}),
            evidence: None,
            timestamp_ms: 120,
        })
        .unwrap();
    }
    // The sibling cache pool is part of the Match snapshot.
    for id in &entries {
        let mut matched = MatchOutcome::failed("fixture".into());
        matched.policy_error = None;
        matched.reusable_tools =
            vec![json!({"sources":[{"action_id":"read"}],"target_action_id":"target"})];
        tree.cache_match(id, matched);
    }
    let run = |policy| {
        let input =
            SpeculationCoordinator::prepare_dispose(policy, &tree, "root", &entries, 200, false)
                .unwrap();
        settle(
            policy,
            &engine,
            DispatchedOperation::Dispose(Box::new(input)),
        )
    };
    let (result, trace) = run(&reuse);
    assert!(result.is_ok(), "{:?}", result.err());
    let final_ = &trace
        .answers
        .iter()
        .find(|(stage, _)| stage == "physical_pruning")
        .unwrap()
        .1;
    assert_eq!(
        final_[0][1]["Salvage"]["reuse"][0]["target_action_id"], "target",
        "{final_}"
    );
    assert_eq!(final_[1][1], "Discard");
    let (result, _) = run(&duplicate);
    assert!(result.err().unwrap().starts_with("rule.dispose"));
}

#[test]
fn offline_worker_denies_file_writes_network_and_tool_execution() {
    let dir = tempfile::tempdir().unwrap();
    let source = fixture_policy(dir.path(), 1, "'/ignored/**'", "small", "discard");
    let path = dir.path().join("decisions.py");
    let marker = dir.path().join("must-not-be-created");
    let code = fs::read_to_string(&path).unwrap().replace(
        "return ap.Match.compatible({'history': len(history)})",
        &format!(r#"
    import socket
    import subprocess
    blocked = []
    for effect in (lambda: open({marker:?}, 'w'), socket.socket, lambda: subprocess.run(['/usr/bin/true'])):
        try:
            effect()
        except OSError:
            blocked.append(True)
        else:
            blocked.append(False)
    return ap.Match.compatible({{'blocked': blocked}})"#),
    );
    fs::write(path, code).unwrap();
    let engine = PolicyEngine::offline();
    let policy = engine.compile(&source).unwrap();
    let mut tree = tree();
    let candidate = add_candidate(&mut tree, "match");
    let work = SpeculationCoordinator::prepare_match_work(&tree, &policy, &candidate, 200).unwrap();
    let (result, _) = settle(&policy, &engine, work);
    let Ok(ControlResult::Match(outcome)) = result else {
        panic!("{}", result.err().unwrap());
    };
    assert_eq!(outcome.details["blocked"], json!([true, true, true]));
    assert!(!marker.exists());
}

#[test]
fn session_tool_match_validates_and_delivers_reuse_without_live_candidates() {
    let engine = PolicyEngine::offline();
    let policy = engine.compile(&coding()).unwrap();
    let mut tree = tree();
    tree.workspace_path = Some("/work".into());
    tree.session_tool_reuse_enabled = true;
    let command = "python -m pytest tests/test_cache.py -q";
    tree.session_reusable_tools.push_back(SessionReusableTool {
        started_at_ms: None,
        branch_id: "released".into(),
        action_id: "source".into(),
        tool_name: "bash".into(),
        arguments: json!({"command": command}),
        exit_code: Some(0),
        is_error: false,
        output_text: "1 passed in 0.10s\n".into(),
        source_truncated: false, preview_truncated: false, truncated: false,
        action_reads: json!({"paths": [], "truncated": true}),
        read_paths: Default::default(),
        read_dirs: Default::default(),
        reads_incomplete: true,
    });
    tree.pending_tool_reuse.insert("root".into(), PendingToolReuse {
        parent_branch_id: "root".into(),
        model_action_id: "model".into(),
        tool_calls: vec![json!({"id": "target", "name": "bash", "arguments": {
            "command": format!("{command} 2>&1 | tail -3")
        }})],
        claimed_targets: Default::default(),
        evaluated_candidates: Default::default(),
        session_matched: false,
        release_needed: true,
    });
    assert!(tree.pending_candidates().is_empty());
    let mut actions = ControlActions::default();
    tree.flush_tool_reuse(&mut actions).unwrap();
    let [(id, op @ ControlOperation::SessionToolMatch(..))] = actions.operations.as_slice() else {
        panic!("expected session cache match");
    };
    let work = SpeculationCoordinator::prepare(&tree, &policy, &RuntimeCapabilities::default(), op, 200).unwrap();
    // The offline engine runs test_ahead.match and validates its output against
    // the actual dispatched input before the coordinator can deliver the mapping.
    let (result, _) = settle(&policy, &engine, work);
    let result = result.expect("session Match must pass policy contract validation");
    if let ControlResult::Match(ref outcome) = result {
        assert!(!outcome.reusable_tools.is_empty(), "session match must produce ToolReuse");
    }
    let actions = tree.complete_work(*id, Ok(result)).unwrap();
    assert!(actions.commands.iter().any(|command| matches!(command,
        AgentCommand::ResolvePending { branch_id, operation_id, outcome: Some(outcome), .. }
        if branch_id == "root" && operation_id == "model" && outcome["phase"] == "continue"
            && outcome["reuse_tool_result"][0]["sources"] == json!([{"branch_id":"released", "action_id":"source"}])
            && outcome["reuse_tool_result"][0]["target_action_id"] == "target"
            && outcome["reuse_tool_result"][0]["model_action_id"] == "model"
            && outcome["reuse_tool_result"][0]["output_position"] == "pipe"
    )));
}

#[test]
fn test_ahead_claims_and_freshness_change_actual_assets() {
    let engine = PolicyEngine::offline();
    let policy = engine.compile(&coding()).unwrap();
    let command = json!({"command":"cargo test --lib runtime::backends::filesystem"});
    let mut input = json!({"proposal":{},"evidence":null,"context":{
        "workspace":"/work","operation_id":"auth-model","authority":{"status":"succeeded","claimed_targets":[],
        "tool_calls":[{"id":"target","name":"bash","arguments":command}]},
        "candidate":{"full_acceptance_eligible":false,"tool_reuse_eligible":true,"yielded":true},
        "candidate_results":[{"tool_name":"bash","arguments":command,"action_id":"source","status":"succeeded",
            "result":{"exit_code":0,"content":"test result: ok. 10 passed\n"},"timestamp_ms":10}],
        "action_freshness":{},"authority_suffix":{},"history":[],"authority_observations":[]
    }});
    let evaluate = |input: &Value, finished| {
        let matched = engine
            .evaluate(&policy, Decision::Match, Some("test_ahead"), input, None)
            .unwrap();
        let disposed = engine.evaluate(&policy, Decision::Dispose, Some("test_ahead"), &json!({
            "parent_branch_id":"root","candidates":[{"branch_id":"a","chance_id":"chance","rule_name":"test_ahead",
                 "is_finished":finished,"yielded":true,"candidate":input["context"]["candidate"],"match":matched}], "context":{}
        }), None).unwrap();
        (matched, disposed)
    };
    let (free, dispose) = evaluate(&input, true);
    assert_eq!(dispose["a"]["intent"], "Salvage");
    assert_eq!(free["reusable_tools"][0]["sources"][0]["action_id"], "source");
    input["context"]["authority"]["claimed_targets"] = json!(["target"]);
    let (claimed, dispose) = evaluate(&input, true);
    assert_eq!(dispose["a"]["intent"], "Yield");
    assert!(
        claimed["reusable_tools"]
            .as_array()
            .is_none_or(Vec::is_empty)
    );
    assert!(
        claimed["salvageable_results"]
            .as_array()
            .is_none_or(Vec::is_empty)
    );
    input["context"]["authority"]["claimed_targets"] = json!([]);
    input["context"]["authority_suffix"] = json!({"action_writes":{"truncated":true}});
    input["context"]["action_freshness"] = json!({"available":true,"statuses":{"source":"fresh"}});
    let (fresh, _) = evaluate(&input, true);
    assert_eq!(fresh["details"]["premise"], "disjoint");
    input["context"]["action_freshness"]["statuses"]["source"] = json!("tainted");
    let (tainted, _) = evaluate(&input, true);
    assert_eq!(tainted["details"]["premise"], "conflict");
    assert!(
        tainted["reusable_tools"]
            .as_array()
            .is_none_or(Vec::is_empty)
    );
    assert!(
        tainted["salvageable_results"]
            .as_array()
            .is_none_or(Vec::is_empty)
    );
}
