use super::*;
use crate::protocol::contract::RuntimeCapabilities;
use serde_json::json;

fn running_task() -> (SpeculativeTree, AgentCommand) {
    let mut tree = SpeculativeTree::new("agent".into());
    tree.create_authority("authority", "").unwrap();
    tree.bind_environment("authority", "env".into()).unwrap();
    tree.handle_message(AgentMessage::BranchStarted { branch_id: "authority".into() }).unwrap();
    assert!(tree.continue_authority("prompt".into()).unwrap().is_some());
    let chance = tree.admit_chance("authority", "model-action", "model", None, json!({}), None, Some(100)).unwrap();
    let start = tree.start_candidate(&chance, json!({})).unwrap();
    // Leave the Candidate live after the Authority's wait point has resolved.
    tree.record_authority_outcome(&chance, json!({}), None).unwrap();
    (tree, start)
}

fn finish_turn(tree: &mut SpeculativeTree) {
    tree.handle_message(AgentMessage::TurnCompleted { branch_id: "authority".into() }).unwrap();
    assert!(tree.task_finishing());
}

fn fail_cleanup(tree: &mut SpeculativeTree, start: &AgentCommand) {
    let discard = tree.delivery_failed(start, "no start receipt".into()).unwrap();
    assert!(matches!(discard.as_slice(), [AgentCommand::Discard { .. }]));
    let cleanup = tree.delivery_failed(&discard[0], "no discard receipt".into()).unwrap();
    assert!(matches!(cleanup.as_slice(), [AgentCommand::Cleanup { .. }]));
    tree.delivery_failed(&cleanup[0], "no cleanup receipt".into()).unwrap();
    assert_eq!(tree.branches[start.branch_id()].cleanup_state, CleanupState::Failed);
}

fn apply_cleanup(tree: &mut SpeculativeTree, command: &AgentCommand) {
    let AgentCommand::Cleanup { branch_id, command_id, generation, .. } = command else {
        panic!("expected Cleanup, got {command:?}");
    };
    tree.handle_message(AgentMessage::CommandResult {
        branch_id: branch_id.clone(), command_id: command_id.clone(), generation: *generation,
        operation_id: None, operation: CommandOperation::Cleanup, status: CommandStatus::Applied,
        reason: None,
    }).unwrap();
}

#[test]
fn failed_start_cleanup_retries_before_materialization() {
    let (mut tree, start) = running_task();
    fail_cleanup(&mut tree, &start);
    finish_turn(&mut tree);
    let actions = tree.progress(&RuntimeCapabilities::default()).unwrap();
    assert!(tree.start_materialization().is_none());
    assert!(matches!(actions.commands.as_slice(), [AgentCommand::Cleanup { .. }]), "missing cleanup retry: {:?}", actions.commands);
    apply_cleanup(&mut tree, &actions.commands[0]);
    assert!(tree.start_materialization().is_some());
}

#[test]
fn pending_discard_cleanup_without_command_is_reissued() {
    let (mut tree, start) = running_task();
    tree.discard_candidate(start.branch_id(), DiscardedReason::Failed, "discard candidate").unwrap();
    tree.pending_commands.retain(|_, command| command.branch_id != start.branch_id());
    assert_eq!(tree.branches[start.branch_id()].cleanup_state, CleanupState::Pending);
    let actions = tree.progress(&RuntimeCapabilities::default()).unwrap();
    assert!(matches!(actions.commands.as_slice(), [AgentCommand::Cleanup { .. }]), "missing cleanup command: {:?}", actions.commands);
    assert!(tree.progress(&RuntimeCapabilities::default()).unwrap().commands.is_empty());
}

#[test]
fn completed_authority_discards_live_non_yielded_candidate() {
    let (mut tree, start) = running_task();
    assert!(!tree.branches[start.branch_id()].yielded);
    finish_turn(&mut tree);
    let actions = tree.progress(&RuntimeCapabilities::default()).unwrap();
    assert!(tree.start_materialization().is_none());
    assert!(matches!(actions.commands.as_slice(), [AgentCommand::Discard { .. }]), "missing discard: {:?}", actions.commands);
    let commands = tree.delivery_failed(&actions.commands[0], "no discard receipt".into()).unwrap();
    apply_cleanup(&mut tree, &commands[0]);
    assert!(tree.start_materialization().is_some());
}

#[test]
fn exhausted_candidate_cleanup_does_not_block_materialization_or_shutdown() {
    let (mut tree, start) = running_task();
    fail_cleanup(&mut tree, &start);
    finish_turn(&mut tree);
    let mut retries = 0;
    for _ in 0..3 {
        let actions = tree.progress(&RuntimeCapabilities::default()).unwrap();
        for cmd in actions.commands {
            assert!(matches!(cmd, AgentCommand::Cleanup { .. }));
            retries += 1;
            tree.delivery_failed(&cmd, "no cleanup receipt".into()).unwrap();
        }
    }
    assert_eq!(tree.branches[start.branch_id()].cleanup_state, CleanupState::Failed);
    tree.branch_mut(start.branch_id()).unwrap().active_actions.insert("stale".into(), ActionRecord {
        action_kind: ActionKind::ToolExecution, name: "bash".into(), arguments: None,
        parent_action_id: None, started_at_ms: Some(1), progress: None,
    });
    let materialization = tree.start_materialization();
    let commands = tree.begin_shutdown().unwrap();
    assert!(matches!(commands.as_slice(), [AgentCommand::Cleanup { .. }]));
    apply_cleanup(&mut tree, &commands[0]);
    let shutdown = tree.shutdown_ready().map_err(|error| error.to_string());
    assert_eq!((materialization.is_some(), shutdown, retries), (true, Ok(true), 2));
}
