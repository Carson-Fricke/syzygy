use std::collections::{HashMap, HashSet};

use serde_json::Value;
use syzygy_runtime_contracts::ToolCorrelation;
use syzygy_runtime_storage::{Appended, CONVERSATION, Log, Metadata, NewEntry, Query, Write};

use crate::{
    Body, Error, Event, Incoming, Item, Message, ModelItem, ModelReply, Outgoing, Provider, Record,
    RequestOptions, RunOutcome, Source, ToolOutput, ToolResult, TurnHost,
    step::{Response, respond},
};

/// The log workspace `Timeline::new` keeps chats in.
pub const WORKSPACE: &str = "syzygy";

const PAGE_SIZE: usize = 128;
const MAX_MODEL_STEPS: usize = 32;
/// The model-visible result of a call the host stopped before it started.
const NOT_RUN: &str = "Not run: the user stopped the turn before this tool started.";

pub struct Timeline<S> {
    store: S,
    workspace: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Status {
    Empty,
    Runnable,
    Complete,
    Uncertain { call_id: String },
}

impl<S: Log> Timeline<S> {
    /// A timeline over the chats in the log's `WORKSPACE`.
    pub fn new(store: S) -> Self {
        Self::in_workspace(store, WORKSPACE)
    }

    pub fn in_workspace(store: S, workspace: impl Into<String>) -> Self {
        Self {
            store,
            workspace: workspace.into(),
        }
    }

    /// Every chat with at least one item, in name order.
    pub fn chats(&self) -> Result<Vec<String>, Error> {
        let mut chats: Vec<String> = self
            .store
            .read(&Query::workspace(&self.workspace).kinds(&[CONVERSATION]))?
            .into_iter()
            .filter(|entry| entry.parent().is_none())
            .map(|entry| entry.conversation)
            .collect();
        chats.sort();
        Ok(chats)
    }

    /// Up to `limit` items after the `after` position, oldest first.
    pub fn records(&self, chat: &str, after: u64, limit: usize) -> Result<Vec<Record>, Error> {
        self.store
            .read(
                &Query::conversation(&self.workspace, chat)
                    .after(after.max(1))
                    .limit(limit),
            )?
            .into_iter()
            .map(Record::try_from)
            .collect()
    }

    pub fn binding(&self, chat: &str) -> Result<Option<Value>, Error> {
        Ok(
            match self.records(chat, 0, 1)?.pop().map(|record| record.item) {
                Some(Item::Event(Event::Bound { binding })) => Some(binding),
                _ => None,
            },
        )
    }

    /// Bind credential-free host settings before the first turn. Binding the
    /// same settings again succeeds; different settings conflict.
    pub fn bind(&mut self, chat: &str, binding: &Value) -> Result<(), Error> {
        let mut state = self.load(chat)?;
        match &state.binding {
            Some(existing) if existing == binding => Ok(()),
            Some(_) => Err(Error::Conflict),
            None => {
                let bound = Event::Bound {
                    binding: binding.clone(),
                };
                self.write(chat, &mut state, Item::Event(bound))
            }
        }
    }

    pub fn status(&self, chat: &str) -> Result<Status, Error> {
        let state = self.load(chat)?;
        Ok(match state.next() {
            Next::Empty => Status::Empty,
            Next::Complete => Status::Complete,
            Next::Uncertain(call_id) => Status::Uncertain {
                call_id: call_id.to_owned(),
            },
            Next::Model | Next::Tool(_) => Status::Runnable,
        })
    }

    /// Accept operator input. The same turn identity and text returns the
    /// original sequence, even if a worker has already advanced that turn.
    pub fn start(&mut self, chat: &str, turn_id: &str, text: &str) -> Result<u64, Error> {
        require_id(turn_id)?;
        if text.trim().is_empty() {
            return Err(Error::Invalid("user input is empty".into()));
        }
        let mut state = self.load(chat)?;
        if let Some(sequence) = state.input_sequence(turn_id, text)? {
            return Ok(sequence);
        }
        let input = Message {
            id: turn_id.to_owned(),
            body: Body::Incoming(Incoming {
                source: Source::Operator,
                text: text.to_owned(),
                answers: None,
            }),
        };
        self.write(chat, &mut state, Item::Message(input))?;
        Ok(state.sequence)
    }

