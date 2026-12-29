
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

pub(crate) const MAX_OUTPUT_PREVIEW_BYTES: usize = 256 * 1024;
pub(crate) const MAX_OUTPUT_PREVIEW_LIMIT: usize = 2 * 1024 * 1024;

pub(crate) fn extract_output_text_with_limit(value: &serde_json::Value, max_bytes: usize) -> (String, bool) {
    let max_bytes = max_bytes.min(MAX_OUTPUT_PREVIEW_LIMIT);
    if let Some(text) = value.as_str() {
        let end = text.floor_char_boundary(max_bytes);
        return (text[..end].to_owned(), end < text.len());
    }
    let mut content = String::new();
    let parts = value.as_array().into_iter().flatten()
        .filter_map(|part| part["text"].as_str());
    for (index, text) in parts.enumerate() {
        if index > 0 {
            if content.len() == max_bytes {
                return (content, true);
            }
            content.push('\n');
        }
        let end = text.floor_char_boundary(max_bytes - content.len());
        content.push_str(&text[..end]);
        if end < text.len() {
            return (content, true);
        }
    }
    (content, false)
}

pub(crate) fn extract_output_text_with_truncated(value: &serde_json::Value) -> (String, bool) {
    extract_output_text_with_limit(value, MAX_OUTPUT_PREVIEW_BYTES)
}

pub(crate) fn extract_output_text(value: &serde_json::Value) -> String {
    extract_output_text_with_truncated(value).0
}
