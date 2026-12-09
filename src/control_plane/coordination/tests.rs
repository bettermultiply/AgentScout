
use super::*;

use crate::control_plane::gateway::agent::protocol::{BlockedReason, BranchRole, CommandOperation, CommandStatus};
use crate::control_plane::speculative_tree::{
    AuthorityState, BranchDispositionOutcome, ChanceStage, DispositionIntent, MatchOutcome,
    ValidationOutcome,
};

fn single_dispose(branch_id: &str, outcome: ValidationOutcome) -> ControlResult {
    ControlResult::Dispositions(vec![BranchDispositionOutcome {
        branch_id: branch_id.to_owned(),
        outcome,
    }])
}
use crate::control_plane::gateway::runtime::ControlSession;
use crate::control_plane::policy::CompiledPolicy;
use crate::protocol::contract::{
    AdapterMessage, ControlMessage, EnvironmentState, OperationResult, ResultStatus,
    RuntimeCapabilities,
};
use crate::protocol::transport;
use std::net::TcpListener;
use std::time::Duration;

struct NoRuntime;

impl Runtime for NoRuntime {
    fn call(&self, _: &str, _: Operation) -> io::Result<OperationResult> {
        panic!("unexpected Runtime call")
    }

    fn drain_events(&self) -> Vec<crate::protocol::contract::Event> {
        Vec::new()
    }
}

fn task() -> (SpeculativeTree, tempfile::TempDir) {
    let root = tempfile::tempdir().unwrap();
    let mut tree = SpeculativeTree::with_workspace("agent", root.path()).unwrap();
    std::fs::create_dir_all(tree.workspace()).unwrap();
    tree.set_execution_id(String::new()).unwrap();
    tree.bind_local_policy("test-policy", [("default".into(), Default::default())].into());
    tree.create_authority("authority", "").unwrap();
    tree.bind_environment("authority", "runtime-authority".into()).unwrap();
    tree.handle_message(AgentMessage::BranchStarted {
        branch_id: "authority".into(),
    })
    .unwrap();
    (tree, root)
}

fn waiting() -> AgentMessage {
    AgentMessage::SpeculativeAdmissionRequest {
        task_id: String::new(),
        policy_digest: Some("test-policy".into()), rule_name: Some("default".into()),
        parent_action_id: None,
        action_kind: crate::control_plane::gateway::agent::protocol::ActionKind::ToolExecution,
        branch_id: "authority".into(),
        action_id: "op".into(),
        name: "tool".into(),
        arguments: json!({}),
        checkpoint: None,
        timestamp_ms: 0,
    }
}

fn observations(tree: &mut SpeculativeTree) -> Vec<crate::control_plane::observation::ObservationContent> {
    use crate::control_plane::speculative_tree::TreeEvent;
    tree.drain_events().into_iter().filter_map(|event| match event {
        TreeEvent::Observation(content) => Some(content),
        _ => None,
    }).collect()
}

#[test]
fn task_end_payload_orders_actions_and_bounds_large_facts() {
    use crate::control_plane::gateway::agent::protocol::{ActionKind, ActionStatus};
    let (mut tree, dir) = task();
    tree.task_end_trace = Some(Default::default());
    let path = dir.path().join("policy.yaml");
    std::fs::write(dir.path().join("entry.py"), "# fixture\n").unwrap();
    std::fs::write(&path, "version: 1\nlanguage: python\nfiles: [entry.py]\nselect: {max_active_candidates: 1}\nrebalance: false\nrules: []\n").unwrap();
    let policy = PolicyEngine::default().compile(&path).unwrap();
    let long = "长".repeat(1000);
    for (action_id, at) in [("a-late", 20), ("z-early", 10)] {
        tree.handle_message(AgentMessage::ActionFinished {
            task_id: tree.execution_id().into(), branch_id: "authority".into(),
            action_id: action_id.into(), action_kind: ActionKind::ToolExecution,
            status: ActionStatus::Succeeded, timestamp_ms: at,
            result: json!({"arguments": {"text": long}, "payload": long}), evidence: None,
        }).unwrap();
    }
    let chance = tree.admit_chance("authority", "op", "tool", Some("example".into()), json!({}), None, None).unwrap();
    tree.record_authority_outcome(&chance, json!(long), None).unwrap();
    let archived = tree.chances.remove(&chance).unwrap();
    let trace = tree.task_end_trace.as_mut().unwrap();
    trace.chances.insert(chance.clone(), archived.task_end_summary());
    trace.settlements.insert(chance.clone(), vec![json!({"disposition":"Salvage","time_saved_ms":-2,"cost_saved":0.01})]);
    let payload = context::task_end(&tree, &policy, 5, "task prompt".into(), "failed", Some("materialization failed"));
    assert_eq!(payload["task"]["outcome"], "failed");
    assert_eq!(payload["task"]["reason"], "materialization failed");
    assert_eq!(payload["task"]["user_task"]["prompts"][0], "task prompt");
    assert_eq!(payload["authority_actions"][0]["action_id"], "z-early");
    for field in ["arguments", "result"] {
        let truncated = payload["authority_actions"][0][field].as_str().unwrap();
        assert!(truncated.contains('长') && truncated.len() <= 1024);
    }
    let speculation = &payload["speculations"][0];
    assert_eq!(speculation["chance_id"], chance);
    assert_eq!(speculation["disposition"], "Salvage");
    assert_eq!(speculation["settlements"][0]["time_saved_ms"], -2);
    assert!(speculation["real_result"].as_str().unwrap().len() <= 1024);
    assert!(payload["meta"]["workspace"].is_string());
}

#[test]
fn declarative_select_runs_without_python_and_custom_select_is_capped() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("policy.yaml");
    std::fs::write(root.path().join("decisions.py"), r#"
def rebalance(data, *, policy_config, capabilities):
    return []

def select(data, *, policy_config, capabilities):
    assert [c['rule_name'] for c in data['pending_chances']] == ['default', 'other', 'default']
    assert data['context']['scheduling']['active_candidate_count'] == 1
    return [c['chance_id'] for c in reversed(data['pending_chances'])]
"#).unwrap();
    let (mut tree, _workspace) = task();
    tree.speculative_admission(waiting()).unwrap();
    let AgentCommand::StartCandidate { branch_id, .. } =
        tree.start_candidate("chance-1", json!("guess")).unwrap()
    else { unreachable!() };
    for (id, parent, rule, timestamp) in [
        ("chance-session-2", branch_id.as_str(), "default", 3),
        ("chance-session-3", "authority", "other", 2),
        ("chance-session-10", "authority", "default", 1),
    ] {
        let mut chance = tree.chances["chance-1"].clone();
        chance.chance_id = id.into();
        chance.parent_branch_id = parent.into();
        chance.rule_name = Some(rule.into());
        chance.speculation_started_at_ms = Some(timestamp);
        chance.stage = ChanceStage::Pending;
        tree.chances.insert(id.into(), chance);
    }
    let ids = ["chance-session-10", "chance-session-3", "chance-session-2"].map(str::to_owned);
    let coordinator = SpeculationCoordinator::default();
    let compiler = PolicyEngine::default();
    let no_python = PolicyEngine::new(root.path().join("no-python"), Duration::from_secs(1)).unwrap();
    for (select, expected) in [
        ("{max_active_candidates: 0}", vec![]),
        ("{max_active_candidates: 3}", vec!["chance-session-3", "chance-session-10"]),
        ("{max_active_candidates: 3, order: fifo}", vec!["chance-session-2", "chance-session-3"]),
        ("{file: decisions.py, function: select, max_active_candidates: 2}", vec!["chance-session-10"]),
    ] {
        std::fs::write(&path, format!("version: 1\nlanguage: python\nfiles: [decisions.py]\nselect: {select}\nrebalance: {{file: decisions.py, function: rebalance}}\nrules: []\n")).unwrap();
        let policy = compiler.compile(&path).unwrap();
        let engine = if select.contains("function") {
            &compiler
        } else {
            &no_python
        };
        let operation = SpeculationCoordinator::prepare(
            &tree,
            &policy,
            &RuntimeCapabilities::default(),
            &ControlOperation::Select(ids.to_vec()),
        )
        .unwrap();
        let ControlResult::Selected(selected) = coordinator
            .perform(&policy, engine, &NoRuntime, operation)
            .unwrap()
        else {
            panic!("Select result expected")
        };
        assert_eq!(selected, expected);
    }
}

#[test]
fn held_authority_prediction_failure_or_abstention_releases_tool_and_model_once() {
    use crate::control_plane::gateway::agent::protocol::{ActionKind, ActionStatus};
    for kind in [ActionKind::ToolExecution, ActionKind::ModelInference] {
        for failure in [false, true] {
            let (mut tree, _root) = task();
            let mut message = waiting();
            if let AgentMessage::SpeculativeAdmissionRequest { action_kind, .. } = &mut message { *action_kind = kind; }
            tree.speculative_admission(message).unwrap();
            let select = tree
                .progress(&RuntimeCapabilities::default())
                .unwrap()
                .operations[0]
                .0;
            let predict = tree
                .complete_work(select, Ok(ControlResult::Selected(vec!["chance-1".into()])))
                .unwrap()
                .operations[0]
                .0;
            let actions = tree
                .complete_work(
                    predict,
                    if failure {
                        Err("predict failed".into())
                    } else {
                        Ok(ControlResult::Abstain(None))
                    },
                )
                .unwrap();
            assert!(matches!(actions.commands.as_slice(), [AgentCommand::ResolvePending { operation_id, outcome: Some(value), .. }]
                if operation_id == "op" && *value == json!({"phase":"execute", "speculation_skipped":true})));
            assert!(matches!(tree.chances["chance-1"].stage, ChanceStage::Discarded(_)));
            assert_eq!(tree.chances["chance-1"].authority, AuthorityState::NotRequested);
            assert!(!tree.chance_waiting_live(&tree.chances["chance-1"]));

            let status = if kind == ActionKind::ToolExecution { ActionStatus::Failed } else { ActionStatus::Succeeded };
            let result = json!({"output":"action output"});
            let commands = tree.handle_message(AgentMessage::ActionFinished {
                task_id: String::new(),
                branch_id: "authority".into(),
                action_id: "op".into(),
                action_kind: kind,
                status,
                result: result.clone(),
                evidence: None,
                timestamp_ms: 1,
            }).unwrap();
            assert!(commands.is_empty());
            let fact = &tree.branches["authority"].action_facts["op"];
            assert_eq!(fact.status, status);
            assert_eq!(fact.result.as_ref(), Some(&result));
            assert!(tree.progress(&RuntimeCapabilities::default()).unwrap().commands.is_empty());
            assert!(!tree.chances.contains_key("chance-1"));
        }
    }
}

#[test]
fn held_authority_candidate_can_be_validated_without_parent_result() {
    use crate::control_plane::gateway::agent::protocol::{ActionKind, ActionStatus};
    for kind in [ActionKind::ToolExecution, ActionKind::ModelInference] {
        let (mut tree, _root) = task();
        let mut message = waiting();
        if let AgentMessage::SpeculativeAdmissionRequest { action_kind, .. } = &mut message { *action_kind = kind; }
        tree.speculative_admission(message).unwrap();
        tree.change_chance_stage("chance-1", ChanceStage::Running, "selected")
            .unwrap();
        let command = if kind == ActionKind::ModelInference {
            tree.create_candidate("chance-1", &json!({"model":"fake"}))
        } else {
            tree.start_candidate("chance-1", json!("guess"))
        }
        .unwrap();
        let AgentCommand::StartCandidate { branch_id, .. } = command else {
            unreachable!()
        };
        tree.handle_message(AgentMessage::BranchStarted {
            branch_id: branch_id.clone(),
        })
        .unwrap();
        if kind == ActionKind::ModelInference {
            assert!(
                !tree.candidate_due(&branch_id),
                "unfinished alternate model is not a Proposal"
            );
            tree.handle_message(AgentMessage::ActionStarted {
                task_id: String::new(),
                branch_id: branch_id.clone(),
                action_id: "op".into(),
                action_kind: kind,
                parent_action_id: None,
                name: "model".into(),
                arguments: json!({}), semantics: Vec::new(),
                checkpoint: None,
                timestamp_ms: 1,
            })
            .unwrap();
            tree.handle_message(AgentMessage::ActionFinished {
                task_id: String::new(),
                branch_id: branch_id.clone(),
                action_id: "op".into(),
                action_kind: kind,
                status: ActionStatus::Succeeded,
                result: json!({"tool_calls":[]}),
                evidence: None,
                timestamp_ms: 2,
            })
            .unwrap();
            tree.handle_message(AgentMessage::TurnCompleted { branch_id: branch_id.clone() }).unwrap();
        }
        let launch = tree.progress(&RuntimeCapabilities::default()).unwrap().operations.into_iter().find(|(_, work)| matches!(work, ControlOperation::Launch(_))).unwrap().0;
        tree.complete_work(launch, Ok(ControlResult::Launch(false))).unwrap();
        assert!(tree.candidate_due(&branch_id), "{kind:?} candidate stalled with authority held");
        tree.handle_message(AgentMessage::BranchFailed {
            branch_id,
            reason: "candidate execution failed".into(),
        }).unwrap();
        let actions = tree.progress(&RuntimeCapabilities::default()).unwrap();
        assert_eq!(actions.commands.iter().filter(|command| matches!(command,
            AgentCommand::ResolvePending { outcome: Some(value), .. }
            if value["phase"] == "execute")).count(), 1);
        assert!(!tree.progress(&RuntimeCapabilities::default()).unwrap().commands.iter()
            .any(|command| matches!(command, AgentCommand::ResolvePending { .. })));
    }
}

