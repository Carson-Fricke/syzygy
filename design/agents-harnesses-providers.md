# Agents, harness profiles and providers: requirements

Agreed 17 December 2026. This is the text form of
[agents-harnesses-providers.html](agents-harnesses-providers.html): the same
structure, stated as requirements.

## Conventions

- **MUST**, **MUST NOT**, **SHOULD** and **MAY** are used as in RFC 2119.
- The interfaces in code blocks are normative: type names, fields, variants
  and method signatures. Their doc comments are part of the requirement.
  An implementation MAY add private items. It MUST NOT rename, drop or
  reshape a public one.
- *The log* is Syzygy's append-only log. *A host* is a program that embeds
  the runtime: the Syzygy app or FCA.

## 1. Goals and limits

- **G-1** Each model MUST run in the harness it was trained in, matching it on
  the wire: tool names, schemas, result text, request shape, prompt and
  context, including all of that harness's native tools.
- **G-2** Every provider's activity MUST be recorded in the single
  append-only log.
- **G-3** The runtime MUST offer typed interfaces for reading the log.
- **G-4** Adding a provider, model, harness or shell backend MUST mean adding
  one registry entry (section 13).
- **G-5** Conversations, sub-agents and workflows MUST share one agent
  abstraction. That abstraction separates what an agent can be
  (`AgentSpec`), how it is configured (`AgentConfig`) and what it is doing
  (`Agent`).
- **G-6** Syzygy MUST call model APIs directly. It MUST NOT run Claude Code,
  Codex, `dsh` or any other first-party CLI to serve a request, and MUST NOT
  read a harness's prompt or tool descriptions from its installed program.
- **G-7** Out of scope: provider-side (remote) compaction, and carrying
  reasoning from one model to another.

### Policy and licensing

- **POL-1** Claude Code: the profile MUST mirror its tool names, schema
  structure, result formats and request shape exactly. The system prompt, tool
  descriptions and schema field descriptions MAY match the pinned release
  verbatim or with minor edits. G-6 and POL-3 still apply.
- **POL-2** Codex (Apache-2.0) and DeepSeek Harness (MIT) material MAY be
  vendored. Vendored material MUST be pinned to a release tag and shipped with
  its license and notice files, and each ported file MUST say where it came
  from.
- **POL-3** Anthropic requests MUST use an API key and the user agent
  `Syzygy/<version>`. They MUST NOT use:
  - subscription OAuth tokens;
  - the `claude-code-20250219` or `oauth-2025-04-20` betas;
  - Claude Code's user agent or `x-app` header;
  - Claude Code's billing system block.
- **POL-4** ChatGPT MUST be reached through OpenAI's sign-in for third-party
  apps, with Syzygy's own client registration.
- **POL-5** A provider that signs in with a subscription's credentials
  (GitHub Copilot) MUST NOT ship until its terms are confirmed to allow
  Syzygy's use. It MUST use Syzygy's own OAuth client registration, never
  another application's client id.
- **POL-6** Credentials MUST NOT appear in the log, in URLs or in test
  fixtures. The log holds account fingerprints only.

## 2. Layers

Each layer is a registry. The model picks the harness profile, and the
provider limits how that profile is rendered.

| Layer | Holds | Lives in |
|---|---|---|
| Agent definitions | `AgentSpec` values, application tools, provider rows, accounts, host policy | app, FCA |
| Agent configuration | `Setting<T>`, `AgentSpec`, `AgentConfig`, `Resolved`, `Agent`, `AgentPhase`, validation, the compile driver | runtime core |
| Harness profiles | `Profile` implementations: Claude Code, Codex, DSH, plain. Prompt, context blocks, native tools, notices. One shared implementation per capability: shell, files, search, patch, approvals, sub-agents. | harness crate |
| Model catalog and providers | `ModelFacts`, `ProviderSpec`, `Codec` per wire format | runtime adapters |
| Append-only log | Specs by hash, config changes, resolutions, facts, messages, calls, results, effects, replies with provider data tagged by binding | storage |

- **LAY-1** Nothing under `src/runtime` defines a specific agent, tool,
  prompt, role name, workflow or harness profile.
- **LAY-2** The `Profile` trait and the types it exchanges (`Block`, `Role`,
  `NativeTool`, `Declaration`, `Facts`, `Notice`) MUST be defined where the
  compile driver can call them, which is the runtime core. Profile
  implementations and the shared implementations MUST live in the harness
  crate.
- **LAY-3** The Python bindings MUST expose the runtime types and operations
  in this document.

## 3. Tool kinds

| Kind | Defined by | Run by | Examples | Declared as |
|---|---|---|---|---|
| Application tools | The app or FCA | Syzygy, calling the application's handler | FCA knowledge search, studies | Function schema, the same in every harness |
| System tools | Syzygy | Syzygy | Completion, phase completion, spawning, messaging and cancelling sub-agents, operator input; plain declarations of the shared capabilities for agents without a harness | Function schema |
| Native tools | A harness profile | Syzygy, over the shared implementation | Claude Code: Bash, Read, Write, Edit, Glob, Grep, Agent. Codex: `exec_command`, `write_stdin`, `apply_patch`, `view_image`, `request_user_input` | Function schema, free-form grammar, or a provider type (`bash_20250124`) |
| Provider tools | The provider | The provider | Web search, web fetch, code execution, file search | Named by ability in the spec; the bound provider supplies the declaration |

