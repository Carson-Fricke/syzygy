//! A conversation's state, read back from its entries.
//!
//! - Consumed input: the `through` of the newest model request.
//! - Pending input: incoming messages that wake the conversation, positioned
//!   after the consumed input and after the newest stop. Results of a batch
//!   that is over (stopped, recovered, or ended by a terminal result) wake
//!   nothing.
//! - Unstarted calls: requests in the newest outgoing reply with neither a
//!   claim nor a result. They run at once, unless a `retry` status written
//!   after the reply holds them off.
//! - Outstanding: claims and pending returns that nothing answers.
//! - A model request is due after a failed one, or when input is pending.
//! - The newest status can hold that work off: `retry` until its time,
//!   `blocked` until new input, `needs_input` until the operator replies.
//!   Input past the input position the status covers lifts it.

use std::{
    collections::{HashMap, HashSet},
    time::SystemTime,
};

use serde_json::Value;
use std::sync::Arc;
use syzygy_runtime_contracts::session::ToolRequest;
use syzygy_runtime_storage::Entry;

use crate::{
    CompactionCheckpoint, Engine, Error,
    entries::{RECOVERED, StoredMessage, kinds::*, sources},
    millis,
    read::{self, Awaiting, CallStart, ControlAction, Fact, RequestEnd, RequestStart, Status},
    time,
};

/// What a conversation is doing, as its log shows it.
#[derive(Clone, Debug, PartialEq)]
pub enum Activity {
    /// Nothing to do until something arrives.
    Idle,
    /// A worker can run it now.
    Runnable,
    /// A model request or tool call is running, or was cut off; the next
    /// turn seals it as interrupted.
    InFlight,
    /// Tool results or asynchronous returns are outstanding.
    Waiting,
    /// An automatic continuation is due at this time.
    Scheduled(SystemTime),
    /// The provider rejected a request, or the context could not be
    /// compacted to fit; new input resumes it.
    Blocked,
    /// It asked the operator and waits for a reply.
    NeedsInput,
    Cancelled,
}

#[derive(Clone)]
pub(crate) struct Run {
    /// Where the `model` entry landed.
    pub position: u64,
    pub start: RequestStart,
    pub end: Option<(u64, RequestEnd)>,
}

#[derive(Clone)]
pub(crate) struct Awaited {
    pub awaiting: Awaiting,
    pub answered: bool,
}

#[derive(Default, Clone)]
pub(crate) struct State {
    /// The newest position in the conversation when it was read, and the id
    /// of the entry there.
    pub newest: u64,
    pub kind: Option<crate::Kind>,
    generation: u64,
    newest_id: String,
    origin: Option<(String, u64)>,
    pub configuration_term: Option<u64>,
    pub last_config_change: u64,
    pub last_permission_change: u64,
    /// History for projection and compaction only. Never schedules a call or wakes a turn.
    pub prefix: std::sync::OnceLock<crate::projection::Prefix>,
    pub messages: Vec<StoredMessage>,
    pub claims: Vec<CallStart>,
    pub awaited: Vec<Awaited>,
    pub runs: Vec<Run>,
    /// Summary and evidence requests: audited, but not the conversation's
    /// own, so they consume no input.
    pub audits: Vec<Run>,
    pub statuses: Vec<(u64, Status)>,
    /// Each control's position and action.
    pub controls: Vec<(u64, ControlAction)>,
    /// Context checkpoints, oldest first.
    pub checkpoints: Vec<CompactionCheckpoint>,
    /// The newest input position a host marked consumed.
    pub acknowledged: u64,
    /// Every pending entry's handle that something answered.
    answered: HashSet<String>,
    // Keep the correlations used by scheduling alongside the facts they index.
    results: HashMap<String, HashSet<String>>,
    terminal: HashSet<String>,
    replies: HashMap<String, u64>,
    last_reply: Option<usize>,
    recovered: u64,
}

/// The entries a state is read from.
const FOLDED: &[&str] = &[
    syzygy_runtime_storage::CONVERSATION,
    crate::configuration::CREATED,
    crate::configuration::CHANGED,
    MESSAGE,
    CALL,
    PENDING,
    MODEL,
    MODEL_END,
    STATUS,
    CONTROL,
    CHECKPOINT,
    ACKNOWLEDGED,
];

