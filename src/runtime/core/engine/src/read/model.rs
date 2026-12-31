//! Model replies, request lifecycles and provider failures.
use super::*;

/// What a partial reply holds when nothing streamed before it was cut off.
/// The model reads them as evidence. A host shows [`Reply::written`].
pub(crate) const UNWRITTEN_FAILED: &str = "Model generation interrupted by provider failure.";
pub(crate) const UNWRITTEN_STOPPED: &str = "Model turn stopped before it completed.";
pub(crate) const UNWRITTEN_STEERED: &str = "Model turn interrupted by new operator input.";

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
    pub(super) fn read(message: StoredMessage) -> Self {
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
                    assignment: request.assignment(),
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

    /// The model's own words: [`Self::text`], or nothing when it was cut off
    /// before it wrote any.
    pub fn written(&self) -> &str {
        match self.text() {
            UNWRITTEN_FAILED | UNWRITTEN_STOPPED | UNWRITTEN_STEERED if self.interrupted => "",
            text => text,
        }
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
pub(super) fn reply_boundary(position: u64) -> Option<u64> {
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
    #[serde(skip_serializing_if = "Option::is_none")]
    pub assignment: Option<syzygy_runtime_contracts::model::Assignment>,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contract: Option<crate::configuration::WireContract>,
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
    pub(super) fn from_name(name: &str) -> Self {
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
    pub(super) fn from_name(name: &str) -> Self {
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
    pub(super) fn read(body: &Value) -> Option<Self> {
        Some(Self {
            invocation: string(body.get("invocation"))?,
            channel: OutputChannel::from_name(body.get("channel")?.as_str()?)?,
            offset: usize::try_from(body.get("offset")?.as_u64()?).ok()?,
            text: string(body.get("text"))?,
        })
    }
}
