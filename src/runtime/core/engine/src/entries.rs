//! The entries the engine writes: their kinds, ids, metadata and bodies.
//!
//! | kind        | id                         | answers              |
//! |-------------|----------------------------|----------------------|
//! | `spec`      | `spec`                     |                      |
//! | `launch`    | `launch`                   |                      |
//! | `chat`      | `chat:<update>`            |                      |
//! | `message`   | the message id             | `call:` or `pending:`|
//! | `call`      | `call:<call id>`           |                      |
//! | `effect`    | `effect:<call id>:<n>`     |                      |
//! | `pending`   | `pending:<handle>`         |                      |
//! | `model`     | `model:<invocation>`       |                      |
//! | `model.end` | `model:<invocation>:end`   | `model:<invocation>` |
//! | `output`    | `output:<invocation>:<n>`  |                      |
//! | `status`    | `status:<n>`, `status:end` |                      |
//! | `control`   | `control:<request>`        |                      |
//! | `checkpoint`| `checkpoint:<n>`           |                      |
//! | `phase`     | `phase:<phase>:<n>:<event>`|                      |
//! | `finished`  | `finished`                 |                      |
//!
//! `status:end` is the one terminal status of an agent or a workflow run:
//! completed, failed or cancelled. The message `return:<child>` tells the
//! conversation a child returns to how it ended, answering its
//! `pending:<child>`. A workflow run's ledger holds `phase` entries (entered,
//! invoked and completed, per attempt) and `finished`; steering copies to its
//! phase agents are `steer:<run>:<epoch>`, and messages between agents are
//! `agent-message:<digest>`.
//!
//! An `effect` is something a call did, normalized (a file change, a
//! command run, a plan update), landing with the call's result. Its body is
//! the `contracts::model::ToolEffect`, and its metadata names the call
//! (`call_id`), the tool and the effect's `type`.
//!
//! Messages the engine writes have ids `reply:<invocation>` (a reply, or a
//! partial one sealed as interrupted), `result:<call id>` (one per call,
//! answering its claim when it ran) and `notice:...`: `notice:recovery:<invocation>`
//! before an in-turn retry, `notice:status:<n>` with a `retry` or `blocked`
//! status, `notice:yield:<position>` in older logs,
//! `notice:interrupted:<position>` after a recovery, `notice:usage:<position>`
//! for context usage and `notice:evidence:<invocation>` when optional
//! evidence selection fails. Notices to a supervisor are
//! `report:recovery:...` and `report:blocked:...`. An invocation is named by
//! the position its `model` entry holds.
//!
//! A `model` entry with a `purpose` audits a request that is not one of the
//! conversation's own: `summary` for a checkpoint's summary, and `evidence`
//! for the evidence selection of summary `<invocation>`, filed as
//! `model:<invocation>:evidence`. Neither consumes input.

use serde::Serialize;
use serde_json::{Map, Value, json};
use syzygy_runtime_contracts::model::AgentRoute;
use syzygy_runtime_contracts::{
    MessageDirection, OutputChannel,
    model::{Part, ToolEffect},
    session::SessionMessage,
};
use syzygy_runtime_storage::{CONVERSATION, Entry, NewEntry};

use crate::{
    Error,
    files::FILE_KEY,
    read::{Awaiting, CallStart, RequestEnd, RequestStart},
};

/// The kinds of entry the engine writes.
pub mod kinds {
    pub const MESSAGE: &str = "message";
    pub const CALL: &str = "call";
    /// Something a call did, normalized, beside the call's result.
    pub const EFFECT: &str = "effect";
    pub const PENDING: &str = "pending";
    pub const MODEL: &str = "model";
    pub const MODEL_END: &str = "model.end";
    pub const OUTPUT: &str = "output";
    pub const STATUS: &str = "status";
    pub const CONTROL: &str = "control";
    pub const CHAT: &str = "chat";
    pub const SPEC: &str = "spec";
    pub const LAUNCH: &str = "launch";
    pub const CHECKPOINT: &str = "checkpoint";
    /// A workflow phase attempt entered, invoked or completed.
    pub const PHASE: &str = "phase";
    /// A workflow run's outcome.
    pub const FINISHED: &str = "finished";
    /// Input a host marked consumed without a model request.
    pub const ACKNOWLEDGED: &str = "acknowledged";
    /// A job handed off, its start and its end.
    pub const JOB: &str = "job";
    pub const JOB_STARTED: &str = "job.started";
    pub const JOB_FINISHED: &str = "job.finished";
    /// A deleted conversation tree's record, which outlives the tree.
    pub const DELETED: &str = "deleted";
}