- **TOOL-1** Each capability MUST have exactly one implementation.
- **TOOL-2** Each request MUST carry at most one declaration per capability.
  When the active profile has a native tool for a granted capability, that
  tool MUST be used; otherwise the system tool is used.
- **TOOL-3** Application tools MUST be declared the same way in every harness.
- **TOOL-4** A provider tool the bound provider cannot supply MUST fail
  validation. It MUST NOT be dropped silently.
- **TOOL-5** A provider-defined tool that Syzygy runs, such as Anthropic's
  `bash_20250124`, is a native tool with a `ProviderTyped` declaration.

## 4. Agent structs (runtime core)

`AgentSpec` says what an agent can be, `AgentConfig` how it is configured, and
`Agent` what it is doing. The spec is pure data. Tools, hooks and skills are
named in it and bound from host registries at run time, so a spec can be
stored and replayed.

### Setting

```rust
/// A value the author fixes, or opens to selection within limits.
pub enum Setting<T> {
    Fixed(T),
    Parameter { default: T, constraints: Constraints<T> },
}

pub enum Constraints<T> {
    Unconstrained,          // whatever the provider and host allow
    OneOf(Vec<T>),
    Range { min: T, max: T },
}
// Validation order: spec constraints, then what the bound provider supports
// for the model, then host policy. An error names the layer that refused.
```

- **SET-1** Every setting MUST be fixed unless its author opts it into being
  a parameter.
- **SET-2** A parameter MUST support a default, optional constraints and
  allowed choices, inspection of available and selected values, validated
  updates, reset to its default, and nesting. For example, a fixed model can
  have a configurable reasoning effort.
- **SET-3** A selection MUST pass three checks in order: the spec's
  constraints, then what the bound provider supports for the model, then host
  policy. An error MUST name the check that refused it.
- **SET-4** Whether a parameter can change and who may change it MUST be
  separate questions.
- **SET-5** Syzygy MUST NOT translate reasoning levels between models,
  substitute native tools, or silently drop a capability.

### ModelSetting and ModelConfig

```rust
/// Which models an agent may run on.
pub enum ModelSetting {
    /// One model; its own settings can still be parameters.
    Fixed { model: ModelRef, config: ModelConfig },
    /// A default and specific alternatives, each with its own settings.
    Listed { default: ModelRef, options: BTreeMap<ModelRef, ModelConfig> },
    /// Any reachable model that meets `requires`. A model not in
    /// `overrides` takes the catalog's defaults and its family's harness.
    Any { default: ModelRef, requires: Requirements,
          overrides: BTreeMap<ModelRef, ModelConfig> },
}

/// Settings that depend on the model.
pub struct ModelConfig {
    pub reasoning: Setting<ReasoningEffort>,
    pub provider: Setting<ProviderPick>,
    pub harness: Setting<HarnessPick>,
    pub provider_tools: Setting<Vec<ProviderTool>>,
}

pub enum ProviderPick { HostPreferred, Named(ProviderRef) }
pub enum HarnessPick { ModelDefault, Named(HarnessRef), Plain }
pub enum ProviderTool { WebSearch { allowed_domains: Vec<String> }, WebFetch, CodeExecution }

pub struct Requirements {
    pub tool_calling: bool,
    pub min_context: Option<u32>,
    pub media: Vec<MediaKind>,              // images, documents
    pub provider_tools: Vec<ProviderToolKind>,
}
```

- **MOD-1** An agent's model setting MUST be one of three forms: one fixed
  model, a listed set of options, or any model that meets stated
  requirements.
- **MOD-2** The provider and the harness MUST be per-model settings.
  `HostPreferred` picks from the providers that serve the model and for
  which the host has an account. `ModelDefault` uses the model family's
  harness. `Plain` uses the plain profile.
- **MOD-3** Settings chosen for one model MUST survive a switch to another
  model and back.

### AgentSpec

```rust
/// What an agent can be. Immutable; stored once in the log by hash.
pub struct AgentSpec {
    pub name: String,
    pub description: String,
    pub instructions: Instructions,
    pub input: InputKind,                   // conversation | one_shot
    pub completion: Option<CompletionMode>,
    pub contract: Value,                    // completion contract

    pub model: ModelSetting,
    pub compaction: Setting<Compaction>,
    pub permissions: Setting<PermissionMode>,

    pub capabilities: Setting<CapabilitySet>,      // system or native tools
    pub application_tools: Setting<ToolSelection>, // by registry name
    pub skills: Setting<SkillSelection>,
    pub delegates: Setting<Vec<AgentRef>>,         // agents it may spawn
    pub delegation_budget: Setting<u64>,

    pub hooks: Vec<HookRef>,                       // fixed, by name
    pub metadata: Value,          // opaque; never shown to the model
}
```

