use super::super::*;
use super::support::*;
use crate::protocol::contract::RuntimeCapabilities;
use serde_json::json;

fn admit(tree: &mut SpeculativeTree, operation: &str, kind: ActionKind) {
    tree.speculative_admission(AgentMessage::SpeculativeAdmissionRequest {
        task_id: "task-1".into(),
        policy_digest: Some("test-policy".into()), rule_name: Some("default".into()),
        branch_id: "authority".into(),
        action_id: operation.into(),
        action_kind: kind,
        name: "test".into(),
        arguments: json!({}),
        checkpoint: None,
        parent_action_id: None,
        timestamp_ms: 1,
    })
    .unwrap();
}

fn selection_tree() -> SpeculativeTree {
    let mut tree = tree();
    tree.execution_id = "task-1".into();
    tree.bind_local_policy("test-policy", [("default".into(), Default::default())].into());
    tree.create_authority("authority", "").unwrap();
    tree.handle_message(AgentMessage::BranchStarted {
        branch_id: "authority".into(),
    })
    .unwrap();
    tree
}

#[test]
fn independent_launch_releases_authority_once_when_predict_produces_no_candidate() {
    for kind in [ActionKind::ToolExecution, ActionKind::ModelInference] {
        for authority_first in [false, true] {
            for predict_failed in [false, true] {
                let mut tree = selection_tree();
                let capabilities = RuntimeCapabilities::default();
                admit(&mut tree, "op", kind);
                let (select, _) = tree.progress(&capabilities).unwrap().operations.into_iter()
                    .find(|(_, work)| matches!(work, ControlOperation::Select(_))).unwrap();
                let (predict, _) = tree.complete_work(select, Ok(ControlResult::Selected(vec!["chance-1".into()])))
                    .unwrap().operations.into_iter()
                    .find(|(_, work)| matches!(work, ControlOperation::Predict(_))).unwrap();
                let is_launch = |(_, work): &(u64, ControlOperation)| matches!(work, ControlOperation::Launch(_));
                assert!(!tree.progress(&capabilities).unwrap().operations.iter().any(is_launch));
                tree.local_policy_rules.insert("default".into(), Launch::Custom(true));
                let (launch, _) = tree.progress(&capabilities).unwrap().operations
                    .into_iter().find(is_launch).unwrap();
                assert!(!tree.progress(&capabilities).unwrap().operations.iter().any(is_launch));
                let launch = tree.complete_work(launch, Ok(ControlResult::Launch(true))).unwrap();
                let mut commands = launch.commands;
                for (id, work) in launch.operations {
                    assert!(matches!(work, ControlOperation::Mark(_)));
                    commands.extend(tree.complete_work(id, Ok(ControlResult::Mark(None))).unwrap().commands);
                }
                assert_eq!(tree.chances["chance-1"].authority, AuthorityState::Fetching);
                tree.handle_message(AgentMessage::ActionStarted {
                    task_id: "task-1".into(), branch_id: "authority".into(), action_id: "op".into(),
                    action_kind: kind, name: "test".into(), arguments: json!({}),
                    parent_action_id: None, checkpoint: None, timestamp_ms: 2,
                }).unwrap();
                let finish = |tree: &mut SpeculativeTree| tree.handle_message(AgentMessage::ActionFinished {
                    task_id: "task-1".into(), branch_id: "authority".into(), action_id: "op".into(),
                    action_kind: kind, status: ActionStatus::Succeeded, result: json!({"tool_calls": []}),
                    evidence: None, timestamp_ms: 3,
                }).unwrap();
                if authority_first {
                    commands.extend(finish(&mut tree));
                    commands.extend(tree.progress(&capabilities).unwrap().commands);
                }
                let prediction = if predict_failed { Err("predict failed".into()) }
                    else { Ok(ControlResult::Abstain(None)) };
                commands.extend(tree.complete_work(predict, prediction).unwrap().commands);
                if !authority_first {
                    commands.extend(finish(&mut tree));
                }
                assert_eq!(tree.chances["chance-1"].authority, AuthorityState::Arrived);
                for _ in 0..2 {
                    commands.extend(tree.progress(&capabilities).unwrap().commands);
                }
                let phases: Vec<_> = commands.iter().filter_map(|command| match command {
                    AgentCommand::ResolvePending { operation_id, outcome: Some(value), .. }
                        if operation_id == "op" => Some(value.clone()),
                    _ => None,
                }).collect();
                assert_eq!(phases, [json!({"phase":"execute"}), json!({"phase":"continue"})],
                    "{kind:?}, authority_first={authority_first}, predict_failed={predict_failed}");
            }
        }
    }
}

