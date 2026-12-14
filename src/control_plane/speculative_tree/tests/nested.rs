
use super::super::*;
use super::support::*;
use crate::protocol::contract::RuntimeCapabilities;
use serde_json::json;

#[test]
fn tool_reuse_requires_completed_source_and_current_authority_call() {
    let mut tree = tree();
    tree.create_authority("authority", "").unwrap();
    tree.handle_message(AgentMessage::BranchStarted { branch_id: "authority".into() }).unwrap();
    let chance = tree.admit_chance("authority", "model", "model", Some("default".into()), json!({}), None, Some(1)).unwrap();
    tree.chance_mut(&chance).unwrap().speculation_kind = Some(ActionKind::ModelInference);
    let args = json!({"path":"a.txt", "content":"changed"});
    let AgentCommand::StartCandidate { branch_id: child, .. } = tree.start_candidate(&chance,
        json!({"kind":"predicted_tool_calls","tool_calls":[{"name":"write","arguments":args}]})).unwrap()
    else { unreachable!() };
    tree.handle_message(AgentMessage::BranchStarted { branch_id: child.clone() }).unwrap();
    let batch = json!({"tool_calls":[{"id":"authority-write","name":"write","arguments":args},
        {"id":"authority-read","name":"read","arguments":{"path":"b.txt"}}]});
    tree.record_authority_outcome(&chance, batch, None).unwrap();
    tree.branches
        .get_mut("authority")
        .unwrap()
        .action_facts
        .insert(
            "model".into(),
            ActionFinishedFact {
                action_id: "model".into(),
                action_kind: ActionKind::ModelInference,
                status: ActionStatus::Succeeded,
                timestamp_ms: 2,
                started_at_ms: Some(1),
                result: None,
                evidence: None,
                tool_calls: None,
            },
        );
    tree.register_action(
        &child,
        "candidate-write".into(),
        ActionRecord {
            action_kind: ActionKind::ToolExecution,
            name: "write".into(),
            arguments: Some(args.clone()), parent_action_id: None,
            started_at_ms: Some(3),
            progress: None,
        },
    )
    .unwrap();
    let mappings: Vec<ToolReuse> = serde_json::from_value(json!([
        {"source_action_id":"candidate-write", "target_action_id":"authority-write"}
    ])).unwrap();
    assert!(!tree.valid_tool_reuse(&tree.branches[&child], &mappings));

    tree.branches
        .get_mut(&child)
        .unwrap()
        .active_actions
        .clear();
    let fact = ActionFinishedFact {
        action_id: "candidate-write".into(), action_kind: ActionKind::ToolExecution, status: ActionStatus::Cancelled,
        timestamp_ms: 4, started_at_ms: Some(3), tool_calls: None, evidence: None,
        result: Some(json!({"is_error":false,"tool_name":"write","arguments":args})),
    };
    let facts = &mut tree.branches.get_mut(&child).unwrap().action_facts;
    facts.insert(fact.action_id.clone(), fact.clone());
    assert!(!tree.valid_tool_reuse(&tree.branches[&child], &mappings));
    tree.branches
        .get_mut(&child)
        .unwrap()
        .action_facts
        .get_mut(&fact.action_id)
        .unwrap()
        .status = ActionStatus::Succeeded;
    assert!(tree.valid_tool_reuse(&tree.branches[&child], &mappings));
    assert!(!tree.valid_tool_reuse(&tree.branches[&child], &[ToolReuse { target_action_id: "unknown".into(), ..mappings[0].clone() }]));
    tree.register_action("authority", "authority-write".into(), ActionRecord {
        action_kind: ActionKind::ToolExecution, name: "write".into(), arguments: Some(args), parent_action_id: None, started_at_ms: Some(5), progress: None,
    }).unwrap();
    assert!(!tree.valid_tool_reuse(&tree.branches[&child], &mappings));
}

fn admit_before_action(
    tree: &mut SpeculativeTree, branch: &str, action: &str, kind: ActionKind, name: &str, timestamp_ms: u64,
) {
    admit_request(tree, BeforeActionRequest {
        task_id: "task-1".into(), policy_digest: Some("test-policy".into()),
        branch_id: branch.into(), action_id: action.into(), action_kind: kind,
        name: name.into(), arguments: json!({}), checkpoint: None, workspace: None,
        collect_yield: branch == "authority" && kind == ActionKind::ModelInference, admit: true, timestamp_ms,
    });
}

fn nested_tree() -> (SpeculativeTree, String, String) {
    let mut tree = tree();
    tree.execution_id = "task-1".into();
    tree.bind_local_policy("test-policy", [("default".into(), Default::default())].into());
    tree.create_authority("authority", "").unwrap();
    tree.handle_message(AgentMessage::BranchStarted {
        branch_id: "authority".into(),
    })
    .unwrap();
    admit_before_action(&mut tree, "authority", "op-1", ActionKind::ToolExecution, "tool", 0);
    let ancestor = "chance-1".to_string();
    let AgentCommand::StartCandidate { branch_id, .. } = tree
        .start_candidate(&ancestor, json!("ancestor guess"))
        .unwrap()
    else {
        unreachable!()
    };
    tree.handle_message(AgentMessage::BranchStarted {
        branch_id: branch_id.clone(),
    })
    .unwrap();

    admit_before_action(&mut tree, &branch_id, "op-2", ActionKind::ToolExecution, "tool", 1);
    let nested = "chance-2";
    assert!(
        tree.chances.contains_key(nested),
        "a candidate Branch may admit a nested Chance"
    );

    tree.progress(&RuntimeCapabilities::default()).unwrap();
    assert_eq!(tree.chances[nested].stage, ChanceStage::Pending);
    assert_ne!(tree.chances[nested].authority, AuthorityState::Unavailable);

    let AgentCommand::StartCandidate {
        branch_id: nested_branch,
        ..
    } = tree.start_candidate(nested, json!("nested guess")).unwrap()
    else {
        unreachable!()
    };
    tree.handle_message(AgentMessage::BranchStarted {
        branch_id: nested_branch.clone(),
    })
    .unwrap();
    assert!(
        tree.branches[&nested_branch]
            .assumption_set
            .iter()
            .any(|assumption| assumption.chance_id == ancestor)
    );
    assert!(
        tree.branches[&nested_branch]
            .assumption_set
            .iter()
            .any(|assumption| assumption.chance_id == nested)
    );
    (tree, branch_id, nested_branch)
}

#[test]
fn nested_chance_waits_on_a_live_candidate_and_is_invalidated_with_it() {
    let (mut tree, branch_id, nested_branch) = nested_tree();
    let ancestor = "chance-1";
    let nested = "chance-2";

    tree.record_authority_outcome(nested, json!("nested guess"), Some(json!({})))
        .unwrap();
    let actions = complete_match_and_dispose(
        &mut tree,
        &nested_branch,
        "compatible",
        ValidationOutcome {
            compatible: true,
            verdict: "compatible".into(),
            policy_error: None,
            validated_at_ms: Some(123), validation_duration_ms: None,
            intent: DispositionIntent::Wait,
            audit: None,
        },
    );
    assert!(
        !actions.commands.iter().any(
            |command| matches!(command, AgentCommand::Discard { branch_id, .. } if branch_id == &nested_branch)
        )
    );
    assert!(!actions.operations.iter().any(|(_, operation)|
        matches!(operation, ControlOperation::Promote(id, _) if id == &nested_branch)));
    assert!(!actions.commands.iter().any(|command|
        matches!(command, AgentCommand::Promote { branch_id, .. } if branch_id == &nested_branch)));
    assert!(!matches!(
        tree.chances[nested].stage,
        ChanceStage::Discarded(_)
    ));

    tree.discard_candidate(
        &branch_id,
        DiscardedReason::MatchRejected,
        "ancestor Proposal rejected",
    )
    .unwrap();
    assert_eq!(
        tree.chances[nested].stage,
        ChanceStage::Discarded(DiscardedReason::AncestorInvalidated)
    );
    assert_eq!(
        tree.chances[ancestor].stage,
        ChanceStage::Discarded(DiscardedReason::MatchRejected)
    );
    assert_eq!(
        tree.branches[&nested_branch].status,
        BranchStatus::Discarded
    );
}

fn work_matching(tree: &mut SpeculativeTree, predicate: impl Fn(&ControlOperation) -> bool) -> u64 {
    tree.progress(&RuntimeCapabilities::default())
        .unwrap()
        .operations
        .into_iter()
        .find_map(|(id, operation)| predicate(&operation).then_some(id))
        .expect("expected work")
}

fn applied(tree: &mut SpeculativeTree, command: &AgentCommand) -> Vec<AgentCommand> {
    let (branch_id, command_id, generation, operation) = match command {
        AgentCommand::PrepareAcceptance {
            branch_id,
            command_id,
            generation,
            ..
        } => (
            branch_id,
            command_id,
            generation,
            CommandOperation::PrepareAcceptance,
        ),
        AgentCommand::Promote {
            branch_id,
            command_id,
            generation,
            ..
        } => (branch_id, command_id, generation, CommandOperation::Promote),
        AgentCommand::CancelAcceptance {
            branch_id,
            command_id,
            generation,
        } => (
            branch_id,
            command_id,
            generation,
            CommandOperation::CancelAcceptance,
        ),
        _ => panic!("unexpected command {command:?}"),
    };
    tree.handle_message(AgentMessage::CommandResult {
        branch_id: branch_id.clone(),
        command_id: command_id.clone(),
        generation: *generation,
        operation,
        operation_id: None,
        status: CommandStatus::Applied,
        reason: None,
    })
    .unwrap()
}

fn park_transfer(
    tree: &mut SpeculativeTree,
    candidate: &str,
    parent: &str,
    chance: &str,
    full: bool,
) -> u64 {
    let cutoff = tree.chances[chance].wait.unwrap().requested_at;
    tree.chance_mut(chance).unwrap().launch_epoch = Some(tree.epoch);
    assert!(tree.acceptance_progress_compatible(&tree.branches[candidate]));
    let intent = if full {
        DispositionIntent::Promote { notification: None }
    } else {
        DispositionIntent::Salvage(partial_disposition(json!({
            "results":[{"id":"report","files":["/work/report"],"notification":"local report"}]
        })))
    };
    let actions = complete_match_and_dispose(
        tree,
        candidate,
        "compatible",
        ValidationOutcome {
            compatible: true,
            verdict: "compatible".into(),
            policy_error: None,
            validated_at_ms: Some(cutoff), validation_duration_ms: None,
            intent,
            audit: None,
        },
    );
    assert!(
        matches!(actions.commands.as_slice(), [AgentCommand::PrepareAcceptance { authority_branch_id, target_suspended: false, part, .. }] if authority_branch_id == parent && *part != full),
        "{candidate} -> {parent}: {:?} {:?}",
        actions.commands,
        actions.records
    );
    applied(tree, &actions.commands[0]);
    work_matching(
        tree,
        |op| matches!(op, ControlOperation::SuspendAcceptance(id) if id == candidate),
    )
}