#[test]
fn held_authority_launch_modes_promote_or_fallback_once() {
    use crate::control_plane::gateway::agent::protocol::{ActionKind, ActionStatus};
    use crate::control_plane::policy::{Launch, LaunchMode};
    for kind in [ActionKind::ToolExecution, ActionKind::ModelInference] {
        for mode in [LaunchMode::Eager, LaunchMode::Lazy, LaunchMode::Absent] {
            let eager = mode == LaunchMode::Eager;
            for accepted in [false, true] {
                let (mut tree, _root) = task();
                tree.bind_local_policy("test-policy", [("default".into(), Launch::Builtin(mode))].into());
                let mut message = waiting();
                if let AgentMessage::SpeculativeAdmissionRequest { action_kind, .. } = &mut message { *action_kind = kind; }
                tree.speculative_admission(message).unwrap();
                tree.change_chance_stage("chance-1", ChanceStage::Running, "selected")
                    .unwrap();
                let command = if kind == ActionKind::ModelInference {
                    tree.create_candidate("chance-1", &json!({"model":"fake"}))
                } else {
                    tree.start_candidate("chance-1", json!("guess"))
                }
                .unwrap();
                let AgentCommand::StartCandidate { branch_id, .. } = command else {
                    unreachable!()
                };
                tree.bind_environment(&branch_id, "bound-child".into()).unwrap();
                tree.handle_message(AgentMessage::BranchStarted {
                    branch_id: branch_id.clone(),
                })
                .unwrap();
                if kind == ActionKind::ModelInference {
                    tree.handle_message(AgentMessage::ActionStarted {
                        task_id: String::new(),
                        branch_id: branch_id.clone(),
                        action_id: "op".into(),
                        action_kind: kind,
                        parent_action_id: None,
                        name: "model".into(),
                        arguments: json!({}), semantics: Vec::new(),
                        checkpoint: None,
                        timestamp_ms: 1,
                    })
                    .unwrap();
                    tree.handle_message(AgentMessage::ActionFinished {
                        task_id: String::new(),
                        branch_id: branch_id.clone(),
                        action_id: "op".into(),
                        action_kind: kind,
                        status: ActionStatus::Succeeded,
                        result: json!({"tool_calls":[]}),
                        evidence: None,
                        timestamp_ms: 2,
                    })
                    .unwrap();
                    tree.handle_message(AgentMessage::TurnCompleted { branch_id: branch_id.clone() }).unwrap();
                }
                let mut actions = tree.progress(&RuntimeCapabilities::default()).unwrap();
                let mut validation = None;
                for (id, work) in std::mem::take(&mut actions.operations) {
                    match work {
                        ControlOperation::Mark(_) => actions.commands.extend(tree.complete_work(id, Ok(ControlResult::Mark(None))).unwrap().commands),
                        ControlOperation::Match(ref branch) if branch == &branch_id => validation = Some(id),
                        ControlOperation::Rebalance => {
                            tree.complete_work(id, Ok(ControlResult::Rebalance(vec![]))).unwrap();
                        }
                        _ => panic!("unexpected work: {work:?}"),
                    }
                }
                let executes = |actions: &ControlActions| {
                    actions.commands.iter().filter(|c| matches!(c, AgentCommand::ResolvePending { outcome: Some(value), .. } if value["phase"] == "execute")).count()
                };
                assert_eq!(executes(&actions), usize::from(eager));
                assert_eq!(tree.chances["chance-1"].authority, if eager { AuthorityState::Fetching } else { AuthorityState::NotRequested });
                if eager { tree.record_authority_outcome("chance-1", json!("real"), None).unwrap(); }
                assert!(tree.candidate_due(&branch_id));
                if let Some(match_id) = validation {
                    tree.complete_work(
                        match_id,
                        Ok(ControlResult::Match(MatchOutcome {
                            verdict: if accepted { "compatible" } else { "incompatible" }.into(),
                            details: Value::Null,
                            audit: None,
                            validated_at_ms: Some(3),
                            validation_duration_ms: None,
                        })),
                    )
                    .unwrap();
                }
                let mut scheduled = ControlActions::default();
                tree.schedule(
                    ControlOperation::Dispose("chance-1".into(), vec![(branch_id.clone(), None)]),
                    &mut scheduled,
                );
                let dispose_id = scheduled.operations[0].0;
                let actions = tree
                    .complete_work(
                        dispose_id,
                        Ok(single_dispose(&branch_id, ValidationOutcome {
                            compatible: accepted,
                            verdict: if accepted {
                                "compatible"
                            } else {
                                "incompatible"
                            }
                            .into(),
                            validated_at_ms: Some(3), validation_duration_ms: None,
                            intent: DispositionIntent::LegacyPromote { notification: None },
                            audit: None,
                        })),
                    )
                    .unwrap();
                if accepted {
                    let promotion = actions
                        .operations
                        .iter()
                        .find(|(_, work)| matches!(work, ControlOperation::Promote(..)))
                        .unwrap()
                        .0;
                    let actions = tree
                        .complete_work(promotion, Ok(ControlResult::Completed))
                        .unwrap();
                    let command = actions
                        .commands
                        .iter()
                        .find(|c| matches!(c, AgentCommand::Promote { .. }))
                        .unwrap();
                    let AgentCommand::Promote {
                        command_id,
                        generation,
                        ..
                    } = command
                    else {
                        unreachable!()
                    };
                    let commands = tree
                        .handle_message(AgentMessage::CommandResult {
                            branch_id: branch_id.clone(),
                            command_id: command_id.clone(),
                            generation: *generation,
                            operation: CommandOperation::Promote,
                            operation_id: None,
                            status: CommandStatus::Applied,
                            reason: None,
                        })
                        .unwrap();
                    assert_eq!(
                        tree.authority_branch_id.as_deref(),
                        Some(branch_id.as_str())
                    );
                    assert!(commands.iter().any(|c| matches!(c, AgentCommand::Discard { branch_id, .. } if branch_id == "authority")));
                    assert!(!commands.iter().any(|c| matches!(c, AgentCommand::ResolvePending { .. })), "Promote must cancel parent, never inject candidate result");
                } else {
                    let actions = tree.progress(&RuntimeCapabilities::default()).unwrap();
                    assert_eq!(executes(&actions), usize::from(mode == LaunchMode::Lazy));
                    assert_eq!(actions.commands.iter().filter(|c| matches!(c, AgentCommand::Abort { .. })).count(), usize::from(mode == LaunchMode::Absent));
                    assert_eq!(executes(&tree.progress(&RuntimeCapabilities::default()).unwrap()), 0);
                }
            }
        }
    }
}

#[test]
fn select_result_cannot_select_a_chance_outside_original_request() {
    let (mut tree, _root) = task();
    tree.speculative_admission(waiting()).unwrap();
    let mut actions = ControlActions::default();
    tree.schedule(ControlOperation::Select(vec![]), &mut actions);
    let result = tree
        .complete_work(
            actions.operations[0].0,
            Ok(ControlResult::Selected(vec!["chance-1".into()])),
        )
        .unwrap();
    assert!(result.operations.is_empty());
    assert_eq!(tree.chances["chance-1"].stage, ChanceStage::Pending);
}

#[test]
fn rebalance_ignores_changed_branch_but_keeps_unrelated_result() {
    let (mut tree, _root) = task();
    tree.speculative_admission(waiting()).unwrap();
    let command = tree
        .start_candidate("chance-1", json!({"result": "x"}))
        .unwrap();
    let AgentCommand::StartCandidate { branch_id, .. } = command else {
        unreachable!()
    };
    tree.branches.get_mut(&branch_id).unwrap().status = BranchStatus::Running;
    let mut actions = ControlActions::default();
    tree.schedule(ControlOperation::Rebalance, &mut actions);
    tree.branches.get_mut("authority").unwrap().generation += 1;
    let completed = tree
        .complete_work(
            actions.operations[0].0,
            Ok(ControlResult::Rebalance(vec![(
                branch_id.clone(),
                "pause".into(),
            )])),
        )
        .unwrap();
    assert_eq!(completed.commands.len(), 1);
    // A transition back to the original value still invalidates the decision.
    tree.schedule(ControlOperation::Rebalance, &mut actions);
    tree.change_status(
        &branch_id,
        BranchStatus::Blocked(BlockedReason::Rebalanced),
        "test pause",
    )
    .unwrap();
    tree.change_status(&branch_id, BranchStatus::Running, "test resume")
        .unwrap();
    let completed = tree
        .complete_work(
            actions.operations[1].0,
            Ok(ControlResult::Rebalance(vec![(
                branch_id.clone(),
                "pause".into(),
            )])),
        )
        .unwrap();
    assert!(completed.commands.is_empty());

    tree.schedule(ControlOperation::Rebalance, &mut actions);
    tree.branch_mut(&branch_id).unwrap().generation += 1;
    let completed = tree
        .complete_work(
            actions.operations[2].0,
            Ok(ControlResult::Rebalance(vec![(branch_id, "pause".into())])),
        )
        .unwrap();
    assert!(completed.commands.is_empty());
}

#[test]
fn missing_materialization_authority_is_visible_and_retryable() {
    for missing in ["environment", "branch", "authority"] {
        let (mut tree, _root) = task();
        tree.finish_task();
        match missing {
            "environment" => tree.branches.get_mut("authority").unwrap().environment_id = None,
            "branch" => {
                tree.branches.remove("authority");
            }
            _ => tree.authority_branch_id = None,
        }
        assert!(tree.start_materialization().is_none());
        let (_, ready, result) = tree.finish_materialization(false).unwrap().unwrap();
        assert!(!ready);
        assert!(result.unwrap_err().contains("missing"));
        assert!(tree.start_materialization().is_none());
        assert!(
            tree.task_finishing(),
            "missing state cannot pretend publication succeeded"
        );
        tree.retry_materialization();
        tree.authority_branch_id = Some("authority".into());
        if missing == "branch" {
            continue;
        }
        tree.branches.get_mut("authority").unwrap().environment_id = Some("restored".into());
        assert_eq!(tree.start_materialization(), Some("restored".into()));
    }
}

#[test]
fn materialization_is_single_flight_and_waits_for_abort_receipt_before_next_task() {
    let (mut tree, _root) = task();
    tree.finish_task();
    assert!(tree.start_materialization().is_some());
    assert!(tree.start_materialization().is_none());
    let abort = tree.cancel_task(false).unwrap();
    assert_eq!(abort.len(), 1);
    assert!(tree.cancel_task(false).unwrap().is_empty());
    tree.queue_prompt("next task".into());
    assert!(tree.next_prompt().unwrap().is_none());
    // A Runtime result alone cannot release the task before Abort is applied.
    tree.materialized(Err("publication failed".into()));
    assert!(tree.finish_materialization(false).unwrap().is_none());
    let AgentCommand::Abort {
        command_id,
        generation,
        ..
    } = &abort[0]
    else {
        panic!("Abort expected")
    };
    tree.handle_message(AgentMessage::TurnCompleted {
        branch_id: "authority".into(),
    })
    .unwrap();
    assert!(tree.finish_materialization(false).unwrap().is_none());
    tree.handle_message(AgentMessage::CommandResult {
        branch_id: "authority".into(),
        command_id: command_id.clone(),
        generation: *generation,
        operation: CommandOperation::Abort,
        operation_id: None,
        status: CommandStatus::Applied,
        reason: None,
    })
    .unwrap();
    assert!(
        tree.finish_materialization(false)
            .unwrap()
            .unwrap()
            .2
            .is_err()
    );
    assert!(tree.task_finishing());
    assert!(tree.start_materialization().is_none());
    tree.retry_materialization();
    assert!(tree.start_materialization().is_some());
    // Shutdown while that retry is in flight records intent, not another call.
    assert!(tree.cancel_task(true).unwrap().is_empty());
    assert!(tree.start_materialization().is_none());
}

