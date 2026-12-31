//! Runtime notices and transport failures.
use super::*;
use syzygy_runtime_contracts::session::SessionMessage;

const RETRY: &str = "providerRecovery";
const CONTINUATION: &str = "continuation";
const CHILD_RECOVERY: &str = "childRecovery";
const CHILD_BLOCKED: &str = "childBlocked";

/// The recovery facts a host can render, including older records without timing details.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Recovery<'a> {
    Retry(Option<&'a str>),
    Continuation(&'a str),
    Interrupted,
    ChildRecovering,
    ChildBlocked,
}

impl<'a> Recovery<'a> {
    pub fn read(message: &'a SessionMessage) -> Option<Self> {
        let content = message.content();
        if content.source() != sources::RUNTIME {
            return None;
        }
        if message.message_id().starts_with(ids::INTERRUPTED) {
            return Some(Self::Interrupted);
        }
        let fields = content.result()?;
        if let Some(retry) = fields.get(RETRY) {
            return Some(Self::Retry(
                retry.get("failure").and_then(|f| f.get("kind")?.as_str()),
            ));
        }
        if fields.contains_key(CONTINUATION) {
            return Some(Self::Continuation(
                fields.get("failure")?.get("kind")?.as_str()?,
            ));
        }
        if fields.contains_key(CHILD_RECOVERY) {
            return Some(Self::ChildRecovering);
        }
        if fields.contains_key(CHILD_BLOCKED) {
            return Some(Self::ChildBlocked);
        }
        None
    }
}

/// A notice from the engine to the conversation's model and operator, or to
/// a supervisor about a child.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Notice {
    pub message: StoredMessage,
    pub kind: NoticeKind,
}

/// What a notice tells.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum NoticeKind {
    /// A command completed or a monitor emitted an event.
    BackgroundTask {
        id: String,
        call_id: Option<String>,
        summary: Option<String>,
    },
    /// Request `invocation` failed, and the turn retries it after `delay`.
    Recovery {
        invocation: String,
        attempt: u64,
        #[serde(serialize_with = "seconds")]
        delay: Duration,
        failure: Option<Failure>,
    },
    /// The conversation continues by itself at `at`, after a failure.
    Continuation {
        attempt: u64,
        #[serde(serialize_with = "millis")]
        at: SystemTime,
        failure: Option<Failure>,
    },
    /// A turn reached its iteration limit with work left; it continues
    /// after other ready work.
    Yielded {
        #[serde(serialize_with = "millis")]
        at: SystemTime,
    },
    /// A failure blocked the conversation: only new input resumes it,
    /// input past `input` when the failure names a position.
    Blocked {
        failure: Option<Failure>,
        input: Option<u64>,
    },
    /// A recovery sealed the work of a turn whose worker died.
    Interrupted,
    /// How full the model's context is.
    Usage {
        usage: ContextUsage,
    },
    /// Optional evidence selection for a summary failed.
    Unselected {
        reason: String,
    },
    /// A child continues by itself after a failure.
    ChildRecovering {
        child: String,
        failure: Option<Failure>,
    },
    /// A child is blocked until it gets new input.
    ChildBlocked {
        child: String,
        role: String,
        failure: Option<Failure>,
        /// The child's own notice of the failure.
        evidence: Option<String>,
    },
    Other,
}

/// How full a conversation's context is, as the engine estimates it.
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub struct ContextUsage {
    pub window_tokens: u64,
    pub estimated_input_tokens: u64,
    pub estimated_used_percent: f64,
    pub reserved_output_tokens: u64,
    pub reserved_safety_tokens: u64,
    pub remaining_input_tokens: u64,
}

impl Notice {
    pub(super) fn read(message: StoredMessage) -> Self {
        let kind = notice_kind(&message).unwrap_or(NoticeKind::Other);
        Self { message, kind }
    }

    /// Its text, as the model and the operator read it.
    pub fn text(&self) -> &str {
        self.message.message.content().text()
    }
}

