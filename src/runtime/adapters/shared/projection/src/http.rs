//! HTTP handling shared by streaming provider adapters.

use std::time::{Duration, SystemTime};

use serde_json::{Value, json};
use syzygy_runtime_contracts::model::{ErrorKind, ProviderError};

use crate::{FrameError, StreamError, token_usage};

/// Whether a `Content-Type` value names a server-sent event stream.
pub fn is_event_stream(content_type: &str) -> bool {
    content_type
        .split(';')
        .next()
        .is_some_and(|media| media.trim().eq_ignore_ascii_case("text/event-stream"))
}

/// Read a `Retry-After` header: a delay in seconds, whole or fractional, or an
/// HTTP date. A delay or date in the past means no wait.
pub fn retry_after(value: Option<&str>) -> Option<Duration> {
    let value = value?.trim();
    if let Ok(seconds) = value.parse::<f64>() {
        return seconds
            .is_finite()
            .then(|| Duration::try_from_secs_f64(seconds.max(0.0)).ok())
            .flatten();
    }
    let date = httpdate::parse_http_date(value).ok()?;
    Some(date.duration_since(SystemTime::now()).unwrap_or_default())
}

/// Classify an unsuccessful HTTP status.
pub fn http_failure(
    status: u16,
    retry_after: Option<Duration>,
    message: impl Into<String>,
) -> ProviderError {
    let kind = match status {
        401 | 403 => ErrorKind::Auth,
        408 | 425 | 429 | 500..=599 => ErrorKind::Transient { retry_after },
        _ => ErrorKind::Rejected,
    };
    ProviderError::new(kind, message).with_status(status)
}

/// Error bodies can include accounting for work already performed. Only
/// retain usage, never the full HTTP error body.
pub fn http_failure_usage(error: ProviderError, usage: &Value) -> ProviderError {
    match usage.as_object() {
        Some(counts) => error
            .with_usage(token_usage(usage))
            .with_evidence(json!({"usage":counts})),
        None => error,
    }
}

impl From<StreamError> for ProviderError {
    fn from(error: StreamError) -> Self {
        match error
            .status
            .as_deref()
            .and_then(|status| status.parse().ok())
        {
            Some(status) => http_failure(status, None, error.message),
            None if error.transient => Self::transient(error.message),
            None => Self::invalid(error.message),
        }
    }
}

impl From<FrameError> for ProviderError {
    fn from(error: FrameError) -> Self {
        Self::invalid(error.to_string())
    }
}
