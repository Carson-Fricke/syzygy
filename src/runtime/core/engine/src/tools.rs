//! Tools a conversation may call, and running one call.
//!
//! A host builds a [`ToolSet`] per conversation: each tool's name,
//! description, argument schema, what it does, and its handler. A call's
//! arguments are recovered from fenced or embedded JSON when the model
//! wrapped them, checked against the schema, and only then handed to the
//! handler with trusted context. A tool that answers later returns a
//! [`Pending`] handle; the conversation waits for the result, which the host
//! delivers with `Engine::answer`.
//!
//! A tool reports what it returned, as text and further parts such as
//! images and structured data, and what it did, as normalized
//! [`ToolEffect`]s: a file change with its diff, a command with its exit
//! code and output, a plan update. The log keeps each effect beside the
//! call, the same whichever provider's model made it.
//!
//! Engine control tools (spawning agents, launching workflows, completing,
//! asking the operator, compacting) are [`Tool`]s too. They use the engine
//! handle in the context, end the turn with a terminal outcome, and land
//! their writes atomically with the call's result as [`Append`]s. The host
//! registers them under names it chooses.

use std::{collections::BTreeSet, convert::Infallible, fmt, sync::Arc};

use serde_json::{Map, Value, json};
use syzygy_runtime_contracts::{
    model::{FunctionTool, Part, Tool as Advertised, ToolEffect, ToolNamespace, valid_tool_name},
    session::ToolRequest,
};
use syzygy_runtime_storage::NewEntry;
use syzygy_tool_dispatch::{
    ArgumentSchema, Catalog, Certainty, Dispatched, Operation, Refusal, Registered, Settlement,
    first_document,
};

use crate::{Engine, Error, Kind, canonical_json, entries::PARTS};

mod execution;
pub(crate) use execution::{Execution, arguments, execute, operation_name, receipt};

/// A tool's handler. It runs only for arguments that fit the tool's schema.
/// An error means the handler failed instead of reporting a failure, so its
/// effects are unknown unless the tool only reads. An error that stops the
/// turn ([`ToolError::stop`]) records nothing at all.
pub trait Tool: Send + Sync {
    /// Bind agent-specific parameters before validation and advertisement.
    fn specialize(
        &self,
        _declaration: &mut crate::configuration::Declaration,
        _agent: &crate::configuration::AgentConfig,
    ) {
    }
    /// Opt in only for independent, nonterminal calls that can safely
    /// overlap other opted-in calls. This never grants execution permission.
    fn independent(&self, _arguments: &Map<String, Value>) -> bool {
        false
    }

    fn call(
        &self,
        context: &ToolContext,
        arguments: &Map<String, Value>,
    ) -> Result<ToolOutcome, ToolError>;
}

impl<F> Tool for F
where
    F: Fn(&ToolContext, &Map<String, Value>) -> Result<ToolOutcome, ToolError> + Send + Sync,
{
    fn call(
        &self,
        context: &ToolContext,
        arguments: &Map<String, Value>,
    ) -> Result<ToolOutcome, ToolError> {
        self(context, arguments)
    }
}

/// A handler that failed instead of reporting a failure.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ToolError {
    pub message: String,
    /// The turn cannot go on, as when the host itself is stopping: the
    /// call stays claimed with no result, as if its worker had stopped, and
    /// the turn fails with `message`. The next turn seals the call as
    /// interrupted.
    pub stop: bool,
}

impl ToolError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            stop: false,
        }
    }

    /// An error that stops the turn at this call.
    pub fn stop(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            stop: true,
        }
    }
}

impl fmt::Display for ToolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ToolError {}

impl From<String> for ToolError {
    fn from(message: String) -> Self {
        Self::new(message)
    }
}

impl From<&str> for ToolError {
    fn from(message: &str) -> Self {
        Self::new(message)
    }
}

/// How a tool is offered to the model.
#[derive(Clone, Debug, PartialEq)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    /// A JSON Schema 2020-12 object schema for the arguments.
    pub parameters: Value,
    pub operation: Operation,
    /// Ask the provider to hold the model to the schema exactly. Strict
    /// schemas list every property as required and allow no others.
    pub strict: bool,
}

struct Handler {
    definition: Advertised,
    tool: Arc<dyn Tool>,
}

pub use syzygy_runtime_contracts::model::freeform_schema;

