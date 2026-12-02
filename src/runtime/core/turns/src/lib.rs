//! Durable provider-independent turn execution over a conversation log.

mod step;
mod timeline;

use std::{error::Error as StdError, fmt, time::Duration};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use syzygy_runtime_contracts::{message, model};
use syzygy_runtime_storage::{CONVERSATION, Entry, LogError, NewEntry};

pub use message::{Body, Incoming, Message, Outgoing, Source};
pub use model::{
    Capabilities, ErrorKind, Frame, FrameStream, ModelItem, ModelReply, OutputDelta, OutputFormat,
    Provider, ProviderError, RequestOptions, ToolCall, ToolChoice, ToolInput, ToolOutput,
    ToolResult,
};
pub use syzygy_runtime_storage::{Log, MemoryLog};
pub use timeline::{Status, Timeline, WORKSPACE};

/// What the engine records besides messages.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    /// The chat's credential-free settings, written once before its first turn.
    Bound { binding: Value },
    /// A tool call was claimed and is about to run.
    Started { call_id: String },
}

/// One entry of a conversation, as the engine reads it back.
#[derive(Clone, Debug, PartialEq)]
pub enum Item {
    Message(Message),
    Event(Event),
}

/// An item and the position the store gave it. A chat's first item is at
/// position 2, after the entry that created its conversation.
#[derive(Clone, Debug, PartialEq)]
pub struct Record {
    pub sequence: u64,
    pub item: Item,
}

const MESSAGE: &str = "message";
const EVENT: &str = "event";

impl Item {
    /// The log id of this item. A retry of the same item reuses it.
    fn id(&self) -> String {
        match self {
            Self::Message(message) => message.id.clone(),
            Self::Event(Event::Bound { .. }) => "binding".into(),
            Self::Event(Event::Started { call_id }) => format!("started:{call_id}"),
        }
    }

    fn kind(&self) -> &'static str {
        match self {
            Self::Message(_) => MESSAGE,
            Self::Event(_) => EVENT,
        }
    }

    fn body(&self) -> Result<Value, Error> {
        match self {
            Self::Message(message) => serde_json::to_value(message),
            Self::Event(event) => serde_json::to_value(event),
        }
        .map_err(|error| Error::Store(Box::new(error)))
    }

    /// The log entry that records this item.
    fn entry(&self) -> Result<NewEntry, Error> {
        Ok(NewEntry::new(self.id(), self.kind(), self.body()?))
    }
}

impl TryFrom<Entry> for Record {
    type Error = Error;

    /// Read a stored entry back, checking that its id matches its content.
    fn try_from(entry: Entry) -> Result<Self, Error> {
        let item = match entry.kind.as_str() {
            CONVERSATION => {
                return Err(Error::Invalid(
                    "a conversation's first entry is not a timeline item".into(),
                ));
            }
            MESSAGE => Item::Message(serde_json::from_value(entry.body).map_err(unreadable)?),
            EVENT => Item::Event(serde_json::from_value(entry.body).map_err(unreadable)?),
            other => return Err(Error::Invalid(format!("unknown log entry kind {other:?}"))),
        };
        if item.id() != entry.id {
            return Err(Error::Invalid(
                "a log entry's id does not match its content".into(),
            ));
        }
        Ok(Self {
            sequence: entry.position,
            item,
        })
    }
}

fn unreadable(error: serde_json::Error) -> Error {
    Error::Invalid(format!("unreadable log entry: {error}"))
}

#[derive(Debug)]
pub enum Error {
    Invalid(String),
    Conflict,
    Store(Box<dyn StdError + Send + Sync>),
    Provider(ProviderError),
    StepLimit,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(message) => f.write_str(message),
            Self::Conflict => f.write_str("conversation changed during this operation"),
            Self::Store(error) => write!(f, "conversation storage failed: {error}"),
            Self::Provider(error) => write!(f, "model request failed: {error}"),
            Self::StepLimit => f.write_str("model step limit reached; resume to continue the turn"),
        }
    }
}

impl StdError for Error {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        match self {
            Self::Provider(error) => Some(error),
            Self::Store(error) => Some(error.as_ref()),
            _ => None,
        }
    }
}

impl From<LogError> for Error {
    fn from(error: LogError) -> Self {
        match error {
            LogError::Reused | LogError::Stale => Self::Conflict,
            LogError::Invalid(message) => Self::Invalid(message),
            LogError::Store(error) => Self::Store(error),
        }
    }
}

/// The host side of a running turn.
pub trait TurnHost {
    /// Execute a call the turn has durably claimed. Known refusals and failures
    /// are ordinary outputs. An error leaves the claim outstanding until the
    /// host records its verified outcome with `Timeline::resolve`.
    fn execute(&mut self, call: &ToolCall) -> Result<ToolOutput, String>;

    /// Provisional output from the current model step.
    fn output(&mut self, delta: OutputDelta);

    /// Return true to stop the turn at the next frame or step boundary.
    fn stop_requested(&self) -> bool {
        false
    }

    /// A transient provider failure will be retried after `delay`. Output
    /// from the failed attempt is superseded.
    fn retrying(&mut self, _delay: Duration, _error: &ProviderError) {}
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RunOutcome {
    Complete,
    /// The host stopped the turn and its partial output was recorded.
    Stopped,
    /// A durable claim has no outcome. Another worker may be executing it, or
    /// its process may have stopped. Only an externally verified receipt or an
    /// explicit operator decision may settle it.
    Uncertain {
        call_id: String,
    },
}

/// Check both the provider's current batch and identities present in earlier
/// history before exposing executable calls. A store must still fence the
/// snapshot at commitment to exclude concurrently accepted answers.
pub fn validate_calls<'a>(
    calls: &[ToolCall],
    previous: impl IntoIterator<Item = &'a str>,
) -> Result<(), Error> {
    model::validate_calls(calls, previous).map_err(Error::from)
}

/// Validate model-generated (tool_name, call_id) pairs against all previously
/// accepted call IDs in the host's authoritative conversation snapshot.
pub fn validate_call_names_and_ids<'a, 'b>(
    calls: impl IntoIterator<Item = (&'a str, &'a str)>,
    previous: impl IntoIterator<Item = &'b str>,
) -> Result<(), Error> {
    model::validate_call_names_and_ids(calls, previous).map_err(Error::from)
}

impl From<model::ToolCallIdentityError> for Error {
    fn from(error: model::ToolCallIdentityError) -> Self {
        Self::Invalid(error.to_string())
    }
}
