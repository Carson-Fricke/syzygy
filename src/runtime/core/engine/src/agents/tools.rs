//! The tools an agent controls other agents with: spawn, complete, ask the
//! operator and message.

use std::sync::Arc;

use serde_json::{Map, Value, json};
use syzygy_runtime_storage::NewEntry;

use super::{
    AgentMessage, Binding, InputKind, Lifecycle, covered_by, derived, end_status, lifecycle_of,
    prepare_delegate, prepare_spawn, return_append, send_message,
};
use crate::{
    Agent, Append, Certainty, Conversation, Delivery, Denial, Error, Kind, Pending, Tool,
    ToolContext, ToolError, ToolFailure, ToolOutcome,
    entries::{self, kinds::PHASE, sources},
    read::Awaiting,
    state,
};

const SPAWNED: &str = "Sub-agent spawned; it runs asynchronously.";
const PAUSED: &str = "Operator input requested; this turn is paused.";
pub(crate) const COMPLETED: &str = "Completion recorded; the result was delivered to the caller.";
const PENDING_RETURNS: &str = "Asynchronous job or child results are pending. End your response to wait; their completion resumes this conversation automatically. Request operator input after those results arrive if a human decision is still required. No operator pause was created.";
const KIND: &str = "kind must be 'conversation' or 'one_shot'";
const TOOLS: &str = "allowed_tools must be a list of non-empty tool names";

