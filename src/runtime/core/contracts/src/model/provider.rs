//! The contract every model provider implements, and the checks every
//! completed reply passes before a host sees it.

use std::{collections::HashSet, error::Error as StdError, fmt, time::Duration};

use serde::Serialize;
use serde_json::{Map, Value};

use super::{
    Files, ModelItem, ModelReply, OutputDelta, ProviderOutcome, TokenUsage, Tool, ToolCall,
    ToolNamespace, ToolResult, validate_calls, validate_tools,
};

/// One step of a streamed response.
#[derive(Clone, Debug, PartialEq)]
pub enum Frame {
    /// Provisional output. Only a completed reply can become durable.
    Delta(OutputDelta),
    /// The final reply. A checked stream yields nothing after it.
    Completed(ModelReply),
}

/// Response frames pulled by the host. Dropping the stream cancels the request.
pub type FrameStream = Box<dyn Iterator<Item = Result<Frame, ProviderError>> + Send>;

/// A model provider. Every host drives every provider the same way, and one
/// provider can serve requests from several threads and agents at once.
pub trait Provider: Send + Sync {
    /// Credential-free identity of the account or key that this provider's
    /// native replay evidence is bound to. Hosts store it with a conversation
    /// and compare it before resuming one.
    fn connection(&self) -> &str;

    /// Stable provider and model identifiers for replay. A host-defined
    /// provider can use its unique model key as an opaque identity.
    fn wire(&self) -> super::WireKind {
        super::WireKind::ChatCompletions(super::Dialect::Plain)
    }

    fn binding(&self, key: &str) -> super::ProviderBinding {
        super::ProviderBinding {
            provider: key.into(),
            account: self.connection().into(),
            model_id: key.into(),
        }
    }

    /// What this provider supports. Each request's options are checked against
    /// this value before anything is sent.
    fn capabilities(&self) -> Capabilities;

    /// Start a response to the settled history. An error returned here means
    /// the request was refused or never sent. An error from the stream means
    /// the response broke off after it started.
    fn stream(
        &self,
        history: &[ModelItem],
        options: &RequestOptions,
    ) -> Result<FrameStream, ProviderError>;

    /// What a request for the settled history sends, as this provider sends
    /// it, kept with the request for audit. `None`, the default, keeps
    /// nothing.
    fn audit(&self, history: &[ModelItem], options: &RequestOptions) -> Option<Value> {
        let _ = (history, options);
        None
    }
}

/// A request's lifetime. Dropping its owner cancels pending transport I/O.
#[derive(Clone, Debug)]
pub struct Cancellation(std::sync::Weak<()>);

impl Cancellation {
    pub fn new(owner: &std::sync::Arc<()>) -> Self {
        Self(std::sync::Arc::downgrade(owner))
    }

    pub fn cancelled(&self) -> bool {
        self.0.strong_count() == 0
    }
}

impl PartialEq for Cancellation {
    fn eq(&self, other: &Self) -> bool {
        self.0.ptr_eq(&other.0)
    }
}

/// What one request asks of the model besides the history: the agent's
/// instructions and tools, and the shape of the reply.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RequestOptions {
    /// The admitted model row, local to this invocation and excluded from the wire.
    pub provider_model: Option<std::sync::Arc<super::ProviderModel>>,
    /// Provider-hosted abilities. Never dispatched to a local tool handler.
    pub provider_tools: Vec<super::ProviderTool>,
    /// Native declarations whose schema is defined by the wire protocol.
    /// The matching tool still dispatches to a local handler.
    pub typed_tools: std::collections::BTreeMap<String, String>,
    /// Request the provider's clear-thinking policy with every turn retained.
    pub context_management: bool,
    /// Local lifetime only. Never included in a request body or audit.
    pub cancellation: Option<Cancellation>,
    /// Instructions the model follows for this request.
    pub instructions: Option<String>,
    /// Tools the model may call.
    pub tools: Vec<ToolNamespace>,
    /// Whether the model may, must or must not call a tool.
    pub tool_choice: ToolChoice,
    /// The longest reply the model may produce, in tokens.
    pub max_output_tokens: Option<u32>,
    /// The shape the reply's text must take. `None` leaves it to the provider.
    pub output_format: Option<OutputFormat>,
    /// How hard the model should reason, in the provider's own terms.
    pub reasoning_effort: Option<String>,
    /// The host's files, which file parts refer to.
    pub files: Option<Files>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolChoice {
    #[default]
    Auto,
    None,
    Required,
}

