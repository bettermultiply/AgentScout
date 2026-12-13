
use super::super::*;
use super::support::*;
use crate::protocol::contract::RuntimeCapabilities;
use serde_json::json;

#[test]
fn candidate_shares_run_workspace_and_promotes() {
    let (mut tree, candidate) = promotion_tree();
    tree.transcripts.append("parent".into(), json!("after fork"));
    tree.transcripts.append(candidate.clone(), json!("candidate delta"));
    let AgentCommand::Promote { command_id, generation, .. } =
        request_promotion(&mut tree, &candidate)
    else {
        unreachable!();
    };
    assert_eq!(tree.authority_branch_id(), Some("parent"));
    let commands = tree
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
    assert!(
        commands
            .iter()
            .any(|command| matches!(command, AgentCommand::Discard { .. }))
    );
    assert_eq!(tree.authority_branch_id(), Some(candidate.as_str()));
    assert_eq!(
        tree.transcript_history(&candidate).cloned().collect::<Vec<_>>(),
        [json!("before fork"), json!("candidate delta")],
    );
}

#[test]
fn mismatch_discards_and_cleans_candidate() {
    let (mut tree, candidate) = promotion_tree();
    let commands = tree
        .discard_candidate(&candidate, DiscardedReason::MatchRejected, "test")
        .unwrap();
    assert!(
        commands
            .iter()
            .any(|command| matches!(command, AgentCommand::Discard { .. }))
    );
    let discard = commands
        .into_iter()
        .find_map(|command| match command {
            AgentCommand::Discard {
                command_id,
                generation,
                ..
            } => Some((command_id, generation)),
            _ => None,
        })
        .unwrap();
    let commands = tree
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
    let cleanup = commands
        .into_iter()
        .find_map(|command| match command {
            AgentCommand::Cleanup {
                command_id,
                generation,
                ..
            } => Some((command_id, generation)),
            _ => None,
        })
        .unwrap();
    tree.handle_message(AgentMessage::CommandResult {
        command_id: cleanup.0,
        branch_id: candidate.clone(),
        operation_id: None,
        operation: CommandOperation::Cleanup,
        status: CommandStatus::Applied,
        generation: cleanup.1,
        reason: None,
    })
    .unwrap();
    assert_eq!(tree.branches[&candidate].status, BranchStatus::Discarded);
    assert_eq!(tree.branches[&candidate].cleanup_state, CleanupState::Pending);
    assert!(!tree.task_writers_drained());
    let capabilities = RuntimeCapabilities::default();
    let actions = tree.progress(&capabilities).unwrap();
    let (id, operation) = actions.operations.into_iter().next().unwrap();
    assert!(matches!(operation, ControlOperation::Cleanup(branch) if branch == candidate));
    tree.complete_work(id, Err("Runtime busy".into())).unwrap();
    assert_eq!(tree.branches[&candidate].cleanup_state, CleanupState::Failed);
    assert!(!tree.task_writers_drained());
    assert!(tree.retry_cleanup().unwrap().is_empty());
    let actions = tree.progress(&capabilities).unwrap();
    let (id, operation) = actions.operations.into_iter().next().unwrap();
    assert!(matches!(operation, ControlOperation::Cleanup(branch) if branch == candidate));
    let actions = tree.complete_work(id, Ok(ControlResult::Completed)).unwrap();
    assert!(actions.operations.is_empty());
    assert_eq!(tree.branches[&candidate].cleanup_state, CleanupState::Done);
    assert!(tree.task_writers_drained());
}

#[test]
fn failed_promotion_discards_without_switching_authority() {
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
    let err = tree
        .handle_message(AgentMessage::CommandResult {
            command_id,
            branch_id: candidate.clone(),
            operation_id: None,
            operation: CommandOperation::Promote,
            status: CommandStatus::Failed,
            generation,
            reason: Some("failed".into()),
        })
        .unwrap_err();
    assert!(err.to_string().contains("Agent could not apply committed Runtime acceptance"));
    assert_eq!(tree.authority_branch_id.as_deref(), Some("parent"));
    assert_eq!(tree.branches[&candidate].status, BranchStatus::Discarded);
}

