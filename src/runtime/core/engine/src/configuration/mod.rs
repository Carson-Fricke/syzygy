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
pub mod grants;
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
pub use syzygy_runtime_contracts::model::ProviderToolKind;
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
    pub context_management: bool,
    #[serde(default)]
    pub presentation: syzygy_runtime_contracts::model::Presentation,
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
#[allow(clippy::large_enum_variant)] // An agent has one, so its size costs nothing.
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
    /// Pin a contract for this agent. None selects the model's advertised default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wire_contract: Option<WireContract>,
    pub provider_tools: Setting<Vec<ProviderTool>>,
    // Left out while they keep their first values, so a definition stored
    // before they existed keeps its hash.
    #[serde(default, skip_serializing_if = "unset")]
    pub speed: Setting<Speed>,
    #[serde(default, skip_serializing_if = "unset")]
    pub context: Setting<ContextSize>,
}
impl Default for ModelConfig {
    /// Every setting open, starting from the model's and host's own choices.
    fn default() -> Self {
        Self {
            reasoning: Setting::parameter(String::new()),
            provider: Setting::parameter(ProviderPick::HostPreferred),
            harness: Setting::parameter(HarnessPick::ModelDefault),
            wire_contract: None,
            provider_tools: Setting::parameter(vec![]),
            speed: Setting::default(),
            context: Setting::default(),
        }
    }
}
fn unset<T: Default + PartialEq>(setting: &Setting<T>) -> bool {
    *setting == Setting::default()
}
impl<T: Default> Default for Setting<T> {
    fn default() -> Self {
        Self::parameter(T::default())
    }
}

/// Whether requests use the model's faster service tier.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum Speed {
    #[default]
    ModelDefault,
    Standard,
    Fast,
}

/// How much of the model's context window a conversation may fill.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum ContextSize {
    #[default]
    ModelDefault,
    Tokens(u32),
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
pub use syzygy_runtime_contracts::model::ProviderTool;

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
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct AgentConfig {
    spec: Arc<AgentSpec>,
    #[serde(skip)]
    spec_hash: SpecHash,
    selections: Box<ParameterSelections>, // only explicit overrides
}

/// The value of each setting, before a provider or host has a say. The
/// model, provider and delegates have accessors of their own.
#[derive(Clone, Debug, PartialEq)]
pub struct Values {
    /// Empty for the model's default.
    pub reasoning: ReasoningEffort,
    pub harness: HarnessPick,
    pub provider_tools: Vec<ProviderTool>,
    pub speed: Speed,
    pub context: ContextSize,
    /// The share of the context window a chat fills before it is summarized,
    /// or `None` when it never is.
    pub compaction: Option<f32>,
    pub permissions: PermissionMode,
    pub capabilities: CapabilitySet,
    pub skills: Vec<String>,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    speed: Option<Speed>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    context: Option<ContextSize>,
}

