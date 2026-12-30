//! Convert one native provider usage snapshot to the runtime's token counts.

use serde_json::Value;
use syzygy_runtime_contracts::model::TokenUsage;

/// Decode a final or cumulative usage object. Never sum successive
/// snapshots from the same stream.
pub fn token_usage(value: &Value) -> Option<TokenUsage> {
    let count = |key: &str| value.get(key).and_then(Value::as_u64);
    let detail = |group: &str, key: &str| value.get(group)?.get(key)?.as_u64();
    let read = count("cache_read_input_tokens");
    let written = count("cache_creation_input_tokens");
    // Claude reports uncached input separately. Chat and Responses
    // already include cached tokens in their top-level input count.
    let input_tokens = count("prompt_tokens").or_else(|| {
        count("input_tokens")?
            .checked_add(read.unwrap_or_default())?
            .checked_add(written.unwrap_or_default())
    });
    TokenUsage {
        input_tokens,
        output_tokens: count("completion_tokens").or_else(|| count("output_tokens")),
        total_tokens: count("total_tokens"),
        reasoning_tokens: detail("completion_tokens_details", "reasoning_tokens")
            .or_else(|| detail("output_tokens_details", "reasoning_tokens"))
            .or_else(|| count("reasoning_tokens")),
        cached_input_tokens: read
            .or_else(|| detail("prompt_tokens_details", "cached_tokens"))
            .or_else(|| detail("input_tokens_details", "cached_tokens"))
            .or_else(|| count("cached_input_tokens")),
        cache_creation_input_tokens: written
            .or_else(|| detail("prompt_tokens_details", "cache_write_tokens")),
        ..TokenUsage::default()
    }
    .normalized()
}