#[test]
fn builtin_launch_never_schedules_python_and_falls_back_only_when_allowed() {
    for mode in [LaunchMode::Eager, LaunchMode::Lazy, LaunchMode::Absent] {
        let mut tree = selection_tree();
        tree.local_policy_rules.insert("default".into(), Launch::Builtin(mode));
        let caps = RuntimeCapabilities::default();
        admit(&mut tree, "op", ActionKind::ModelInference);
        let (select, _) = tree.progress(&caps).unwrap().operations.into_iter()
            .find(|(_, work)| matches!(work, ControlOperation::Select(_))).unwrap();
        let mut started = tree.complete_work(select, Ok(ControlResult::Selected(vec!["chance-1".into()]))).unwrap();
        let (predict, _) = started.operations.iter()
            .find(|(_, work)| matches!(work, ControlOperation::Predict(_))).unwrap();
        let predict = *predict;
        let progress = tree.progress(&caps).unwrap();
        assert!(started.operations.iter().chain(&progress.operations)
            .all(|(_, work)| !matches!(work, ControlOperation::Launch(_))));
        started.commands.extend(progress.commands);
        let executes = |cmd: &&AgentCommand| matches!(cmd,
            AgentCommand::ResolvePending { outcome: Some(value), .. } if value["phase"] == "execute");
        assert_eq!(started.commands.iter().filter(executes).count(), usize::from(mode == LaunchMode::Eager));
        if mode != LaunchMode::Eager {
            assert_eq!(tree.chances["chance-1"].authority, AuthorityState::NotRequested);
        }
        let mut settled = tree.complete_work(predict, Ok(ControlResult::Abstain(None))).unwrap();
        if mode == LaunchMode::Absent {
            assert_eq!(tree.chances["chance-1"].authority, AuthorityState::NotRequested);
        }
        settled.commands.extend(tree.progress(&caps).unwrap().commands);
        assert_eq!(settled.commands.iter().filter(executes).count(), usize::from(mode == LaunchMode::Lazy));
        assert_eq!(settled.commands.iter().filter(|cmd| matches!(cmd, AgentCommand::Abort { .. })).count(),
            usize::from(mode == LaunchMode::Absent));
    }
}

#[test]
fn held_model_draft_is_validated_only_once_execution_stops() {
    for reason in [Some(BlockedReason::ExtentReached), Some(BlockedReason::EffectGate), None] {
        let mut tree = selection_tree();
        tree.local_policy_rules.insert("default".into(), Launch::Builtin(LaunchMode::Lazy));
        let caps = RuntimeCapabilities::default();
        admit(&mut tree, "model-op", ActionKind::ModelInference);
        let (select, _) = tree.progress(&caps).unwrap().operations.into_iter()
            .find(|(_, work)| matches!(work, ControlOperation::Select(_))).unwrap();
        let selected = tree.complete_work(select, Ok(ControlResult::Selected(vec!["chance-1".into()]))).unwrap();
        let (predict, _) = selected.operations.into_iter()
            .find(|(_, work)| matches!(work, ControlOperation::Predict(_))).unwrap();
        let predicted = tree.complete_work(predict, Ok(ControlResult::Predictions(vec![json!({"model":"fixture/fast"})]))).unwrap();
        let [AgentCommand::StartCandidate { branch_id: candidate, .. }] = predicted.commands.as_slice()
        else { panic!("expected one candidate") };
        tree.handle_message(AgentMessage::BranchStarted { branch_id: candidate.clone() }).unwrap();
        tree.handle_message(AgentMessage::ActionStarted {
            task_id: "task-1".into(), branch_id: candidate.clone(), action_id: "model-op".into(),
            action_kind: ActionKind::ModelInference, name: "model".into(), arguments: json!({}),
            parent_action_id: None, checkpoint: None, timestamp_ms: 1,
        }).unwrap();
        tree.handle_message(AgentMessage::ActionFinished {
            task_id: "task-1".into(), branch_id: candidate.clone(), action_id: "model-op".into(),
            action_kind: ActionKind::ModelInference, status: ActionStatus::Succeeded,
            result: json!({"tool_calls": []}), evidence: None, timestamp_ms: 2,
        }).unwrap();
        assert_eq!(tree.branches[candidate].status, BranchStatus::Finished);
        assert!(!tree.candidate_due(candidate));
        assert!(tree.progress(&caps).unwrap().operations.iter()
            .all(|(_, work)| !matches!(work, ControlOperation::Validate(_))));
        tree.handle_message(match reason {
            Some(reason) => AgentMessage::BranchSuspended { branch_id: candidate.clone(), reason, detail: None },
            None => AgentMessage::TurnCompleted { branch_id: candidate.clone() },
        }).unwrap();
        assert!(tree.progress(&caps).unwrap().operations.iter()
            .any(|(_, work)| matches!(work, ControlOperation::Validate(id) if id == candidate)));
    }
}