fn prepare_transfer(
    tree: &mut SpeculativeTree,
    candidate: &str,
    parent: &str,
    chance: &str,
    full: bool,
) -> u64 {
    let suspend = park_transfer(tree, candidate, parent, chance, full);
    let actions = tree
        .complete_work(suspend, Ok(ControlResult::Completed))
        .unwrap();
    assert!(
        matches!(actions.commands.as_slice(), [AgentCommand::PrepareAcceptance { authority_branch_id, target_suspended: true, part, .. }] if authority_branch_id == parent && *part != full)
    );
    applied(tree, &actions.commands[0]);
    work_matching(tree, |op| matches!(op, ControlOperation::Promote(id, _) if id == candidate))
}

#[test]
fn interrupt_during_suspend_preserves_target_until_resume() {
    let (mut tree, parent, child) = nested_tree();
    for (branch, environment) in [(&parent, "B"), (&child, "C")] {
        tree.branch_mut(branch).unwrap().environment_id = Some(environment.into());
    }
    tree.continue_authority("work".into()).unwrap();
    let suspend = park_transfer(&mut tree, &child, &parent, "chance-2", true);
    assert!(tree.cancel_task(false).unwrap().is_empty());
    assert!(!tree.branches[&parent].status.is_discarded());
    let actions = tree.complete_work(suspend, Ok(ControlResult::Completed)).unwrap();
    assert!(!actions.commands.iter().any(|c| matches!(c, AgentCommand::PrepareAcceptance { .. })));
    let resume = work_matching(&mut tree, |op| matches!(op,
        ControlOperation::ResumeAcceptance(branch) if branch == &parent));
    assert!(tree.progress_cancellation().unwrap().is_empty());
    let actions = tree.complete_work(resume, Ok(ControlResult::Completed)).unwrap();
    assert!(actions.commands.iter().any(|c| matches!(c,
        AgentCommand::CancelAcceptance { branch_id, .. } if branch_id == &parent)));
    assert!(!tree.branches[&parent].status.is_discarded());
}

#[test]
fn shutdown_during_apply_keeps_nested_target_until_promote_receipt() {
    let (mut tree, parent, child) = nested_tree();
    for (branch, environment) in [(&parent, "B"), (&child, "C")] {
        tree.branch_mut(branch).unwrap().environment_id = Some(environment.into());
    }
    tree.continue_authority("work".into()).unwrap();
    let transfer = prepare_transfer(&mut tree, &child, &parent, "chance-2", false);
    assert!(tree.cancel_task(true).unwrap().is_empty());
    let actions = tree.complete_work(transfer, Ok(ControlResult::Acceptance(
        Some(crate::protocol::contract::Acceptance::PartResults { results: vec!["report".into()] }),
        None,
        None,
    ))).unwrap();
    assert!(!tree.branches[&parent].status.is_discarded());
    assert!(tree.progress_cancellation().unwrap().is_empty());
    let promote = actions.commands.iter().find(|c| matches!(c, AgentCommand::Promote { .. })).unwrap();
    let commands = applied(&mut tree, promote);
    assert!(commands.iter().any(|c| matches!(c,
        AgentCommand::CancelAcceptance { branch_id, .. } if branch_id == &parent)));
    assert!(applied(&mut tree, promote).is_empty(), "duplicate receipt must not apply twice");
}

#[test]
fn failed_promote_receipt_retires_candidate_without_selecting_authority() {
    let (mut tree, parent, child) = nested_tree();
    for (branch, environment) in [(&parent, "B"), (&child, "C")] {
        tree.branch_mut(branch).unwrap().environment_id = Some(environment.into());
    }
    let transfer = prepare_transfer(&mut tree, &child, &parent, "chance-2", false);
    let actions = tree.complete_work(transfer, Ok(ControlResult::Acceptance(
        Some(crate::protocol::contract::Acceptance::PartResults { results: vec!["report".into()] }),
        None,
        None,
    ))).unwrap();
    let promote = actions.commands.iter().find(|c| matches!(c, AgentCommand::Promote { .. })).unwrap();
    let checkpoint = tree.dispatch_checkpoint();
    assert!(tree.delivery_failed(promote, "Agent unavailable".into()).is_err());
    assert!(tree.pending_acceptance.is_none());
    assert_eq!(tree.authority_branch_id.as_deref(), Some("authority"));
    assert!(tree.discard_undispatched(checkpoint).iter().any(|c| matches!(c,
        AgentCommand::Discard { branch_id, .. } if branch_id == &child)));
}

fn accept_transfer(
    tree: &mut SpeculativeTree,
    candidate: &str,
    parent: &str,
    chance: &str,
    full: bool,
) -> Vec<AgentCommand> {
    use crate::protocol::contract::{Acceptance, ExecutionAccess};
    let transfer = prepare_transfer(tree, candidate, parent, chance, full);
    let outcome = if full {
        Acceptance::Full
    } else {
        Acceptance::PartResults {
            results: vec!["report".into()],
        }
    };
    let access = ExecutionAccess {
        environment_id: tree.branches[parent].environment_id().unwrap().into(),
        transport: "unix".into(),
        address: "/tmp/fake.sock".into(),
    };
    let actions = tree
        .complete_work(
            transfer,
            Ok(ControlResult::Acceptance(
                Some(outcome),
                full.then_some(access),
                None,
            )),
        )
        .unwrap();
    let expected_parent = (parent != "authority").then_some(parent);
    assert!(
        matches!(actions.commands.as_slice(), [AgentCommand::Promote { parent_branch_id, part, results, .. }] if parent_branch_id.as_deref() == expected_parent && *part != full && (full || results[0].notification == "local report"))
    );
    applied(tree, &actions.commands[0])
}

#[test]
fn yielded_candidate_reattaches_twice_and_discards_on_mismatch() {
    let (mut tree, candidate, child) = nested_tree();
    tree.branch_mut(&candidate).unwrap().execution_state.turn_active = true;
    let mut current = "chance-1".to_owned();
    for (index, id) in ["first", "second"].into_iter().enumerate() {
        tree.chance_mut(&current).unwrap().authority_outcome = Some(json!({"boundary":index}));
        tree.change_authority_state(&current, AuthorityState::Arrived).unwrap();
        let results = ["first", "second"].into_iter().take(index + 1).map(|id| {
            json!({"id":id,"files":[],"notification":id})
        }).collect::<Vec<_>>();
        let delivery = complete_match_and_dispose(&mut tree, &candidate, "incompatible", ValidationOutcome {
            compatible:false, verdict:"incompatible".into(), policy_error:None, validated_at_ms:None, validation_duration_ms: None, audit:None,
            intent:DispositionIntent::Yield(partial_disposition(json!({"results":results}))),
        });
        assert!(delivery.commands.iter().any(|command| matches!(command, AgentCommand::ResolvePending { outcome:Some(outcome), .. }
            if outcome["results"].as_array().is_some_and(|results| results.len() == 1 && results[0]["id"] == id))));
        assert_eq!(tree.branches[&candidate].yielded_action_ids.len(), index + 1);
        let next = tree.admit_chance("authority", &format!("next-{index}"), "model", Some("default".into()), json!({}), None, None).unwrap();
        assert_eq!(tree.branches[&candidate].chance_id.as_deref(), Some(next.as_str()));
        assert!(!tree.chances[&current].branch_ids.contains(&candidate));
        assert!(tree.branches[&child].assumption_set.iter().any(|assumption| assumption.chance_id == next));
        current = next;
    }
    tree.chance_mut(&current).unwrap().authority_outcome = Some(json!("different"));
    tree.change_authority_state(&current, AuthorityState::Arrived).unwrap();
    complete_match_and_dispose(&mut tree, &candidate, "incompatible", ValidationOutcome {
        compatible:false, verdict:"incompatible".into(), policy_error:None, validated_at_ms:None, validation_duration_ms: None, audit:None, intent:DispositionIntent::Discard,
    });
    assert_eq!(tree.branches[&candidate].status, BranchStatus::Discarded);
    assert_eq!(tree.branches[&child].status, BranchStatus::Discarded);
    assert!(!matches!(tree.chances[&current].stage, ChanceStage::Accepted(_)));
}

