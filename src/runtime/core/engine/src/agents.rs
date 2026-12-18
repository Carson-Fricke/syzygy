//! Sub-agents: child conversations that a chat, an agent or a workflow run
//! spawns.
//!
//! An agent's second entry is its `spec`: role, input kind, completion mode
//! and contract, allowed tools, model profile, delegated budget, the
//! conversation it returns to, the call that spawned it and, for a phase
//! agent, its workflow binding. Spawning answers the call at once with the
//! child's handle, and the conversation it returns to awaits
//! `pending:<child>`; the child's first message, its assignment, starts its
//! first turn. The child ends with one `status:end` entry, and the message
//! `return:<child>` tells the conversation it returns to how it ended,
//! answering that pending entry, which wakes it.
//!
//! The engine holds the mechanisms: spawn limits, completion on a text reply
//! or through the completion tool, repair continuations, operator questions
//! and the input policy, cancelling a subtree, messages between agents and
//! the tree view. The host names and describes the control tools
//! ([`SpawnTool`], [`CompleteTool`], [`AskTool`], [`MessageTool`]) and
//! supplies roles, prompts, contracts and policy through its `Host` hooks.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use syzygy_runtime_contracts::{
    MessageDirection,
    model::Tool as Advertised,
    session::{MessageContent, SessionMessage},
};
use syzygy_runtime_storage::{CONVERSATION, LogError, NewEntry, Query, Write};
use syzygy_subagent_tree::subtree_order;
use uuid::Uuid;

use crate::{
    Agent, Append, Certainty, Conversation, Delivery, Denial, Engine, Error, Kind, Pending, Tool,
    ToolContext, ToolError, ToolFailure, ToolOutcome,
    admission::Admission,
    canonical_json,
    entries::{self, Meta, agent_handle, end_id, kinds::*, sources},
    read::{self, Awaiting, ControlAction, Fact, Status},
    state::{self, Holdoff, State},
    time,
    turn::{Ended, Turn, blank, continuation_text},
};

const SPAWNED: &str = "Sub-agent spawned; it runs asynchronously.";
const PAUSED: &str = "Operator input requested; this turn is paused.";
pub(crate) const COMPLETED: &str = "Completion recorded; the result was delivered to the caller.";
const PENDING_RETURNS: &str = "Asynchronous job or child results are pending. End your response to wait; their completion resumes this conversation automatically. Request operator input after those results arrive if a human decision is still required. No operator pause was created.";
const COMPLETION_REQUIRED: &str = "The turn ended without an accepted explicit completion. Use the advertised completion tool through a native tool call. Tool-call markup in answer text does not execute. Retain completed work and submit the current completion contract; do not repeat jobs or other completed mutations.";
const KIND: &str = "kind must be 'conversation' or 'one_shot'";
const TOOLS: &str = "allowed_tools must be a list of non-empty tool names";

/// When the operator may write to an agent.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum InputKind {
    /// Any time until it ends.
    #[default]
    Conversation,
    /// Only while it waits for an answer to its own question.
    OneShot,
}

impl InputKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Conversation => "conversation",
            Self::OneShot => "one_shot",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "conversation" => Some(Self::Conversation),
            "one_shot" => Some(Self::OneShot),
            _ => None,
        }
    }
}

/// How an agent completes.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CompletionMode {
    /// A turn that ends with a text reply completes it with that text.
    Text,
    /// Only its completion tool completes it.
    Explicit,
}

/// The workflow phase attempt an agent serves.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct Binding {
    pub run: String,
    pub phase: String,
    pub attempt: u64,
    /// The phase's root agent, the one that completes the phase.
    #[serde(default)]
    pub executor: bool,
    /// The run's steering epoch when the agent was spawned.
    #[serde(default)]
    pub epoch: u64,
    /// The id the run's graph gives the attempt.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub attempt_id: String,
}

impl Agent {
    pub fn bind(agent: crate::configuration::AgentConfig) -> Self {
        Self {
            config: agent,
            id: String::new(),
            budget_spent: 0,
            status: Lifecycle::Pending,
            returns_to: None,
            call: None,
            workflow: None,
            message_targets: vec![],
            owner: None,
        }
    }
    /// Author a delegated task whose host will choose the serving account.
    pub fn task(role: impl Into<String>, input: InputKind) -> crate::configuration::AgentSpec {
        use crate::configuration::*;
        let name = role.into();
        let completion = match input {
            InputKind::OneShot => CompletionMode::Text,
            InputKind::Conversation => CompletionMode::Explicit,
        };
        AgentSpec {
            model: ModelSetting::Any {
                default: name.clone(),
                requires: Requirements::default(),
                overrides: Default::default(),
            },
            name,
            input,
            completion: Some(completion),
            description: String::new(),
            instructions: Instructions::Own(String::new()),
            contract: Value::Null,
            permissions: PermissionMode::ReadOnly.into(),
            compaction: Compaction::None.into(),
            capabilities: CapabilitySet::default().into(),
            application_tools: Setting::parameter(ToolSelection::default()),
            skills: SkillSelection::default().into(),
            delegates: vec![].into(),
            delegation_budget: 0.into(),
            hooks: vec![],
            metadata: Value::Null,
        }
    }
    pub fn new(role: impl Into<String>, input: InputKind) -> Self {
        Self::bind(Arc::new(Self::task(role, input)).default_config())
    }
    /// Decode the initial assignment for this term. Engine::agent folds live state.
    pub fn assignment(conversation: &Conversation) -> Option<Self> {
        if conversation.kind != Kind::Agent {
            return None;
        }
        let mut agent: Self = serde_json::from_value(conversation.spec.clone()?).ok()?;
        agent.id = conversation.id.clone();
        agent.returns_to = agent.returns_to.or_else(|| conversation.parent.clone());
        Some(agent)
    }
}

/// An agent's or a workflow run's lifecycle, as its entries show it.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Lifecycle {
    /// It has not made a model request or entered a phase yet.
    Pending,
    Running,
    /// It asked the operator and waits for the answer.
    NeedsInput,
    Completed,
    Failed,
    Cancelled,
}