/// Message sources, recorded in each message entry's `source` metadata.
pub mod sources {
    /// The person driving the conversation. Only operator input steers.
    pub const OPERATOR: &str = "operator";
    pub const TOOL: &str = "tool";
    pub const MODEL: &str = "model";
    /// The engine's own notices.
    pub const RUNTIME: &str = "runtime";
    /// A notice about a child conversation, delivered to its supervisor.
    pub const CHILD: &str = "child";
    /// What the conversation that spawned an agent tells it, such as its
    /// assignment.
    pub const PARENT: &str = "parent";
    /// A message from another agent.
    pub const AGENT: &str = "agent_message";
    pub const FEED: &str = "feed_event";
}

use kinds::*;

/// Id prefixes the engine writes under. Hosts may not deliver messages with
/// them.
const RESERVED: [&str; 20] = [
    "feed:",
    "call:",
    "effect:",
    "pending:",
    "model:",
    "output:",
    "status:",
    "control:",
    "chat:",
    "reply:",
    "result:",
    "notice:",
    "report:",
    "checkpoint:",
    "return:",
    "phase:",
    "steer:",
    "agent-message:",
    "acknowledged:",
    "spec:",
];

pub(crate) fn reserved(id: &str) -> bool {
    RESERVED.iter().any(|prefix| id.starts_with(prefix))
        || [SPEC, LAUNCH, CONVERSATION, FINISHED].contains(&id)
}

/// The ids the engine gives what it writes, for hosts that read them back.
pub mod ids {
    /// The prefix of the notice a recovery writes after sealing a dead
    /// turn's work. Results recorded before it never wake the conversation.
    pub const INTERRUPTED: &str = "notice:interrupted:";

    /// Additional model context appended with a tool result, distinct from
    /// a scheduled prompt or other delivery that starts its own turn.
    pub const TOOL_CONTEXT: &str = "context-";

    /// The one terminal status of an agent or a workflow run.
    pub const END: &str = "status:end";

    /// The terminal status of an agent's `term`: [`END`] for its first, and
    /// one of its own for each revisit that bound it again.
    pub fn end(term: u64) -> String {
        if term <= 1 {
            END.to_owned()
        } else {
            format!("{END}:{term}")
        }
    }

    /// The handle a conversation awaits an agent's `term` under: its id for
    /// the first, and the id with the term for each later one.
    pub fn handle(agent: &str, term: u64) -> String {
        if term <= 1 {
            agent.to_owned()
        } else {
            format!("{agent}#{term}")
        }
    }

    /// An invocation is named by the position its `model` entry holds.
    pub fn invocation(position: u64) -> String {
        position.to_string()
    }

    /// The position of an invocation's `model` entry.
    pub fn invocation_position(invocation: &str) -> Option<u64> {
        invocation.parse().ok()
    }

    /// A model request's start; its end is [`model_end`].
    pub fn model(invocation: &str) -> String {
        format!("model:{invocation}")
    }

    pub fn model_end(invocation: &str) -> String {
        format!("model:{invocation}:end")
    }

    /// The reply an invocation wrote, or the partial one sealed when it was
    /// interrupted.
    pub fn reply(invocation: &str) -> String {
        format!("reply:{invocation}")
    }

    /// The one result of a call.
    pub fn result(call_id: &str) -> String {
        format!("result:{call_id}")
    }

    /// A call's claim, written just before it runs.
    pub fn call(call_id: &str) -> String {
        format!("call:{call_id}")
    }

    pub fn intent(call_id: &str) -> String {
        format!("intent:{call_id}")
    }