#[test]
fn shutdown_during_cleanup_does_not_materialize_a_failed_task_twice() {
    let (mut tree, _root) = task();
    tree.fail_task(true);
    let environment = tree.start_materialization().unwrap();
    tree.materialized(Ok(serde_json::from_value(json!({
        "request_id": "materialize",
        "environment_id": environment,
        "status": "completed",
        "can_accept_operations": true,
        "follow_up": [],
        "resources": [],
        "remaining": [],
        "filesystem": {"confirmation": {"published": true}}
    }))
    .unwrap()));
    let (cleanup_commands, _, result) = tree.finish_materialization(false).unwrap().unwrap();
    result.unwrap();
    let [
        AgentCommand::Cleanup {
            command_id,
            generation,
            ..
        },
    ] = cleanup_commands.as_slice()
    else {
        panic!("expected authority cleanup after publication");
    };
    tree.handle_message(AgentMessage::CommandResult {
        branch_id: "authority".into(),
        command_id: command_id.clone(),
        generation: *generation,
        operation: CommandOperation::Cleanup,
        operation_id: None,
        status: CommandStatus::Applied,
        reason: None,
    })
    .unwrap();
    let capabilities = RuntimeCapabilities {
        branch_environment: true,
        ..Default::default()
    };
    let cleanup = tree.progress(&capabilities).unwrap();
    let [(clean, ControlOperation::Cleanup(_))] = cleanup.operations.as_slice() else {
        panic!("expected environment cleanup");
    };

    // The external Shutdown arrives while the authority environment is being cleaned.
    let commands = tree.cancel_task(true).unwrap();
    for command in &commands {
        let AgentCommand::Abort {
            command_id,
            generation,
            ..
        } = command
        else {
            panic!("unexpected shutdown command: {command:?}");
        };
        tree.handle_message(AgentMessage::CommandResult {
            branch_id: "authority".into(),
            command_id: command_id.clone(),
            generation: *generation,
            operation: CommandOperation::Abort,
            operation_id: None,
            status: CommandStatus::Applied,
            reason: None,
        })
        .unwrap();
    }
    tree.complete_work(*clean, Ok(ControlResult::Completed))
        .unwrap();
    assert_eq!(
        tree.branches["authority"].execution_state.runtime,
        RuntimeExecutionState::Cleaned
    );

    assert_eq!(tree.start_materialization(), None);
    assert!(commands.is_empty());
    assert!(tree.cancel_task(false).unwrap().is_empty());
    assert!(tree.cancel_task(true).unwrap().is_empty());
    assert!(!tree.task_finishing());
    assert!(tree.shutdown_ready().unwrap());
}

#[test]
fn repeated_interrupt_does_not_start_another_turn() {
    use crate::control_plane::gateway::ui::Request;
    let (mut tree, _root) = task();
    let mut session = session::Session::new();
    assert!(
        session
            .request(&mut tree, Request::Interrupt)
            .unwrap()
            .commands
            .is_empty()
    );
    assert!(!tree.task_finishing());
    tree.continue_authority("work".into()).unwrap();
    assert!(
        !session
            .request(&mut tree, Request::Interrupt)
            .unwrap()
            .commands
            .is_empty()
    );
    assert!(
        session
            .request(&mut tree, Request::Interrupt)
            .unwrap()
            .commands
            .is_empty()
    );
    assert_eq!(session.input_sequence(), 0);
}

#[test]
fn follow_up_abort_preserves_input_queued_while_cancellation_drains() {
    let (mut tree, _root) = task();
    tree.continue_authority("work".into()).unwrap();
    tree.fail_task(false);
    tree.queue_prompt("next turn".into());
    assert!(tree.next_prompt().unwrap().is_none());
    let commands = tree.progress_cancellation().unwrap();
    assert!(matches!(commands.as_slice(), [AgentCommand::Abort { branch_id, .. }] if branch_id == "authority"));
    // An abort has been issued, but the submitted input must still be held.
    assert!(!tree.input_ready());
    tree.handle_message(AgentMessage::TurnCompleted { branch_id: "authority".into() }).unwrap();
    let AgentCommand::Abort { branch_id, command_id, generation } = commands.into_iter().next().unwrap() else { unreachable!() };
    tree.handle_message(AgentMessage::CommandResult {
        branch_id, command_id, generation, operation_id: None,
        operation: CommandOperation::Abort, status: CommandStatus::Applied, reason: None,
    }).unwrap();
    let environment = tree.start_materialization().unwrap();
    tree.materialized(Ok(serde_json::from_value(json!({
        "request_id": "materialize",
        "environment_id": environment,
        "status": "completed",
        "can_accept_operations": true,
        "follow_up": [],
        "resources": [],
        "remaining": [],
        "filesystem": {"confirmation": {"published": true}}
    })).unwrap()));
    tree.finish_materialization(false).unwrap().unwrap().2.unwrap();
    assert!(matches!(tree.next_prompt().unwrap(), Some(AgentCommand::Prompt { prompt, .. }) if prompt == "next turn"));
}

#[test]
fn prompt_during_shutdown_is_rejected() {
    use crate::control_plane::gateway::ui::Request;
    let (mut tree, _root) = task();
    let mut session = session::Session::new();
    tree.continue_authority("work".into()).unwrap();
    session.request(&mut tree, Request::Shutdown).unwrap();
    let actions = session.request(&mut tree, Request::Prompt { prompt: "too late".into() }).unwrap();
    assert!(actions.commands.is_empty());
    assert_eq!(session.input_sequence(), 1);
    assert!(session.input_error().is_some());
    assert!(!session.input_ready(&tree));
}

#[test]
fn promoting_branch_keeps_its_inflight_model_waiting_point_live() {
    use crate::control_plane::gateway::agent::protocol::{ActionKind, ActionStatus};
    let (mut tree, _root) = task();
    tree.speculative_admission(waiting()).unwrap();
    let AgentCommand::StartCandidate { branch_id, .. } =
        tree.start_candidate("chance-1", json!("guess")).unwrap()
    else {
        unreachable!()
    };
    tree.handle_message(AgentMessage::BranchStarted {
        branch_id: branch_id.clone(),
    })
    .unwrap();
    let mut model = waiting();
    if let AgentMessage::SpeculativeAdmissionRequest {
        branch_id: owner,
        action_id,
        action_kind,
        name,
        ..
    } = &mut model
    {
        *owner = branch_id.clone();
        *action_id = "inflight-model".into();
        *action_kind = ActionKind::ModelInference;
        *name = "model".into();
    }
    tree.speculative_admission(model).unwrap();
    tree.change_authority_state("chance-2", AuthorityState::Fetching)
        .unwrap();
    tree.branches.get_mut(&branch_id).unwrap().status = BranchStatus::Promoting;
    tree.sweep_chances(&mut crate::control_plane::speculative_tree::ControlActions::default()).unwrap();
    assert_eq!(
        tree.chances.get("chance-2").map(|chance| &chance.authority),
        Some(&AuthorityState::Fetching),
        "promotion must not invalidate or remove the in-flight waiting point"
    );
    tree.handle_message(AgentMessage::ActionFinished {
        task_id: String::new(),
        branch_id: branch_id.clone(),
        action_id: "inflight-model".into(),
        action_kind: ActionKind::ModelInference,
        status: ActionStatus::Succeeded,
        timestamp_ms: 1,
        result: json!({"tool_calls":[]}),
        evidence: None,
    })
    .unwrap();
    assert_eq!(tree.chances["chance-2"].authority, AuthorityState::Arrived);
    let actions = tree.progress(&RuntimeCapabilities::default()).unwrap();
    assert!(actions.commands.iter().any(|command| matches!(command, AgentCommand::ResolvePending { branch_id: owner, operation_id, outcome: Some(outcome), .. } if owner == &branch_id && operation_id == "inflight-model" && outcome["phase"] == "continue")));
}

#[test]
fn interrupt_invalidates_a_prediction_already_in_flight() {
    let (mut tree, _root) = task();
    tree.speculative_admission(waiting()).unwrap();
    let select = tree
        .progress(&RuntimeCapabilities::default())
        .unwrap()
        .operations[0]
        .0;
    let predict = tree
        .complete_work(select, Ok(ControlResult::Selected(vec!["chance-1".into()])))
        .unwrap()
        .operations[0]
        .0;
    tree.interrupt().unwrap();
    let actions = tree
        .complete_work(
            predict,
            Ok(ControlResult::Predictions(vec![json!({"payload":"guess"})])),
        )
        .unwrap();
    assert!(actions.operations.is_empty());
    assert_eq!(tree.branches.len(), 1);
}

#[test]
fn next_model_admission_does_not_expire_tool_validation() {
    let (mut tree, _root) = task();
    tree.speculative_admission(waiting()).unwrap();
    let AgentCommand::StartCandidate { branch_id, .. } = tree.start_candidate("chance-1", json!("guess")).unwrap() else { unreachable!() };
    let mut model = waiting();
    if let AgentMessage::SpeculativeAdmissionRequest { action_id, action_kind, name, .. } = &mut model {
        *action_id = "next-model".into();
        *action_kind = crate::control_plane::gateway::agent::protocol::ActionKind::ModelInference;
        *name = "model".into();
    }
    tree.speculative_admission(model).unwrap();
    assert!(!tree.authority_advanced_past(&tree.branches[&branch_id]));
}

#[test]
fn validation_cannot_promote_after_parent_enters_a_later_operation() {
    let (mut tree, _root) = task();
    tree.speculative_admission(waiting()).unwrap();
    let command = tree.start_candidate("chance-1", json!("guess")).unwrap();
    let AgentCommand::StartCandidate { branch_id, .. } = command else {
        unreachable!()
    };
    tree.handle_message(AgentMessage::BranchStarted {
        branch_id: branch_id.clone(),
    })
    .unwrap();
    tree.record_authority_outcome("chance-1", json!({"payload":"guess"}), None)
        .unwrap();
    let mut actions = ControlActions::default();
    tree.schedule(ControlOperation::Dispose("chance-1".into(), vec![(branch_id.clone(), None)]), &mut actions);
    let validation = actions.operations[0].0;
    let AgentMessage::SpeculativeAdmissionRequest {
        branch_id: parent,
        name: tool_name,
        arguments,
        checkpoint,
        ..
    } = waiting()
    else {
        unreachable!()
    };
    tree.speculative_admission(AgentMessage::SpeculativeAdmissionRequest {
        task_id: String::new(),
        policy_digest: Some("test-policy".into()), rule_name: Some("default".into()),
        parent_action_id: None,
        action_kind: crate::control_plane::gateway::agent::protocol::ActionKind::ToolExecution,
        branch_id: parent,
        action_id: "later".into(),
        name: tool_name,
        arguments,
        checkpoint,
        timestamp_ms: 0,
    })
    .unwrap();
    let actions = tree
        .complete_work(
            validation,
            Ok(single_dispose(&branch_id, ValidationOutcome {
                compatible: true,
                verdict: "compatible".into(),
                validated_at_ms: Some(123), validation_duration_ms: None,
                intent: DispositionIntent::LegacyPromote { notification: None },
                audit: None,
            })),
        )
        .unwrap();
    assert!(
        !actions
            .operations
            .iter()
            .any(|(_, work)| matches!(work, ControlOperation::Promote(..)))
    );
    assert!(actions.commands.iter().any(
        |command| matches!(command,AgentCommand::Discard {branch_id:id,..} if id==&branch_id)
    ));
}

