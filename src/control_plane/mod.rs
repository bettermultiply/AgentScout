
pub mod speculative_tree;
pub mod coordination;
pub mod gateway;
pub mod history;
pub mod ledger;
pub mod observation;
pub mod policy;

pub mod system_log;
pub mod ui_projection;

pub(crate) fn action_exit_code(result: &serde_json::Value) -> Option<i64> {
    result["exit_code"]
        .as_i64()
        .or_else(|| result["details"]["exitCode"].as_i64())
}