### Instructions, capabilities and the rest

```rust
pub enum Instructions {
    /// The harness profile's base prompt, then this text.
    OnHarness(String),
    /// Only this text: no harness prompt (FCA's workflow agents).
    Own(String),
}

pub enum Capability {
    Shell, ReadFiles, WriteFiles, Search, ViewImages,
    SubAgents, OperatorInput, Plan,
}
pub struct CapabilitySet(BTreeSet<Capability>);
pub struct ToolSelection(Vec<String>);    // application tool names
pub struct SkillSelection(Vec<String>);

pub enum Compaction {
    None,
    Summary { threshold: Setting<f32> },  // the engine's own summary
    // Provider-side compaction: not now.
}

/// One setting with three effects: the approval gate, the profile's
/// context text, and the sandbox policy of a hosted shell.
pub enum PermissionMode { ReadOnly, Ask, AcceptEdits, Autonomous }
```

- **SPEC-1** An `AgentSpec` MUST be immutable and pure data: serializable,
  with no handlers or code inside it.
- **SPEC-2** Tool, hook, skill and delegate names MUST be bound from host
  registries at run time. If a name can no longer be bound, the
  conversation MUST stay readable but MUST NOT resume, and the error MUST
  name what is missing.
- **SPEC-3** Tool and skill selections MUST stay within what the spec and the
  host allow.
- **SPEC-4** `delegates` MUST list the only agents this agent may spawn. The
  active profile MUST offer them through its native tool (Claude Code's
  Agent tool, with `subagent_type` naming them) or else the system spawn
  tool.
- **SPEC-5** Hooks MUST be fixed and named.
- **SPEC-6** `metadata` MUST be structured and set by the consumer. It MUST:
  - be readable from host and tool execution interfaces;
  - be available for the agent's whole life, including workflow execution and
    recovery;
  - never be injected into the model's context;
  - stay independent of assignment messages and conversation history;
  - be preserved across configuration changes.

  Syzygy MUST NOT interpret it. FCA, for example, uses it to name an agent's
  knowledge collections.

### AgentConfig

```rust
/// How an agent is configured. Reusable across chats, phases and
/// delegation. Every change returns a new, validated config.
pub struct AgentConfig {
    spec: Arc<AgentSpec>,
    spec_hash: SpecHash,
    selections: ParameterSelections,     // only explicit overrides
}

impl AgentSpec {
    pub fn default_config(self: &Arc<Self>) -> AgentConfig;
}

impl AgentConfig {
    pub fn with_model(&self, model: ModelRef) -> Result<Self, ConfigError>;
    /// For the selected model; kept if the model changes and changes back.
    pub fn with_reasoning(&self, effort: ReasoningEffort) -> Result<Self, ConfigError>;
    pub fn with_provider(&self, pick: ProviderPick) -> Result<Self, ConfigError>;
    pub fn with_harness(&self, pick: HarnessPick) -> Result<Self, ConfigError>;
    pub fn with_permissions(&self, mode: PermissionMode) -> Result<Self, ConfigError>;
    // ... with_compaction, with_capabilities, with_tools, with_skills, reset(field)

    pub fn inspect(&self) -> Vec<ParameterView>;     // available and selected values
    pub fn resolve(&self, registries: &Registries, policy: &dyn HostPolicy)
        -> Result<Resolved, ConfigError>;
}
```

### ParameterSelections (private)

```rust
struct ParameterSelections {
    model: Option<ModelRef>,
    per_model: HashMap<ModelRef, ModelSelections>,  // survive switches
    compaction: Option<CompactionSelections>,
    permissions: Option<PermissionMode>,
    capabilities: Option<CapabilitySet>,
    application_tools: Option<ToolSelection>,
    skills: Option<SkillSelection>,
    delegates: Option<Vec<AgentRef>>,
}

struct ModelSelections {
    reasoning: Option<ReasoningEffort>,
    provider: Option<ProviderPick>,
    harness: Option<HarnessPick>,
    provider_tools: Option<Vec<ProviderTool>>,
}
```

- **CFG-1** An `AgentConfig` MUST refer to exactly one `AgentSpec`. It MUST
  store only explicit overrides and resolve everything else from the spec.
- **CFG-2** An `AgentConfig` MUST be able to exist without a running agent,
  and MUST be reusable across conversations, workflows and delegated agents.
- **CFG-3** Every change MUST produce a new, validated config. Changing a
  fixed setting MUST be rejected.
- **CFG-4** `ParameterSelections` MUST stay private: consumers use the
  validated methods only. It MUST stay a typed struct, not a dynamically
  typed parameter registry.

### Resolved