fn text_argument(arguments: &Map<String, Value>, name: &str) -> Option<String> {
    let text = arguments.get(name)?.as_str()?.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

/// A child's first message, which starts its first turn.
fn assignment(task: &str) -> Result<Delivery, ToolError> {
    Delivery::assignment(task).map_err(tool_error)
}

/// A helper of a phase agent serves the same attempt, though it does not
/// complete the phase.
fn helper_binding(caller: &Conversation) -> Option<Binding> {
    let binding = Agent::assignment(caller)?.workflow?;
    Some(Binding {
        executor: false,
        ..binding
    })
}

/// Record ownership in the same append as the child and wait handle.
fn membership(
    outcome: ToolOutcome,
    caller: &Conversation,
    id: &str,
    role: &str,
    term: u64,
) -> ToolOutcome {
    if let Some(member) = member_append(caller, id, role, term) {
        outcome.with_append(member)
    } else {
        outcome
    }
}

pub(super) fn member_append(
    caller: &Conversation,
    id: &str,
    role: &str,
    term: u64,
) -> Option<Append> {
    let b = helper_binding(caller)?;
    let child = crate::AgentRefView {
        id: id.to_owned(),
        role: role.to_owned(),
        owner: Some(caller.id.clone()),
        phase: b.phase,
        attempt_id: b.attempt_id,
        term,
    };
    Some(Append {
        conversation: b.run,
        entries: vec![
            crate::workflows::graph::Record::Member(child).entry(&format!("member:{id}:{term}")),
        ],
    })
}

/// A request refused before anything ran.
pub(crate) fn rejected(message: impl Into<String>) -> ToolOutcome {
    let mut failure = ToolFailure::new("tool", message);
    failure.certainty = Some(Certainty::NotStarted);
    ToolOutcome::failed(failure)
}

pub(crate) fn denied(denial: Denial) -> ToolOutcome {
    let mut failure = ToolFailure::new("denied", denial.message);
    failure.certainty = Some(Certainty::NotStarted);
    failure.detail.insert("code".into(), denial.code.into());
    ToolOutcome::failed(failure)
}

pub(crate) fn tool_error(error: Error) -> ToolError {
    ToolError::new(error.to_string())
}

/// A non-empty JSON object completion, the argument every completion tool
/// takes.
pub(crate) fn completion_argument(arguments: &Map<String, Value>) -> Option<&Value> {
    arguments.get("completion").filter(|completion| {
        completion
            .as_object()
            .is_some_and(|fields| !fields.is_empty())
    })
}

/// The arguments of a completion tool: `{"completion": <contract>}`.
pub(crate) fn completion_parameters(contract: Option<&Value>) -> Value {
    let contract = contract
        .filter(|contract| !contract.is_null())
        .cloned()
        .unwrap_or_else(|| json!({"type": "object"}));
    json!({
        "type": "object",
        "properties": {"completion": contract},
        "required": ["completion"],
    })
}

/// Spawns a child agent under the calling conversation and answers at once
/// with its handle; the child's result arrives later. Arguments: `role`,
/// `task` (its assignment), and optionally `kind` (`conversation` or
/// `one_shot`), `allowed_tools` and `delegated_budget`. The host's spawn
/// policy and the engine's limits apply; a refusal is a `denied` failure.
pub struct SpawnTool;

impl SpawnTool {
    /// The argument schema the host advertises for this tool.
    pub fn parameters() -> Value {
        json!({
            "type": "object",
            "properties": {
                "role": {"type": "string"},
                "kind": {"type": "string", "enum": ["conversation", "one_shot"]},
                "task": {"type": "string"},
                "allowed_tools": {"type": "array", "items": {"type": "string"}},
                "delegated_budget": {"type": "integer"},
            },
            "required": ["role", "task"],
        })
    }
}

impl Tool for SpawnTool {
    fn call(
        &self,
        context: &ToolContext,
        arguments: &Map<String, Value>,
    ) -> Result<ToolOutcome, ToolError> {
        let Some(role) = text_argument(arguments, "role") else {
            return Ok(rejected("role must be non-empty text"));
        };
        let Some(task) = text_argument(arguments, "task") else {
            return Ok(rejected("task must be non-empty text"));
        };
        let input = match arguments.get("kind") {
            None | Some(Value::Null) => InputKind::Conversation,
            Some(kind) => match kind.as_str().and_then(InputKind::from_name) {
                Some(kind) => kind,
                None => return Ok(rejected(KIND)),
            },
        };
        let tools = match arguments.get("allowed_tools") {
            None | Some(Value::Null) => None,
            Some(Value::Array(items)) => {
                let names: Option<Vec<String>> = items
                    .iter()
                    .map(|item| {
                        let name = item.as_str()?.trim();
                        (!name.is_empty()).then(|| name.to_owned())
                    })
                    .collect();
                match names {
                    Some(names) if names.is_empty() => None,
                    Some(names) => Some(names),
                    None => return Ok(rejected(TOOLS)),
                }
            }
            Some(_) => return Ok(rejected(TOOLS)),
        };
        let budget = match arguments.get("delegated_budget") {
            None | Some(Value::Null) => 0,
            Some(value) => match value.as_u64() {
                Some(budget) => budget,
                None => {
                    return Ok(rejected("delegated_budget must be a non-negative integer"));
                }
            },
        };
        let engine = &context.engine;
        let caller = engine
            .conversation(&context.conversation)
            .map_err(tool_error)?;
        let mut definition = Agent::task(role, input);
        definition.delegation_budget = budget.into();
        let mut config = Arc::new(definition).default_config();
        if let Some(tools) = tools {
            config = config
                .with_tools(crate::configuration::ToolSelection::new(tools))
                .map_err(|err| err.to_string())?;
        }
        let mut spec = Agent::bind(config);
        spec.call = Some(context.call_id.clone());
        spec.workflow = helper_binding(&caller);
        let assignment = assignment(&task)?;
        let id = derived("agent", &caller.id, &context.call_id);
        let child = match prepare_spawn(engine, &caller, id, spec, &[&assignment], true)
            .map_err(tool_error)?
        {
            Ok(child) => child,
            Err(denial) => return Ok(denied(denial)),
        };
        let mut result = Map::new();
        result.insert("sub_agent_id".into(), child.id.clone().into());
        result.insert("status".into(), Lifecycle::Pending.as_str().into());
        result.insert("kind".into(), input.as_str().into());
        result.insert("role".into(), child.role.clone().into());
        result.insert("task".into(), task.into());
        if !child.dropped.is_empty() {
            result.insert("dropped_tools".into(), child.dropped.into());
        }
        let member = child.id.clone();
        let detail = json!({"role": child.role});
        // The conversation the child returns to awaits it: the caller, unless
        // the host's policy sent the result elsewhere.
        let outcome = if child.returns_to == caller.id {
            let pending = Pending {
                handle: child.id,
                kind: Kind::Agent.as_str().into(),
                detail,
            };
            ToolOutcome::pending(SPAWNED, pending)
        } else {
            let pending = entries::pending(&Awaiting {
                call_id: Some(context.call_id.clone()),
                tool: Some(context.tool.clone()),
                detail,
                ..Awaiting::new(child.id, Kind::Agent.as_str())
            });
            ToolOutcome::ok(SPAWNED).with_append(Append {
                conversation: child.returns_to,
                entries: vec![pending],
            })
        };
        Ok(membership(
            outcome.with_result(result).with_append(child.creation),
            &caller,
            &member,
            &child.role,
            1,
        ))
    }
}

/// Hands a task to one of the caller's delegates: a definition its author
/// selected and its request offered. The host may refuse the task, and it
/// counts against the caller's delegation budget. Arguments: `role`, the
/// delegate's name, and `task`.
pub struct DelegateTool;

/// Execution choices for a registered delegate. The definition, permissions
/// and delegation budget still come from the recorded offer.
#[derive(Default)]
pub struct Delegation<'a> {
    pub inherit_history: bool,
    /// Optional routing data recorded with the first delivery.
    pub data: Value,
    pub model: Option<String>,
    pub reasoning: Option<String>,
    pub wait: bool,
    pub description: Option<String>,
    /// A host-supplied checkout, created only after authorization and budget checks.
    pub isolate: Option<&'a dyn Fn() -> Result<std::path::PathBuf, String>>,
}