/// The tools one conversation may call, grouped by host or profile,
/// or at the top level, where each tool goes by its own name.
pub struct ToolSet {
    namespace: String,
    description: String,
    groups: std::collections::BTreeMap<String, (&'static str, &'static str)>,
    catalog: Catalog<Registered<Handler>>,
    /// The name the engine's compact tool goes by, when offered.
    compact: Option<String>,
}

impl ToolSet {
    pub fn new(namespace: impl Into<String>, description: impl Into<String>) -> Self {
        Self::with_policy(namespace, description, None)
    }

    /// Tools offered by their own names, as a provider's native tools are.
    pub fn top_level() -> Self {
        Self::new("", "")
    }

    /// A set that offers and runs only the `allowed` tools.
    pub fn with_policy(
        namespace: impl Into<String>,
        description: impl Into<String>,
        allowed: Option<BTreeSet<String>>,
    ) -> Self {
        Self {
            namespace: namespace.into(),
            description: description.into(),
            groups: Default::default(),
            catalog: Catalog::new(allowed),
            compact: None,
        }
    }

    /// Offer the engine's compact tool under the host's name and
    /// description. A call asks for a context checkpoint before the next
    /// model request; its optional `focus` reaches the summary request as
    /// data, never as instructions.
    pub fn add_compact(
        &mut self,
        name: impl Into<String>,
        description: impl Into<String>,
    ) -> Result<(), Error> {
        let name = name.into();
        let spec = ToolSpec {
            name: name.clone(),
            description: description.into(),
            parameters: json!({
                "type": "object",
                "properties": {"focus": {"type": "string"}},
                "additionalProperties": false,
            }),
            operation: Operation::Write,
            strict: false,
        };
        self.add(spec, crate::compaction::request)?;
        self.compact = Some(name);
        Ok(())
    }

    /// The compact tool's name, when the model is offered it.
    pub(crate) fn compact_tool(&self) -> Option<&str> {
        self.compact
            .as_deref()
            .filter(|name| self.catalog.permits(name))
    }

    pub fn add(&mut self, spec: ToolSpec, tool: impl Tool + 'static) -> Result<(), Error> {
        let definition = Advertised::Function(FunctionTool {
            name: spec.name.clone(),
            description: spec.description,
            parameters: spec.parameters.clone(),
            strict: spec.strict,
        });
        self.register(
            &spec.name,
            &spec.parameters,
            spec.operation,
            definition,
            tool,
        )
    }

    /// Add a free-form tool: the model writes its input as plain text, held
    /// to `format` (such as a grammar) where the provider supports it. The
    /// handler reads the text as the argument `input`. A provider without
    /// free-form tools refuses the request, so a host offers such a model a
    /// function tool instead.
    pub fn add_freeform(
        &mut self,
        name: impl Into<String>,
        description: impl Into<String>,
        format: Option<Value>,
        operation: Operation,
        tool: impl Tool + 'static,
    ) -> Result<(), Error> {
        let name = name.into();
        let definition = Advertised::Custom {
            name: name.clone(),
            description: description.into(),
            format,
        };
        self.register(&name, &freeform_schema(), operation, definition, tool)
    }

    fn register(
        &mut self,
        name: &str,
        parameters: &Value,
        operation: Operation,
        definition: Advertised,
        tool: impl Tool + 'static,
    ) -> Result<(), Error> {
        if !valid_tool_name(name) {
            return Err(Error::Invalid(format!("invalid tool name {name:?}")));
        }
        let schema = ArgumentSchema::cached(parameters)
            .map_err(|error| Error::Invalid(error.to_string()))?;
        let handler = Handler {
            definition,
            tool: Arc::new(tool),
        };
        let registered = Registered {
            schema,
            operation,
            handler,
        };
        if self.catalog.insert(name.to_owned(), registered) {
            Ok(())
        } else {
            Err(Error::Invalid(format!("duplicate tool {name:?}")))
        }
    }

    fn freeform(&self, name: &str) -> bool {
        self.catalog
            .get(name)
            .is_some_and(|tool| matches!(tool.handler.definition, Advertised::Custom { .. }))
    }

    /// A scheduling hint. Dispatch still validates the schema and checks grants.
    pub fn independent(&self, name: &str, arguments: &Map<String, Value>) -> bool {
        self.catalog
            .authorized(name, || true)
            .is_ok_and(|entry| entry.handler.tool.independent(arguments))
    }