/// The shape a reply's text must take.
#[derive(Clone, Debug, PartialEq)]
pub enum OutputFormat {
    Text,
    /// Any JSON object.
    JsonObject,
    /// JSON that matches `schema`.
    JsonSchema {
        name: String,
        description: Option<String>,
        schema: Value,
        strict: Option<bool>,
    },
}

/// Features that differ between providers.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Capabilities {
    /// Accepts free-form custom tools as well as JSON function tools.
    pub custom_tools: bool,
    /// Honours a tool choice other than `Auto`.
    pub tool_choice: bool,
    /// Honours a limit on the reply's length.
    pub max_output_tokens: bool,
    /// Holds the reply to a JSON output format.
    pub json_output: bool,
}

impl Capabilities {
    /// Reject request options this provider cannot honour.
    pub fn check(self, options: &RequestOptions) -> Result<(), ProviderError> {
        validate_tools(&options.tools).map_err(ProviderError::invalid)?;
        let custom = options
            .tools
            .iter()
            .flat_map(|namespace| &namespace.tools)
            .any(|tool| matches!(tool, Tool::Custom { .. }));
        let unsupported = if custom && !self.custom_tools {
            Some("this provider supports only JSON function tools")
        } else if options.tool_choice != ToolChoice::Auto && !self.tool_choice {
            Some("this provider cannot restrict which tools the model calls")
        } else if options.max_output_tokens.is_some() && !self.max_output_tokens {
            Some("this provider cannot limit the reply's length")
        } else if matches!(
            options.output_format,
            Some(OutputFormat::JsonObject | OutputFormat::JsonSchema { .. })
        ) && !self.json_output
        {
            Some("this provider cannot hold the reply to a JSON format")
        } else {
            None
        };
        unsupported.map_or(Ok(()), |message| Err(ProviderError::invalid(message)))
    }
}

/// How a host should treat a provider failure.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ErrorKind {
    /// Temporary. The same request may succeed later, after `retry_after` when
    /// the provider asked for a delay.
    Transient { retry_after: Option<Duration> },
    /// Sign-in or setup is needed: credentials are missing, expired or belong
    /// to another account, or the provider is not installed.
    Auth,
    /// The provider refused this request. Repeating it unchanged fails again.
    Rejected,
    /// The provider withheld the generation. Partial text is display-only.
    Filtered,
    /// A generation limit cut off the reply. Its calls must never run.
    Truncated,
    /// The request, the replayed history or the response broke the contract.
    Invalid,
    /// The provider's own code failed unexpectedly: a defect, not an answer
    /// from the provider. Retrying cannot help until the cause is fixed.
    Fault,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProviderError {
    pub kind: ErrorKind,
    /// The provider's HTTP status, when the failure had one.
    pub status: Option<u16>,
    /// The connection failed before the provider gave a definite answer, so
    /// whether it acted on the request is unknown. Such failures are transient.
    pub disconnected: bool,
    pub message: String,
    /// What the provider did answer before the answer was judged unusable,
    /// such as a reply cut short: its native evidence, usage included. Null
    /// when there was no answer.
    pub evidence: Box<Value>,
    pub usage: Option<Box<TokenUsage>>,
}

impl ProviderError {
    pub fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            status: None,
            disconnected: false,
            message: message.into(),
            evidence: Box::new(Value::Null),
            usage: None,
        }
    }

    /// The same failure, keeping what the provider answered.
    pub fn with_evidence(mut self, evidence: Value) -> Self {
        self.evidence = Box::new(evidence);
        self
    }

    pub fn with_usage(mut self, usage: Option<TokenUsage>) -> Self {
        self.usage = usage.map(Box::new);
        self
    }

    pub fn outcome(&self) -> ProviderOutcome {
        match self.kind {
            ErrorKind::Filtered => ProviderOutcome::Filtered,
            ErrorKind::Truncated => ProviderOutcome::Truncated,
            _ => ProviderOutcome::Failed,
        }
    }

    pub fn filtered(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Filtered, message)
    }

    pub fn truncated(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Truncated, message)
    }

    /// A failure of the connection itself, before a definite answer.
    pub fn disconnected(message: impl Into<String>) -> Self {
        Self {
            disconnected: true,
            ..Self::transient(message)
        }
    }

    pub fn transient(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Transient { retry_after: None }, message)
    }

    pub fn auth(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Auth, message)
    }

    pub fn rejected(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Rejected, message)
    }

    pub fn invalid(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Invalid, message)
    }

    pub fn fault(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Fault, message)
    }

    pub fn with_status(mut self, status: u16) -> Self {
        self.status = Some(status);
        self
    }

    pub fn is_transient(&self) -> bool {
        matches!(
            self.kind,
            ErrorKind::Transient { .. } | ErrorKind::Truncated
        )
    }

    /// The delay the provider asked for before a retry.
    pub fn retry_after(&self) -> Option<Duration> {
        match self.kind {
            ErrorKind::Transient { retry_after } => retry_after,
            _ => None,
        }
    }
}