/// What a turn does next.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Schedule {
    Recover,
    Calls,
    Model,
    Wait(u64),
    Blocked,
    NeedsInput,
    Waiting,
    Idle,
    Cancelled,
}

pub(crate) enum Holdoff {
    Until(u64),
    Blocked,
    NeedsInput,
}

pub(crate) fn local(engine: &Engine, id: &str) -> Result<Arc<State>, Error> {
    engine
        .0
        .views
        .state
        .read(engine, id, FOLDED, |state, entries, head| {
            for entry in entries {
                if entry.kind == syzygy_runtime_storage::CONVERSATION {
                    state.kind = entry
                        .metadata
                        .get("kind")
                        .and_then(|name| crate::Kind::from_name(name));
                    state.origin = crate::branching::history_source(&entry)?;
                } else {
                    state.apply(&entry)?;
                }
            }
            state.newest = head.position;
            state.newest_id.clone_from(&head.id);
            state.generation = head.generation;
            Ok(())
        })
}

/// Only execution and compaction need the immutable context of a fork.
pub(crate) fn load(engine: &Engine, id: &str) -> Result<Arc<State>, Error> {
    let state = local(engine, id)?;
    if let Some(origin) = &state.origin
        && state.prefix.get().is_none()
    {
        let _ = state.prefix.set(engine.prefix_messages(origin.clone())?);
    }
    Ok(state)
}

impl State {
    pub fn prefix(&self) -> &[StoredMessage] {
        self.prefix.get().map_or(&[], |messages| messages.as_ref())
    }

    pub fn refresh(self: Arc<Self>, engine: &Engine, id: &str) -> Result<Arc<Self>, Error> {
        let (position, generation) = (self.newest, self.generation);
        let last = self.newest_id.clone();
        drop(self);
        let next = load(engine, id)?;
        if next.generation != generation
            || next.newest < position
            || (next.newest == position && next.newest_id != last)
        {
            return Err(Error::Lost);
        }
        Ok(next)
    }

    pub(crate) fn apply(&mut self, entry: &Entry) -> Result<(), Error> {
        let position = entry.position;
        if position > self.newest {
            self.newest = position;
            self.newest_id.clone_from(&entry.id);
        }
        if !FOLDED.contains(&entry.kind.as_str()) {
            return Ok(());
        }
        let Some(fact) = read::decode(entry)? else {
            return Ok(());
        };
        if let Some(handle) = fact.answers() {
            for awaited in &mut self.awaited {
                awaited.answered |= awaited.awaiting.handle == handle;
            }
            self.answered.insert(handle.to_owned());
        }
        match fact {
            Fact::ConfigCreated(c) => self.configuration_term = Some(c.term),
            Fact::ConfigChanged(_) if crate::configuration::permissions_only(entry) => {
                self.last_permission_change = position;
            }
            Fact::ConfigChanged(_) => self.last_config_change = position,
            Fact::CallStarted(call) => self.claims.push(call),
            Fact::Awaiting(awaiting) => self.awaited.push(Awaited {
                answered: self.answered.contains(&awaiting.handle),
                awaiting,
            }),
            Fact::RequestStarted(mut start) => {
                // The durable audit is available separately and is never scheduled.
                start.audit = None;
                let runs = if start.own() {
                    &mut self.runs
                } else {
                    &mut self.audits
                };
                runs.push(Run {
                    position,
                    start,
                    end: None,
                });
            }
            Fact::RequestEnded(end) => {
                let mut runs = self.runs.iter_mut().chain(&mut self.audits).rev();
                if let Some(run) = runs.find(|run| run.start.invocation == end.invocation) {
                    run.end = Some((position, end));
                }
            }
            Fact::Checkpoint(checkpoint) => self.checkpoints.push(checkpoint),
            Fact::Status(status) => self.statuses.push((position, status)),
            Fact::Acknowledged(through) => self.acknowledged = self.acknowledged.max(through),
            Fact::Control(control) => self.controls.push((position, control.action)),
            fact => {
                if let Some(message) = fact.into_message() {
                    if message.outgoing() {
                        self.replies
                            .insert(message.id().to_owned(), message.position());
                        self.last_reply = Some(self.messages.len());
                    }
                    if message.id().starts_with(RECOVERED) {
                        self.recovered = message.position();
                    }
                    if let Some(link) = message.message.content().correlation() {
                        self.results
                            .entry(link.request_message_id.clone())
                            .or_default()
                            .insert(link.request_id.clone());
                        if message.result("terminal") == Some(&Value::Bool(true)) {
                            self.terminal.insert(link.request_message_id.clone());
                        }
                    }
                    self.messages.push(message);
                }
            }
        }
        Ok(())
    }