    /// The `n`th thing a call did, counting from one.
    pub fn effect(call_id: &str, n: usize) -> String {
        format!("effect:{call_id}:{n}")
    }

    /// An asynchronous return the conversation awaits.
    pub fn pending(handle: &str) -> String {
        format!("pending:{handle}")
    }

    /// The handle a [`pending`] id names.
    pub fn pending_handle(id: &str) -> Option<&str> {
        id.strip_prefix("pending:")
    }

    /// The message that tells a conversation how its child ended.
    pub fn returned(child: &str) -> String {
        format!("return:{child}")
    }

    /// The handle a [`returned`] id names.
    pub fn returned_handle(id: &str) -> Option<&str> {
        id.strip_prefix("return:")
    }
}

pub(crate) use ids::{
    INTERRUPTED as RECOVERED, call as call_id, end as end_id, handle as agent_handle,
    pending as pending_id, reply as reply_id, result as result_id, returned as return_id,
};

/// The key of a tool result's structured result that holds the parts the
/// model reads after its text.
pub(crate) const PARTS: &str = "parts";

pub(crate) fn hold_key(workspace: &str, conversation: &str) -> String {
    format!("turn:{workspace}:{conversation}")
}

/// A message as the log holds it.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct StoredMessage {
    /// The message at its log position.
    pub message: SessionMessage,
    /// Opaque host data delivered with the message.
    pub data: Value,
    pub source: String,
    pub actor: Option<String>,
    /// Whether the message makes its conversation runnable.
    pub wake: bool,
    /// The `call:` or `pending:` entry it answers.
    pub answers: Option<String>,
}

impl StoredMessage {
    /// Routing is trusted delivery metadata, never inferred from the message text.
    pub(crate) fn agent_route(&self) -> Option<AgentRoute<'_>> {
        match self.source.as_str() {
            crate::sources::AGENT | crate::sources::PARENT => AgentRoute::read(&self.data),
            crate::sources::CHILD => AgentRoute::from_fields(self.message.content().result()?),
            _ => None,
        }
    }
    pub(crate) fn bind_legacy_assignment(
        &mut self,
        binding: &crate::configuration::ProviderBinding,
    ) {
        if self.agent_route().is_some_and(AgentRoute::encrypted) {
            AgentRoute::bind_legacy(&mut self.data, binding);
        }
    }
    /// Keep malformed opaque deliveries redacted even when their address is missing.
    pub fn encrypted_assignment(&self) -> Option<(&str, &str)> {
        let route = self.agent_route().filter(|r| r.encrypted())?;
        Some(route.endpoints().unwrap_or(("unknown", "unknown")))
    }

    /// The message a `message` entry holds, such as one read with
    /// `Engine::entries` or seen as it landed.
    pub fn read(entry: &Entry) -> Result<Self, Error> {
        let message = entry.body.get("message").cloned().ok_or_else(|| {
            Error::Invalid(format!("message entry {:?} has no message", entry.id))
        })?;
        let message: SessionMessage = serde_json::from_value(message).map_err(|error| {
            Error::Invalid(format!("unreadable message {:?}: {error}", entry.id))
        })?;
        let metadata = |key: &str| entry.metadata.get(key).cloned();
        Ok(Self {
            message: message.at(entry.position),
            data: entry.body.get("data").cloned().unwrap_or(Value::Null),
            source: metadata("source").unwrap_or_default(),
            actor: metadata("actor"),
            wake: metadata("wake").as_deref() == Some("true"),
            answers: entry.answers.clone(),
        })
    }

    pub fn position(&self) -> u64 {
        self.message.position()
    }

    pub fn id(&self) -> &str {
        self.message.message_id()
    }

    pub fn incoming(&self) -> bool {
        self.message.direction() == MessageDirection::Incoming
    }

    /// The handle of the awaited return this message answers, if it
    /// answers one.
    pub fn answered(&self) -> Option<&str> {
        ids::pending_handle(self.answers.as_deref()?)
    }

    pub fn outgoing(&self) -> bool {
        self.message.direction() == MessageDirection::Outgoing
    }

    /// The background task whose end this message reports.
    pub(crate) fn job_wakeup(&self) -> Option<&str> {
        job_wakeup(&self.source, self.message.direction(), &self.data)
    }

    /// The background task this message has news of: its end, or an event a
    /// monitor saw.
    pub(crate) fn task_news(&self) -> Option<&str> {
        self.job_wakeup().or_else(|| {
            let event = self.data.get("monitor_event")?.as_str()?;
            (self.source == sources::TOOL).then_some(event)
        })
    }

    /// A field of the content's structured result.
    pub fn result(&self, key: &str) -> Option<&Value> {
        self.message.content().result()?.get(key)
    }

    /// The parts a tool result keeps for the model after its text, such as
    /// images. Parts that do not read as parts are left out.
    pub fn parts(&self) -> Vec<Part> {
        self.result(PARTS)
            .and_then(|parts| serde_json::from_value(parts.clone()).ok())
            .unwrap_or_default()
    }

    /// Whether this message wakes its conversation and was sent by the
    /// operator, so it steers a running model request.
    pub fn steers(&self) -> bool {
        self.incoming() && self.wake && self.source == sources::OPERATOR
    }

    /// An outgoing message sealed before its model request completed.
    pub fn interrupted(&self) -> bool {
        self.result("interrupted").and_then(Value::as_bool) == Some(true)
    }
}