impl Lifecycle {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Running => "running",
            Self::NeedsInput => "needs_input",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    pub fn terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Cancelled)
    }

    /// The lifecycle `name` names, as [`Lifecycle::as_str`] writes it.
    pub fn from_name(name: &str) -> Option<Self> {
        Some(match name {
            "pending" => Self::Pending,
            "running" => Self::Running,
            "needs_input" => Self::NeedsInput,
            "completed" => Self::Completed,
            "failed" => Self::Failed,
            "cancelled" => Self::Cancelled,
            _ => return None,
        })
    }

    pub(crate) fn ended(name: &str) -> Option<Self> {
        Self::from_name(name).filter(|lifecycle| lifecycle.terminal())
    }
}

/// A workflow is a container, never an agent with invented defaults.
#[derive(Clone, Debug, PartialEq)]
pub enum Participant {
    Agent(Box<Agent>),
    Workflow {
        id: String,
        definition: String,
        status: Lifecycle,
        budget: u64,
    },
}

/// Hierarchy and read-time policy are separate from agent state.
#[derive(Clone, Debug, PartialEq)]
pub struct TreeEntry {
    pub participant: Participant,
    pub parent: Option<String>,
    pub children: Vec<String>,
    pub accepts_input: bool,
    pub effective: Option<Box<crate::configuration::Resolved>>,
}
impl TreeEntry {
    pub fn id(&self) -> &str {
        match &self.participant {
            Participant::Agent(a) => &a.id,
            Participant::Workflow { id, .. } => id,
        }
    }
}

/// An agent to spawn.
#[derive(Clone, Debug, PartialEq)]
pub struct Spawn {
    /// Its conversation id; the engine names one when unset.
    pub id: Option<String>,
    pub spec: Agent,
    /// Its first message, which starts its first turn.
    pub assignment: Delivery,
}

/// A spawned agent.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Spawned {
    pub id: String,
    /// False when the same spawn had already landed.
    pub new: bool,
    /// Requested tools the caller could not hand on.
    pub dropped_tools: Vec<String>,
}

/// A message from one agent to another.
#[derive(Clone, Debug, PartialEq)]
pub struct AgentMessage {
    pub text: String,
    /// A JSON object, or null.
    pub payload: Value,
    /// What makes a repeated message the same message; its text and payload
    /// when unset.
    pub key: Option<String>,
}

/// The status that opens an agent's later term, when a revisit binds it
/// again.
pub(crate) const REOPENED: &str = "reopened";

/// The terminal status the entries record for the agent's current term, if
/// any.
pub(crate) fn ended(state: &State) -> Option<Lifecycle> {
    state
        .statuses
        .iter()
        .rev()
        .take_while(|(_, status)| !matches!(status, Status::Reopened { .. }))
        .find_map(|(_, status)| match status {
            Status::Ended { outcome, .. } => Some(*outcome),
            _ => None,
        })
}

pub(crate) fn lifecycle_of(state: &State) -> Lifecycle {
    if let Some(end) = ended(state) {
        return end;
    }
    if state
        .controls
        .iter()
        .any(|(_, action)| *action == ControlAction::Cancel)
    {
        return Lifecycle::Cancelled;
    }
    if matches!(state.holdoff(), Some(Holdoff::NeedsInput)) {
        return Lifecycle::NeedsInput;
    }
    // A turn that worked on it, even one that could make no request yet,
    // leaves a status or a request behind.
    if state.runs.is_empty() && state.statuses.is_empty() {
        Lifecycle::Pending
    } else {
        Lifecycle::Running
    }
}

pub(crate) fn lifecycle(engine: &Engine, conversation: &Conversation) -> Result<Lifecycle, Error> {
    let lifecycle = lifecycle_of(&state::load(engine, &conversation.id)?);
    if conversation.kind == Kind::Workflow && lifecycle == Lifecycle::Pending {
        let here = Query::conversation(engine.workspace(), &conversation.id);
        if !engine
            .log()
            .read(&here.kinds(&[PHASE]).limit(1))?
            .is_empty()
        {
            return Ok(Lifecycle::Running);
        }
    }
    Ok(lifecycle)
}

/// The entries that bind an ended agent again for a new term: its new
/// `spec`, a status that reopens it, and its `first` messages.
pub(crate) fn rebind(
    engine: &Engine,
    agent: &Conversation,
    spec: Value,
    first: Vec<NewEntry>,
) -> Result<Append, Error> {
    let term = agent.term + 1;
    let statuses = state::load(engine, &agent.id)?.statuses.len();
    let mut entries = vec![
        NewEntry::new(format!("{SPEC}:{term}"), SPEC, spec),
        entries::status(statuses + 1, json!({"state": REOPENED, "term": term})),
    ];
    entries.extend(first);
    Ok(Append {
        conversation: agent.id.clone(),
        entries,
    })
}

/// The agent under `id` when its current term has ended, so a spawn under
/// its id binds it again. A cancelled agent stays cancelled.
fn ended_agent(engine: &Engine, id: &str) -> Result<Option<Conversation>, Error> {
    let agent = match engine.conversation(id) {
        Ok(agent) if agent.kind == Kind::Agent => agent,
        Ok(_) | Err(Error::NotFound(_)) => return Ok(None),
        Err(error) => return Err(error),
    };
    match lifecycle(engine, &agent)? {
        Lifecycle::Completed | Lifecycle::Failed => Ok(Some(agent)),
        Lifecycle::Cancelled => Err(Error::Invalid(format!(
            "agent {id} was cancelled and cannot be spawned again"
        ))),
        _ => Ok(None),
    }
}

/// The one terminal status of a run, or of an agent's current term.
pub(crate) fn end_status(of: &Conversation, end: Lifecycle, result: &Value) -> NewEntry {
    end_entry(of.term, end, result)
}

/// The terminal status of an agent's `term`.
pub(crate) fn end_entry(term: u64, end: Lifecycle, result: &Value) -> NewEntry {
    let mut body = json!({"state": end.as_str()});
    if !result.is_null() {
        body["result"] = result.clone();
    }
    NewEntry::new(end_id(term), STATUS, body).with("state", end.as_str())
}

