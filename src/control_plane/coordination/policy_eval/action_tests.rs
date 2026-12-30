use super::*;
use crate::control_plane::{
    gateway::agent::protocol::{ActionKind, AgentMessage, BlockedReason},
    policy::PolicyMetric,
    speculative_tree::{BranchStatus, ControlActions},
};
use std::{fs, path::PathBuf};

const SECRET: &str = "secret-command-sentinel";

struct NoRuntime;
impl Runtime for NoRuntime {
    fn call(&self, _: &str, _: Operation) -> io::Result<OperationResult> {
        panic!("unexpected Runtime call")
    }
    fn drain_events(&self) -> Vec<crate::protocol::contract::Event> {
        vec![]
    }
}

fn policy(dir: &Path) -> PathBuf {
    let path = dir.join("policy.yaml");
    fs::write(
        &path,
        r#"version: 1
language: python
files: [actions.py]
ignore_globs: ['**/ignored.log']
select: {max_active_candidates: 4}
rebalance: false
rules:
  - name: test
    admit:
      include: [{kind: tool, name: bash}, {kind: model_inference}]
      function: admit
      action_io_scope: full
      history: {mode: transcript_tail, max_entries: 1}
    launch: eager
    predict:
      draft: {model: testing/fake}
    extent: {function: extent, max_steps: 4, action_io_scope: full}
    effect: effect
    match: matched
    dispose: discard
"#,
    )
    .unwrap();
    fs::write(dir.join("actions.py"), r#"import ascout_policy as ap

def admit(op, history, action_writes, policy_state, in_flight_inference):
    patch = {'seen': len(history), 'writes': list(action_writes.paths), 'gate': policy_state.get('gate')}
    if op.name == 'model':
        return ap.WithState({'admit': False, 'recheck_after_ms': 5 if in_flight_inference else 10}, patch)
    return ap.WithState({'admit': True, 'fork_trigger': {'statement_offset': 2}}, patch)

def extent(action_reads):
    return ap.WithState(ap.Extent.CONTINUE, {'reads': list(action_reads.paths)})

def effect(effect, policy_state):
    return ap.WithState(ap.Effect.allow(), {'gate': len(policy_state.get('reads', []))})

def matched():
    return ap.Match.incompatible()

def discard(candidates):
    return ap.Dispose({c.branch_id: ap.Discard() for c in candidates})
"#).unwrap();
    path
}

fn request(tree: &SpeculativeTree, branch: &str, id: &str, name: &str) -> BeforeActionRequest {
    BeforeActionRequest {
        task_id: tree.execution_id().into(),
        policy_digest: tree.local_policy_digest().map(str::to_owned),
        branch_id: branch.into(),
        action_id: id.into(),
        name: name.into(),
        action_kind: if name == "bash" {
            ActionKind::ToolExecution
        } else {
            ActionKind::ModelInference
        },
        arguments: json!({"command":SECRET}),
        checkpoint: None,
        workspace: None,
        collect_yield: false,
        admit: true,
        timestamp_ms: 100,
    }
}

#[test]
fn effect_receives_workspace() {
    use crate::control_plane::gateway::agent::protocol::AgentCommand;
    use std::time::Duration;

    let dir = tempfile::tempdir().unwrap();
    let path = policy(dir.path());
    fs::write(
        dir.path().join("actions.py"),
        r#"import ascout_policy as ap

def admit():
    return False

def extent():
    return ap.Extent.CONTINUE

def effect(effect, workspace):
    if effect.arguments['path'] == workspace + '/example.py':
        return ap.Effect.allow()
    return ap.Effect.deny('wrong workspace')

def matched():
    return ap.Match.incompatible()

def discard():
    return ap.Dispose({})
"#,
    )
    .unwrap();
    let engine = PolicyEngine::new("/usr/bin/python3".into(), Duration::from_secs(2)).unwrap();
    let policy = engine.compile(&path).unwrap();
    let mut tree = SpeculativeTree::with_workspace("agent", dir.path()).unwrap();
    tree.create_authority("root", "prompt").unwrap();
    tree.bind_local_policy(policy.digest(), policy.launch_modes());
    let chance = tree
        .admit_chance("root", "earlier", "model", Some("test".into()), json!({}), None, Some(10))
        .unwrap();
    let AgentCommand::StartCandidate { branch_id, .. } = tree
        .create_candidate(&chance, Some("test".into()), &json!({"payload":{"kind":"model_output"}}))
        .unwrap()
    else {
        panic!("expected a candidate")
    };
    tree.handle_message(AgentMessage::BranchStarted { branch_id: branch_id.clone() }).unwrap();
    let mut req = request(&tree, &branch_id, "effect-workspace", "bash");
    req.admit = false;
    req.arguments = json!({"path": dir.path().join("workspace/example.py")});
    let (id, work) = tree.before_action(req).unwrap().operations.pop().unwrap();
    let mut capabilities = RuntimeCapabilities::default();
    capabilities.effect_protection.fs_cow = true;
    let input = SpeculationCoordinator::prepare(&tree, &policy, &capabilities, &work, 200).unwrap();
    let result = SpeculationCoordinator::default().perform(&policy, &engine, &NoRuntime, input);
    let actions = tree.complete_work(id, result).unwrap();
    let [AgentCommand::ResolvePending { outcome: Some(outcome), .. }] = actions.commands.as_slice() else {
        panic!("expected an action reply")
    };
    assert_eq!(outcome["phase"], "execute", "{outcome}");
}

#[test]
fn before_action_admit_failure_releases_authority_but_gate_failures_deny() {
    use crate::control_plane::gateway::agent::protocol::AgentCommand;
    use std::time::Duration;

    let dir = tempfile::tempdir().unwrap();
    let path = policy(dir.path());
    fs::write(dir.path().join("actions.py"), r#"import time
import ascout_policy as ap

def admit(op):
    if op.name == 'timeout':
        time.sleep(30)
    raise RuntimeError('admit failed')

def extent(progress):
    if progress.phase == 'model_inference':
        raise RuntimeError('extent failed')
    return ap.Extent.CONTINUE

def effect():
    raise RuntimeError('effect failed')

def matched():
    return ap.Match.incompatible()

def discard(candidates):
    return ap.Dispose({c.branch_id: ap.Discard() for c in candidates})
"#).unwrap();
    let engine = PolicyEngine::new("/usr/bin/python3".into(), Duration::from_secs(2)).unwrap();
    let policy = engine.compile(&path).unwrap();
    let mut tree = SpeculativeTree::new("agent".into());
    tree.create_authority("root", "prompt").unwrap();
    tree.bind_local_policy(policy.digest(), policy.launch_modes());
    let chance = tree.admit_chance("root", "earlier", "model", Some("test".into()), json!({}), None, Some(10)).unwrap();
    let AgentCommand::StartCandidate { branch_id, .. } = tree
        .create_candidate(&chance, Some("test".into()), &json!({"payload":{"kind":"model_output"}}))
        .unwrap()
    else {
        panic!()
    };
    for branch in ["root", &branch_id] {
        tree.handle_message(AgentMessage::BranchStarted { branch_id: branch.into() }).unwrap();
    }
    let mut capabilities = RuntimeCapabilities::default();
    capabilities.effect_protection.fs_cow = true;
    for (branch, name, boundary, reason, phase) in [
        ("root", "model", ActionDecision::Admit, "admit failed", "execute"),
        (branch_id.as_str(), "model", ActionDecision::Extent, "extent failed", "deny"),
        (branch_id.as_str(), "bash", ActionDecision::Effect, "effect failed", "deny"),
        ("root", "timeout", ActionDecision::Admit, "Policy deadline exceeded", "execute"),
    ] {
        let req = request(&tree, branch, name, name);
        let (id, work) = tree.before_action(req).unwrap().operations.pop().unwrap();
        let mut coordinator = SpeculationCoordinator::default();
        *coordinator.settlement_trace.get_mut() = Some(SettlementTrace::default());
        let input = SpeculationCoordinator::prepare(&tree, &policy, &capabilities, &work, 200).unwrap();
        let result = coordinator.perform(&policy, &engine, &NoRuntime, input);
        let actions = tree.complete_work(id, result).unwrap();
        let trace = coordinator.settlement_trace.take().unwrap();
        let recorded = trace.actions.last().unwrap();
        assert_eq!(recorded.decision.name(), boundary.name());
        let (stage, value) = recorded.answers.last().unwrap();
        assert_eq!(stage, "error");
        let error = value.as_str().unwrap();
        assert!(error.contains(reason), "{error}");
        assert!(actions.records.iter().any(|r| r["message"] == "policy_error" && r["reason"] == error));
        let [AgentCommand::ResolvePending { outcome: Some(outcome), .. }] = actions.commands.as_slice() else {
            panic!("expected action reply for {name}")
        };
        assert_eq!(outcome["phase"], phase, "{error}");
        if phase == "execute" {
            assert_eq!(outcome["speculation_skipped"], true);
            assert!(actions.operations.is_empty());
        }
    }
}

#[test]
fn effective_action_boundaries_reproject_raw_history_paths_and_policy_state() {
    use crate::control_plane::gateway::agent::protocol::{ActionStatus, AgentCommand};
    let dir = tempfile::tempdir().unwrap();
    let path = policy(dir.path());
    let engine = PolicyEngine::offline();
    let original = engine.compile(&path).unwrap();
    let mut tree = SpeculativeTree::new("agent".into());
    tree.set_execution_id("private-task".into()).unwrap();
    tree.create_authority("private-root", "prompt").unwrap();
    tree.bind_local_policy(original.digest(), original.launch_modes());
    tree.bind_filesystem_mounts();
    tree.metrics = vec![PolicyMetric::ActionWrites, PolicyMetric::ActionReads];
    tree.handle_message(AgentMessage::BranchStarted {
        branch_id: "private-root".into(),
    })
    .unwrap();
    let chance = tree
        .admit_chance(
            "private-root",
            "earlier",
            "model",
            Some("test".into()),
            json!({}),
            None,
            Some(10),
        )
        .unwrap();
    let AgentCommand::StartCandidate { branch_id, .. } = tree
        .create_candidate(&chance, Some("test".into()), &json!({"payload":{"kind":"model_output"}}))
        .unwrap()
    else {
        panic!()
    };
    tree.handle_message(AgentMessage::BranchStarted {
        branch_id: branch_id.clone(),
    })
    .unwrap();
    for time in 1..=3 {
        tree.handle_message(AgentMessage::Transcript {
            branch_id: branch_id.clone(),
            session_entry_id: None,
            entry: json!({"role":"user","timestamp":time,"content":SECRET}),
        })
        .unwrap();
    }
    tree.handle_message(AgentMessage::ActionStarted {
        task_id: "private-task".into(),
        branch_id: branch_id.clone(),
        action_id: "observed".into(),
        action_kind: ActionKind::ToolExecution,
        timestamp_ms: 10,
        name: "bash".into(),
        arguments: json!({"command":SECRET}),
        parent_action_id: None,
        checkpoint: None,
    })
    .unwrap();
    tree.handle_message(AgentMessage::ActionFinished {
        task_id: "private-task".into(),
        branch_id: branch_id.clone(),
        action_id: "observed".into(),
        action_kind: ActionKind::ToolExecution,
        status: ActionStatus::Succeeded,
        result: json!({"tool_name":"bash","content":SECRET}),
        evidence: Some(
            json!({"action_reads":{"paths":["/work/ignored.log"],"truncated":false},
            "action_writes":{"paths":["/work/ignored.log"],"truncated":false}}),
        ),
        timestamp_ms: 20,
    })
    .unwrap();
    let mut capabilities = RuntimeCapabilities::default();
    capabilities.effect_protection.fs_cow = true;
    let mut writer = EvidenceWriter::start(dir.path(), &original, true, |error| panic!("{error}"))
        .unwrap()
        .unwrap();
    let mut process = |tree: &mut SpeculativeTree, req: BeforeActionRequest, recheck: bool| {
        let operation = if recheck {
            ControlOperation::EvaluateMidInferenceAdmit(req, 1, false)
        } else {
            ControlOperation::EvaluateBeforeAction(req)
        };
        let mut actions = ControlActions::default();
        tree.schedule(operation, &mut actions);
        let (id, operation) = actions.operations.pop().unwrap();
        let capture = writer
            .capture(tree, &operation, &capabilities, id, 200)
            .unwrap();
        let mut coordinator = SpeculationCoordinator::default();
        *coordinator.settlement_trace.get_mut() = Some(SettlementTrace::default());
        let prepared =
            SpeculationCoordinator::prepare(tree, &original, &capabilities, &operation, 200)
                .unwrap();
        let result = coordinator.perform(&original, &engine, &NoRuntime, prepared);
        let actions = tree.complete_work(id, result).unwrap();
        writer.record_applied(
            capture,
            coordinator.settlement_trace.take().unwrap(),
            tree,
            &actions,
        );
    };
    let req = request(&tree, &branch_id, "private-action", "bash");
    process(&mut tree, req, false);
    tree.handle_message(AgentMessage::ActionStarted {
        task_id: "private-task".into(),
        branch_id: "private-root".into(),
        action_id: "in-flight".into(),
        action_kind: ActionKind::ModelInference,
        timestamp_ms: 50,
        name: "model".into(),
        arguments: json!({}),
        parent_action_id: None,
        checkpoint: None,
    })
    .unwrap();
    let req = request(&tree, "private-root", "in-flight", "model");
    process(&mut tree, req, true);
    let req = request(&tree, "private-root", "already-finished", "model");
    process(&mut tree, req, true);
    tree.branches
        .get_mut(&branch_id)
        .unwrap()
        .progress
        .steps_completed = 5;
    let req = request(&tree, &branch_id, "hard-stop", "bash");
    process(&mut tree, req, false);
    assert_eq!(
        tree.branches[&branch_id].status,
        BranchStatus::Blocked(BlockedReason::ExtentReached)
    );
    drop(writer);

    let report = calibrate(dir.path()).unwrap();
    assert_eq!(report["calibrated_count"], 5, "{report:#}");
    assert_eq!(report["diagnostic_count"], 0, "{report:#}");
    let admit = calibrate_decisions(dir.path(), DecisionFilter::Admit).unwrap();
    assert_eq!(admit["calibrated_count"], 2, "{admit:#}");
    let text = fs::read_to_string(&path).unwrap();
    fs::write(
        &path,
        text.replace("'**/ignored.log'", "'**/not-present'")
            .replace("max_entries: 1", "max_entries: 8"),
    )
    .unwrap();
    let python = dir.path().join("actions.py");
    let source = fs::read_to_string(&python).unwrap();
    fs::write(
        &python,
        source.replace("'statement_offset': 2", "'statement_offset': 3"),
    )
    .unwrap();
    let report =
        compare_decisions(dir.path(), &path, None, None, DecisionFilter::All, false).unwrap();
    assert_eq!(report["calibrated_count"], 5, "{report:#}");
    let row = |decision| {
        report["calibrated"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["decision"] == decision)
            .unwrap()
    };
    let admit = row("admit");
    let extent = row("extent");
    assert_eq!(
        admit["first_difference"]["stage"], "policy_state_patch",
        "{admit:#}"
    );
    assert!(
        admit["candidate"].to_string().contains("/work/ignored.log"),
        "{admit:#}"
    );
    assert!(
        admit["candidate"].to_string().contains("\"seen\":4"),
        "{admit:#}"
    );
    assert_eq!(
        extent["first_difference"]["stage"], "policy_state_patch",
        "{extent:#}"
    );
    let effect = row("effect");
    assert!(effect["first_difference"].is_null(), "{effect:#}"); // Earlier patches are held at their original boundary values.
    fs::write(
        &path,
        text.replace(
            "    effect: effect",
            "    effect: {tools: {bash: deny}, default: allow}",
        ),
    )
    .unwrap();
    let effect =
        compare_decisions(dir.path(), &path, None, None, DecisionFilter::Effect, false).unwrap();
    assert_eq!(
        effect["calibrated"][0]["first_difference"]["stage"],
        "policy_state_patch"
    );
    fs::write(&path, &text).unwrap();
    let report =
        compare_decisions(dir.path(), &path, None, None, DecisionFilter::Admit, false).unwrap();
    assert!(
        report["calibrated"].as_array().unwrap().iter().any(|row| {
            row["baseline"]
                .as_array()
                .unwrap()
                .iter()
                .any(|stage| stage[0] == "outcome" && stage[1]["Defer"]["recheck_after_ms"] == 5)
        }),
        "{report:#}"
    );
    let difference = &report["calibrated"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| !row["first_difference"].is_null())
        .unwrap()["first_difference"];
    assert_eq!(difference["stage"], "python");
    assert_eq!(
        difference["actual"][1]["fork_trigger"]["statement_offset"],
        3
    );
    fs::write(&path, text.replace("name: bash", "name: something_else")).unwrap();
    let report =
        compare_decisions(dir.path(), &path, None, None, DecisionFilter::Admit, false).unwrap();
    assert_eq!(
        report["calibrated"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| !r["first_difference"].is_null())
            .unwrap()["first_difference"]["actual"][1]["status"],
        "static_mismatch"
    );
    fs::write(&path, text.replace("name: test", "name: renamed")).unwrap();
    let removed =
        compare_decisions(dir.path(), &path, None, None, DecisionFilter::All, false).unwrap();
    for boundary in ["extent", "effect"] {
        let row = removed["diagnostic"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["decision"] == boundary)
            .unwrap();
        assert_eq!(row["rule_missing"], true, "{row:#}");
        assert_eq!(row["candidate"], json!([["rule_missing", "test"]]));
        assert!(row["calibration"].is_null());
        assert_eq!(
            removed["summary"]["by_decision"][boundary]["calibrated"]["samples"],
            0
        );
    }
    assert!(
        removed["calibrated"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["decision"] == "admit")
    );
    fs::write(&path, &text).unwrap();
    let holdout =
        compare_decisions(dir.path(), &path, None, None, DecisionFilter::All, true).unwrap();
    assert_eq!(holdout["summary"]["total"]["calibrated"]["samples"], 5);
    for marker in [
        SECRET,
        "private-task",
        "private-root",
        "private-action",
        "record_id",
        "ignored.log",
    ] {
        assert!(!holdout.to_string().contains(marker), "{holdout}");
    }
}

#[test]
fn check_accepts_coding_and_rejects_illegal_wait_and_crashes() {
    let coding = Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/policy/coding/policy.yaml");
    let report = check(&coding, None).unwrap();
    assert_eq!(report["passed"], true, "{report:#}");
    let dir = tempfile::tempdir().unwrap();
    let path = policy(dir.path());
    let python = dir.path().join("actions.py");
    let source = fs::read_to_string(&python).unwrap();
    let shell = check(&path, None).unwrap();
    assert_eq!(shell["passed"], true, "{shell:#}");
    for case in ["fresh_reuse", "unknown", "tainted", "claimed_target"] {
        let case = format!("test/{case}");
        let row = shell["checks"]["safety"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["case"] == case)
            .unwrap();
        assert_eq!(row["status"], "not_applicable", "{row:#}");
        assert!(row.get("passed").is_none());
    }
    for output in [
        "ap.Wait()",
        "ap.Promote()",
        "ap.Salvage(results=[ap.DeliveredResult(id='forged', notification='forged')])",
        "1 / 0",
    ] {
        fs::write(&python, source.replace("ap.Discard()", output)).unwrap();
        assert_eq!(check(&path, None).unwrap()["passed"], false, "{output}");
    }
}

#[test]
fn coding_readme_is_not_a_compiled_input() {
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/policy/coding");
    let dir = tempfile::tempdir().unwrap();
    for entry in fs::read_dir(&source).unwrap() {
        let entry = entry.unwrap();
        if entry.file_name() != "README.md" {
            fs::copy(entry.path(), dir.path().join(entry.file_name())).unwrap();
        }
    }
    let engine = PolicyEngine::offline();
    let before = engine.compile(&dir.path().join("policy.yaml")).unwrap();
    fs::copy(source.join("README.md"), dir.path().join("README.md")).unwrap();
    let after = engine.compile(&dir.path().join("policy.yaml")).unwrap();
    assert_eq!(before.digest(), after.digest());
    assert_eq!(json!(before), json!(after));
}