impl DelegateTool {
    /// Every model listing, spawn and reopen is bound to the same actor
    /// and the exact delegate definition offered to this invocation.
    fn admitted(
        ctx: &ToolContext,
        caller: &Conversation,
        saved: &crate::configuration::Configuration,
        role: &str,
    ) -> Result<crate::configuration::Resources, ToolError> {
        let resources = ctx
            .engine
            .host()
            .resources(caller, Some(saved))
            .map_err(|e| format!("delegate resources: {e:?}"))?;
        resources.policy.check_actor(&resources.actor)?;
        let version = saved
            .last_request
            .as_ref()
            .and_then(|r| r.delegate_versions.get(role))
            .ok_or("unauthorized delegate")?;
        if resources
            .registry
            .delegates
            .get(role)
            .is_none_or(|d| d.version() != *version)
        {
            return Err("the delegate definition has changed".into());
        }
        Ok(resources)
    }
    /// Enumerate only models that resolve for the offered delegate with
    /// unchanged account, provider and authority.
    pub fn models(ctx: &ToolContext) -> Result<Vec<crate::configuration::ModelFacts>, ToolError> {
        let saved = ctx.configuration().map_err(tool_error)?;
        let caller = ctx
            .engine
            .conversation(&ctx.conversation)
            .map_err(tool_error)?;
        let offer = saved
            .last_request
            .as_ref()
            .ok_or("missing delegation offer")?;
        let role = offer.delegates.first().ok_or("missing delegate")?;
        let resources = Self::admitted(ctx, &caller, &saved, role)?;
        let config = &resources.registry.delegates[role];
        let registry = &resources.registry;
        Ok(registry
            .model_ids()
            .into_iter()
            .filter_map(|id| {
                let (_, resolved) = Self::select(config, &resources, id.clone()).ok()?;
                registry.facts(&resolved).ok().cloned()
            })
            .collect())
    }
    fn select(
        delegate: &crate::configuration::AgentConfig,
        resources: &crate::configuration::Resources,
        model: String,
    ) -> Result<
        (
            crate::configuration::AgentConfig,
            crate::configuration::Resolved,
        ),
        ToolError,
    > {
        let resolve = |config: &crate::configuration::AgentConfig| {
            config
                .resolve(&resources.registry, resources.policy.as_ref())
                .map_err(|e| e.to_string())
        };
        let initial = resolve(delegate)?;
        let delegate = delegate.with_model(model).map_err(|e| e.to_string())?;
        let target = resolve(&delegate)?;
        if target.binding.provider != initial.binding.provider
            || target.binding.account != initial.binding.account
            || target.permissions > initial.permissions
        {
            return Err("model override changed the delegate's authority".into());
        }
        Ok((delegate, target))
    }
    /// A parent's correction stays agent input. Term and assignment checks
    /// keep it with the task the caller originally delegated.
    pub fn steer(ctx: &ToolContext, id: &str, text: &str) -> Result<ToolOutcome, ToolError> {
        Self::steer_with(ctx, id, text, Value::Null)
    }