/// Where a child's result goes: its spec's `returns_to`, or its parent.
pub(crate) fn returns_to(child: &Conversation) -> Option<String> {
    let returns = child.spec.as_ref().and_then(|spec| spec.get("returns_to"));
    returns
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| child.parent.clone())
}

/// The message that tells the conversation a child returns to how it
/// ended, answering the child's pending entry when it awaits one. None when
/// that conversation is gone or was already told.
pub(crate) fn return_append(
    engine: &Engine,
    child: &Conversation,
    end: Lifecycle,
    result: &Value,
) -> Result<Option<Append>, Error> {
    return_with_delivery(engine, child, end, result, None)
}

pub(crate) fn return_with_delivery(
    engine: &Engine,
    child: &Conversation,
    end: Lifecycle,
    result: &Value,
    delivery: Option<Delivery>,
) -> Result<Option<Append>, Error> {
    let Some(to) = returns_to(child) else {
        return Ok(None);
    };
    let handle = agent_handle(&child.id, child.term);
    let id = entries::return_id(&handle);
    let pending = entries::pending_id(&handle);
    let here = Query::conversation(engine.workspace(), &to);
    let found = engine
        .log()
        .read(&here.ids(&[&id, &pending, CONVERSATION]))?;
    if !found.iter().any(|entry| entry.kind == CONVERSATION)
        || found.iter().any(|entry| entry.id == id)
    {
        return Ok(None);
    }
    let awaited = found.iter().any(|entry| entry.id == pending)
        && engine.log().read(&here.answering(&pending))?.is_empty();
    let meta = Meta {
        source: sources::CHILD,
        actor: None,
        wake: true,
        answers: awaited.then_some(pending),
    };
    if let Some(delivery) = delivery {
        let content = Arc::clone(delivery.message.content());
        if content.correlation().is_some() {
            return Err(Error::Invalid(
                "a workflow outcome cannot answer a tool call".into(),
            ));
        }
        let message = SessionMessage::new(id, MessageDirection::Incoming, content, 0)?;
        return Ok(Some(Append {
            conversation: to,
            entries: vec![entries::message(&message, &delivery.data, meta)?],
        }));
    }
    let field = |name: &str| {
        child
            .spec
            .as_ref()
            .and_then(|spec| spec.get(name))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    };
    let status = end.as_str();
    let mut fields = Map::new();
    let text = if child.kind == Kind::Workflow {
        let definition = field("definition");
        fields.insert("executionId".into(), child.id.clone().into());
        fields.insert("workflow".into(), definition.clone().into());
        fields.insert("status".into(), status.into());
        if let Value::Object(outcome) = result {
            for (key, value) in outcome {
                fields.entry(key.clone()).or_insert_with(|| value.clone());
            }
        }
        format!("Workflow {definition} ({}) ended: {status}.", child.id)
    } else {
        let role = Agent::assignment(child)
            .ok_or_else(|| Error::Invalid("missing child definition".into()))?
            .config
            .spec()
            .name
            .clone();
        fields.insert("subAgentId".into(), child.id.clone().into());
        fields.insert("role".into(), role.clone().into());
        fields.insert("status".into(), status.into());
        if !result.is_null() {
            fields.insert("result".into(), result.clone());
        }
        format!("Sub-agent {role} ({}) ended: {status}.", child.id)
    };
    let content = MessageContent::new(text, sources::CHILD, None, Some(fields), Vec::new())?;
    let message = SessionMessage::new(id, MessageDirection::Incoming, Arc::new(content), 0)?;
    Ok(Some(Append {
        conversation: to,
        entries: vec![entries::message(&message, &Value::Null, meta)?],
    }))
}

/// An incoming message with no structured result.
pub(crate) fn incoming(id: &str, text: &str, source: &str) -> Result<SessionMessage, Error> {
    let content = MessageContent::new(text, source, None, None, Vec::new())?;
    Ok(SessionMessage::new(
        id,
        MessageDirection::Incoming,
        Arc::new(content),
        0,
    )?)
}

/// The conversations above this one, its parent first and its chat last.
pub(crate) fn ancestors(
    engine: &Engine,
    conversation: &Conversation,
) -> Result<Vec<String>, Error> {
    let mut ancestors = Vec::new();
    let mut parent = conversation.parent.clone();
    while let Some(id) = parent {
        if ancestors.len() >= 256 {
            return Err(Error::Invalid("conversations nest too deeply".into()));
        }
        parent = engine.conversation(&id)?.parent;
        ancestors.push(id);
    }
    Ok(ancestors)
}

/// The conversations whose parent this one is, oldest first.
pub(crate) fn children(engine: &Engine, parent: &str) -> Result<Vec<Conversation>, Error> {
    let query = Query::workspace(engine.workspace())
        .kinds(&[CONVERSATION])
        .children_of(parent);
    engine
        .log()
        .read(&query)?
        .iter()
        .map(|entry| engine.conversation(&entry.conversation))
        .collect()
}

/// What a conversation may delegate: an agent's or a run's budget. A chat's
/// is unbounded.
fn budget(conversation: &Conversation) -> Option<u64> {
    if conversation.kind == Kind::Agent {
        return Agent::assignment(conversation).map(|b| b.config.delegation_budget());
    }
    let budget = conversation
        .spec
        .as_ref()
        .and_then(|spec| spec.get("budget"))
        .and_then(Value::as_u64);
    (conversation.kind != Kind::Chat).then(|| budget.unwrap_or(0))
}

/// Whether `caller` may take on one more child with `wanted` budget: it sits
/// no deeper than the limit, has fewer pending or running children than the
/// limit, and has that much budget left after what its unfinished children
/// hold.
pub(crate) fn check_limits(
    engine: &Engine,
    caller: &Conversation,
    wanted: u64,
) -> Result<Option<Denial>, Error> {
    check_batch_limits(engine, caller, 1, wanted)
}

