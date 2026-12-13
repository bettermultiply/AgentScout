
use super::super::*;

pub(super) fn tree() -> SpeculativeTree {
    let mut tree = SpeculativeTree::new("agent-1".into());
    tree.workspace_root = PathBuf::from("/memory");
    tree
}


pub(super) fn partial_disposition(ledger: Value) -> PartialDisposition {
    PartialDisposition {
        results: serde_json::from_value(ledger["results"].clone()).unwrap(),
        reuse: None,
        model_output: ledger.get("model_output").cloned().filter(|value| !value.is_null()),
    }
}

pub(super) fn single_dispose(candidate: &str, outcome: ValidationOutcome) -> ControlResult {
    ControlResult::Dispositions(vec![BranchDispositionOutcome {
        branch_id: candidate.to_owned(),
        outcome,
    }])
}

pub(super) fn complete_match_and_dispose(
    tree: &mut SpeculativeTree,
    candidate: &str,
    verdict: &str,
    outcome: ValidationOutcome,
) -> ControlActions {
    let capabilities = crate::protocol::contract::RuntimeCapabilities::default();
    let actions = tree.progress(&capabilities).unwrap();
    let match_id = actions.operations.iter().find_map(|(id, operation)| {
        matches!(operation, ControlOperation::Match(branch) if branch == candidate).then_some(*id)
    }).expect("candidate must be ready for match");
    tree.complete_work(match_id, Ok(ControlResult::Match(MatchOutcome {
        verdict: verdict.into(),
        policy_error: None,
        reusable_tools: Vec::new(), salvageable_results: Vec::new(), details: Value::Null,
        audit: None,
        validated_at_ms: None,
        validation_duration_ms: None,
    }))).unwrap();
    let actions = tree.progress(&capabilities).unwrap();
    let dispose_id = actions.operations.iter().find_map(|(id, operation)| {
        matches!(operation, ControlOperation::Dispose(_, entries) if entries.iter().any(|b| b == candidate)).then_some(*id)
    }).expect("candidate must be ready for dispose");
    tree.complete_work(dispose_id, Ok(single_dispose(candidate, outcome))).unwrap()
}

pub(in crate::control_plane) fn admit_request(tree: &mut SpeculativeTree, request: BeforeActionRequest) {
    let actions = tree.before_action(request).unwrap();
    if let Some((eval_id, _)) = actions.operations.first() {
        tree.complete_work(
            *eval_id,
            Ok(ControlResult::BeforeAction(BeforeActionOutcome::Admit { rule_name: "default".into() })),
        ).unwrap();
    }
}

pub(in crate::control_plane) fn advance_to_runtime_promote(
    tree: &mut SpeculativeTree,
    candidate: &str,
    commands: &[AgentCommand],
) -> u64 {
    let capabilities = crate::protocol::contract::RuntimeCapabilities::default();
    let ack = |tree: &mut SpeculativeTree, cmds: &[AgentCommand], suspended: bool| {
        let (command_id, generation) = cmds.iter().find_map(|cmd| match cmd {
            AgentCommand::PrepareAcceptance { branch_id, command_id, generation, target_suspended, .. }
                if branch_id == candidate && *target_suspended == suspended => Some((command_id.clone(), *generation)),
            _ => None,
        }).expect("expected PrepareAcceptance command");
        tree.handle_message(AgentMessage::CommandResult {
            branch_id: candidate.to_owned(), command_id, generation, operation_id: None,
            operation: CommandOperation::PrepareAcceptance, status: CommandStatus::Applied, reason: None,
        }).unwrap();
    };
    ack(tree, commands, false);
    let suspend_op = tree.progress(&capabilities).unwrap().operations.into_iter().find_map(|(id, op)| {
        matches!(op, ControlOperation::SuspendAcceptance(ref b) if b == candidate).then_some(id)
    }).expect("Parking receipt must schedule SuspendAcceptance");
    let step2 = tree.complete_work(suspend_op, Ok(ControlResult::Completed)).unwrap();
    ack(tree, &step2.commands, true);
    tree.progress(&capabilities).unwrap().operations.into_iter().find_map(|(id, op)| {
        matches!(op, ControlOperation::Promote(ref b, _) if b == candidate).then_some(id)
    }).expect("Preparing receipt must schedule ControlOperation::Promote")
}

pub(super) fn request_promotion(tree: &mut SpeculativeTree, candidate: &str) -> AgentCommand {
    let actions = complete_match_and_dispose(tree, candidate, "compatible", ValidationOutcome {
        compatible: true,
        verdict: "compatible".into(),
        policy_error: None,
        validated_at_ms: None, validation_duration_ms: None,
        intent: DispositionIntent::Promote { notification: None },
        audit: None,
    });
    if tree.branches[candidate].environment_id.is_none() {
        return actions.commands.into_iter()
            .find(|command| matches!(command, AgentCommand::Promote { branch_id, .. } if branch_id == candidate))
            .expect("unbound promotion must request Agent promotion");
    }
    let parent_id = tree.branches[candidate].parent_branch_id.as_deref().unwrap();
    let parent_env = tree.branches[parent_id].environment_id().unwrap_or("environment-parent").to_owned();
    let promotion = advance_to_runtime_promote(tree, candidate, &actions.commands);
    tree.complete_work(
        promotion,
        Ok(ControlResult::Acceptance(
            Some(crate::protocol::contract::Acceptance::Full),
            Some(crate::protocol::contract::ExecutionAccess {
                environment_id: parent_env,
                transport: "unix".into(),
                address: "/tmp/fake.sock".into(),
            }),
            None,
        )),
    ).unwrap().commands.into_iter()
        .find(|command| matches!(command, AgentCommand::Promote { branch_id, .. } if branch_id == candidate))
        .expect("Runtime receipt must request Agent promotion")
}

pub(super) fn promotion_tree() -> (SpeculativeTree, String) {
    let mut tree = tree();
    tree.create_authority("parent", "").unwrap();
    tree.handle_message(AgentMessage::BranchStarted { branch_id: "parent".into() }).unwrap();
    tree.bind_environment("parent", "environment-parent".into()).unwrap();
    tree.transcripts.append("parent".into(), serde_json::json!("before fork"));
    let chance = tree.admit_chance("parent", "op", "tool", Some("default".into()), Value::Null, None, None).unwrap();
    let AgentCommand::StartCandidate { branch_id, .. } = tree.start_candidate(&chance, Value::Null).unwrap() else {
        unreachable!();
    };
    tree.bind_environment(&branch_id, "environment-candidate".into()).unwrap();
    tree.handle_message(AgentMessage::BranchStarted { branch_id: branch_id.clone() }).unwrap();
    tree.record_authority_outcome(&chance, Value::Null, None).unwrap();
    (tree, branch_id)
}