    /// The newest input position a model request covered, or a host
    /// marked consumed.
    pub fn consumed(&self) -> u64 {
        read::consumed(self.runs.iter().map(|run| &run.start), self.acknowledged)
    }

    /// The newest stop. Work from before it is not resumed.
    pub fn barrier(&self) -> u64 {
        self.controls
            .iter()
            .rev()
            .find(|(_, action)| *action == ControlAction::Stop)
            .map_or(0, |(position, _)| *position)
    }

    pub fn cancelled(&self) -> bool {
        self.controls
            .iter()
            .any(|(_, action)| *action == ControlAction::Cancel)
            || matches!(self.statuses.last(), Some((_, Status::Ended { .. })))
    }

    /// Where the newest recovery sealed a dead turn's work.
    pub fn recovered(&self) -> u64 {
        self.recovered
    }

    /// Replies before a stop or recovery and terminal batches no longer wake work.
    fn waking_after(&self, after: u64) -> impl Iterator<Item = &StoredMessage> {
        let over = self.barrier().max(self.recovered());
        let first = self.messages.partition_point(|m| m.position() <= after);
        self.messages[first..].iter().filter(move |message| {
            message.incoming()
                && message.wake
                && message.message.content().correlation().is_none_or(|link| {
                    let id = &link.request_message_id;
                    !self.terminal.contains(id)
                        && self
                            .replies
                            .get(id)
                            .is_none_or(|position| *position >= over)
                })
        })
    }

    pub fn pending_input(&self) -> impl Iterator<Item = &StoredMessage> {
        self.waking_after(self.consumed().max(self.barrier()))
    }

    pub fn woken_after(&self, position: u64, operator: bool) -> bool {
        self.waking_after(position)
            .any(|message| !operator || message.source == sources::OPERATOR)
    }

    fn has_result(&self, reply: &str, call: &str) -> bool {
        self.results
            .get(reply)
            .is_some_and(|calls| calls.contains(call))
    }

    /// The newest reply and those of its requests that never started.
    pub fn unstarted(&self) -> Option<(&StoredMessage, Vec<&ToolRequest>)> {
        let reply = &self.messages[self.last_reply?];
        if reply.interrupted() || reply.message.content().requests().is_empty() {
            return None;
        }
        // A call the host runs elsewhere is awaited, not started here.
        let started: HashSet<&str> = self
            .claims
            .iter()
            .map(|claim| claim.call_id.as_str())
            .chain(
                self.awaited
                    .iter()
                    .filter_map(|awaited| awaited.awaiting.call_id.as_deref()),
            )
            .collect();
        let requests: Vec<_> = reply
            .message
            .content()
            .requests()
            .iter()
            .filter(|request| {
                !started.contains(request.id()) && !self.has_result(reply.id(), request.id())
            })
            .collect();
        (!requests.is_empty()).then_some((reply, requests))
    }

    /// Claimed calls that no result answers.
    pub fn open_calls(&self) -> Vec<&CallStart> {
        self.claims
            .iter()
            .filter(|claim| !self.has_result(&claim.reply, &claim.call_id))
            .collect()
    }

    /// Model requests that never ended, summary and evidence requests
    /// included.
    pub fn open_runs(&self) -> Vec<&Run> {
        self.runs
            .iter()
            .chain(&self.audits)
            .filter(|run| run.end.is_none())
            .collect()
    }

    pub fn outstanding(&self) -> bool {
        !self.open_calls().is_empty() || self.awaited.iter().any(|awaited| !awaited.answered)
    }

    /// Every call id a reply in this conversation ever requested.
    pub fn requested(&self) -> HashSet<&str> {
        self.messages
            .iter()
            .flat_map(|message| message.message.content().requests())
            .map(ToolRequest::id)
            .collect()
    }