    /// Run a nested call under the outer request's grants and a distinct effect key.
    pub fn nested(
        &self,
        parent: &ToolContext,
        index: u32,
        name: &str,
        value: Value,
    ) -> Result<ToolOutcome, ToolError> {
        let mut ctx = parent.clone();
        ctx.tool = name.into();
        ctx.assignment = Some(syzygy_runtime_contracts::model::Assignment::Plaintext);
        ctx.idempotency_key = format!("{}:{index}", parent.idempotency_key);
        let value = if self.freeform(name) && value.is_string() {
            json!({"input":value})
        } else {
            value
        };
        let args = value.as_object().ok_or("expected a JSON object")?;
        match self
            .catalog
            .dispatch(name, &value, || true, |entry| entry.tool.call(&ctx, args))
        {
            Dispatched::Finished(outcome) => Ok(outcome),
            Dispatched::Refused(reason) => {
                Err(ToolError::new(format!("tool {name} refused: {reason:?}")))
            }
            Dispatched::Failed { error, .. } => Err(error),
        }
    }

    pub(crate) fn identity(&self) -> (String, String) {
        (self.namespace.clone(), self.description.clone())
    }
    pub(crate) fn empty_catalog(&self) -> Self {
        let mut set = Self::new(&self.namespace, &self.description);
        set.compact.clone_from(&self.compact);
        set
    }

    /// Project executable declarations without losing handler identity.
    pub fn registered(&self) -> impl Iterator<Item = crate::configuration::RegisteredTool> + '_ {
        use crate::configuration::{Declaration, RegisteredTool};
        self.catalog.advertised().map(|entry| RegisteredTool {
            declaration: match &entry.handler.definition {
                Advertised::Function(f) => Declaration::Function {
                    name: f.name.clone(),
                    description: f.description.clone(),
                    schema: f.parameters.clone(),
                    strict: f.strict,
                },
                Advertised::Custom {
                    name,
                    description,
                    format,
                } => Declaration::Freeform {
                    name: name.clone(),
                    description: description.clone(),
                    grammar: format.clone(),
                },
            },
            operation: entry.operation,
            handler: entry.handler.tool.clone(),
        })
    }

    pub(crate) fn group(&mut self, name: &str, group: (&'static str, &'static str)) {
        self.groups.insert(name.to_owned(), group);
    }

    /// The tools the model is offered: those the policy permits.
    pub fn advertised(&self) -> Vec<ToolNamespace> {
        let mut groups = Vec::<ToolNamespace>::new();
        for entry in self.catalog.advertised() {
            let def = &entry.handler.definition;
            let name = match def {
                Advertised::Function(f) => &f.name,
                Advertised::Custom { name, .. } => name,
            };
            let (group, description) = self
                .groups
                .get(name)
                .copied()
                .unwrap_or((self.namespace.as_str(), self.description.as_str()));
            if let Some(existing) = groups.iter_mut().find(|g| g.name == group) {
                existing.tools.push(def.clone());
            } else {
                groups.push(ToolNamespace {
                    name: group.into(),
                    description: description.into(),
                    tools: vec![def.clone()],
                });
            }
        }
        groups
    }
}

/// Trusted facts about a call, from the engine rather than the model.
#[derive(Clone)]
pub struct ToolContext {
    pub assignment: Option<syzygy_runtime_contracts::model::Assignment>,
    /// The engine running the call, for tools that act on conversations.
    pub engine: Engine,
    pub workspace: String,
    /// The root conversation this one descends from, or itself.
    pub chat: String,
    pub conversation: String,
    pub kind: Kind,
    /// This conversation when it is an agent.
    pub agent: Option<String>,
    /// The nearest workflow run this conversation belongs to.
    pub workflow: Option<String>,
    /// The `actor` the conversation's first entry names.
    pub actor: Option<String>,
    /// The model request that asked for the call.
    pub invocation: String,
    /// The outgoing message that holds the request.
    pub request_message: String,
    pub call_id: String,
    pub tool: String,
    /// Unique to this call across the workspace. A tool that submits work
    /// elsewhere passes it on, so a repeated submission joins the first.
    pub idempotency_key: String,
}

impl ToolContext {
    /// Retain the target of an external mutation before it starts. Recovery
    /// reports this hint with the interrupted receipt, never reruns the call.
    pub fn record_intent(&self, description: &str) -> Result<(), Error> {
        let entry = NewEntry::new(
            crate::ids::intent(&self.call_id),
            "tool.intent",
            json!(description),
        );
        self.engine.log().append(
            &self.workspace,
            &[syzygy_runtime_storage::Write {
                conversation: &self.conversation,
                after: None,
                entries: &[entry],
            }],
        )?;
        Ok(())
    }