#[test]
fn authority_model_admission_waits_for_select_predict_and_candidate_setup() {
    let mut tree = selection_tree();
    let capabilities = RuntimeCapabilities::default();
    let is_release = |command: &AgentCommand| matches!(command,
        AgentCommand::ResolvePending { operation_id, outcome: Some(outcome), .. }
            if operation_id == "next-model" && outcome["phase"] == "execute");

    admit(&mut tree, "next-model", ActionKind::ModelInference);
    let scheduled = tree.progress(&capabilities).unwrap();
    let select = scheduled.operations.iter()
        .find(|(_, work)| matches!(work, ControlOperation::Select(_))).unwrap().0;

    let selected = tree.complete_work(select, Ok(ControlResult::Selected(vec!["chance-1".into()]))).unwrap();
    let predict = selected.operations.iter()
        .find(|(_, work)| matches!(work, ControlOperation::Predict(_))).unwrap().0;
    assert!(!selected.commands.iter().any(is_release));
    let predicted = tree.complete_work(predict, Ok(ControlResult::Predictions(vec![json!({"model":"fixture/fast"})]))).unwrap();
    let [AgentCommand::StartCandidate { branch_id: candidate, environment_id: None, .. }] = predicted.commands.as_slice() else { panic!("expected unbound candidate start") };
    assert_eq!(tree.branches[candidate].status, BranchStatus::Running);
    assert!(predicted.operations.is_empty());
    // Pi has yet to create its session or send any readiness receipt.
    assert!(tree.progress(&capabilities).unwrap().commands.is_empty());
}

#[test]
fn late_model_candidate_is_validated_after_authority_continues() {
    let mut tree = selection_tree();
    admit(&mut tree, "model-op", ActionKind::ModelInference);
    tree.change_chance_stage("chance-1", ChanceStage::Running, "selected").unwrap();
    let AgentCommand::StartCandidate { branch_id: candidate, .. } =
        tree.create_candidate("chance-1", &json!({"model":"fixture/fast"})).unwrap()
    else { unreachable!() };
    tree.handle_message(AgentMessage::BranchStarted { branch_id: candidate.clone() }).unwrap();
    tree.change_authority_state("chance-1", AuthorityState::Fetching).unwrap();
    tree.handle_message(AgentMessage::ActionStarted {
        task_id: "task-1".into(), branch_id: "authority".into(), action_id: "model-op".into(),
        action_kind: ActionKind::ModelInference, name: "model".into(), arguments: json!({}),
        parent_action_id: None, checkpoint: None, timestamp_ms: 1,
    }).unwrap();
    tree.handle_message(AgentMessage::ActionFinished {
        task_id: "task-1".into(), branch_id: "authority".into(), action_id: "model-op".into(),
        action_kind: ActionKind::ModelInference, status: ActionStatus::Succeeded,
        result: json!({"tool_calls": []}), evidence: None, timestamp_ms: 2,
    }).unwrap();
    let proposal = tree.branch_proposal(&candidate).unwrap().clone();
    assert!(proposal.payload.is_none());
    assert_eq!(tree.branches[&candidate].assumption_set[0].proposal_id, proposal.proposal_id);
    assert!(!tree.candidate_due(&candidate));
    tree.handle_message(AgentMessage::ActionStarted {
        task_id: "task-1".into(), branch_id: candidate.clone(), action_id: "model-op".into(),
        action_kind: ActionKind::ModelInference, name: "model".into(), arguments: json!({}),
        parent_action_id: None, checkpoint: None, timestamp_ms: 3,
    }).unwrap();
    tree.handle_message(AgentMessage::ActionFinished {
        task_id: "task-1".into(), branch_id: candidate.clone(), action_id: "model-op".into(),
        action_kind: ActionKind::ModelInference, status: ActionStatus::Succeeded,
        result: json!({"candidate":"late"}), evidence: None, timestamp_ms: 4,
    }).unwrap();
    assert_eq!(tree.branch_proposal(&candidate), Some(&proposal));
    assert_eq!(tree.candidate_model_fact(&candidate).unwrap().result, Some(json!({"candidate":"late"})));
}
#[test]
fn terminal_model_inference_retires_its_deadline() {
    for status in [ActionStatus::Failed, ActionStatus::Cancelled] {
        let mut tree = selection_tree();
        admit(&mut tree, "model-23", ActionKind::ModelInference);
        tree.change_chance_stage("chance-1", ChanceStage::Running, "test setup")
            .unwrap();
        let AgentCommand::StartCandidate { branch_id: candidate, .. } =
            tree.start_candidate("chance-1", json!("guess")).unwrap()
        else {
            unreachable!()
        };
        tree.change_authority_state("chance-1", AuthorityState::Fetching)
            .unwrap();
        let started = |id: &str| AgentMessage::ActionStarted {
            task_id: "task-1".into(), branch_id: "authority".into(), action_id: id.into(),
            action_kind: ActionKind::ModelInference, name: "model".into(),
            arguments: json!({}), parent_action_id: None, checkpoint: None, timestamp_ms: 36_899,
        };
        tree.handle_message(started("model-23")).unwrap();
        let finished = AgentMessage::ActionFinished {
            task_id: "task-1".into(), branch_id: "authority".into(), action_id: "model-23".into(),
            action_kind: ActionKind::ModelInference, status, result: json!({"tool_calls": []}),
            evidence: None, timestamp_ms: 51_052,
        };
        let commands = tree.handle_message(finished.clone()).unwrap();
        assert!(tree.handle_message(finished).unwrap().is_empty());

        tree.check_command_deadlines().unwrap();
        assert!(tree.chances["chance-1"].wait.is_none());
        assert_eq!(tree.chances["chance-1"].authority, AuthorityState::Unavailable);
        assert_eq!(tree.chances["chance-1"].stage, ChanceStage::Discarded(DiscardedReason::Failed));
        assert!(tree.chances["chance-1"].authority_outcome.is_none());
        assert_eq!(tree.branches[&candidate].status, BranchStatus::Discarded);
        assert!(commands.iter().any(|cmd| matches!(cmd, AgentCommand::Discard { branch_id, .. } if branch_id == &candidate)));
        assert!(commands.iter().any(|cmd| matches!(cmd, AgentCommand::ResolvePending { operation_id, outcome: Some(outcome), .. }
            if operation_id == "model-23" && *outcome == json!({"phase":"continue"}))));

        admit(&mut tree, "model-24", ActionKind::ModelInference);
        tree.change_authority_state("chance-2", AuthorityState::Fetching).unwrap();
        tree.handle_message(started("model-24")).unwrap();
        tree.chances.get_mut("chance-2").unwrap().wait.as_mut().unwrap().deadline_at = 0;
        let error = tree.check_command_deadlines().unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert_eq!(error.to_string(), "Tool model-24 timed out for authority");
        tree.handle_message(AgentMessage::ActionFinished {
            task_id: "task-1".into(), branch_id: "authority".into(), action_id: "model-24".into(),
            action_kind: ActionKind::ModelInference, status: ActionStatus::Succeeded,
            result: json!("real retry result"), evidence: None, timestamp_ms: 65_000,
        }).unwrap();
        assert_eq!(tree.chances["chance-2"].authority, AuthorityState::Arrived);
        assert_eq!(tree.chances["chance-2"].authority_outcome, Some(json!("real retry result")));
        assert_eq!(tree.chances["chance-1"].authority, AuthorityState::Unavailable);
    }
}