/// All siblings created by a single append share one reservation.
pub(crate) fn check_batch_limits(
    engine: &Engine,
    caller: &Conversation,
    count: usize,
    wanted: u64,
) -> Result<Option<Denial>, Error> {
    let settings = engine.settings();
    if ancestors(engine, caller)?.len() > settings.max_depth {
        let message = format!(
            "sub-agent depth exceeds the maximum of {}",
            settings.max_depth
        );
        return Ok(Some(Denial::new("depth", message)));
    }
    let mut active = 0;
    let mut delegated = 0_u64;
    for child in children(engine, &caller.id)? {
        let status = lifecycle(engine, &child)?;
        if matches!(status, Lifecycle::Pending | Lifecycle::Running) {
            active += 1;
        }
        if !status.terminal() {
            delegated = delegated.saturating_add(budget(&child).unwrap_or(0));
        }
    }
    if count > settings.max_children.saturating_sub(active) {
        let message = format!(
            "maximum of {} active children reached",
            settings.max_children
        );
        return Ok(Some(Denial::new("children", message)));
    }
    if let Some(own) = budget(caller) {
        let left = own.saturating_sub(delegated);
        if wanted > left {
            let message =
                format!("child delegated budget {wanted} exceeds the {left} its parent has left");
            return Ok(Some(Denial::new("budget", message)));
        }
    }
    Ok(None)
}

/// The tools `caller` may hand on: an agent's own allowance, or what the
/// host offers it. None for a workflow run, whose definition names its
/// phases' tools.
fn allowance(engine: &Engine, caller: &Conversation) -> Result<Option<BTreeSet<String>>, Error> {
    if let Some(tools) = Agent::assignment(caller).and_then(|spec| spec.config.tool_allowance()) {
        return Ok(Some(tools.into_iter().collect()));
    }
    if caller.kind == Kind::Workflow {
        return Ok(None);
    }
    let set = engine.host().catalog(caller).map_err(Error::host)?;
    let names = set
        .advertised()
        .into_iter()
        .flat_map(|namespace| namespace.tools)
        .map(|tool| match tool {
            Advertised::Function(function) => function.name,
            Advertised::Custom { name, .. } => name,
        })
        .collect();
    Ok(Some(names))
}

/// Narrow the requested tools to the allowance and return those dropped. A
/// spec that names none gets the whole allowance.
fn restrict(spec: &mut Agent, allowance: Option<BTreeSet<String>>) -> Result<Vec<String>, Error> {
    let Some(allowed) = allowance else {
        return Ok(vec![]);
    };
    let requested = spec.config.tool_allowance();
    let Some(requested) = requested else {
        spec.config = spec
            .config
            .with_tools(crate::configuration::ToolSelection::new(allowed))?;
        return Ok(vec![]);
    };
    let (kept, dropped): (Vec<_>, Vec<_>) = requested
        .into_iter()
        .partition(|name| allowed.contains(name));
    if !dropped.is_empty() {
        spec.config = spec
            .config
            .with_tools(crate::configuration::ToolSelection::new(kept))?;
    }
    Ok(dropped)
}

/// The entries that create a child conversation. It inherits its parent's
/// metadata, so workers that filter on it run the whole tree.
pub(crate) fn creation(
    id: &str,
    parent: &Conversation,
    kind: Kind,
    second: NewEntry,
    rest: Vec<NewEntry>,
) -> Append {
    let mut metadata = parent.metadata.clone();
    metadata.insert("kind".into(), kind.as_str().into());
    let mut entries = vec![NewEntry::conversation(Some(&parent.id), metadata), second];
    entries.extend(rest);
    Append {
        conversation: id.to_owned(),
        entries,
    }
}

/// A child id made from the call that creates it, so writing the call's
/// entries again names the same child.
pub(crate) fn derived(prefix: &str, caller: &str, call: &str) -> String {
    let digest = format!("{:x}", Sha256::digest(format!("{caller}\n{call}")));
    format!("{prefix}-{}", &digest[..24])
}

pub(crate) fn fresh(prefix: &str) -> String {
    format!("{prefix}-{}", Uuid::new_v4().simple())
}

pub(crate) fn valid_id(id: &str) -> Result<(), Error> {
    if id.trim().is_empty() || id.trim() != id {
        return Err(Error::Invalid(
            "a conversation id is nonblank text without surrounding space".into(),
        ));
    }
    Ok(())
}

/// A child ready to land: the entries that create it, the role and return
/// target its spec settled on, and the tools it was refused.
pub(crate) struct Child {
    pub id: String,
    pub role: String,
    pub returns_to: String,
    pub creation: Append,
    pub dropped: Vec<String>,
}

/// Check a spawn and build its child, whose first messages are `first`, in
/// order. The host's policy runs first when `authorize` is set, then the
/// engine narrows the tools and checks the limits.
pub(crate) fn prepare_spawn(
    engine: &Engine,
    caller: &Conversation,
    id: String,
    mut spec: Agent,
    first: &[&Delivery],
    authorize: bool,
) -> Result<Result<Child, Denial>, Error> {
    if lifecycle(engine, caller)?.terminal() {
        let message = format!("{} has ended and cannot spawn", caller.id);
        return Ok(Err(Denial::new("ended", message)));
    }
    if authorize && let Err(denial) = engine.host().authorize_spawn(caller, &mut spec) {
        return Ok(Err(denial));
    }
    spec.id = id.clone();
    if spec.config.spec().name.trim().is_empty() {
        return Ok(Err(Denial::new("role", "role must be non-empty text")));
    }
    spec.config.validate()?;
    let dropped = restrict(&mut spec, allowance(engine, caller)?)?;
    if let Some(denial) = check_limits(engine, caller, spec.config.delegation_budget())? {
        return Ok(Err(denial));
    }
    let returns_to = spec
        .returns_to
        .get_or_insert_with(|| caller.id.clone())
        .clone();
    let body = serde_json::to_value(&spec)
        .map_err(|error| Error::Invalid(format!("unserializable spec: {error}")))?;
    let mut messages = Vec::with_capacity(first.len());
    for delivery in first {
        messages.extend(Append::delivery(&id, delivery)?.entries);
    }
    let creation = creation(
        &id,
        caller,
        Kind::Agent,
        NewEntry::new(SPEC, SPEC, body),
        messages,
    );
    Ok(Ok(Child {
        id,
        role: spec.config.spec().name.clone(),
        returns_to,
        creation,
        dropped,
    }))
}

