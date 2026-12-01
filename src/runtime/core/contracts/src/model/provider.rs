//! The contract every model provider implements, and the checks every
//! completed reply passes before a host sees it.

use std::{collections::HashSet, error::Error as StdError, fmt, time::Duration};

use serde_json::{Map, Value};

use super::{
    ModelItem, ModelReply, OutputDelta, Tool, ToolCall, ToolInput, ToolNamespace, ToolResult,
    validate_calls, validate_tools,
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

/// A model provider. Every host drives every provider the same way.
pub trait Provider: Send {
    /// Credential-free identity of the account or key that this provider's
    /// native replay evidence is bound to. Hosts store it with a conversation
    /// and compare it before resuming one.
    fn connection(&self) -> &str;

    /// What this provider supports. Its constructor checks the provider's tools
    /// against this value, so a provider never holds tools it cannot advertise.
    fn capabilities(&self) -> Capabilities;

    /// Start a response to the settled history. An error returned here means
    /// the request was refused or never sent. An error from the stream means
    /// the response broke off after it started.
    fn stream(&mut self, history: &[ModelItem]) -> Result<FrameStream, ProviderError>;
}

/// Features that differ between providers.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Capabilities {
    /// Accepts free-form custom tools as well as JSON function tools.
    pub custom_tools: bool,
}

impl Capabilities {
    /// Reject a tool catalogue this provider cannot advertise.
    pub fn check(self, tools: &[ToolNamespace]) -> Result<(), ProviderError> {
        validate_tools(tools).map_err(ProviderError::invalid)?;
        let custom = tools
            .iter()
            .flat_map(|namespace| &namespace.tools)
            .any(|tool| matches!(tool, Tool::Custom { .. }));
        if custom && !self.custom_tools {
            return Err(ProviderError::invalid(
                "this provider supports only JSON function tools",
            ));
        }
        Ok(())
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
    /// The request, the replayed history or the response broke the contract.
    Invalid,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProviderError {
    pub kind: ErrorKind,
    /// The provider's HTTP status, when the failure had one.
    pub status: Option<u16>,
    pub message: String,
}

impl ProviderError {
    pub fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            status: None,
            message: message.into(),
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

    pub fn with_status(mut self, status: u16) -> Self {
        self.status = Some(status);
        self
    }

    pub fn is_transient(&self) -> bool {
        matches!(self.kind, ErrorKind::Transient { .. })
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
            Ok(Frame::Completed(reply)) => {
                check_reply(&reply, &previous).map(|()| Frame::Completed(reply))
            }
            frame => frame,
        };
        finished = !matches!(frame, Ok(Frame::Delta(_)));
        Some(frame)
    }))
}

fn check_reply(reply: &ModelReply, previous: &HashSet<String>) -> Result<(), ProviderError> {
    if reply.id.trim().is_empty() {
        return Err(ProviderError::invalid(
            "a completed reply needs an identity",
        ));
    }
    validate_calls(&reply.calls, previous.iter().map(String::as_str))
        .map_err(|error| ProviderError::invalid(error.to_string()))?;
    let object_arguments = reply.calls.iter().all(|call| match &call.input {
        ToolInput::Function { arguments } => {
            serde_json::from_str::<Value>(arguments).is_ok_and(|value| value.is_object())
        }
        ToolInput::Custom { .. } => true,
    });
    if !object_arguments {
        return Err(ProviderError::invalid(
            "function call arguments must encode a JSON object",
        ));
    }
    Ok(())
}