/// Everything one request runs under. Logged whenever it changes.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Resolved {
    pub model: ModelRef,
    pub binding: ProviderBinding,
    pub harness: HarnessBinding,
    pub reasoning: Option<ReasoningEffort>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub fast: bool,
    /// The chosen context window, when it isn't the model's default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u32>,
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
/// Only the term assignment is serialized. Identity is the log's conversation
/// key. Lifecycle and spending are folded from the ledger, never supplied by a caller.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Agent {
    #[serde(skip)]
    pub id: AgentId,
    pub config: AgentConfig,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<AgentId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub returns_to: Option<AgentId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call: Option<CallId>,
    /// A task the caller handed to one of its delegates, which counts
    /// against the caller's delegation budget for good.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub task: bool,
    /// The role version authorized before any per-call model override.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delegate_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow: Option<WorkflowBinding>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub message_targets: Vec<AgentId>,
    #[serde(skip)]
    pub budget_spent: u64,
    #[serde(skip, default = "pending")]
    pub status: AgentStatus,
}
fn pending() -> AgentStatus {
    AgentStatus::Pending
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

#[derive(Default, Clone, Copy)]
pub struct SummaryOptions {
    pub inline: bool,
    pub export_transcript: bool,
}

pub trait Profile: Send + Sync {
    fn id(&self) -> HarnessRef;
    fn version(&self) -> &str;
    /// Whether the operator can select the read-only Plan catalog.
    fn supports_plan_mode(&self) -> bool {
        false
    }
    /// The tool set for this model: Codex's tools for gpt-5.5,
    /// its code mode for gpt-5.6 and gpt-6.x.
    fn variant(&self, model: &ModelFacts) -> Variant;
    /// What it wants from the wire, each with a fallback.
    fn needs(&self, variant: &Variant) -> WireNeeds;
    /// Override a model default only if its provider offers the preference.
    fn preferred_effort(&self, _model: &ModelFacts) -> Option<&str> {
        None
    }

    fn prompt(&self, variant: &Variant) -> Option<Block>;
    /// Specialize the working prompt for an agent launched by a parent.
    fn child_prompt(&self, _instructions: &Instructions) -> Option<String> {
        None
    }
    /// Request a summary in the original conversation, keeping its declarations.
    fn summary_options(&self) -> SummaryOptions {
        SummaryOptions::default()
    }
    /// Whether the model sees interrupted attempts and retry notices for
    /// transient transport failures. The log always retains both.
    fn replay_transport_failures(&self) -> bool {
        true
    }
    /// Emit and replay the runtime's periodic context estimates. Profiles
    /// with native conventions can opt out without changing capacity checks.
    fn usage_notices(&self) -> bool {
        true
    }
    /// Format a completed batch and optionally follow it with a reminder.
    /// Usage belongs to the request that made the calls. Changes affect
    /// only the projected request, never the stored results.
    fn prepare_tool_results(
        &self,
        _model: &str,
        _reply: &syzygy_runtime_contracts::model::ModelReply,
        _usage: Option<syzygy_runtime_contracts::model::TokenUsage>,
        _results: &mut [syzygy_runtime_contracts::model::ToolResult],
    ) -> Option<syzygy_runtime_contracts::model::ModelItem> {
        None
    }
    /// Prepare the model-visible history after the host has assembled the log.
    fn prepare_history(
        &self,
        _history: &mut Vec<syzygy_runtime_contracts::model::ModelItem>,
        _checkpoint: Option<(usize, &crate::CompactionCheckpoint)>,
    ) {
    }
    /// Thread-level policies take effect in model context at the next
    /// operator prompt. Tool authorization always uses the live policy.
    fn permissions_on_prompt(&self) -> bool {
        false
    }
    /// Context at one log position. Prior modes come from the replayed
    /// conversation, so a shared profile never carries state across chats.
    fn context(
        &self,
        facts: &Facts,
        changed: &[FactKind],
        agent: &AgentConfig,
        prior_modes: &[PermissionMode],
    ) -> Vec<Block>;
    /// Profiles with on-demand skills offer their descriptions and a
    /// checked invocation tool. Other profiles receive the selected text.
    fn skill_tool(
        &self,
        _agent: &AgentConfig,
        _selected: &BTreeMap<String, String>,
    ) -> Option<(String, RegisteredTool)> {
        None
    }
    /// An assigned child can have a narrower catalog than a top-level chat.
    fn tools(
        &self,
        agent: Option<&AgentConfig>,
        variant: &Variant,
        granted: &CapabilitySet,
        support: &Support,
    ) -> Vec<NativeTool>;
    /// A profile can expose its checked catalog through a language runtime.
    fn package(
        &self,
        _variant: &Variant,
        _tools: &[Declaration],
        _handlers: Arc<crate::ToolSet>,
    ) -> Option<Vec<RegisteredTool>> {
        None
    }
    /// Optional wire group for a tool. Handler names stay unique across groups.
    fn tool_namespace(
        &self,
        _variant: &Variant,
        _name: &str,
    ) -> Option<(&'static str, &'static str)> {
        None
    }
    /// A background task ended, the tools changed, ...
    fn notice(&self, notice: &Notice) -> Block;
    /// Supply the summary instructions and limits for the resolved model.
    fn summary(&self, _model: &ModelFacts) -> Option<crate::Compaction> {
        None
    }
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
    pub operation: crate::Operation,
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
    /// The author's instructions changed. The earlier ones stay where the
    /// model first read them; `text` is what applies from here on.
    InstructionsChanged {
        text: String,
    },
}

/// Model facts from a single provider and account.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelFacts {
    pub model: ModelRef, // "claude-opus-5-5", "gpt-5.5", "deepseek-v4.1-flash"
    pub family: Family,
    pub default_harness: HarnessRef,
    pub context_window: u32,
    /// The largest window the model accepts, when that exceeds its default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_context_window: Option<u32>,
    pub output_limit: u32,
    pub reasoning: Vec<ReasoningEffort>,
    /// The effort the model uses when a request names none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_reasoning: Option<ReasoningEffort>,
    /// Whether the model starts in fast mode where a provider offers it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub default_fast: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum Family {
    /// Preserve legacy externally tagged identifiers in persisted snapshots.
    Other(String),
    /// Host-defined name. Any new family can be registered without engine changes.
    #[serde(untagged)]
    Named(String),
}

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
    Session,
    ApiKey {
        env: String,
    }, // ANTHROPIC_API_KEY, DEEPSEEK_API_KEY, ...
    /// The host resolves this opaque sign-in identifier to an account.
    SignIn(String),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum ModelSource {
    Listed(Vec<ProviderModel>),
    Discovered { list: Url }, // Copilot, OpenRouter: plan- and org-dependent
}

pub use syzygy_runtime_contracts::model::{
    Account, Dialect, Increment, MediaKind, Placement, ProviderModel, Support, WireContract,
    WireKind,
};
