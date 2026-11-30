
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
    let (mut tree, candidate) = promotion_tree();
    let command = request_promotion(&mut tree, &candidate);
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
            branch_id: candidate.clone(),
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
        branch_id: candidate.clone(),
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
            branch_id: candidate.clone(),
            operation_id: None,
            operation: CommandOperation::Promote,
            status: CommandStatus::Applied,
            generation,
            reason: None,
        })
        .unwrap();
    assert!(duplicate.is_empty());
    assert_eq!(tree.authority_branch_id.as_deref(), Some(candidate.as_str()));
}
