//! An agent's or a workflow run's state, how it ends, and what it returns to
//! the conversation that awaits it.

use std::sync::Arc;

use serde_json::{Map, Value, json};
use syzygy_runtime_contracts::{
    MessageDirection,
    session::{MessageContent, SessionMessage},
};
use syzygy_runtime_storage::{CONVERSATION, NewEntry, Query};

use super::{CompletionMode, InputKind, Lifecycle};
use crate::{
    Agent, Append, Conversation, Delivery, Engine, Error, Kind,
    entries::{self, Meta, agent_handle, end_id, kinds::*, sources},
    read::Status,
    state::{self, Holdoff, State},
    time,
    turn::{Ended, Turn, blank, continuation_text},
};

const COMPLETION_REQUIRED: &str = "The turn ended without an accepted explicit completion. Use the advertised completion tool through a native tool call. Tool-call markup in answer text does not execute. Retain completed work and submit the current completion contract; do not repeat jobs or other completed mutations.";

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
    if state.cancelled_by_operator {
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
    engine.agent_status(&conversation.id)
}

impl Engine {
    /// Current lifecycle without loading settings, descendants or budget.
    pub fn agent_status(&self, id: &str) -> Result<Lifecycle, Error> {
        let state = state::local(self, id)?;
        let lifecycle = lifecycle_of(&state);
        if state.kind == Some(Kind::Workflow) && lifecycle == Lifecycle::Pending {
            let phases = Query::conversation(self.workspace(), id)
                .kinds(&[PHASE])
                .limit(1);
            if !self.log().read(&phases)?.is_empty() {
                return Ok(Lifecycle::Running);
            }
        }
        Ok(lifecycle)
    }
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
pub(super) fn ended_agent(engine: &Engine, id: &str) -> Result<Option<Conversation>, Error> {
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
        answers: awaited.then(|| pending.clone()),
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
    let mut correlation = None;
    if awaited
        && child.kind == Kind::Agent
        && let Some(entry) = found.iter().find(|entry| entry.id == pending)
    {
        let start: crate::read::Awaiting = serde_json::from_value(entry.body.clone())
            .map_err(|e| Error::Invalid(e.to_string()))?;
        if let (Some(call), Some(tool)) = (&start.call_id, &start.tool) {
            fields.insert("call_id".into(), call.clone().into());
            fields.insert("tool".into(), tool.clone().into());
            for key in [
                "description",
                "workspace",
                "output_file",
                "agent_route",
                "report_format",
            ] {
                if let Some(value) = start.detail.get(key) {
                    fields.insert(key.into(), value.clone());
                }
            }
            if let Some(started) = start.detail.get("started_ms").and_then(Value::as_u64) {
                fields.insert(
                    "duration_ms".into(),
                    engine.now().saturating_sub(started).into(),
                );
            }
            if let Some(request) = start.request_message() {
                correlation = Some(syzygy_runtime_contracts::session::correlation(
                    request, call, tool,
                )?);
                fields.insert("ok".into(), (end == Lifecycle::Completed).into());
            }
        }
    }
    let content = MessageContent::new(text, sources::CHILD, correlation, Some(fields), Vec::new())?;
    let message = SessionMessage::new(id, MessageDirection::Incoming, Arc::new(content), 0)?;
    Ok(Some(Append {
        conversation: to,
        entries: vec![entries::message(&message, &Value::Null, meta)?],
    }))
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
    pub(crate) fn settle_agent(&mut self, state: Arc<State>, ended: Ended) -> Result<Ended, Error> {
        let (engine, id) = (self.engine, &self.conversation.id);
        if ended == Ended::Cancelled {
            // A cancel can land while a call that spawns is running, and the
            // child then lands behind it. Whatever ended this conversation
            // didn't see that child, so it is cancelled here.
            if lifecycle_of(state.refresh(engine, id)?.as_ref()).terminal() {
                engine.cancel_tree(id)?;
            }
            return Ok(ended);
        }
        if !matches!(ended, Ended::Idle | Ended::Completed) {
            return Ok(ended);
        }
        let Some(spec) = Agent::assignment(&self.conversation)
            .filter(|spec| spec.config.spec().completion.is_some())
        else {
            return Ok(ended);
        };
        let state = state.refresh(engine, id)?;
        if ended == Ended::Completed {
            let asked = lifecycle_of(&state) == Lifecycle::NeedsInput;
            return Ok(if asked { Ended::NeedsInput } else { ended });
        }
        match ending(&spec, &state) {
            Some(Ending::Complete(text)) => {
                let mut result = json!({"summary": text});
                // Never substitute zero for unknown provider usage.
                if spec.task
                    && !state.runs.is_empty()
                    && let Some(total) =
                        state
                            .runs
                            .iter()
                            .chain(&state.audits)
                            .try_fold(0u64, |sum, run| {
                                sum.checked_add(
                                    run.end.as_ref()?.1.usage?.normalized()?.total_tokens?,
                                )
                            })
                {
                    result["usage"] = json!({"total_tokens":total,"tool_uses":state.claim_count});
                }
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
