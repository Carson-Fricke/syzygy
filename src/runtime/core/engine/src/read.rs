//! Typed reads of a conversation's log.
//!
//! [`Event::read`] says what an entry means as a [`Fact`]: input arrived, a
//! model request started or ended, output streamed, a call started, did
//! something or returned, a child returned, a notice, a status, a control request, a
//! checkpoint, or a sub-agent's or workflow run's lifecycle fact. It never
//! fails: an entry it cannot read is [`Fact::Other`]. A [`Transcript`] folds
//! events into turns, model requests and calls, and a [`Follow`] yields the
//! events of the conversations it follows as they land. Hosts read these
//! instead of entry kinds and bodies; `Engine::entries` stays for export and
//! debugging. The engine's own folds decode entries here too, strictly, so
//! the log has one reader.
//!
//! Every type here serializes, so a binding can hand events to another
//! language as plain data.

mod follow;
mod transcript;

use std::time::{Duration, SystemTime};

use serde::{Deserialize, Deserializer, Serialize, Serializer, de::DeserializeOwned};
use serde_json::{Map, Value};
use syzygy_runtime_contracts::{
    OutputChannel, ToolCorrelation,
    model::{Part, ProviderError, ProviderOutcome, TokenUsage},
};
use syzygy_runtime_storage::{CONVERSATION, Entry, Metadata};

pub use follow::Follow;
pub use transcript::{Call, Cause, Request, Retry, Return, Transcript, Turn, TurnEnd};