#[test]
fn fetching_chance_is_reselected_when_rebalance_frees_capacity() {
    for kind in [ActionKind::ToolExecution, ActionKind::ModelInference] {
        let mut tree = selection_tree();
        let capabilities = RuntimeCapabilities::default();
        admit(&mut tree, "old-op", ActionKind::ToolExecution);
        tree.change_chance_stage("chance-1", ChanceStage::Running, "test setup")
            .unwrap();
        tree.change_authority_state("chance-1", AuthorityState::Fetching)
            .unwrap();
        for _ in 0..2 {
            let AgentCommand::StartCandidate { branch_id, .. } =
                tree.start_candidate("chance-1", json!("guess")).unwrap()
            else {
                unreachable!()
            };
            tree.handle_message(AgentMessage::BranchStarted {
                branch_id: branch_id.clone(),
            })
            .unwrap();
            tree.branch_mut(&branch_id).unwrap().allow_promote = false;
        }
        let candidates = tree.pending_candidates();
        assert_eq!(candidates.len(), 2);
        admit(&mut tree, "waiting-op", kind);
        let actions = tree.progress(&capabilities).unwrap();
        let (select, _) = actions
            .operations
            .iter()
            .find(|(_, op)| {
                matches!(op,
            ControlOperation::Select(ids) if ids == &["chance-2"])
            })
            .unwrap();
        let (rebalance, _) = actions
            .operations
            .iter()
            .find(|(_, op)| matches!(op, ControlOperation::Rebalance))
            .unwrap();
        let actions = tree
            .complete_work(*select, Ok(ControlResult::Selected(vec![])))
            .unwrap();
        assert!(
            matches!(actions.commands.as_slice(), [AgentCommand::ResolvePending { outcome: Some(outcome), .. }]
            if *outcome == json!({"phase":"execute"}))
        );
        assert_eq!(tree.chances["chance-2"].authority, AuthorityState::Fetching);
        assert_eq!(tree.selectable_chances(), ["chance-2"]);
        assert!(
            !tree
                .progress(&capabilities)
                .unwrap()
                .operations
                .iter()
                .any(|(_, op)| matches!(op, ControlOperation::Select(_)))
        );
        tree.change_chance_stage("chance-1", ChanceStage::Resolving, "prior chance advanced")
            .unwrap();
        let actions = tree.progress(&capabilities).unwrap();
        let (select, _) = actions
            .operations
            .iter()
            .find(|(_, op)| {
                matches!(op,
            ControlOperation::Select(ids) if ids == &["chance-2"])
            })
            .unwrap();
        let epoch = tree.epoch;
        let actions = tree
            .complete_work(*select, Ok(ControlResult::Selected(vec![])))
            .unwrap();
        assert!(actions.commands.is_empty());
        assert_eq!(tree.epoch, epoch);
        let preempt = tree
            .complete_work(
                *rebalance,
                Ok(ControlResult::Rebalance(vec![(
                    candidates[0].clone(),
                    "preempt".into(),
                )])),
            )
            .unwrap();
        let (dispose, _) = preempt.operations.iter().find(|(_, op)| matches!(op, ControlOperation::Dispose(_, reason) if reason == "preempted")).unwrap();
        tree.complete_work(
            *dispose,
            Ok(ControlResult::Validation(ValidationOutcome {
                compatible: false,
                verdict: "incompatible".into(),
                validated_at_ms: None,
                intent: DispositionIntent::Discard,
                audit: None,
            })),
        )
        .unwrap();
        assert_eq!(tree.pending_candidates().len(), 1);
        let actions = tree.progress(&capabilities).unwrap();
        let (select, _) = actions
            .operations
            .iter()
            .find(|(_, op)| {
                matches!(op,
            ControlOperation::Select(ids) if ids == &["chance-2"])
            })
            .unwrap();
        let actions = tree
            .complete_work(
                *select,
                Ok(ControlResult::Selected(vec!["chance-2".into()])),
            )
            .unwrap();
        let (predict, _) = actions
            .operations
            .iter()
            .find(|(_, op)| matches!(op, ControlOperation::Predict(_)))
            .unwrap();
        let result = if kind == ActionKind::ModelInference {
            ControlResult::Predictions(vec![json!({"model":"fixture/fast"})])
        } else {
            ControlResult::Predictions(vec![json!({"payload": "guess"})])
        };
        let actions = tree.complete_work(*predict, Ok(result)).unwrap();
        assert!(matches!(actions.commands.as_slice(), [AgentCommand::StartCandidate { environment_id: None, .. }]));
        assert_eq!(tree.chances["chance-2"].authority, AuthorityState::Fetching);
        assert!(actions.operations.is_empty());
    }
}