    pub fn steer_with(
        ctx: &ToolContext,
        id: &str,
        text: &str,
        data: Value,
    ) -> Result<ToolOutcome, ToolError> {
        let engine = &ctx.engine;
        let child = engine.conversation(id).map_err(tool_error)?;
        let agent = engine.agent(id).map_err(tool_error)?;
        if child.parent.as_deref() != Some(&ctx.conversation)
            || !agent.task
            || agent.status == Lifecycle::Cancelled
        {
            return Ok(rejected("recipient is not an active delegated task"));
        }
        let previous = engine.configuration_at(id, u64::MAX).map_err(tool_error)?;
        if !previous.effective.accepts_delivery(&data) {
            return Ok(rejected(
                "A different destination requires a fresh plaintext task.",
            ));
        }
        let key = derived("parent", &ctx.conversation, &ctx.idempotency_key);
        let message = super::incoming(&key, text, sources::PARENT).map_err(tool_error)?;
        let mut delivery = Delivery::new(message, sources::PARENT)
            .actor(&ctx.conversation)
            .data(data);
        delivery.term = Some(child.term);
        if agent.status.terminal() {
            let saved = ctx.configuration().map_err(tool_error)?;
            let offer = saved.last_request.as_ref().ok_or("unrecorded delegation")?;
            let role = &agent.config.spec().name;
            let Some(version) = offer.delegate_versions.get(role) else {
                return Ok(denied(Denial::new("role", "unauthorized delegate")));
            };
            if agent
                .delegate_version
                .clone()
                .unwrap_or_else(|| agent.config.version())
                != *version
            {
                return Ok(rejected("the delegate definition has changed"));
            }
            let caller = engine.conversation(&ctx.conversation).map_err(tool_error)?;
            let resources = Self::admitted(ctx, &caller, &saved, role)?;
            if previous.facts.permissions > saved.facts.permissions {
                return Ok(rejected("the delegate's permissions exceed its parent's"));
            }
            let mut spec = Agent::assignment(&child).ok_or("missing agent definition")?;
            spec.config = previous.config.clone();
            spec.call = Some(ctx.call_id.clone());
            spec.workflow = helper_binding(&caller);
            // The unique spec:<term> and reopened status guard the term.
            // Conditional deliveries are only valid on the live-input path.
            delivery.term = None;
            // Preserve this child's configuration, workspace, history and checkpoints.
            // A new assignment and its parent wait commit in one transaction.
            let mut next = match prepare_delegate(
                engine,
                &caller,
                id.into(),
                spec,
                || {
                    resources
                        .delegated(
                            &previous.config,
                            &previous.facts,
                            child.term + 1,
                            previous.position + 4,
                        )
                        .map_err(|e| Error::Invalid(e.to_string()))
                },
                &delivery,
                offer.delegation_budget,
            )
            .map_err(tool_error)?
            {
                Ok(next) => next,
                Err(denial) => return Ok(denied(denial)),
            };
            let handle = next.reopen(engine, &child).map_err(tool_error)?;
            let pending = Pending {
                handle,
                kind: Kind::Agent.as_str().into(),
                detail: json!({"role":role,"started_ms":engine.now()}),
            };
            return Ok(membership(
                ToolOutcome::pending("Message delivered.", pending).with_append(next.creation),
                &caller,
                &next.id,
                &next.role,
                child.term + 1,
            ));
        }
        engine.deliver(id, delivery).map_err(tool_error)?;
        Ok(ToolOutcome::ok("Message delivered."))
    }

    pub fn parameters() -> Value {
        json!({
            "type": "object",
            "properties": {
                "role": {"type": "string"},
                "task": {"type": "string", "minLength": 1},
            },
            "required": ["role", "task"],
            "additionalProperties": false,
        })
    }
}

