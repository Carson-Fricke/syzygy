# Syzygy ownership

This is the architectural contract for Syzygy. Each heading names a responsibility. Its scope lists repository-relative folders or files. The most specific path refines its parent and inherits its exclusions. Repeated paths at the same specificity are ambiguous. A folder owns its tests and documentation unless a narrower rule applies. New production regions need an owner before they ship.

A **Uses** line lists the permitted direct production dependencies on other workspace crate owners for the manifest at that scope. A trailing question mark requires an optional dependency. Brackets restrict explicitly requested features. Internal test dependencies are checked during review.

Dependencies describe permitted use of another owner's public contracts. Calling a contract never transfers the decision. Composition, test fixtures and documentation may name implementations without owning their policy. Treat an unmapped decision or a conflict as a review finding. Compare any proposed transfer with the original contract and the requested change.

## Application
Scope: `src/app/`

Uses: `Runtime facade`, `Product defaults`, `Coding agents and skills`, `Harness`, `Shared tools`, `Local application data`

Owns the product, settings, installed capabilities, provider and account selection, operator policy, UI, host services and lifecycle. May assemble reusable definitions, adapters and runtime APIs. Excludes protocol codecs, shared operations and the engine's state machine.

### Product defaults
Scope: `src/app/definitions/`

Uses: `Runtime facade[workspace,evals]`, `Coding agents and skills`, `Harness`, `Shared tools`

Owns the app's agents, defaults, grants, builtin skills, concrete workflows, review criteria and delivery gates. The software factory owns its phase assignments and decides whether evidence is sufficient. Uses the runtime's declarative graph and extension hooks. No factory-specific decisions in the engine or viewer.

### Chat host
Scope: `src/app/src/chats.rs`, `src/app/src/chats/`, `src/app/src/sessions.rs`

Owns binding saved settings to a host, opening transports, approvals, driving ready work and keeping desktop command sessions available across app restarts. Uses engine state and shared tools. The host waits for scheduled retries and starts eligible work. It must not classify provider errors, compute retry policy or implement process I/O twice.

### Catalog and accounts
Scope: `src/app/src/catalog.rs`, `src/app/src/catalog/`, `src/app/src/providers.rs`, `src/app/src/providers/`, `src/app/src/settings.rs`

Owns installation, defaults, saved overrides, model discovery caches and which credentials or provider to select. Uses adapter descriptions and harness registration. Protocol authentication and model limits belong to adapters.

### Presentation
Scope: `src/app/src/desktop/`, `src/app/src/terminal.rs`, `src/app/browser/`, `src/app/assets/`

Owns rendering, interaction, native browser hosting, tabs and inspection. Uses host commands, runtime projections and harness presentation data. No reconstruction of workflow edges from prose, independent workflow execution or hard-coded factory topology.

## Reusable definitions
Scope: `src/definitions/`

Owns portable concrete choices reusable by multiple applications. May use runtime contracts and shared operations. Never imports the app or assumes its installed accounts. Vendored sources under `third_party/` stay with the consuming definition.

### Coding agents and skills
Scope: `src/definitions/agents/`, `src/definitions/skills/`

Uses: `Runtime facade[workspace,evals]`

Owns reusable agent specifications, role capabilities and skill content. The coding agent library publishes role and skill catalogs to the harness. Only this owner reads their bundled source documents. Product defaults and operator-specific grants belong to the application.

### Harness
Scope: `src/definitions/harness/`

Uses: `Runtime facade[workspace,evals]`, `Shared tools`, `Coding agents and skills`, `Model conventions`

Owns model-facing behavior, prompts, tool names, descriptions, offered schemas, working preferences, delegation conventions and presentation of structured results. This includes recovery instructions, tool captions, profile argument names and safe assignment previews. The harness consumes declared role capabilities and cannot infer privileges from role names. Uses runtime contracts, shared tools and workspace discovery. No filesystem, search or shell implementation, authorization bypass, provider transport or provider schema workaround.

#### Shared profiles
Scope: `src/definitions/harness/profiles.rs`, `src/definitions/harness/profiles/`, `src/definitions/harness/catalog.rs`

Owns profile selection, common context, registration and translation of capabilities into an offered tool surface. Each profile controls its native instruction envelope. Read repository guidance through the common workspace reader.