#[test]
fn acceptance_receipt_error_drains_promoting_candidate_before_materialization() {
    for full in [false, true] {
        let (mut tree, parent, child) = nested_tree();
        for (branch, environment) in [("authority", "A"), (&parent, "B"), (&child, "C")] {
            tree.branch_mut(branch).unwrap().environment_id = Some(environment.into());
        }
        tree.branch_mut("authority").unwrap().execution_state.turn_active = true;
        let transfer = prepare_transfer(&mut tree, &child, &parent, "chance-2", full);
        for (branch, action_id) in [("authority", "op-1"), (parent.as_str(), "op-2")] {
            tree.handle_message(AgentMessage::ActionFinished {
                task_id: "task-1".into(),
                branch_id: branch.into(),
                action_id: action_id.into(),
                action_kind: ActionKind::ToolExecution,
                status: ActionStatus::Succeeded,
                timestamp_ms: 2,
                result: json!({}),
                evidence: None,
            }).unwrap();
        }
        let checkpoint = tree.dispatch_checkpoint();
        let failure = tree.complete_work(transfer, Err("no result for request req-18".into()));
        assert_eq!(failure.err().unwrap().to_string(), "no result for request req-18");
        let mut commands = tree.discard_undispatched(checkpoint);
        commands.extend(tree.fail_task_and_exit().unwrap());
        let background: Vec<_> = tree.pending_work.iter().map(|(&id, work)| {
            (id, match work.operation {
                ControlOperation::Select(_) => ControlResult::Selected(Vec::new()),
                ControlOperation::Rebalance => ControlResult::Rebalance(Vec::new()),
                ref operation => panic!("unexpected background work {operation:?}"),
            })
        }).collect();
        for (id, result) in background {
            commands.extend(tree.complete_work(id, Ok(result)).unwrap().commands);
        }

        for branch in [child.as_str(), "authority", "authority"] {
            tree.handle_message(AgentMessage::TurnCompleted { branch_id: branch.into() }).unwrap();
        }
        for _ in 0..12 {
            for command in std::mem::take(&mut commands) {
                let receipt = serde_json::to_value(&command).unwrap();
                let branch_id = receipt["branch_id"].as_str().unwrap();
                let operation = match command {
                    AgentCommand::Abort { .. } => CommandOperation::Abort,
                    AgentCommand::Discard { .. } => CommandOperation::Discard,
                    AgentCommand::CancelAcceptance { .. } => CommandOperation::CancelAcceptance,
                    AgentCommand::Cleanup { .. } => {
                        for release in [
                            AgentMessage::AgentSessionReleased { branch_id: branch_id.into() },
                            AgentMessage::BranchReleased { branch_id: branch_id.into() },
                        ] {
                            commands.extend(tree.handle_message(release).unwrap());
                        }
                        CommandOperation::Cleanup
                    }
                    AgentCommand::ResolvePending { .. } => CommandOperation::ResolvePending,
                    _ => panic!("unexpected command {command:?}"),
                };
                commands.extend(tree.handle_message(AgentMessage::CommandResult {
                    branch_id: branch_id.into(),
                    command_id: receipt["command_id"].as_str().unwrap().into(),
                    generation: receipt["generation"].as_u64().unwrap(),
                    operation_id: receipt["operation_id"].as_str().map(str::to_owned),
                    operation,
                    status: CommandStatus::Applied,
                    reason: None,
                }).unwrap());
            }
            let actions = tree.progress(&RuntimeCapabilities::default()).unwrap();
            commands.extend(actions.commands);
            for (id, work) in actions.operations {
                let result = match work {
                    ControlOperation::Cleanup(_) | ControlOperation::ReleaseMark(..) => ControlResult::Completed,
                    ControlOperation::Rebalance => ControlResult::Rebalance(Vec::new()),
                    _ => panic!("unexpected work {work:?}"),
                };
                commands.extend(tree.complete_work(id, Ok(result)).unwrap().commands);
            }
        }
        assert!(tree.task_finishing());
        assert!(!tree.authority_running());
        assert!(tree.active_actions().is_empty(), "{:?}", tree.active_actions());
        assert!(!tree.pending_commands(), "{:?}", tree.pending_commands);
        assert!(!tree.pending_work(), "{:?}", tree.work_operations().collect::<Vec<_>>());
        assert_eq!(tree.branches[&child].cleanup_state(), CleanupState::Done, "candidate status: {:?}", tree.branches[&child].status());
        assert!(tree.task_writers_drained());
        assert_eq!(tree.start_materialization().as_deref(), Some("A"));
        tree.materialized(Ok(serde_json::from_value(json!({
            "request_id":"materialize", "status":"completed", "can_accept_operations":true,
            "follow_up":[], "resources":[], "remaining":[]
        })).unwrap()));
        let (_, ready, result) = tree.finish_materialization(false).unwrap().unwrap();
        assert!(result.is_ok());
        assert!(!ready, "failure requested shutdown");
        assert!(!tree.task_finishing());
        assert!(tree.start_materialization().is_none());
        assert_eq!(tree.authority_branch_id(), Some("authority"));
    }
}

#[test]
fn nested_transfer_preserves_outer_choice_and_descendants() {
    for (full, outer_accepts) in [(false, false), (false, true), (true, false), (true, true)] {
        let (mut tree, parent, child) = nested_tree();
        let descendant_chance = admit(&mut tree, &child, "op-3");
        let AgentCommand::StartCandidate {
            branch_id: descendant,
            ..
        } = tree
            .start_candidate(&descendant_chance, json!("descendant"))
            .unwrap()
        else {
            unreachable!()
        };
        tree.handle_message(AgentMessage::BranchStarted {
            branch_id: descendant.clone(),
        })
        .unwrap();
        for (branch, environment) in [
            ("authority", "A"),
            (&parent, "B"),
            (&child, "C"),
            (&descendant, "D"),
        ] {
            tree.branch_mut(branch).unwrap().environment_id = Some(environment.into());
        }
        let commands = accept_transfer(&mut tree, &child, &parent, "chance-2", full);
        let continuation = if full { &child } else { &parent };
        // A salvaged transfer already applied its notification and files, so the
        // target is released ahead of the discarded candidate's session cleanup.
        assert_eq!(
            matches!(commands.first(), Some(AgentCommand::CancelAcceptance { branch_id, .. }) if branch_id == continuation),
            !full
        );
        assert_eq!(tree.authority_branch_id(), Some("authority"));
        assert!(!tree.chances["chance-1"].stage.is_terminal());
        assert!(matches!(
            tree.chances["chance-2"].stage,
            ChanceStage::Accepted(_)
        ));
        assert_eq!(tree.branches[continuation].environment_id(), Some("B"));
        assert_eq!(
            tree.branch_proposal(continuation).unwrap().payload,
            Some(json!("ancestor guess"))
        );
        assert_eq!(tree.branches[&descendant].environment_id(), Some("D"));
        assert_eq!(tree.branches[&descendant].status.is_live_candidate(), full);
        if full {
            assert_eq!(tree.branches[&parent].environment_id(), Some("C"));
            assert!(tree.has_live_environment_dependents(&parent));
        }
        let release = commands.iter().find(|cmd| matches!(cmd, AgentCommand::CancelAcceptance { branch_id, .. } if branch_id == continuation)).unwrap();
        applied(&mut tree, release);
        if outer_accepts {
            accept_transfer(&mut tree, continuation, "authority", "chance-1", true);
            if full {
                assert_eq!(
                    tree.acceptance_target(&tree.branches[&descendant]),
                    Some(child.as_str())
                );
            }
            assert_eq!(tree.authority_branch_id(), Some(continuation.as_str()));
            assert_eq!(tree.branches[continuation].environment_id(), Some("A"));
            assert_eq!(tree.branches["authority"].environment_id(), Some("B"));
            assert!(matches!(
                tree.chances["chance-1"].stage,
                ChanceStage::Accepted(_)
            ));
        } else {
            tree.discard_candidate(
                continuation,
                DiscardedReason::MatchRejected,
                "outer Proposal rejected",
            )
            .unwrap();
            assert_eq!(tree.authority_branch_id(), Some("authority"));
            assert_eq!(tree.branches[continuation].status, BranchStatus::Discarded);
            assert_eq!(tree.branches[&descendant].status, BranchStatus::Discarded);
        }
    }
}

#[test]
fn yield_preserves_active_work_and_task_end_discards_candidate() {
    let (mut tree, candidate, _) = nested_tree();
    tree.record_authority_outcome("chance-1", json!("different result"), None).unwrap();
    tree.chance_mut("chance-1").unwrap().tool_continuation_pending = true;
    tree.handle_message(AgentMessage::ActionStarted {
        task_id: "task-1".into(), branch_id: candidate.clone(), action_id: "verify".into(),
        action_kind: ActionKind::ToolExecution, name: "bash".into(), arguments: json!({"command":"pytest"}), parent_action_id: None, checkpoint: None, timestamp_ms: 10,
    }).unwrap();
    let mut actions = ControlActions::default();
    tree.schedule(ControlOperation::Dispose("authority".into(), vec![candidate.clone()]), &mut actions);
    let id = actions.operations[0].0;
    let delivery = tree.complete_work(id, Ok(single_dispose(&candidate, ValidationOutcome {
        compatible: false,
        verdict: "incompatible".into(),
        policy_error: None,
        validated_at_ms: None, validation_duration_ms: None,
        intent: DispositionIntent::Yield(partial_disposition(json!({"intent":"Yield", "results":[]}))),
        audit: None,
    }))).unwrap();
    assert!(matches!(delivery.commands.as_slice(), [AgentCommand::ResolvePending { branch_id, outcome: Some(outcome), .. }]
        if branch_id == "authority" && outcome["phase"] == "continue"));
    assert!(tree.branches[&candidate].yielded);
    assert_eq!(tree.branches[&candidate].status, BranchStatus::Running);
    assert!(
        tree.branches[&candidate]
            .active_actions
            .contains_key("verify")
    );
    assert!(!tree.can_promote(&candidate, true));
    assert!(!tree.candidate_due(&candidate));

    tree.finish_task();
    let actions = tree.progress(&RuntimeCapabilities::default()).unwrap();
    assert!(actions.commands.iter().any(|command| matches!(command, AgentCommand::Discard { branch_id, .. } if branch_id == &candidate)));
    assert_eq!(tree.branches[&candidate].status, BranchStatus::Discarded);
    assert!(!tree.task_writers_drained());
}