    /// Resume from the last durable transition. Every model request carries
    /// `options`. The host executes a call only after this session committed
    /// its claim. Transient provider failures are retried under the session
    /// recovery policy. When the host asks to stop, the turn records the output
    /// streamed so far and ends.
    pub fn run(
        &mut self,
        chat: &str,
        provider: &dyn Provider,
        options: &RequestOptions,
        host: &mut dyn TurnHost,
    ) -> Result<RunOutcome, Error> {
        let mut state = self.load(chat)?;
        let mut model_steps = 0;
        loop {
            let next = state.next();
            if matches!(next, Next::Model | Next::Tool(_)) && host.stop_requested() {
                self.stop(chat, &mut state, String::new())?;
                return Ok(RunOutcome::Stopped);
            }
            match next {
                Next::Empty => return Err(Error::Invalid("no user turn to run".into())),
                Next::Complete => return Ok(RunOutcome::Complete),
                Next::Uncertain(call_id) => {
                    return Ok(RunOutcome::Uncertain {
                        call_id: call_id.to_owned(),
                    });
                }
                Next::Model => {
                    if model_steps >= MAX_MODEL_STEPS {
                        return Err(Error::StepLimit);
                    }
                    model_steps += 1;
                    match respond(provider, options, &state.model, host)? {
                        Response::Completed(reply) => {
                            let message = Message {
                                id: format!("reply:{}", reply.id),
                                body: Body::Outgoing(Outgoing::Complete(reply)),
                            };
                            self.write(chat, &mut state, Item::Message(message))?;
                        }
                        Response::Stopped(text) => {
                            self.stop(chat, &mut state, text)?;
                            return Ok(RunOutcome::Stopped);
                        }
                    }
                }
                Next::Tool(call) => {
                    let call = call.clone();
                    let claim = Item::Event(Event::Started {
                        call_id: call.call_id.clone(),
                    });
                    if !self.append(chat, &mut state, claim)?.new {
                        // An earlier attempt may have claimed and run this call.
                        return Ok(RunOutcome::Uncertain {
                            call_id: call.call_id,
                        });
                    }
                    let Ok(output) = host.execute(&call) else {
                        return Ok(RunOutcome::Uncertain {
                            call_id: call.call_id,
                        });
                    };
                    let result = state.result(&call.call_id, output)?;
                    self.write(chat, &mut state, Item::Message(result))?;
                }
            }
        }
    }

    /// Settle a claimed invocation using its externally established outcome.
    /// The caller must coordinate with any live executor and must not run the
    /// operation again to discover its result.
    pub fn resolve(&mut self, chat: &str, call_id: &str, output: ToolOutput) -> Result<(), Error> {
        let mut state = self.load(chat)?;
        let result = state.result(call_id, output)?;
        if state.settled(&result)? {
            return Ok(());
        }
        self.write(chat, &mut state, Item::Message(result))
    }

    /// End the turn with the text streamed so far. Calls that never started
    /// count as not run.
    fn stop(&mut self, chat: &str, state: &mut State, text: String) -> Result<(), Error> {
        let stopped = Message {
            id: format!("stopped:{}", state.turn),
            body: Body::Outgoing(Outgoing::Interrupted { text }),
        };
        self.write(chat, state, Item::Message(stopped))
    }

    fn load(&self, chat: &str) -> Result<State, Error> {
        require_id(chat)?;
        let mut state = State::default();
        let created = self
            .store
            .read(&Query::conversation(&self.workspace, chat).before(2))?;
        match created.first() {
            None => return Ok(state),
            Some(entry) if entry.kind == CONVERSATION => state.sequence = 1,
            Some(_) => {
                return Err(Error::Invalid(
                    "a chat's log does not start by creating its conversation".into(),
                ));
            }
        }
        loop {
            let page = self.records(chat, state.sequence, PAGE_SIZE)?;
            let count = page.len();
            for record in page {
                if state.sequence.checked_add(1) != Some(record.sequence) {
                    return Err(Error::Invalid(
                        "non-contiguous conversation timeline".into(),
                    ));
                }
                state.apply(record.item)?;
            }
            if count < PAGE_SIZE {
                return Ok(state);
            }
        }
    }

    /// Append an item this session decided on and check it landed next.
    fn write(&mut self, chat: &str, state: &mut State, item: Item) -> Result<(), Error> {
        self.append(chat, state, item).map(|_| ())
    }