```rust
/// Everything one request runs under. Logged whenever it changes.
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

pub struct ProviderBinding {
    pub provider: ProviderRef,        // "anthropic", "chatgpt", "copilot", ...
    pub account: AccountFingerprint,  // never the secret
    pub model_id: String,             // the provider's name for the model
}

pub struct HarnessBinding {
    pub profile: HarnessRef,          // "claude-code", "codex", "dsh", "plain"
    pub version: String,              // "2.1.347", "rust-v0.179.0"
    pub variant: String,              // e.g. Codex "tools" or "code-mode"
}
```

### Agent and AgentPhase

```rust
/// What an agent is doing. These fields live in today's engine
/// AgentSpec and move here.
pub struct Agent {
    pub id: AgentId,
    pub config: AgentConfig,
    pub owner: Option<AgentId>,
    pub returns_to: Option<AgentId>,
    pub call: Option<CallId>,               // the call that spawned it
    pub workflow: Option<WorkflowBinding>,
    pub message_targets: Vec<AgentId>,
    pub budget_spent: u64,                  // the limit is in the config
    pub status: AgentStatus,
}

/// A phase names a configured agent instead of repeating its fields.
pub struct AgentPhase {
    pub agent: AgentConfig,
    pub assignment: Assignment,
    pub reuse: ReusePolicy,
}
// Phase { name, inputs, kind: Agent(AgentPhase) | Deterministic | Terminal,
//         route, required } is unchanged.
```

- **AGT-1** Identity, relationships, budget spent and status MUST live in
  `Agent`, not in the spec or the config.
- **AGT-2** Root agents, delegated agents and workflow agents MUST use the
  same `AgentConfig`.
- **WF-1** A workflow phase MUST NOT repeat instructions, model settings,
  tools, metadata or any other agent property. It names an `AgentConfig`.
- **WF-2** One spec MUST be reusable across phases and workflows with
  different configs.
- **WF-3** The workflow engine supplies execution bindings when a phase is
  entered.

## 5. Harness structs

A profile reproduces a first-party harness as its models saw it in training.
It labels text by role, not by wire format; the provider's codec decides where
each piece goes. Profiles render facts from the log, so after a harness switch
the new profile re-renders the context from the same facts.

### Profile

```rust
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
    fn tools(&self, variant: &Variant, granted: &CapabilitySet,
             support: &Support) -> Vec<NativeTool>;
    /// A background task ended, the tools changed, ...
    fn notice(&self, notice: &Notice) -> Block;
}

pub struct HarnessRegistry { profiles: Vec<Arc<dyn Profile>> }  // one line per harness
```

### Block, NativeTool and Declaration

```rust
pub struct Block { pub role: Role, pub text: String }

pub enum Role {
    BasePrompt,   // Anthropic system · Codex's first developer message
    Instruction,  // a developer message · a system block before the chat
    UserNote,     // <system-reminder> in a user turn ·
                  // Codex's <environment_context> user message
}

pub struct NativeTool {
    pub capability: Capability,      // replaces the system tool for it
    pub declaration: Declaration,
    pub handler: Arc<dyn Tool>,      // native result text over the shared implementation
}

pub enum Declaration {
    Function { name: String, description: String, schema: Value, strict: bool },
    /// Codex's apply_patch. Becomes a function taking `input` where the
    /// provider has no free-form tools.
    Freeform { name: String, description: String, grammar: Option<Grammar> },
    /// A provider-defined tool we run (Anthropic `bash_20250124`).
    ProviderTyped { name: String, kind: String },
}
```

### Facts and Notice

```rust
/// Folded from `fact` entries in the log, up to a position.
pub struct Facts {
    pub workspace: PathBuf,
    pub shell: ShellKind,
    pub platform: String,
    pub date: NaiveDate,
    pub timezone: String,
    pub git: bool,
    pub permissions: PermissionMode,
}

pub enum Notice {
    JobEnded { job: JobId, status: JobStatus, output: Option<PathBuf> },
    ToolsChanged { from: HarnessRef, to: HarnessRef },
}
```

### Shared implementations

```rust
// One implementation per capability. Profiles call these; models never
// see them directly.
pub trait Shell: Send + Sync {          // local runner today; a hosted sandbox later
    fn run(&self, cmd: &Command, limit: Limit) -> Ran;
    fn start(&self, cmd: &Command, owner: Owner) -> SessionId;  // job + lease
    fn poll(&self, id: SessionId, input: Option<&str>, wait: Duration) -> Polled;
    fn stop(&self, id: SessionId);
}
pub trait Approve: Send + Sync { fn approve(&self, action: Approval<'_>) -> Result<bool, Error>; }

pub mod files  { /* read, write, edit */ }
pub mod search { /* glob, grep */ }
pub mod patch  { /* Codex apply_patch: parse, plan, commit */ }
pub mod diff   { /* unified diffs for FileChange effects */ }
// Sub-agents and operator input go through the engine (spawn, pause);
// a profile only declares and formats them.
```

- **HAR-1** The model MUST pick the profile: `HarnessPick::ModelDefault`
  resolves to the model family's harness. The provider only limits how the
  profile is rendered. A spec MAY fix or open the choice.