#[test]
fn cross_boundary_tool_reuse_yields_then_salvages() {
    use crate::protocol::contract::Acceptance;

    let (mut tree, candidate, _) = nested_tree();
    tree.bind_environment(&candidate, "candidate-env".into()).unwrap();
    tree.record_authority_outcome("chance-1", json!("mismatched T1"), None).unwrap();
    tree.chance_mut("chance-1").unwrap().tool_continuation_pending = true;
    let verdict = |intent| ValidationOutcome {
        compatible: false, verdict: "incompatible".into(), policy_error: None, validated_at_ms: None,
        validation_duration_ms: None, intent, audit: None,
    };
    complete_match_and_dispose(&mut tree, &candidate, "incompatible",
        verdict(DispositionIntent::Yield(partial_disposition(json!({"results":[]})))));
    assert!(tree.branches[&candidate].yielded);
    for source in ["source-2", "source-3"] {
        tree.handle_message(AgentMessage::ActionFinished {
            task_id: "task-1".into(), branch_id: candidate.clone(), action_id: source.into(),
            action_kind: ActionKind::ToolExecution, status: ActionStatus::Succeeded,
            result: json!({"tool_name":"read", "content":source}), evidence: None, timestamp_ms: 2,
        }).unwrap();
    }
    for (i, model, source, target) in [(2, "model-2", "source-2", "target-2"), (3, "model-3", "source-3", "target-3")] {
        tree.handle_message(AgentMessage::ActionStarted {
            task_id: "task-1".into(), branch_id: "authority".into(), action_id: model.into(),
            action_kind: ActionKind::ModelInference, name: "model".into(), arguments: json!({}), parent_action_id: None, checkpoint: None, timestamp_ms: i,
        }).unwrap();
        tree.handle_message(AgentMessage::ActionFinished {
            task_id: "task-1".into(), branch_id: "authority".into(), action_id: model.into(),
            action_kind: ActionKind::ModelInference, status: ActionStatus::Succeeded,
            result: json!({"tool_calls":[{"id":target,"name":"read"}]}),
            evidence: Some(json!({"arbitration_waiting":true})), timestamp_ms: i,
        }).unwrap();
        let mapping = ToolReuse {
            source_action_id: source.into(), target_action_id: target.into(), model_action_id: Some(model.into()),
            arguments: None, output_position: None,
        };
        assert!(tree.valid_tool_reuse(&tree.branches[&candidate], std::slice::from_ref(&mapping)));
        if i == 3 {
            assert!(!tree.valid_tool_reuse(&tree.branches[&candidate], &[ToolReuse {
                source_action_id: "source-2".into(), ..mapping.clone()
            }]));
        }
        let mut part = partial_disposition(json!({"results":[{"id":source,"files":[],"notification":"reused"}]}));
        part.reuse = Some(vec![mapping]);
        let actions = complete_match_and_dispose(&mut tree, &candidate, "compatible",
            verdict(if i == 2 { DispositionIntent::Yield(part) } else { DispositionIntent::Salvage(part) }));
        assert!(!actions.commands.iter().any(|cmd| matches!(cmd, AgentCommand::ResolvePending { operation_id, .. } if operation_id == model)));
        assert!(matches!(actions.commands.as_slice(), [AgentCommand::PrepareAcceptance { keep_candidate, .. }] if *keep_candidate == (i == 2)));
        applied(&mut tree, &actions.commands[0]);
        let suspend = work_matching(&mut tree, |op| matches!(op, ControlOperation::SuspendAcceptance(id) if id == &candidate));
        let prepare = tree.complete_work(suspend, Ok(ControlResult::Completed)).unwrap();
        applied(&mut tree, &prepare.commands[0]);
        let transfer = work_matching(&mut tree, |op| matches!(op, ControlOperation::Promote(id, _) if id == &candidate));
        let commit = tree.complete_work(transfer, Ok(ControlResult::Acceptance(Some(Acceptance::PartResults { results: vec![source.into()] }), None, None))).unwrap();
        assert!(matches!(commit.commands.as_slice(), [AgentCommand::Promote { part:true, reuse_tool_result:Some(reuse), .. }] if reuse[0]["target_action_id"] == target));
        let commands = applied(&mut tree, &commit.commands[0]);
        for cmd in &commands {
            if matches!(cmd, AgentCommand::CancelAcceptance { .. }) { applied(&mut tree, cmd); }
        }
        assert_eq!(tree.branches[&candidate].status.is_discarded(), i == 3);
        assert!(tree.branches[&candidate].reused_source_actions.contains("source-2"));
        assert!(tree.pending_tool_reuse.as_ref().unwrap().claimed_targets.contains(target));
        let resumed = tree.progress(&RuntimeCapabilities::default()).unwrap();
        assert_eq!(resumed.commands.iter().filter(|cmd| matches!(cmd, AgentCommand::ResolvePending { operation_id, outcome:Some(outcome), .. } if operation_id == model && outcome["phase"] == "continue")).count(), 1);
        assert!(tree.pending_tool_reuse.is_none());
    }
}

#[test]
fn cross_boundary_tool_reuse_empty_yield_keeps_stopped_candidate_and_releases_once() {
    for (waiting, same_boundary_chance) in [(false, false), (true, false), (true, true)] {
        let (mut tree, candidate, child) = nested_tree();
        tree.discard_candidate(&child, DiscardedReason::NotSelected, "unused").unwrap();
        tree.branch_mut(&candidate).unwrap().yielded = true;
        tree.record_authority_outcome("chance-1", json!("T1"), None).unwrap();
        tree.handle_message(AgentMessage::ActionFinished {
            task_id: "task-1".into(), branch_id: candidate.clone(), action_id: "source".into(),
            action_kind: ActionKind::ToolExecution, status: ActionStatus::Succeeded,
            result: json!({"tool_name":"read"}), evidence: None, timestamp_ms: 2,
        }).unwrap();
        tree.handle_message(AgentMessage::TurnCompleted { branch_id: candidate.clone() }).unwrap();
        assert!(tree.yield_candidate_stopped(&tree.branches[&candidate]));
        let model = "later-model";
        if same_boundary_chance {
            let chance = tree.admit_chance("authority", model, "model", Some("default".into()), json!({}), None, Some(3)).unwrap();
            tree.chance_mut(&chance).unwrap().speculation_kind = Some(ActionKind::ModelInference);
            tree.change_authority_state(&chance, AuthorityState::Fetching).unwrap();
        }
        let is_continue = |cmd: &&AgentCommand| matches!(cmd, AgentCommand::ResolvePending {
            operation_id, outcome: Some(outcome), ..
        } if operation_id == model && outcome["phase"] == "continue");
        tree.handle_message(AgentMessage::ActionStarted {
            task_id: "task-1".into(), branch_id: "authority".into(), action_id: model.into(),
            action_kind: ActionKind::ModelInference, name: "model".into(), arguments: json!({}), parent_action_id: None, checkpoint: None, timestamp_ms: 3,
        }).unwrap();
        let finished = tree.handle_message(AgentMessage::ActionFinished {
            task_id: "task-1".into(), branch_id: "authority".into(), action_id: model.into(),
            action_kind: ActionKind::ModelInference, status: ActionStatus::Succeeded,
            result: json!({"tool_calls":[{"id":"target","name":"bash"}]}),
            evidence: Some(json!({"arbitration_waiting":waiting})), timestamp_ms: 4,
        }).unwrap();
        assert!(!finished.iter().any(|cmd| is_continue(&cmd)));
        let capabilities = RuntimeCapabilities::default();
        let progress = tree.progress(&capabilities).unwrap();
        assert!(!progress.commands.iter().any(|cmd| is_continue(&cmd)));
        assert_eq!(tree.pending_tool_reuse.is_some(), waiting);
        let evaluation = progress.operations.iter().find_map(|(id, op)| matches!(op,
            ControlOperation::Match(branch) if branch == &candidate).then_some(*id));
        assert!(evaluation.is_some(), "stopped yielded candidate must run Match at stationary boundary");
        if let Some(id) = evaluation.filter(|_| waiting) {
            tree.complete_work(id, Ok(ControlResult::Match(MatchOutcome {
                verdict: "incompatible".into(), policy_error: None, reusable_tools: Vec::new(), salvageable_results: Vec::new(), details: Value::Null, audit: None,
                validated_at_ms: None, validation_duration_ms: None,
            }))).unwrap();
            let dispose = work_matching(&mut tree, |op| matches!(op,
                ControlOperation::Dispose(_, entries) if entries == std::slice::from_ref(&candidate)));
            tree.complete_work(dispose, Ok(single_dispose(&candidate, ValidationOutcome {
                compatible: false, verdict: "incompatible".into(), policy_error: None, validated_at_ms: None,
                validation_duration_ms: None,
                intent: DispositionIntent::Yield(partial_disposition(json!({"results":[]}))), audit: None,
            }))).unwrap();
            let resumed = tree.progress(&capabilities).unwrap();
            assert_eq!(resumed.commands.iter().filter(is_continue).count(), 1);
            assert!(tree.pending_tool_reuse.is_none());
            assert!(!tree.progress(&capabilities).unwrap().commands.iter().any(|cmd| is_continue(&cmd)));
            assert_eq!(tree.branches[&candidate].status, BranchStatus::Finished);
            assert!(!tree.candidate_due(&candidate));
        }
    }
}

#[test]
fn model_output_triggers_yield_once_even_when_policy_has_no_notification() {
    let (mut tree, candidate, _) = nested_tree();
    tree.branches.get_mut(&candidate).unwrap().yielded = true;
    tree.handle_message(AgentMessage::ActionFinished {
        task_id: "task-1".into(), branch_id: candidate.clone(), action_id: "model-output".into(),
        action_kind: ActionKind::ModelInference, status: ActionStatus::Succeeded,
        result: json!({"content": [{"type": "text", "text": "candidate answer"}]}),
        evidence: None, timestamp_ms: 11,
    }).unwrap();
    request_model_boundary(&mut tree);
    let capabilities = RuntimeCapabilities::default();
    let delivery = complete_match_and_dispose(&mut tree, &candidate, "incompatible", ValidationOutcome {
        compatible: false,
        verdict: "incompatible".into(),
        policy_error: None,
        validated_at_ms: None, validation_duration_ms: None,
        intent: DispositionIntent::Yield(partial_disposition(json!({"intent": "Yield", "results": []}))),
        audit: None,
    });
    assert!(delivery.commands.is_empty());
    assert!(delivery.records.is_empty());
    assert!(!tree.yield_pending(&candidate));
    let actions = tree.progress(&capabilities).unwrap();
    assert!(!actions.operations.iter().any(|(_, operation)|
        matches!(operation, ControlOperation::Match(id) if id == &candidate)));
    let (eval_id, _) = actions.operations.iter()
        .find(|(_, op)| matches!(op, ControlOperation::EvaluateBeforeAction(_)))
        .expect("Yield flush must schedule EvaluateBeforeAction for next-model");
    let resolved = tree.complete_work(*eval_id, Ok(ControlResult::BeforeAction(BeforeActionOutcome::Allow))).unwrap();
    assert!(resolved.commands.iter().any(|command|
        matches!(command, AgentCommand::ResolvePending { operation_id, .. } if operation_id == "next-model")));
}

fn request_model_boundary(tree: &mut SpeculativeTree) {
    let actions = tree.before_action(BeforeActionRequest {
        task_id: "task-1".into(),
        policy_digest: None,
        branch_id: "authority".into(),
        action_id: "next-model".into(),
        action_kind: ActionKind::ModelInference,
        name: "model".into(),
        arguments: json!({}),
        checkpoint: None,
        workspace: None,
        collect_yield: true,
        admit: false,
        timestamp_ms: 12,
    }).unwrap();
    assert!(actions.commands.is_empty());
}

#[test]
fn stopped_yield_candidate_batches_tools_at_the_authority_model_boundary() {
    check_stopped_yield_batch(false);
}

#[test]
fn stopped_yield_candidate_batches_tools_during_task_finish() {
    check_stopped_yield_batch(true);
}

