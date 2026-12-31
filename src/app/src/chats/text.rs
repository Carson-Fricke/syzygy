//! What the model, the operator and an exported transcript read for the
//! messages, results and notices in a chat.

use std::time::SystemTime;

use runtime::engine::read::{Failure, Notice, NoticeKind, failures};
#[cfg(test)]
pub(crate) use syzygy_harness::transcript::UNKNOWN_OUTCOME;
pub(crate) use syzygy_harness::transcript::{record_message, render, tool_output};
/// Code mode stores the script header and emitted parts separately. Display
/// both without adding a second copy of the parts to model replay.
pub(crate) fn display_result(message: &runtime::engine::StoredMessage) -> String {
    let mut output =
        runtime::contracts::model::ToolOutput::text(tool_output(message.message.content()));
    output.parts.extend(message.parts());
    output.to_text()
}

/// Usage estimates are model context, including those in older saved chats.
/// Match the structured notice so identical user or assistant text survives.
pub(crate) fn visible_notice(notice: &Notice) -> bool {
    !matches!(notice.kind, NoticeKind::Usage { .. })
}

/// An automatic retry a runtime notice announces.
pub(crate) struct Retry {
    pub reason: String,
    /// Seconds until it starts.
    pub seconds: f64,
    /// A later continuation rather than an immediate retry.
    pub later: bool,
}

/// What a failure says went wrong.
fn reason(failure: Option<&Failure>) -> &str {
    failure
        .map(|failure| failure.message.as_str())
        .filter(|message| !message.is_empty())
        .unwrap_or("the model request failed")
}

/// Why a chat is blocked, as the composer and the transcript both show it.
pub(crate) fn failure_reason(failure: Option<&Failure>) -> String {
    let message = reason(failure);
    match failure {
        Some(failure) if failure.kind == failures::FILTERED => {
            format!("The provider filtered the response. {message}")
        }
        Some(Failure {
            status: Some(status),
            ..
        }) => format!("{message} (HTTP {status})"),
        _ => message.to_owned(),
    }
}

/// The retry `notice` announces, if it is one that runs without the
/// operator.
pub(crate) fn retrying(notice: &Notice) -> Option<Retry> {
    match &notice.kind {
        NoticeKind::Recovery { delay, failure, .. } => Some(Retry {
            reason: reason(failure.as_ref()).to_owned(),
            seconds: delay.as_secs_f64().ceil(),
            later: false,
        }),
        NoticeKind::Continuation {
            at,
            failure: Some(failure),
            ..
        } if failure.recoverable => {
            let left = at.duration_since(SystemTime::now()).unwrap_or_default();
            Some(Retry {
                reason: reason(Some(failure)).to_owned(),
                seconds: left.as_secs_f64().ceil(),
                later: true,
            })
        }
        _ => None,
    }
}
