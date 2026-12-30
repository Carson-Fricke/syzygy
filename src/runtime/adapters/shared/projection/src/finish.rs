//! Terminal states accepted from a host that implements a completion interface.
use syzygy_runtime_contracts::model::{ErrorKind, ProviderError};

const UNUSABLE: &str = "provider completion was truncated or contained no answer/tool requests; continue with a smaller actionable step";

pub fn completion_failure(finish: Option<&str>, empty: bool) -> Option<ProviderError> {
    match finish {
        Some(
            "length"
            | "max_tokens"
            | "max_output_tokens"
            | "model_context_window_exceeded"
            | "truncated",
        ) => Some(ProviderError::truncated(UNUSABLE)),
        Some("content_filter" | "filtered" | "refusal") => {
            Some(ProviderError::filtered("the provider withheld its reply"))
        }
        None
        | Some("stop" | "end_turn" | "tool_calls" | "tool_use" | "completed" | "stop_sequence") => {
            empty.then(|| ProviderError::new(ErrorKind::Empty, UNUSABLE))
        }
        _ => Some(ProviderError::rejected(
            "provider ended without a complete reply",
        )),
    }
}
pub fn session_failure(reason: Option<&str>) -> ProviderError {
    match reason {
        Some("filtered" | "provider_filtered") => {
            ProviderError::filtered("the provider withheld its reply")
        }
        Some("truncated" | "provider_truncated") => ProviderError::truncated(UNUSABLE),
        _ => ProviderError::rejected("provider returned an interrupted message"),
    }
}
