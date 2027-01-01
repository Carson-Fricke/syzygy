//! A conversation's state, read back from its entries.
//!
//! - Consumed input: the `through` of the newest model request.
//! - Pending input: incoming messages and ends of background tasks that wake
//!   the conversation, positioned after the consumed input and after the
//!   newest stop. Results of a batch that is over (stopped, recovered, or
//!   ended by a terminal result) wake nothing.
//! - Unstarted calls: requests in the newest outgoing reply with neither a
//!   claim nor a result. They run at once, unless a `retry` status written
//!   after the reply holds them off.
//! - Outstanding: claims and pending returns that nothing answers.
//! - A model request is due after a failed one, or when input is pending.
//! - The newest status can hold that work off: `retry` until its time,
//!   `blocked` until new input, `needs_input` until the operator replies.
//!   Input past the input position the status covers lifts it. News
//!   of a background task does not: a busy monitor must not cut a retry's
//!   wait short.

use std::{
    collections::{BTreeSet, HashMap, HashSet},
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
    // Pre-contract logs kept the destination in the active configuration only.
    legacy_destination: Option<crate::configuration::ProviderBinding>,
    pub last_config_change: u64,
    pub last_permission_change: u64,
    /// History for projection and compaction only. Never schedules a call or wakes a turn.
    pub prefix: std::sync::OnceLock<crate::projection::Prefix>,
    pub prefix_positions: std::sync::OnceLock<Arc<HashMap<String, usize>>>,
    pub messages: Vec<StoredMessage>,
    pub message_index: HashMap<String, usize>,
    pub instructions: Vec<usize>,
    pub claim_count: usize,
    // Scheduling and recovery should visit only unfinished work. Correlation
    // and reuse checks still cover IDs retired from the model context.
    open_calls: Vec<CallStart>,
    pub awaited: Vec<Awaiting>,
    open_runs: BTreeSet<(bool, usize)>,
    requested: HashSet<String>,
    started: HashSet<String>,
    pub runs: Vec<Run>,
    pub run_index: HashMap<String, usize>,
    /// Summary and evidence requests: audited, but not the conversation's
    /// own, so they consume no input.
    pub audits: Vec<Run>,
    pub statuses: Vec<(u64, Status)>,
    stopped_at: u64,
    pub cancelled_by_operator: bool,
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
        if let Some(resolution) = fact.resolution() {
            self.legacy_destination = resolution
                .provider_model
                .contract
                .is_none()
                .then(|| resolution.resolved.binding.clone());
        }
        if let Some(handle) = fact.answers() {
            self.awaited.retain(|a| a.handle != handle);
            self.answered.insert(handle.to_owned());
        }
        match fact {
            Fact::ConfigCreated(c) => self.configuration_term = Some(c.term),
            Fact::ConfigChanged(_) if crate::configuration::permissions_only(entry) => {
                self.last_permission_change = position;
            }
            Fact::ConfigChanged(_) => self.last_config_change = position,
            Fact::CallStarted(call) => {
                self.claim_count += 1;
                self.started.insert(call.call_id.clone());
                if !self.has_result(&call.reply, &call.call_id) {
                    self.open_calls.push(call);
                }
            }
            Fact::Awaiting(awaiting) => {
                if let Some(id) = &awaiting.call_id {
                    self.started.insert(id.clone());
                }
                if !self.answered.contains(&awaiting.handle) {
                    self.awaited.push(awaiting);
                }
            }
            Fact::RequestStarted(mut start) => {
                // The durable audit is available separately and is never scheduled.
                start.audit = None;
                let audit = !start.own();
                let runs = if !audit {
                    self.run_index
                        .insert(start.invocation.clone(), self.runs.len());
                    &mut self.runs
                } else {
                    &mut self.audits
                };
                self.open_runs.insert((audit, runs.len()));
                runs.push(Run {
                    position,
                    start,
                    end: None,
                });
            }
            Fact::RequestEnded(end) => {
                if let Some((audit, index)) = self
                    .open_runs
                    .iter()
                    .rev()
                    .copied()
                    .find(|&key| self.run_at(key).start.invocation == end.invocation)
                {
                    self.open_runs.remove(&(audit, index));
                    let runs = if audit {
                        &mut self.audits
                    } else {
                        &mut self.runs
                    };
                    runs[index].end = Some((position, end));
                }
            }
            Fact::Checkpoint(checkpoint) => self.checkpoints.push(checkpoint),
            Fact::Status(status) => self.statuses.push((position, status)),
            Fact::Acknowledged(through) => self.acknowledged = self.acknowledged.max(through),
            Fact::Control(control) => match control.action {
                ControlAction::Stop => self.stopped_at = position,
                ControlAction::Cancel => self.cancelled_by_operator = true,
                _ => {}
            },
            fact => {
                if let Some(mut message) = fact.into_message() {
                    if let Some(binding) = &self.legacy_destination {
                        message.bind_legacy_assignment(binding);
                    }
                    if message.outgoing() {
                        self.requested.extend(
                            message
                                .message
                                .content()
                                .requests()
                                .iter()
                                .map(|call| call.id().to_owned()),
                        );
                        self.replies
                            .insert(message.id().to_owned(), message.position());
                        self.last_reply = Some(self.messages.len());
                    }
                    if message.id().starts_with(RECOVERED) {
                        self.recovered = message.position();
                    }
                    if let Some(link) = message.message.content().correlation() {
                        self.open_calls.retain(|call| {
                            call.reply != link.request_message_id || call.call_id != link.request_id
                        });
                        self.results
                            .entry(link.request_message_id.clone())
                            .or_default()
                            .insert(link.request_id.clone());
                        if message.result("terminal") == Some(&Value::Bool(true)) {
                            self.terminal.insert(link.request_message_id.clone());
                        }
                    }
                    let index = self.messages.len();
                    self.message_index.insert(message.id().to_owned(), index);
                    if message.message.direction()
                        == syzygy_runtime_contracts::MessageDirection::Instruction
                    {
                        self.instructions.push(index);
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
        self.stopped_at
    }

    pub fn cancelled(&self) -> bool {
        self.cancelled_by_operator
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
            message.wake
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
        self.waking_after(position).any(|message| {
            message.task_news().is_none() && (!operator || message.source == sources::OPERATOR)
        })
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
        let requests: Vec<_> = reply
            .message
            .content()
            .requests()
            .iter()
            .filter(|request| {
                !self.started.contains(request.id()) && !self.has_result(reply.id(), request.id())
            })
            .collect();
        (!requests.is_empty()).then_some((reply, requests))
    }

    /// Claimed calls that no result answers.
    pub fn open_calls(&self) -> &[CallStart] {
        &self.open_calls
    }

    fn run_at(&self, (audit, index): (bool, usize)) -> &Run {
        if audit {
            &self.audits[index]
        } else {
            &self.runs[index]
        }
    }

    /// Model requests that never ended, summary and evidence requests
    /// included.
    pub fn open_runs(&self) -> Vec<&Run> {
        self.open_runs.iter().map(|&key| self.run_at(key)).collect()
    }

    pub fn outstanding(&self) -> bool {
        !self.open_calls.is_empty() || !self.awaited.is_empty()
    }

    /// Every call id a reply in this conversation ever requested.
    pub fn requested(&self) -> &HashSet<String> {
        &self.requested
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
        let first = self.messages.partition_point(|m| m.position() <= covered);
        let fresh = self.messages[first..].iter().any(|message| {
            let failed_result = message.message.content().correlation().is_some()
                && message.result("ok") != Some(&Value::Bool(true));
            let final_reply = message.outgoing()
                && !message.interrupted()
                && message.message.content().requests().is_empty();
            let input = message.incoming() && message.wake && message.task_news().is_none();
            (input && !failed_result) || final_reply
        });
        if fresh {
            return 1;
        }
        u32::try_from(*attempt).unwrap_or(u32::MAX - 1) + 1
    }

    pub fn next(&self, now: u64) -> Schedule {
        if !self.open_runs.is_empty() || !self.open_calls.is_empty() {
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
        if self.awaited.iter().any(|a| a.request_message().is_some()) {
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