fn check_stopped_yield_batch(finishing: bool) {
    let (mut tree, candidate, _) = nested_tree();
    tree.branches.get_mut(&candidate).unwrap().yielded = true;
    for (id, result) in [
        ("first", json!({"tool_name":"bash","content":[{"type":"text","text":"first"},{"type":"image"},{"type":"text","text":"output"}]})),
        ("second", json!({"tool_name":"bash","payload":"second output"})),
        ("third", json!({"tool_name":"bash","payload":"third output"})),
    ] {
        tree.handle_message(AgentMessage::ActionStarted {
            task_id: "task-1".into(), branch_id: candidate.clone(), action_id: id.into(),
            action_kind: ActionKind::ToolExecution, name: "bash".into(), arguments: json!({}), parent_action_id: None, checkpoint: None, timestamp_ms: 10,
        }).unwrap();
        tree.handle_message(AgentMessage::ActionFinished {
            task_id: "task-1".into(), branch_id: candidate.clone(), action_id: id.into(),
            action_kind: ActionKind::ToolExecution, status: ActionStatus::Succeeded,
            result, evidence: None, timestamp_ms: 11,
        }).unwrap();
        assert!(!tree.candidate_due(&candidate));
    }
    tree.branches.get_mut(&candidate).unwrap().execution_state.turn_active = false;
    assert!(!tree.candidate_due(&candidate));
    let mut actions = ControlActions::default();
    tree.schedule(ControlOperation::Dispose("authority".into(), vec![candidate.clone()]), &mut actions);
    let delivery = tree.complete_work(actions.operations[0].0, Ok(single_dispose(&candidate, ValidationOutcome {
        compatible: false,
        verdict: "incompatible".into(),
        policy_error: None,
        validated_at_ms: None, validation_duration_ms: None,
        intent: DispositionIntent::Salvage(partial_disposition(json!({"intent":"Salvage", "results":[{"id":"first", "files":[], "notification":"first output"}]}))),
        audit: None,
    }))).unwrap();
    assert!(delivery.commands.is_empty());
    if finishing {
        tree.finish_task();
    } else {
        request_model_boundary(&mut tree);
    }
    let capabilities = RuntimeCapabilities::default();
    let actions = tree.progress(&capabilities).unwrap();
    let match_id = actions.operations.iter().find(|(_, op)| matches!(op, ControlOperation::Match(id) if id == &candidate)).unwrap().0;
    assert!(!actions.commands.iter().any(|op| matches!(op, AgentCommand::ResolvePending { operation_id, .. } if operation_id == "next-model")));
    tree.complete_work(match_id, Ok(ControlResult::Match(MatchOutcome {
        verdict: "incompatible".into(),
        policy_error: None,
        reusable_tools: Vec::new(), salvageable_results: Vec::new(), details: Value::Null,
        audit: None,
        validated_at_ms: None,
        validation_duration_ms: None,
    }))).unwrap();
    let actions = tree.progress(&capabilities).unwrap();
    let dispose_id = actions.operations.iter().find(|(_, op)| matches!(op, ControlOperation::Dispose(_, entries) if entries.iter().any(|b| b == &candidate))).unwrap().0;
    let delivery = tree.complete_work(dispose_id, Ok(single_dispose(&candidate, ValidationOutcome {
        compatible: false,
        verdict: "incompatible".into(),
        policy_error: None,
        validated_at_ms: None, validation_duration_ms: None,
        intent: DispositionIntent::Salvage(partial_disposition(json!({"intent":"Salvage", "results":[
            {"id":"first", "files":[], "notification":"Tool reference\nfirst\noutput"},
            {"id":"second", "files":[], "notification":"Tool reference\nsecond…"},
            {"id":"third", "files":[], "notification":"Reference\nthird output"}
        ]}))),
        audit: None,
    }))).unwrap();
    let notices = &tree.branches["authority"].yielded_results;
    assert!(notices[0].get("notification").is_none());
    assert_eq!(notices[1]["notification"], "Tool reference\nsecond…");
    assert_eq!(notices[2]["notification"], "Reference\nthird output");
    assert!(matches!(delivery.commands.first(), Some(AgentCommand::ResolvePending { outcome: Some(outcome), .. })
        if outcome["results"].as_array().unwrap().iter().map(|result| result["id"].as_str().unwrap()).eq(["first", "second", "third"])));
    assert!(delivery.commands.iter().any(|command| matches!(command, AgentCommand::Discard { branch_id, .. }
        if branch_id == &candidate)));
    let mut release_cmds = delivery.commands.clone();
    if let Some((eval_id, _)) = delivery.operations.iter().find(|(_, op)| matches!(op, ControlOperation::EvaluateBeforeAction(_))) {
        release_cmds.extend(tree.complete_work(*eval_id, Ok(ControlResult::BeforeAction(BeforeActionOutcome::Allow))).unwrap().commands);
    }
    // The salvaged candidate was the last pending yield, so its discard flushes
    // Authority's parked model before_action in the same batch instead of waiting for the discard receipt.
    assert_eq!(release_cmds.iter().any(|command| matches!(command, AgentCommand::ResolvePending {
        operation_id, outcome: Some(outcome), .. }
        if operation_id == "next-model" && *outcome == json!({"phase":"execute", "speculation_skipped":true}))), !finishing);
    let actions = tree.progress(&capabilities).unwrap();
    assert!(!actions.commands.iter().any(|command| matches!(command, AgentCommand::ResolvePending { operation_id, .. }
        if operation_id == "next-model")));
    assert!(!tree.candidate_due(&candidate));
}

#[test]
fn abstaining_model_chance_releases_authority_after_yield() {
    let (mut tree, candidate, _) = nested_tree();
    tree.branches.get_mut(&candidate).unwrap().yielded = true;
    tree.handle_message(AgentMessage::ActionStarted {
        task_id: "task-1".into(), branch_id: candidate.clone(), action_id: "read".into(),
        action_kind: ActionKind::ToolExecution, name: "read".into(), arguments: json!({}), parent_action_id: None, checkpoint: None, timestamp_ms: 10,
    }).unwrap();
    tree.handle_message(AgentMessage::ActionFinished {
        task_id: "task-1".into(), branch_id: candidate.clone(), action_id: "read".into(),
        action_kind: ActionKind::ToolExecution, status: ActionStatus::Succeeded,
        result: json!("new output"), evidence: None, timestamp_ms: 11,
    }).unwrap();
    admit_before_action(&mut tree, "authority", "next-model", ActionKind::ModelInference, "model_inference", 12);
    let capabilities = RuntimeCapabilities::default();
    let actions = tree.progress(&capabilities).unwrap();
    assert!(!tree.chances.contains_key("chance-3"));
    assert!(actions.commands.is_empty());
    let match_id = actions.operations.iter().find(|(_, op)| matches!(op, ControlOperation::Match(id) if id == &candidate)).unwrap().0;
    tree.complete_work(match_id, Ok(ControlResult::Match(MatchOutcome {
        verdict: "incompatible".into(),
        policy_error: None,
        reusable_tools: Vec::new(), salvageable_results: Vec::new(), details: Value::Null,
        audit: None,
        validated_at_ms: None,
        validation_duration_ms: None,
    }))).unwrap();
    let actions = tree.progress(&capabilities).unwrap();
    let dispose_id = actions.operations.iter().find(|(_, op)| matches!(op, ControlOperation::Dispose(_, entries) if entries.iter().any(|b| b == &candidate))).unwrap().0;
    let delivery = tree.complete_work(dispose_id, Ok(single_dispose(&candidate, ValidationOutcome {
        compatible: false,
        verdict: "incompatible".into(),
        policy_error: None,
        validated_at_ms: None, validation_duration_ms: None,
        intent: DispositionIntent::Yield(partial_disposition(json!({"intent":"Yield", "results":[{"id":"read", "files":[], "notification":"new output"}]}))),
        audit: None,
    }))).unwrap();
    assert!(matches!(delivery.commands.as_slice(), [AgentCommand::ResolvePending { outcome: Some(outcome), .. }]
        if outcome["results"][0]["notification"] == "new output"));
    let flushed = tree.progress(&capabilities).unwrap();
    let (eval_id, _) = flushed.operations.iter().find(|(_, op)| matches!(op, ControlOperation::EvaluateBeforeAction(_)))
        .expect("Yield flush must schedule EvaluateBeforeAction for next-model");
    tree.complete_work(
        *eval_id,
        Ok(ControlResult::BeforeAction(BeforeActionOutcome::Admit { rule_name: "default".into() })),
    ).unwrap();
    let progressed = tree.progress(&capabilities).unwrap();
    assert!(progressed.commands.is_empty());
    assert!(tree.chances.contains_key("chance-3"));
    let mut actions = ControlActions::default();
    tree.schedule(ControlOperation::Select(vec!["chance-3".into()]), &mut actions);
    let selection = actions.operations[0].0;
    let actions = tree.complete_work(selection, Ok(ControlResult::Selected(vec!["chance-3".into()]))).unwrap();
    let prediction = actions.operations.iter().find(|(_, op)| matches!(op, ControlOperation::Predict(_))).unwrap().0;
    let mut actions = tree.complete_work(prediction, Ok(ControlResult::Abstain(None))).unwrap();
    actions.commands.extend(tree.progress(&capabilities).unwrap().commands);
    assert!(matches!(actions.commands.as_slice(), [AgentCommand::ResolvePending { operation_id, outcome: Some(outcome), .. }]
        if operation_id == "next-model" && *outcome == json!({"phase":"execute", "speculation_skipped":true})));
    assert!(tree.chances.get("chance-3").is_none_or(|chance| chance.wait.is_none()));
    tree.handle_message(AgentMessage::ActionStarted {
        task_id: "task-1".into(), branch_id: "authority".into(), action_id: "next-model".into(),
        action_kind: ActionKind::ModelInference, name: "model_inference".into(), arguments: json!({}), parent_action_id: None, checkpoint: None, timestamp_ms: 13,
    }).unwrap();
    tree.handle_message(AgentMessage::ActionFinished {
        task_id: "task-1".into(), branch_id: "authority".into(), action_id: "next-model".into(),
        action_kind: ActionKind::ModelInference, status: ActionStatus::Succeeded,
        result: json!("model output"), evidence: None, timestamp_ms: 14,
    }).unwrap();
    let actions = tree.progress(&capabilities).unwrap();
    assert!(!tree.chances.contains_key("chance-3"));
    assert!(!actions.commands.iter().any(|command| matches!(command,
        AgentCommand::ResolvePending { operation_id, .. } if operation_id == "next-model")));
}

