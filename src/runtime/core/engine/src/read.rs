//! Typed reads of a conversation's log.
//!
//! [`Event::read`] says what an entry means as a [`Fact`]: input arrived, a
//! model request started or ended, output streamed, a call started or
//! returned, a child returned, a notice, a status, a control request, a
//! checkpoint, or a sub-agent's or workflow run's lifecycle fact. It never
//! fails: an entry it cannot read is [`Fact::Other`]. A [`Transcript`] folds
//! events into turns, model requests and calls, and a [`Follow`] yields the
//! events of the conversations it follows as they land. Hosts read these
//! instead of entry kinds and bodies; `Engine::entries` stays for export and
//! debugging.
//!
//! Every type here serializes, so a binding can hand events to another
//! language as plain data.

mod follow;
mod transcript;

use std::time::{Duration, SystemTime};

use serde::{Serialize, Serializer, de::DeserializeOwned};
use serde_json::{Map, Value};
use syzygy_runtime_contracts::{OutputChannel, model::TokenUsage};
use syzygy_runtime_storage::{CONVERSATION, Entry, Metadata};

pub use follow::Follow;
pub use transcript::{Call, Cause, Request, Retry, Return, Transcript, Turn, TurnEnd};

use crate::{
    Certainty, Checkpoint, Engine, Error, Kind, Lifecycle, Operation, Window,
    entries::{CallBody, ModelEnd, ModelStart, PendingBody, StoredMessage, ids, kinds::*, sources},
    time,
};

/// How many entries one read takes at most.
const PAGE: usize = 256;

/// Failure kinds the engine records. Tools report kinds of their own.
pub mod failures {
    /// The provider filtered the response.
    pub const FILTERED: &str = "provider_filtered";
    /// The provider cut the response off at its output limit.
    pub const TRUNCATED: &str = "provider_truncated";
    /// The provider could not be reached, so whether it ran is unknown.
    pub const UNREACHABLE: &str = "provider_unreachable";
    /// The provider refused the request.
    pub const REJECTED: &str = "provider_rejected";
    /// A defect in the provider's own code.
    pub const FAULT: &str = "runtime_fault";
    /// The worker running the request or the call died.
    pub const INTERRUPTED: &str = "execution_interrupted";
    /// The log refused the reply.
    pub const UNRECORDED: &str = "output_unrecorded";
}

/// An entry of a conversation, read for what it means.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Event {
    pub conversation: String,
    pub position: u64,
    /// The entry's id, such as `reply:7` or `call:c1`.
    pub id: String,
    #[serde(flatten)]
    pub fact: Fact,
}

impl Event {
    /// What `entry` means. An entry the engine did not write, or one it
    /// cannot read, is [`Fact::Other`].
    pub fn read(entry: Entry) -> Self {
        match fact(&entry) {
            Some(fact) => Self {
                conversation: entry.conversation,
                position: entry.position,
                id: entry.id,
                fact,
            },
            None => Self {
                conversation: entry.conversation.clone(),
                position: entry.position,
                id: entry.id.clone(),
                fact: Fact::Other(entry),
            },
        }
    }
}

/// What an entry says happened.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "type", content = "detail", rename_all = "snake_case")]
pub enum Fact {
    /// The conversation was created: its first entry.
    Created(Created),
    /// An agent was bound to its spec: when it was created, and again for
    /// each later term.
    Bound(Bound),
    /// A workflow run's launch.
    Launched(Value),
    /// A chat's attributes changed. A null value removes one.
    Attributes(Map<String, Value>),
    /// A message that is no reply, call result, return or notice: the
    /// operator's input, a parent's assignment, a message from another
    /// agent, or a host's own delivery.
    Input(StoredMessage),
    /// A model reply, or the partial one sealed when its request was cut
    /// off.
    Reply(Reply),
    RequestStarted(RequestStart),
    RequestEnded(RequestEnd),
    /// Streamed output that became durable before its reply.
    Output(Output),
    /// A call was claimed just before it ran.
    CallStarted(CallStart),
    /// A call's result, or the answer to a call that left a return pending.
    CallResult(CallResult),
    /// The conversation awaits an asynchronous return, such as a child's.
    Awaiting(Awaiting),
    /// A child told the conversation how it ended, or a host answered a
    /// return the conversation awaited.
    Returned(Returned),
    /// A notice from the engine, or about a child.
    Notice(Notice),
    /// A lifecycle or scheduling fact. The newest is the current one.
    Status(Status),
    /// A request to stop, cancel, steer or start.
    Control(ControlRequest),
    /// A context checkpoint.
    Checkpoint(Checkpoint),
    /// A host marked input through this position consumed without a model
    /// request.
    Acknowledged(u64),
    /// A workflow phase attempt entered, invoked or completed.
    Phase(PhaseEvent),
    /// A workflow run's outcome.
    Finished(Finished),
    /// An entry the engine did not write, or cannot read.
    #[serde(serialize_with = "raw")]
    Other(Entry),
}