/// The input position the model request `invocation` covered.
pub(crate) fn covered_by(
    engine: &Engine,
    conversation: &str,
    invocation: &str,
) -> Result<Option<u64>, Error> {
    let id = entries::ids::model(invocation);
    let here = Query::conversation(engine.workspace(), conversation);
    let found = engine.log().read(&here.ids(&[&id]))?;
    Ok(
        match found.first().map(read::decode).transpose()?.flatten() {
            Some(Fact::RequestStarted(start)) => Some(start.through),
            _ => None,
        },
    )
}

/// The steering epoch an agent's work stands on: that of the newest steering
/// copy it had received by `through` (or at all), else the epoch it was
/// spawned at.
pub(crate) fn epoch_seen(
    engine: &Engine,
    agent: &str,
    binding: &Binding,
    current: u64,
    through: Option<u64>,
) -> Result<u64, Error> {
    if current <= binding.epoch {
        return Ok(binding.epoch);
    }
    let ids: Vec<String> = (binding.epoch + 1..=current)
        .map(|epoch| format!("steer:{}:{epoch}", binding.run))
        .collect();
    let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
    let here = Query::conversation(engine.workspace(), agent);
    let seen = engine
        .log()
        .read(&here.ids(&ids))?
        .iter()
        .filter(|entry| through.is_none_or(|through| entry.position <= through))
        .filter_map(|entry| entry.id.rsplit(':').next()?.parse::<u64>().ok())
        .max();
    Ok(seen.unwrap_or(binding.epoch).max(binding.epoch))
}

/// Deliver an agent message after checking FCA's rules: the recipient is
/// among the sender's declared targets, shares its parent, phase attempt and
/// phase owner, and has not ended; a phase agent's attempt is still current
/// and the run's steering has not moved past what the sender saw.
pub(crate) fn send_message(
    engine: &Engine,
    from: &str,
    to: Option<&str>,
    message: AgentMessage,
    through: Option<u64>,
) -> Result<String, Error> {
    let invalid = |message: &str| Error::Invalid(message.to_owned());
    if message.text.trim().is_empty() {
        return Err(invalid("an agent message needs text"));
    }
    if !(message.payload.is_null() || message.payload.is_object()) {
        return Err(invalid("an agent message payload is a JSON object"));
    }
    let mut route = message_route(engine, from, to, through)?;
    let key = message
        .key
        .map_or_else(|| json!([message.text, message.payload]), Value::from);
    let identity = json!([from, route.to, route.attempt, route.epoch, key]);
    let id = format!(
        "agent-message:{:x}",
        Sha256::digest(canonical_json(&identity))
    );
    let mut result = Map::new();
    result.insert("ok".into(), true.into());
    result.insert("messageId".into(), id.clone().into());
    result.insert("payload".into(), message.payload);
    let content =
        MessageContent::new(message.text, sources::AGENT, None, Some(result), Vec::new())?;
    let message =
        SessionMessage::new(id.clone(), MessageDirection::Incoming, Arc::new(content), 0)?;
    let meta = Meta {
        source: sources::AGENT,
        actor: Some(from),
        wake: true,
        answers: None,
    };
    let entry = entries::message(&message, &Value::Null, meta)?;
    loop {
        match route
            .admission
            .append(engine, &route.to, std::slice::from_ref(&entry))
        {
            Ok(_) => return Ok(id),
            Err(LogError::Stale) => {
                // Ordinary concurrent output can move a participant's log.
                // Retry the same route only, never retarget an old message.
                let next = message_route(engine, from, Some(&route.to), through)?;
                if next.terms != route.terms
                    || next.attempt != route.attempt
                    || next.epoch != route.epoch
                {
                    return Err(invalid("agent message scope changed during delivery"));
                }
                route = next;
            }
            Err(error) => return Err(error.into()),
        }
    }
}

struct MessageRoute {
    to: String,
    terms: (u64, u64),
    attempt: Option<String>,
    epoch: u64,
    admission: Admission,
}

fn message_route(
    engine: &Engine,
    from: &str,
    to: Option<&str>,
    through: Option<u64>,
) -> Result<MessageRoute, Error> {
    let invalid = |message: &str| Error::Invalid(message.to_owned());
    let mut admission = Admission::default();
    admission.observe(engine, from)?;
    let sender = engine.conversation(from)?;
    let Some(spec) = Agent::assignment(&sender) else {
        return Err(invalid("only an agent sends agent messages"));
    };
    if lifecycle(engine, &sender)?.terminal() {
        return Err(invalid("the sender has ended"));
    }
    let Some(first) = spec.message_targets.first() else {
        return Err(invalid("agent messaging requires declared recipients"));
    };
    let to = to.unwrap_or(first);
    if !spec.message_targets.iter().any(|target| target == to) {
        return Err(invalid(
            "the recipient is outside the sender's message routes",
        ));
    }
    let outside = || invalid("the recipient is outside the sender's phase attempt");
    admission.observe(engine, to).map_err(|error| match error {
        Error::NotFound(_) => outside(),
        error => error,
    })?;
    let recipient = match engine.conversation(to) {
        Ok(recipient) => recipient,
        Err(Error::NotFound(_)) => return Err(outside()),
        Err(error) => return Err(error),
    };
    let Some(theirs) = Agent::assignment(&recipient) else {
        return Err(outside());
    };
    let attempt = |spec: &Agent| {
        let binding = spec.workflow.as_ref()?;
        Some(format!(
            "{}:{}:{}",
            binding.run, binding.phase, binding.attempt
        ))
    };
    // Phase participants talk only within their phase owner's group: the
    // owner and the participants that name it.
    let group = |spec: &Agent, id: &str| spec.owner.clone().unwrap_or_else(|| id.to_owned());
    let grouped = spec.owner.is_some() || theirs.owner.is_some();
    if recipient.parent != sender.parent
        || attempt(&theirs) != attempt(&spec)
        || (grouped && group(&theirs, to) != group(&spec, from))
    {
        return Err(outside());
    }
    let mut epoch = 0;
    if let Some(binding) = &spec.workflow {
        let ledger =
            admission
                .phase(engine, &sender, &spec, binding)
                .map_err(|error| match error {
                    Error::PhaseExpired(message) => Error::Invalid(message),
                    error => error,
                })?;
        let target = theirs.workflow.as_ref().ok_or_else(outside)?;
        if ledger.active_attempt(target).is_none() {
            return Err(outside());
        }
        epoch = epoch_seen(engine, from, binding, ledger.epoch, through)?;
        if epoch != ledger.epoch {
            return Err(invalid("the target phase intent has changed"));
        }
    }
    if lifecycle(engine, &recipient)?.terminal() {
        return Err(invalid("the recipient has ended"));
    }
    Ok(MessageRoute {
        to: to.to_owned(),
        terms: (sender.term, recipient.term),
        attempt: attempt(&spec),
        epoch,
        admission,
    })
}