#[test]
fn nested_transfer_uses_its_parent_outcome_and_progress() {
    let (mut tree, parent, child) = nested_tree();
    tree.record_authority_outcome("chance-1", json!("A result"), None)
        .unwrap();
    assert!(tree.candidate_outcome(&child).is_none());
    assert!(!tree.candidate_due(&child));
    tree.change_authority_state("chance-2", AuthorityState::Fetching)
        .unwrap();
    tree.handle_message(AgentMessage::ActionStarted {
        task_id: "task-1".into(),
        branch_id: parent.clone(),
        action_id: "op-2".into(),
        action_kind: ActionKind::ToolExecution,
        name: "tool".into(),
        arguments: json!({}), parent_action_id: None,
        checkpoint: None,
        timestamp_ms: 10,
    })
    .unwrap();
    tree.handle_message(AgentMessage::ActionFinished {
        task_id: "task-1".into(),
        branch_id: parent.clone(),
        action_id: "op-2".into(),
        action_kind: ActionKind::ToolExecution,
        status: ActionStatus::Succeeded,
        result: json!("B result"),
        evidence: Some(json!({"source":"B"})),
        timestamp_ms: 11,
    })
    .unwrap();
    assert_eq!(tree.candidate_outcome(&child), Some(&json!("B result")));
    assert_eq!(
        tree.candidate_evidence(&child),
        Some(&json!({"source":"B"}))
    );
    assert!(tree.candidate_due(&child));
    assert!(tree.acceptance_progress_compatible(&tree.branches[&child]));
    assert!(!tree.can_accept(&child, false, true));
    assert!(tree.can_accept(&child, true, true));
    tree.branch_mut(&child).unwrap().assumption_set[0].proposal_id = "different proposal".into();
    assert!(!tree.can_accept(&child, true, true));
    tree.branch_mut(&child).unwrap().assumption_set[0] =
        tree.branches[&parent].assumption_set[0].clone();
    admit(&mut tree, &parent, "later-tool");
    assert!(!tree.acceptance_progress_compatible(&tree.branches[&child]));
    assert!(!tree.can_accept(&child, true, true));
}

fn admit(tree: &mut SpeculativeTree, branch: &str, action: &str) -> String {
    admit_before_action(tree, branch, action, ActionKind::ToolExecution, "tool", 2);
    tree.chances
        .values()
        .find(|chance| chance.operation_id == action)
        .unwrap()
        .chance_id
        .clone()
}

#[test]
fn reattached_candidate_preserves_original_authority_fork_suffix() {
    let (mut tree, parent, _) = nested_tree();
    tree.metrics.push(crate::control_plane::policy::PolicyMetric::ActionWrites);
    tree.chances.get_mut("chance-1").unwrap().speculation_started_at_ms = Some(100);
    tree.branch_mut(&parent).unwrap().env_fork_started_at_ms = Some(100);
    tree.branch_mut(&parent).unwrap().yielded = true;
    tree.branch_mut(&parent).unwrap().execution_state.turn_active = true;

    // Authority writes a file between C1 (t=100) and C_next (t=200).
    tree.handle_message(AgentMessage::ActionStarted {
        task_id: "task-1".into(),
        branch_id: "authority".into(),
        action_id: "auth-write".into(),
        action_kind: ActionKind::ToolExecution,
        name: "edit".into(),
        arguments: json!({}), parent_action_id: None,
        checkpoint: None,
        timestamp_ms: 140,
    }).unwrap();
    tree.handle_message(AgentMessage::ActionFinished {
        task_id: "task-1".into(),
        branch_id: "authority".into(),
        action_id: "auth-write".into(),
        action_kind: ActionKind::ToolExecution,
        status: ActionStatus::Succeeded,
        result: json!({"tool_name": "edit", "payload": "ok"}),
        evidence: Some(json!({"action_writes": {"paths": ["/work/auth.py"], "truncated": false}})),
        timestamp_ms: 150,
    }).unwrap();

    admit_before_action(&mut tree, "authority", "op-next", ActionKind::ToolExecution, "tool", 200);
    let next = tree.chances.values().find(|c| c.operation_id == "op-next").unwrap().chance_id.clone();
    assert_eq!(tree.branches[&parent].chance_id.as_deref(), Some(next.as_str()));
    assert_eq!(tree.branches[&parent].env_fork_started_at_ms, Some(100));

    let suffix = crate::control_plane::coordination::extract_authority_suffix(
        &tree, Some(&next), Some("authority"), Some(&parent),
    );
    assert_eq!(
        suffix["action_writes"]["mounts"]["/work"],
        json!({"publish": true, "paths": ["/work/auth.py"]})
    );
}

#[test]
fn yielded_parent_reparents_nested_child_when_unclosed_writes_empty() {
    let (mut tree, b1, b2) = nested_tree();
    tree.metrics.push(crate::control_plane::policy::PolicyMetric::ActionWrites);
    tree.chances.get_mut("chance-1").unwrap().speculation_started_at_ms = Some(100);
    tree.chances.get_mut("chance-2").unwrap().speculation_started_at_ms = Some(120);
    tree.branch_mut(&b1).unwrap().env_fork_started_at_ms = Some(100);

    // B1 writes /work/a.py before C2 (t=110 <= 120), yields it, and stops.
    tree.handle_message(AgentMessage::ActionStarted {
        task_id: "task-1".into(),
        branch_id: b1.clone(),
        action_id: "b1-write".into(),
        action_kind: ActionKind::ToolExecution,
        name: "edit".into(),
        arguments: json!({}), parent_action_id: None,
        checkpoint: None,
        timestamp_ms: 105,
    }).unwrap();
    tree.handle_message(AgentMessage::ActionFinished {
        task_id: "task-1".into(),
        branch_id: b1.clone(),
        action_id: "b1-write".into(),
        action_kind: ActionKind::ToolExecution,
        status: ActionStatus::Succeeded,
        result: json!({"tool_name": "edit", "payload": "ok"}),
        evidence: Some(json!({"action_writes": {"paths": ["/work/a.py"], "truncated": false}})),
        timestamp_ms: 110,
    }).unwrap();
    {
        let b1_rec = tree.branch_mut(&b1).unwrap();
        b1_rec.yielded = true;
        b1_rec.yielded_action_ids.insert("b1-write".into());
        b1_rec.yielded_files.insert("/work/a.py".into());
        b1_rec.execution_state.turn_active = false;
    }

    admit_before_action(&mut tree, "authority", "op-next", ActionKind::ToolExecution, "tool", 200);
    let next = tree.chances.values().find(|c| c.operation_id == "op-next").unwrap().chance_id.clone();
    let b2_rec = &tree.branches[&b2];
    assert_eq!(b2_rec.parent_branch_id.as_deref(), Some("authority"));
    assert_eq!(b2_rec.chance_id.as_deref(), Some(next.as_str()));
    assert!(b2_rec.reattached);
    assert!(!b2_rec.yielded);
    assert_eq!(b2_rec.env_fork_started_at_ms, Some(100));
    assert!(b2_rec.unclosed_ancestor_writes.is_empty());
    assert_eq!(b2_rec.assumption_set.len(), 1);
    assert_eq!(b2_rec.assumption_set[0].chance_id, next);
}

#[test]
fn yielded_parent_carries_unclosed_writes_into_validation_and_forbids_promote() {
    let (mut tree, b1, b2) = nested_tree();
    tree.metrics.push(crate::control_plane::policy::PolicyMetric::ActionWrites);
    tree.chances.get_mut("chance-1").unwrap().speculation_started_at_ms = Some(100);
    tree.chances.get_mut("chance-2").unwrap().speculation_started_at_ms = Some(120);
    tree.branch_mut(&b1).unwrap().env_fork_started_at_ms = Some(100);
    // B2 is still running when B1 retires.
    tree.branch_mut(&b2).unwrap().execution_state.turn_active = true;

    // B1 writes /work/private.log before C2 and does NOT yield it.
    tree.handle_message(AgentMessage::ActionStarted {
        task_id: "task-1".into(),
        branch_id: b1.clone(),
        action_id: "b1-priv".into(),
        action_kind: ActionKind::ToolExecution,
        name: "bash".into(),
        arguments: json!({}), parent_action_id: None,
        checkpoint: None,
        timestamp_ms: 105,
    }).unwrap();
    tree.handle_message(AgentMessage::ActionFinished {
        task_id: "task-1".into(),
        branch_id: b1.clone(),
        action_id: "b1-priv".into(),
        action_kind: ActionKind::ToolExecution,
        status: ActionStatus::Succeeded,
        result: json!({"tool_name": "bash", "payload": "ok"}),
        evidence: Some(json!({"action_writes": {"paths": ["/work/private.log"], "truncated": false}})),
        timestamp_ms: 110,
    }).unwrap();
    {
        let b1_rec = tree.branch_mut(&b1).unwrap();
        b1_rec.yielded = true;
        b1_rec.yielded_action_ids.insert("b1-priv".into());
        b1_rec.execution_state.turn_active = false;
    }

    admit_before_action(&mut tree, "authority", "op-next", ActionKind::ToolExecution, "tool", 200);
    let next = tree.chances.values().find(|c| c.operation_id == "op-next").unwrap().chance_id.clone();
    let b2_rec = &tree.branches[&b2];
    assert_eq!(b2_rec.parent_branch_id.as_deref(), Some("authority"));
    assert_eq!(b2_rec.chance_id.as_deref(), Some(next.as_str()));
    assert!(tree.acceptance_target(b2_rec).is_none());
    assert!(b2_rec.unclosed_ancestor_writes.contains("/work/private.log"));

    let suffix = crate::control_plane::coordination::extract_authority_suffix(
        &tree, Some(&next), Some("authority"), Some(&b2),
    );
    assert_eq!(
        suffix["action_writes"]["mounts"]["/work"],
        json!({"publish": true, "paths": ["/work/private.log"]})
    );
}