#### Model conventions
Scope: `src/definitions/harness/codex/`, `src/definitions/harness/code_mode/`, `src/definitions/harness/code_mode.rs`, `src/definitions/harness/claude_code/`, `src/definitions/harness/dsh/`, `src/definitions/harness/plain/`

Uses: `Conversation engine`

Owns each profile's argument conventions, prompt assets, context layout and tool-facing formats. Code mode owns script evaluation and per-conversation values. Share operation implementations across profiles. A profile must work independently of endpoint selection. Profiles request presentation features explicitly and choose the conventions for delegated messages and transcript exports. Adapters encode supported features.

### Shared tools
Scope: `src/definitions/tools/`

Uses: `Runtime facade[workspace,evals]`, `Provider HTTP`

Owns actual reads, edits, search, shell and PTY operations, web and browser operations, MCP integration, structured results, effect classification and local permission checks. Browser tools validate and authorize typed operations. Presentation implements the browser port with native tabs and CEF. Uses runtime ports and reusable transport utilities. Excludes model-specific prose and provider-specific schemas. Report effects accurately so the runtime can enforce policy.

## Runtime
Scope: `src/runtime/core/`

Owns portable execution semantics. May use neutral contracts, storage ports and provider-neutral projection algorithms. No app or definitions dependencies, vendor-specific wire policy or provider-specific defaults. The facade in `src/lib.rs` may re-export optional concrete adapters for host composition. This does not authorize the engine to depend on those implementations.

### Runtime facade
Scope: `src/runtime/core/Cargo.toml`, `src/runtime/core/src/lib.rs`

Uses: `Provider adapters?`, `PostgreSQL adapter?`, `File adapter?`, `Replay and schema projection`, `Contracts`, `Conversation engine`, `Storage and workspace`, `Execution policies`, `Evaluation?`

Exposes public runtime crates and feature-gated adapters. Composition only. No vendor-specific decisions or implementation.

### Contracts
Scope: `src/runtime/core/contracts/`

Owns canonical records, model and tool types, capability descriptions, neutral schema semantics, validation and transport interfaces. Defines wire contract identity and revision, codec interfaces, assignment encodings and binding checks. A shared wire contract grants no permission to replay another account’s data. A tool’s required permissions and its operation are independent. Local dispatch validates the original argument contract. Excludes vendor-specific compatibility and serialization decisions.

### Conversation engine
Scope: `src/runtime/core/engine/`

Uses: `Contracts`, `Storage and workspace`, `Execution policies`, `Replay and schema projection`

Owns admission, conversation lifecycle, authorization enforcement, context assembly, durable tool calls, recovery, compaction, branches, job state and recording outcomes. Uses contracts, storage, generic execution policies and neutral replay correlation. Consumes typed provider failures. Never switches on vendor error strings.

#### Configuration
Scope: `src/runtime/core/engine/src/configuration/`

Owns canonical grant validation, registered capability resolution, immutable request settings and configuration history. Resolves a pinned or automatic wire contract against the available model rows and records it in the request snapshot. Uses facts, host registries and supplied profile behavior. Does not pick the user's account or invent a provider limit.

#### Delegation and workflow execution
Scope: `src/runtime/core/engine/src/agents/`, `src/runtime/core/engine/src/workflows/`

Owns lifecycle and budget enforcement, durable attempts, joins, feeds, subscriptions and graph projections. Uses generic graph and tree algorithms. Host extensions own domain decisions. New workflows must need no changes to the driver or viewer.

### Execution policies
Scope: `src/runtime/core/scheduling/`, `src/runtime/core/sessions/`, `src/runtime/core/tools/`, `src/runtime/core/subagents/`, `src/runtime/core/workflows/`

Uses: `Contracts`

Scheduling orders work and owns local calendar and cron matching. Sessions own retry and dispatch policy. Tools own canonical validation and authorized dispatch. Subagents own tree algorithms. Workflows own topology validation and deterministic activation replay. These components depend on neutral inputs. The engine coordinates their results and commits effects.

#### Reading policies
Scope: `src/runtime/core/tools/src/reading.rs`

Owns paging and conservative media token estimates for unmeasured inputs. Hosts can supply text estimates for context budgeting.

### Storage and workspace
Scope: `src/runtime/core/storage/`, `src/runtime/core/src/workspace.rs`, `src/runtime/core/src/workspace/`

