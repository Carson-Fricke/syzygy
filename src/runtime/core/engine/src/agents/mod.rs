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
//! ([`SpawnTool`], [`DelegateTool`], [`CompleteTool`], [`AskTool`],
//! [`MessageTool`]) and supplies roles, prompts, contracts and policy through its `Host` hooks.

mod lifecycle;
mod messages;
mod spawn;
mod tools;

use std::{collections::BTreeMap, sync::Arc};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use syzygy_runtime_contracts::{
    MessageDirection,
    session::{MessageContent, SessionMessage},
};
use syzygy_runtime_storage::{CONVERSATION, LogError, Query, Write};
use syzygy_subagent_tree::subtree_order;

use crate::{
    Agent, Conversation, Delivery, Engine, Error, Kind,
    admission::Admission,
    entries::{self, agent_handle, end_id},
    read::{Awaiting, Fact},
    state,
};

pub(crate) use lifecycle::*;
pub(crate) use messages::*;
pub(crate) use spawn::*;
pub(crate) use tools::*;
pub use tools::{
    AskTool, CompleteTool, DelegateModel, DelegateTool, Delegation, MessageTool, SpawnTool,
};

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
            task: false,
            delegate_version: None,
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

/// An incoming message with no structured result.
pub(crate) fn incoming(id: &str, text: &str, source: &str) -> Result<SessionMessage, Error> {
    incoming_result(id, text, source, None)
}

pub(crate) fn incoming_result(
    id: &str,
    text: &str,
    source: &str,
    result: Option<serde_json::Map<String, Value>>,
) -> Result<SessionMessage, Error> {
    let content = MessageContent::new(text, source, None, result, Vec::new())?;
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
    engine
        .child_ids(parent)?
        .into_iter()
        .map(|id| engine.conversation(&id))
        .collect()
}

impl Child {
    fn reopen(&mut self, engine: &Engine, agent: &Conversation) -> Result<String, Error> {
        let mut created = std::mem::take(&mut self.creation.entries).into_iter();
        let spec = created
            .nth(1)
            .ok_or_else(|| Error::Invalid("missing child spec".into()))?;
        self.creation = rebind(engine, agent, spec.body, created.collect())?;
        Ok(agent_handle(&agent.id, agent.term + 1))
    }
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
            Some(agent) => child.reopen(self, agent)?,
            None => child.id.clone(),
        };
        let pending = entries::pending(&Awaiting {
            detail: json!({"role": child.role}),
            ..Awaiting::new(handle, Kind::Agent.as_str())
        });
        let member = tools::member_append(
            &caller,
            &child.id,
            &child.role,
            ended.as_ref().map_or(1, |c| c.term + 1),
        );
        let mut pending = vec![pending];
        let mut writes = vec![Write {
            conversation: &child.id,
            after: None,
            entries: &child.creation.entries,
        }];
        if let Some(note) = &member {
            if note.conversation == child.returns_to {
                pending.extend_from_slice(&note.entries)
            } else {
                writes.push(Write {
                    conversation: &note.conversation,
                    after: None,
                    entries: &note.entries,
                })
            }
        }
        writes.push(Write {
            conversation: &child.returns_to,
            after: None,
            entries: &pending,
        });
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
        for id in self.execution_tree(root)? {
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

    pub(crate) fn accepts_agent(&self, conversation: &Conversation) -> Result<bool, Error> {
        let agent = self.bound_agent(conversation)?;
        Admission::default().accepts(self, conversation, &agent)
    }

    fn live_agent(&self, conversation: &Conversation) -> Result<Agent, Error> {
        let mut agent = self.bound_agent(conversation)?;
        agent.budget_spent = spent(self, &conversation.id)?;
        Ok(agent)
    }

    fn bound_agent(&self, conversation: &Conversation) -> Result<Agent, Error> {
        let id = &conversation.id;
        let state = state::local(self, id)?;
        let mut agent = match conversation.kind {
            Kind::Workflow => return Err(Error::NotFound(format!("agent {id:?}"))),
            Kind::Agent => Agent::assignment(conversation)
                .ok_or_else(|| Error::Invalid("missing agent assignment".into()))?,
            Kind::Chat => Agent::bind(self.configuration_at(id, u64::MAX)?.config),
        };
        if conversation.kind == Kind::Agent && state.configuration_term == Some(conversation.term) {
            agent.config = self.configuration_at(id, u64::MAX)?.config;
        }
        agent.id = id.clone();
        agent.status = lifecycle_of(&state);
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
