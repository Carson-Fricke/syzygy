//! Provider-neutral model input, output, streaming, and tool contracts.

mod exchange;
mod files;
mod provider;
pub use exchange::{
    Body, Codec, EventStream, Prepared, Response, SessionCodec, Transport, dispatch,
};
mod route;
pub use route::AgentRoute;
mod results;
mod tools;
mod usage;

use std::{error::Error as StdError, fmt};

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub use crate::OutputDelta;
pub use files::{FileReader, Files, Uploaded};
pub use provider::{
    Cancellation, ErrorKind, Frame, FrameStream, OutputFormat, ProviderError, ReplayScope,
    RequestOptions, ToolChoice, checked_stream, settled_calls,
};
pub use results::{
    ChangeKind, CommandRun, FileChange, FileRef, Part, PlanStep, PlanUpdate, StepStatus,
    ToolEffect, ToolOutput,
};
pub use tools::{
    FunctionTool, Tool, ToolNamespace, freeform_object, freeform_schema, valid_tool_name,
    validate_tools,
};
pub use usage::{AccountMetric, ProviderOutcome, TokenUsage};

/// Only the source codec can classify an opaque argument received from a provider.
#[derive(Clone, Copy, Debug, Hash, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Assignment {
    Plaintext,
    Encrypted,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolCall {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assignment: Option<Assignment>,
    pub call_id: String,
    pub namespace: Option<String>,
    pub name: String,
    pub input: ToolInput,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ToolInput {
    Function { arguments: String },
    Custom { input: String },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolResult {
    pub call_id: String,
    pub output: ToolOutput,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ModelReply {
    pub id: String,
    pub text: String,
    pub calls: Vec<ToolCall>,
    /// Accounting belongs to the attempt, even when its replay data is private.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<Box<TokenUsage>>,
    /// Native replay evidence under the adapter's serialization contract.
    pub replay: Value,
}

#[derive(Clone, Debug, PartialEq)]
pub enum ModelItem {
    Developer(String),
    /// Input the model answers: text, and images, documents and files.
    User(Vec<Part>),
    /// A routed message from a delegated task. Its parts include a portable text rendering.
    Agent {
        author: String,
        recipient: String,
        parts: Vec<Part>,
    },
    /// The reasoning effort from here on. The request keeps the effort it
    /// began with, so everything before this stays as it was sent.
    Reasoning(String),
    Assistant {
        reply: ModelReply,
        results: Vec<ToolResult>,
    },
}

impl ModelItem {
    /// User input that is text alone.
    pub fn user(text: impl Into<String>) -> Self {
        Self::User(vec![Part::Text { text: text.into() }])
    }
}

/// A provider call needs a name and a unique identity in the conversation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ToolCallIdentityError {
    MissingIdentity,
    ReusedIdentity,
}

impl fmt::Display for ToolCallIdentityError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::MissingIdentity => "tool call identity and name must be nonempty",
            Self::ReusedIdentity => "provider reused a tool call identity",
        })
    }
}

impl StdError for ToolCallIdentityError {}

/// Check both the provider's current batch and identities present in earlier
/// history before exposing executable calls. A store must still fence the
/// snapshot at commitment to exclude concurrently accepted answers.
pub fn validate_calls<'a>(
    calls: &[ToolCall],
    previous: impl IntoIterator<Item = &'a str>,
) -> Result<(), ToolCallIdentityError> {
    validate_call_names_and_ids(
        calls
            .iter()
            .map(|call| (call.name.as_str(), call.call_id.as_str())),
        previous,
    )
}

/// Validate model-generated (tool_name, call_id) pairs against all previously
/// accepted call IDs in the host's authoritative conversation snapshot.
pub fn validate_call_names_and_ids<'a, 'b>(
    calls: impl IntoIterator<Item = (&'a str, &'a str)>,
    previous: impl IntoIterator<Item = &'b str>,
) -> Result<(), ToolCallIdentityError> {
    let mut seen = std::collections::HashSet::new();
    for (name, id) in calls {
        if name.trim().is_empty() || id.trim().is_empty() {
            return Err(ToolCallIdentityError::MissingIdentity);
        }
        if !seen.insert(id) {
            return Err(ToolCallIdentityError::ReusedIdentity);
        }
    }
    if !seen.is_empty() && previous.into_iter().any(|id| seen.contains(id)) {
        return Err(ToolCallIdentityError::ReusedIdentity);
    }
    Ok(())
}

/// Stable origin of native response data. The account is a fingerprint only.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderBinding {
    pub provider: String,
    pub account: String,
    pub model_id: String,
}