Storage owns transactional ports, log semantics, the guarantees every store keeps with their conformance checks, and in-memory implementations. A store owns its locks, because it decides a hold and the append it guards together. Nothing layers locks above a store. Workspace owns path containment, project document discovery, bounds and skill readers. Excludes SQL, prompt wording and project-specific architecture rules.

### Evaluation
Scope: `src/runtime/core/evals/`

Uses: `Conversation engine`, `Storage and workspace`

Owns generic trial execution and comparison, including admission, execution, grading, partial evidence recovery and cleanup. Hosts supply cases, credentials and grading criteria.

## Provider adapters
Scope: `src/runtime/adapters/openai-responses/`, `src/runtime/adapters/anthropic-messages/`, `src/runtime/adapters/openrouter/`, `src/runtime/adapters/copilot/`

Uses: `Wire codecs`, `Contracts`, `Storage and workspace`, `Replay and schema projection`, `Provider HTTP`, `Local application data`

Each adapter advertises the wire contracts it supports and composes its codec with authentication, transport, streaming, limits, model discovery and conversion of vendor errors into canonical failures. The provider performs uploads and sends continuation requests. The codec owns their wire representation. May use contracts and shared provider utilities. Excludes harness design, operator account selection and conversation retry scheduling.

For example, the OpenAI adapter maps `server_is_overloaded` to a transient error. The engine and session policy schedule recovery. The application displays progress.

## Wire codecs
Scope: `src/runtime/codecs/`

Uses: `Contracts`, `Replay and schema projection`

Own versioned protocol formats, request compilation, response decoding, schema compatibility, structured assignment classification and native replay representation. Each format is reusable across providers. Adapters supply the selected contract, replay scope, model defaults and prepared media, bind the codec interface and drive the stream. Codecs cannot depend on provider adapters, select accounts, discover models, perform uploads or send requests. Replay requires the original provider, account, model and compatible contract revision.

## Shared provider utilities
Scope: `src/runtime/adapters/shared/`

Owns shared schema projections, HTTP plumbing, SSE decoding, serialization helpers, replay correlation and reusable projection mechanics including interrupted message text and hosted completion normalization. Contracts identify subschema positions for both dispatch and projection. Uses neutral contracts. Concrete adapters select vendor-specific options. Never reach into the app, a harness or the conversation engine.

### Provider HTTP
Scope: `src/runtime/adapters/shared/http/`

Uses: `Contracts`

Owns reusable HTTP delivery and connection management.

### Replay and schema projection
Scope: `src/runtime/adapters/shared/projection/`

Uses: `Contracts`

Owns provider-neutral replay correlation and projection helpers. The engine may use the neutral transcript interfaces only.

### Local application data
Scope: `src/runtime/adapters/shared/local/`

Owns discovery of the shared local home, private directory creation and platform protection of local bytes. The host and individual adapters own their file names, contents and lifecycle. No provider, account or agent selection.

## PostgreSQL adapter
Scope: `src/runtime/adapters/postgres/`

Uses: `Storage and workspace`

Owns database schema, SQL, transactional implementation, locks, file persistence and notifications behind storage ports. Excludes provider rules, conversation semantics and workflow routing.

## File adapter
Scope: `src/runtime/adapters/files/`

Uses: `Storage and workspace`, `Local application data`

Owns the format of conversation files, attachments and their index, with file locks, crash recovery and change detection behind storage ports. The host chooses the folders. Excludes provider rules, conversation semantics and workflow routing.

## Language bindings
Scope: `src/bindings/`

Uses: `Runtime facade`, `Model conventions`, `Replay and schema projection`

Owns language-specific value conversion, exposed API and callbacks. Composes public runtime and adapter interfaces. Reuse core validation and the codecs exposed by the runtime facade's adapters. No independent execution or retry policy.

## Repository maintenance
Scope: `scripts/`, `.github/`, `docs/`, `Cargo.toml`, `Cargo.lock`, `rust-toolchain.toml`, `README.md`, `AGENTS.md`, `ONTOLOGY.md`, `.gitignore`, `.gitattributes`

Owns build, installation, verification, documentation and this contract. Reference the canonical definitions when describing policy. Installation scripts may assemble artifacts and run checks but must not become alternate implementations of application behavior.
