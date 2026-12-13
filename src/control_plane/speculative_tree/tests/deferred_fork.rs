use super::super::*;
use super::support::tree;
use crate::control_plane::gateway::agent::protocol::BeforeActionRequest;
use crate::control_plane::policy::{Decision, contract::validate_decision_result};
use crate::protocol::contract::ForkTrigger;
use serde_json::json;

fn make_trigger() -> ForkTrigger {
    ForkTrigger {
        statement_offset: "sed -i 's/a/b/' app.py && ".len(),
    }
}

fn setup_authority_with_deferred_admit(
    action_id: &str,
    command: &str,
) -> (SpeculativeTree, ControlActions) {
    let mut t = tree();
    t.metrics = vec![
        crate::control_plane::policy::PolicyMetric::ActionWrites,
        crate::control_plane::policy::PolicyMetric::ActionReads,
    ];
    t.create_authority("auth", "").unwrap();
    t.handle_message(AgentMessage::BranchStarted {
        branch_id: "auth".into(),
    })
    .unwrap();
    t.bind_environment("auth", "env-auth".into()).unwrap();

    let req = BeforeActionRequest {
        task_id: t.execution_id().to_owned(),
        branch_id: "auth".into(),
        action_id: action_id.into(),
        action_kind: ActionKind::ToolExecution,
        name: "bash".into(),
        arguments: json!({"command": command}),
        checkpoint: Some(json!({"adapter": "dsh", "kind": "checkpoint", "opaqueId": "cp-1"})),
        workspace: Some("/memory".into()),
        policy_digest: None,
        collect_yield: false,
        admit: true,
        timestamp_ms: 1000,
    };
    let ba_actions = t.before_action(req).unwrap();
    let work_id = ba_actions
        .operations
        .iter()
        .find_map(|(id, op)| matches!(op, ControlOperation::EvaluateBeforeAction(_)).then_some(*id))
        .expect("EvaluateBeforeAction scheduled");
    let reply_actions = t
        .complete_work(
            work_id,
            Ok(ControlResult::BeforeAction(
                BeforeActionOutcome::AdmitDeferred {
                    rule_name: "verify".into(),
                    trigger: make_trigger(),
                },
            )),
        )
        .unwrap();
    (t, reply_actions)
}