#[test]
fn retired_yielded_parent_is_discarded_on_progress_while_live_yield_survives() {
    let (mut tree, b1, b2) = nested_tree();
    tree.metrics.push(crate::control_plane::policy::PolicyMetric::ActionWrites);
    tree.chances.get_mut("chance-1").unwrap().speculation_started_at_ms = Some(100);
    tree.chances.get_mut("chance-2").unwrap().speculation_started_at_ms = Some(120);
    tree.branch_mut(&b1).unwrap().env_fork_started_at_ms = Some(100);

    // B1 runs 1 action, yields it, and stops (no undelivered actions left).
    tree.handle_message(AgentMessage::ActionStarted {
        task_id: "task-1".into(),
        branch_id: b1.clone(),
        action_id: "b1-step".into(),
        action_kind: ActionKind::ToolExecution,
        name: "read".into(),
        arguments: json!({}), parent_action_id: None,
        checkpoint: None,
        timestamp_ms: 105,
    }).unwrap();
    tree.handle_message(AgentMessage::ActionFinished {
        task_id: "task-1".into(),
        branch_id: b1.clone(),
        action_id: "b1-step".into(),
        action_kind: ActionKind::ToolExecution,
        status: ActionStatus::Succeeded,
        result: json!({"tool_name": "read", "payload": "ok"}),
        evidence: Some(json!({"action_writes": {"paths": [], "truncated": false}})),
        timestamp_ms: 110,
    }).unwrap();
    {
        let b1_rec = tree.branch_mut(&b1).unwrap();
        b1_rec.yielded = true;
        b1_rec.yielded_action_ids.insert("b1-step".into());
        b1_rec.execution_state.turn_active = false;
    }

    admit_before_action(&mut tree, "authority", "op-next", ActionKind::ToolExecution, "tool", 200);
    let actions = tree.progress(&RuntimeCapabilities::default()).unwrap();
    assert!(actions.commands.iter().any(|cmd| matches!(cmd, AgentCommand::Discard { branch_id, .. } if branch_id == &b1)));
    assert_eq!(tree.branches[&b1].status, BranchStatus::Discarded);
    assert_eq!(tree.pending_candidates(), vec![b2.clone()]);
}

#[test]
fn mount_partitioned_writes_and_reads_attribute_nested_submounts_and_omit_empty_mounts() {
    use crate::protocol::contract::IsolatedPathSpec;
    let mut tree = tree();
    tree.execution_id = "task-mounts".into();
    tree.metrics.push(crate::control_plane::policy::PolicyMetric::ActionWrites);
    tree.metrics.push(crate::control_plane::policy::PolicyMetric::ActionReads);
    tree.set_isolated_mounts(&[
        IsolatedPathSpec { path: "/workspace".into(), target: None, publish: true },
        IsolatedPathSpec { path: "/host/subcache".into(), target: Some("/workspace/cache".into()), publish: false },
        IsolatedPathSpec { path: "/tmp".into(), target: None, publish: false },
        IsolatedPathSpec { path: "/home/u/.config".into(), target: None, publish: false },
    ]);
    tree.create_authority("authority", "").unwrap();
    tree.handle_message(AgentMessage::BranchStarted { branch_id: "authority".into() }).unwrap();

    tree.handle_message(AgentMessage::ActionStarted {
        task_id: "task-mounts".into(),
        branch_id: "authority".into(),
        action_id: "act-1".into(),
        action_kind: ActionKind::ToolExecution,
        name: "bash".into(),
        arguments: json!({"command": "cargo build"}), parent_action_id: None,
        checkpoint: None,
        timestamp_ms: 10,
    }).unwrap();
    tree.handle_message(AgentMessage::ActionFinished {
        task_id: "task-mounts".into(),
        branch_id: "authority".into(),
        action_id: "act-1".into(),
        action_kind: ActionKind::ToolExecution,
        status: ActionStatus::Succeeded,
        result: json!({"tool_name": "bash", "payload": "ok"}),
        evidence: Some(json!({
            "action_writes": {
                "paths": [
                    "/workspace/target/app",
                    "/workspace/cache/index.bin",
                    "/tmp/rustc_abc/rmeta"
                ],
                "truncated": false
            },
            "action_reads": {
                "paths": [
                    "/workspace/src/main.rs",
                    "/workspace/cache/meta",
                    "/etc/hosts"
                ],
                "dir_listings": ["/workspace/src"],
                "truncated": false
            }
        })),
        timestamp_ms: 20,
    }).unwrap();

    let auth = &tree.branches["authority"];
    let writes_json = auth.progress.action_writes_json();
    assert_eq!(
        writes_json,
        json!({
            "mounts": {
                "/tmp": { "publish": false, "paths": ["/tmp/rustc_abc/rmeta"] },
                "/workspace": { "publish": true, "paths": ["/workspace/target/app"] },
                "/workspace/cache": { "publish": false, "paths": ["/workspace/cache/index.bin"] }
            },
            "by_action": [
                {
                    "action_id": "act-1",
                    "mounts": {
                        "/tmp": { "paths": ["/tmp/rustc_abc/rmeta"] },
                        "/workspace": { "paths": ["/workspace/target/app"] },
                        "/workspace/cache": { "paths": ["/workspace/cache/index.bin"] }
                    },
                    "truncated": false
                }
            ],
            "truncated": false
        })
    );

    let reads_json = auth.progress.action_reads_json();
    assert_eq!(
        reads_json,
        json!({
            "mounts": {
                "/workspace": {
                    "publish": true,
                    "paths": ["/workspace/src/main.rs"],
                    "dir_listings": ["/workspace/src"]
                },
                "/workspace/cache": {
                    "publish": false,
                    "paths": ["/workspace/cache/meta"]
                }
            },
            "by_action": [
                {
                    "action_id": "act-1",
                    "mounts": {
                        "/workspace": {
                            "paths": ["/workspace/src/main.rs"],
                            "dir_listings": ["/workspace/src"]
                        },
                        "/workspace/cache": {
                            "paths": ["/workspace/cache/meta"]
                        }
                    },
                    "truncated": false
                }
            ],
            "truncated": false
        })
    );

    let (published, all) = auth.progress.action_write_selection("act-1").unwrap().unwrap();
    assert_eq!(published, BTreeSet::from(["/workspace/target/app".to_owned()]));
    assert_eq!(
        all,
        BTreeSet::from([
            "/tmp/rustc_abc/rmeta".to_owned(),
            "/workspace/cache/index.bin".to_owned(),
            "/workspace/target/app".to_owned(),
        ])
    );
}

#[test]
fn ephemeral_unclosed_ancestor_writes_allow_promote_iff_descendant_reads_disjoint() {
    use crate::protocol::contract::IsolatedPathSpec;
    let setup = |b2_read_path: &str| {
        let (mut tree, b1, b2) = nested_tree();
        tree.metrics.push(crate::control_plane::policy::PolicyMetric::ActionWrites);
        tree.metrics.push(crate::control_plane::policy::PolicyMetric::ActionReads);
        tree.set_isolated_mounts(&[
            IsolatedPathSpec { path: "/work".into(), target: None, publish: true },
            IsolatedPathSpec { path: "/tmp".into(), target: None, publish: false },
        ]);
        tree.chances.get_mut("chance-1").unwrap().speculation_started_at_ms = Some(100);
        tree.chances.get_mut("chance-2").unwrap().speculation_started_at_ms = Some(120);
        tree.branch_mut(&b1).unwrap().env_fork_started_at_ms = Some(100);

        // B1 writes /tmp/out.json (publish: false) before C2 and yields only its stdout (files: []).
        tree.handle_message(AgentMessage::ActionStarted {
            task_id: "task-1".into(),
            branch_id: b1.clone(),
            action_id: "b1-tmp".into(),
            action_kind: ActionKind::ToolExecution,
            name: "bash".into(),
            arguments: json!({}), parent_action_id: None,
            checkpoint: None,
            timestamp_ms: 105,
        }).unwrap();
        tree.handle_message(AgentMessage::ActionFinished {
            task_id: "task-1".into(),
            branch_id: b1.clone(),
            action_id: "b1-tmp".into(),
            action_kind: ActionKind::ToolExecution,
            status: ActionStatus::Succeeded,
            result: json!({"tool_name": "bash", "payload": "ok"}),
            evidence: Some(json!({
                "action_writes": {"paths": ["/tmp/out.json"], "truncated": false},
                "action_reads": {"paths": [], "truncated": false}
            })),
            timestamp_ms: 110,
        }).unwrap();
        {
            let b1_rec = tree.branch_mut(&b1).unwrap();
            b1_rec.yielded = true;
            b1_rec.yielded_action_ids.insert("b1-tmp".into());
            b1_rec.execution_state.turn_active = false;
        }

        // B2 performs a tracked read of `b2_read_path`.
        tree.handle_message(AgentMessage::ActionStarted {
            task_id: "task-1".into(),
            branch_id: b2.clone(),
            action_id: "b2-read".into(),
            action_kind: ActionKind::ToolExecution,
            name: "bash".into(),
            arguments: json!({}), parent_action_id: None,
            checkpoint: None,
            timestamp_ms: 125,
        }).unwrap();
        tree.handle_message(AgentMessage::ActionFinished {
            task_id: "task-1".into(),
            branch_id: b2.clone(),
            action_id: "b2-read".into(),
            action_kind: ActionKind::ToolExecution,
            status: ActionStatus::Succeeded,
            result: json!({"tool_name": "bash", "payload": "ok"}),
            evidence: Some(json!({
                "action_writes": {"paths": [], "truncated": false},
                "action_reads": {"paths": [b2_read_path], "truncated": false}
            })),
            timestamp_ms: 130,
        }).unwrap();

        admit_before_action(&mut tree, "authority", "op-next", ActionKind::ToolExecution, "tool", 200);
        let next = tree.chances.values().find(|c| c.operation_id == "op-next").unwrap().chance_id.clone();
        (tree, b2, next)
    };

    // Case 1: B2 read /work/lib.rs (disjoint from U_eph = {/tmp/out.json}) -> Promote IS allowed!
    let (tree_disjoint, b2_disjoint, next_disjoint) = setup("/work/lib.rs");
    let rec_disjoint = &tree_disjoint.branches[&b2_disjoint];
    assert!(rec_disjoint.unclosed_ancestor_writes.published.is_empty());
    assert!(rec_disjoint.unclosed_ancestor_writes.ephemeral.contains("/tmp/out.json"));
    assert_eq!(tree_disjoint.acceptance_target(rec_disjoint), Some("authority"));
    let suffix = crate::control_plane::coordination::extract_authority_suffix(
        &tree_disjoint, Some(&next_disjoint), Some("authority"), Some(&b2_disjoint),
    );
    assert_eq!(
        suffix["action_writes"]["mounts"]["/tmp"],
        json!({"publish": false, "paths": ["/tmp/out.json"]})
    );

    // Case 2: B2 read /tmp/out.json (overlaps U_eph) -> Promote is FORBIDDEN!
    let (tree_overlap, b2_overlap, _) = setup("/tmp/out.json");
    let rec_overlap = &tree_overlap.branches[&b2_overlap];
    assert!(rec_overlap.unclosed_ancestor_writes.ephemeral.contains("/tmp/out.json"));
    assert_eq!(tree_overlap.acceptance_target(rec_overlap), None);
}

