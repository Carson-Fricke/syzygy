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

mod chats;
pub use chats::ChatSummary;
mod model;
pub use model::*;
mod usage;
pub use usage::{AccountTotals, ReportedCount, RequestUsage};
mod calls;
pub use calls::*;
mod notices;
pub use notices::*;
mod lifecycle;
pub use lifecycle::*;
mod decode;
pub(crate) use decode::decode;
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
    pub const DELEGATE_MODEL: &str = "delegate_model";
    pub const DESTINATION_MISMATCH: &str = "destination_mismatch";
    pub const PENDING_RETURNS: &str = "pending_returns";
    pub const COMPLETION_REQUIRED: &str = "completion_required";
    pub const REPLY_BLOCKED: &str = "reply_blocked";
    pub const SCHEMA_LOOP: &str = "tool_schema_loop";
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
    /// The configuration selected by this event, when it sets one.
    pub fn resolution(&self) -> Option<&crate::configuration::Resolution> {
        match self {
            Self::ConfigCreated(c) => Some(&c.effective),
            Self::ConfigChanged(c) => Some(&c.effective),
            Self::ConfigResolved(c) => Some(c),
            _ => None,
        }
    }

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