#[test]
fn t2_raw_resolution_and_promote_allowed_when_post_writes_empty() {
    let (mut t, reply) =
        setup_authority_with_deferred_admit("act-1", "sed -i 's/a/b/' app.py && pytest -q");
    // Verify ResolvePending carries fork_trigger and speculation_skipped=true.
    let resolve = reply
        .commands
        .iter()
        .find_map(|c| match c {
            AgentCommand::ResolvePending { outcome, .. } => outcome.as_ref(),
            _ => None,
        })
        .expect("ResolvePending emitted");
    assert_eq!(resolve["phase"], "execute");
    assert_eq!(resolve["speculation_skipped"], true);
    assert_eq!(
        resolve["fork_trigger"]["statement_offset"],
        make_trigger().statement_offset
    );

    // ForkPointReached arrives while act-1 is in flight -> lease hit -> deferred chance created.
    let fp_actions = t
        .on_fork_point_reached("auth", "act-1", "env-snap-1".into())
        .unwrap();
    assert!(
        fp_actions.operations.is_empty(),
        "lease hit must not discard forked_env_id"
    );
    let chance_id = t.chances.keys().next().expect("deferred chance created").clone();
    assert!(t.chances[&chance_id].deferred_forked);
    assert_eq!(
        t.chances[&chance_id].deferred_fork_env_id.as_deref(),
        Some("env-snap-1")
    );
    assert_eq!(t.chances[&chance_id].authority, AuthorityState::Fetching);

    // Candidate starts from env-snap-1 (which contains W_pre = {/memory/app.py}) and reads /memory/app.py.
    let AgentCommand::StartCandidate { branch_id: cand, .. } =
        t.start_candidate(&chance_id, json!({"exit_code": 0})).unwrap()
    else {
        unreachable!();
    };
    t.bind_environment(&cand, "env-cand-1".into()).unwrap();
    t.handle_message(AgentMessage::BranchStarted {
        branch_id: cand.clone(),
    })
    .unwrap();

    // Authority finishes with W_pre={/memory/app.py}, W_post=∅, complete_post=true.
    let auth_ev = json!({
        "action_writes": {"paths": ["/memory/app.py"], "truncated": false},
        "action_writes_post_fork": {"paths": [], "truncated": false},
    });
    t.handle_message(AgentMessage::ActionFinished {
        task_id: t.execution_id().to_owned(),
        branch_id: "auth".into(),
        action_id: "act-1".into(),
        action_kind: ActionKind::ToolExecution,
        status: ActionStatus::Succeeded,
        result: json!({"exit_code": 0, "content": "1 passed"}),
        evidence: Some(auth_ev.clone()),
        timestamp_ms: 2000,
    })
    .unwrap();
    t.record_authority_outcome(&chance_id, json!({"exit_code": 0}), Some(auth_ev))
        .unwrap();

    // Verify Invariant 1 (RAW Resolution): authority suffix for deferred fork reports W_post=∅, not W_pre!
    let (w_post, complete_post) = t.deferred_fork_post_writes(&chance_id).unwrap();
    assert!(complete_post);
    assert!(w_post.is_empty());

    // Verify Invariant 2 (Promote Safety): validate_decision_result ACCEPTS Promote when complete_post && W_post == ∅.
    let dispose_data = json!({
        "parent_branch_id": "auth",
        "deferred_fork_post_writes": {"paths": [], "complete": true, "empty": true},
        "candidates": [{
            "branch_id": cand,
            "chance_id": chance_id,
            "match": {"verdict": "compatible"},
            "is_finished": false,
            "yielded": false,
            "candidate": {"full_acceptance_eligible": true, "model_output_eligible": true},
            "deferred_unsalvageable_actions": [],
            "deferred_model_output_safe": true,
        }],
        "context": {},
    });
    validate_decision_result(
        Decision::Dispose,
        &dispose_data,
        &json!({ cand.clone(): {"intent": "Promote"} }),
    )
    .expect("Promote must be allowed when complete_post && W_post is empty");
}