#[test]
fn notification_reaches_agent_only_after_runtime_success_and_completion_is_consumed() {
    for success in [false, true] {
        let (mut tree, _root) = task();
        tree.speculative_admission(waiting()).unwrap();
        let AgentCommand::StartCandidate { branch_id, .. } =
            tree.start_candidate("chance-1", json!("guess")).unwrap()
        else {
            unreachable!()
        };
        tree.handle_message(AgentMessage::BranchStarted {
            branch_id: branch_id.clone(),
        })
        .unwrap();
        tree.bind_environment(&branch_id, "bound-child".into()).unwrap();
        tree.record_authority_outcome("chance-1", json!("real result"), None)
            .unwrap();
        let mut actions = ControlActions::default();
        tree.schedule(ControlOperation::Dispose("chance-1".into(), vec![(branch_id.clone(), None)]), &mut actions);
        let validation = actions.operations.pop().unwrap().0;
        let mut actions = tree
            .complete_work(
                validation,
                Ok(single_dispose(&branch_id, ValidationOutcome {
                    compatible: true,
                    verdict: "compatible".into(),
                    validated_at_ms: Some(123), validation_duration_ms: None,
                    intent: DispositionIntent::LegacyPromote { notification: Some("Policy text".into()) },
                    audit: None,
                })),
            )
            .unwrap();
        assert!(
            !actions
                .commands
                .iter()
                .any(|c| matches!(c, AgentCommand::Promote { .. }))
        );
        let promotion = actions.operations.pop().unwrap().0;
        let actions = tree
            .complete_work(
                promotion,
                if success {
                    Ok(ControlResult::Completed)
                } else {
                    Err("Runtime failed".into())
                },
            )
            .unwrap();
        let notices: Vec<_> = actions
            .commands
            .iter()
            .filter_map(|c| match c {
                AgentCommand::Promote { notification, .. } => Some(notification.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(
            notices,
            if success {
                vec![Some("Policy text".into())]
            } else {
                vec![]
            }
        );
        assert!(
            tree.complete_work(promotion, Ok(ControlResult::Completed))
                .unwrap()
                .commands
                .is_empty()
        );
        let observed = observations(&mut tree);
        use crate::control_plane::observation::ObservationContent;
        assert!(observed.iter().any(|event| matches!(event, ObservationContent::ChanceCreated { chance_id, speculation_started_at_ms: Some(0), .. } if chance_id == "chance-1")));
        let proposal_id = tree
            .branch_proposal(&branch_id)
            .unwrap()
            .proposal_id
            .clone();
        assert!(observed.iter().any(|event| matches!(event, ObservationContent::ProposalValidated { chance_id, proposal_id: id, validation_id, validated_at_ms: Some(123) } if chance_id == "chance-1" && id == &proposal_id && *validation_id == validation)));
        assert!(!observed.iter().any(|event| matches!(
            event,
            ObservationContent::ChanceStageChanged {
                stage: ChanceStage::Accepted(_),
                ..
            }
        )));
        if success {
            let (command_id, generation) = actions
                .commands
                .into_iter()
                .find_map(|command| match command {
                    AgentCommand::Promote {
                        command_id,
                        generation,
                        ..
                    } => Some((command_id, generation)),
                    _ => None,
                })
                .unwrap();
            tree.handle_message(AgentMessage::CommandResult {
                command_id,
                generation,
                branch_id: branch_id.clone(),
                operation_id: None,
                operation: CommandOperation::Promote,
                status: CommandStatus::Applied,
                reason: None,
            })
            .unwrap();
            assert!(observations(&mut tree).iter().any(
                |event| matches!(event, ObservationContent::ChanceStageChanged {
                    stage: ChanceStage::Accepted(id), validation_id: Some(id_of_validation), ..
                } if id == &proposal_id && *id_of_validation == validation)
            ));
        }
    }
}

#[test]
fn candidate_authority_outcome_is_bound_to_its_chance_not_latest_operation() {
    let (mut tree, _root) = task();
    let first = tree
        .admit_chance("authority", "first", "tool", Some("default".into()), json!({}), None, None)
        .unwrap();
    let AgentCommand::StartCandidate {
        branch_id: first_candidate,
        ..
    } = tree.start_candidate(&first, json!("first guess")).unwrap()
    else {
        unreachable!()
    };
    tree.record_authority_outcome(
        &first,
        json!({"actual":"first real"}),
        Some(json!({"evidence":"first"})),
    )
    .unwrap();
    let second = tree
        .admit_chance("authority", "second", "tool", Some("default".into()), json!({}), None, None)
        .unwrap();
    let AgentCommand::StartCandidate {
        branch_id: second_candidate,
        ..
    } = tree
        .start_candidate(&second, json!("second guess"))
        .unwrap()
    else {
        unreachable!()
    };
    tree.record_authority_outcome(
        &second,
        json!({"actual":"second real"}),
        Some(json!({"evidence":"second"})),
    )
    .unwrap();
    assert_eq!(
        tree.candidate_outcome(&first_candidate),
        Some(&json!({"actual":"first real"}))
    );
    assert_eq!(
        tree.candidate_evidence(&first_candidate),
        Some(&json!({"evidence":"first"}))
    );
    assert_eq!(
        tree.candidate_outcome(&second_candidate),
        Some(&json!({"actual":"second real"}))
    );
    assert_eq!(
        tree.candidate_evidence(&second_candidate),
        Some(&json!({"evidence":"second"}))
    );
}

#[test]
fn dispose_receives_authority_outcome_without_replacing_match_evidence() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(
        root.path().join("policy.yaml"),
        r#"
version: 1
language: python
files: [decisions.py]
select: {file: decisions.py, function: unused}
rebalance: {file: decisions.py, function: unused}
rules:
  - name: default
    admit: {include: []}
    extent: {file: decisions.py, function: unused}
    predict: {file: decisions.py, function: unused}
    launch: {file: decisions.py, function: unused}
    effect: {file: decisions.py, function: unused}
    match: {file: decisions.py, function: match_proposal, outcome: tool_output}
    dispose: {file: decisions.py, function: dispose, inputs: [context.authority_outcome]}
"#,
    )
    .unwrap();
    std::fs::write(
        root.path().join("decisions.py"),
        r#"
def unused(data, *, policy_config, capabilities):
    raise AssertionError("unexpected policy decision")
def match_proposal(data, *, policy_config, capabilities):
    assert data["evidence"] == {"verifier": "evidence"}
    return {"verdict": "compatible"}
def dispose(data, *, policy_config, capabilities):
    entry = data["candidates"][0]
    assert entry["match"]["verdict"] == "compatible"
    return {"dispositions": {entry["branch_id"]: {"actions": [{"intent": "Promote", "notification": data["context"]["authority_outcome"]["actual"]}]}}}
"#,
    )
    .unwrap();
    let policy = PolicyEngine::default()
        .compile(&root.path().join("policy.yaml"))
        .unwrap();
    let engine = PolicyEngine::default();
    let (mut tree, _workspace) = task();
    tree.speculative_admission(waiting()).unwrap();
    let AgentCommand::StartCandidate { branch_id, .. } =
        tree.start_candidate("chance-1", json!("guess")).unwrap()
    else {
        unreachable!()
    };
    tree.handle_message(AgentMessage::BranchStarted { branch_id: branch_id.clone() }).unwrap();
    tree.record_authority_outcome("chance-1", json!({"actual":"Policy authoritative text"}), Some(json!({"verifier":"evidence"}))).unwrap();
    let match_input = SpeculationCoordinator::prepare_match(
        &policy,
        &tree,
        &branch_id,
        tree.branch_proposal(&branch_id).unwrap(),
        "op",
        &json!({"verifier":"evidence"}),
        &json!({"actual":"Policy authoritative text"}),
    )
    .unwrap();
    let match_res = SpeculationCoordinator::default()
        .perform(&policy, &engine, &NoRuntime, controller::DispatchedOperation::Match(Box::new(match_input)))
        .unwrap();
    let mut scheduled = ControlActions::default();
    tree.schedule(ControlOperation::Match(branch_id.clone()), &mut scheduled);
    tree.complete_work(scheduled.operations[0].0, Ok(match_res)).unwrap();
    let dispose_input = SpeculationCoordinator::prepare_dispose(
        &policy,
        &tree,
        "chance-1",
        &[(branch_id.clone(), None)],
    )
    .unwrap();
    let result = SpeculationCoordinator::default()
        .perform_cohort_dispose(&policy, &engine, dispose_input)
        .unwrap()
        .pop()
        .unwrap()
        .outcome;
    assert!(result.compatible);
    assert_eq!(result.verdict.as_str(), "compatible");
    assert_eq!(result.intent, DispositionIntent::Promote {
        notification: Some("Policy authoritative text".into()),
    });
    assert!(result.validated_at_ms.is_some());
}

#[test]
fn match_and_dispose_receive_empty_unchanged_overlaps_without_path_intersection() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(
        root.path().join("policy.yaml"),
        r#"
version: 1
language: python
files: [decisions.py]
select: {file: decisions.py, function: unused}
rebalance: {file: decisions.py, function: unused}
rules:
  - name: default
    admit: {include: []}
    extent: {file: decisions.py, function: unused}
    predict: {file: decisions.py, function: unused}
    launch: {file: decisions.py, function: unused}
    effect: {file: decisions.py, function: unused}
    match: {file: decisions.py, function: match_proposal, outcome: tool_output, inputs: [context.unchanged_overlaps]}
    dispose: {file: decisions.py, function: dispose, inputs: [context.unchanged_overlaps]}
"#,
    )
    .unwrap();
    std::fs::write(
        root.path().join("decisions.py"),
        r#"
def unused(data, *, policy_config, capabilities):
    raise AssertionError("unexpected policy decision")
def match_proposal(data, *, policy_config, capabilities):
    assert data["context"]["unchanged_overlaps"] == {"files": [], "dirs": []}
    return {"verdict": "compatible"}
def dispose(data, *, policy_config, capabilities):
    entry = data["candidates"][0]
    assert entry["unchanged_overlaps"] == {"files": [], "dirs": []}
    return {"dispositions": {entry["branch_id"]: {"actions": [{"intent": "Promote"}]}}}
"#,
    )
    .unwrap();
    let policy = PolicyEngine::default()
        .compile(&root.path().join("policy.yaml"))
        .unwrap();
    let engine = PolicyEngine::default();
    let (mut tree, _workspace) = task();
    tree.speculative_admission(waiting()).unwrap();
    let AgentCommand::StartCandidate { branch_id, .. } =
        tree.start_candidate("chance-1", json!("guess")).unwrap()
    else {
        unreachable!()
    };
    tree.handle_message(AgentMessage::BranchStarted { branch_id: branch_id.clone() }).unwrap();
    tree.record_authority_outcome("chance-1", json!({"actual":"Policy authoritative text"}), Some(json!({"verifier":"evidence"}))).unwrap();
    let match_input = SpeculationCoordinator::prepare_match(
        &policy,
        &tree,
        &branch_id,
        tree.branch_proposal(&branch_id).unwrap(),
        "op",
        &json!({"verifier":"evidence"}),
        &json!({"actual":"Policy authoritative text"}),
    )
    .unwrap();
    let match_res = SpeculationCoordinator::default()
        .perform(&policy, &engine, &NoRuntime, controller::DispatchedOperation::Match(Box::new(match_input)))
        .expect("match should receive empty unchanged overlaps");
    let mut scheduled = ControlActions::default();
    tree.schedule(ControlOperation::Match(branch_id.clone()), &mut scheduled);
    tree.complete_work(scheduled.operations[0].0, Ok(match_res)).unwrap();
    let dispose_input = SpeculationCoordinator::prepare_dispose(
        &policy,
        &tree,
        "chance-1",
        &[(branch_id.clone(), None)],
    )
    .unwrap();
    let result = SpeculationCoordinator::default()
        .perform(
            &policy,
            &engine,
            &NoRuntime,
            controller::DispatchedOperation::Dispose(Box::new(dispose_input)),
        )
        .expect("settlement should receive empty unchanged overlaps");
    assert!(matches!(result, ControlResult::Dispositions(list)
        if list.len() == 1 && list[0].outcome.compatible && list[0].outcome.intent == DispositionIntent::Promote { notification: None }));
}

#[test]
fn match_decides_without_the_run_history_that_only_dispose_reads() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(
        root.path().join("policy.yaml"),
        r#"
version: 1
language: python
files: [decisions.py]
select: {file: decisions.py, function: unused}
rebalance: {file: decisions.py, function: unused}
rules:
  - name: default
    admit: {include: []}
    extent: {file: decisions.py, function: unused}
    predict: {file: decisions.py, function: unused, history: {mode: transcript_tail, max_entries: 30}}
    launch: {file: decisions.py, function: unused}
    effect: {file: decisions.py, function: unused}
    match: {file: decisions.py, function: match_proposal, outcome: tool_output}
    dispose: {file: decisions.py, function: dispose, history: {mode: transcript_tail, max_entries: 30}}
"#,
    )
    .unwrap();
    std::fs::write(
        root.path().join("decisions.py"),
        r#"
def unused(data, *, policy_config, capabilities):
    raise AssertionError("unexpected policy decision")
def match_proposal(data, *, policy_config, capabilities):
    assert "history" not in data["context"]
    assert "authority_observations" not in data["context"]
    return {"verdict": "compatible"}
def dispose(data, *, policy_config, capabilities):
    assert "history" in data["context"], list(data["context"].keys())
    assert "authority_observations" in data["context"], list(data["context"].keys())
    assert "candidate_execution" not in data["context"]
    entry = data["candidates"][0]
    return {"dispositions": {entry["branch_id"]: {"actions": [{"intent": "Promote"}]}}}
"#,
    )
    .unwrap();
    let policy = PolicyEngine::default()
        .compile(&root.path().join("policy.yaml"))
        .unwrap();
    let engine = PolicyEngine::default();
    let (mut tree, _workspace) = task();
    tree.speculative_admission(waiting()).unwrap();
    let AgentCommand::StartCandidate { branch_id, .. } =
        tree.start_candidate("chance-1", json!("guess")).unwrap()
    else {
        unreachable!()
    };
    tree.handle_message(AgentMessage::BranchStarted { branch_id: branch_id.clone() }).unwrap();
    tree.record_authority_outcome("chance-1", json!({"actual":"Policy authoritative text"}), Some(json!({"verifier":"evidence"}))).unwrap();
    let match_input = SpeculationCoordinator::prepare_match(
        &policy,
        &tree,
        &branch_id,
        tree.branch_proposal(&branch_id).unwrap(),
        "op",
        &json!({"verifier":"evidence"}),
        &json!({"actual":"Policy authoritative text"}),
    )
    .unwrap();
    let match_res = SpeculationCoordinator::default()
        .perform(&policy, &engine, &NoRuntime, controller::DispatchedOperation::Match(Box::new(match_input)))
        .unwrap();
    let mut scheduled = ControlActions::default();
    tree.schedule(ControlOperation::Match(branch_id.clone()), &mut scheduled);
    tree.complete_work(scheduled.operations[0].0, Ok(match_res)).unwrap();
    let dispose_input = SpeculationCoordinator::prepare_dispose(
        &policy,
        &tree,
        "chance-1",
        &[(branch_id.clone(), None)],
    )
    .unwrap();
    let result = SpeculationCoordinator::default()
        .perform_cohort_dispose(&policy, &engine, dispose_input)
        .unwrap()
        .pop()
        .unwrap()
        .outcome;
    assert_eq!(result.verdict.as_str(), "compatible");
}

#[test]
fn branch_cannot_be_archived_while_its_environment_is_still_being_created() {
    let (mut tree, _root) = task();
    let chance = tree
        .admit_chance("authority", "op", "tool", Some("default".into()), json!({}), None, None)
        .unwrap();
    let command = tree.start_candidate(&chance, json!("guess")).unwrap();
    let child = match &command {
        AgentCommand::StartCandidate { branch_id, .. } => branch_id.clone(),
        _ => unreachable!(),
    };
    tree.schedule(
        ControlOperation::Establish(Box::new(command)),
        &mut ControlActions::default(),
    );
    let cleanup = tree.begin_cleanup(&child).unwrap();
    let AgentCommand::Cleanup {
        command_id,
        generation,
        ..
    } = cleanup
    else {
        unreachable!()
    };
    tree.handle_message(AgentMessage::CommandResult {
        command_id,
        branch_id: child.clone(),
        operation_id: None,
        operation: CommandOperation::Cleanup,
        status: CommandStatus::Applied,
        generation,
        reason: None,
    })
    .unwrap();
    assert_eq!(tree.branches[&child].role, BranchRole::Candidate);
    assert!(!tree.evictable_branches().contains(&child));
}

