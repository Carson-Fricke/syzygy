//! HTTP classification shared by streaming provider adapters.

use std::time::Duration;

use syzygy_provider_projection::{StreamError, http_failure, is_event_stream, retry_after};
use syzygy_runtime_contracts::model::{ErrorKind, ProviderError};

#[test]
fn event_streams_are_recognised_with_or_without_parameters() {
    assert!(is_event_stream("text/event-stream"));
    assert!(is_event_stream("Text/Event-Stream; charset=utf-8"));
    assert!(!is_event_stream("application/json"));
}

#[test]
fn statuses_classify_into_retryable_auth_and_rejected_failures() {
    let delay = retry_after(Some(" 12 "));
    assert_eq!(delay, Some(Duration::from_secs(12)));
    assert_eq!(retry_after(Some("Wed, 21 Oct 2026 07:28:00 GMT")), None);
    let limited = http_failure(429, delay, "slow down");
    assert_eq!(limited.kind, ErrorKind::Transient { retry_after: delay });
    assert_eq!(limited.status, Some(429));
    assert!(http_failure(503, None, "busy").is_transient());
    assert_eq!(http_failure(401, None, "sign in").kind, ErrorKind::Auth);
    assert_eq!(http_failure(400, None, "bad").kind, ErrorKind::Rejected);
}

#[test]
fn stream_errors_keep_their_upstream_status() {
    let upstream = |status: Option<&str>, transient| {
        ProviderError::from(StreamError {
            message: "provider reported a stream error",
            status: status.map(str::to_owned),
            transient,
        })
    };
    assert!(upstream(Some("429"), false).is_transient());
    assert_eq!(upstream(Some("400"), false).kind, ErrorKind::Rejected);
    assert!(upstream(None, true).is_transient());
    assert_eq!(upstream(None, false).kind, ErrorKind::Invalid);
}