- **HAR-2** A profile MUST choose a variant per model. For example, Codex
  uses its tools for gpt-5.5 and earlier, and its code mode for gpt-5.6 and
  gpt-6.x, which Codex rust-v0.179.0 marks as code-mode only.
- **HAR-3** A profile MUST label each piece of text with a `Role` and MUST
  NOT produce wire format.
- **HAR-4** Context MUST be rendered from facts at each log position where
  they changed. The same facts MUST render to the same text.
- **HAR-5** Job endings and tool changes MUST reach the model as the active
  profile's notice blocks.
- **HAR-6** A profile's wire needs MUST each have a fallback. A free-form tool
  becomes a function taking `input` on a provider without free-form tools.
- **HAR-7** Adding a harness MUST mean one `Profile` implementation and one
  registry line.
- **HAR-8** The profile's id, version and variant MUST be recorded with each
  resolution.

### The profiles

- **PRO-1 Claude Code** mirrors Claude Code 2.1.347. It offers Bash, Read,
  Write, Edit, Glob, Grep and Agent, with Claude Code's names, schema
  structure and result text.
  - Bash runs in bash; on Windows that is Git Bash, never WSL.
  - A background command writes its output to a file Read can open, and its
    end reaches the model as `<task-notification>`.
  - The environment block is a `UserNote`.
  - The request sends Claude Code's context-management setting (clear
    thinking, keep all) where the provider supports it.
  - The prompt and descriptions follow POL-1.
- **PRO-2 Codex** mirrors Codex rust-v0.179.0, vendored and pinned (POL-2).
  - Its base prompt is a `BasePrompt` placed as Codex places it: first in
    `input`, as a developer message.
  - The permissions message is an `Instruction`; `<environment_context>` is a
    `UserNote`.
  - The tools variant offers `exec_command`, `write_stdin`, `apply_patch` (a
    grammar tool, or a function where the provider lacks free-form tools),
    `view_image` and `request_user_input`. Each tool goes to the models Codex
    offers it to, with Codex's specs and output formats.
  - The code-mode variant serves the models Codex marks as code-mode only.
- **PRO-3 DSH** mirrors a pinned DeepSeek Harness release, vendored under MIT
  (POL-2). Its prompt, tools and context MUST match what that release sends,
  as captured on the wire. It is the default for the DeepSeek family.
- **PRO-4 Plain** has no base prompt and offers system tools only. It is the
  default for a model with no known family.

## 6. Model and provider structs (runtime adapters)

A model's identity and family are separate from the providers that serve it.
A provider is an endpoint, a sign-in method and an entry for each model it
serves. An account holds the credentials. Wire formats are few and shared, so
Copilot reuses the Messages and Responses codecs with its own transport.

### ModelFacts

```rust
/// The model catalog: what a model is, wherever it is served.
pub struct ModelFacts {
    pub model: ModelRef,             // "claude-opus-5-5", "gpt-5.5", "deepseek-v4.1-flash"
    pub family: Family,
    pub default_harness: HarnessRef, // Claude → claude-code, Gpt → codex, DeepSeek → dsh
    pub context_window: u32,
    pub output_limit: u32,
    pub reasoning: Vec<ReasoningEffort>,
}

pub enum Family { Claude, Gpt, DeepSeek, Other(String) }  // Other → plain
```

### ProviderSpec and Account

```rust
/// One row per provider; most are data.
pub struct ProviderSpec {
    pub id: ProviderRef,          // "anthropic", "chatgpt", "openrouter", "copilot", "deepseek"
    pub endpoint: Url,
    pub auth: AuthKind,
    pub models: ModelSource,
}

pub enum AuthKind {
    ApiKey { env: String },       // ANTHROPIC_API_KEY, DEEPSEEK_API_KEY, ...
    ChatGptAccount,               // OpenAI's sign-in for third-party apps
    GitHubDevice,                 // Copilot, once its terms are checked
}

pub enum ModelSource {
    Listed(Vec<ProviderModel>),
    Discovered { list: Url },     // Copilot, OpenRouter: plan- and org-dependent
}

/// Credentials stay outside the log; the log keeps the fingerprint.
pub struct Account { pub provider: ProviderRef, pub fingerprint: AccountFingerprint }
```

### ProviderModel and Support

```rust
/// One model as one provider serves it.
pub struct ProviderModel {
    pub model: ModelRef,
    pub id: String,               // "anthropic/claude-opus-5-5" on OpenRouter
    pub wire: WireKind,           // chosen per model: Copilot differs by family
    pub support: Support,
}

pub enum WireKind { AnthropicMessages, OpenAiResponses, ChatCompletions(Dialect) }
pub enum Dialect { Plain, OpenRouter, DeepSeek }

pub struct Support {
    pub reasoning: Vec<ReasoningEffort>,
    pub provider_tools: Vec<ProviderToolKind>,
    pub freeform_tools: bool,
    pub provider_typed_tools: Vec<String>,
    pub media: Vec<MediaKind>,
    pub prompt: Placement,        // an instructions field or the first message
    pub context_management: bool, // Claude Code's clear-thinking setting
}
```