#[test]
fn cancelled_creation_keeps_late_resource_for_cleanup() {
    let (mut tree, _root) = task();
    let chance = tree.admit_chance("authority", "op", "tool", Some("default".into()), json!({}), None, None).unwrap();
    let command = tree.start_candidate(&chance, json!("guess")).unwrap();
    let AgentCommand::StartCandidate { branch_id: child, .. } = &command else { unreachable!() };
    let child = child.clone();
    let mut scheduled = ControlActions::default();
    tree.schedule(ControlOperation::Establish(Box::new(command)), &mut scheduled);
    let mut session = session::Session::new();
    session
        .request(
            &mut tree,
            crate::control_plane::gateway::ui::Request::Shutdown,
        )
        .unwrap();
    let actions = tree
        .complete_work(
            scheduled.operations[0].0,
            Ok(ControlResult::Environment("late-resource".into(), None)),
        )
        .unwrap();
    assert_eq!(
        tree.branches[&child].environment_id.as_deref(),
        Some("late-resource")
    );
    assert!(
        !actions
            .commands
            .iter()
            .any(|c| matches!(c, AgentCommand::StartCandidate { .. }))
    );
    assert!(!tree.evictable_branches().contains(&child));
    let AgentCommand::Cleanup {
        command_id,
        generation,
        ..
    } = tree.begin_cleanup(&child).unwrap()
    else {
        unreachable!()
    };
    tree.handle_message(AgentMessage::CommandResult {
        command_id,
        branch_id: child.clone(),
        operation_id: None,
        operation: CommandOperation::Cleanup,
        status: CommandStatus::Applied,
        generation,
        reason: None,
    })
    .unwrap();
    let capabilities = RuntimeCapabilities {
        branch_environment: true,
        ..Default::default()
    };
    let progress = tree.progress(&capabilities).unwrap();
    let (cleanup, _) = progress.operations.iter().find(|(_, op)| matches!(op, ControlOperation::Cleanup(id) if id == &child)).expect("late resource must be cleaned");
    tree.complete_work(*cleanup, Ok(ControlResult::Completed)).unwrap();
    assert_eq!(tree.branches[&child].execution_state.runtime, RuntimeExecutionState::Cleaned);
}

#[test]
fn failed_delivery_uses_branch_failure_and_ignores_completed_start() {
    let (mut tree, _root) = task();
    let chance = tree.admit_chance("authority", "op", "tool", Some("default".into()), json!({}), None, None).unwrap();
    let command = tree.start_candidate(&chance, json!("guess")).unwrap();
    let AgentCommand::StartCandidate { branch_id: child, .. } = &command else { unreachable!() };
    let child = child.clone();
    let actions = tree.delivery_failed(&command, "disconnected".into()).unwrap();
    assert!(!actions.is_empty());
    assert!(tree.branches[&child].execution_state.failure.is_some());
    let authority = AgentCommand::StartBranch {
        branch_id: "authority".into(),
        environment_id: None,
        execution_access: None,
        role: BranchRole::Authority,
        workspace: "/tmp/fake".into(),
        prompt: String::new(),
    };
    // task() already consumed BranchStarted: a delayed send timeout is not a new failure.
    assert!(tree.delivery_failed(&authority, "receipt lost".into()).unwrap().is_empty());
    assert!(tree.authority_failure().is_none());
}

#[test]
fn failed_creation_preserves_runtime_identity_without_starting_candidate() {
    let (mut tree, _root) = task();
    let chance = tree
        .admit_chance("authority", "op", "tool", Some("default".into()), json!({}), None, None)
        .unwrap();
    let command = tree.start_candidate(&chance, json!("guess")).unwrap();
    let child = match &command {
        AgentCommand::StartCandidate { branch_id, .. } => branch_id.clone(),
        _ => unreachable!(),
    };
    let mut scheduled = ControlActions::default();
    tree.schedule(ControlOperation::Establish(Box::new(command)), &mut scheduled);
    let actions = tree
        .complete_work(
            scheduled.operations[0].0,
            Ok(ControlResult::EnvironmentFailed(
                "runtime-partial-child".into(),
                "launch failed".into(),
            )),
        )
        .unwrap();
    assert_eq!(
        tree.branches[&child].environment_id.as_deref(),
        Some("runtime-partial-child")
    );
    assert_eq!(
        tree.branches[&child].execution_state.runtime,
        RuntimeExecutionState::Failed
    );
    assert!(
        !actions
            .commands
            .iter()
            .any(|command| matches!(command, AgentCommand::StartCandidate { .. }))
    );
    let restored: SpeculativeTree =
        serde_json::from_value(serde_json::to_value(&tree).unwrap()).unwrap();
    assert_eq!(
        restored.branches[&child].environment_id,
        tree.branches[&child].environment_id
    );
}

#[test]
fn firecracker_style_capabilities_route_establish_through_branch_environment() {
    let (mut tree, _root) = task();
    let chance = tree
        .admit_chance("authority", "op", "tool", Some("default".into()), json!({}), None, None)
        .unwrap();
    let command = tree.start_candidate(&chance, json!("guess")).unwrap();
    let child = match &command {
        AgentCommand::StartCandidate { branch_id, .. } => branch_id.clone(),
        _ => unreachable!(),
    };
    let policy: CompiledPolicy = serde_json::from_value(json!({
        "source": "/fixture/policy.yaml",
        "definition": "",
        "runtime_config_path": null,
        "version": 1,
        "python": "test",
        "files": {},
        "runtime": null,
        "decisions": {},
        "rules": [],
        "requires": {},
        "digest": "test"
    }))
    .unwrap();

    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = server.local_addr().unwrap();
    let recorded = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let client_recorded = recorded.clone();
    let client = std::thread::spawn(move || {
        let (mut stream, _) = server.accept().unwrap();
        loop {
            match transport::read_message::<_, ControlMessage>(&mut stream).unwrap() {
                Some(ControlMessage::Request(request)) => {
                    client_recorded
                        .lock()
                        .unwrap()
                        .push((request.environment_id.clone(), request.operation.clone()));
                    let result = OperationResult {
                        execution_access: Some(crate::protocol::contract::ExecutionAccess {
                            transport: "unix-json-lines".into(),
                            address: "/fixture/runtime-command.sock".into(),
                            environment_id: "runtime-returned-child".into(),
                        }),
                        request_id: request.request_id.clone(),
                        environment_id: "runtime-returned-child".into(),
                        status: ResultStatus::Completed,
                        environment_state: Some(EnvironmentState::Available),
                        can_accept_operations: true,
                        follow_up: Vec::new(),
                        resources: Vec::new(),
                        remaining: Vec::new(),
                        backend_states: Vec::new(),
                        outputs: Vec::new(),
                        reason: None,
                        output: None,
                        filesystem: None,
                    };
                    transport::write_message(&mut stream, &AdapterMessage::Result(Box::new(result))).unwrap();
                }
                None => break,
            }
        }
    });
    let session = ControlSession::connect(&address.to_string()).unwrap();
    let capabilities = RuntimeCapabilities {
        branch_environment: true,
        ..RuntimeCapabilities::default()
    };
    let mut scheduled = ControlActions::default();
    tree.schedule(ControlOperation::Establish(Box::new(command.clone())), &mut scheduled);
    assert!(tree.branches[&child].environment_id.is_none());
    let operation = SpeculationCoordinator::prepare(
        &tree,
        &policy,
        &capabilities,
        &ControlOperation::Establish(Box::new(command)),
    )
    .unwrap();
    let result = SpeculationCoordinator::default()
        .perform(&policy, &PolicyEngine::default(), &session, operation)
        .unwrap();
    assert!(matches!(&result, ControlResult::Environment(id, _) if id == "runtime-returned-child"));
    let actions = tree
        .complete_work(scheduled.operations[0].0, Ok(result))
        .unwrap();
    assert_eq!(
        tree.branches[&child].environment_id.as_deref(),
        Some("runtime-returned-child")
    );
    assert!(
        matches!(&actions.commands[0], AgentCommand::ResolvePending { outcome: Some(value), .. }
            if value["phase"] == "bind_environment" && value["environment_id"] == "runtime-returned-child" && value["execution_access"]["address"] == "/fixture/runtime-command.sock")
    );
    let calls = recorded.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(
        Some(calls[0].0.as_str()),
        tree.branches["authority"].environment_id.as_deref()
    );
    assert_eq!(calls[0].1, Operation::BranchEnvironment { agent: None, environment_base: Default::default(), base_mark_id: None });
    session.shutdown().unwrap();
    client.join().unwrap();
}

#[test]
fn text_prompts_wait_for_authority_and_cached_commands_survive_authority_change() {
    use super::interaction::Interaction;
    use crate::control_plane::gateway::agent::protocol::UiPrompt;
    use crate::control_plane::observation::ObservationContent;
    use serde_json::json;
    let (mut tree, _root) = task();
    tree.speculative_admission(waiting()).unwrap();
    let AgentCommand::StartCandidate { branch_id: candidate, .. } =
        tree.start_candidate("chance-1", json!("guess")).unwrap()
    else { unreachable!() };
    let mut interaction = Interaction::default();
    interaction.agent(&tree, AgentMessage::UiPromptRequested {
        branch_id: candidate.clone(),
        prompt_id: "question".into(),
        prompt: UiPrompt {
            kind: "editor".into(),
            title: "Edit".into(),
            message_text: None,
            options: vec![],
            placeholder: None,
            prefill: Some("one\ntwo".into()),
        },
    });
    assert!(interaction.drain_observations().is_empty());
    assert!(
        interaction.answer_ui_prompt(&tree, "question".into(), json!("answer"), false)
            .is_err()
    );
    interaction.agent(&tree, AgentMessage::CommandsListed {
        branch_id: "authority".into(),
        request_id: "startup".into(),
        commands: json!([{"name":"loaded"}]),
    });
    tree.authority_branch_id = Some(candidate.clone());
    interaction.reveal_prompts(&candidate);
    assert!(interaction.drain_observations().iter().any(|o| matches!(o, ObservationContent::UiPromptRequested { prompt_id, .. } if prompt_id == "question")));
    assert!(
        interaction.answer_ui_prompt(&tree, "question".into(), json!(true), false)
            .is_err()
    );
    assert!(
        matches!(interaction.answer_ui_prompt(&tree, "question".into(), json!("one\ntwo"), false).unwrap(), AgentCommand::UiPromptAnswer { answer, cancelled: false, .. } if answer == json!("one\ntwo"))
    );
    assert!(
        interaction.answer_ui_prompt(&tree, "question".into(), json!("late"), false)
            .is_err()
    );
    assert!(interaction.get_commands(&tree, "reconnect".into()).is_ok());
    assert!(interaction.drain_observations().iter().any(|o| matches!(o, ObservationContent::CommandsListed { branch_id, commands, .. } if branch_id == &candidate && commands[0]["name"] == "loaded")));
    interaction.agent(&tree, AgentMessage::UiPromptRequested {
        branch_id: candidate.clone(),
        prompt_id: "cancel".into(),
        prompt: UiPrompt {
            kind: "input".into(),
            title: "Cancel".into(),
            message_text: None,
            options: vec![],
            placeholder: None,
            prefill: None,
        },
    });
    tree.authority_branch_id = Some("authority".into());
    interaction.cancel_ui_prompts(Some(&candidate), "Authority changed");
    assert!(interaction.drain_ui_commands().iter().any(|c| matches!(c, AgentCommand::UiPromptAnswer { prompt_id, cancelled: true, .. } if prompt_id == "cancel")));
    assert!(
        interaction.answer_ui_prompt(&tree, "cancel".into(), json!("late"), false)
            .is_err()
    );
}