#[test]
fn pure_discard_releases_wait_once_before_discard_receipt() {
    let mut tree = selection_tree();
    let chance = tree
        .admit_chance("authority", "op", "tool", Some("default".into()), json!({}), None, None)
        .unwrap();
    let AgentCommand::StartCandidate { branch_id: candidate, .. } = tree
        .start_candidate(&chance, json!("guess"))
        .unwrap()
    else {
        unreachable!()
    };
    tree.handle_message(AgentMessage::BranchStarted {
        branch_id: candidate.clone(),
    })
    .unwrap();
    tree.record_authority_outcome(&chance, json!("actual"), None)
        .unwrap();
    tree.change_authority_state(&chance, AuthorityState::Arrived)
        .unwrap();
    tree.chance_mut(&chance).unwrap().tool_continuation_pending = true;
    let mut scheduled = ControlActions::default();
    tree.schedule(
        ControlOperation::Dispose(candidate.clone(), "mismatch".into()),
        &mut scheduled,
    );
    let validation = scheduled
        .operations
        .into_iter()
        .find_map(|(id, operation)| {
            matches!(operation, ControlOperation::Dispose(branch, _) if branch == candidate)
                .then_some(id)
        })
        .unwrap();

    let actions = tree
        .complete_work(
            validation,
            Ok(ControlResult::Validation(ValidationOutcome {
                compatible: false,
                verdict: "mismatch".into(),
                validated_at_ms: Some(1),
                intent: DispositionIntent::Discard,
                audit: None,
            })),
        )
        .unwrap();
    assert!(actions.commands.iter().any(|command| matches!(
        command,
        AgentCommand::Discard { branch_id, .. } if branch_id == &candidate
    )));
    assert_eq!(
        actions
            .commands
            .iter()
            .filter(|command| matches!(
                command,
                AgentCommand::ResolvePending { operation_id, outcome: Some(outcome), .. }
                    if operation_id == "op" && outcome["phase"] == "continue"
            ))
            .count(),
        1
    );

    let discard = actions
        .commands
        .iter()
        .find_map(|command| match command {
            AgentCommand::Discard {
                command_id,
                generation,
                ..
            } => Some((command_id.clone(), *generation)),
            _ => None,
        })
        .unwrap();
    let after_discard = tree
        .handle_message(AgentMessage::CommandResult {
            command_id: discard.0,
            branch_id: candidate.clone(),
            operation_id: None,
            operation: CommandOperation::Discard,
            status: CommandStatus::Applied,
            generation: discard.1,
            reason: None,
        })
        .unwrap();
    assert!(!after_discard.iter().any(|command| matches!(
        command,
        AgentCommand::ResolvePending { operation_id, .. } if operation_id == "op"
    )));
}