    /// An unsuccessful request stays pending under its retry or block
    /// status. A stop that landed during that request takes precedence.
    pub fn model_due(&self) -> bool {
        self.runs.last().is_some_and(|run| {
            run.position > self.barrier()
                && run.end.as_ref().is_some_and(|(_, end)| {
                    end.unsuccessful() || end.reason == Some(read::Interrupt::Reconfigured)
                })
        })
    }

    /// The newest status, and the input position it covers: the `position`
    /// it records, or its own.
    fn newest_status(&self) -> Option<(&Status, u64)> {
        let (entry, status) = self.statuses.last()?;
        let covered = match status {
            Status::Retry { position, .. }
            | Status::Blocked {
                position: Some(position),
                ..
            } => *position,
            _ => *entry,
        };
        Some((status, covered))
    }

    /// Whether the newest status holds work off. Waking input past the input
    /// it covers lifts it, even input that landed before the status did.
    pub fn holdoff(&self) -> Option<Holdoff> {
        let (status, covered) = self.newest_status()?;
        match status {
            Status::Retry { at, .. } if !self.woken_after(covered, false) => {
                Some(Holdoff::Until(millis(*at)))
            }
            Status::Blocked { .. } if !self.woken_after(covered, false) => Some(Holdoff::Blocked),
            Status::NeedsInput { .. } if !self.woken_after(covered, true) => {
                Some(Holdoff::NeedsInput)
            }
            _ => None,
        }
    }

    /// The attempt number of the next automatic continuation. It counts up
    /// from the last continuation, as FCA counts: new input, a successful
    /// tool result, a final reply and a block start a fresh streak.
    pub fn continuation_attempt(&self) -> u32 {
        let Some((Status::Retry { attempt, .. }, covered)) = self.newest_status() else {
            return 1;
        };
        let fresh = self
            .messages
            .iter()
            .filter(|message| message.position() > covered)
            .any(|message| {
                let failed_result = message.message.content().correlation().is_some()
                    && message.result("ok") != Some(&Value::Bool(true));
                let final_reply = message.outgoing()
                    && !message.interrupted()
                    && message.message.content().requests().is_empty();
                (message.incoming() && message.wake && !failed_result) || final_reply
            });
        if fresh {
            return 1;
        }
        u32::try_from(*attempt).unwrap_or(u32::MAX - 1) + 1
    }

    pub fn next(&self, now: u64) -> Schedule {
        if !self.open_runs().is_empty() || !self.open_calls().is_empty() {
            return Schedule::Recover;
        }
        if let Some((reply, _)) = self.unstarted() {
            // A batch whose tools the host could not supply waits for the
            // continuation written after it, unless new input lifts it.
            let deferred = self
                .statuses
                .last()
                .is_some_and(|(position, _)| *position > reply.position());
            if let Some(Holdoff::Until(at)) = self.holdoff()
                && deferred
                && now < at
            {
                return Schedule::Wait(at);
            }
            return Schedule::Calls;
        }
        if self.cancelled() {
            return Schedule::Cancelled;
        }
        if self
            .awaited
            .iter()
            .any(|a| !a.answered && a.awaiting.request_message().is_some())
        {
            return Schedule::Waiting;
        }
        let pending = self.pending_input().next().is_some();
        if pending || self.model_due() {
            // A failed request names when the next may go; new input need
            // not wait for it.
            let retry = self
                .runs
                .last()
                .and_then(|run| run.end.as_ref()?.1.retry_at);
            return match self.holdoff() {
                Some(Holdoff::Until(at)) if now < at => Schedule::Wait(at),
                Some(Holdoff::Blocked) => Schedule::Blocked,
                Some(Holdoff::NeedsInput) => Schedule::NeedsInput,
                _ => match retry {
                    Some(at) if !pending && now < at => Schedule::Wait(at),
                    _ => Schedule::Model,
                },
            };
        }
        if self.outstanding() {
            Schedule::Waiting
        } else {
            Schedule::Idle
        }
    }
}

impl Schedule {
    pub fn activity(self) -> Activity {
        match self {
            Self::Recover => Activity::InFlight,
            Self::Calls | Self::Model => Activity::Runnable,
            Self::Wait(at) => Activity::Scheduled(time(at)),
            Self::Blocked => Activity::Blocked,
            Self::NeedsInput => Activity::NeedsInput,
            Self::Waiting => Activity::Waiting,
            Self::Idle => Activity::Idle,
            Self::Cancelled => Activity::Cancelled,
        }
    }
}