    /// Append `item` only if nothing landed since `state` was read, so two
    /// sessions can never interleave a turn.
    fn append(&mut self, chat: &str, state: &mut State, item: Item) -> Result<Appended, Error> {
        let mut entries = Vec::with_capacity(2);
        let after = state.sequence;
        if after == 0 {
            // A chat's first item also creates its conversation.
            entries.push(NewEntry::conversation(None, Metadata::new()));
            state.sequence = 1;
        }
        entries.push(item.entry()?);
        state.apply(item)?;
        let appended = self.store.append(
            &self.workspace,
            &[Write {
                conversation: chat,
                after: Some(after),
                entries: &entries,
            }],
        )?;
        let landed = appended
            .last()
            .copied()
            .ok_or_else(|| Error::Invalid("store acknowledged no entries".into()))?;
        if landed.position != state.sequence {
            return Err(Error::Invalid(
                "store acknowledged a different timeline position".into(),
            ));
        }
        Ok(landed)
    }
}

enum Next<'a> {
    Empty,
    Complete,
    Model,
    Tool(&'a crate::ToolCall),
    Uncertain(&'a str),
}

#[derive(Default)]
struct State {
    sequence: u64,
    binding: Option<Value>,
    /// The operator message that started the current turn.
    turn: String,
    model: Vec<ModelItem>,
    /// Each operator input by turn identity: its sequence and text.
    inputs: HashMap<String, (u64, String)>,
    /// How a result answers each requested call.
    requests: HashMap<String, ToolCorrelation>,
    reply_ids: HashSet<String>,
    claimed: Option<String>,
    /// The host stopped the current turn.
    stopped: bool,
}

impl State {
    fn input_sequence(&self, id: &str, text: &str) -> Result<Option<u64>, Error> {
        match self.inputs.get(id) {
            Some((sequence, saved)) if saved == text => Ok(Some(*sequence)),
            Some(_) => Err(Error::Conflict),
            None => Ok(None),
        }
    }

    fn next(&self) -> Next<'_> {
        if let Some(claim) = &self.claimed {
            return Next::Uncertain(claim);
        }
        if self.stopped {
            return Next::Complete;
        }
        match self.model.last() {
            None => Next::Empty,
            Some(ModelItem::User(_) | ModelItem::Developer(_)) => Next::Model,
            Some(ModelItem::Assistant { reply, results }) => {
                if reply.calls.is_empty() {
                    Next::Complete
                } else if let Some(call) = reply.calls.get(results.len()) {
                    Next::Tool(call)
                } else {
                    Next::Model
                }
            }
        }
    }

    /// The message that records `output` as the answer to `call_id`.
    fn result(&self, call_id: &str, output: ToolOutput) -> Result<Message, Error> {
        let answers = self
            .requests
            .get(call_id)
            .cloned()
            .ok_or_else(|| Error::Invalid(format!("no requested call {call_id:?}")))?;
        // No host produces multi-part output yet; keep its JSON if one does.
        let text = match output {
            ToolOutput::Text(text) => text,
            ToolOutput::Content(parts) => Value::Array(parts).to_string(),
        };
        Ok(Message {
            id: format!("result:{call_id}"),
            body: Body::Incoming(Incoming {
                source: Source::Tool,
                text,
                answers: Some(answers),
            }),
        })
    }

    /// Whether this result is already recorded. A different recorded result
    /// for the same call conflicts.
    fn settled(&self, result: &Message) -> Result<bool, Error> {
        let Body::Incoming(Incoming {
            text,
            answers: Some(answers),
            ..
        }) = &result.body
        else {
            return Ok(false);
        };
        let recorded = self
            .model
            .iter()
            .filter_map(|item| match item {
                ModelItem::Assistant { results, .. } => Some(results.as_slice()),
                ModelItem::User(_) | ModelItem::Developer(_) => None,
            })
            .flatten()
            .find(|recorded| recorded.call_id == answers.request_id);
        match recorded {
            Some(ToolResult {
                output: ToolOutput::Text(saved),
                ..
            }) if saved == text => Ok(true),
            Some(_) => Err(Error::Conflict),
            None => Ok(false),
        }
    }

    fn apply(&mut self, item: Item) -> Result<(), Error> {
        let sequence = self
            .sequence
            .checked_add(1)
            .ok_or_else(|| Error::Invalid("conversation sequence exhausted".into()))?;
        match item {
            Item::Event(Event::Bound { binding }) if self.sequence == 1 => {
                self.binding = Some(binding);
            }
            Item::Message(Message {
                id,
                body:
                    Body::Incoming(Incoming {
                        source: Source::Operator,
                        text,
                        answers: None,
                    }),
            }) => self.begin(id, text, sequence)?,
            Item::Message(Message {
                id,
                body: Body::Outgoing(Outgoing::Complete(reply)),
            }) if matches!(self.next(), Next::Model) => self.add_reply(id, reply)?,
            Item::Event(Event::Started { call_id }) if matches!(self.next(), Next::Tool(call) if call.call_id == call_id) =>
            {
                self.claimed = Some(call_id);
            }
            Item::Message(Message {
                body:
                    Body::Incoming(Incoming {
                        source: Source::Tool,
                        text,
                        answers: Some(answers),
                    }),
                ..
            }) if self.claimed.as_ref() == Some(&answers.request_id)
                && self.requests.get(&answers.request_id) == Some(&answers) =>
            {
                self.settle(answers.request_id, text)?;
            }
            Item::Message(Message {
                id,
                body: Body::Outgoing(Outgoing::Interrupted { text }),
            }) if matches!(self.next(), Next::Model | Next::Tool(_)) => self.interrupt(id, text),
            _ => {
                return Err(Error::Invalid(
                    "entry does not follow the current turn state".into(),
                ));
            }
        }
        self.sequence = sequence;
        Ok(())
    }

    fn begin(&mut self, id: String, text: String, sequence: u64) -> Result<(), Error> {
        require_id(&id)?;
        if !matches!(self.next(), Next::Complete | Next::Empty) {
            return Err(Error::Invalid(
                "finish the pending turn before starting another".into(),
            ));
        }
        if text.trim().is_empty() || self.inputs.contains_key(&id) {
            return Err(Error::Conflict);
        }
        self.inputs.insert(id.clone(), (sequence, text.clone()));
        self.model.push(ModelItem::User(text));
        self.turn = id;
        self.stopped = false;
        Ok(())
    }

    fn add_reply(&mut self, id: String, reply: ModelReply) -> Result<(), Error> {
        require_id(&reply.id)?;
        if !self.reply_ids.insert(reply.id.clone()) {
            return Err(Error::Invalid("provider reused a response identity".into()));
        }
        crate::validate_calls(&reply.calls, self.requests.keys().map(String::as_str))?;
        for call in &reply.calls {
            let answers = ToolCorrelation {
                request_message_id: id.clone(),
                request_id: call.call_id.clone(),
                tool_name: call.name.clone(),
            };
            self.requests.insert(call.call_id.clone(), answers);
        }
        self.model.push(ModelItem::Assistant {
            reply,
            results: Vec::new(),
        });
        Ok(())
    }

    fn settle(&mut self, call_id: String, text: String) -> Result<(), Error> {
        let Some(ModelItem::Assistant { results, .. }) = self.model.last_mut() else {
            return Err(Error::Conflict);
        };
        results.push(ToolResult {
            call_id,
            output: ToolOutput::Text(text),
        });
        self.claimed = None;
        Ok(())
    }

    /// End the turn. Unstarted calls are settled as not run, and streamed text
    /// stays in the history as a plain assistant message without native replay.
    fn interrupt(&mut self, id: String, text: String) {
        if let Some(ModelItem::Assistant { reply, results }) = self.model.last_mut() {
            let unstarted = reply.calls[results.len()..].iter().map(|call| ToolResult {
                call_id: call.call_id.clone(),
                output: ToolOutput::Text(NOT_RUN.into()),
            });
            results.extend(unstarted);
        }
        if !text.is_empty() {
            self.model.push(ModelItem::Assistant {
                reply: ModelReply {
                    id,
                    text,
                    calls: Vec::new(),
                    replay: Value::Null,
                },
                results: Vec::new(),
            });
        }
        self.stopped = true;
    }
}

fn require_id(id: &str) -> Result<(), Error> {
    if id.trim().is_empty() {
        Err(Error::Invalid(
            "conversation identities must be nonempty".into(),
        ))
    } else {
        Ok(())
    }
}
