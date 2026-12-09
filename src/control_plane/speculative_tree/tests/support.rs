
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

pub(super) fn request_promotion(tree: &mut SpeculativeTree, candidate: &str) -> AgentCommand {
    let capabilities = crate::protocol::contract::RuntimeCapabilities::default();
    let actions = tree.progress(&capabilities).unwrap();
    let validation = actions.operations.iter().find_map(|(id, operation)| {
        matches!(operation, ControlOperation::Validate(branch) if branch == candidate).then_some(*id)
    }).expect("candidate must be ready for validation");
    let actions = tree.complete_work(validation, Ok(ControlResult::Validation(ValidationOutcome {
        compatible: true,
        verdict: "compatible".into(),
        validated_at_ms: None, validation_duration_ms: None,
        intent: DispositionIntent::LegacyPromote { notification: None },
        audit: None,
    }))).unwrap();
    let promotion = actions.operations.iter().find_map(|(id, operation)| {
        matches!(operation, ControlOperation::Promote(branch, _) if branch == candidate).then_some(*id)
    }).expect("validation must request Runtime promotion");
    tree.complete_work(promotion, Ok(ControlResult::Completed)).unwrap().commands.into_iter()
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