### Codec and Transport

```rust
/// One per wire format. Renders a prepared request and reads the stream.
pub trait Codec: Send + Sync {
    fn render(&self, request: &Prepared, model: &ProviderModel)
        -> Result<Body, ProviderError>;
    /// The reply keeps provider data (signatures, encrypted reasoning,
    /// item ids) tagged with the binding that produced it.
    fn read(&self, stream: EventStream, binding: &ProviderBinding) -> Reply;
}

/// Transport: endpoint, headers, sign-in. Copilot = its own transport
/// with the Messages, Responses or Chat Completions codec per model.
pub trait Transport: Send + Sync {
    fn send(&self, body: Body, account: &Account) -> Result<EventStream, ProviderError>;
}
```

- **PRV-1** A provider is an endpoint, a sign-in method and per-model
  entries; an account holds its credentials. The word "route" is not used.
- **PRV-2** The wire format MUST be chosen per model, not per provider.
- **PRV-3** A provider whose models depend on the plan or organization
  (Copilot, OpenRouter) MUST read its model list from the provider.
- **PRV-4** Codecs MUST be shared: a provider on an existing wire format
  reuses its codec.
- **PRV-5** `Support` MUST state what the provider actually supports for each
  model; everything is validated against it.
- **PRV-6** The model catalog MUST map each family to its default harness:
  Claude → `claude-code`, Gpt → `codex`, DeepSeek → `dsh`, Other → `plain`.

## 7. Log records

Config changes and the facts a profile renders are log entries, so replay and
recovery can rebuild exactly what each request ran under.

| Entry | Body | Written when |
|---|---|---|
| `spec:<sha256>` | `AgentSpec` | Once per spec version, the first time it is used |
| `config.created` | `{ spec: sha256, selections }` | An agent starts |
| `config.changed` | `{ selections, by }`, validated as a whole | An operator or host changes a parameter; applies at the next request boundary |
| `config.resolved` | `Resolved` | The resolution differs from the last one: new model, binding, profile version, ... |
| `fact` | `{ workspace \| shell \| date \| permissions \| ... }` | At start, and whenever a fact changes |
| `message` · `call` · `result` · `effect` | Unchanged, provider-neutral | As today |
| `reply` | Today's reply plus `native: { binding, data }` | A model replies; the data replays only under the same binding |

- **LOG-1** Each spec version MUST be stored once by content hash. Each
  conversation MUST record its initial configuration, and each later change
  as a durable event.
- **LOG-2** A proposed configuration MUST be validated as a whole and
  atomically before it is recorded.
- **LOG-3** An accepted change MUST apply at the next request boundary. A
  request or tool call already running MUST finish under the configuration
  it started with.
- **LOG-4** Replay and recovery MUST rebuild every past configuration
  deterministically from the log, keeping the original defaults even after
  the application's definitions change.
- **LOG-5** Message, call, result and effect entries keep their current
  stored shapes.
- **LOG-6** Typed reads and the Python bindings MUST expose every entry in
  this table.

## 8. Composition

A spec and its selections are resolved against the registries, and the tool
set is then put together one capability at a time.

**Inputs**
- `AgentSpec`: defaults, constraints, capabilities, application tool names,
  delegates.
- Selections, from `config.created` and each `config.changed`.
- The model catalog, providers and accounts: what each model is, and who
  serves it and how.
- The harness registry: profiles and their variants.
- Host registries and policy: application tools, hooks, skills, and who may
  change what.

**`resolve()`**
1. **Model:** the selection, otherwise the setting's default. It must meet
   `Requirements`.
2. **Provider binding:** the `ProviderPick` plus an account that serves the
   model give the provider, account and provider model id.
3. **Harness:** the `HarnessPick`. `ModelDefault` means the family's profile;
   the profile then picks a variant for the model.
4. **Validate:** the spec's constraints, the provider's `Support` and host
   policy must all allow it, and the profile's wire needs must be met by
   `Support`.
5. **Record:** write `config.resolved` if anything differs from the last
   resolution.

**Tool set for each request**
- For each granted capability: the profile's native tool if it has one,
  otherwise the system tool.
- Engine tools: completion (from the completion mode), phase completion (in a
  workflow) and delegation (from `delegates`), unless a native tool covers
  them.
- Application tools, by name from the host registry, the same in every
  harness.
- Provider tools, by ability. The bound provider supplies the declaration, or
  validation fails.

- **CMP-0** FCA's discovery agent and the app's coding agent MUST be
  expressible with these same types and compiled by the same step:
  - The discovery agent: `Instructions::Own`, `HarnessPick::Plain`,
    capabilities `{Search, SubAgents}`, application tools
    `["knowledge_search", ...]`.
  - The coding agent: `Instructions::OnHarness`, `ModelSetting::Any`,
    `HarnessPick::ModelDefault`, and all workspace capabilities.