impl StoredMessage {
    pub(crate) fn usage_notice(&self) -> bool {
        self.source == sources::RUNTIME
            && matches!(notice_kind(self), Some(NoticeKind::Usage { .. }))
    }

    /// Transport bookkeeping, identified by the producer and structured
    /// failure. Truncation has separate recovery instructions for the model.
    pub(crate) fn transport_failure(&self) -> bool {
        let failure = match self.source.as_str() {
            sources::RUNTIME => match notice_kind(self) {
                Some(
                    NoticeKind::Recovery { failure, .. } | NoticeKind::Continuation { failure, .. },
                ) => failure,
                _ => None,
            },
            sources::MODEL if self.interrupted() => self.result("failure").and_then(Failure::read),
            _ => None,
        };
        failure.is_some_and(|f| {
            f.recoverable && matches!(f.kind.as_str(), failures::UNREACHABLE | failures::REJECTED)
        })
    }
}

fn notice_kind(message: &StoredMessage) -> Option<NoticeKind> {
    let id = message.id();
    if id.starts_with(ids::INTERRUPTED) {
        return Some(NoticeKind::Interrupted);
    }
    let failure = |value: Option<&Value>| value.and_then(Failure::read);
    if let Some(recovery) = message.result(RETRY) {
        let delay = recovery.get("delaySeconds").and_then(Value::as_f64)?;
        return Some(NoticeKind::Recovery {
            invocation: string(recovery.get("invocationId"))?,
            attempt: recovery.get("attempt").and_then(Value::as_u64)?,
            delay: Duration::try_from_secs_f64(delay).ok()?,
            failure: failure(recovery.get("failure")),
        });
    }
    if let Some(continuation) = message.result(CONTINUATION) {
        let at = continuation.get("resume_at").and_then(Value::as_f64)?;
        let at = SystemTime::UNIX_EPOCH.checked_add(Duration::try_from_secs_f64(at).ok()?)?;
        let failure = failure(message.result("failure"));
        if id.starts_with("notice:yield:") || failure.is_none() {
            return Some(NoticeKind::Yielded { at });
        }
        return Some(NoticeKind::Continuation {
            attempt: continuation.get("attempt").and_then(Value::as_u64)?,
            at,
            failure,
        });
    }
    if let Some(usage) = message.result("context_usage") {
        let count = |key: &str| usage.get(key).and_then(Value::as_u64);
        return Some(NoticeKind::Usage {
            usage: ContextUsage {
                window_tokens: count("window_tokens")?,
                estimated_input_tokens: count("estimated_input_tokens")?,
                estimated_used_percent: usage.get("estimated_used_percent")?.as_f64()?,
                reserved_output_tokens: count("reserved_output_tokens")?,
                reserved_safety_tokens: count("reserved_safety_tokens")?,
                remaining_input_tokens: count("remaining_input_tokens")?,
            },
        });
    }
    if let Some(reason) = message.result("evidence_selection_failure") {
        return Some(NoticeKind::Unselected {
            reason: reason.as_str()?.to_owned(),
        });
    }
    if let Some(report) = message.result(CHILD_RECOVERY) {
        return Some(NoticeKind::ChildRecovering {
            child: string(report.get("sub_agent_id"))?,
            failure: failure(report.get("failure")),
        });
    }
    if let Some(report) = message.result(CHILD_BLOCKED) {
        return Some(NoticeKind::ChildBlocked {
            child: string(report.get("sub_agent_id"))?,
            role: string(report.get("role")).unwrap_or_default(),
            failure: failure(report.get("failure")),
            evidence: string(report.get("evidence_message_id")),
        });
    }
    let failure = failure(message.result("failure"))?;
    let input = message
        .result("blocked")
        .and_then(|blocked| blocked.get("input_position"))
        .and_then(Value::as_u64);
    Some(NoticeKind::Blocked {
        failure: Some(failure),
        input,
    })
}
