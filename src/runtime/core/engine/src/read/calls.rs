//! Tool calls, pending handles and returned results.
use super::*;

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
    pub fn delegated_task(&self) -> Option<&str> {
        self.message.result("task")?.as_str()
    }

    pub(super) fn read(message: StoredMessage, link: ToolCorrelation) -> Self {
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

fn child_term(handle: &str) -> (&str, u64) {
    handle
        .rsplit_once('#')
        .and_then(|(child, term)| Some((child, term.parse().ok()?)))
        .unwrap_or((handle, 1))
}

impl Awaiting {
    pub fn workflow(&self) -> Option<&str> {
        (self.kind == crate::Kind::Workflow.as_str()).then_some(&self.handle)
    }

    pub fn asynchronous_child(&self) -> Option<&str> {
        (matches!(self.kind.as_str(), "agent" | "workflow")
            && self.detail.get("request_message").is_none())
        .then(|| child_term(&self.handle).0)
    }
    pub fn initial_agent(&self) -> Option<&str> {
        (self.kind == "agent" && child_term(&self.handle).0 == self.handle).then_some(&self.handle)
    }
    pub fn agent_name(&self) -> Option<&str> {
        self.detail["task_name"]
            .as_str()
            .or_else(|| self.detail["role"].as_str())
    }
    pub fn agent_description(&self) -> Option<&str> {
        self.detail["description"].as_str()
    }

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
    pub(super) fn read(message: StoredMessage, handle: String) -> Self {
        let (id, term) = child_term(&handle);
        let child = id.to_owned();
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
