//! Neutral hosted completion checks after the caller decodes the terminal reason.
use syzygy_runtime_contracts::model::{ErrorKind, ProviderError, ProviderOutcome};

pub fn completion_failure(outcome: ProviderOutcome, empty: bool) -> Option<ProviderError> {
    match outcome {
        ProviderOutcome::Completed => empty.then(|| {
            ProviderError::new(
                ErrorKind::Empty,
                "provider completion contained no answer or tool requests",
            )
        }),
        ProviderOutcome::Truncated => Some(ProviderError::truncated(
            "provider completion was truncated",
        )),
        ProviderOutcome::Filtered => {
            Some(ProviderError::filtered("the provider withheld its reply"))
        }
        ProviderOutcome::Failed => Some(ProviderError::rejected(
            "provider ended without a complete reply",
        )),
    }
}

pub fn session_failure(outcome: ProviderOutcome) -> ProviderError {
    match outcome {
        ProviderOutcome::Filtered | ProviderOutcome::Truncated => {
            completion_failure(outcome, false).expect("failed completion")
        }
        _ => ProviderError::rejected("provider returned an interrupted message"),
    }
}