#[test]
fn t3_same_path_double_write_blocks_promote_yield_and_conflicting_salvage() {
    let (mut t, _) =
        setup_authority_with_deferred_admit("act-1", "sed -i 's/a/b/' app.py && pytest -q && echo x >> app.py");
    t.on_fork_point_reached("auth", "act-1", "env-snap-1".into())
        .unwrap();
    let chance_id = t.chances.keys().next().unwrap().clone();
    let AgentCommand::StartCandidate { branch_id: cand, .. } =
        t.start_candidate(&chance_id, json!({"exit_code": 0})).unwrap()
    else {
        unreachable!();
    };
    t.bind_environment(&cand, "env-cand-1".into()).unwrap();
    t.handle_message(AgentMessage::BranchStarted {
        branch_id: cand.clone(),
    })
    .unwrap();

    // Candidate performs two read-only tool actions: a_app reads /memory/app.py, a_other reads /memory/other.py.
    for (aid, path, ts) in [
        ("a_app", "/memory/app.py", 1500),
        ("a_other", "/memory/other.py", 1600),
    ] {
        t.handle_message(AgentMessage::ActionStarted {
            task_id: t.execution_id().to_owned(),
            branch_id: cand.clone(),
            action_id: aid.into(),
            action_kind: ActionKind::ToolExecution,
            name: "read".into(),
            arguments: json!({"path": path}),
            semantics: vec![ActionSemantic::Read],
            parent_action_id: None,
            checkpoint: None,
            timestamp_ms: ts - 10,
        })
        .unwrap();
        t.handle_message(AgentMessage::ActionFinished {
            task_id: t.execution_id().to_owned(),
            branch_id: cand.clone(),
            action_id: aid.into(),
            action_kind: ActionKind::ToolExecution,
            status: ActionStatus::Succeeded,
            result: json!({"content": "ok"}),
            evidence: Some(json!({"action_writes": {"paths": [], "truncated": false}, "action_reads": {"paths": [path], "truncated": false}})),
            timestamp_ms: ts,
        })
        .unwrap();
    }

    // Authority finishes with /memory/app.py in BOTH W_pre and W_post.
    let auth_ev = json!({
        "action_writes": {"paths": ["/memory/app.py"], "truncated": false},
        "action_writes_post_fork": {"paths": ["/memory/app.py"], "truncated": false},
    });
    t.record_authority_outcome(&chance_id, json!({"exit_code": 0}), Some(auth_ev))
        .unwrap();

    let (w_post, complete_post) = t.deferred_fork_post_writes(&chance_id).unwrap();
    assert!(complete_post);
    assert!(w_post.contains("/memory/app.py"));

    let (unsalvageable, model_safe) = t.branches[&cand].progress.deferred_reuse(&w_post, complete_post);
    assert!(unsalvageable.contains("a_app"), "read on W_post path must be unsalvageable");
    assert!(!unsalvageable.contains("a_other"), "read on disjoint path must be salvageable");
    assert!(!model_safe, "model output reading W_post must be blocked");

    let dispose_data = json!({
        "parent_branch_id": "auth",
        "deferred_fork_post_writes": {"paths": ["/memory/app.py"], "complete": true, "empty": false},
        "candidates": [{
            "branch_id": cand,
            "chance_id": chance_id,
            "match": {
                "verdict": "compatible",
                "salvageable_results": [
                    {"id": "a_app", "files": [], "notification": "read"},
                    {"id": "a_other", "files": [], "notification": "clean read"},
                ],
            },
            "is_finished": false,
            "yielded": false,
            "candidate": {"full_acceptance_eligible": false, "model_output_eligible": false},
            "deferred_unsalvageable_actions": unsalvageable,
            "deferred_model_output_safe": model_safe,
        }],
        "context": {},
    });
    // Promote MUST be rejected.
    assert!(
        validate_decision_result(Decision::Dispose, &dispose_data, &json!({ &cand: {"intent": "Promote"} })).is_err()
    );
    // Yield MUST be rejected (prevents stale workspace from being promoted later).
    assert!(
        validate_decision_result(Decision::Dispose, &dispose_data, &json!({ &cand: {"intent": "Yield", "results": []} })).is_err()
    );
    // Salvage of conflicting read a_app MUST be rejected.
    assert!(
        validate_decision_result(
            Decision::Dispose,
            &dispose_data,
            &json!({ &cand: {"intent": "Salvage", "results": [{"id": "a_app", "files": [], "notification": "read"}]} })
        ).is_err()
    );
    // Salvage of model_output MUST be rejected.
    assert!(
        validate_decision_result(
            Decision::Dispose,
            &dispose_data,
            &json!({ &cand: {"intent": "Salvage", "results": [], "model_output": {"kind": "text", "text": "done"}} })
        ).is_err()
    );
    // Salvage of disjoint read-only a_other MUST be accepted.
    validate_decision_result(
        Decision::Dispose,
        &dispose_data,
        &json!({ &cand: {"intent": "Salvage", "results": [{"id": "a_other", "files": [], "notification": "clean read"}]} }),
    )
    .expect("disjoint read-only tool salvage must be allowed");
}

#[test]
fn t5_late_and_duplicate_fork_point_reached_zero_leak_discard() {
    // T5a: ActionFinished arrives BEFORE ForkPointReached -> lease miss -> synchronous DiscardDeferredFork.
    let (mut t, _) = setup_authority_with_deferred_admit("act-late", "false && pytest");
    t.handle_message(AgentMessage::ActionFinished {
        task_id: t.execution_id().to_owned(),
        branch_id: "auth".into(),
        action_id: "act-late".into(),
        action_kind: ActionKind::ToolExecution,
        status: ActionStatus::Failed,
        result: json!({"exit_code": 1}),
        evidence: None,
        timestamp_ms: 1500,
    })
    .unwrap();
    let late = t
        .on_fork_point_reached("auth", "act-late", "env-late-orphan".into())
        .unwrap();
    assert!(
        late.operations
            .iter()
            .any(|(_, op)| matches!(op, ControlOperation::DiscardDeferredFork(id) if id == "env-late-orphan")),
        "late ForkPointReached after ActionFinished must synchronously discard forked_env_id"
    );
    assert!(t.chances.is_empty());

    // T5b: Duplicate ForkPointReached -> first consumes lease, second discards.
    let (mut t2, _) = setup_authority_with_deferred_admit("act-dup", "pytest -q && pytest -q");
    let first = t2
        .on_fork_point_reached("auth", "act-dup", "env-first".into())
        .unwrap();
    assert!(first.operations.is_empty());
    let second = t2
        .on_fork_point_reached("auth", "act-dup", "env-second-dup".into())
        .unwrap();
    assert!(
        second.operations
            .iter()
            .any(|(_, op)| matches!(op, ControlOperation::DiscardDeferredFork(id) if id == "env-second-dup")),
        "duplicate ForkPointReached must synchronously discard second env"
    );

    // T5c: sweep_chances discards deferred_fork_env_id when chance becomes terminal.
    let chance_id = t2.chances.keys().next().unwrap().clone();
    t2.change_chance_stage(&chance_id, ChanceStage::Discarded(DiscardedReason::NotSelected), "done")
        .unwrap();
    let mut sweep_actions = ControlActions::default();
    t2.sweep_chances(&mut sweep_actions).unwrap();
    assert!(
        sweep_actions
            .operations
            .iter()
            .any(|(_, op)| matches!(op, ControlOperation::DiscardDeferredFork(id) if id == "env-first")),
        "sweep_chances must release deferred_fork_env_id once chance is terminal"
    );
}

