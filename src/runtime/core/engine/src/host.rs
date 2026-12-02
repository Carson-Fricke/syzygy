//! What the host supplies for each conversation: its model and its tools.

use std::sync::Arc;

use syzygy_runtime_contracts::{
    model::{Provider, RequestOptions},
    session::{SessionMessage, ToolRequest},
};

use crate::{Compaction, Conversation, EvidenceRanker, ToolSet};

pub type HostError = Box<dyn std::error::Error + Send + Sync>;

/// The model that answers a conversation.
pub struct Model {
    pub provider: Arc<dyn Provider>,
    /// The host's name for this provider and model. A reply's native replay
    /// evidence is replayed only under the profile and connection that
    /// recorded it; otherwise its tool calls are shown as evidence.
    pub profile: String,
    /// Instructions and reply settings. The engine sets `tools` from the
    /// conversation's tool set.
    pub options: RequestOptions,
}

/// The host's ports. The engine asks for them on every model request and
/// tool batch, so a host can change them while a conversation runs.
pub trait Host: Send + Sync {
    fn model(&self, conversation: &Conversation) -> Result<Model, HostError>;

    fn tools(&self, conversation: &Conversation) -> Result<Arc<ToolSet>, HostError>;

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
}