#[test]
fn branch_failure_during_promotion_waits_for_promote_result() {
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

    let commands = tree
        .handle_message(AgentMessage::BranchFailed {
            branch_id: candidate.clone(),
            reason: "429".into(),
        })
        .unwrap();

    assert!(commands.is_empty());
    assert_eq!(tree.branches[&candidate].status, BranchStatus::Promoting);
    assert_eq!(tree.authority_branch_id.as_deref(), Some("parent"));
    assert!(tree.authority_failure().is_none());

    let commands = tree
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

    assert_eq!(tree.authority_branch_id.as_deref(), Some(candidate.as_str()));
    assert_eq!(tree.branches[&candidate].status, BranchStatus::Promoted);
    assert!(tree.authority_failure().is_some());
    assert!(commands.iter().any(|command| matches!(
        command,
        AgentCommand::Discard { branch_id, .. } if branch_id == "parent"
    )));
}

#[test]
fn late_promote_result_after_failed_promotion_is_ignored() {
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
    tree.handle_message(AgentMessage::BranchFailed {
        branch_id: candidate.clone(),
        reason: "429".into(),
    })
    .unwrap();
    let err = tree.handle_message(AgentMessage::CommandResult {
        command_id: command_id.clone(),
        branch_id: candidate.clone(),
        operation_id: None,
        operation: CommandOperation::Promote,
        status: CommandStatus::Failed,
        generation,
        reason: Some("promote rejected".into()),
    })
    .unwrap_err();
    assert!(err.to_string().contains("Agent could not apply committed Runtime acceptance"));
    assert_eq!(tree.branches[&candidate].status, BranchStatus::Discarded);
    assert_eq!(tree.authority_branch_id.as_deref(), Some("parent"));

    let commands = tree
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

    assert!(commands.is_empty());
    assert_eq!(tree.branches[&candidate].status, BranchStatus::Discarded);
    assert_eq!(tree.authority_branch_id.as_deref(), Some("parent"));
    assert!(tree.authority_failure().is_none());
}

#[test]
fn candidate_completion_only_marks_readiness_and_cleanup_failure_is_not_cleaned() {
    let mut tree = tree();
    tree.insert_branch("candidate", None, BranchRole::Candidate, BranchStatus::Running, None, (None, None)).unwrap();
    tree.branch_mut("candidate").unwrap().environment_id = Some("environment-candidate".into());
    tree.handle_message(AgentMessage::ActionStarted {
        task_id: tree.execution_id.clone(),
        branch_id: "candidate".into(),
        action_id: "inference".into(),
        action_kind: ActionKind::ModelInference,
        parent_action_id: None,
        name: "model".into(),
        arguments: Value::Null, checkpoint: None,
        timestamp_ms: 0,
    })
    .unwrap();
    tree.handle_message(AgentMessage::ActionFinished {
        task_id: tree.execution_id.clone(),
        branch_id: "candidate".into(),
        action_id: "inference".into(),
        action_kind: ActionKind::ModelInference,
        status: ActionStatus::Succeeded,
        result: Value::Null,
        evidence: None,
        timestamp_ms: 0,
    })
    .unwrap();
    assert_eq!(tree.branches["candidate"].status, BranchStatus::Finished);
    let command = tree.begin_cleanup("candidate").unwrap();
    let (command_id, generation) = match command {
        AgentCommand::Cleanup {
            command_id,
            generation,
            ..
        } => (command_id, generation),
        _ => unreachable!(),
    };
    tree.handle_message(AgentMessage::CommandResult {
        command_id,
        branch_id: "candidate".into(),
        operation_id: None,
        operation: CommandOperation::Cleanup,
        status: CommandStatus::Failed,
        generation,
        reason: Some("busy".into()),
    })
    .unwrap();
    assert_eq!(tree.branches["candidate"].status, BranchStatus::Discarded);
    assert_eq!(tree.branches["candidate"].cleanup_state, CleanupState::Failed);
    assert!(!tree.task_writers_drained());
    let command = tree.begin_cleanup("candidate").unwrap();
    let AgentCommand::Cleanup {
        command_id,
        generation,
        ..
    } = command
    else {
        unreachable!()
    };
    tree.handle_message(AgentMessage::CommandResult {
        command_id,
        branch_id: "candidate".into(),
        operation_id: None,
        operation: CommandOperation::Cleanup,
        status: CommandStatus::Applied,
        generation,
        reason: None,
    })
    .unwrap();
    assert_eq!(
        tree.branches["candidate"].execution_state.agent,
        AgentExecutionState::Released
    );
    tree.handle_message(AgentMessage::BranchStarted {
        branch_id: "candidate".into(),
    })
    .unwrap();
    assert_eq!(
        tree.branches["candidate"].execution_state.agent,
        AgentExecutionState::Released
    );
    assert_eq!(
        tree.branches["candidate"].execution_state.runtime,
        RuntimeExecutionState::Unknown
    );
}
