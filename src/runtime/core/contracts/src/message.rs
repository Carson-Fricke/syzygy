//! Conversation messages: what a conversation's history holds, plus the
//! direction rules that FCA's session envelopes still use.

use serde::{Deserialize, Deserializer, Serialize, Serializer, de::Error as _};

use crate::{ToolCorrelation, model::ModelReply};

/// One entry in a conversation's history: what the engine stores and what a
/// provider renders for the model.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Message {
    /// Chosen by whoever writes the message. A retry reuses it.
    pub id: String,
    pub body: Body,
}

/// Which way a message travels.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "direction", rename_all = "snake_case")]
pub enum Body {
    /// Input arriving in the conversation.
    Incoming(Incoming),
    /// Output the model produced.
    Outgoing(Outgoing),
}

/// Input from the person driving the conversation, or a tool's result.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Incoming {
    pub source: Source,
    pub text: String,
    /// The tool call this message answers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answers: Option<ToolCorrelation>,
}

/// Who or what sent an incoming message.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    /// The person driving the conversation.
    Operator,
    /// A tool, reporting the result of a call.
    Tool,
}

/// A model reply, finished or stopped early.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Outgoing {
    /// The provider finished the reply.
    Complete(ModelReply),
    /// The reply was stopped. Only the text streamed before then remains.
    Interrupted { text: String },
}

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
