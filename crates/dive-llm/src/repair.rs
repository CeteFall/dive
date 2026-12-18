use serde_json::Value;

/// Repairs common malformed JSON tool-call outputs emitted by local/quantized servers
/// (e.g., Markdown ```json fences or trailing commas).
pub fn repair_tool_arguments_json(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "{}".into();
    }
    let unfenced = trimmed
        .strip_prefix("```json")
        .or_else(|| trimmed.strip_prefix("```"))
        .map(|s| s.trim().strip_suffix("```").unwrap_or(s).trim())
        .unwrap_or(trimmed);

    if serde_json::from_str::<Value>(unfenced).is_ok() {
        return unfenced.to_string();
    }

    let cleaned = unfenced.replace(",}", "}").replace(",]", "]");
    if serde_json::from_str::<Value>(&cleaned).is_ok() {
        return cleaned;
    }

    unfenced.to_string()
}
