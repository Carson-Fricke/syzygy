//! What the host supplies for each conversation: its model and its tools,
//! and the policies and workflow definitions that agents and runs use.

use std::{fmt, sync::Arc};

use serde_json::Value;
use syzygy_runtime_contracts::{
    OutputDelta,
    model::{Provider, RequestOptions},
    session::{SessionMessage, ToolRequest},
};

use crate::{Agent, Compaction, Conversation, Definition, EvidenceRanker, ToolSet};

pub type HostError = Box<dyn std::error::Error + Send + Sync>;

/// What a host port answers when it cannot answer now but may later, such
/// as a tool catalog whose service is unreachable. A turn that asks for the
/// conversation's model or tools and meets it continues automatically
/// later, as after a transient provider failure: `failure` is the reason
/// the model and the supervisor read, and new input resumes it sooner.
#[derive(Clone, Debug, PartialEq)]
pub struct Interruption {
    pub failure: Value,
}

impl Interruption {
    pub fn new(failure: Value) -> Self {
        Self { failure }
    }
}

impl fmt::Display for Interruption {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let message = self.failure.get("message").and_then(Value::as_str);
        f.write_str(message.unwrap_or("the host cannot answer now"))
    }
}

impl std::error::Error for Interruption {}

/// A host port's answer, or the failure it continues later with when it
/// returned an [`Interruption`].
pub(crate) fn answer<T>(asked: Result<T, HostError>) -> Result<Result<T, Value>, crate::Error> {
    match asked {
        Ok(answer) => Ok(Ok(answer)),
        Err(error) => match error.downcast::<Interruption>() {
            Ok(interruption) => Ok(Err(interruption.failure)),
            Err(error) => Err(crate::Error::host(error)),
        },
    }
}

/// The model that answers a conversation.
pub struct Model {
    pub provider: Arc<dyn Provider>,
    /// The host's name for this provider and model. A reply's native replay
    /// evidence is replayed only under the profile and connection that
    /// recorded it; complete call groups survive a binding change.
    pub profile: String,
    /// Instructions and reply settings. The engine sets `tools` from the
    /// conversation's tool set.
    pub options: RequestOptions,
}

/// Why a spawn or launch was refused: a short code and the text the caller
/// reads.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Denial {
    pub code: String,
    pub message: String,
}

impl Denial {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
        }
    }
}

/// The host's ports. The engine asks for them on every model request and
/// tool batch, so a host can change them while a conversation runs. A
/// `model` or `tools` port that cannot answer now returns an
/// [`Interruption`]; any other error fails the turn.
pub trait Host: Send + Sync {
    /// Rebind names to host resources for the specified configuration. A
    /// missing registry blocks execution without affecting log inspection.
    fn resources(
        &self,
        _conversation: &Conversation,
        _configuration: &crate::configuration::Configuration,
    ) -> Result<crate::configuration::Resources, HostError> {
        Err("missing agent registry".into())
    }

    /// Supply authorized sessions and reuse the recorded configuration for this term.
    fn register(
        &self,
        _: &Conversation,
        _: &ToolSet,
        _recorded: Option<&crate::configuration::AgentConfig>,
    ) -> Result<crate::configuration::Registration, HostError> {
        Err("missing application registry".into())
    }

    /// The host-authorized application catalog, also used for delegated allowances.
    fn catalog(&self, _: &Conversation) -> Result<Arc<ToolSet>, HostError> {
        Err("missing application catalog".into())
    }

    /// Each fragment of a conversation's own reply as it streams, for a host
    /// that shows replies live; `invocation` names the model request. A
    /// reply that streamed no text reaches the port whole when it completes.
    /// Summary and evidence requests stream nothing here. What lands in the
    /// log is the record; this port is only a view. The default shows
    /// nothing.
    fn output(&self, conversation: &Conversation, invocation: &str, delta: &OutputDelta) {
        let _ = (conversation, invocation, delta);
    }

    /// The text the model sees for an incoming message: a tool result when
    /// `request` names the call it answers. The default is FCA's: the
    /// message content as canonical JSON.
    fn render(&self, message: &SessionMessage, request: Option<&ToolRequest>) -> String {
        crate::render(message, request)
    }

    /// The conversation's context budgets and summary instructions. With
    /// none, the default, every request carries the whole history: there
    /// are no usage notices, checkpoints or capacity backstop.
    fn compaction(&self, _conversation: &Conversation) -> Result<Option<Compaction>, HostError> {
        Ok(None)
    }

    /// A ranker that picks retiring evidence to keep verbatim beside a
    /// checkpoint's summary. The default has none.
    fn evidence_ranker(&self, _conversation: &Conversation) -> Option<Arc<dyn EvidenceRanker>> {
        None
    }

    /// An approximate token count for context budgets. The default is FCA's
    /// estimate, a third of the text's UTF-8 bytes; a host may count with a
    /// tokenizer instead, such as `syzygy_tool_dispatch::count_tokens`.
    fn estimate_tokens(&self, text: &str) -> usize {
        crate::estimate_tokens(text)
    }

    /// Adjust or refuse an agent that `caller` asks to spawn, before the
    /// engine checks its limits: a role policy, tool allowances, budget
    /// ceilings. The default allows it as asked.
    fn authorize_spawn(&self, caller: &Conversation, spec: &mut Agent) -> Result<(), Denial> {
        let _ = (caller, spec);
        Ok(())
    }

    /// A host can further restrict operator input. `admitted` is the
    /// engine's rule: a conversation-kind agent accepts input until it ends,
    /// a one-shot agent only while it waits for an answer to its question.
    fn accepts_input(&self, agent: &Conversation, admitted: bool) -> bool {
        let _ = agent;
        admitted
    }

    /// Check an agent's explicit completion against the contract in its
    /// spec. The value returned is the result its caller receives; an error
    /// is the repair the agent reads.
    fn validate_result(&self, agent: &Conversation, completion: &Value) -> Result<Value, String> {
        let _ = agent;
        Ok(completion.clone())
    }

    /// The registered workflow definition with this id. A run launched under
    /// one version is never driven by another.
    fn workflow(&self, id: &str) -> Result<Option<Arc<Definition>>, HostError> {
        let _ = id;
        Ok(None)
    }
}