impl Tool for DelegateTool {
    fn specialize(
        &self,
        declaration: &mut crate::configuration::Declaration,
        agent: &crate::configuration::AgentConfig,
    ) {
        if let crate::configuration::Declaration::Function { schema, .. } = declaration {
            schema["properties"]["role"]["enum"] = json!(agent.delegates());
        }
    }
    fn call(
        &self,
        context: &ToolContext,
        arguments: &Map<String, Value>,
    ) -> Result<ToolOutcome, ToolError> {
        let role = text_argument(arguments, "role").ok_or("missing delegate")?;
        let task = arguments
            .get("task")
            .and_then(Value::as_str)
            .ok_or("empty task")?;
        Self::launch(context, Some(role), task, Delegation::default())
    }
}

impl DelegateTool {
    pub fn launch(
        context: &ToolContext,
        role: Option<String>,
        task: &str,
        choices: Delegation<'_>,
    ) -> Result<ToolOutcome, ToolError> {
        if task.trim().is_empty() {
            return Err("empty task".into());
        }
        let saved = context.configuration().map_err(tool_error)?;
        let offered = saved.last_request.as_ref().ok_or("unrecorded delegation")?;
        let role = role
            .or_else(|| offered.delegates.first().cloned())
            .ok_or("missing delegate")?;
        let Some(version) = offered.delegate_versions.get(&role) else {
            return Ok(denied(Denial::new("role", "unauthorized delegate")));
        };
        let engine = &context.engine;
        let caller = engine
            .conversation(&context.conversation)
            .map_err(tool_error)?;
        let resources = Self::admitted(context, &caller, &saved, &role)?;
        let mut delegate = resources.registry.delegates[&role].clone();
        if let Some(model) = choices.model {
            delegate = Self::select(&delegate, &resources, model)?.0;
        }
        if let Some(effort) = choices.reasoning {
            delegate = delegate.with_reasoning(effort).map_err(|e| e.to_string())?;
        }
        let opaque = choices
            .data
            .get("agent_route")
            .and_then(|route| route.get("binding"))
            .is_some();
        if opaque || choices.inherit_history {
            let target = delegate
                .resolve(&resources.registry, resources.policy.as_ref())
                .map_err(|e| e.to_string())?;
            let row = resources.registry.row(&target).map_err(|e| e.to_string())?;
            if target.binding != offered.resolved.binding
                || row.contract != offered.provider_model.contract
            {
                return Ok(rejected(
                    "A different destination requires a fresh plaintext task.",
                ));
            }
        }
        let mut detail = json!({"role":role});
        let settings = || {
            let mut facts = saved.facts.clone();
            if let Some(create) = choices.isolate {
                facts.workspace = create().map_err(Error::Invalid)?;
                detail["workspace"] = json!(facts.workspace);
            }
            resources
                .delegated(&delegate, &facts, 1, 4)
                .map_err(|error| Error::Invalid(error.to_string()))
        };
        let mut spec = Agent::bind(delegate.clone());
        spec.delegate_version = Some(version.clone());
        spec.call = Some(context.call_id.clone());
        spec.workflow = helper_binding(&caller);
        let id = derived("agent", &caller.id, &context.call_id);
        let mut child = match prepare_delegate(
            engine,
            &caller,
            id,
            spec,
            settings,
            &assignment(task)?.data(choices.data),
            offered.delegation_budget,
        )
        .map_err(tool_error)?
        {
            Ok(child) => child,
            Err(denial) => return Ok(denied(denial)),
        };
        if choices.inherit_history {
            let cut = covered_by(engine, &caller.id, &context.invocation)
                .map_err(tool_error)?
                .ok_or("missing fork boundary")?;
            child.creation.entries[0]
                .metadata
                .insert(crate::branching::INHERIT.into(), cut.to_string());
        }
        let mut result = Map::new();
        result.insert("sub_agent_id".into(), child.id.clone().into());
        result.insert("role".into(), role.clone().into());
        if !opaque {
            result.insert("task".into(), task.into());
        }
        result.insert("status".into(), Lifecycle::Pending.as_str().into());
        if let Some(description) = choices.description {
            detail["description"] = description.into();
            detail["started_ms"] = engine.now().into();
        }
        if choices.wait {
            detail["request_message"] = context.request_message.clone().into();
            result.insert("wait_for_return".into(), true.into());
        }
        let pending = Pending {
            handle: child.id.clone(),
            kind: Kind::Agent.as_str().into(),
            detail,
        };
        Ok(membership(
            ToolOutcome::pending("Agent started", pending)
                .with_result(result)
                .with_append(child.creation),
            &caller,
            &child.id,
            &child.role,
            1,
        ))
    }
}