impl Fact {
    /// The message a message entry holds: input, a reply, a call result, a
    /// return or a notice.
    pub fn message(&self) -> Option<&StoredMessage> {
        match self {
            Self::Input(message) => Some(message),
            Self::Reply(reply) => Some(&reply.message),
            Self::CallResult(result) => Some(&result.message),
            Self::Returned(returned) => Some(&returned.message),
            Self::Notice(notice) => Some(&notice.message),
            _ => None,
        }
    }
}

/// How a conversation was created.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Created {
    pub kind: Kind,
    /// The conversation that spawned or launched it.
    pub parent: Option<String>,
    /// The first entry's metadata, `kind` included.
    pub metadata: Metadata,
}

/// An agent bound to a spec for one term.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Bound {
    pub term: u64,
    pub spec: Value,
}

/// A model reply, or the partial one sealed when its request was cut off.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Reply {
    pub message: StoredMessage,
    /// The request that wrote it.
    pub invocation: String,
    /// The host profile that served it.
    pub profile: String,
    /// The calls it asked for, in order.
    pub calls: Vec<CallRequest>,
    /// The reasoning the provider showed, if any.
    pub reasoning: String,
    /// Sealed before its request completed: by newer operator input, a
    /// stop, a cancel, a failure or a recovery.
    pub interrupted: bool,
    /// Cut off by a stop or a cancel.
    pub stopped: bool,
    /// The failure that cut it off.
    pub failure: Option<Failure>,
}

impl Reply {
    fn read(message: StoredMessage) -> Self {
        let text = |key: &str| string(message.result(key)).unwrap_or_default();
        let shapes = message.result("calls").and_then(Value::as_array);
        let calls = message
            .message
            .content()
            .requests()
            .iter()
            .enumerate()
            .map(|(n, request)| {
                let shape = |key: &str| shapes.and_then(|shapes| shapes.get(n)?.get(key));
                CallRequest {
                    id: request.id().to_owned(),
                    name: request.name().to_owned(),
                    namespace: string(shape("namespace")),
                    arguments: request.arguments().to_owned(),
                    custom: shape("custom").and_then(Value::as_bool) == Some(true),
                }
            })
            .collect();
        Self {
            invocation: text("invocation"),
            profile: text("profile"),
            calls,
            reasoning: text("reasoning"),
            interrupted: message.interrupted(),
            stopped: message.result("stopped").and_then(Value::as_bool) == Some(true),
            failure: message.result("failure").and_then(Failure::read),
            message,
        }
    }

    /// What the model said. A partial reply that streamed no text holds a
    /// note on why it was cut off.
    pub fn text(&self) -> &str {
        self.message.message.content().text()
    }

    /// Whether it ends its turn: a whole reply that asks for nothing.
    pub fn completes(&self) -> bool {
        !self.interrupted && self.calls.is_empty()
    }
}

/// A call a reply asked for.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct CallRequest {
    pub id: String,
    pub name: String,
    /// The namespace the provider named the tool under, if any.
    pub namespace: Option<String>,
    /// The model's arguments, unparsed.
    pub arguments: String,
    /// Freeform input rather than JSON arguments.
    pub custom: bool,
}

impl CallRequest {
    /// The tool's name with its namespace, such as `workspace.read`.
    pub fn qualified(&self) -> String {
        match &self.namespace {
            Some(namespace) => format!("{namespace}.{}", self.name),
            None => self.name.clone(),
        }
    }
}