#[test]
fn t6_candidate_self_write_self_read_salvage_boundary_and_yield_guard() {
    let (mut t, _) = setup_authority_with_deferred_admit("act-1", "pytest -q");
    t.on_fork_point_reached("auth", "act-1", "env-snap-1".into())
        .unwrap();
    let chance_id = t.chances.keys().next().unwrap().clone();
    let AgentCommand::StartCandidate { branch_id: cand, .. } =
        t.start_candidate(&chance_id, json!({"exit_code": 0})).unwrap()
    else {
        unreachable!();
    };
    t.bind_environment(&cand, "env-cand-1".into()).unwrap();
    t.handle_message(AgentMessage::BranchStarted {
        branch_id: cand.clone(),
    })
    .unwrap();

    // a1: read /memory/clean.py (safe)
    // a2: write /memory/scratch.py (not read-only -> unsalvageable)
    // a3: read /memory/scratch.py (reads own uncommitted write W_{c,<3} -> unsalvageable!)
    // a4: read /memory/unrelated.py (read-only, disjoint from W_post and W_{c,<4} -> safe!)
    let steps = [
        ("a1", "read", vec![ActionSemantic::Read], json!({"action_writes": {"paths": [], "truncated": false}, "action_reads": {"paths": ["/memory/clean.py"], "truncated": false}}), 1100),
        ("a2", "write", vec![ActionSemantic::Write], json!({"action_writes": {"paths": ["/memory/scratch.py"], "truncated": false}}), 1200),
        ("a3", "read", vec![ActionSemantic::Read], json!({"action_writes": {"paths": [], "truncated": false}, "action_reads": {"paths": ["/memory/scratch.py"], "truncated": false}}), 1300),
        ("a4", "read", vec![ActionSemantic::Read], json!({"action_writes": {"paths": [], "truncated": false}, "action_reads": {"paths": ["/memory/unrelated.py"], "truncated": false}}), 1400),
    ];
    for (aid, name, sem, ev, ts) in steps {
        t.handle_message(AgentMessage::ActionStarted {
            task_id: t.execution_id().to_owned(),
            branch_id: cand.clone(),
            action_id: aid.into(),
            action_kind: ActionKind::ToolExecution,
            name: name.into(),
            arguments: json!({}),
            semantics: sem,
            parent_action_id: None,
            checkpoint: None,
            timestamp_ms: ts - 10,
        })
        .unwrap();
        t.handle_message(AgentMessage::ActionFinished {
            task_id: t.execution_id().to_owned(),
            branch_id: cand.clone(),
            action_id: aid.into(),
            action_kind: ActionKind::ToolExecution,
            status: ActionStatus::Succeeded,
            result: json!({"content": "ok"}),
            evidence: Some(ev),
            timestamp_ms: ts,
        })
        .unwrap();
    }

    let w_post: BTreeSet<String> = ["/memory/post.log".to_owned()].into_iter().collect();
    let (unsalvageable, model_safe) = t.branches[&cand].progress.deferred_reuse(&w_post, true);

    assert!(!unsalvageable.contains("a1"), "a1 clean read before own write must be salvageable");
    assert!(unsalvageable.contains("a2"), "a2 write action must not be salvageable");
    assert!(unsalvageable.contains("a3"), "a3 reading own uncommitted write W_{{c,<3}} must not be salvageable");
    assert!(!unsalvageable.contains("a4"), "a4 disjoint read-only action must be salvageable");
    assert!(!model_safe, "candidate with own writes must not salvage model output");

    let dispose_data = json!({
        "parent_branch_id": "auth",
        "deferred_fork_post_writes": {"paths": ["/memory/post.log"], "complete": true, "empty": false},
        "candidates": [{
            "branch_id": cand,
            "chance_id": chance_id,
            "match": {
                "verdict": "incompatible",
                "salvageable_results": [
                    {"id": "a1", "files": [], "notification": "clean1"},
                    {"id": "a2", "files": [], "notification": "w"},
                    {"id": "a3", "files": [], "notification": "self-read"},
                    {"id": "a4", "files": [], "notification": "clean4"},
                ],
            },
            "is_finished": false,
            "yielded": false,
            "candidate": {"full_acceptance_eligible": false, "model_output_eligible": false},
            "deferred_unsalvageable_actions": unsalvageable,
            "deferred_model_output_safe": model_safe,
        }],
        "context": {},
    });
    assert!(validate_decision_result(Decision::Dispose, &dispose_data, &json!({ &cand: {"intent": "Yield", "results": []} })).is_err());
    assert!(validate_decision_result(Decision::Dispose, &dispose_data, &json!({ &cand: {"intent": "Salvage", "results": [{"id": "a2", "files": [], "notification": "w"}]} })).is_err());
    assert!(validate_decision_result(Decision::Dispose, &dispose_data, &json!({ &cand: {"intent": "Salvage", "results": [{"id": "a3", "files": [], "notification": "self-read"}]} })).is_err());
    assert!(validate_decision_result(Decision::Dispose, &dispose_data, &json!({ &cand: {"intent": "Salvage", "results": [], "model_output": {"kind": "text", "text": "x"}} })).is_err());
    validate_decision_result(
        Decision::Dispose,
        &dispose_data,
        &json!({ &cand: {"intent": "Salvage", "results": [
            {"id": "a1", "files": [], "notification": "clean1"},
            {"id": "a4", "files": [], "notification": "clean4"},
        ]} }),
    )
    .expect("disjoint read-only tools a1 and a4 must be salvageable");
}