/// Completes the calling agent with a result checked against its contract
/// (`Host::validate_result`); the result goes to the conversation it returns
/// to. A rejected completion is a failure the agent repairs. A phase's root
/// agent uses `PhaseCompleteTool` instead. Argument: `completion`, an
/// object.
pub struct CompleteTool;

impl CompleteTool {
    /// The argument schema: `completion`, shaped by the agent's contract
    /// when one is given.
    pub fn parameters(contract: Option<&Value>) -> Value {
        completion_parameters(contract)
    }
}

impl Tool for CompleteTool {
    fn call(
        &self,
        context: &ToolContext,
        arguments: &Map<String, Value>,
    ) -> Result<ToolOutcome, ToolError> {
        let engine = &context.engine;
        let agent = engine
            .conversation(&context.conversation)
            .map_err(tool_error)?;
        if agent.kind != Kind::Agent {
            return Ok(rejected("completion requires a sub-agent caller"));
        }
        let spec = Agent::assignment(&agent).ok_or("missing agent definition")?;
        if spec
            .workflow
            .as_ref()
            .is_some_and(|binding| binding.executor)
        {
            return Ok(rejected("phase executors must request phase completion"));
        }
        let Some(completion) = completion_argument(arguments) else {
            return Ok(rejected("completion must be a non-empty JSON object"));
        };
        let result = match engine.host().validate_result(&agent, completion) {
            Ok(result) => result,
            Err(reason) => return Ok(rejected(reason)),
        };
        let state = state::load(engine, &agent.id).map_err(tool_error)?;
        if lifecycle_of(&state).terminal() {
            return Ok(rejected("the agent has already ended"));
        }
        let back =
            return_append(engine, &agent, Lifecycle::Completed, &result).map_err(tool_error)?;
        let mut fields = Map::new();
        fields.insert("subAgentId".into(), agent.id.clone().into());
        fields.insert("status".into(), Lifecycle::Completed.as_str().into());
        fields.insert("result".into(), result.clone());
        let end = Append {
            conversation: agent.id.clone(),
            entries: vec![end_status(&agent, Lifecycle::Completed, &result)],
        };
        let mut outcome = ToolOutcome::ok(COMPLETED)
            .terminal()
            .with_result(fields)
            .with_append(end);
        if let Some(back) = back {
            outcome = outcome.with_append(back);
        }
        Ok(outcome)
    }
}

/// Asks the operator a question: the result carries the question, the
/// conversation records `needs_input` and the turn ends until the operator
/// answers. Refused while asynchronous returns are pending. Arguments:
/// `message`, and optionally `reason`.
pub struct AskTool;

impl AskTool {
    pub fn parameters() -> Value {
        json!({
            "type": "object",
            "properties": {"message": {"type": "string"}, "reason": {"type": "string"}},
            "required": ["message"],
        })
    }
}

