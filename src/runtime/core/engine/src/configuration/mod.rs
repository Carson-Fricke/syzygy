//! Immutable author definitions, explicit choices and request-local resolution.
//! Only the host can supply executable bindings. No handler is serialized.
use crate::Tool;
pub use crate::{
    Binding as WorkflowBinding, CompletionMode, InputKind, JobState as JobStatus,
    Lifecycle as AgentStatus,
};
use chrono::NaiveDate;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    path::PathBuf,
    sync::Arc,
};
pub use syzygy_runtime_contracts::model::ProviderBinding;
use url::Url;

mod compiler;
pub use compiler::*;
mod journal;
pub use journal::*;
mod selection;
pub use selection::*;
mod resolve;
pub use resolve::*;

pub type ModelRef = String;
pub type AgentRef = String;
pub type ProviderRef = String;
pub type HarnessRef = String;
pub type HookRef = String;
pub type SpecHash = String;
pub type AccountFingerprint = String;
pub type AgentId = String;
pub type CallId = String;
pub type Assignment = String;
pub type JobId = String;
pub type Variant = String;
pub type Grammar = Value;
pub type ShellKind = String;
pub type ReasoningEffort = String;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReusePolicy {
    Fresh,
    Continue,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ProviderToolKind {
    WebSearch,
    WebFetch,
    CodeExecution,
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
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum FactKind {
    Workspace,
    Shell,
    Platform,
    Date,
    Timezone,
    Git,
    Permissions,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Default)]
pub struct WireNeeds {
    pub freeform_tools: bool,
    pub context_management: bool,
    pub provider_typed_tools: Vec<String>,
}
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CompactionSelections {
    mode: Option<Compaction>,
    threshold: Option<f32>,
}
/// A value the author fixes, or opens to selection within limits.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum Setting<T> {
    Fixed(T),
    Parameter {
        default: T,
        constraints: Constraints<T>,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum Constraints<T> {
    Unconstrained, // whatever the provider and host allow
    OneOf(Vec<T>),
    Range { min: T, max: T },
}
// Validation order: spec constraints, then what the bound provider supports
// for the model, then host policy. An error names the layer that refused.

/// Which models an agent may run on.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum ModelSetting {
    /// One model; its own settings can still be parameters.
    Fixed {
        model: ModelRef,
        config: ModelConfig,
    },
    /// A default and specific alternatives, each with its own settings.
    Listed {
        default: ModelRef,
        options: BTreeMap<ModelRef, ModelConfig>,
    },
    /// Any reachable model that meets `requires`. A model not in
    /// `overrides` takes the catalog's defaults and its family's harness.
    Any {
        default: ModelRef,
        requires: Requirements,
        overrides: BTreeMap<ModelRef, ModelConfig>,
    },
}

/// Settings that depend on the model.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelConfig {
    pub reasoning: Setting<ReasoningEffort>,
    pub provider: Setting<ProviderPick>,
    pub harness: Setting<HarnessPick>,
    pub provider_tools: Setting<Vec<ProviderTool>>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum ProviderPick {
    HostPreferred,
    Named(ProviderRef),
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum HarnessPick {
    ModelDefault,
    Named(HarnessRef),
    Plain,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum ProviderTool {
    WebSearch { allowed_domains: Vec<String> },
    WebFetch,
    CodeExecution,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct Requirements {
    pub tool_calling: bool,
    pub min_context: Option<u32>,
    pub media: Vec<MediaKind>, // images, documents
    pub provider_tools: Vec<ProviderToolKind>,
}

/// What an agent can be. Immutable; stored once in the log by hash.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentSpec {
    pub name: String,
    pub description: String,
    pub instructions: Instructions,
    pub input: InputKind, // conversation | one_shot
    pub completion: Option<CompletionMode>,
    pub contract: Value, // completion contract

    pub model: ModelSetting,
    pub compaction: Setting<Compaction>,
    pub permissions: Setting<PermissionMode>,

    pub capabilities: Setting<CapabilitySet>, // system or native tools
    pub application_tools: Setting<ToolSelection>, // by registry name
    pub skills: Setting<SkillSelection>,
    pub delegates: Setting<Vec<AgentRef>>, // agents it may spawn
    pub delegation_budget: Setting<u64>,

    pub hooks: Vec<HookRef>, // fixed, by name
    pub metadata: Value,     // opaque; never shown to the model
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum Instructions {
    /// The harness profile's base prompt, then this text.
    OnHarness(String),
    /// Only this text: no harness prompt (FCA's workflow agents).
    Own(String),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Copy, Eq, PartialOrd, Ord)]
#[serde(deny_unknown_fields)]
pub enum Capability {
    Shell,
    ReadFiles,
    WriteFiles,
    Search,
    ViewImages,
    SubAgents,
    OperatorInput,
    Plan,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct CapabilitySet(BTreeSet<Capability>);
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct ToolSelection(Vec<String>); // application tool names
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct SkillSelection(Vec<String>);

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum Compaction {
    None,
    Summary { threshold: Setting<f32> }, // the engine's own summary
                                         // Provider-side compaction: not now.
}

/// One setting with three effects: the approval gate, the profile's
/// context text, and the sandbox policy of a hosted shell.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Copy, Eq, PartialOrd, Ord)]
#[serde(deny_unknown_fields)]
pub enum PermissionMode {
    ReadOnly,
    Ask,
    AcceptEdits,
    Autonomous,
}

/// How an agent is configured. Reusable across chats, phases and
/// delegation. Every change returns a new, validated config.
#[derive(Clone, Debug, PartialEq)]
pub struct AgentConfig {
    spec: Arc<AgentSpec>,
    spec_hash: SpecHash,
    selections: ParameterSelections, // only explicit overrides
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct ParameterSelections {
    model: Option<ModelRef>,
    per_model: HashMap<ModelRef, ModelSelections>, // survive switches
    compaction: Option<CompactionSelections>,
    permissions: Option<PermissionMode>,
    capabilities: Option<CapabilitySet>,
    application_tools: Option<ToolSelection>,
    skills: Option<SkillSelection>,
    delegates: Option<Vec<AgentRef>>,
    delegation_budget: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct ModelSelections {
    reasoning: Option<ReasoningEffort>,
    provider: Option<ProviderPick>,
    harness: Option<HarnessPick>,
    provider_tools: Option<Vec<ProviderTool>>,
}

/// Everything one request runs under. Logged whenever it changes.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Resolved {
    pub model: ModelRef,
    pub binding: ProviderBinding,
    pub harness: HarnessBinding,
    pub reasoning: Option<ReasoningEffort>,
    pub permissions: PermissionMode,
    pub compaction: Compaction,
    pub capabilities: CapabilitySet,
    pub application_tools: Vec<String>,
    pub provider_tools: Vec<ProviderTool>,
    pub skills: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HarnessBinding {
    pub profile: HarnessRef, // "claude-code", "codex", "dsh", "plain"
    pub version: String,     // "2.1.347", "rust-v0.179.0"
    pub variant: String,     // e.g. Codex "tools" or "code-mode"
}

/// Mutable execution state is independent of the reusable definition.
#[derive(Clone, Debug, PartialEq)]
pub struct Agent {
    pub id: AgentId,
    pub config: AgentConfig,
    pub owner: Option<AgentId>,
    pub returns_to: Option<AgentId>,
    pub call: Option<CallId>, // the call that spawned it
    pub workflow: Option<WorkflowBinding>,
    pub message_targets: Vec<AgentId>,
    pub budget_spent: u64, // the limit is in the config
    pub status: AgentStatus,
}

/// A phase names a configured agent instead of repeating its fields.
#[derive(Clone, Debug, PartialEq)]
pub struct AgentPhase {
    pub agent: AgentConfig,
    pub assignment: Assignment,
    pub reuse: ReusePolicy,
}
// Phase { name, inputs, kind: Agent(AgentPhase) | Deterministic | Terminal,
//         route, required } is unchanged.

pub trait Profile: Send + Sync {
    fn id(&self) -> HarnessRef;
    fn version(&self) -> &str;
    /// The tool set for this model: Codex's tools for gpt-5.5,
    /// its code mode for gpt-5.6 and gpt-6.x.
    fn variant(&self, model: &ModelFacts) -> Variant;
    /// What it wants from the wire, each with a fallback.
    fn needs(&self, variant: &Variant) -> WireNeeds;

    fn prompt(&self, variant: &Variant) -> Option<Block>;
    /// Context for the facts that changed at one log position.
    fn context(&self, facts: &Facts, changed: &[FactKind]) -> Vec<Block>;
    /// Native tools for the granted capabilities. A capability it
    /// leaves out gets the system tool.
    fn tools(
        &self,
        variant: &Variant,
        granted: &CapabilitySet,
        support: &Support,
    ) -> Vec<NativeTool>;
    /// A background task ended, the tools changed, ...
    fn notice(&self, notice: &Notice) -> Block;
}

#[derive(Default, Clone)]
pub struct HarnessRegistry {
    profiles: Vec<Arc<dyn Profile>>,
} // one line per harness

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Block {
    pub role: Role,
    pub text: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Copy, Eq, PartialOrd, Ord)]
#[serde(deny_unknown_fields)]
pub enum Role {
    BasePrompt,  // Anthropic system · Codex's first developer message
    Instruction, // a developer message · a system block before the chat
    UserNote,    // <system-reminder> in a user turn ·
                 // Codex's <environment_context> user message
}

#[derive(Clone)]
pub struct NativeTool {
    pub capability: Capability, // replaces the system tool for it
    pub declaration: Declaration,
    pub handler: Arc<dyn Tool>, // native result text over the shared implementation
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum Declaration {
    Function {
        name: String,
        description: String,
        schema: Value,
        strict: bool,
    },
    /// Codex's apply_patch. Becomes a function taking `input` where the
    /// provider has no free-form tools.
    Freeform {
        name: String,
        description: String,
        grammar: Option<Grammar>,
    },
    /// A provider-defined tool we run (Anthropic `bash_20250124`).
    ProviderTyped { name: String, kind: String },
}

/// Folded from `fact` entries in the log, up to a position.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Facts {
    pub workspace: PathBuf,
    pub shell: ShellKind,
    pub platform: String,
    pub date: NaiveDate,
    pub timezone: String,
    pub git: bool,
    pub permissions: PermissionMode,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum Notice {
    JobEnded {
        job: JobId,
        status: JobStatus,
        output: Option<PathBuf>,
    },
    ToolsChanged {
        from: HarnessRef,
        to: HarnessRef,
    },
}

/// The model catalog: what a model is, wherever it is served.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelFacts {
    pub model: ModelRef, // "claude-opus-5-5", "gpt-5.5", "deepseek-v4.1-flash"
    pub family: Family,
    pub default_harness: HarnessRef, // Claude → claude-code, Gpt → codex, DeepSeek → dsh
    pub context_window: u32,
    pub output_limit: u32,
    pub reasoning: Vec<ReasoningEffort>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum Family {
    Claude,
    Gpt,
    DeepSeek,
    Other(String),
} // Other → plain

/// One row per provider; most are data.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderSpec {
    pub id: ProviderRef, // "anthropic", "chatgpt", "openrouter", "copilot", "deepseek"
    pub endpoint: Url,
    pub auth: AuthKind,
    pub models: ModelSource,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum AuthKind {
    ApiKey { env: String }, // ANTHROPIC_API_KEY, DEEPSEEK_API_KEY, ...
    ChatGptAccount,         // OpenAI's sign-in for third-party apps
    GitHubDevice,           // Copilot, once its terms are checked
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum ModelSource {
    Listed(Vec<ProviderModel>),
    Discovered { list: Url }, // Copilot, OpenRouter: plan- and org-dependent
}

/// Credentials stay outside the log; the log keeps the fingerprint.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Account {
    pub provider: ProviderRef,
    pub fingerprint: AccountFingerprint,
}

/// One model as one provider serves it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderModel {
    pub model: ModelRef,
    pub id: String,     // "anthropic/claude-opus-5-5" on OpenRouter
    pub wire: WireKind, // chosen per model: Copilot differs by family
    pub support: Support,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum WireKind {
    AnthropicMessages,
    OpenAiResponses,
    ChatCompletions(Dialect),
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum Dialect {
    Plain,
    OpenRouter,
    DeepSeek,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Support {
    pub reasoning: Vec<ReasoningEffort>,
    pub provider_tools: Vec<ProviderToolKind>,
    pub freeform_tools: bool,
    pub provider_typed_tools: Vec<String>,
    pub media: Vec<MediaKind>,
    pub prompt: Placement,        // an instructions field or the first message
    pub context_management: bool, // Claude Code's clear-thinking setting
}