/// Why something failed, as the engine records it for a model request, a
/// call or a status.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Failure {
    /// One of [`failures`], or a tool's own kind.
    pub kind: String,
    pub message: String,
    /// What is known about a failed call's effects.
    #[serde(serialize_with = "certainty_name")]
    pub certainty: Option<Certainty>,
    /// Whether the same call can simply be made again.
    pub retry_safe: bool,
    /// The provider's HTTP status.
    pub status: Option<u16>,
    /// Whether automatic retry may fix it.
    pub recoverable: bool,
    /// The whole record, kind-specific fields included.
    pub detail: Value,
}

impl Failure {
    /// The failure `record` describes, unless it is null or names no kind.
    pub fn read(record: &Value) -> Option<Self> {
        let field = |key: &str| record.get(key);
        Some(Self {
            kind: field("kind")?.as_str()?.to_owned(),
            message: string(field("message")).unwrap_or_default(),
            certainty: field("certainty")
                .and_then(Value::as_str)
                .and_then(certainty),
            retry_safe: field("retry_safe").and_then(Value::as_bool) == Some(true),
            status: field("status")
                .and_then(Value::as_u64)
                .and_then(|status| u16::try_from(status).ok()),
            recoverable: field("recoverable").and_then(Value::as_bool) == Some(true),
            detail: record.clone(),
        })
    }
}

/// A model request started.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct RequestStart {
    /// The request's name: the position this entry holds.
    pub invocation: String,
    /// The newest input position it covers.
    pub through: u64,
    /// A digest of the exact request.
    pub snapshot: String,
    /// The host profile that served it.
    pub profile: String,
    /// Set for a request that is not one of the conversation's own:
    /// `summary` for a checkpoint's summary, `evidence` for its evidence
    /// selection.
    pub purpose: Option<String>,
    /// What such a request was for.
    pub detail: Option<Value>,
    /// What the provider sent, when it keeps an audit.
    pub audit: Option<Value>,
}

impl RequestStart {
    /// Whether it is one of the conversation's own requests, which answer
    /// its input.
    pub fn own(&self) -> bool {
        self.purpose.is_none()
    }
}

/// A model request ended.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct RequestEnd {
    pub invocation: String,
    pub outcome: RequestOutcome,
    /// Why the engine cut it off, when it did.
    pub reason: Option<Interrupt>,
    /// Provider-reported counts, when the provider reported any.
    pub usage: Option<TokenUsage>,
    /// The reply it wrote, whole or partial.
    pub reply: Option<String>,
    pub failure: Option<Failure>,
    /// What the provider answered before its answer was judged unusable.
    pub evidence: Option<Value>,
    /// When the next request may go.
    #[serde(serialize_with = "optional_millis")]
    pub retry_at: Option<SystemTime>,
    /// The in-turn retry this failure led to.
    pub recovery: Option<usize>,
    /// The automatic continuation this failure led to.
    pub continuation: Option<u32>,
    /// The failure blocked the conversation until new input.
    pub blocked: bool,
    /// What a summary or evidence request produced.
    pub detail: Option<Value>,
}

/// How a model request ended.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RequestOutcome {
    Completed,
    /// The provider filtered the response.
    Filtered,
    /// The provider cut the response off at its output limit.
    Truncated,
    Failed,
    /// The engine cut the request off; [`RequestEnd::reason`] says why.
    Interrupted,
    Other(String),
}

impl RequestOutcome {
    fn from_name(name: &str) -> Self {
        match name {
            "completed" => Self::Completed,
            "filtered" => Self::Filtered,
            "truncated" => Self::Truncated,
            "failed" => Self::Failed,
            "interrupted" => Self::Interrupted,
            other => Self::Other(other.to_owned()),
        }
    }

    pub fn as_str(&self) -> &str {
        match self {
            Self::Completed => "completed",
            Self::Filtered => "filtered",
            Self::Truncated => "truncated",
            Self::Failed => "failed",
            Self::Interrupted => "interrupted",
            Self::Other(name) => name,
        }
    }
}

/// Why the engine cut a model request off.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Interrupt {
    /// Newer operator input steered the conversation.
    Steered,
    Stopped,
    Cancelled,
    /// A recovery sealed it after its worker died.
    Recovered,
    /// The log refused its reply.
    Unrecorded,
    Other(String),
}