/// The task whose end a tool's instruction reports. It wakes the conversation
/// though it is no input: the profile tells the model of the job's end. Only
/// a tool's delivery counts, never text in an operator's message.
pub(crate) fn job_wakeup<'a>(
    source: &str,
    direction: MessageDirection,
    data: &'a Value,
) -> Option<&'a str> {
    if source != sources::TOOL || direction != MessageDirection::Instruction {
        return None;
    }
    data.get("job_wakeup")?.as_str()
}

/// How a message entry is filed.
pub(crate) struct Meta<'a> {
    pub source: &'a str,
    pub actor: Option<&'a str>,
    pub wake: bool,
    pub answers: Option<String>,
}

/// The entry for a message. Its position is the entry's, so the body leaves
/// it out and a repeated delivery is the same entry.
pub(crate) fn message(
    message: &SessionMessage,
    data: &Value,
    meta: Meta<'_>,
) -> Result<NewEntry, Error> {
    let mut body = serde_json::to_value(message)
        .map_err(|error| Error::Invalid(format!("unserializable message: {error}")))?;
    if let Value::Object(fields) = &mut body {
        fields.remove("position");
    }
    let mut entry = NewEntry::new(
        message.message_id(),
        MESSAGE,
        json!({"message": body, "data": data}),
    )
    .with("direction", message.direction().as_str())
    .with("source", meta.source);
    if let Some(actor) = meta.actor {
        entry = entry.with("actor", actor);
    }
    if meta.wake {
        entry = entry.with("wake", "true");
    }
    // Each file the message refers to marks the entry, so removing a
    // conversation can tell which files nothing refers to any more.
    let parts = message
        .content()
        .result()
        .and_then(|result| result.get(PARTS))
        .and_then(|parts| serde_json::from_value::<Vec<Part>>(parts.clone()).ok());
    for part in parts.into_iter().flatten() {
        if let Part::File(file) = part {
            entry = entry.with(format!("{FILE_KEY}{}", file.sha256), "1");
        }
    }
    // Large tool output lives beside the log as well, but must not be
    // projected as an inline attachment on every subsequent model request.
    if let Some(artifacts) = message
        .content()
        .result()
        .and_then(|result| result.get(crate::files::ARTIFACTS))
        .and_then(Value::as_array)
    {
        for item in artifacts {
            if let Ok(file) =
                serde_json::from_value::<syzygy_runtime_contracts::model::FileRef>(item.clone())
            {
                entry = entry.with(format!("{FILE_KEY}{}", file.sha256), "1");
            }
        }
    }
    entry.answers = meta.answers;
    Ok(entry)
}

fn body<T: Serialize>(value: &T) -> Value {
    serde_json::to_value(value).unwrap_or(Value::Null)
}