use crate::{
    Certainty, CompactionCheckpoint, Deleted, Engine, Error, Job, JobEnd, JobStart, Kind,
    Lifecycle, Operation, Window,
    entries::{StoredEffect, StoredMessage, ids, kinds::*, sources},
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
        match decode(&entry) {
            Ok(Some(fact)) => Self {
                conversation: entry.conversation,
                position: entry.position,
                id: entry.id,
                fact,
            },
            _ => Self {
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
    Definition(Box<crate::configuration::AgentSpec>),
    ConfigCreated(Box<crate::configuration::Creation>),
    ConfigChanged(Box<crate::configuration::Change>),
    ConfigResolved(Box<crate::configuration::Resolution>),
    Environment(crate::configuration::FactChange),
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
    /// Something a call did, such as a file it changed or a command it ran.
    /// It lands with the call's result; the model never reads it.
    Effect(StoredEffect),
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
    Checkpoint(CompactionCheckpoint),
    /// A host marked input through this position consumed without a model
    /// request.
    Acknowledged(u64),
    /// A workflow phase attempt entered, invoked or completed.
    Phase(PhaseEvent),
    /// A workflow run's outcome.
    Finished(Finished),
    /// A job was handed off.
    JobSubmitted(Job),
    JobStarted(JobStart),
    /// A job ended. A failed job can end again; the newest end stands.
    JobFinished(JobEnd),
    /// A conversation tree was deleted: its record in [`DELETIONS`].
    ///
    /// [`DELETIONS`]: crate::DELETIONS
    Deleted(Deleted),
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

    /// The message a message entry holds, owned.
    pub fn into_message(self) -> Option<StoredMessage> {
        match self {
            Self::Input(message) => Some(message),
            Self::Reply(reply) => Some(reply.message),
            Self::CallResult(result) => Some(result.message),
            Self::Returned(returned) => Some(returned.message),
            Self::Notice(notice) => Some(notice.message),
            _ => None,
        }
    }

    /// The awaited return this fact answers, by its handle: a child's
    /// return or a host's answer to a call that left a return pending.
    pub fn answers(&self) -> Option<&str> {
        self.message()?.answered()
    }
}

/// The newest input position the conversation's own model requests covered,
/// or a host marked consumed: input past it is pending. `starts` are the
/// requests' starts, oldest first.
pub(crate) fn consumed<'a>(
    starts: impl DoubleEndedIterator<Item = &'a RequestStart>,
    acknowledged: u64,
) -> u64 {
    starts
        .rev()
        .find(|start| start.own())
        .map_or(0, |start| start.through)
        .max(acknowledged)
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

    /// A saved progress update can end a fork just before its tool requests.
    /// Provisional output and replies consisting only of calls have no such cut.
    pub fn update_fork_position(&self) -> Option<u64> {
        if self.interrupted || self.calls.is_empty() || self.text().trim().is_empty() {
            return None;
        }
        reply_boundary(self.message.position())
    }

    /// Whether it ends its turn: a whole reply that asks for nothing.
    pub fn completes(&self) -> bool {
        !self.interrupted && self.calls.is_empty()
    }
}

// A reply and its request-end fact commit together.
fn reply_boundary(position: u64) -> Option<u64> {
    position.checked_add(1)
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
/// call or a status. It reads and writes as its record, [`Failure::detail`];
/// the other fields are read from it.
#[derive(Clone, Debug, PartialEq)]
pub struct Failure {
    /// One of [`failures`], or a tool's own kind.
    pub kind: String,
    pub message: String,
    /// What is known about a failed call's effects.
    pub certainty: Option<Certainty>,
    /// Whether the same call can simply be made again.
    pub retry_safe: bool,
    /// The provider's HTTP status.
    pub status: Option<u16>,
    /// Whether automatic retry may fix it.
    pub recoverable: bool,
    /// The whole record, kind-specific fields included, as the log holds
    /// it.
    pub detail: Value,
}

impl From<Value> for Failure {
    /// The failure a record describes. A record that names no kind reads
    /// with an empty one.
    fn from(record: Value) -> Self {
        Self::read(&record).unwrap_or_else(|| Self {
            kind: String::new(),
            message: string(record.get("message")).unwrap_or_default(),
            certainty: None,
            retry_safe: false,
            status: None,
            recoverable: false,
            detail: record,
        })
    }
}

impl Serialize for Failure {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.detail.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for Failure {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Value::deserialize(deserializer).map(Self::from)
    }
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

/// A model request started: the input position it covers, a digest of the
/// exact request and the host profile that served it. It is the `model`
/// entry's body.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct RequestStart {
    pub binding: syzygy_runtime_contracts::model::ProviderBinding,
    /// The request's name: the position its `model` entry holds.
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub purpose: Option<String>,
    /// What such a request was for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<Value>,
    /// Inline audit, if present. Engine::request_audit reads both inline and file-backed requests.
    #[serde(default, skip_serializing_if = "Option::is_none", rename = "request")]
    pub audit: Option<Value>,
}

impl RequestStart {
    /// Whether it is one of the conversation's own requests, which answer
    /// its input.
    pub fn own(&self) -> bool {
        self.purpose.is_none()
    }
}

/// A model request ended: a provider outcome, or `interrupted` when the
/// engine cut the request off. It is the `model.end` entry's body.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct RequestEnd {
    pub invocation: String,
    pub outcome: RequestOutcome,
    /// Provider-reported counts, when the provider reported any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<TokenUsage>,
    /// Why the engine cut it off, when it did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<Interrupt>,
    /// The reply it wrote, whole or partial.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<Failure>,
    /// What the provider answered before its answer was judged unusable,
    /// such as a reply cut short, usage included.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence: Option<Value>,
    /// When the next request may go, in milliseconds since the Unix epoch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_at: Option<u64>,
    /// The in-turn retry this failure led to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery: Option<usize>,
    /// The automatic continuation this failure led to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub continuation: Option<u32>,
    /// The failure blocked the conversation until new input.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub blocked: bool,
    /// What a summary or evidence request produced: the checkpoint and the
    /// compaction requests it settled, or the ranking and selection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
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
    /// Settings changed mid-request. Retry the same input with the new configuration.
    Reconfigured,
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
            "reconfigured" => Self::Reconfigured,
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
            Self::Reconfigured => "reconfigured",
            Self::Stopped => "stopped",
            Self::Cancelled => "cancelled",
            Self::Recovered => "recovered",
            Self::Unrecorded => "unrecorded",
            Self::Other(name) => name,
        }
    }
}