impl Interrupt {
    fn from_name(name: &str) -> Self {
        match name {
            "steered" => Self::Steered,
            "stopped" => Self::Stopped,
            "cancelled" => Self::Cancelled,
            "recovered" => Self::Recovered,
            "unrecorded" => Self::Unrecorded,
            other => Self::Other(other.to_owned()),
        }
    }

    pub fn as_str(&self) -> &str {
        match self {
            Self::Steered => "steered",
            Self::Stopped => "stopped",
            Self::Cancelled => "cancelled",
            Self::Recovered => "recovered",
            Self::Unrecorded => "unrecorded",
            Self::Other(name) => name,
        }
    }
}

impl RequestEnd {
    fn read(end: ModelEnd) -> Self {
        Self {
            outcome: RequestOutcome::from_name(&end.outcome),
            reason: end.reason.as_deref().map(Interrupt::from_name),
            usage: end.usage,
            reply: end.reply,
            failure: end.failure.as_ref().and_then(Failure::read),
            evidence: end.evidence,
            retry_at: end.retry_at.map(time),
            recovery: end.recovery,
            continuation: end.continuation,
            blocked: end.blocked,
            detail: end.detail,
            invocation: end.invocation,
        }
    }
}

/// Streamed output that became durable before its reply.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct Output {
    pub invocation: String,
    #[serde(serialize_with = "channel_name")]
    pub channel: OutputChannel,
    /// Where the text starts within its channel's output, in characters.
    pub offset: usize,
    pub text: String,
}

/// A call claimed just before it ran.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct CallStart {
    pub call_id: String,
    pub tool: String,
    /// The reply that asked for it.
    pub reply: String,
    /// The request that wrote that reply.
    pub invocation: String,
}

/// A call's result, or the answer to a call that left a return pending.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct CallResult {
    pub message: StoredMessage,
    pub call_id: String,
    pub tool: String,
    /// The reply that asked for the call.
    pub reply: String,
    pub ok: bool,
    pub failure: Option<Failure>,
    /// What the tool declared it does, when it ran.
    #[serde(serialize_with = "operation_name")]
    pub operation: Option<Operation>,
    /// The arguments it ran with, when they parsed.
    pub arguments: Option<Map<String, Value>>,
    /// The call ended the conversation's work, as an agent's completion
    /// does.
    pub terminal: bool,
    /// The return the call left the conversation awaiting.
    pub pending: Option<Handle>,
}

impl CallResult {
    fn read(message: StoredMessage) -> Option<Self> {
        let link = message.message.content().correlation()?.clone();
        let failure = message.result("failure").and_then(Failure::read);
        let pending = message.result("pending").and_then(|pending| {
            Some(Handle {
                handle: string(pending.get("handle"))?,
                kind: string(pending.get("kind")).unwrap_or_default(),
            })
        });
        Some(Self {
            call_id: link.request_id,
            tool: link.tool_name,
            reply: link.request_message_id,
            ok: match message.result("ok").and_then(Value::as_bool) {
                Some(ok) => ok,
                None => failure.is_none(),
            },
            failure,
            operation: message
                .result("operation")
                .and_then(Value::as_str)
                .and_then(operation),
            arguments: message
                .result("arguments")
                .and_then(Value::as_object)
                .cloned(),
            terminal: message.result("terminal").and_then(Value::as_bool) == Some(true),
            pending,
            message,
        })
    }

    /// What the tool reported: its whole text, which the structured result
    /// keeps when the message's own text is a stand-in for a long one.
    pub fn output(&self) -> &str {
        string_ref(self.message.result("text")).unwrap_or(self.message.message.content().text())
    }
}

/// A return a conversation awaits, as a call result names it.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct Handle {
    pub handle: String,
    pub kind: String,
}

/// An asynchronous return the conversation awaits.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Awaiting {
    /// What the return answers: a child's id, `child#term` for a later term
    /// of an agent, or a host's own handle.
    pub handle: String,
    /// Such as `agent` or `workflow`, or a host's own kind.
    pub kind: String,
    /// The call that started it, if one did.
    pub call_id: Option<String>,
    pub tool: Option<String>,
    pub detail: Value,
}