impl Engine {
    /// Spawn an agent under `caller`. The conversation it returns to awaits
    /// `pending:<child>` and is woken by its result. The host's spawn policy,
    /// the tool allowance and the depth, children and budget limits apply.
    /// Under the id of an agent that completed or failed, the spawn binds
    /// that agent again for a new term, which its caller awaits as
    /// `pending:<child>#<term>`.
    pub fn spawn(&self, caller: &str, spawn: Spawn) -> Result<Spawned, Error> {
        let caller = self.conversation(caller)?;
        let id = spawn.id.unwrap_or_else(|| fresh("agent"));
        valid_id(&id)?;
        let ended = ended_agent(self, &id)?;
        let mut child = prepare_spawn(self, &caller, id, spawn.spec, &[&spawn.assignment], true)?
            .map_err(|denial| Error::Invalid(denial.message))?;
        // An agent whose term ended is bound again for a new one, with the
        // new spec and assignment, as a workflow revisit binds it.
        let handle = match &ended {
            Some(agent) => {
                let mut created = std::mem::take(&mut child.creation.entries).into_iter();
                let spec = created.nth(1).map_or(Value::Null, |entry| entry.body);
                child.creation = rebind(self, agent, spec, created.collect())?;
                agent_handle(&agent.id, agent.term + 1)
            }
            None => child.id.clone(),
        };
        let pending = entries::pending(&Awaiting {
            detail: json!({"role": child.role}),
            ..Awaiting::new(handle, Kind::Agent.as_str())
        });
        let writes = [
            Write {
                conversation: &child.id,
                after: None,
                entries: &child.creation.entries,
            },
            Write {
                conversation: &child.returns_to,
                after: None,
                entries: std::slice::from_ref(&pending),
            },
        ];
        let appended = self.log().append(self.workspace(), &writes)?;
        Ok(Spawned {
            new: appended.first().is_some_and(|appended| appended.new),
            id: child.id,
            dropped_tools: child.dropped,
        })
    }

    /// Send a message from one agent to another it may address; `to` unset
    /// means its first declared target. Returns the message id, which a
    /// repeat of the same message shares.
    pub fn message_agent(
        &self,
        from: &str,
        to: Option<&str>,
        message: AgentMessage,
    ) -> Result<String, Error> {
        send_message(self, from, to, message, None)
    }

    /// End an agent that has not ended, completed or failed with `result`:
    /// the conversation it returns to hears how it ended, and its open
    /// descendants are cancelled. Returns false when it had already ended.
    pub fn end_agent(&self, agent: &str, completed: bool, result: Value) -> Result<bool, Error> {
        let conversation = self.conversation(agent)?;
        if conversation.kind != Kind::Agent {
            return Err(Error::Invalid(format!("{agent} is not an agent")));
        }
        let end = if completed {
            Lifecycle::Completed
        } else {
            Lifecycle::Failed
        };
        let here = Query::conversation(self.workspace(), agent);
        if !self
            .log()
            .read(&here.ids(&[&end_id(conversation.term)]))?
            .is_empty()
        {
            return Ok(false);
        }
        let own = [end_status(&conversation, end, &result)];
        let back = return_append(self, &conversation, end, &result)?;
        let mut writes = vec![Write {
            conversation: agent,
            after: None,
            entries: &own,
        }];
        if let Some(back) = &back {
            writes.push(Write {
                conversation: &back.conversation,
                after: None,
                entries: &back.entries,
            });
        }
        match self.log().append(self.workspace(), &writes) {
            Ok(_) => {}
            // It ended another way meanwhile.
            Err(LogError::Reused) => return Ok(false),
            Err(error) => return Err(error.into()),
        }
        for child in children(self, agent)? {
            if !lifecycle(self, &child)?.terminal() {
                self.cancel_tree(&child.id)?;
            }
        }
        Ok(true)
    }

    /// Cancel a conversation and every descendant, parents first: each gets
    /// a cancel control, an agent or run also its cancelled end, and the
    /// conversation awaiting it its cancelled result. Returns the ids it
    /// cancelled; ones that had already ended are left as they are.
    pub fn cancel_tree(&self, root: &str) -> Result<Vec<String>, Error> {
        let mut cancelled = Vec::new();
        for id in self.tree(root)? {
            if self.cancel_one(&id)? {
                cancelled.push(id);
            }
        }
        Ok(cancelled)
    }