#[test]
fn model_result_does_not_wait_for_notification_only_candidates() {
    for with_sibling in [false, true] {
        let (mut tree, baseline) = model_chance_with_baseline();
        let sibling = with_sibling.then(|| {
            let AgentCommand::StartCandidate { branch_id, .. } =
                tree.start_candidate("chance-1", json!("guess")).unwrap()
            else { unreachable!() };
            tree.handle_message(AgentMessage::BranchStarted { branch_id: branch_id.clone() }).unwrap();
            branch_id
        });
        tree.change_authority_state("chance-1", AuthorityState::Fetching).unwrap();
        tree.handle_message(AgentMessage::ActionStarted {
            task_id: "task-1".into(), branch_id: "authority".into(), action_id: "model-op".into(),
            action_kind: ActionKind::ModelInference, name: "model".into(), arguments: json!({}),
            parent_action_id: None, checkpoint: None, timestamp_ms: 1,
        }).unwrap();
        let mut commands = tree.handle_message(AgentMessage::ActionFinished {
            task_id: "task-1".into(), branch_id: "authority".into(), action_id: "model-op".into(),
            action_kind: ActionKind::ModelInference, status: ActionStatus::Succeeded,
            result: json!({"tool_calls":[{"name":"read"}]}), evidence: None, timestamp_ms: 2,
        }).unwrap();
        let capabilities = RuntimeCapabilities::default();
        let ControlActions { commands: first, operations, .. } = tree.progress(&capabilities).unwrap();
        commands.extend(first);
        let releases = |commands: &[AgentCommand]| commands.iter().filter(|command| matches!(command,
            AgentCommand::ResolvePending { operation_id, outcome: Some(outcome), .. }
                if operation_id == "model-op" && outcome["phase"] == "continue"
        )).count();
        if let Some(sibling) = sibling {
            assert_eq!(releases(&commands), 0, "a replacement is still possible");
            let (id, _) = operations.into_iter().find(|(_, work)|
                matches!(work, ControlOperation::Validate(branch) if branch == &sibling)).unwrap();
            commands.extend(tree.complete_work(id, Ok(ControlResult::Validation(ValidationOutcome {
                compatible: false,
                verdict: "incompatible".into(),
                validated_at_ms: None,
                intent: DispositionIntent::Discard,
                audit: None,
            }))).unwrap().commands);
        }
        commands.extend(tree.progress(&capabilities).unwrap().commands);
        assert_eq!(releases(&commands), 1, "with replacement sibling: {with_sibling}");
        assert_eq!(tree.branches[&baseline].status, BranchStatus::Running);
        assert!(tree.chances["chance-1"].wait.is_none());
    }
}

#[test]
fn stopped_notification_only_candidate_runs_dispose_without_an_authority_boundary() {
    for extent_reached in [true, false] {
        let (mut tree, baseline) = model_chance_with_baseline();
        tree.record_authority_outcome("chance-1", json!("actual"), None).unwrap();
        tree.finish_chance_wait("chance-1").unwrap();
        tree.handle_message(AgentMessage::ActionFinished {
            task_id: "task-1".into(), branch_id: baseline.clone(), action_id: "check".into(),
            action_kind: ActionKind::ToolExecution, status: ActionStatus::Succeeded,
            result: json!({"tool_name":"bash","exit_code":0}), evidence: None, timestamp_ms: 3,
        }).unwrap();
        // The earlier, running snapshot has already returned an empty Yield.
        let mut scheduled = ControlActions::default();
        tree.schedule(ControlOperation::Dispose(baseline.clone(), "rejected".into()), &mut scheduled);
        let early = tree.complete_work(scheduled.operations[0].0, Ok(ControlResult::Validation(ValidationOutcome {
            compatible: false,
            verdict: "indeterminate".into(),
            validated_at_ms: None,
            intent: DispositionIntent::Yield(partial_disposition(json!({"intent":"Yield","results":[]}))),
            audit: None,
        }))).unwrap();
        assert!(early.commands.is_empty());
        tree.handle_message(if extent_reached {
            AgentMessage::BranchSuspended { branch_id: baseline.clone(), reason: BlockedReason::ExtentReached, detail: None }
        } else {
            AgentMessage::TurnCompleted { branch_id: baseline.clone() }
        }).unwrap();
        let actions = tree.progress(&RuntimeCapabilities::default()).unwrap();
        let (id, _) = actions.operations.into_iter().find(|(_, work)|
            matches!(work, ControlOperation::Dispose(branch, _) if branch == &baseline))
            .unwrap_or_else(|| panic!("stopped candidate was not disposed: extent_reached={extent_reached}"));
        let delivery = tree.complete_work(id, Ok(ControlResult::Validation(ValidationOutcome {
            compatible: false,
            verdict: "indeterminate".into(),
            validated_at_ms: None,
            intent: DispositionIntent::Salvage(partial_disposition(json!({"intent":"Salvage","results":[{"id":"check","files":[],"notification":"baseline passed"}]}))),
            audit: None,
        }))).unwrap();
        assert!(matches!(delivery.commands.as_slice(), [
            AgentCommand::ResolvePending { outcome: Some(outcome), .. }, AgentCommand::Discard { branch_id, .. }
        ] if outcome["notification"] == "baseline passed" && outcome["phase"] == "notify"
            && branch_id == &baseline));
    }
}

fn model_chance_with_baseline() -> (SpeculativeTree, String) {
    let mut tree = selection_tree();
    admit(&mut tree, "model-op", ActionKind::ModelInference);
    tree.change_chance_stage("chance-1", ChanceStage::Running, "selected").unwrap();
    let AgentCommand::StartCandidate { branch_id, .. } = tree.create_candidate("chance-1", &json!({
        "allow_promote":false, "environment_base":"initial", "provenance":{"source":"rule","label":"baseline_verification"},
    })).unwrap() else { unreachable!() };
    tree.handle_message(AgentMessage::BranchStarted { branch_id: branch_id.clone() }).unwrap();
    (tree, branch_id)
}