impl RequestEnd {
    pub(crate) fn new(invocation: &str, outcome: RequestOutcome) -> Self {
        Self {
            invocation: invocation.to_owned(),
            outcome,
            usage: None,
            reason: None,
            reply: None,
            failure: None,
            evidence: None,
            retry_at: None,
            recovery: None,
            continuation: None,
            blocked: false,
            detail: None,
        }
    }

    /// The end of a request the engine cut off.
    pub(crate) fn interrupted(invocation: &str, reason: Interrupt) -> Self {
        Self {
            reason: Some(reason),
            ..Self::new(invocation, RequestOutcome::Interrupted)
        }
    }

    /// The end of a request the provider failed, with what it answered.
    pub(crate) fn failed(invocation: &str, error: &ProviderError, failure: Value) -> Self {
        let evidence: &Value = &error.evidence;
        Self {
            usage: error.usage.as_deref().copied(),
            evidence: (!evidence.is_null()).then(|| evidence.clone()),
            failure: Some(failure.into()),
            ..Self::new(invocation, error.outcome().into())
        }
    }

    /// When the next request may go.
    pub fn retry_time(&self) -> Option<SystemTime> {
        self.retry_at.map(time)
    }

    /// Whether the provider answered unsuccessfully, so the request is due
    /// again.
    pub fn unsuccessful(&self) -> bool {
        matches!(
            self.outcome,
            RequestOutcome::Failed | RequestOutcome::Filtered | RequestOutcome::Truncated
        )
    }
}