#[test]
fn t8_incomplete_post_writes_fail_closed_blocks_promote_yield_and_salvage() {
    let (mut t, _) = setup_authority_with_deferred_admit("act-1", "pytest -q");
    t.on_fork_point_reached("auth", "act-1", "env-snap-1".into())
        .unwrap();
    let chance_id = t.chances.keys().next().unwrap().clone();

    // Case 1: action_writes_post_fork missing -> fail-closed complete_post=false.
    t.record_authority_outcome(&chance_id, json!({"exit_code": 0}), Some(json!({})))
        .unwrap();
    let (_, complete_missing) = t.deferred_fork_post_writes(&chance_id).unwrap();
    assert!(!complete_missing, "missing action_writes_post_fork must fail-closed");

    // Case 2: action_writes_post_fork truncated=true -> fail-closed complete_post=false.
    t.record_authority_outcome(
        &chance_id,
        json!({"exit_code": 0}),
        Some(json!({"action_writes_post_fork": {"paths": [], "truncated": true}})),
    )
    .unwrap();
    let (_, complete_trunc) = t.deferred_fork_post_writes(&chance_id).unwrap();
    assert!(!complete_trunc, "truncated action_writes_post_fork must fail-closed");

    let dispose_data = json!({
        "parent_branch_id": "auth",
        "deferred_fork_post_writes": {"paths": [], "complete": false, "empty": true},
        "candidates": [{
            "branch_id": "cand-1",
            "chance_id": chance_id,
            "match": {
                "verdict": "compatible",
                "salvageable_results": [{"id": "a1", "files": [], "notification": "x"}],
            },
            "is_finished": false,
            "yielded": false,
            "candidate": {"full_acceptance_eligible": false, "model_output_eligible": false},
            "deferred_unsalvageable_actions": ["a1"],
            "deferred_model_output_safe": false,
        }],
        "context": {},
    });
    assert!(validate_decision_result(Decision::Dispose, &dispose_data, &json!({ "cand-1": {"intent": "Promote"} })).is_err());
    assert!(validate_decision_result(Decision::Dispose, &dispose_data, &json!({ "cand-1": {"intent": "Yield", "results": []} })).is_err());
    assert!(validate_decision_result(Decision::Dispose, &dispose_data, &json!({ "cand-1": {"intent": "Salvage", "results": [{"id": "a1", "files": [], "notification": "x"}]} })).is_err());
    assert!(validate_decision_result(Decision::Dispose, &dispose_data, &json!({ "cand-1": {"intent": "Salvage", "results": [], "model_output": {"kind": "text", "text": "x"}} })).is_err());
    validate_decision_result(Decision::Dispose, &dispose_data, &json!({ "cand-1": {"intent": "Discard"} }))
        .expect("Discard must remain allowed when complete_post=false");
}