#[test]
fn model_authority_arrival_discards_unselected_chance_and_releases_wait() {
    let mut tree = selection_tree();
    let capabilities = RuntimeCapabilities::default();
    admit(&mut tree, "model-op", ActionKind::ModelInference);
    let actions = tree.progress(&capabilities).unwrap();
    tree.complete_work(actions.operations[0].0, Ok(ControlResult::Selected(vec![])))
        .unwrap();
    tree.handle_message(AgentMessage::ActionFinished {
        task_id: "task-1".into(),
        branch_id: "authority".into(),
        action_id: "model-op".into(),
        action_kind: ActionKind::ModelInference,
        status: ActionStatus::Succeeded,
        timestamp_ms: 2,
        result: json!({"tool_calls": []}),
        evidence: None,
    })
    .unwrap();
    assert_eq!(
        tree.chances["chance-1"].stage,
        ChanceStage::Discarded(DiscardedReason::NotSelected)
    );
    assert_eq!(tree.chances["chance-1"].authority, AuthorityState::Arrived);
    let actions = tree.progress(&capabilities).unwrap();
    assert!(
        matches!(actions.commands.as_slice(), [AgentCommand::ResolvePending { operation_id, outcome: Some(outcome), .. }]
        if operation_id == "model-op" && *outcome == json!({"phase":"continue"}))
    );
    assert!(tree.progress(&capabilities).unwrap().commands.is_empty());
}

#[test]
fn authority_continuation_waits_for_promotion_and_prunes_only_after_confirmation() {
    let mut tree = tree();
    tree.workspace_root =
        std::env::temp_dir().join(format!("ascout-continuation-{}", std::process::id()));
    tree.create_authority("authority", "").unwrap();
    tree.handle_message(AgentMessage::BranchStarted {
        branch_id: "authority".into(),
    })
    .unwrap();
    let chance = tree
        .admit_chance("authority", "op", "tool", Some("default".into()), json!({}), None, None)
        .unwrap();
    let first = tree.start_candidate(&chance, json!("first")).unwrap();
    let AgentCommand::StartCandidate {
        branch_id: winner, ..
    } = first
    else {
        unreachable!()
    };
    let second = tree.start_candidate(&chance, json!("second")).unwrap();
    let AgentCommand::StartCandidate {
        branch_id: sibling, ..
    } = second
    else {
        unreachable!()
    };
    for id in [&winner, &sibling] {
        tree.handle_message(AgentMessage::BranchStarted {
            branch_id: id.clone(),
        })
        .unwrap();
    }
    tree.handle_message(AgentMessage::TurnCompleted {
        branch_id: winner.clone(),
    })
    .unwrap();
    let commands = tree.accept_candidate(&winner).unwrap();
    assert_eq!(tree.authority_branch_id.as_deref(), Some("authority"));
    assert_eq!(tree.branches[&sibling].status, BranchStatus::Running);
    tree.queue_prompt("next".into());
    assert!(tree.next_prompt().unwrap().is_none());
    let AgentCommand::Promote {
        command_id,
        generation,
        ..
    } = &commands[0]
    else {
        unreachable!()
    };
    let commands = tree
        .handle_message(AgentMessage::CommandResult {
            command_id: command_id.clone(),
            branch_id: winner.clone(),
            operation_id: None,
            operation: CommandOperation::Promote,
            status: CommandStatus::Applied,
            generation: *generation,
            reason: None,
        })
        .unwrap();
    assert!(commands.iter().any(|command| matches!(command, AgentCommand::Discard { branch_id, .. } if branch_id == &sibling)));
    // Promotion does not let the next prompt bypass writer drain and materialization.
    assert!(tree.task_finishing());
    assert!(tree.next_prompt().unwrap().is_none());
    tree.complete_task();
    assert!(
        matches!(tree.next_prompt().unwrap(), Some(AgentCommand::Prompt { branch_id, .. }) if branch_id == winner)
    );
    assert!(tree.authority_running());

}

#[test]
fn unavailable_tool_result_discards_candidates_and_releases_parent() {
    let mut tree = tree();
    tree.create_authority("authority", "").unwrap();
    tree.handle_message(AgentMessage::BranchStarted {
        branch_id: "authority".into(),
    })
    .unwrap();
    let chance = tree
        .admit_chance("authority", "op", "tool", Some("default".into()), json!({}), None, None)
        .unwrap();
    let AgentCommand::StartCandidate { branch_id, .. } =
        tree.start_candidate(&chance, json!("guess")).unwrap()
    else {
        unreachable!()
    };
    tree.chance_mut(&chance).unwrap().tool_continuation_pending = true;
    let mut actions = ControlActions::default();
    tree.complete_tool_outcome(
        ToolPending {
            chance_id: chance.clone(),
            branch_id: "authority".into(),
            operation_id: "op".into(),
            tool_name: "tool".into(),
            arguments: json!({}),
        },
        Err("transport interrupted".into()),
        &mut actions,
    )
    .unwrap();
    assert_eq!(
        tree.chance(&chance).unwrap().stage,
        ChanceStage::Discarded(DiscardedReason::Failed)
    );
    assert_eq!(
        tree.chance(&chance).unwrap().authority,
        AuthorityState::Unavailable
    );
    assert!(!tree.chance(&chance).unwrap().tool_continuation_pending);
    assert_eq!(tree.branches[&branch_id].status, BranchStatus::Discarded);
    assert!(actions.commands.iter().any(
        |command| matches!(command, AgentCommand::Discard { branch_id: id, .. } if id == &branch_id)
    ));
    assert!(actions.commands.iter().any(|command| matches!(command, AgentCommand::ResolvePending { operation_id, outcome: Some(value), .. } if operation_id == "op" && value["phase"] == "continue")));
}

