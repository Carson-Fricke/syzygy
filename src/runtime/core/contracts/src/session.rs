//! FCA's session messages in the exact JSON shape FCA stores: a message's
//! identity, its direction, its content and its inbox position. Every value
//! is checked when it is made, whether from parts or from JSON, so holding
//! one means it is valid.

use std::{error::Error, fmt, sync::Arc};

use serde::{Deserialize, Deserializer, Serialize, Serializer, de::Error as _};
use serde_json::{Map, Value};

use crate::ToolCorrelation;

/// Why parts or JSON do not make a valid session message.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MessageError(String);

impl fmt::Display for MessageError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl Error for MessageError {}

impl From<&'static str> for MessageError {
    fn from(message: &'static str) -> Self {
        Self(message.into())
    }
}

/// Text with something besides whitespace in it, for the named field. Every
/// identity and source in a session message passes this check. Whitespace is
/// what Python's `str.strip` removes: Unicode whitespace and the four ASCII
/// information separators, which FCA's messages have always rejected as blank.
pub fn nonblank(value: String, field: &str) -> Result<String, MessageError> {
    if blank(&value) {
        return Err(MessageError(format!("{field} must be non-empty text")));
    }
    Ok(value)
}

/// The session definition of blank text, including Python's four ASCII
/// information separators. Applies to field validation and empty replies.
pub fn blank(text: &str) -> bool {
    text.chars()
        .all(|c| c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c))
}

/// One operation a model asked for. The arguments are the model's text,
/// unparsed.
#[derive(Clone, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "RequestFields")]
pub struct ToolRequest {
    id: String,
    name: String,
    arguments: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    assignment: Option<crate::model::Assignment>,
}

