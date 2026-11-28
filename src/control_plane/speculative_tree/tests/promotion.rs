
use super::super::*;
use super::support::*;
use crate::protocol::contract::RuntimeCapabilities;
use serde_json::json;

#[test]
fn candidate_shares_run_workspace_and_promotes() {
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
    tree.transcripts.append("parent".into(), json!("before fork"));
    tree.transcripts.fork("candidate", "parent");
    tree.transcripts.append("parent".into(), json!("after fork"));
    tree.transcripts.append("candidate".into(), json!("candidate delta"));
    let commands = tree.accept_candidate("candidate").unwrap();
    assert!(
        commands
            .iter()
            .any(|command| matches!(command, AgentCommand::Promote { .. }))
    );
    assert_eq!(tree.authority_branch_id.as_deref(), Some("parent"));
    assert_eq!(tree.branches["parent"].status, BranchStatus::Running);
    let promote = commands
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
    let commands = tree
        .handle_message(AgentMessage::CommandResult {
            command_id: promote.0,
            branch_id: "candidate".into(),
            operation_id: None,
            operation: CommandOperation::Promote,
            status: CommandStatus::Applied,
            generation: promote.1,
            reason: None,
        })
        .unwrap();
    assert!(
        commands
            .iter()
            .any(|command| matches!(command, AgentCommand::Discard { .. }))
    );
    assert_eq!(tree.authority_branch_id.as_deref(), Some("candidate"));
    let snapshot = serde_json::to_value(&tree).unwrap();
    assert_eq!(snapshot["transcripts"]["candidate"], json!({
        "fork_len": 1, "entries": ["before fork", "candidate delta"],
    }));
}

#[test]
fn mismatch_discards_and_cleans_candidate() {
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
    let commands = tree
        .discard_candidate("candidate", DiscardedReason::MatchRejected, "test")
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
            branch_id: "candidate".into(),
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
        branch_id: "candidate".into(),
        operation_id: None,
        operation: CommandOperation::Cleanup,
        status: CommandStatus::Applied,
        generation: cleanup.1,
        reason: None,
    })
    .unwrap();
    assert_eq!(tree.branches["candidate"].status, BranchStatus::Discarded);
    assert_eq!(tree.branches["candidate"].cleanup_state, CleanupState::Pending);
    assert!(!tree.task_writers_drained());
    let capabilities = RuntimeCapabilities::default();
    let actions = tree.progress(&capabilities).unwrap();
    let (id, operation) = actions.operations.into_iter().next().unwrap();
    assert!(matches!(operation, ControlOperation::Cleanup(branch) if branch == "candidate"));
    tree.complete_work(id, Err("Runtime busy".into())).unwrap();
    assert_eq!(tree.branches["candidate"].cleanup_state, CleanupState::Failed);
    assert!(!tree.task_writers_drained());
    assert!(tree.retry_cleanup().unwrap().is_empty());
    let actions = tree.progress(&capabilities).unwrap();
    let (id, operation) = actions.operations.into_iter().next().unwrap();
    assert!(matches!(operation, ControlOperation::Cleanup(branch) if branch == "candidate"));
    let actions = tree.complete_work(id, Ok(ControlResult::Completed)).unwrap();
    assert!(actions.operations.is_empty());
    assert_eq!(tree.branches["candidate"].cleanup_state, CleanupState::Done);
    assert!(tree.task_writers_drained());
}

#[test]
fn failed_promotion_discards_without_switching_authority() {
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
    let commands = tree
        .handle_message(AgentMessage::CommandResult {
            command_id,
            branch_id: "candidate".into(),
            operation_id: None,
            operation: CommandOperation::Promote,
            status: CommandStatus::Failed,
            generation,
            reason: Some("failed".into()),
        })
        .unwrap();
    assert!(
        commands
            .iter()
            .any(|command| matches!(command, AgentCommand::Discard { .. }))
    );
    assert_eq!(tree.authority_branch_id.as_deref(), Some("parent"));
    assert_eq!(tree.branches["candidate"].status, BranchStatus::Discarded);
}

#[test]
fn branch_failure_during_promotion_waits_for_promote_result() {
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

    let commands = tree
        .handle_message(AgentMessage::BranchFailed {
            branch_id: "candidate".into(),
            reason: "429".into(),
        })
        .unwrap();

    assert!(commands.is_empty());
    assert_eq!(tree.branches["candidate"].status, BranchStatus::Promoting);
    assert_eq!(tree.authority_branch_id.as_deref(), Some("parent"));
    assert!(tree.authority_failure().is_none());

    let commands = tree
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

    assert_eq!(tree.authority_branch_id.as_deref(), Some("candidate"));
    assert_eq!(tree.branches["candidate"].status, BranchStatus::Promoted);
    assert!(tree.authority_failure().is_some());
    assert!(commands.iter().any(|command| matches!(
        command,
        AgentCommand::Discard { branch_id, .. } if branch_id == "parent"
    )));
}

#[test]
fn late_promote_result_after_failed_promotion_is_ignored() {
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
    tree.handle_message(AgentMessage::BranchFailed {
        branch_id: "candidate".into(),
        reason: "429".into(),
    })
    .unwrap();
    tree.handle_message(AgentMessage::CommandResult {
        command_id: command_id.clone(),
        branch_id: "candidate".into(),
        operation_id: None,
        operation: CommandOperation::Promote,
        status: CommandStatus::Failed,
        generation,
        reason: Some("promote rejected".into()),
    })
    .unwrap();
    assert_eq!(tree.branches["candidate"].status, BranchStatus::Discarded);
    assert_eq!(tree.authority_branch_id.as_deref(), Some("parent"));

    let commands = tree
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

    assert!(commands.is_empty());
    assert_eq!(tree.branches["candidate"].status, BranchStatus::Discarded);
    assert_eq!(tree.authority_branch_id.as_deref(), Some("parent"));
    assert!(tree.authority_failure().is_none());
}

#[test]
fn candidate_completion_only_marks_readiness_and_cleanup_failure_is_not_cleaned() {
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
            environment_id: Some("environment-candidate".into()),
            parent_branch_id: None,
            role: BranchRole::Candidate,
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
    tree.handle_message(AgentMessage::ActionStarted {
        task_id: tree.execution_id.clone(),
        branch_id: "candidate".into(),
        action_id: "inference".into(),
        action_kind: ActionKind::ModelInference,
        parent_action_id: None,
        name: "model".into(),
        arguments: Value::Null,
        checkpoint: None,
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