    fn cancel_one(&self, id: &str) -> Result<bool, Error> {
        let conversation = self.conversation(id)?;
        let control = entries::control(
            "cancel",
            "cancel",
            json!({"action": "cancel", "detail": null}),
        );
        let end = end_id(conversation.term);
        let here = Query::conversation(self.workspace(), id);
        let found = self.log().read(&here.ids(&[&control.id, &end]))?;
        if found.iter().any(|entry| entry.id == end) {
            return Ok(false);
        }
        let mut own = Vec::new();
        if !found.iter().any(|entry| entry.id == control.id) {
            own.push(control);
        }
        let back = if conversation.kind == Kind::Chat {
            None
        } else {
            own.push(end_status(
                &conversation,
                Lifecycle::Cancelled,
                &Value::Null,
            ));
            return_append(self, &conversation, Lifecycle::Cancelled, &Value::Null)?
        };
        if own.is_empty() {
            return Ok(false);
        }
        let mut writes = vec![Write {
            conversation: id,
            after: None,
            entries: &own,
        }];
        if let Some(back) = &back {
            writes.push(Write {
                conversation: &back.conversation,
                after: None,
                entries: &back.entries,
            });
        }
        match self.log().append(self.workspace(), &writes) {
            Ok(_) => Ok(true),
            // It ended another way meanwhile.
            Err(LogError::Reused) => Ok(false),
            Err(error) => Err(error.into()),
        }
    }

    /// Current root, delegated or phase agent, rebuilt without a host lookup.
    pub fn agent(&self, id: &str) -> Result<Agent, Error> {
        let conversation = self.conversation(id)?;
        self.live_agent(&conversation)
    }

    fn live_agent(&self, conversation: &Conversation) -> Result<Agent, Error> {
        let id = &conversation.id;
        let state = state::load(self, id)?;
        let mut agent = match conversation.kind {
            Kind::Workflow => return Err(Error::NotFound(format!("agent {id:?}"))),
            Kind::Agent => Agent::assignment(conversation)
                .ok_or_else(|| Error::Invalid("missing agent assignment".into()))?,
            Kind::Chat => {
                let config = if state.configured {
                    self.configuration_at(id, u64::MAX)?.config
                } else {
                    self.assignment_config(id, u64::MAX)?
                };
                Agent::bind(config)
            }
        };
        if conversation.kind == Kind::Agent {
            if state.configured {
                agent.config = self.configuration_at(id, u64::MAX)?.config;
            } else if state
                .runs
                .iter()
                .rev()
                .find_map(|r| r.start.assignment.as_ref())
                .is_some_and(|a| a.term == conversation.term)
            {
                let config = self.assignment_config(id, u64::MAX)?;
                if matches!(
                    config.spec().model,
                    crate::configuration::ModelSetting::Listed { .. }
                ) {
                    agent.config = config;
                }
            }
        }
        agent.id = id.clone();
        agent.status = lifecycle_of(&state);
        agent.budget_spent = spent(self, id)?;
        Ok(agent)
    }

    pub fn tree_entry(&self, id: &str) -> Result<TreeEntry, Error> {
        let conversation = self.conversation(id)?;
        let children = children(self, id)?
            .into_iter()
            .map(|child| child.id)
            .collect();
        node(self, &conversation, children)
    }

    /// Every agent and workflow run under `root`, such as a chat, each
    /// parent before its children.
    pub fn agents(&self, root: &str) -> Result<Vec<TreeEntry>, Error> {
        let created = self
            .log()
            .read(&Query::workspace(self.workspace()).kinds(&[CONVERSATION]))?;
        let records: Vec<(&str, Option<&str>)> = created
            .iter()
            .map(|entry| (entry.conversation.as_str(), entry.parent()))
            .collect();
        let order = subtree_order(records.iter().copied(), std::iter::once(root));
        if order.is_empty() {
            return Err(Error::NotFound(format!("conversation {root:?}")));
        }
        let mut children: BTreeMap<&str, Vec<String>> = BTreeMap::new();
        for (id, parent) in &records {
            if let Some(parent) = parent {
                children.entry(parent).or_default().push((*id).to_owned());
            }
        }
        let mut nodes = Vec::new();
        for id in order {
            let conversation = self.conversation(id)?;
            if conversation.kind != Kind::Chat {
                let children = children.remove(id).unwrap_or_default();
                nodes.push(node(self, &conversation, children)?);
            }
        }
        Ok(nodes)
    }
}

/// Delegations permanently spend a slot plus the amount granted. The
/// concurrent child limits separately count only outstanding reservations.
fn spent(engine: &Engine, id: &str) -> Result<u64, Error> {
    let mut total = 0u64;
    for child in children(engine, id)? {
        if child.kind == Kind::Agent {
            let assignment = Agent::assignment(&child)
                .ok_or_else(|| Error::Invalid("missing child assignment".into()))?;
            total = total
                .saturating_add(1)
                .saturating_add(assignment.config.delegation_budget());
        }
    }
    Ok(total)
}

fn node(
    engine: &Engine,
    conversation: &Conversation,
    children: Vec<String>,
) -> Result<TreeEntry, Error> {
    let parent = conversation.parent.clone();
    if conversation.kind == Kind::Workflow {
        let status = lifecycle(engine, conversation)?;
        let definition = conversation
            .spec
            .as_ref()
            .and_then(|v| v["definition"].as_str())
            .unwrap_or_default()
            .to_owned();
        return Ok(TreeEntry {
            parent,
            children,
            accepts_input: false,
            effective: None,
            participant: Participant::Workflow {
                id: conversation.id.clone(),
                definition,
                status,
                budget: budget(conversation).unwrap_or_default(),
            },
        });
    }
    let agent = engine.live_agent(conversation)?;
    let accepts_input = Admission::default().accepts(engine, conversation, &agent)?;
    let effective = engine
        .events(
            &conversation.id,
            crate::Window {
                kinds: &[crate::configuration::RESOLVED],
                newest_first: true,
                limit: Some(1),
                ..Default::default()
            },
        )?
        .into_iter()
        .find_map(|event| match event.fact {
            Fact::ConfigResolved(value) => Some(Box::new(value.resolved)),
            _ => None,
        });
    Ok(TreeEntry {
        parent,
        children,
        accepts_input,
        effective,
        participant: Participant::Agent(Box::new(agent)),
    })
}

/// What ends an idle agent's turn.
pub(crate) enum Ending {
    /// A text-mode agent's final reply completes it with this text.
    Complete(String),
    /// An explicit-mode agent ended in prose: ask for its completion tool.
    Repair,
}

