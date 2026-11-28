
use super::super::*;
use super::support::*;

#[test]
fn failed_event_cancels_only_unpublished_resolves_and_work() {
    let mut tree = tree();
    tree.create_authority("authority", "").unwrap();
    let sent = tree.resolve_pending("authority", "sent", serde_json::json!({"phase":"execute"})).unwrap();
    let mut actions = ControlActions::default();
    tree.schedule(ControlOperation::Rebalance, &mut actions);
    let checkpoint = tree.dispatch_checkpoint();

    let unsent = tree.resolve_pending("authority", "unsent", serde_json::json!({"phase":"execute"})).unwrap();
    tree.schedule(ControlOperation::Rebalance, &mut actions);
    assert!(tree.discard_undispatched(checkpoint).is_empty());
    let AgentCommand::ResolvePending { command_id, .. } = unsent else { unreachable!() };
    assert!(!tree.pending_commands.contains_key(&command_id));
    assert_eq!(tree.pending_work.keys().copied().collect::<Vec<_>>(), [actions.operations[0].0]);
    let AgentCommand::ResolvePending { command_id, operation_id, generation, .. } = sent else { unreachable!() };
    tree.handle_message(AgentMessage::CommandResult {
        command_id, branch_id: "authority".into(), operation_id: Some(operation_id),
        operation: CommandOperation::ResolvePending, status: CommandStatus::Applied,
        generation, reason: None,
    }).unwrap();
    assert!(!tree.pending_commands());
}

#[test]
fn policy_state_versions_reject_an_async_write_even_after_the_value_is_restored() {
    use serde_json::json;

    let mut tree = tree();
    tree.create_authority("authority", "").unwrap();
    let mut scheduled = ControlActions::default();
    let patch = |value| Ok(ControlResult::WithPolicyState {
        result: Box::new(ControlResult::Rebalance(vec![])),
        updates: BTreeMap::from([("authority".into(), json!({"key": value}).as_object().unwrap().clone())]),
    });
    tree.schedule(ControlOperation::Rebalance, &mut scheduled);
    tree.complete_work(scheduled.operations[0].0, patch(0)).unwrap();
    tree.schedule(ControlOperation::Rebalance, &mut scheduled);
    let stale = scheduled.operations[1].0;
    for value in [1, 0] {
        tree.schedule(ControlOperation::Rebalance, &mut scheduled);
        tree.complete_work(scheduled.operations.last().unwrap().0, patch(value)).unwrap();
    }
    assert_eq!(tree.branches["authority"].policy_state["key"], json!(0));
    let mut tree: SpeculativeTree = serde_json::from_value(serde_json::to_value(tree).unwrap()).unwrap();
    assert!(tree.branches["authority"].policy_state.is_empty());
    tree.complete_work(stale, patch(99)).unwrap();
    assert!(tree.branches["authority"].policy_state.is_empty());
}

#[test]
fn command_results_require_exact_pending_identity_and_are_consumed() {
    let mut tree = tree();
    tree.branches.insert(
        "parent".into(),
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
            branch_id: "parent".into(),
            environment_id: Some("environment-parent".into()),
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
            parent_branch_id: Some("parent".into()),
            role: BranchRole::Candidate,
            status: BranchStatus::Running,
            generation: 2,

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
    tree.authority_branch_id = Some("parent".into());
    let command = tree.accept_candidate("candidate").unwrap().remove(0);
    let (command_id, generation) = match command {
        AgentCommand::Promote {
            command_id,
            generation,
            ..
        } => (command_id, generation),
        _ => unreachable!(),
    };
    let stale = tree
        .handle_message(AgentMessage::CommandResult {
            command_id: command_id.clone(),
            branch_id: "candidate".into(),
            operation_id: None,
            operation: CommandOperation::Promote,
            status: CommandStatus::Applied,
            generation: generation + 1,
            reason: None,
        })
        .unwrap();
    assert!(stale.is_empty());
    assert_eq!(tree.authority_branch_id.as_deref(), Some("parent"));
    tree.handle_message(AgentMessage::CommandResult {
        command_id: command_id.clone(),
        branch_id: "candidate".into(),
        operation_id: None,
        operation: CommandOperation::Promote,
        status: CommandStatus::Applied,
        generation,
        reason: None,
    })
    .unwrap();
    let duplicate = tree
        .handle_message(AgentMessage::CommandResult {
            command_id,
            branch_id: "candidate".into(),
            operation_id: None,
            operation: CommandOperation::Promote,
            status: CommandStatus::Applied,
            generation,
            reason: None,
        })
        .unwrap();
    assert!(duplicate.is_empty());
    assert_eq!(tree.authority_branch_id.as_deref(), Some("candidate"));
}
#[test]
fn text_prompts_wait_for_authority_and_cached_commands_survive_authority_change() {
    use crate::control_plane::coordination::{execution::project_tree_events, interaction::Interaction};
    use crate::control_plane::gateway::agent::protocol::UiPrompt;
    use crate::control_plane::observation::ObservationContent;
    use serde_json::json;
    let mut tree = tree();
    tree.create_authority("authority", "").unwrap();
    let mut candidate = tree.branches["authority"].clone();
    candidate.branch_id = "candidate".into();
    candidate.role = BranchRole::Candidate;
    tree.branches.insert("candidate".into(), candidate);
    let mut interaction = Interaction::default();
    project_tree_events(&mut tree, &mut interaction);
    interaction.drain_observations();
    interaction.agent(&tree, AgentMessage::UiPromptRequested {
        branch_id: "candidate".into(),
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
    tree.change_authority("candidate").unwrap();
    project_tree_events(&mut tree, &mut interaction);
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
    assert!(interaction.drain_observations().iter().any(|o| matches!(o, ObservationContent::CommandsListed { branch_id, commands, .. } if branch_id == "candidate" && commands[0]["name"] == "loaded")));
    interaction.agent(&tree, AgentMessage::UiPromptRequested {
        branch_id: "candidate".into(),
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
    tree.change_authority("authority").unwrap();
    project_tree_events(&mut tree, &mut interaction);
    assert!(interaction.drain_ui_commands().iter().any(|c| matches!(c, AgentCommand::UiPromptAnswer { prompt_id, cancelled: true, .. } if prompt_id == "cancel")));
    assert!(
        interaction.answer_ui_prompt(&tree, "cancel".into(), json!("late"), false)
            .is_err()
    );
}