## 9. Compilation: from log to request

Every request MUST be compiled from the log in the steps below. No step
rewrites the log.

0. **Log:** specs, config entries, facts, messages, calls, results, effects,
   replies.
1. **Fold (engine):**
   - the `AgentConfig` in force at this position: the spec plus every change
     up to the last request boundary;
   - the `Facts`, and where each changed;
   - the neutral history: messages, and calls and results under their
     original names, plus replies with their tagged provider data.
2. **Resolve (engine, with the registries):** model, provider binding,
   harness profile and variant, as in section 8. Write `config.resolved` when
   it differs from the last one.
3. **Harness stage (the profile):**
   - Prompt: the profile's `BasePrompt` block plus the agent's instructions,
     or only the agent's own text.
   - Context: `profile.context(facts)`, rendered at each position where facts
     changed.
   - Notices: job endings and tool changes, rendered as the profile's blocks
     (Claude Code's `<task-notification>`).
   - Tools: the composition from section 8, as `Declaration`s rather than wire
     JSON.
   - Output: `Prepared { blocks, history, tools }`, labelled by role.
4. **Provider stage (the codec for the binding's wire format):**
   - Placement by role: Anthropic system blocks and `<system-reminder>` text;
     Responses developer and user messages; Chat Completions system and user
     messages.
   - Replies: provider data is replayed only when the provider, account and
     model all match. Otherwise only visible text is sent, and reasoning is
     dropped.
   - Past calls to tools not offered now are sent under their original names
     with their results (see open question 1).
   - Declarations: free-form becomes a function where unsupported, provider
     types are used where supported, and provider tools take the provider's
     form.
   - Request settings: reasoning effort, cache markers, and context management
     where the profile needs it.
5. **Send and read (transport):** the reply is appended with its provider data
   tagged by the binding. Tool calls run through the handlers in the composed
   tool set, and their results and effects are appended.

- **CMP-1** Reasoning MUST NOT be sent to a model other than the one that
  produced it. Provider data MUST NOT be sent under any binding other than
  the one recorded with it.
- **CMP-2** Compilation MUST be deterministic: the same log and the same
  registries give the same request.

### The same history under three bindings

| | Claude Code · Anthropic | Codex (gpt-5.5) · ChatGPT | Claude Code · OpenRouter |
|---|---|---|---|
| Wire format | Messages | Responses | Chat Completions (OpenRouter dialect) |
| Base prompt | System blocks | First developer message, as Codex 0.179 sends it | System message |
| Environment | `<system-reminder>` user note | Permissions developer message, `<environment_context>` user message | Same block as Anthropic, in a user message |
| Workspace tools | Bash, Read, Write, Edit, Glob, Grep | `exec_command`, `write_stdin`, `apply_patch` (grammar), `view_image` | Bash, Read, Write, Edit, Glob, Grep |
| Own earlier replies | Signed thinking replayed | Encrypted reasoning replayed | OpenRouter reasoning fields replayed |
| Another model's replies | Visible text, plus calls and results under their original names; no reasoning, no provider data | same | same |

## 10. Model switch

Example: a chat on `claude-opus-5-5` through Anthropic switches to `gpt-5.5`
through ChatGPT. A switch changes the configuration and the next compile,
never the history.

1. The operator or app picks gpt-5.5.
2. `AgentConfig::with_model(gpt-5.5)` checks four things: the spec's options
   allow it, an account can reach it, host policy allows it, and the profile's
   wire needs are met.
3. `config.changed` is appended. A request or tool call already running
   finishes under the old resolution.
4. At the next request boundary the engine folds the log and resolves again,
   appending `config.resolved`: Codex rust-v0.179.0, tools variant; ChatGPT,
   the account, gpt-5.5.
5. Harness stage: the Codex prompt; the same facts re-rendered as the
   permissions message and `<environment_context>`; Codex's tools, with
   application tools unchanged; a "tools changed" notice.
6. Provider stage: the Responses codec. Claude's thinking is dropped, its Bash
   and Read calls are sent under their names with their results, and no
   Anthropic data is replayed.
7. The reply is tagged with the ChatGPT binding.
8. Switching back later restores Claude's reasoning setting (`per_model`),
   Claude Code's prompt and tools come back, and Claude's own earlier replies
   replay natively again.

### What carries across a switch

| Item | Same model, provider and account | Different model or provider |
|---|---|---|
| Messages, results, effects | As recorded | As recorded |
| Calls | Native | Under their original names, with their results |
| Reasoning | Native (signed or encrypted) | Dropped |
| Provider data (item ids, signatures) | Replayed | Not sent |
| Prompt, context, tools | The active profile's | Re-rendered by the new profile from the same facts |
| Settings chosen for each model | Kept | Kept, restored on switching back |
| Syzygy's own compaction summaries | Kept | Kept: they are plain text |

- **SW-1** Every switch MUST follow steps 1–8, and the table above is
  normative.

## 11. Permissions, compaction, jobs and consumers

- **PERM-1** `PermissionMode` MUST be one setting with three effects:
  - the approval gate on edits and commands;
  - the active profile's context text for that mode;
  - the sandbox policy of a hosted shell.

  It replaces the Codex profile's `Approvals`.
- **CPT-1** `Compaction::Summary` is the engine's own summary, with a
  threshold that can be a parameter. Provider-side compaction is out of scope
  (G-7).
- **JOB-1** A process that outlives its call MUST be an engine job. Its
  runner MUST take the log's hold on `job:<id>` before recording the start,
  keep it while the process runs, and record how the process ended.
- **JOB-2** A started shell job whose hold anyone can take MUST be finished
  as failed ("lost"). Hosts sweep for these when they start.
- **JOB-3** A hosted shell backend MUST reconcile with its sandbox service
  instead of using the hold. Jobs of other kinds MUST be reconciled by their
  submitter.
- **API-1** Configuration MUST be inspectable and changeable through the Rust
  engine, the Python bindings and consumer interfaces.
- **API-2** In Python, a plain value MUST be accepted as shorthand for a fixed
  setting, and an `AgentSpec` as shorthand for its default configuration
  where appropriate.

## 12. Superseded

These MUST NOT remain once their replacements exist: one current
implementation, no compatibility shims.

| Today | Replaced by |
|---|---|
| Engine `AgentSpec` (`src/runtime/core/engine/src/agents.rs`): role, input, completion, contract, tools, profile, budget, returns_to, call, workflow, message_targets, owner, data | Definition fields → `AgentSpec`; relations and state → `Agent`; `data` → `metadata`; `profile` → `ModelSetting` |
| Workflow `AgentPhase` (`workflows.rs`): input, role, prompt, tools, profile, contract, budget, reuse | `AgentPhase { agent: AgentConfig, assignment, reuse }` |
| `AgentCatalog` and `ModelProfile` (`src/runtime/core/config`): role → provider, model, effort | `ModelSetting` in each spec, provider rows, host preference |
| App `Binding` (`src/app/src/main.rs`): provider, model, workspace, reasoning effort | An `AgentConfig` of the app's coding agent; the workspace becomes a `fact` |
| `syzygy_agent::Harness` enum and `for_model` | `HarnessRegistry` and `ModelFacts.default_harness` |
| The desktop context meter's two-harness flag (`context_usage.rs`) | The resolved profile, read from the registry |
| `PROVIDERS` table (`src/app/src/providers.rs`) | `ProviderSpec` rows over shared codecs and transports |
| `Host::model`, `Host::tools` (`host.rs`) | The engine resolves from the config; the host supplies registries, accounts and policy |
| Context saved as `context:{n}` messages at chat creation | `fact` entries, rendered by the profile at compile time |
| `codex::Approvals { Ask, Never }` | `PermissionMode` |
| `harness::process::Processes` | The local backend of the `Shell` trait |

## 13. Extensibility

- **EXT-1** A new provider on an existing wire format: one `ProviderSpec` row.
- **EXT-2** A new sign-in method: one `AuthKind` variant and one `Transport`.
- **EXT-3** A new harness: one `Profile` implementation and one registry line.
- **EXT-4** A new model: one catalog entry, or one read from the provider's
  model list.
- **EXT-5** A new shell backend: one `Shell` implementation, with no profile
  changes.
- **EXT-6** No code outside the registries branches on provider, model,
  family or harness names. That includes the app, the desktop app and FCA.

## 14. Verification

- **VER-1** Each profile's tool names, schemas, result text and request shape
  MUST be checked against fixtures captured from its pinned first-party
  release on a loopback server.
- **VER-2** Captured fixtures are frozen. New Claude Code fixtures MAY retain
  the system prompt, tool descriptions and schema field descriptions (POL-1).
  FCA's `fca_wording.json` and `fca_session_messages.json` stay frozen.
- **VER-3** Tests MUST NOT use real credentials or contact real providers,
  Azure, Cosmos or production storage.
- **VER-4** Parity SHOULD be measured head to head against the first-party
  harnesses on the same tasks: success rate, tokens, latency and tool calls.
  This is the only place the first-party CLIs are run.

## 15. Open questions

1. **Another model's calls: ordinary calls or evidence text?** OpenCode sends
   them as ordinary calls under their original names. Syzygy's engine shows
   them as evidence when the profile or connection differs (`host.rs`). To be
   decided with evals.
2. **Codex code mode.** Codex 0.179's model list marks gpt-5.6 and gpt-6.x as
   code-mode only, so those models need a code-mode variant of the Codex
   profile (HAR-2).
3. **Copilot.** GitHub's terms for third-party clients must be checked before
   building (POL-5). Copilot's per-model wire format comes from its model list
   (PRV-3).
4. **Models with no known family.** Proposal: the plain profile, with system
   tools only (PRO-4).
5. **Provider tools across providers.** They are named by ability in the
   spec, and a provider that lacks one fails validation rather than dropping
   it (TOOL-4).