/// A child's report of how it ended, or a host's answer to a return the
/// conversation awaited.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Returned {
    pub message: StoredMessage,
    /// The handle it answers.
    pub handle: String,
    /// The child conversation the handle names, and the term of it that
    /// ended.
    pub child: String,
    pub term: u64,
    /// How the child ended, when the return says.
    pub status: Option<Lifecycle>,
}

impl Returned {
    fn read(message: StoredMessage, handle: String) -> Self {
        let (child, term) = match handle.rsplit_once('#') {
            Some((child, term)) if term.parse::<u64>().is_ok() => {
                (child.to_owned(), term.parse().unwrap_or(1))
            }
            _ => (handle.clone(), 1),
        };
        Self {
            status: message
                .result("status")
                .and_then(Value::as_str)
                .and_then(lifecycle),
            handle,
            child,
            term,
            message,
        }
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
    fn read(message: StoredMessage) -> Self {
        let kind = notice_kind(&message).unwrap_or(NoticeKind::Other);
        Self { message, kind }
    }

    /// Its text, as the model and the operator read it.
    pub fn text(&self) -> &str {
        self.message.message.content().text()
    }
}

fn notice_kind(message: &StoredMessage) -> Option<NoticeKind> {
    let id = message.id();
    if id.starts_with(ids::INTERRUPTED) {
        return Some(NoticeKind::Interrupted);
    }
    let failure = |value: Option<&Value>| value.and_then(Failure::read);
    if let Some(recovery) = message.result("providerRecovery") {
        let delay = recovery.get("delaySeconds").and_then(Value::as_f64)?;
        return Some(NoticeKind::Recovery {
            invocation: string(recovery.get("invocationId"))?,
            attempt: recovery.get("attempt").and_then(Value::as_u64)?,
            delay: Duration::try_from_secs_f64(delay).ok()?,
            failure: failure(recovery.get("failure")),
        });
    }
    if let Some(continuation) = message.result("continuation") {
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
    if let Some(report) = message.result("childRecovery") {
        return Some(NoticeKind::ChildRecovering {
            child: string(report.get("sub_agent_id"))?,
            failure: failure(report.get("failure")),
        });
    }
    if let Some(report) = message.result("childBlocked") {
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

/// A lifecycle or scheduling fact.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Status {
    /// The conversation continues by itself at `at`, covering input
    /// through `position`.
    Retry {
        #[serde(serialize_with = "millis")]
        at: SystemTime,
        attempt: u64,
        position: u64,
        failure: Option<Failure>,
    },
    /// Only new input resumes the conversation: input past `position`,
    /// when the status names one.
    Blocked {
        position: Option<u64>,
        failure: Option<Failure>,
        /// Why a workflow run blocked.
        reason: Option<String>,
        /// The notice that told the model and the operator.
        notice: Option<String>,
    },
    /// An agent asked the operator and waits for the answer.
    NeedsInput {
        question: String,
        reason: String,
    },
    /// An ended agent was bound again for a new term.
    Reopened {
        term: u64,
    },
    /// An agent's term or a workflow run ended.
    Ended {
        term: u64,
        outcome: Lifecycle,
        result: Value,
    },
    Other {
        name: String,
        body: Value,
    },
}

impl Status {
    fn read(id: &str, body: &Value) -> Self {
        let field = |key: &str| body.get(key);
        let count = |key: &str| field(key).and_then(Value::as_u64);
        let failure = field("failure").and_then(Failure::read);
        let state = field("state").and_then(Value::as_str).unwrap_or_default();
        let other = || Self::Other {
            name: state.to_owned(),
            body: body.clone(),
        };
        if let Some(term) = end_term(id) {
            return match lifecycle(state).filter(|outcome| outcome.terminal()) {
                Some(outcome) => Self::Ended {
                    term,
                    outcome,
                    result: field("result").cloned().unwrap_or(Value::Null),
                },
                None => other(),
            };
        }
        match state {
            "retry" => match (count("at"), count("position")) {
                (Some(at), Some(position)) => Self::Retry {
                    at: time(at),
                    attempt: count("attempt").unwrap_or(1),
                    position,
                    failure,
                },
                _ => other(),
            },
            "blocked" => Self::Blocked {
                position: count("position"),
                failure,
                reason: string(field("reason")),
                notice: string(field("notice")),
            },
            "needs_input" => Self::NeedsInput {
                question: string(field("question")).unwrap_or_default(),
                reason: string(field("reason")).unwrap_or_default(),
            },
            "reopened" => Self::Reopened {
                term: count("term").unwrap_or(1),
            },
            _ => other(),
        }
    }
}

/// The term of an agent's terminal status, by its id.
fn end_term(id: &str) -> Option<u64> {
    let rest = id.strip_prefix(ids::END)?;
    if rest.is_empty() {
        return Some(1);
    }
    rest.strip_prefix(':')?.parse().ok()
}

/// A request to a conversation and its running turn.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ControlRequest {
    /// The request's id.
    pub request: String,
    pub action: ControlAction,
    /// The steering epoch it records.
    pub epoch: Option<u64>,
    pub detail: Value,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ControlAction {
    /// End the running work at its next boundary.
    Stop,
    /// End the conversation for good.
    Cancel,
    /// A new steering epoch for a workflow run.
    Steer,
    /// Start a workflow run.
    Start,
    Other(String),
}

impl ControlAction {
    fn from_name(name: &str) -> Self {
        match name {
            "stop" => Self::Stop,
            "cancel" => Self::Cancel,
            "steer" => Self::Steer,
            "start" => Self::Start,
            other => Self::Other(other.to_owned()),
        }
    }

    pub fn as_str(&self) -> &str {
        match self {
            Self::Stop => "stop",
            Self::Cancel => "cancel",
            Self::Steer => "steer",
            Self::Start => "start",
            Self::Other(name) => name,
        }
    }
}

impl ControlRequest {
    fn read(entry: &Entry) -> Self {
        let body = &entry.body;
        let action = entry
            .metadata
            .get("action")
            .map(String::as_str)
            .or_else(|| body.get("action").and_then(Value::as_str))
            .unwrap_or_default();
        Self {
            request: entry
                .id
                .strip_prefix("control:")
                .unwrap_or(&entry.id)
                .to_owned(),
            action: ControlAction::from_name(action),
            epoch: body.get("epoch").and_then(Value::as_u64),
            detail: body.get("detail").cloned().unwrap_or(Value::Null),
        }
    }
}

/// A workflow phase attempt entered, invoked or completed.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct PhaseEvent {
    pub phase: String,
    pub attempt: u64,
    /// The attempt's id, which its completion names.
    pub attempt_id: Option<String>,
    pub step: PhaseStep,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum PhaseStep {
    Entered {
        /// `agent` or `deterministic`.
        kind: String,
        /// The handle the run awaits its agent under.
        handle: Option<String>,
        agent: Option<String>,
        /// The agents that help it.
        participants: Vec<String>,
        inputs: Value,
        source: Option<String>,
    },
    Invoked,
    Completed {
        route: String,
        output: Value,
        completion: Value,
        report: Value,
        executor: Option<String>,
        epoch: u64,
    },
    Other {
        name: String,
    },
}

impl PhaseEvent {
    fn read(body: &Value) -> Option<Self> {
        let field = |key: &str| body.get(key);
        let step = match field("event")?.as_str()? {
            "entered" => PhaseStep::Entered {
                kind: string(field("kind")).unwrap_or_default(),
                handle: string(field("handle")),
                agent: string(field("agent")),
                participants: field("participants")
                    .and_then(Value::as_array)
                    .map(|all| all.iter().filter_map(|id| string(Some(id))).collect())
                    .unwrap_or_default(),
                inputs: field("inputs").cloned().unwrap_or(Value::Null),
                source: string(field("source")),
            },
            "invoked" => PhaseStep::Invoked,
            "completed" => PhaseStep::Completed {
                route: string(field("route")).unwrap_or_default(),
                output: field("output").cloned().unwrap_or(Value::Null),
                completion: field("completion").cloned().unwrap_or(Value::Null),
                report: field("report").cloned().unwrap_or(Value::Null),
                executor: string(field("executor")),
                epoch: field("epoch").and_then(Value::as_u64).unwrap_or_default(),
            },
            other => PhaseStep::Other {
                name: other.to_owned(),
            },
        };
        Some(Self {
            phase: string(field("phase"))?,
            attempt: field("attempt")?.as_u64()?,
            attempt_id: string(field("attempt_id")),
            step,
        })
    }
}

/// A workflow run's outcome.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Finished {
    pub outcome: Lifecycle,
    /// The rest of the outcome record.
    pub detail: Map<String, Value>,
}

impl Finished {
    fn read(body: &Value) -> Option<Self> {
        let mut detail = body.as_object()?.clone();
        let outcome = detail.remove("outcome")?;
        Some(Self {
            outcome: lifecycle(outcome.as_str()?)?,
            detail,
        })
    }
}

fn fact(entry: &Entry) -> Option<Fact> {
    let body = &entry.body;
    Some(match entry.kind.as_str() {
        CONVERSATION => Fact::Created(Created {
            kind: Kind::from_name(entry.metadata.get("kind")?)?,
            parent: entry.parent().map(str::to_owned),
            metadata: entry.metadata.clone(),
        }),
        SPEC => Fact::Bound(Bound {
            term: match entry.id.strip_prefix("spec:") {
                Some(term) => term.parse().ok()?,
                None => 1,
            },
            spec: body.clone(),
        }),
        LAUNCH => Fact::Launched(body.clone()),
        CHAT => Fact::Attributes(body.as_object()?.clone()),
        MESSAGE => message(StoredMessage::read(entry).ok()?)?,
        MODEL => {
            let start: ModelStart = decode(body)?;
            Fact::RequestStarted(RequestStart {
                invocation: start.invocation,
                through: start.through,
                snapshot: start.snapshot,
                profile: start.profile,
                purpose: start.purpose,
                detail: start.detail,
                audit: start.request,
            })
        }
        MODEL_END => Fact::RequestEnded(RequestEnd::read(decode(body)?)),
        OUTPUT => Fact::Output(Output {
            invocation: string(body.get("invocation"))?,
            channel: OutputChannel::from_name(body.get("channel")?.as_str()?)?,
            offset: usize::try_from(body.get("offset")?.as_u64()?).ok()?,
            text: string(body.get("text"))?,
        }),
        CALL => {
            let call: CallBody = decode(body)?;
            Fact::CallStarted(CallStart {
                call_id: call.call_id,
                tool: call.tool,
                reply: call.message,
                invocation: call.invocation,
            })
        }
        PENDING => {
            let pending: PendingBody = decode(body)?;
            let named = |name: String| (!name.is_empty()).then_some(name);
            Fact::Awaiting(Awaiting {
                handle: pending.handle,
                kind: pending.kind,
                call_id: named(pending.call_id),
                tool: named(pending.tool),
                detail: pending.detail,
            })
        }
        STATUS => Fact::Status(Status::read(&entry.id, body)),
        CONTROL => Fact::Control(ControlRequest::read(entry)),
        CHECKPOINT => {
            let checkpoint: Checkpoint = decode(body)?;
            Fact::Checkpoint(checkpoint.at(entry.position))
        }
        ACKNOWLEDGED => Fact::Acknowledged(body.get("through")?.as_u64()?),
        PHASE => Fact::Phase(PhaseEvent::read(body)?),
        FINISHED => Fact::Finished(Finished::read(body)?),
        _ => return None,
    })
}

/// What a message entry means: replies are outgoing, call results answer
/// a request, returns answer an awaited handle, and notices come from the
/// engine or about a child. Anything else is input.
fn message(message: StoredMessage) -> Option<Fact> {
    if message.outgoing() {
        return Some(Fact::Reply(Reply::read(message)));
    }
    if message.message.content().correlation().is_some() {
        return CallResult::read(message).map(Fact::CallResult);
    }
    let handle = message
        .answers
        .as_deref()
        .and_then(|answers| answers.strip_prefix("pending:"))
        .or_else(|| message.id().strip_prefix("return:"))
        .map(str::to_owned);
    if let Some(handle) = handle {
        return Some(Fact::Returned(Returned::read(message, handle)));
    }
    Some(match message.source.as_str() {
        sources::RUNTIME | sources::CHILD => Fact::Notice(Notice::read(message)),
        _ => Fact::Input(message),
    })
}

impl Engine {
    /// A conversation's events in a window of positions, of every kind or
    /// of the window's kinds.
    pub fn events(&self, conversation: &str, window: Window<'_>) -> Result<Vec<Event>, Error> {
        Ok(self
            .entries(conversation, window)?
            .into_iter()
            .map(Event::read)
            .collect())
    }

    /// A conversation's whole log, folded into turns, requests and calls.
    pub fn transcript(&self, conversation: &str) -> Result<Transcript, Error> {
        let mut transcript = Transcript::default();
        loop {
            let page = self.events(
                conversation,
                Window {
                    after: Some(transcript.position),
                    limit: Some(PAGE),
                    ..Window::default()
                },
            )?;
            let full = page.len() == PAGE;
            for event in page {
                transcript.apply(event);
            }
            if !full {
                break;
            }
        }
        if transcript.position == 0 {
            return Err(Error::NotFound(format!("conversation {conversation:?}")));
        }
        Ok(transcript)
    }

    /// The conversation's newest status: the current one.
    pub fn status(&self, conversation: &str) -> Result<Option<Status>, Error> {
        let newest = Window {
            kinds: &[STATUS],
            newest_first: true,
            limit: Some(1),
            ..Window::default()
        };
        Ok(self
            .events(conversation, newest)?
            .into_iter()
            .find_map(|event| match event.fact {
                Fact::Status(status) => Some(status),
                _ => None,
            }))
    }

    /// Follow conversations' events as they land. The follow watches the
    /// log from now on, so nothing that lands after this call is missed.
    pub fn follow(&self) -> Result<Follow, Error> {
        Follow::new(self.clone())
    }
}

fn decode<T: DeserializeOwned>(body: &Value) -> Option<T> {
    serde_json::from_value(body.clone()).ok()
}

fn string(value: Option<&Value>) -> Option<String> {
    string_ref(value).map(str::to_owned)
}

fn string_ref(value: Option<&Value>) -> Option<&str> {
    value.and_then(Value::as_str)
}

fn lifecycle(name: &str) -> Option<Lifecycle> {
    Some(match name {
        "pending" => Lifecycle::Pending,
        "running" => Lifecycle::Running,
        "needs_input" => Lifecycle::NeedsInput,
        "completed" => Lifecycle::Completed,
        "failed" => Lifecycle::Failed,
        "cancelled" => Lifecycle::Cancelled,
        _ => return None,
    })
}

fn certainty(name: &str) -> Option<Certainty> {
    Some(match name {
        "not_started" => Certainty::NotStarted,
        "observed_failure" => Certainty::ObservedFailure,
        "unknown_outcome" => Certainty::UnknownOutcome,
        _ => return None,
    })
}

fn operation(name: &str) -> Option<Operation> {
    Some(match name {
        "read" => Operation::Read,
        "write" => Operation::Write,
        "execute" => Operation::Execute,
        "interact" => Operation::Interact,
        _ => return None,
    })
}

macro_rules! named {
    ($($name:ty),*) => {$(
        impl Serialize for $name {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.serialize_str(self.as_str())
            }
        }
    )*};
}

named!(
    Kind,
    Lifecycle,
    RequestOutcome,
    Interrupt,
    ControlAction,
    Cause
);

fn raw<S: Serializer>(entry: &Entry, serializer: S) -> Result<S::Ok, S::Error> {
    use serde::ser::SerializeStruct;
    let mut fields = serializer.serialize_struct("Entry", 4)?;
    fields.serialize_field("kind", &entry.kind)?;
    fields.serialize_field("answers", &entry.answers)?;
    fields.serialize_field("metadata", &entry.metadata)?;
    fields.serialize_field("body", &entry.body)?;
    fields.end()
}

fn certainty_name<S: Serializer>(
    certainty: &Option<Certainty>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    certainty.map(crate::tools::certainty).serialize(serializer)
}

fn operation_name<S: Serializer>(
    operation: &Option<Operation>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    operation
        .map(crate::tools::operation_name)
        .serialize(serializer)
}

fn channel_name<S: Serializer>(channel: &OutputChannel, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(channel.as_str())
}

fn millis<S: Serializer>(at: &SystemTime, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_u64(crate::millis(*at))
}

fn optional_millis<S: Serializer>(
    at: &Option<SystemTime>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    at.map(crate::millis).serialize(serializer)
}

fn seconds<S: Serializer>(delay: &Duration, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_f64(delay.as_secs_f64())
}

#[cfg(test)]
#[path = "../tests/unit/read.rs"]
mod tests;