#[test]
fn authority_branch_failure_fails_the_run_without_discard() {
    let mut tree = tree();
    tree.branches.insert(
        "authority".into(),
        BranchRecord {
            active_actions: Default::default(),
            action_facts: Default::default(),
            speculation: Default::default(),
            model_usage: Default::default(),
            tool_finished_at_ms: Default::default(),
            policy_state: Default::default(),
            yielded_results: Default::default(),
            yield_boundary_results: Default::default(),
            deferred_validation: Default::default(),
            extent_disposed: Default::default(),
            branch_id: "authority".into(),
            environment_id: Some("environment-authority".into()),
            parent_branch_id: None,
            role: BranchRole::Authority,
            status: BranchStatus::Running,
            generation: 1,
            execution_position: Default::default(),
            chance_id: None,
            assumption_set: Vec::new(),
            allow_promote: true,
            yielded_action_ids: Default::default(),
            version: 0,
            prediction_version: 0,
            startup_deadline: None,
            cleanup_state: CleanupState::NotNeeded,
            execution_state: Default::default(),
        },
    );
    tree.authority_branch_id = Some("authority".into());

    let commands = tree
        .handle_message(AgentMessage::BranchFailed {
            branch_id: "authority".into(),
            reason: "429".into(),
        })
        .unwrap();

    assert!(commands.is_empty());
    assert_eq!(tree.branches["authority"].status, BranchStatus::Running);
    assert!(tree.authority_failure().is_some());
}

#[test]
fn archiving_branch_removes_only_its_transcript() {
    let mut tree = tree();
    tree.branches.insert(
        "candidate".into(),
        BranchRecord {
            active_actions: Default::default(),
            action_facts: Default::default(),
            speculation: Default::default(),
            model_usage: Default::default(),
            tool_finished_at_ms: Default::default(),
            policy_state: Default::default(),
            yielded_results: Default::default(),
            yield_boundary_results: Default::default(),
            deferred_validation: Default::default(),
            extent_disposed: Default::default(),
            branch_id: "candidate".into(),
            environment_id: None,
            parent_branch_id: Some("authority".into()),
            role: BranchRole::Candidate,
            status: BranchStatus::Discarded,
            generation: 1,
            execution_position: Default::default(),
            chance_id: None,
            assumption_set: Vec::new(),
            allow_promote: true,
            yielded_action_ids: Default::default(),
            version: 0,
            prediction_version: 0,
            startup_deadline: None,
            cleanup_state: CleanupState::Done,
            execution_state: Default::default(),
        },
    );
    tree.authority_branch_id = Some("authority".into());
    let authority = json!({"role":"user", "content":"task"});
    tree.transcripts.append("authority".into(), authority.clone());
    tree.transcripts.fork("candidate", "authority");
    tree.transcripts.append("candidate".into(), json!({"role":"assistant", "content":"candidate"}));

    tree.take_archivable_branch("candidate").unwrap();

    assert_eq!(tree.transcript_history("authority").collect::<Vec<_>>(), vec![&authority]);
    assert!(tree.transcript_history("candidate").next().is_none());
}

#[test]
fn late_or_duplicate_branch_started_is_ignored() {
    let mut tree = tree();
    for (status, cleanup_state) in [
        (BranchStatus::Running, CleanupState::NotNeeded),
        (BranchStatus::Discarded, CleanupState::Pending),
        (BranchStatus::Discarded, CleanupState::Done),
        (BranchStatus::Discarded, CleanupState::Failed),
    ] {
        tree.branches.insert(
            "candidate".into(),
            BranchRecord {
                active_actions: Default::default(),
                action_facts: Default::default(),
                speculation: Default::default(),
                model_usage: Default::default(),
                tool_finished_at_ms: Default::default(),
                policy_state: Default::default(),
                yielded_results: Default::default(),
                yield_boundary_results: Default::default(),
                deferred_validation: Default::default(),
                extent_disposed: Default::default(),
                branch_id: "candidate".into(),
                environment_id: Some("environment-candidate".into()),
                parent_branch_id: None,
                role: BranchRole::Candidate,
                status,
                generation: 1,

                execution_position: Default::default(),
                chance_id: None,
                assumption_set: Vec::new(),
                allow_promote: true,
                yielded_action_ids: Default::default(),
                version: 0,
                prediction_version: 0,
                startup_deadline: None,
                cleanup_state,
                execution_state: Default::default(),
            },
        );
        let commands = tree
            .handle_message(AgentMessage::BranchStarted {
                branch_id: "candidate".into(),
            })
            .unwrap();
        assert!(commands.is_empty());
        assert_eq!(tree.branches["candidate"].status, status);
    }
}