impl ProviderBinding {
    pub fn account(&self) -> Account {
        Account {
            provider: self.provider.clone(),
            fingerprint: self.account.clone(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum ProviderTool {
    WebSearch {
        allowed_domains: Vec<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        blocked_domains: Vec<String>,
    },
    WebFetch,
    CodeExecution,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ProviderToolKind {
    WebSearch,
    WebFetch,
    CodeExecution,
}
impl ProviderTool {
    pub fn kind(&self) -> ProviderToolKind {
        match self {
            Self::WebSearch { .. } => ProviderToolKind::WebSearch,
            Self::WebFetch => ProviderToolKind::WebFetch,
            Self::CodeExecution => ProviderToolKind::CodeExecution,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum WireKind {
    Other(String),
    AnthropicMessages,
    OpenAiResponses,
    ChatCompletions(Dialect),
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum Dialect {
    Plain,
    OpenRouter,
    DeepSeek,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum MediaKind {
    Image,
    Document,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Placement {
    Instructions,
    FirstMessage,
}
/// Credentials stay outside the log; the log keeps the fingerprint.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Account {
    pub provider: String,
    pub fingerprint: String,
}

/// A versioned request, response and native replay convention. Adapters publish
/// supported identities. They confer neither credentials nor access to another account.
#[derive(Clone, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WireContract {
    pub name: std::borrow::Cow<'static, str>,
    pub revision: u16,
}

impl WireContract {
    /// A pre-contract record used the original default. Never silently
    /// reinterpret it under a later revision.
    pub fn accepts(current: Option<&Self>, recorded: Option<&Self>) -> bool {
        match recorded {
            Some(contract) => current == Some(contract),
            None => current.is_none_or(|contract| contract.revision == 1),
        }
    }

    pub const fn new(name: &'static str, revision: u16) -> Self {
        Self {
            name: std::borrow::Cow::Borrowed(name),
            revision,
        }
    }
}

impl std::fmt::Display for WireContract {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} v{}", self.name, self.revision)
    }
}

/// One model as one provider serves it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderModel {
    pub model: String,
    pub id: String, // "anthropic/claude-opus-5-5" on OpenRouter
    pub wire: WireKind,
    /// Absent on pre-contract records and opaque host sessions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contract: Option<WireContract>,
    pub support: Support,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Support {
    pub tool_choice: bool,
    pub max_output_tokens: bool,
    /// JSON Schema constrained replies.
    pub json_output: bool,
    #[serde(default)]
    pub json_object: bool,
    pub reasoning: Vec<String>,
    pub provider_tools: Vec<ProviderToolKind>,
    pub freeform_tools: bool,
    pub provider_typed_tools: Vec<String>,
    pub media: Vec<MediaKind>,
    pub prompt: Placement, // an instructions field or the first message
    pub context_management: bool,
    /// A faster service tier for the same model.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub fast: bool,
    /// Changes a running conversation can append instead of sending its
    /// context again.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub incremental: Vec<Increment>,
}

/// What a provider's adapter knows about one model an account can use.
#[derive(Clone, Debug, PartialEq)]
pub struct ServedModel {
    pub id: String,
    pub name: String,
    pub context_window: u32,
    /// The largest window the model accepts, when that exceeds its default.
    pub max_context_window: Option<u32>,
    /// The longest reply, or 0 when the provider names no limit.
    pub output_limit: u32,
    /// The effort a request gets when nobody chose one.
    pub default_reasoning: Option<String>,
    /// Whether the provider's own client starts the model in fast mode.
    pub default_fast: bool,
    pub support: Support,
}

/// A setting that can change partway through a conversation while the
/// provider keeps what it already processed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Increment {
    Reasoning,
    Instructions,
}

impl Support {
    pub const fn basic() -> Self {
        Self {
            tool_choice: false,
            max_output_tokens: false,
            json_output: false,
            json_object: false,
            reasoning: Vec::new(),
            provider_tools: Vec::new(),
            freeform_tools: false,
            provider_typed_tools: Vec::new(),
            media: Vec::new(),
            prompt: Placement::Instructions,
            context_management: false,
            fast: false,
            incremental: Vec::new(),
        }
    }
}
impl Default for Support {
    fn default() -> Self {
        Self::basic()
    }
}

/// A direct function whose arguments can contain an opaque task.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssignmentTool {
    pub namespace: Option<String>,
    pub name: String,
}

impl AssignmentTool {
    pub fn matches(&self, namespace: Option<&str>, name: &str) -> bool {
        self.namespace.as_deref() == namespace && self.name == name
    }
}

/// Presentation choices made by the harness, independent of transport capabilities.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Presentation {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub assignment_tools: Vec<AssignmentTool>,
    pub script_execution: bool,
    pub turn_notes: bool,
    pub cache_last_turn: bool,
    pub omit_thinking: bool,
    pub sorted_tools: bool,
    pub namespace_prefix: String,
    pub compact_text: bool,
    pub block_results: Vec<String>,
    pub discovery: Option<Discovery>,
    pub use_model_defaults: bool,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Discovery {
    pub search: String,
    pub deferred: Vec<String>,
    pub placeholder: Option<DiscoveryPlaceholder>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveryPlaceholder {
    pub name: String,
    pub description: String,
    pub before: String,
}