#[test]
fn effect_receives_user_task_and_runtime_in_both_before_action_and_held_action() {
    use crate::control_plane::gateway::agent::protocol::{ActionKind, BeforeActionRequest};
    use crate::control_plane::speculative_tree::BeforeActionOutcome;

    let root = tempfile::tempdir().unwrap();
    std::fs::write(
        root.path().join("policy.yaml"),
        r#"
version: 1
language: python
files: [decisions.py]
select: {max_active_candidates: 2}
rebalance: false
effect: {file: decisions.py, function: check_effect}
rules:
  - name: default
    admit: {include: [{kind: tool}]}
    extent: {max_steps: 2}
    predict: {draft: {thinking: low}}
    launch: eager
    effect: {file: decisions.py, function: check_effect}
    match: {exact: tool_output}
    dispose: promote_or_discard
"#,
    )
    .unwrap();
    std::fs::write(
        root.path().join("decisions.py"),
        r#"
def check_effect(data, *, policy_config, capabilities):
    prompts = data["context"]["user_task"]["prompts"]
    assert prompts == ["Refactor auth module", "Do not touch migrations"], prompts
    assert "tools" in data["context"]["runtime"]
    assert "branch_id" in data["context"]["branch"]
    if data["effect"].get("kind") == "action_effect_held":
        return {"action": "discard"}
    return {"mode": "allow"}
"#,
    )
    .unwrap();
    let engine = PolicyEngine::default();
    let policy = engine.compile(&root.path().join("policy.yaml")).unwrap();
    let (mut tree, workspace) = task();
    for entry in [
        json!({"role": "user", "content": "Refactor auth module"}),
        json!({"role": "user", "content": [{"type": "text", "text": "Do not touch migrations"}]}),
    ] {
        tree.handle_message(AgentMessage::Transcript {
            branch_id: "authority".into(),
            entry,
            session_entry_id: None,
        })
        .unwrap();
    }

    let req = BeforeActionRequest {
        task_id: String::new(),
        policy_digest: None,
        branch_id: "authority".into(),
        action_id: "act-1".into(),
        action_kind: ActionKind::ToolExecution,
        name: "bash".into(),
        arguments: json!({"command": "pytest"}),
        checkpoint: None,
        workspace: Some(workspace.path().to_path_buf()),
        allow_split_prefix: false,
        collect_yield: false,
        admit: false,
        timestamp_ms: 100,
    };
    let op = SpeculationCoordinator::prepare(
        &tree,
        &policy,
        &RuntimeCapabilities::default(),
        &ControlOperation::EvaluateBeforeAction(req),
    )
    .unwrap();
    let res = SpeculationCoordinator::default()
        .perform(&policy, &engine, &NoRuntime, op)
        .unwrap();
    assert!(matches!(res, ControlResult::BeforeAction(BeforeActionOutcome::Allow)));

    let held = SpeculationCoordinator::held_action_input(
        &tree,
        &policy,
        "authority",
        json!({"kind": "action_effect_held", "tool": "http"}),
    );
    let resolved = SpeculationCoordinator::default().resolve_held_action(&policy, &engine, held);
    assert_eq!(
        resolved,
        crate::control_plane::gateway::agent::protocol::ActionEffectResolution::Discard
    );
}

#[test]
fn match_and_dispose_receive_full_authority_suffix_only_when_declared() {
    use crate::control_plane::gateway::agent::protocol::{ActionKind, ActionStatus};

    let root = tempfile::tempdir().unwrap();
    std::fs::write(
        root.path().join("policy.yaml"),
        r#"
version: 1
language: python
files: [decisions.py]
select: {max_active_candidates: 2}
rebalance: false
rules:
  - name: default
    admit: {include: []}
    extent: {max_steps: 2}
    predict: {draft: {thinking: low}}
    launch: eager
    effect: allow
    match: {file: decisions.py, function: match_with_suffix, inputs: [context.authority_suffix]}
    dispose: {file: decisions.py, function: dispose_without_suffix}
"#,
    )
    .unwrap();
    std::fs::write(
        root.path().join("decisions.py"),
        r#"
def match_with_suffix(data, *, policy_config, capabilities):
    suffix = data["context"]["authority_suffix"]
    assert suffix["fork_operation_id"] == "op", suffix
    assert suffix["truncated"] is False
    completed = suffix["completed_actions"]
    assert len(completed) == 2, completed
    assert completed[0]["kind"] == "model_inference", completed[0]
    assert completed[0]["output"]["tool_calls"] == [{"name": "read", "arguments": {"path": "a.rs"}}], completed[0]
    assert completed[1]["kind"] == "tool_execution"
    assert completed[1]["name"] == "read"
    assert completed[1]["input"] == {"path": "a.rs"}
    assert completed[1]["output"]["content"] == "fn main() {}"
    assert any(a["action_id"] == "t2" and a["name"] == "bash" and a["input"] == {"command": "cargo test"} for a in suffix["active_actions"]), suffix
    return {"verdict": "compatible"}

def dispose_without_suffix(data, *, policy_config, capabilities):
    assert "authority_suffix" not in data["context"]
    assert "user_task" in data["context"]
    entry = data["candidates"][0]
    return {"dispositions": {entry["branch_id"]: {"actions": [{"intent": "Promote"}]}}}
"#,
    )
    .unwrap();
    let engine = PolicyEngine::default();
    let policy = engine.compile(&root.path().join("policy.yaml")).unwrap();
    let (mut tree, _workspace) = task();
    tree.speculative_admission(waiting()).unwrap();
    let AgentCommand::StartCandidate { branch_id, .. } =
        tree.start_candidate("chance-1", json!("guess")).unwrap()
    else {
        unreachable!()
    };
    tree.chances.get_mut("chance-1").unwrap().speculation_started_at_ms = Some(100);
    tree.handle_message(AgentMessage::ActionStarted {
        task_id: String::new(),
        branch_id: "authority".into(),
        action_id: "m1".into(),
        action_kind: ActionKind::ModelInference,
        parent_action_id: None,
        name: "model_inference".into(),
        arguments: json!({}), semantics: Vec::new(),
        checkpoint: None,
        timestamp_ms: 105,
    })
    .unwrap();
    tree.handle_message(AgentMessage::ActionFinished {
        task_id: String::new(),
        branch_id: "authority".into(),
        action_id: "m1".into(),
        action_kind: ActionKind::ModelInference,
        status: ActionStatus::Succeeded,
        result: json!({"content": "inspecting", "tool_calls": [{"name": "read", "arguments": {"path": "a.rs"}}]}),
        evidence: None,
        timestamp_ms: 110,
    })
    .unwrap();
    tree.handle_message(AgentMessage::ActionStarted {
        task_id: String::new(),
        branch_id: "authority".into(),
        action_id: "t1".into(),
        action_kind: ActionKind::ToolExecution,
        parent_action_id: Some("m1".into()),
        name: "read".into(),
        arguments: json!({"path": "a.rs"}), semantics: Vec::new(),
        checkpoint: None,
        timestamp_ms: 115,
    })
    .unwrap();
    tree.handle_message(AgentMessage::ActionFinished {
        task_id: String::new(),
        branch_id: "authority".into(),
        action_id: "t1".into(),
        action_kind: ActionKind::ToolExecution,
        status: ActionStatus::Succeeded,
        result: json!({
            "tool_name": "read",
            "arguments": {"path": "a.rs"},
            "content": "fn main() {}",
            "is_error": false,
            "exit_code": 0,
        }),
        evidence: None,
        timestamp_ms: 120,
    })
    .unwrap();
    tree.handle_message(AgentMessage::ActionStarted {
        task_id: String::new(),
        branch_id: "authority".into(),
        action_id: "t2".into(),
        action_kind: ActionKind::ToolExecution,
        parent_action_id: Some("m1".into()),
        name: "bash".into(),
        arguments: json!({"command": "cargo test"}), semantics: Vec::new(),
        checkpoint: None,
        timestamp_ms: 125,
    })
    .unwrap();

    tree.handle_message(AgentMessage::BranchStarted { branch_id: branch_id.clone() }).unwrap();
    tree.record_authority_outcome("chance-1", json!({}), Some(json!({}))).unwrap();
    let match_input = SpeculationCoordinator::prepare_match(
        &policy,
        &tree,
        &branch_id,
        tree.branch_proposal(&branch_id).unwrap(),
        "op",
        &json!({}),
        &json!({}),
    )
    .unwrap();
    let match_res = SpeculationCoordinator::default()
        .perform(&policy, &engine, &NoRuntime, controller::DispatchedOperation::Match(Box::new(match_input)))
        .unwrap();
    let mut scheduled = ControlActions::default();
    tree.schedule(ControlOperation::Match(branch_id.clone()), &mut scheduled);
    tree.complete_work(scheduled.operations[0].0, Ok(match_res)).unwrap();
    let dispose_input = SpeculationCoordinator::prepare_dispose(
        &policy,
        &tree,
        "chance-1",
        &[(branch_id.clone(), None)],
    )
    .unwrap();
    let result = SpeculationCoordinator::default()
        .perform_cohort_dispose(&policy, &engine, dispose_input)
        .unwrap()
        .pop()
        .unwrap()
        .outcome;
    assert!(result.compatible);
}

#[test]
fn context_whitelist_rejects_disallowed_inputs_and_decouples_dispose_from_predict() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(
        root.path().join("decisions.py"),
        r#"
def decide(data, *, policy_config, capabilities):
    return {"mode": "allow"}
def dispose(data, *, policy_config, capabilities):
    assert isinstance(data["context"]["history"], list)
    entry = data["candidates"][0]
    return {"dispositions": {entry["branch_id"]: {"actions": [{"intent": "Promote"}]}}}
"#,
    )
    .unwrap();
    let engine = PolicyEngine::default();

    // Disallowed optional input on effect must fail at compile time.
    std::fs::write(
        root.path().join("bad.yaml"),
        r#"
version: 1
language: python
files: [decisions.py]
select: {max_active_candidates: 2}
rebalance: false
rules:
  - name: default
    admit: {include: []}
    extent: {max_steps: 1}
    predict: {draft: {thinking: low}}
    effect: {file: decisions.py, function: decide, inputs: [context.authority_suffix]}
    match: {exact: tool_output}
    dispose: promote_or_discard
"#,
    )
    .unwrap();
    assert!(engine.compile(&root.path().join("bad.yaml")).is_err());

    // Dispose declaring context.history works even when predict is declarative draft.
    std::fs::write(
        root.path().join("good.yaml"),
        r#"
version: 1
language: python
files: [decisions.py]
select: {max_active_candidates: 2}
rebalance: false
rules:
  - name: default
    admit: {include: []}
    extent: {max_steps: 1}
    predict: {draft: {thinking: low}}
    effect: allow
    match: {exact: tool_output}
    dispose: {file: decisions.py, function: dispose, inputs: [context.history]}
"#,
    )
    .unwrap();
    let policy = engine.compile(&root.path().join("good.yaml")).unwrap();
    let (mut tree, _workspace) = task();
    tree.speculative_admission(waiting()).unwrap();
    let AgentCommand::StartCandidate { branch_id, .. } =
        tree.start_candidate("chance-1", json!("guess")).unwrap()
    else {
        unreachable!()
    };
    let dispose_input = SpeculationCoordinator::prepare_dispose(
        &policy,
        &tree,
        "chance-1",
        &[(branch_id.clone(), Some("accepted".into()))],
    )
    .unwrap();
    let result = SpeculationCoordinator::default()
        .perform_cohort_dispose(&policy, &engine, dispose_input)
        .unwrap()
        .pop()
        .unwrap()
        .outcome;
    assert_eq!(result.intent, DispositionIntent::Promote { notification: None });
}