/// Whether an agent with nothing left to do is due to end: its turn ended in
/// a final text reply with nothing outstanding, and a text-mode agent then
/// completes, while an explicit-mode phase root agent or one-shot agent not
/// yet asked about that reply gets a repair. Other explicit agents stay
/// open, as FCA leaves them.
pub(crate) fn ending(spec: &Agent, state: &State) -> Option<Ending> {
    let mode = spec.config.spec().completion?;
    if lifecycle_of(state).terminal()
        || state.outstanding()
        || state.pending_input().next().is_some()
    {
        return None;
    }
    let reply = state
        .messages
        .iter()
        .rev()
        .find(|message| message.outgoing())?;
    let content = reply.message.content();
    if reply.interrupted() || !content.requests().is_empty() || blank(content.text()) {
        return None;
    }
    let executor = spec
        .workflow
        .as_ref()
        .is_some_and(|binding| binding.executor);
    match mode {
        CompletionMode::Text => Some(Ending::Complete(content.text().to_owned())),
        CompletionMode::Explicit if executor || spec.config.spec().input == InputKind::OneShot => {
            let asked = state.statuses.last().is_some_and(|(_, status)| {
                status
                    .failure()
                    .is_some_and(|failure| failure.kind == "completion_required")
                    && status
                        .position()
                        .is_some_and(|position| position >= reply.position())
            });
            (!asked).then_some(Ending::Repair)
        }
        CompletionMode::Explicit => None,
    }
}

impl Turn<'_> {
    /// The end of an agent's turn: a completion or repair that is due (see
    /// [`ending`]), and `NeedsInput` for a turn an operator question ended.
    pub(crate) fn settle_agent(&mut self, ended: Ended) -> Result<Ended, Error> {
        if !matches!(ended, Ended::Idle | Ended::Completed) {
            return Ok(ended);
        }
        let Some(spec) = Agent::assignment(&self.conversation)
            .filter(|spec| spec.config.spec().completion.is_some())
        else {
            return Ok(ended);
        };
        let state = state::load(self.engine, &self.conversation.id)?;
        if ended == Ended::Completed {
            let asked = lifecycle_of(&state) == Lifecycle::NeedsInput;
            return Ok(if asked { Ended::NeedsInput } else { ended });
        }
        match ending(&spec, &state) {
            Some(Ending::Complete(text)) => {
                let result = json!({"summary": text});
                self.end_agent(&state, Lifecycle::Completed, &result)
            }
            Some(Ending::Repair) => self.repair(&state),
            None => Ok(ended),
        }
    }

    /// Write the agent's end and its result for the conversation it returns
    /// to, unless it ended another way first.
    fn end_agent(&mut self, state: &State, end: Lifecycle, result: &Value) -> Result<Ended, Error> {
        let own = [end_status(&self.conversation, end, result)];
        let mut back = return_append(self.engine, &self.conversation, end, result)?;
        self.newest = self.newest.max(state.newest);
        loop {
            match self.try_write(&own, back.as_slice()) {
                Ok(true) => return Ok(Ended::Completed),
                Ok(false) if self.seen.cancel => return Ok(Ended::Cancelled),
                Ok(false) => {}
                // The conversation it returns to is gone.
                Err(Error::Invalid(_)) if back.is_some() => back = None,
                // Another end landed first.
                Err(Error::Conflict(_)) => return Ok(Ended::Cancelled),
                Err(error) => return Err(error),
            }
        }
    }

    /// Ask for the completion tool with a waking notice the model reads once
    /// the continuation is due: 30 seconds for a first attempt, as FCA
    /// continues.
    fn repair(&mut self, state: &State) -> Result<Ended, Error> {
        let failure = json!({
            "kind": "completion_required",
            "message": COMPLETION_REQUIRED,
            "certainty": "not_started",
            "retry_safe": true,
        });
        let (attempt, at) = self.continuation(state, None);
        let mut result = Map::new();
        result.insert(
            "continuation".into(),
            json!({"attempt": attempt, "resume_at": at as f64 / 1000.0}),
        );
        result.insert("failure".into(), failure.clone());
        self.newest = self.newest.max(state.newest);
        let mut statuses = state.statuses.len();
        loop {
            let n = statuses + 1;
            let content = MessageContent::new(
                continuation_text(COMPLETION_REQUIRED),
                sources::RUNTIME,
                None,
                Some(result.clone()),
                Vec::new(),
            )?;
            let message = SessionMessage::new(
                format!("notice:status:{n}"),
                MessageDirection::Incoming,
                Arc::new(content),
                0,
            )?;
            let meta = Meta {
                source: sources::RUNTIME,
                actor: None,
                wake: true,
                answers: None,
            };
            // The status covers the notice, so only input after it lifts
            // the wait.
            let status = entries::status(
                n,
                json!({"state": "retry", "at": at, "attempt": attempt, "position": self.newest + 1, "failure": failure}),
            );
            let own = [entries::message(&message, &Value::Null, meta)?, status];
            if self.try_write(&own, &[])? {
                return Ok(Ended::Scheduled(time(at)));
            }
            let state = state::load(self.engine, &self.conversation.id)?;
            if lifecycle_of(&state).terminal() || state.pending_input().next().is_some() {
                return Ok(Ended::Idle);
            }
            statuses = state.statuses.len();
        }
    }
}

fn text_argument(arguments: &Map<String, Value>, name: &str) -> Option<String> {
    let text = arguments.get(name)?.as_str()?.trim();
    (!text.is_empty()).then(|| text.to_owned())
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
        // A helper of a phase agent serves the same attempt, though it does
        // not complete the phase.
        spec.workflow = Agent::assignment(&caller)
            .and_then(|spec| spec.workflow)
            .map(|binding| Binding {
                executor: false,
                ..binding
            });
        let assignment = Delivery::new(
            incoming("assignment", &task, sources::PARENT).map_err(tool_error)?,
            sources::PARENT,
        );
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
        Ok(outcome.with_result(result).with_append(child.creation))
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
        if state.awaited.iter().any(|awaited| !awaited.answered) {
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
