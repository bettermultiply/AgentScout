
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

pub(crate) fn extract_output_text(value: &serde_json::Value) -> String {
    const MAX_BYTES: usize = 8 * 1024;
    if let Some(text) = value.as_str() {
        return text[..text.floor_char_boundary(MAX_BYTES)].to_owned();
    }
    let mut content = String::new();
    for (index, text) in value
        .as_array()
        .into_iter()
        .flatten()
        .take(16)
        .filter_map(|part| part["text"].as_str())
        .enumerate()
    {
        if content.len() == MAX_BYTES {
            break;
        }
        if index > 0 {
            content.push('\n');
        }
        let remaining = MAX_BYTES - content.len();
        let end = text.floor_char_boundary(remaining);
        content.push_str(&text[..end]);
        if end < text.len() {
            break;
        }
    }
    content
}
