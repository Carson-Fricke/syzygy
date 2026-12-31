//! Map a failed Messages stream event to an actionable provider error.
use serde_json::Value;
use syzygy_runtime_contracts::model::{ErrorKind, ProviderError};

const DETAIL_LIMIT: usize = 500;

/// An error Anthropic reported inside a stream that had started.
pub(super) fn stream_error(error: &Value) -> ProviderError {
    let kind = error["type"].as_str().unwrap_or("error");
    let detail: String = error["message"]
        .as_str()
        .unwrap_or("no details")
        .chars()
        .take(DETAIL_LIMIT)
        .collect();
    let message = format!("Anthropic stopped the response ({kind}): {detail}");
    let kind = match kind {
        "overloaded_error" | "api_error" | "rate_limit_error" | "timeout_error" => {
            ErrorKind::Transient { retry_after: None }
        }
        "authentication_error" | "permission_error" | "billing_error" => ErrorKind::Auth,
        _ => ErrorKind::Rejected,
    };
    ProviderError::new(kind, message)
}