#[test]
fn stopped_candidate_yield_preserves_state_for_cross_boundary_tool_reuse_and_frees_active_slot() {
    use crate::protocol::contract::Acceptance;

    let mut tree = tree();
    tree.execution_id = "task-1".into();
    tree.bind_local_policy("test-policy", [("default".into(), Default::default())].into());
    tree.create_authority("authority", "").unwrap();
    tree.handle_message(AgentMessage::BranchStarted { branch_id: "authority".into() }).unwrap();

    // Authority starts a slow tool (e.g. 60s pytest) and admits a chance.
    admit_before_action(&mut tree, "authority", "auth-pytest", ActionKind::ToolExecution, "bash", 10);
    let chance = "chance-1";
    let AgentCommand::StartCandidate { branch_id: child, .. } = tree
        .start_candidate(chance, json!({"kind": "tool_result", "payload": "ok"}))
        .unwrap()
    else {
        unreachable!()
    };
    tree.handle_message(AgentMessage::BranchStarted { branch_id: child.clone() }).unwrap();
    tree.bind_environment(&child, "candidate-env".into()).unwrap();
    tree.branch_mut(&child).unwrap().execution_state.turn_active = true;
    assert_eq!(tree.active_candidates(), vec![child.clone()]);

    // Candidate finishes two read-only tools (grep, read) quickly, then stops at ExtentReached.
    let grep_args = json!({"pattern": "AssertionError"});
    let read_args = json!({"path": "src/lib.rs"});
    for (aid, name, args, ts) in [
        ("cand-grep", "grep", &grep_args, 15_u64),
        ("cand-read", "read", &read_args, 20_u64),
    ] {
        tree.handle_message(AgentMessage::ActionStarted {
            task_id: "task-1".into(),
            branch_id: child.clone(),
            action_id: aid.into(),
            action_kind: ActionKind::ToolExecution,
            name: name.into(),
            arguments: args.clone(),
            parent_action_id: None,
            checkpoint: None,
            timestamp_ms: ts,
        }).unwrap();
        tree.handle_message(AgentMessage::ActionFinished {
            task_id: "task-1".into(),
            branch_id: child.clone(),
            action_id: aid.into(),
            action_kind: ActionKind::ToolExecution,
            status: ActionStatus::Succeeded,
            result: json!({"is_error": false, "tool_name": name, "arguments": args, "output": "ok"}),
            evidence: Some(json!({"action_writes": {"paths": [], "truncated": false}})),
            timestamp_ms: ts + 1,
        }).unwrap();
    }
    tree.branch_mut(&child).unwrap().status = BranchStatus::Blocked(BlockedReason::ExtentReached);

    // Stopped candidate no longer occupies an active concurrency slot, yet remains yield_eligible.
    assert!(tree.is_candidate_finished(&tree.branches[&child]));
    assert!(tree.yield_eligible(&tree.branches[&child]));
    assert!(tree.active_candidates().is_empty());
    assert_eq!(tree.pending_candidates(), vec![child.clone()]);

    // Authority's slow tool finishes; at this boundary authority has not emitted next tool calls yet.
    tree.record_authority_outcome(chance, json!({"exit_code": 1}), None).unwrap();
    let actions = complete_match_and_dispose(
        &mut tree,
        &child,
        "incompatible",
        ValidationOutcome {
            compatible: false,
            verdict: "incompatible".into(),
            policy_error: None,
            validated_at_ms: Some(60),
            validation_duration_ms: None,
            intent: DispositionIntent::Yield(partial_disposition(json!({"results": []}))),
            audit: None,
        },
    );
    assert!(!actions.commands.iter().any(|c| matches!(c, AgentCommand::Discard { branch_id, .. } if branch_id == &child)));
    assert_eq!(tree.branches[&child].status, BranchStatus::Blocked(BlockedReason::ExtentReached));
    assert!(tree.branches[&child].yielded);

    // Subsequent progress ticks before authority's ModelInference completes must keep the stopped branch alive.
    let idle = tree.progress(&RuntimeCapabilities::default()).unwrap();
    assert!(!idle.commands.iter().any(|c| matches!(c, AgentCommand::Discard { branch_id, .. } if branch_id == &child)));
    assert_eq!(tree.branches[&child].status, BranchStatus::Blocked(BlockedReason::ExtentReached));
    assert!(tree.active_candidates().is_empty());

    // Two consecutive authority ModelInference turns consume `cand-grep` then `cand-read` via Yield.
    let cases = [
        ("auth-model-1", "auth-grep", "grep", &grep_args, "cand-grep", 65_u64, true),
        ("auth-model-2", "auth-read", "read", &read_args, "cand-read", 75_u64, false),
    ];
    for (model_id, target_id, tool_name, args, source_id, ts, expect_alive_after) in cases {
        tree.handle_message(AgentMessage::ActionStarted {
            task_id: "task-1".into(),
            branch_id: "authority".into(),
            action_id: model_id.into(),
            action_kind: ActionKind::ModelInference,
            name: "model".into(),
            arguments: json!({}),
            parent_action_id: None,
            checkpoint: None,
            timestamp_ms: ts,
        }).unwrap();
        tree.handle_message(AgentMessage::ActionFinished {
            task_id: "task-1".into(),
            branch_id: "authority".into(),
            action_id: model_id.into(),
            action_kind: ActionKind::ModelInference,
            status: ActionStatus::Succeeded,
            result: json!({"tool_calls": [{"id": target_id, "name": tool_name, "arguments": args}]}),
            evidence: Some(json!({"arbitration_waiting": true})),
            timestamp_ms: ts + 5,
        }).unwrap();
        assert!(tree.cross_boundary_tool_reuse_due(&tree.branches[&child]));

        let mut part = partial_disposition(json!({"results": []}));
        part.reuse = Some(vec![ToolReuse {
            source_action_id: source_id.into(),
            target_action_id: target_id.into(),
            model_action_id: Some(model_id.into()),
            arguments: None,
            output_position: None,
        }]);
        let start = complete_match_and_dispose(
            &mut tree,
            &child,
            "incompatible",
            ValidationOutcome {
                compatible: false,
                verdict: "incompatible".into(),
                policy_error: None,
                validated_at_ms: Some(ts + 6),
                validation_duration_ms: None,
                intent: DispositionIntent::Yield(part),
                audit: None,
            },
        );
        assert!(matches!(start.commands.as_slice(), [AgentCommand::PrepareAcceptance { keep_candidate: true, .. }]));
        applied(&mut tree, &start.commands[0]);
        let suspend = work_matching(&mut tree, |op| matches!(op, ControlOperation::SuspendAcceptance(id) if id == &child));
        let prepare = tree.complete_work(suspend, Ok(ControlResult::Completed)).unwrap();
        applied(&mut tree, &prepare.commands[0]);
        let transfer = work_matching(&mut tree, |op| matches!(op, ControlOperation::Promote(id, _) if id == &child));
        let commit = tree.complete_work(transfer, Ok(ControlResult::Acceptance(
            Some(Acceptance::PartResults { results: vec![source_id.into()] }),
            None,
            None,
        ))).unwrap();
        assert!(matches!(
            commit.commands.as_slice(),
            [AgentCommand::Promote { part: true, reuse_tool_result: Some(reuse), .. }]
                if reuse[0]["target_action_id"] == target_id
        ), "unexpected commit commands: {:?}", commit.commands);
        let commands = applied(&mut tree, &commit.commands[0]);
        for cmd in &commands {
            if matches!(cmd, AgentCommand::CancelAcceptance { .. }) {
                applied(&mut tree, cmd);
            }
        }

        let resumed = tree.progress(&RuntimeCapabilities::default()).unwrap();
        if expect_alive_after {
            assert!(!resumed.commands.iter().any(|c| matches!(c, AgentCommand::Discard { branch_id, .. } if branch_id == &child)));
            assert_eq!(tree.branches[&child].status, BranchStatus::Blocked(BlockedReason::ExtentReached));
            assert!(tree.has_reusable_tool_assets(&tree.branches[&child]));
            assert!(tree.active_candidates().is_empty());
        } else {
            assert!(!tree.has_reusable_tool_assets(&tree.branches[&child]));
            assert!(resumed.commands.iter().any(|c| matches!(c, AgentCommand::Discard { branch_id, .. } if branch_id == &child)));
            assert_eq!(tree.branches[&child].status, BranchStatus::Discarded);
        }
    }
}

#[test]
fn stopped_candidate_without_reusable_tools_is_not_yield_eligible_and_discards_on_yield() {
    let mut tree = tree();
    tree.execution_id = "task-1".into();
    tree.bind_local_policy("test-policy", [("default".into(), Default::default())].into());
    tree.create_authority("authority", "").unwrap();
    tree.handle_message(AgentMessage::BranchStarted { branch_id: "authority".into() }).unwrap();

    admit_before_action(&mut tree, "authority", "auth-op", ActionKind::ToolExecution, "bash", 10);
    let AgentCommand::StartCandidate { branch_id: child, .. } = tree
        .start_candidate("chance-1", json!({"kind": "tool_result", "payload": "ok"}))
        .unwrap()
    else {
        unreachable!()
    };
    tree.handle_message(AgentMessage::BranchStarted { branch_id: child.clone() }).unwrap();

    // Candidate finishes its turn with no reusable tool executions.
    tree.branch_mut(&child).unwrap().status = BranchStatus::Finished;
    tree.branch_mut(&child).unwrap().execution_state.turn_active = false;

    assert!(tree.is_candidate_finished(&tree.branches[&child]));
    assert!(!tree.has_reusable_tool_assets(&tree.branches[&child]));
    assert!(!tree.yield_eligible(&tree.branches[&child]));
    assert!(tree.active_candidates().is_empty());

    tree.record_authority_outcome("chance-1", json!({"exit_code": 1}), None).unwrap();
    let actions = complete_match_and_dispose(
        &mut tree,
        &child,
        "incompatible",
        ValidationOutcome {
            compatible: false,
            verdict: "incompatible".into(),
            policy_error: None,
            validated_at_ms: Some(30),
            validation_duration_ms: None,
            intent: DispositionIntent::Yield(partial_disposition(json!({"results": []}))),
            audit: None,
        },
    );
    assert!(actions.commands.iter().any(|c| matches!(c, AgentCommand::Discard { branch_id, .. } if branch_id == &child)));
    assert_eq!(tree.branches[&child].status, BranchStatus::Discarded);
}