impl Tool for AskTool {
    fn call(
        &self,
        context: &ToolContext,
        arguments: &Map<String, Value>,
    ) -> Result<ToolOutcome, ToolError> {
        let state = state::load(&context.engine, &context.conversation).map_err(tool_error)?;
        if !state.awaited.is_empty() {
            let mut failure = ToolFailure::new("pending_returns", PENDING_RETURNS);
            failure.certainty = Some(Certainty::NotStarted);
            return Ok(ToolOutcome::failed(failure));
        }
        let Some(question) = text_argument(arguments, "message") else {
            return Ok(rejected("message must be non-empty"));
        };
        let reason = match arguments.get("reason") {
            None | Some(Value::Null) => String::new(),
            Some(reason) => match reason.as_str().map(str::trim) {
                Some(reason) if !reason.is_empty() => reason.to_owned(),
                _ => return Ok(rejected("reason must be non-empty text when set")),
            },
        };
        let status = entries::status(
            state.statuses.len() + 1,
            json!({"state": "needs_input", "question": question, "reason": reason}),
        );
        let mut result = Map::new();
        result.insert(
            "subAgentId".into(),
            context.agent.clone().map_or(Value::Null, Value::from),
        );
        result.insert("question".into(), question.clone().into());
        result.insert("reason".into(), reason.clone().into());
        let asked = Append {
            conversation: context.conversation.clone(),
            entries: vec![status],
        };
        let mut outcome = ToolOutcome::ok(PAUSED)
            .terminal()
            .with_result(result)
            .with_append(asked);
        // A run hears that one of its agents waits for the operator.
        let caller = context
            .engine
            .conversation(&context.conversation)
            .map_err(tool_error)?;
        if let Some(binding) = Agent::assignment(&caller).and_then(|spec| spec.workflow) {
            let mut body = Map::new();
            body.insert("event".into(), "asked".into());
            body.insert("phase".into(), binding.phase.clone().into());
            body.insert("attempt".into(), binding.attempt.into());
            if !binding.attempt_id.is_empty() {
                body.insert("attempt_id".into(), binding.attempt_id.into());
            }
            body.insert("agent".into(), context.conversation.clone().into());
            body.insert("executor".into(), binding.executor.into());
            body.insert("question".into(), question.into());
            if !reason.is_empty() {
                body.insert("reason".into(), reason.into());
            }
            let entry = NewEntry::new(
                format!(
                    "phase:{}:{}:asked:{}",
                    binding.phase, binding.attempt, context.call_id
                ),
                PHASE,
                Value::Object(body),
            )
            .with("event", "asked")
            .with("phase", &binding.phase);
            outcome = outcome.with_append(Append {
                conversation: binding.run,
                entries: vec![entry],
            });
        }
        Ok(outcome)
    }
}

/// Sends a message to another agent the caller may address
/// (`Engine::message_agent`'s rules). Arguments: `text`, and optionally
/// `payload` (an object), `recipient` (one of the declared targets) and
/// `key`.
pub struct MessageTool;

impl MessageTool {
    /// The argument schema; `recipient` is offered when there is a choice.
    pub fn parameters(targets: &[String]) -> Value {
        let mut properties = json!({
            "text": {"type": "string"},
            "payload": {"type": "object"},
            "key": {"type": "string"},
        });
        let mut required = vec!["text"];
        if targets.len() > 1 {
            properties["recipient"] = json!({"type": "string", "enum": targets});
            required.push("recipient");
        }
        json!({
            "type": "object",
            "properties": properties,
            "required": required,
            "additionalProperties": false,
        })
    }
}

impl Tool for MessageTool {
    fn call(
        &self,
        context: &ToolContext,
        arguments: &Map<String, Value>,
    ) -> Result<ToolOutcome, ToolError> {
        let Some(text) = text_argument(arguments, "text") else {
            return Ok(rejected("text must be non-empty"));
        };
        let message = AgentMessage {
            text,
            payload: arguments.get("payload").cloned().unwrap_or(Value::Null),
            key: Some(
                text_argument(arguments, "key").unwrap_or_else(|| context.idempotency_key.clone()),
            ),
        };
        let recipient = text_argument(arguments, "recipient");
        let engine = &context.engine;
        let through =
            covered_by(engine, &context.conversation, &context.invocation).map_err(tool_error)?;
        match send_message(
            engine,
            &context.conversation,
            recipient.as_deref(),
            message,
            through,
        ) {
            Ok(id) => {
                let mut result = Map::new();
                result.insert("messageId".into(), id.into());
                Ok(ToolOutcome::ok("Message delivered.").with_result(result))
            }
            Err(Error::Invalid(reason)) => Ok(rejected(reason)),
            Err(error) => Err(tool_error(error)),
        }
    }
}