#[test]
fn t4_multi_segment_failure_settles_on_full_o_auth_zero_false_accept() {
    let (mut t, _) =
        setup_authority_with_deferred_admit("act-t4", "pytest smoke && pytest full");
    t.on_fork_point_reached("auth", "act-t4", "env-snap-t4".into())
        .unwrap();
    let chance_id = t.chances.keys().next().unwrap().clone();
    let AgentCommand::StartCandidate { branch_id: cand, .. } =
        t.start_candidate(&chance_id, json!({"exit_code": 0})).unwrap()
    else {
        unreachable!();
    };
    t.bind_environment(&cand, "env-cand-t4".into()).unwrap();
    t.handle_message(AgentMessage::BranchStarted {
        branch_id: cand.clone(),
    })
    .unwrap();

    // First segment (pytest smoke) passed, but second segment (pytest full) failed:
    // full authoritative outcome o_auth has exit_code=1.
    let auth_ev = json!({
        "action_writes": {"paths": [], "truncated": false},
        "action_writes_post_fork": {"paths": [], "truncated": false},
    });
    let full_o_auth = json!({"exit_code": 1, "content": "smoke passed\nfull FAILED"});
    t.handle_message(AgentMessage::ActionFinished {
        task_id: t.execution_id().to_owned(),
        branch_id: "auth".into(),
        action_id: "act-t4".into(),
        action_kind: ActionKind::ToolExecution,
        status: ActionStatus::Failed,
        result: full_o_auth.clone(),
        evidence: Some(auth_ev.clone()),
        timestamp_ms: 2500,
    })
    .unwrap();
    t.record_authority_outcome(&chance_id, full_o_auth.clone(), Some(auth_ev))
        .unwrap();

    // Authority outcome stored on the chance must be the full compound o_auth (exit_code=1).
    assert_eq!(t.chances[&chance_id].authority, AuthorityState::Arrived);
    let stored = t.chances[&chance_id]
        .authority_outcome
        .as_ref()
        .expect("authority_outcome must be recorded");
    assert_eq!(stored["exit_code"], 1);

    // Even though W_post is empty, candidate premise (exit_code=0) is rejected against o_auth (exit_code=1),
    // so Promote MUST be rejected (zero false accepts) and Discard accepted.
    let dispose_data = json!({
        "parent_branch_id": "auth",
        "deferred_fork_post_writes": {"paths": [], "complete": true, "empty": true},
        "candidates": [{
            "branch_id": cand,
            "chance_id": chance_id,
            "match": {"verdict": "incompatible"},
            "is_finished": true,
            "yielded": false,
            "candidate": {"full_acceptance_eligible": true, "model_output_eligible": true},
            "deferred_unsalvageable_actions": [],
            "deferred_model_output_safe": true,
        }],
        "context": {},
    });
    assert!(
        validate_decision_result(
            Decision::Dispose,
            &dispose_data,
            &json!({ &cand: {"intent": "Promote"} }),
        )
        .is_err(),
        "rejected candidate on multi-segment failure must never be promoted"
    );
    validate_decision_result(
        Decision::Dispose,
        &dispose_data,
        &json!({ &cand: {"intent": "Discard"} }),
    )
    .expect("Discard must be allowed for rejected candidate");
}