impl ToolRequest {
    pub fn new(
        id: impl Into<String>,
        name: impl Into<String>,
        arguments: impl Into<String>,
    ) -> Result<Self, MessageError> {
        Ok(Self {
            id: nonblank(id.into(), "request id")?,
            name: nonblank(name.into(), "request name")?,
            arguments: arguments.into(),
            assignment: None,
        })
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn with_assignment(mut self, assignment: Option<crate::model::Assignment>) -> Self {
        self.assignment = assignment;
        self
    }
    pub fn assignment(&self) -> Option<crate::model::Assignment> {
        self.assignment
    }
    pub fn arguments(&self) -> &str {
        &self.arguments
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RequestFields {
    id: String,
    name: String,
    #[serde(default)]
    arguments: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    assignment: Option<crate::model::Assignment>,
}

impl TryFrom<RequestFields> for ToolRequest {
    type Error = MessageError;

    fn try_from(fields: RequestFields) -> Result<Self, Self::Error> {
        Self::new(fields.id, fields.name, fields.arguments)
            .map(|request| request.with_assignment(fields.assignment))
    }
}

/// The join from a result to one request in one message, with every part
/// named.
pub fn correlation(
    request_message_id: impl Into<String>,
    request_id: impl Into<String>,
    tool_name: impl Into<String>,
) -> Result<ToolCorrelation, MessageError> {
    Ok(ToolCorrelation {
        request_message_id: nonblank(request_message_id.into(), "request message id")?,
        request_id: nonblank(request_id.into(), "request id")?,
        tool_name: nonblank(tool_name.into(), "tool name")?,
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CorrelationFields {
    request_message_id: String,
    request_id: String,
    tool_name: String,
}

/// What a message says: operator input, a delivery, a prompt, a tool result
/// or a model reply with the requests it made.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "ContentFields")]
pub struct MessageContent {
    text: String,
    source: String,
    correlation: Option<ToolCorrelation>,
    result: Option<Map<String, Value>>,
    requests: Vec<ToolRequest>,
}

impl MessageContent {
    pub fn new(
        text: impl Into<String>,
        source: impl Into<String>,
        correlation: Option<ToolCorrelation>,
        result: Option<Map<String, Value>>,
        requests: Vec<ToolRequest>,
    ) -> Result<Self, MessageError> {
        let correlation = correlation
            .map(|link| self::correlation(link.request_message_id, link.request_id, link.tool_name))
            .transpose()?;
        Ok(Self {
            text: text.into(),
            source: nonblank(source.into(), "content source")?,
            correlation,
            result,
            requests,
        })
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    /// Who or what produced the content, such as `operator`, `tool` or
    /// `agent`.
    pub fn source(&self) -> &str {
        &self.source
    }

    /// The request this content answers.
    pub fn correlation(&self) -> Option<&ToolCorrelation> {
        self.correlation.as_ref()
    }

    /// Structured data that travels with the text.
    pub fn result(&self) -> Option<&Map<String, Value>> {
        self.result.as_ref()
    }

    /// The operations a model reply asked for, in order.
    pub fn requests(&self) -> &[ToolRequest] {
        &self.requests
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ContentFields {
    text: String,
    source: String,
    #[serde(default)]
    correlation: Option<CorrelationFields>,
    #[serde(default)]
    result: Option<Map<String, Value>>,
    #[serde(default)]
    requests: Vec<ToolRequest>,
}

impl TryFrom<ContentFields> for MessageContent {
    type Error = MessageError;

    fn try_from(fields: ContentFields) -> Result<Self, Self::Error> {
        let correlation = fields.correlation.map(|link| ToolCorrelation {
            request_message_id: link.request_message_id,
            request_id: link.request_id,
            tool_name: link.tool_name,
        });
        Self::new(
            fields.text,
            fields.source,
            correlation,
            fields.result,
            fields.requests,
        )
    }
}

/// Which way a session message travels.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum MessageDirection {
    Incoming,
    Outgoing,
    Instruction,
}

impl MessageDirection {
    pub fn from_name(direction: &str) -> Result<Self, &'static str> {
        match direction {
            "incoming" => Ok(Self::Incoming),
            "outgoing" => Ok(Self::Outgoing),
            "instruction" => Ok(Self::Instruction),
            _ => Err("unsupported session direction"),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Incoming => "incoming",
            Self::Outgoing => "outgoing",
            Self::Instruction => "instruction",
        }
    }

    pub fn validate(self, requests: bool, correlation: bool) -> Result<(), &'static str> {
        if requests && self != Self::Outgoing {
            return Err("only outgoing messages may contain requests");
        }
        if correlation && self != Self::Incoming {
            return Err("only incoming messages may contain correlations");
        }
        Ok(())
    }
}

impl Serialize for MessageDirection {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for MessageDirection {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let name = String::deserialize(deserializer)?;
        Self::from_name(&name).map_err(D::Error::custom)
    }
}

/// A message in its session, in the order the session admitted it. Messages
/// that differ only in position share their content.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "MessageFields")]
pub struct SessionMessage {
    message_id: String,
    direction: MessageDirection,
    content: Arc<MessageContent>,
    position: u64,
}

impl SessionMessage {
    /// Only an outgoing message may hold requests, and only an incoming one
    /// may answer a request.
    pub fn new(
        message_id: impl Into<String>,
        direction: MessageDirection,
        content: Arc<MessageContent>,
        position: u64,
    ) -> Result<Self, MessageError> {
        let message_id = nonblank(message_id.into(), "message id")?;
        direction.validate(!content.requests.is_empty(), content.correlation.is_some())?;
        Ok(Self {
            message_id,
            direction,
            content,
            position,
        })
    }

    pub fn message_id(&self) -> &str {
        &self.message_id
    }

    pub fn direction(&self) -> MessageDirection {
        self.direction
    }

    pub fn content(&self) -> &Arc<MessageContent> {
        &self.content
    }

    pub fn position(&self) -> u64 {
        self.position
    }

    /// The same message at another position.
    pub fn at(&self, position: u64) -> Self {
        Self {
            position,
            ..self.clone()
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MessageFields {
    message_id: String,
    direction: MessageDirection,
    content: MessageContent,
    #[serde(default)]
    position: u64,
}

impl TryFrom<MessageFields> for SessionMessage {
    type Error = MessageError;

    fn try_from(fields: MessageFields) -> Result<Self, Self::Error> {
        Self::new(
            fields.message_id,
            fields.direction,
            Arc::new(fields.content),
            fields.position,
        )
    }
}