#[test]
fn mid_inference_admit_defers_renews_and_admits_once_with_in_flight_context() {
    use crate::control_plane::gateway::agent::protocol::{ActionKind, BeforeActionRequest};
    use crate::control_plane::speculative_tree::{AuthorityState, BeforeActionOutcome, MidInferenceAdmitOutcome};

    let root = tempfile::tempdir().unwrap();
    std::fs::write(
        root.path().join("policy.yaml"),
        r#"
version: 1
language: python
files: [decisions.py]
select: {max_active_candidates: 2}
rebalance: false
rules:
  - name: model_explore
    admit:
      include: [{kind: model_inference, max_depth: 1}]
      check:
        file: decisions.py
        function: check_mid
        inputs: [context.in_flight_inference, context.in_flight_content]
    extent: {max_steps: 2}
    predict:
      file: decisions.py
      function: predict_mid
      inputs: [context.in_flight_inference, context.in_flight_content]
    launch: eager
    effect: allow
    match: {exact: tool_calls}
    dispose: promote_or_discard
"#,
    )
    .unwrap();
    std::fs::write(
        root.path().join("decisions.py"),
        r#"
def check_mid(data, *, policy_config, capabilities):
    info = data["context"]["in_flight_inference"]
    content = data["context"]["in_flight_content"]
    if info is None:
        assert content is None
        return {"admit": False, "recheck_after_ms": 0}
    assert info["action_id"] == "model-1"
    if info["output_chars"] == 0:
        assert info["phase"] is None and info["tool_names"] == []
        assert content == {"thinking": "", "text": "", "toolcall": "", "truncated": False}
        return {"admit": False, "recheck_after_ms": 0}
    if info["output_chars"] < 100:
        assert info["phase"] == "thinking" and info["tool_names"] == []
        assert content == {"thinking": "thinking...", "text": "", "toolcall": "", "truncated": False}
        return {"admit": False, "recheck_after_ms": 0}
    assert_tool_progress(info, content)
    return {"admit": True}

def assert_tool_progress(info, content):
    assert info["output_chars"] == 40000
    assert info["output_tokens"] == 9000
    assert info["approx_tokens"] == 10000
    assert info["phase"] == "toolcall"
    assert info["tool_names"] == ["read", "grep"]
    assert content == {
        "thinking": "thinking...",
        "text": "Let me inspect src/tree.rs next",
        "toolcall": '{"path":"src/tree.rs"}\n{' + "界" * ((8192 - 24) // 3),
        "truncated": True,
    }

def predict_mid(data, *, policy_config, capabilities):
    assert_tool_progress(data["context"]["in_flight_inference"], data["context"]["in_flight_content"])
    return {"generation": "batch", "proposals": [{"payload": {"kind": "predicted_tool_calls", "tool_calls": [{"name": "read", "arguments": {"path": "src/tree.rs"}}]}}]}
"#,
    )
    .unwrap();

    let engine = PolicyEngine::default();
    let policy = engine.compile(&root.path().join("policy.yaml")).unwrap();
    let (mut tree, workspace) = task();
    let caps = RuntimeCapabilities::default();
    tree.bind_local_policy(policy.digest(), policy.launch_modes());

    let req = BeforeActionRequest {
        task_id: String::new(),
        policy_digest: Some(policy.digest().to_owned()),
        branch_id: "authority".into(),
        action_id: "model-1".into(),
        action_kind: ActionKind::ModelInference,
        name: "model".into(),
        arguments: json!({"model": "test/model"}),
        checkpoint: Some(json!({"kind": "checkpoint"})),
        workspace: Some(workspace.path().to_path_buf()),
        allow_split_prefix: false,
        collect_yield: false,
        admit: true,
        timestamp_ms: 100,
    };

    let actions = tree.before_action(req.clone()).unwrap();
    let (work_id, op) = actions.operations.into_iter().next().unwrap();
    let prepared = SpeculationCoordinator::prepare(&tree, &policy, &caps, &op).unwrap();
    let res = SpeculationCoordinator::default().perform(&policy, &engine, &NoRuntime, prepared);
    assert!(matches!(res, Ok(ControlResult::BeforeAction(BeforeActionOutcome::Defer { recheck_after_ms: 0 }))));
    let done = tree.complete_work(work_id, res).unwrap();
    assert!(done.commands.iter().any(|cmd| matches!(
        cmd,
        AgentCommand::ResolvePending { operation_id, outcome, .. }
            if operation_id == "model-1" && outcome.as_ref() == Some(&json!({"phase": "execute", "speculation_skipped": true}))
    )));
    assert!(tree.chances().is_empty());
    assert!(tree.next_deadline().is_some());

    tree.handle_message(AgentMessage::ActionStarted {
        task_id: String::new(),
        branch_id: "authority".into(),
        action_id: "model-1".into(),
        action_kind: ActionKind::ModelInference,
        parent_action_id: None,
        name: "model".into(),
        arguments: json!({"model": "test/model"}), semantics: Vec::new(),
        checkpoint: None,
        timestamp_ms: 100,
    }).unwrap();
    let pending = tree.progress(&caps).unwrap();
    let (work_id, op) = pending.operations.into_iter().find(|(_, o)| matches!(o, ControlOperation::EvaluateMidInferenceAdmit(_))).unwrap();
    let prepared = SpeculationCoordinator::prepare(&tree, &policy, &caps, &op).unwrap();
    let res = SpeculationCoordinator::default().perform(&policy, &engine, &NoRuntime, prepared);
    assert!(matches!(res, Ok(ControlResult::MidInferenceAdmit(MidInferenceAdmitOutcome::Defer { recheck_after_ms: 0 }))));
    tree.complete_work(work_id, res).unwrap();

    tree.handle_message(AgentMessage::ActionProgress {
        task_id: String::new(),
        branch_id: "authority".into(),
        action_id: "model-1".into(),
        action_kind: ActionKind::ModelInference,
        output_chars: 40,
        output_tokens: None,
        approx_tokens: 10,
        phase: Some("thinking".into()),
        tool_names: Vec::new(),
        thinking: Some("thinking...".into()),
        text: None,
        toolcall: None,
        timestamp_ms: 200,
    }).unwrap();

    let prog1 = tree.progress(&caps).unwrap();
    let (work_id, op) = prog1.operations.into_iter().find(|(_, o)| matches!(o, ControlOperation::EvaluateMidInferenceAdmit(_))).unwrap();
    let prepared = SpeculationCoordinator::prepare(&tree, &policy, &caps, &op).unwrap();
    let res = SpeculationCoordinator::default().perform(&policy, &engine, &NoRuntime, prepared);
    assert!(matches!(res, Ok(ControlResult::MidInferenceAdmit(MidInferenceAdmitOutcome::Defer { recheck_after_ms: 0 }))));
    tree.complete_work(work_id, res).unwrap();
    assert!(tree.chances().is_empty());

    tree.handle_message(AgentMessage::ActionProgress {
        task_id: String::new(),
        branch_id: "authority".into(),
        action_id: "model-1".into(),
        action_kind: ActionKind::ModelInference,
        output_chars: 40000,
        output_tokens: Some(9000),
        approx_tokens: 10000,
        phase: Some("toolcall".into()),
        tool_names: vec!["read".into(), "grep".into()],
        thinking: Some("thinking...".into()),
        text: Some("Let me inspect src/tree.rs next".into()),
        toolcall: Some(format!("{{\"path\":\"src/tree.rs\"}}\n{{{}", "界".repeat(12000))),
        timestamp_ms: 350,
    }).unwrap();

    let progress = tree.branches["authority"].active_actions["model-1"].progress.as_ref().unwrap();
    let stored = progress.toolcall.as_deref().unwrap();
    assert_eq!(stored.len(), 32768 - 2);
    assert!(stored.ends_with('界'));

    let prog2 = tree.progress(&caps).unwrap();
    let (work_id, op) = prog2.operations.into_iter().find(|(_, o)| matches!(o, ControlOperation::EvaluateMidInferenceAdmit(_))).unwrap();
    let prepared = SpeculationCoordinator::prepare(&tree, &policy, &caps, &op).unwrap();
    let res = SpeculationCoordinator::default().perform(&policy, &engine, &NoRuntime, prepared);
    assert!(matches!(res, Ok(ControlResult::MidInferenceAdmit(MidInferenceAdmitOutcome::Admit { ref rule_name })) if rule_name == "model_explore"));
    let admitted = tree.complete_work(work_id, res).unwrap();
    assert!(admitted.commands.is_empty());
    assert_eq!(tree.chances().len(), 1);
    let chance = tree.chances().values().next().unwrap();
    assert_eq!(chance.authority, AuthorityState::Fetching);

    let prog3 = tree.progress(&caps).unwrap();
    assert!(!prog3.operations.iter().any(|(_, o)| matches!(o, ControlOperation::EvaluateMidInferenceAdmit(_))));
    let (sel_id, sel_op) = prog3.operations.into_iter().find(|(_, o)| matches!(o, ControlOperation::Select(_))).unwrap();
    let prepared = SpeculationCoordinator::prepare(&tree, &policy, &caps, &sel_op).unwrap();
    let sel_res = SpeculationCoordinator::default().perform(&policy, &engine, &NoRuntime, prepared);
    let sel_done = tree.complete_work(sel_id, sel_res).unwrap();
    let (_, pred_op) = sel_done.operations.into_iter()
        .chain(tree.progress(&caps).unwrap().operations)
        .find(|(_, o)| matches!(o, ControlOperation::Predict(_)))
        .unwrap();
    let prepared = SpeculationCoordinator::prepare(&tree, &policy, &caps, &pred_op).unwrap();
    let pred_res = SpeculationCoordinator::default().perform(&policy, &engine, &NoRuntime, prepared).unwrap();
    assert!(matches!(pred_res, ControlResult::Predictions(ref items) if items.len() == 1));
}

#[test]
fn mid_inference_admit_discards_stale_decision_after_authority_finishes() {
    use crate::control_plane::gateway::agent::protocol::{ActionKind, ActionStatus, BeforeActionRequest};
    use crate::control_plane::speculative_tree::{BeforeActionOutcome, MidInferenceAdmitOutcome};

    let (mut tree, workspace) = task();
    let caps = RuntimeCapabilities::default();
    let req = BeforeActionRequest {
        task_id: String::new(),
        policy_digest: None,
        branch_id: "authority".into(),
        action_id: "model-stale".into(),
        action_kind: ActionKind::ModelInference,
        name: "model".into(),
        arguments: json!({"model": "test/model"}),
        checkpoint: Some(json!({"kind": "checkpoint"})),
        workspace: Some(workspace.path().to_path_buf()),
        allow_split_prefix: false,
        collect_yield: false,
        admit: true,
        timestamp_ms: 100,
    };

    let actions = tree.before_action(req).unwrap();
    let (work_id, _) = actions.operations.into_iter().next().unwrap();
    tree.complete_work(
        work_id,
        Ok(ControlResult::BeforeAction(BeforeActionOutcome::Defer { recheck_after_ms: 0 })),
    ).unwrap();

    let prog = tree.progress(&caps).unwrap();
    let (mid_id, _) = prog.operations.into_iter().find(|(_, o)| matches!(o, ControlOperation::EvaluateMidInferenceAdmit(_))).unwrap();

    tree.handle_message(AgentMessage::ActionFinished {
        task_id: String::new(),
        branch_id: "authority".into(),
        action_id: "model-stale".into(),
        action_kind: ActionKind::ModelInference,
        status: ActionStatus::Succeeded,
        result: json!({"content": [], "tool_calls": []}),
        evidence: None,
        timestamp_ms: 250,
    }).unwrap();

    let completed = tree.complete_work(
        mid_id,
        Ok(ControlResult::MidInferenceAdmit(MidInferenceAdmitOutcome::Admit { rule_name: "model_explore".into() })),
    ).unwrap();
    assert!(completed.commands.is_empty());
    assert!(tree.chances().is_empty());
}

#[test]
fn mid_inference_admit_respects_optional_context_whitelist() {
    use crate::control_plane::gateway::agent::protocol::{ActionKind, BeforeActionRequest};

    let root = tempfile::tempdir().unwrap();
    std::fs::write(
        root.path().join("policy.yaml"),
        r#"
version: 1
language: python
files: [decisions.py]
select: {max_active_candidates: 2}
rebalance: false
rules:
  - name: metrics_only
    admit:
      include: [{kind: model_inference, max_depth: 1}]
      check:
        file: decisions.py
        function: check_metrics_only
        inputs: [context.in_flight_inference]
    extent: {max_steps: 2}
    predict: {draft: {thinking: low}}
    launch: eager
    effect: allow
    match: {exact: tool_calls}
    dispose: promote_or_discard
"#,
    )
    .unwrap();
    std::fs::write(
        root.path().join("decisions.py"),
        r#"
def check_metrics_only(data, *, policy_config, capabilities):
    assert "in_flight_inference" in data["context"]
    assert "in_flight_content" not in data["context"]
    return False
"#,
    )
    .unwrap();

    let engine = PolicyEngine::default();
    let policy = engine.compile(&root.path().join("policy.yaml")).unwrap();
    let (tree, workspace) = task();
    let caps = RuntimeCapabilities::default();
    let req = BeforeActionRequest {
        task_id: String::new(),
        policy_digest: Some(policy.digest().to_owned()),
        branch_id: "authority".into(),
        action_id: "model-wl".into(),
        action_kind: ActionKind::ModelInference,
        name: "model".into(),
        arguments: json!({"model": "test/model"}),
        checkpoint: None,
        workspace: Some(workspace.path().to_path_buf()),
        allow_split_prefix: false,
        collect_yield: false,
        admit: true,
        timestamp_ms: 100,
    };
    let prepared = SpeculationCoordinator::prepare(
        &tree,
        &policy,
        &caps,
        &ControlOperation::EvaluateMidInferenceAdmit(req),
    ).unwrap();
    let res = SpeculationCoordinator::default().perform(&policy, &engine, &NoRuntime, prepared).unwrap();
    assert!(matches!(res, ControlResult::MidInferenceAdmit(crate::control_plane::speculative_tree::MidInferenceAdmitOutcome::GiveUp)));
}

#[test]
fn lazy_model_salvage_with_model_output_fulfills_authority_without_fallback() {
    use crate::control_plane::gateway::agent::protocol::{ActionKind, ActionStatus, CommandOperation, CommandStatus};
    use crate::control_plane::policy::{Launch, LaunchMode};
    use crate::control_plane::speculative_tree::{NotifiedResult, PartialDisposition};
    use crate::protocol::contract::Acceptance;

    for with_prefix in [false, true] {
        let (mut tree, _root) = task();
        tree.bind_local_policy("test-policy", [("default".into(), Launch::Builtin(LaunchMode::Lazy))].into());
        let mut msg = waiting();
        if let AgentMessage::SpeculativeAdmissionRequest { action_kind, .. } = &mut msg {
            *action_kind = ActionKind::ModelInference;
        }
        tree.speculative_admission(msg).unwrap();
        tree.change_chance_stage("chance-1", ChanceStage::Running, "selected").unwrap();
        let AgentCommand::StartCandidate { branch_id: cand, .. } =
            tree.create_candidate("chance-1", &json!({"model": "draft"})).unwrap()
        else { unreachable!() };
        let AgentCommand::StartCandidate { branch_id: sibling, .. } =
            tree.create_candidate("chance-1", &json!({"model": "draft-2"})).unwrap()
        else { unreachable!() };
        tree.bind_environment(&cand, "env-cand".into()).unwrap();
        tree.bind_environment(&sibling, "env-sib".into()).unwrap();
        tree.handle_message(AgentMessage::BranchStarted { branch_id: cand.clone() }).unwrap();
        tree.handle_message(AgentMessage::BranchStarted { branch_id: sibling.clone() }).unwrap();
        tree.handle_message(AgentMessage::ActionStarted {
            task_id: String::new(), branch_id: cand.clone(), action_id: "op".into(),
            action_kind: ActionKind::ModelInference, parent_action_id: None,
            name: "model".into(), arguments: json!({}), semantics: Vec::new(),
            checkpoint: None, timestamp_ms: 1,
        }).unwrap();
        tree.handle_message(AgentMessage::ActionFinished {
            task_id: String::new(), branch_id: cand.clone(), action_id: "op".into(),
            action_kind: ActionKind::ModelInference, status: ActionStatus::Succeeded,
            result: json!({"tool_calls": [{"id": "step-1", "name": "read", "arguments": {"path": "a.rs"}}]}),
            evidence: None, timestamp_ms: 2,
        }).unwrap();
        tree.handle_message(AgentMessage::ActionStarted {
            task_id: String::new(), branch_id: cand.clone(), action_id: "step-1".into(),
            action_kind: ActionKind::ToolExecution, parent_action_id: None,
            name: "read".into(), arguments: json!({"path": "a.rs"}), semantics: Vec::new(),
            checkpoint: None, timestamp_ms: 1,
        }).unwrap();
        tree.handle_message(AgentMessage::ActionFinished {
            task_id: String::new(), branch_id: cand.clone(), action_id: "step-1".into(),
            action_kind: ActionKind::ToolExecution, status: ActionStatus::Succeeded,
            result: json!({"tool_name": "read", "arguments": {"path": "a.rs"}, "content": []}),
            evidence: None, timestamp_ms: 2,
        }).unwrap();
        tree.handle_message(AgentMessage::TurnCompleted { branch_id: cand.clone() }).unwrap();

        assert_eq!(tree.model_output_boundary(&tree.branches[&cand]), Some("op"));

        let actions = tree.progress(&RuntimeCapabilities::default()).unwrap();
        let match_id = actions.operations.iter().find_map(|(id, op)| {
            matches!(op, ControlOperation::Match(b) if b == &cand).then_some(*id)
        }).unwrap();
        tree.complete_work(match_id, Ok(ControlResult::Match(MatchOutcome {
            verdict: "incompatible".into(),
            details: Value::Null,
            audit: None,
            validated_at_ms: Some(3),
            validation_duration_ms: None,
        }))).unwrap();
        let actions = tree.progress(&RuntimeCapabilities::default()).unwrap();
        let dispose_id = actions.operations.iter().find_map(|(id, op)| {
            matches!(op, ControlOperation::Dispose(_, entries) if entries.iter().any(|(b, _)| b == &cand)).then_some(*id)
        }).unwrap();
        let model_output = if with_prefix {
            json!({"kind": "tool_calls", "tool_calls": [{"name": "edit", "arguments": {"path": "a.rs"}}]})
        } else {
            json!({"kind": "text", "text": "Repaired answer"})
        };
        let part = PartialDisposition {
            results: if with_prefix {
                vec![NotifiedResult { id: "step-1".into(), files: vec![], notification: "kept".into() }]
            } else {
                vec![]
            },
            reuse: None,
            model_output: Some(model_output.clone()),
        };
        let mut out_commands = Vec::new();
        let step = tree.complete_work(dispose_id, Ok(single_dispose(&cand, ValidationOutcome {
            compatible: false,
            verdict: "incompatible".into(),
            validated_at_ms: Some(3),
            validation_duration_ms: None,
            intent: DispositionIntent::Salvage(part),
            audit: None,
        }))).unwrap();
        out_commands.extend(step.commands);

        if with_prefix {
            let (prep1, gen1) = out_commands.iter().find_map(|c| match c {
                AgentCommand::PrepareAcceptance { command_id, generation, target_suspended: false, .. } => Some((command_id.clone(), *generation)),
                _ => None,
            }).expect("j >= 1 must prepare acceptance");
            let cmds = tree.handle_message(AgentMessage::CommandResult {
                branch_id: cand.clone(), command_id: prep1, operation: CommandOperation::PrepareAcceptance,
                operation_id: None, status: CommandStatus::Applied, reason: None, generation: gen1,
            }).unwrap();
            assert!(cmds.is_empty());
            let step = tree.progress(&RuntimeCapabilities::default()).unwrap();
            let suspend_op = step.operations.iter().find_map(|(id, op)| {
                matches!(op, ControlOperation::SuspendAcceptance(_)).then_some(*id)
            }).unwrap();
            let step = tree.complete_work(suspend_op, Ok(ControlResult::Completed)).unwrap();
            let (prep2, gen2) = step.commands.iter().find_map(|c| match c {
                AgentCommand::PrepareAcceptance { command_id, generation, target_suspended: true, .. } => Some((command_id.clone(), *generation)),
                _ => None,
            }).unwrap();
            tree.handle_message(AgentMessage::CommandResult {
                branch_id: cand.clone(), command_id: prep2, operation: CommandOperation::PrepareAcceptance,
                operation_id: None, status: CommandStatus::Applied, reason: None, generation: gen2,
            }).unwrap();
            let step = tree.progress(&RuntimeCapabilities::default()).unwrap();
            let accept_op = step.operations.iter().find_map(|(id, op)| {
                matches!(op, ControlOperation::Promote(..)).then_some(*id)
            }).unwrap();
            let step = tree.complete_work(
                accept_op,
                Ok(ControlResult::Acceptance(Some(Acceptance::PartResults { results: vec!["step-1".into()] }), None, None)),
            ).unwrap();
            let (promote_id, gen3) = step.commands.iter().find_map(|c| match c {
                AgentCommand::Promote { command_id, generation, part: true, .. } => Some((command_id.clone(), *generation)),
                _ => None,
            }).unwrap();
            out_commands = tree.handle_message(AgentMessage::CommandResult {
                branch_id: cand.clone(), command_id: promote_id, operation: CommandOperation::Promote,
                operation_id: None, status: CommandStatus::Applied, reason: None, generation: gen3,
            }).unwrap();
            assert!(out_commands.iter().any(|c| matches!(c, AgentCommand::CancelAcceptance { branch_id, .. } if branch_id == "authority")));
        } else {
            assert!(!out_commands.iter().any(|c| matches!(c, AgentCommand::PrepareAcceptance { .. })));
        }

        assert!(out_commands.iter().any(|c| matches!(
            c,
            AgentCommand::ResolvePending { branch_id, operation_id, outcome: Some(v), .. }
            if branch_id == "authority" && operation_id == "op"
                && v["phase"] == "reuse_model_output" && v["model_output"] == model_output
        )));
        assert!(out_commands.iter().any(|c| matches!(c, AgentCommand::Discard { branch_id, .. } if branch_id == &sibling)));
        assert!(tree.chances["chance-1"].wait.is_none());

        let after = tree.progress(&RuntimeCapabilities::default()).unwrap();
        assert!(
            !after.commands.iter().any(|c| matches!(
                c,
                AgentCommand::ResolvePending { outcome: Some(v), .. } if v["phase"] == "execute"
            )),
            "must not fall back to authorize_authority after model_output salvage"
        );
    }
}

#[test]
fn model_output_boundary_rejects_fetched_model_and_tool_chances() {
    use crate::control_plane::gateway::agent::protocol::ActionKind;
    use crate::control_plane::policy::{Launch, LaunchMode};

    for (kind, mode) in [
        (ActionKind::ToolExecution, LaunchMode::Lazy),
        (ActionKind::ModelInference, LaunchMode::Eager),
    ] {
        let (mut tree, _root) = task();
        tree.bind_local_policy("test-policy", [("default".into(), Launch::Builtin(mode))].into());
        let mut msg = waiting();
        if let AgentMessage::SpeculativeAdmissionRequest { action_kind, .. } = &mut msg {
            *action_kind = kind;
        }
        tree.speculative_admission(msg).unwrap();
        tree.change_chance_stage("chance-1", ChanceStage::Running, "selected").unwrap();
        let AgentCommand::StartCandidate { branch_id: cand, .. } = (if kind == ActionKind::ModelInference {
            tree.create_candidate("chance-1", &json!({"model": "draft"})).unwrap()
        } else {
            tree.start_candidate("chance-1", json!("guess")).unwrap()
        }) else { unreachable!() };
        tree.bind_environment(&cand, "env-cand".into()).unwrap();
        tree.handle_message(AgentMessage::BranchStarted { branch_id: cand.clone() }).unwrap();
        if mode == LaunchMode::Eager {
            let _ = tree.progress(&RuntimeCapabilities::default()).unwrap();
            assert_eq!(tree.chances["chance-1"].authority, AuthorityState::Fetching);
        }
        assert_eq!(tree.model_output_boundary(&tree.branches[&cand]), None);
    }
}

#[test]
fn cohort_dispose_handles_builtin_ordering_and_losing_accepted_salvage_discard() {
    let root = tempfile::tempdir().unwrap();
    let policy_path = root.path().join("policy.yaml");
    std::fs::write(
        root.path().join("decisions.py"),
        r#"
def decide(data, *, policy_config, capabilities):
    return {"mode": "allow"}
def dispose_salvage_pair(data, *, policy_config, capabilities):
    c1, c2 = data["candidates"][0]["branch_id"], data["candidates"][1]["branch_id"]
    return {"dispositions": {
        c1: {"actions": [{"intent": "Salvage", "results": [{"id": "a1", "files": [], "notification": "winner"}]}]},
        c2: {"actions": [
            {"intent": "Salvage", "results": [{"id": "a2", "files": [], "notification": "loser"}]},
            {"intent": "Discard"}
        ]},
    }}
"#,
    )
    .unwrap();
    std::fs::write(
        &policy_path,
        r#"
version: 1
language: python
files: [decisions.py]
select: {max_active_candidates: 2}
rebalance: false
rules:
  - name: builtin
    admit: {include: []}
    extent: {max_steps: 1}
    predict: {draft: {thinking: low}}
    effect: allow
    match: {exact: tool_output}
    dispose: {mode: promote_or_discard, gather: all}
  - name: custom
    admit: {include: []}
    extent: {max_steps: 1}
    predict: {draft: {thinking: low}}
    effect: allow
    match: {exact: tool_calls}
    dispose: {file: decisions.py, function: dispose_salvage_pair, gather: all}
"#,
    )
    .unwrap();
    let engine = PolicyEngine::default();
    let policy = engine.compile(&policy_path).unwrap();

    // Built-in promote_or_discard with [extent_reached, accepted] must discard c1 and promote c2.
    let builtin_out = engine
        .evaluate(
            &policy,
            Decision::Dispose,
            Some("builtin"),
            &json!({
                "chance_id": "chance-1",
                "candidates": [
                    {"branch_id": "c1", "resolution": "extent_reached"},
                    {"branch_id": "c2", "resolution": "accepted"}
                ],
                "context": {}
            }),
            None,
        )
        .unwrap();
    assert_eq!(builtin_out["dispositions"]["c1"]["actions"], json!([{"intent": "Discard"}]));
    assert_eq!(builtin_out["dispositions"]["c2"]["actions"], json!([{"intent": "Promote"}]));

    // perform_cohort_dispose must mark [Salvage] as compatible=true and [Salvage, Discard] as compatible=false.
    let (mut tree, _workspace) = task();
    tree.bind_local_policy(policy.digest(), policy.launch_modes());
    let chance = tree
        .admit_chance("authority", "op", "model", Some("custom".into()), json!({}), None, None)
        .unwrap();
    let AgentCommand::StartCandidate { branch_id: c1, .. } = tree.start_candidate(&chance, json!("g1")).unwrap() else { unreachable!() };
    let AgentCommand::StartCandidate { branch_id: c2, .. } = tree.start_candidate(&chance, json!("g2")).unwrap() else { unreachable!() };
    use crate::control_plane::gateway::agent::protocol::{ActionKind, ActionStatus};
    for (cid, aid) in [(&c1, "a1"), (&c2, "a2")] {
        tree.handle_message(AgentMessage::BranchStarted { branch_id: cid.clone() }).unwrap();
        tree.handle_message(AgentMessage::ActionStarted {
            task_id: String::new(), branch_id: cid.clone(), action_id: aid.into(),
            action_kind: ActionKind::ToolExecution, name: "read".into(), arguments: json!({"path":"a.rs"}),
            semantics: Vec::new(), parent_action_id: None, checkpoint: None, timestamp_ms: 1,
        }).unwrap();
        tree.handle_message(AgentMessage::ActionFinished {
            task_id: String::new(), branch_id: cid.clone(), action_id: aid.into(),
            action_kind: ActionKind::ToolExecution, status: ActionStatus::Succeeded,
            result: json!({"tool_name":"read","arguments":{"path":"a.rs"},"content":"ok"}),
            evidence: None, timestamp_ms: 2,
        }).unwrap();
    }
    let dispose_input = SpeculationCoordinator::prepare_dispose(
        &policy,
        &tree,
        &chance,
        &[(c1.clone(), Some("accepted".into())), (c2.clone(), Some("accepted".into()))],
    )
    .unwrap();
    let outcomes = SpeculationCoordinator::default()
        .perform_cohort_dispose(&policy, &engine, dispose_input)
        .unwrap();
    assert_eq!(outcomes.len(), 2);
    assert!(outcomes[0].outcome.compatible, "winner [Salvage] must be compatible");
    assert!(!outcomes[1].outcome.compatible, "losing [Salvage, Discard] must not be compatible");
}