impl From<ProviderOutcome> for RequestOutcome {
    fn from(outcome: ProviderOutcome) -> Self {
        match outcome {
            ProviderOutcome::Completed => Self::Completed,
            ProviderOutcome::Filtered => Self::Filtered,
            ProviderOutcome::Truncated => Self::Truncated,
            ProviderOutcome::Failed => Self::Failed,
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

impl Output {
    fn read(body: &Value) -> Option<Self> {
        Some(Self {
            invocation: string(body.get("invocation"))?,
            channel: OutputChannel::from_name(body.get("channel")?.as_str()?)?,
            offset: usize::try_from(body.get("offset")?.as_u64()?).ok()?,
            text: string(body.get("text"))?,
        })
    }
}

/// A call claimed just before it ran: the `call` entry's body.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct CallStart {
    pub call_id: String,
    pub tool: String,
    /// The reply that asked for it, by its message id, which the log holds
    /// as `message`.
    #[serde(rename = "message")]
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
    /// What the model reads after the output text, such as images.
    pub parts: Vec<Part>,
    /// The call ended the conversation's work, as an agent's completion
    /// does.
    pub terminal: bool,
    /// The return the call left the conversation awaiting.
    pub pending: Option<Handle>,
}

impl CallResult {
    fn read(message: StoredMessage, link: ToolCorrelation) -> Self {
        let failure = message.result("failure").and_then(Failure::read);
        let pending = message.result("pending").and_then(|pending| {
            Some(Handle {
                handle: string(pending.get("handle"))?,
                kind: string(pending.get("kind")).unwrap_or_default(),
            })
        });
        Self {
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
            parts: message.parts(),
            pending,
            message,
        }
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

/// An asynchronous return the conversation awaits: the `pending` entry's
/// body.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct Awaiting {
    /// What the return answers: a child's id, `child#term` for a later term
    /// of an agent, or a host's own handle.
    pub handle: String,
    /// Such as `agent` or `workflow`, or a host's own kind.
    pub kind: String,
    /// The call that started it, if one did. The log holds an empty string
    /// for none.
    #[serde(default, with = "blank_none")]
    pub call_id: Option<String>,
    #[serde(default, with = "blank_none")]
    pub tool: Option<String>,
    #[serde(default)]
    pub detail: Value,
}

impl Awaiting {
    /// A synchronous delegation resumes the parent only when the child
    /// answers the original request. Older asynchronous handles have no id.
    pub(crate) fn request_message(&self) -> Option<&str> {
        (self.kind == crate::Kind::Agent.as_str() && self.call_id.is_some() && self.tool.is_some())
            .then(|| self.detail.get("request_message")?.as_str())
            .flatten()
    }

    /// A return under `handle` of `kind`, which no call started.
    pub fn new(handle: impl Into<String>, kind: impl Into<String>) -> Self {
        Self {
            handle: handle.into(),
            kind: kind.into(),
            call_id: None,
            tool: None,
            detail: Value::Null,
        }
    }
}

/// An optional name the log holds as an empty string when it is absent.
mod blank_none {
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(
        name: &Option<String>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(name.as_deref().unwrap_or_default())
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<String>, D::Error> {
        let name = Option::<String>::deserialize(deserializer)?;
        Ok(name.filter(|name| !name.is_empty()))
    }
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
                .and_then(Lifecycle::from_name),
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
    fn read(message: StoredMessage) -> Self {
        let kind = notice_kind(&message).unwrap_or(NoticeKind::Other);
        Self { message, kind }
    }

    /// Its text, as the model and the operator read it.
    pub fn text(&self) -> &str {
        self.message.message.content().text()
    }
}

impl StoredMessage {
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
    /// A blocked workflow run went on.
    Running,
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
        // A terminal state ends the conversation whatever its id says; only
        // an agent's later terms number their ends.
        if let Some(outcome) = Lifecycle::ended(state) {
            return Self::Ended {
                term: end_term(id).unwrap_or(1),
                outcome,
                result: field("result").cloned().unwrap_or(Value::Null),
            };
        }
        if end_term(id).is_some() {
            return other();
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
            "running" => Self::Running,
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

impl Status {
    /// The input position the status covers, when it names one: input past
    /// it lifts a retry or a block.
    pub fn position(&self) -> Option<u64> {
        match self {
            Self::Retry { position, .. } => Some(*position),
            Self::Blocked { position, .. } => *position,
            _ => None,
        }
    }

    /// The failure that holds the conversation off, when one does.
    pub fn failure(&self) -> Option<&Failure> {
        match self {
            Self::Retry { failure, .. } | Self::Blocked { failure, .. } => failure.as_ref(),
            _ => None,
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
    /// One of the attempt's agents asked the operator a question and waits
    /// for the answer.
    Asked {
        agent: String,
        /// Whether it is the phase's root agent.
        executor: bool,
        question: String,
        reason: Option<String>,
    },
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
            "asked" => PhaseStep::Asked {
                agent: string(field("agent")).unwrap_or_default(),
                executor: field("executor")
                    .and_then(Value::as_bool)
                    .unwrap_or_default(),
                question: string(field("question")).unwrap_or_default(),
                reason: string(field("reason")),
            },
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
    /// The `finished` entry's whole body, the outcome included.
    pub fn record(&self) -> Value {
        let mut record = self.detail.clone();
        record.insert("outcome".into(), self.outcome.as_str().into());
        Value::Object(record)
    }

    fn read(body: &Value) -> Option<Self> {
        let mut detail = body.as_object()?.clone();
        let outcome = detail.remove("outcome")?;
        Some(Self {
            outcome: Lifecycle::from_name(outcome.as_str()?)?,
            detail,
        })
    }
}

/// What `entry` means, for the engine's own folds: `None` for an entry the
/// engine does not write, such as a host's own record. The kinds the engine
/// schedules from must read; any other entry it cannot read is `None`, as
/// one a newer version wrote may be.
pub(crate) fn decode(entry: &Entry) -> Result<Option<Fact>, Error> {
    Ok(Some(match entry.kind.as_str() {
        MESSAGE => message(StoredMessage::read(entry)?),
        crate::configuration::DEFINITION => Fact::Definition(body_of(entry)?),
        crate::configuration::CREATED => Fact::ConfigCreated(body_of(entry)?),
        crate::configuration::CHANGED => Fact::ConfigChanged(body_of(entry)?),
        crate::configuration::RESOLVED => Fact::ConfigResolved(body_of(entry)?),
        crate::configuration::FACT => Fact::Environment(body_of(entry)?),
        MODEL => Fact::RequestStarted(body_of(entry)?),
        MODEL_END => Fact::RequestEnded(body_of(entry)?),
        CALL => Fact::CallStarted(body_of(entry)?),
        PENDING => Fact::Awaiting(body_of(entry)?),
        CHECKPOINT => Fact::Checkpoint(body_of::<CompactionCheckpoint>(entry)?.at(entry.position)),
        _ => return Ok(lenient(entry)),
    }))
}

/// What an entry of a kind the engine schedules nothing from means, if it
/// reads.
fn lenient(entry: &Entry) -> Option<Fact> {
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
        OUTPUT => Fact::Output(Output::read(body)?),
        EFFECT => Fact::Effect(StoredEffect::read(entry).ok()?),
        STATUS => Fact::Status(Status::read(&entry.id, body)),
        CONTROL => Fact::Control(ControlRequest::read(entry)),
        ACKNOWLEDGED => Fact::Acknowledged(body.get("through")?.as_u64()?),
        PHASE => Fact::Phase(PhaseEvent::read(body)?),
        FINISHED => Fact::Finished(Finished::read(body)?),
        JOB => Fact::JobSubmitted(serde_json::from_value(body.clone()).ok()?),
        JOB_STARTED => Fact::JobStarted(serde_json::from_value(body.clone()).ok()?),
        JOB_FINISHED => Fact::JobFinished(serde_json::from_value(body.clone()).ok()?),
        DELETED => Fact::Deleted(serde_json::from_value(body.clone()).ok()?),
        _ => return None,
    })
}

/// An entry's body as the type the engine wrote it from.
fn body_of<T: DeserializeOwned>(entry: &Entry) -> Result<T, Error> {
    serde_json::from_value(entry.body.clone())
        .map_err(|error| Error::Invalid(format!("unreadable entry {:?}: {error}", entry.id)))
}

/// What a message entry means: replies are outgoing, call results answer
/// a request, returns answer an awaited handle, and notices include context
/// appended alongside a tool result. Anything else is input.
fn message(message: StoredMessage) -> Fact {
    if message.outgoing() {
        return Fact::Reply(Reply::read(message));
    }
    if let Some(link) = message.message.content().correlation().cloned() {
        return Fact::CallResult(CallResult::read(message, link));
    }
    let handle = message
        .answered()
        .or_else(|| ids::returned_handle(message.id()))
        .map(str::to_owned);
    if let Some(handle) = handle {
        return Fact::Returned(Returned::read(message, handle));
    }
    if message.source == sources::TOOL
        && let Some(task) = message
            .job_wakeup()
            .or_else(|| message.data.get("monitor_event")?.as_str())
    {
        let kind = NoticeKind::BackgroundTask {
            id: task.to_owned(),
            call_id: string(message.data.get("tool_call_id")),
            summary: string(message.data.get("summary")),
        };
        return Fact::Notice(Notice { message, kind });
    }
    match message.source.as_str() {
        sources::RUNTIME | sources::CHILD => Fact::Notice(Notice::read(message)),
        sources::TOOL if message.id().starts_with(ids::TOOL_CONTEXT) => {
            Fact::Notice(Notice::read(message))
        }
        _ => Fact::Input(message),
    }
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

fn string(value: Option<&Value>) -> Option<String> {
    string_ref(value).map(str::to_owned)
}

fn string_ref(value: Option<&Value>) -> Option<&str> {
    value.and_then(Value::as_str)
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

/// Names that read back as themselves, or as `Other` when unknown.
macro_rules! read_by_name {
    ($($name:ty),*) => {$(
        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                String::deserialize(deserializer).map(|name| Self::from_name(&name))
            }
        }
    )*};
}

read_by_name!(RequestOutcome, Interrupt);

fn raw<S: Serializer>(entry: &Entry, serializer: S) -> Result<S::Ok, S::Error> {
    use serde::ser::SerializeStruct;
    let mut fields = serializer.serialize_struct("Entry", 4)?;
    fields.serialize_field("kind", &entry.kind)?;
    fields.serialize_field("answers", &entry.answers)?;
    fields.serialize_field("metadata", &entry.metadata)?;
    fields.serialize_field("body", &entry.body)?;
    fields.end()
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

fn seconds<S: Serializer>(delay: &Duration, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_f64(delay.as_secs_f64())
}

#[cfg(test)]
#[path = "../tests/unit/read.rs"]
mod tests;
