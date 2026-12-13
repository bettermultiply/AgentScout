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
                    action_kind: kind, name: "test".into(), arguments: json!({}), semantics: Vec::new(),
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
            action_kind: ActionKind::ModelInference, name: "model".into(), arguments: json!({}), semantics: Vec::new(),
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
            .all(|(_, work)| !matches!(work, ControlOperation::Match(_))));
        tree.handle_message(match reason {
            Some(reason) => AgentMessage::BranchSuspended { branch_id: candidate.clone(), reason, detail: None },
            None => AgentMessage::TurnCompleted { branch_id: candidate.clone() },
        }).unwrap();
        assert!(tree.progress(&caps).unwrap().operations.iter()
            .any(|(_, work)| matches!(work, ControlOperation::Match(id) if id == candidate)));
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
        action_kind: ActionKind::ModelInference, name: "model".into(), arguments: json!({}), semantics: Vec::new(),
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
        action_kind: ActionKind::ModelInference, name: "model".into(), arguments: json!({}), semantics: Vec::new(),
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
fn candidate_startup_timeout_discards_candidate_without_failing_task() {
    let mut tree = selection_tree();
    admit(&mut tree, "op", ActionKind::ToolExecution);
    tree.change_chance_stage("chance-1", ChanceStage::Running, "selected").unwrap();
    let AgentCommand::StartCandidate { branch_id: candidate, .. } =
        tree.start_candidate("chance-1", json!("prediction")).unwrap()
    else { unreachable!() };
    // No BranchStarted arrives while the adapter waits for a sibling result.
    tree.branches.get_mut(&candidate).unwrap().startup_deadline = Some(0);
    assert_eq!(tree.next_deadline(), Some(0));

    let actions = tree.progress(&RuntimeCapabilities::default()).unwrap();
    assert!(actions.commands.iter().any(|command| matches!(command,
        AgentCommand::Discard { branch_id, .. } if branch_id == &candidate)));
    assert_eq!(tree.branches[&candidate].status, BranchStatus::Discarded);
    assert_eq!(tree.branches[&candidate].startup_deadline, None);
    assert!(tree.authority_failure().is_none());
    assert!(!tree.task_finishing());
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
            arguments: json!({}), semantics: Vec::new(), parent_action_id: None, checkpoint: None, timestamp_ms: 36_899,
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
            tree.branch_mut(&branch_id).unwrap().yielded = true;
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
        let _preempt = tree
            .complete_work(
                *rebalance,
                Ok(ControlResult::Rebalance(vec![(
                    candidates[0].clone(),
                    "preempt".into(),
                )])),
            )
            .unwrap();
        assert!(tree.branches[&candidates[0]].preempted);
        assert_eq!(tree.active_candidates().len(), 1);
        if !tree.parent_is_in_flight("authority") {
            complete_match_and_dispose(
                &mut tree,
                &candidates[0],
                "incompatible",
                ValidationOutcome {
                    compatible: false,
                    verdict: "incompatible".into(),
                    policy_error: None,
                    validated_at_ms: None,
                    validation_duration_ms: None,
                    intent: DispositionIntent::Discard,
                    audit: None,
                },
            );
            assert_eq!(tree.pending_candidates().len(), 1);
        }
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
        ControlOperation::Dispose("authority".into(), vec![candidate.clone()]),
        &mut scheduled,
    );
    let validation = scheduled
        .operations
        .into_iter()
        .find_map(|(id, operation)| {
            matches!(operation, ControlOperation::Dispose(_, entries) if entries.iter().any(|b| b == &candidate))
                .then_some(id)
        })
        .unwrap();

    let actions = tree
        .complete_work(
            validation,
            Ok(single_dispose(&candidate, ValidationOutcome {
                compatible: false,
                verdict: "incompatible".into(),
                policy_error: None,
                validated_at_ms: Some(1), validation_duration_ms: None,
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
fn model_result_does_not_wait_for_yielded_candidates() {
    for with_sibling in [false, true] {
        let (mut tree, baseline) = model_chance_with_baseline();
        tree.branch_mut(&baseline).unwrap().yielded = true;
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
            action_kind: ActionKind::ModelInference, name: "model".into(), arguments: json!({}), semantics: Vec::new(),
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
                matches!(work, ControlOperation::Match(branch) if branch == &sibling)).unwrap();
            tree.complete_work(id, Ok(ControlResult::Match(MatchOutcome {
                verdict: "incompatible".into(),
                policy_error: None,
                reusable_tools: Vec::new(), salvageable_results: Vec::new(), details: Value::Null,
                audit: None,
                validated_at_ms: None,
                validation_duration_ms: None,
            }))).unwrap();
            let next = tree.progress(&capabilities).unwrap();
            commands.extend(next.commands);
            let (dispose_id, _) = next.operations.into_iter().find(|(_, work)|
                matches!(work, ControlOperation::Dispose(_, entries) if entries.iter().any(|b| b == &sibling))).unwrap();
            commands.extend(tree.complete_work(dispose_id, Ok(single_dispose(&sibling, ValidationOutcome {
                compatible: false,
                verdict: "incompatible".into(),
                policy_error: None,
                validated_at_ms: None, validation_duration_ms: None,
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
        tree.schedule(ControlOperation::Dispose("authority".into(), vec![baseline.clone()]), &mut scheduled);
        let early = tree.complete_work(scheduled.operations[0].0, Ok(single_dispose(&baseline, ValidationOutcome {
            compatible: false,
            verdict: "incompatible".into(),
            policy_error: None,
            validated_at_ms: None, validation_duration_ms: None,
            intent: DispositionIntent::Yield(partial_disposition(json!({"intent":"Yield","results":[]}))),
            audit: None,
        }))).unwrap();
        assert!(matches!(early.commands.as_slice(), [AgentCommand::ResolvePending { outcome: Some(outcome), .. }]
            if outcome["yield_candidate"] == baseline));
        tree.handle_message(if extent_reached {
            AgentMessage::BranchSuspended { branch_id: baseline.clone(), reason: BlockedReason::ExtentReached, detail: None }
        } else {
            AgentMessage::TurnCompleted { branch_id: baseline.clone() }
        }).unwrap();
        let delivery = complete_match_and_dispose(&mut tree, &baseline, "incompatible", ValidationOutcome {
            compatible: false,
            verdict: "incompatible".into(),
            policy_error: None,
            validated_at_ms: None, validation_duration_ms: None,
            intent: DispositionIntent::Salvage(partial_disposition(json!({"intent":"Salvage","results":[{"id":"check","files":[],"notification":"baseline passed"}]}))),
            audit: None,
        });
        assert!(matches!(delivery.commands.as_slice(), [
            AgentCommand::ResolvePending { outcome: Some(outcome), .. }, AgentCommand::Discard { branch_id, .. }
        ] if outcome["results"][0]["notification"] == "baseline passed" && outcome["phase"] == "notify"
            && branch_id == &baseline));
    }
}

fn model_chance_with_baseline() -> (SpeculativeTree, String) {
    let mut tree = selection_tree();
    admit(&mut tree, "model-op", ActionKind::ModelInference);
    tree.change_chance_stage("chance-1", ChanceStage::Running, "selected").unwrap();
    let AgentCommand::StartCandidate { branch_id, .. } = tree.create_candidate("chance-1", &json!({
        "base_chance_id":"initial", "provenance":{"source":"rule","label":"baseline_verification"},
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
    let workspace = tempfile::tempdir().unwrap();
    tree.workspace_root = workspace.path().to_path_buf();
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
    tree.bind_environment(&winner, "environment-winner".into()).unwrap();
    tree.record_authority_outcome(&chance, json!("first"), None).unwrap();
    let promote = request_promotion(&mut tree, &winner);
    assert!(!tree.candidate_due(&sibling));
    assert_eq!(tree.authority_branch_id.as_deref(), Some("authority"));
    assert_eq!(tree.branches[&sibling].status, BranchStatus::Running);
    tree.queue_prompt("next".into());
    assert!(tree.next_prompt().unwrap().is_none());
    let AgentCommand::Promote {
        command_id,
        generation,
        ..
    } = &promote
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
    tree.insert_branch("authority", None, BranchRole::Authority, BranchStatus::Running, None, (None, None)).unwrap();
    tree.branch_mut("authority").unwrap().environment_id = Some("environment-authority".into());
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
    tree.insert_branch("candidate", Some("authority".into()), BranchRole::Candidate, BranchStatus::Discarded, None, (None, None)).unwrap();
    tree.branch_mut("candidate").unwrap().cleanup_state = CleanupState::Done;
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
    for (status, cleanup_state) in [
        (BranchStatus::Running, CleanupState::NotNeeded),
        (BranchStatus::Discarded, CleanupState::Pending),
        (BranchStatus::Discarded, CleanupState::Done),
        (BranchStatus::Discarded, CleanupState::Failed),
    ] {
        let mut tree = tree();
        tree.insert_branch("candidate", None, BranchRole::Candidate, status, None, (None, None)).unwrap();
        tree.branch_mut("candidate").unwrap().environment_id = Some("environment-candidate".into());
        tree.branch_mut("candidate").unwrap().cleanup_state = cleanup_state;
        let commands = tree
            .handle_message(AgentMessage::BranchStarted {
                branch_id: "candidate".into(),
            })
            .unwrap();
        assert!(commands.is_empty());
        assert_eq!(tree.branches["candidate"].status, status);
    }
}

#[test]
fn runtime_metrics_record_tool_latency_and_inference_load_only_when_enabled() {
    use crate::control_plane::policy::PolicyMetric;

    let mut tree = selection_tree();
    tree.metrics = vec![PolicyMetric::ToolLatency, PolicyMetric::InferenceLoad];

    tree.handle_message(AgentMessage::ActionStarted {
        task_id: "task-1".into(),
        branch_id: "authority".into(),
        action_id: "tool-1".into(),
        action_kind: ActionKind::ToolExecution,
        parent_action_id: None,
        name: "bash".into(),
        arguments: json!({"command": "cargo test && git status"}), semantics: Vec::new(),
        checkpoint: None,
        timestamp_ms: 1000,
    })
    .unwrap();
    tree.handle_message(AgentMessage::ActionFinished {
        task_id: "task-1".into(),
        branch_id: "authority".into(),
        action_id: "tool-1".into(),
        action_kind: ActionKind::ToolExecution,
        status: ActionStatus::Succeeded,
        timestamp_ms: 2500,
        result: json!({
            "details": {
                "subcommands": [
                    {"command": "cargo test", "exit_code": 0, "pipestatus": [0], "duration_ms": 1450},
                    {"command": "git status", "exit_code": 0, "pipestatus": [0], "duration_ms": 40}
                ]
            }
        }),
        evidence: None,
    })
    .unwrap();

    tree.handle_message(AgentMessage::ActionStarted {
        task_id: "task-1".into(),
        branch_id: "authority".into(),
        action_id: "model-1".into(),
        action_kind: ActionKind::ModelInference,
        parent_action_id: None,
        name: "model".into(),
        arguments: json!({"model": "anthropic/claude-sonnet-4"}), semantics: Vec::new(),
        checkpoint: None,
        timestamp_ms: 3000,
    })
    .unwrap();
    tree.handle_message(AgentMessage::ActionFinished {
        task_id: "task-1".into(),
        branch_id: "authority".into(),
        action_id: "model-1".into(),
        action_kind: ActionKind::ModelInference,
        status: ActionStatus::Succeeded,
        timestamp_ms: 4800,
        result: json!({"model": "anthropic/claude-sonnet-4", "tool_calls": []}),
        evidence: None,
    })
    .unwrap();
    tree.handle_message(AgentMessage::Usage {
        branch_id: "authority".into(),
        action_id: Some("model-1".into()),
        model: "claude-sonnet-4".into(),
        thinking_level: None,
        usage: json!({"input": 100, "output": 50, "totalTokens": 150}),
        started_at_ms: 3000,
        finished_at_ms: 4800,
    })
    .unwrap();
    tree.handle_message(AgentMessage::Usage {
        branch_id: "authority".into(),
        action_id: None,
        model: "claude-sonnet-4".into(),
        thinking_level: None,
        usage: json!({}),
        started_at_ms: 4800,
        finished_at_ms: 4800,
    })
    .unwrap();
    tree.handle_message(AgentMessage::ActionStarted {
        task_id: "task-1".into(),
        branch_id: "authority".into(),
        action_id: "model-2".into(),
        action_kind: ActionKind::ModelInference,
        parent_action_id: None,
        name: "model".into(),
        arguments: json!({"model": "anthropic/claude-sonnet-4"}), semantics: Vec::new(),
        checkpoint: None,
        timestamp_ms: 5000,
    })
    .unwrap();
    tree.handle_message(AgentMessage::ActionFinished {
        task_id: "task-1".into(),
        branch_id: "authority".into(),
        action_id: "model-2".into(),
        action_kind: ActionKind::ModelInference,
        status: ActionStatus::Failed,
        timestamp_ms: 5200,
        result: json!({"model": "anthropic/claude-sonnet-4"}),
        evidence: None,
    })
    .unwrap();
    tree.handle_message(AgentMessage::ActionStarted {
        task_id: "task-1".into(),
        branch_id: "authority".into(),
        action_id: "model-3".into(),
        action_kind: ActionKind::ModelInference,
        parent_action_id: None,
        name: "model".into(),
        arguments: json!({"model": "anthropic/claude-sonnet-4"}), semantics: Vec::new(),
        checkpoint: None,
        timestamp_ms: 6000,
    })
    .unwrap();

    let tool_latency = tree.tool_latency_json();
    assert_eq!(tool_latency["bash"]["last_ms"], 1500);
    assert!(tool_latency.get("bash:cargo").is_none());
    assert!(tool_latency.get("bash:git").is_none());

    let load = tree.inference_load_json(8500);
    assert_eq!(load["total_in_flight"], 1);
    let model = &load["by_model"]["anthropic/claude-sonnet-4"];
    assert_eq!(model["in_flight"], 1);
    assert_eq!(model["max_in_flight_ms"], 2500);
    assert_eq!(model["recent_count"], 1);
    assert_eq!(model["recent_failures"], 1);
    assert_eq!(model["p50_ms"], 1800);
}

#[test]
fn concurrent_match_and_gather_all_waits_for_all_siblings_before_cohort_dispose() {
    let mut tree = selection_tree();
    tree.dispose_gather.insert("default".into(), crate::control_plane::policy::DisposeGather::All);
    let chance = tree
        .admit_chance("authority", "op", "tool", Some("default".into()), json!({}), None, None)
        .unwrap();
    let AgentCommand::StartCandidate { branch_id: c1, .. } = tree.start_candidate(&chance, json!("g1")).unwrap() else { unreachable!() };
    let AgentCommand::StartCandidate { branch_id: c2, .. } = tree.start_candidate(&chance, json!("g2")).unwrap() else { unreachable!() };
    tree.handle_message(AgentMessage::BranchStarted { branch_id: c1.clone() }).unwrap();
    tree.record_authority_outcome(&chance, json!("real"), None).unwrap();

    // c1 starts and completes Match while c2 is still waiting for BranchStarted; gather=all must wait.
    let caps = RuntimeCapabilities::default();
    let first = tree.progress(&caps).unwrap();
    let m1 = first.operations.iter().find_map(|(id, op)| match op {
        ControlOperation::Match(b) if b == &c1 => Some(*id),
        _ => None,
    }).expect("c1 must schedule Match");
    tree.complete_work(m1, Ok(ControlResult::Match(MatchOutcome {
        verdict: "compatible".into(), policy_error: None, reusable_tools: Vec::new(), salvageable_results: Vec::new(), details: Value::Null, audit: None, validated_at_ms: None, validation_duration_ms: None,
    }))).unwrap();
    let waiting_startup = tree.progress(&caps).unwrap();
    assert!(!waiting_startup.operations.iter().any(|(_, op)| matches!(op, ControlOperation::Dispose(..))),
        "gather=all must wait while live sibling c2 has not started yet");

    // Now c2 starts and schedules Match; gather=all must still wait while c2's Match is in flight.
    tree.handle_message(AgentMessage::BranchStarted { branch_id: c2.clone() }).unwrap();
    let second = tree.progress(&caps).unwrap();
    let m2 = second.operations.iter().find_map(|(id, op)| match op {
        ControlOperation::Match(b) if b == &c2 => Some(*id),
        _ => None,
    }).expect("c2 must schedule Match");
    let mid = tree.progress(&caps).unwrap();
    assert!(!mid.operations.iter().any(|(_, op)| matches!(op, ControlOperation::Dispose(..))),
        "gather=all must not schedule Dispose while sibling Match is in flight");
    let m2 = &m2;

    // Complete c2's match; now a single cohort Dispose is scheduled with both candidates.
    tree.complete_work(*m2, Ok(ControlResult::Match(MatchOutcome {
        verdict: "compatible".into(), policy_error: None, reusable_tools: Vec::new(), salvageable_results: Vec::new(), details: Value::Null, audit: None, validated_at_ms: None, validation_duration_ms: None,
    }))).unwrap();
    let ready = tree.progress(&caps).unwrap();
    let disposes: Vec<_> = ready.operations.into_iter().filter_map(|(_, op)| match op {
        ControlOperation::Dispose(pid, entries) => Some((pid, entries)),
        _ => None,
    }).collect();
    assert_eq!(disposes.len(), 1);
    assert_eq!(disposes[0].0, "authority");
    let ids: Vec<&str> = disposes[0].1.iter().map(|b| b.as_str()).collect();
    assert_eq!(ids.len(), 2);
    assert!(ids.contains(&c1.as_str()) && ids.contains(&c2.as_str()));
}

#[test]
fn promote_executes_first_then_delivers_sibling_notification_salvage_to_post_promote_authority() {
    let mut tree = selection_tree();
    tree.dispose_gather.insert("default".into(), crate::control_plane::policy::DisposeGather::All);
    let chance = tree
        .admit_chance("authority", "op", "tool", Some("default".into()), json!({}), None, None)
        .unwrap();
    let AgentCommand::StartCandidate { branch_id: c1, .. } = tree.start_candidate(&chance, json!("g1")).unwrap() else { unreachable!() };
    let AgentCommand::StartCandidate { branch_id: c2, .. } = tree.start_candidate(&chance, json!("g2")).unwrap() else { unreachable!() };
    tree.bind_environment("authority", "env-auth".into()).unwrap();
    for c in [&c1, &c2] {
        tree.bind_environment(c, format!("env-{c}")).unwrap();
        tree.handle_message(AgentMessage::BranchStarted { branch_id: c.clone() }).unwrap();
    }
    tree.handle_message(AgentMessage::ActionStarted {
        task_id: "task-1".into(), branch_id: c2.clone(), action_id: "info".into(),
        action_kind: ActionKind::ToolExecution, name: "read".into(), arguments: json!({"path":"a.rs"}),
        semantics: Vec::new(), parent_action_id: None, checkpoint: None, timestamp_ms: 1,
    }).unwrap();
    tree.handle_message(AgentMessage::ActionFinished {
        task_id: "task-1".into(), branch_id: c2.clone(), action_id: "info".into(),
        action_kind: ActionKind::ToolExecution, status: ActionStatus::Succeeded,
        result: json!({"tool_name":"read","arguments":{"path":"a.rs"},"content":"fn a() {}"}),
        evidence: None, timestamp_ms: 2,
    }).unwrap();
    tree.record_authority_outcome(&chance, json!("real"), None).unwrap();

    let caps = RuntimeCapabilities::default();
    let actions = tree.progress(&caps).unwrap();
    for (id, op) in actions.operations {
        if matches!(op, ControlOperation::Match(_)) {
            tree.complete_work(id, Ok(ControlResult::Match(MatchOutcome {
                verdict: "compatible".into(), policy_error: None, reusable_tools: Vec::new(), salvageable_results: Vec::new(), details: Value::Null, audit: None, validated_at_ms: None, validation_duration_ms: None,
            }))).unwrap();
        }
    }
    let actions = tree.progress(&caps).unwrap();
    let dispose_id = actions.operations.iter().find_map(|(id, op)| {
        matches!(op, ControlOperation::Dispose(..)).then_some(*id)
    }).unwrap();

    // Cohort dispose: c1 Promotes, losing sibling c2 delivers notification-only Salvage + Discard.
    let step = tree.complete_work(dispose_id, Ok(ControlResult::Dispositions(vec![
        BranchDispositionOutcome {
            branch_id: c1.clone(),
            outcome: ValidationOutcome {
                compatible: true, verdict: "compatible".into(), policy_error: None, validated_at_ms: Some(10), validation_duration_ms: None,
                intent: DispositionIntent::LegacyPromote { notification: None }, audit: None,
            },
        },
        BranchDispositionOutcome {
            branch_id: c2.clone(),
            outcome: ValidationOutcome {
                compatible: false, verdict: "incompatible".into(), policy_error: None, validated_at_ms: Some(10), validation_duration_ms: None,
                intent: DispositionIntent::Salvage(partial_disposition(json!({
                    "results": [{"id": "info", "files": [], "notification": "sibling finding"}]
                }))),
                audit: None,
            },
        },
    ]))).unwrap();

    // Before Promote completes, NO notification is sent to the old authority.
    assert!(!step.commands.iter().any(|cmd| matches!(cmd, AgentCommand::ResolvePending { outcome: Some(o), .. } if o["phase"] == "notify")),
        "sibling Salvage must not be delivered before Promote completes");
    let promote_op = step.operations.iter().find_map(|(id, op)| {
        matches!(op, ControlOperation::Promote(b, _) if b == &c1).then_some(*id)
    }).expect("Promote operation must be requested first for winner c1");
    let promoted_cmds = tree.complete_work(promote_op, Ok(ControlResult::Completed)).unwrap().commands;
    let (promote_cmd_id, generation) = promoted_cmds.iter().find_map(|cmd| match cmd {
        AgentCommand::Promote { command_id, branch_id, generation, .. } if branch_id == &c1 => Some((command_id.clone(), *generation)),
        _ => None,
    }).expect("Agent Promote command must be issued for winner c1");

    // Apply Promote receipt -> authority switches to c1 AND sibling Salvage notification is delivered to c1.
    let applied = tree.handle_message(AgentMessage::CommandResult {
        command_id: promote_cmd_id,
        branch_id: c1.clone(),
        generation,
        operation_id: None,
        operation: crate::control_plane::gateway::agent::protocol::CommandOperation::Promote,
        status: crate::control_plane::gateway::agent::protocol::CommandStatus::Applied,
        reason: None,
    }).unwrap();

    assert_eq!(tree.authority_branch_id.as_deref(), Some(c1.as_str()));
    assert_eq!(tree.branches[&c2].status, BranchStatus::Discarded);
    assert!(applied.iter().any(|cmd| matches!(cmd,
        AgentCommand::ResolvePending { branch_id, outcome: Some(o), .. }
            if branch_id == &c1 && o["phase"] == "notify" && o["results"][0]["notification"] == "sibling finding"
    )), "sibling Salvage must be delivered to post-Promote authority {c1}: {applied:?}");
    assert_eq!(tree.branches[&c1].yielded_results.len(), 1);
    assert_eq!(tree.branches[&c1].yielded_results[0]["source_branch_id"], c2);
}


#[test]
fn boundary_anchored_settlement_defers_while_parent_in_flight_and_routes_preempt_via_match_then_dispose() {
    let mut tree = selection_tree();
    let caps = RuntimeCapabilities::default();

    let chance1 = tree
        .admit_chance("authority", "op-1", "tool", Some("default".into()), json!({}), None, None)
        .unwrap();
    tree.change_chance_stage(&chance1, ChanceStage::Running, "selected").unwrap();
    let AgentCommand::StartCandidate { branch_id: cand1, .. } =
        tree.start_candidate(&chance1, json!("guess-1")).unwrap()
    else {
        unreachable!()
    };
    tree.bind_environment("authority", "env-auth".into()).unwrap();
    tree.bind_environment(&cand1, "env-cand1".into()).unwrap();
    tree.handle_message(AgentMessage::BranchStarted { branch_id: cand1.clone() }).unwrap();

    // Authority launches its action in-flight (Fetching + started_at_ms.is_some()).
    tree.change_authority_state(&chance1, AuthorityState::Fetching).unwrap();
    tree.handle_message(AgentMessage::ActionStarted {
        task_id: "task-1".into(),
        branch_id: "authority".into(),
        action_id: "op-1".into(),
        action_kind: ActionKind::ToolExecution,
        name: "bash".into(),
        arguments: json!({"command": "pytest"}),
        semantics: Vec::new(),
        parent_action_id: None,
        checkpoint: None,
        timestamp_ms: 10,
    })
    .unwrap();
    assert!(tree.parent_is_in_flight("authority"));

    // Candidate hits ExtentReached while authority is still in flight: neither Match nor Dispose may schedule!
    tree.handle_message(AgentMessage::BranchSuspended {
        branch_id: cand1.clone(),
        reason: BlockedReason::ExtentReached,
        detail: None,
    })
    .unwrap();
    assert!(!tree.candidate_due(&cand1));
    let mid_flight = tree.progress(&caps).unwrap();
    assert!(
        !mid_flight.operations.iter().any(|(_, op)| {
            matches!(op, ControlOperation::Match(_) | ControlOperation::Dispose(..))
        }),
        "no Match or Dispose may run while parent_is_in_flight is true"
    );
    if let Some((init_reb, _)) = mid_flight
        .operations
        .iter()
        .find(|(_, op)| matches!(op, ControlOperation::Rebalance))
    {
        tree.complete_work(*init_reb, Ok(ControlResult::Rebalance(vec![])))
            .unwrap();
    }

    // A second chance arrives while capacity is saturated (Select returns empty); Rebalance preempts cand1.
    admit(&mut tree, "op-2", ActionKind::ToolExecution);
    let chance2 = "chance-2".to_owned();
    let reb_step = tree.progress(&caps).unwrap();
    let sel1 = reb_step
        .operations
        .iter()
        .find_map(|(id, op)| matches!(op, ControlOperation::Select(ids) if ids == std::slice::from_ref(&chance2)).then_some(*id))
        .unwrap();
    let reb_id = reb_step
        .operations
        .iter()
        .find_map(|(id, op)| matches!(op, ControlOperation::Rebalance).then_some(*id))
        .expect("rebalance must schedule alongside pending chance");
    tree.complete_work(sel1, Ok(ControlResult::Selected(vec![]))).unwrap();
    let reb_out = tree
        .complete_work(reb_id, Ok(ControlResult::Rebalance(vec![(cand1.clone(), "preempt".into())])))
        .unwrap();

    // Preempt immediately frees active_candidates() for Select, while still deferring Match/Dispose until parent stops!
    assert!(tree.branches[&cand1].preempted);
    assert!(tree.active_candidates().is_empty());
    assert!(!reb_out.operations.iter().any(|(_, op)| matches!(op, ControlOperation::Dispose(..))));
    let after_preempt = tree.progress(&caps).unwrap();
    assert!(
        after_preempt
            .operations
            .iter()
            .any(|(_, op)| matches!(op, ControlOperation::Select(ids) if ids == std::slice::from_ref(&chance2))),
        "preempted branch must immediately release slot for waiting Select"
    );
    assert!(
        !after_preempt
            .operations
            .iter()
            .any(|(_, op)| matches!(op, ControlOperation::Match(_) | ControlOperation::Dispose(..))),
        "preempted branch must still wait for stationary parent boundary to settle"
    );

    // Authority finishes its in-flight action and lands at the stationary boundary.
    tree.handle_message(AgentMessage::ActionFinished {
        task_id: "task-1".into(),
        branch_id: "authority".into(),
        action_id: "op-1".into(),
        action_kind: ActionKind::ToolExecution,
        status: ActionStatus::Succeeded,
        result: json!({"exit_code": 0}),
        evidence: None,
        timestamp_ms: 20,
    })
    .unwrap();
    tree.record_authority_outcome(&chance1, json!({"exit_code": 0}), None).unwrap();
    tree.change_authority_state(&chance1, AuthorityState::Arrived).unwrap();
    tree.change_authority_state(&chance2, AuthorityState::Arrived).unwrap();
    assert!(!tree.parent_is_in_flight("authority"));
    assert!(tree.is_candidate_finished(&tree.branches[&cand1]));

    // Now cand1 MUST run Match first, then Dispose, and record DiscardedReason::BudgetExhausted.
    let settle_actions = complete_match_and_dispose(
        &mut tree,
        &cand1,
        "incompatible",
        ValidationOutcome {
            compatible: false,
            verdict: "incompatible".into(),
            policy_error: None,
            validated_at_ms: Some(21),
            validation_duration_ms: None,
            intent: DispositionIntent::Discard,
            audit: None,
        },
    );
    assert!(settle_actions
        .commands
        .iter()
        .any(|c| matches!(c, AgentCommand::Discard { branch_id, .. } if branch_id == &cand1)));
    assert_eq!(
        tree.chances[&chance1].stage,
        ChanceStage::Discarded(DiscardedReason::BudgetExhausted)
    );
}