pub(crate) fn model_start(start: &RequestStart) -> NewEntry {
    let entry = NewEntry::new(ids::model(&start.invocation), MODEL, body(start))
        .with("profile", start.profile.as_str())
        .with("invocation", start.invocation.as_str());
    match &start.purpose {
        Some(purpose) => entry.with("purpose", purpose.as_str()),
        None => entry,
    }
}

pub(crate) fn model_end(end: &RequestEnd) -> NewEntry {
    NewEntry::new(ids::model_end(&end.invocation), MODEL_END, body(end))
        .answering(ids::model(&end.invocation))
        .with("outcome", end.outcome.as_str())
}

/// Streamed output that became durable before its reply.
pub(crate) fn output(
    invocation: &str,
    n: usize,
    channel: OutputChannel,
    offset: usize,
    text: &str,
) -> NewEntry {
    let body = json!({"invocation": invocation, "channel": channel.as_str(), "offset": offset, "text": text});
    NewEntry::new(format!("output:{invocation}:{n}"), OUTPUT, body).with("invocation", invocation)
}

/// A call claimed just before it runs.
pub(crate) fn call(start: &CallStart) -> NewEntry {
    NewEntry::new(call_id(&start.call_id), CALL, body(start)).with("tool", start.tool.as_str())
}

/// The `n`th thing a call did. It answers nothing, so the call's claim
/// stays open until its result lands.
pub(crate) fn effect(call_id: &str, tool: &str, n: usize, effect: &ToolEffect) -> NewEntry {
    NewEntry::new(ids::effect(call_id, n), EFFECT, body(effect))
        .with("call_id", call_id)
        .with("tool", tool)
        .with("type", effect.name())
}

/// Something a call did, as the log holds it beside the call's result.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct StoredEffect {
    /// The entry's position in its conversation.
    pub position: u64,
    pub call_id: String,
    pub tool: String,
    pub effect: ToolEffect,
}

impl StoredEffect {
    /// The effect an `effect` entry holds, such as one read with
    /// `Engine::entries` or seen as it landed.
    pub fn read(entry: &Entry) -> Result<Self, Error> {
        if entry.kind != EFFECT {
            return Err(Error::Invalid(format!(
                "entry {:?} is not an effect",
                entry.id
            )));
        }
        let effect = serde_json::from_value(entry.body.clone()).map_err(|error| {
            Error::Invalid(format!("unreadable effect {:?}: {error}", entry.id))
        })?;
        let metadata = |key: &str| entry.metadata.get(key).cloned().unwrap_or_default();
        Ok(Self {
            position: entry.position,
            call_id: metadata("call_id"),
            tool: metadata("tool"),
            effect,
        })
    }
}

/// An asynchronous return the conversation awaits.
pub(crate) fn pending(awaiting: &Awaiting) -> NewEntry {
    NewEntry::new(pending_id(&awaiting.handle), PENDING, body(awaiting))
        .with("kind", awaiting.kind.as_str())
        .with("tool", awaiting.tool.as_deref().unwrap_or_default())
}

/// A lifecycle or scheduling fact. Its body has a `state`; the newest
/// status is the current one.
pub(crate) fn status(n: usize, body: Value) -> NewEntry {
    let state = body
        .get("state")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    NewEntry::new(format!("status:{n}"), STATUS, body).with("state", state)
}

pub(crate) fn control(request: &str, action: &str, body: Value) -> NewEntry {
    NewEntry::new(format!("control:{request}"), CONTROL, body).with("action", action)
}

pub(crate) fn chat(update: &str, changes: Map<String, Value>) -> NewEntry {
    NewEntry::new(format!("chat:{update}"), CHAT, Value::Object(changes))
}

/// A context checkpoint: the summary that stands in for what it retired.
pub(crate) fn checkpoint(checkpoint: &crate::CompactionCheckpoint) -> NewEntry {
    NewEntry::new(
        format!("checkpoint:{}", checkpoint.n),
        CHECKPOINT,
        body(checkpoint),
    )
    .with("invocation", checkpoint.invocation.as_str())
}