    /// Publish nonblocking progress through the current host's output stream.
    pub fn notify(&self, text: String) -> Result<(), ToolError> {
        let conversation = self
            .engine
            .conversation(&self.conversation)
            .map_err(|e| e.to_string())?;
        self.engine.host().output(
            &conversation,
            &self.invocation,
            &syzygy_runtime_contracts::OutputDelta {
                channel: syzygy_runtime_contracts::OutputChannel::Text,
                text,
            },
        );
        Ok(())
    }
}

impl fmt::Debug for ToolContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ToolContext")
            .field("workspace", &self.workspace)
            .field("conversation", &self.conversation)
            .field("call_id", &self.call_id)
            .field("tool", &self.tool)
            .finish_non_exhaustive()
    }
}

/// What a tool reports.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ToolOutcome {
    pub ok: bool,
    /// What the model reads. Text longer than 512 characters moves into the
    /// result's `text`, and the message says `<tool> result`. A failure's
    /// message reaches the model in the result's failure either way.
    pub text: String,
    /// What the model reads after the text, such as an image or structured
    /// data. The result keeps them as its `parts`.
    pub parts: Vec<Part>,
    /// Structured data, such as typed datums, kept with the result.
    pub result: Map<String, Value>,
    /// Why it failed, when `ok` is false.
    pub failure: Option<ToolFailure>,
    /// The call ends the turn: later calls in the batch are skipped and the
    /// result does not wake the conversation.
    pub terminal: bool,
    /// The real result arrives later, answering this handle.
    pub pending: Option<Pending>,
    /// What the call did, normalized, such as a file it changed or a
    /// command it ran. Each lands with the result as an `effect` entry
    /// beside the call; the model never reads them.
    pub effects: Vec<ToolEffect>,
    /// Entries for other conversations that land atomically with the
    /// call's result, such as a spawned child's creation.
    pub appends: Vec<Append>,
}

impl ToolOutcome {
    pub fn ok(text: impl Into<String>) -> Self {
        Self {
            ok: true,
            text: text.into(),
            ..Self::default()
        }
    }

    pub fn failed(failure: ToolFailure) -> Self {
        Self {
            text: failure.message.clone(),
            failure: Some(failure),
            ..Self::default()
        }
    }

    /// Accepted work whose result arrives later: `text` is the receipt the
    /// model reads now, such as the job's handle.
    pub fn pending(text: impl Into<String>, pending: Pending) -> Self {
        Self {
            pending: Some(pending),
            ..Self::ok(text)
        }
    }

    pub fn with_result(mut self, result: Map<String, Value>) -> Self {
        self.result = result;
        self
    }

    pub fn terminal(mut self) -> Self {
        self.terminal = true;
        self
    }

    /// Add a part the model reads after the text.
    pub fn with_part(mut self, part: Part) -> Self {
        self.parts.push(part);
        self
    }

    /// Record something the call did.
    pub fn with_effect(mut self, effect: ToolEffect) -> Self {
        self.effects.push(effect);
        self
    }

    /// Land entries in another conversation with the call's result.
    pub fn with_append(mut self, append: Append) -> Self {
        self.appends.push(append);
        self
    }
}

/// A failure the tool observed and reports.
#[derive(Clone, Debug, PartialEq)]
pub struct ToolFailure {
    pub kind: String,
    pub message: String,
    /// What the tool knows about its effects. Unset means it observed the
    /// failure; a read never leaves its effects unknown.
    pub certainty: Option<Certainty>,
    pub detail: Map<String, Value>,
}

impl ToolFailure {
    pub fn new(kind: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            kind: kind.into(),
            message: message.into(),
            certainty: None,
            detail: Map::new(),
        }
    }
}

/// An asynchronous return: the handle its result will answer, and what
/// kind of work it is, such as a job, a child or a workflow.
#[derive(Clone, Debug, PartialEq)]
pub struct Pending {
    pub handle: String,
    pub kind: String,
    pub detail: Value,
}

impl Pending {
    pub fn new(handle: impl Into<String>, kind: impl Into<String>) -> Self {
        Self {
            handle: handle.into(),
            kind: kind.into(),
            detail: Value::Null,
        }
    }
}

/// Entries for a conversation that land in the same append as something
/// else, such as a child conversation's creation with the call that spawned
/// it.
#[derive(Clone, Debug, PartialEq)]
pub struct Append {
    pub conversation: String,
    pub entries: Vec<NewEntry>,
}