impl fmt::Display for ProviderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)?;
        if let Some(status) = self.status {
            write!(f, " (HTTP {status})")?;
        }
        Ok(())
    }
}

impl StdError for ProviderError {}

/// The provider, model and connection that native replay evidence belongs to.
/// Stored evidence is the provider's native fields plus these three keys.
#[derive(Clone, Copy, Debug)]
pub struct ReplayScope<'a> {
    pub provider: &'a str,
    pub model: &'a str,
    pub connection: &'a str,
}

impl ReplayScope<'_> {
    /// Attach this scope to native replay fields.
    pub fn seal(self, mut native: Map<String, Value>) -> Value {
        native.insert("provider".into(), self.provider.into());
        native.insert("model".into(), self.model.into());
        native.insert("connection".into(), self.connection.into());
        Value::Object(native)
    }

    /// Return the stored fields when the evidence carries this scope.
    pub fn open(self, replay: &Value) -> Result<&Map<String, Value>, ProviderError> {
        let fields = replay
            .as_object()
            .ok_or_else(|| ProviderError::invalid("replay evidence must be an object"))?;
        let matches =
            |key: &str, expected: &str| fields.get(key).and_then(Value::as_str) == Some(expected);
        if !matches("provider", self.provider) || !matches("model", self.model) {
            return Err(ProviderError::invalid(
                "replay evidence belongs to another provider or model",
            ));
        }
        if !matches("connection", self.connection) {
            return Err(ProviderError::auth(
                "replay evidence belongs to another account or key",
            ));
        }
        Ok(fields)
    }
}

/// Pair each call of a settled reply with its result, in call order.
pub fn settled_calls<'a>(
    reply: &'a ModelReply,
    results: &'a [ToolResult],
) -> Result<Vec<(&'a ToolCall, &'a ToolResult)>, ProviderError> {
    let paired = reply.calls.len() == results.len()
        && reply
            .calls
            .iter()
            .zip(results)
            .all(|(call, result)| call.call_id == result.call_id);
    if !paired {
        return Err(ProviderError::invalid(
            "settled history must pair each tool call with its result in order",
        ));
    }
    Ok(reply.calls.iter().zip(results).collect())
}

/// Pass a provider's frames through the checks every completed reply must
/// satisfy. The stream ends after the completed reply or the first error.
pub fn checked_stream(
    history: &[ModelItem],
    mut frames: impl Iterator<Item = Result<Frame, ProviderError>> + Send + 'static,
) -> FrameStream {
    let previous: HashSet<String> = history
        .iter()
        .filter_map(|item| match item {
            ModelItem::Assistant { reply, .. } => Some(&reply.calls),
            ModelItem::Developer(_) | ModelItem::User(_) => None,
        })
        .flatten()
        .map(|call| call.call_id.clone())
        .collect();
    let mut finished = false;
    Box::new(std::iter::from_fn(move || {
        if finished {
            return None;
        }
        let frame = match frames.next()? {
            Ok(Frame::Completed(reply)) => match check_reply(&reply, &previous) {
                Ok(()) => Ok(Frame::Completed(reply)),
                Err(error) => Err(error
                    .with_usage(reply.usage.as_deref().copied())
                    .with_evidence(reply.replay)),
            },
            frame => frame,
        };
        finished = !matches!(frame, Ok(Frame::Delta(_)));
        Some(frame)
    }))
}

/// A reply needs an identity and fresh, distinct call identities. Arguments
/// are not checked here: the tool layer validates them against the tool's
/// schema and reports problems to the model, which can then correct itself.
fn check_reply(reply: &ModelReply, previous: &HashSet<String>) -> Result<(), ProviderError> {
    if reply.id.trim().is_empty() {
        return Err(ProviderError::invalid(
            "a completed reply needs an identity",
        ));
    }
    if reply.calls.is_empty()
        && reply
            .text
            .chars()
            .all(|c| c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c))
    {
        return Err(ProviderError::transient(
            "the provider returned no answer or tool calls",
        ));
    }
    validate_calls(&reply.calls, previous.iter().map(String::as_str))
        .map_err(|error| ProviderError::invalid(error.to_string()))
}
