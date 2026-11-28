
use super::super::*;

pub(super) fn tree() -> SpeculativeTree {
    let mut tree = SpeculativeTree::new("agent-1".into());
    tree.workspace_root = PathBuf::from("/memory");
    tree
}


pub(super) fn partial_disposition(ledger: Value) -> PartialDisposition {
    PartialDisposition {
        selection: serde_json::from_value(ledger).unwrap(),
        notification: None,
        reuse: None,
    }
}
