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
use syzygy_runtime_contracts::session::ToolRequest;
use syzygy_runtime_storage::Query;

use crate::{
    Checkpoint, Engine, Error,
    entries::{
        CallBody, ModelEnd, ModelStart, PendingBody, RECOVERED, StoredMessage, kinds::*, sources,
    },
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

pub(crate) struct Run {
    /// Where the `model` entry landed.
    pub position: u64,
    pub start: ModelStart,
    pub end: Option<(u64, ModelEnd)>,
}

pub(crate) struct Claim {
    pub body: CallBody,
}

pub(crate) struct Awaited {
    pub body: PendingBody,
    pub answered: bool,
}

#[derive(Default)]
pub(crate) struct State {
    /// The newest position in the conversation when it was read.
    pub newest: u64,
    pub messages: Vec<StoredMessage>,
    pub claims: Vec<Claim>,
    pub awaited: Vec<Awaited>,
    pub runs: Vec<Run>,
    /// Summary and evidence requests: audited, but not the conversation's
    /// own, so they consume no input.
    pub audits: Vec<Run>,
    pub statuses: Vec<(u64, Value)>,
    /// Each control's position and action.
    pub controls: Vec<(u64, String)>,
    /// Context checkpoints, oldest first.
    pub checkpoints: Vec<Checkpoint>,
    /// The newest input position a host marked consumed.
    pub acknowledged: u64,
}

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

pub(crate) fn load(engine: &Engine, conversation: &str) -> Result<State, Error> {
    let log = engine.log();
    let here = Query::conversation(engine.workspace(), conversation);
    let newest = log
        .read(&here.newest_first().limit(1))?
        .first()
        .map(|entry| entry.position)
        .ok_or_else(|| Error::NotFound(format!("conversation {conversation:?}")))?;
    let entries = log.read(&here.kinds(&[
        MESSAGE,
        CALL,
        PENDING,
        MODEL,
        MODEL_END,
        STATUS,
        CONTROL,
        CHECKPOINT,
        ACKNOWLEDGED,
    ]))?;
    let mut state = State {
        newest,
        ..State::default()
    };
    let mut answered = HashSet::new();
    let mut ends = HashMap::new();
    let unreadable = |id: &str, error: serde_json::Error| {
        Error::Invalid(format!("unreadable entry {id:?}: {error}"))
    };
    for entry in entries {
        state.newest = state.newest.max(entry.position);
        if let Some(answers) = &entry.answers {
            answered.insert(answers.clone());
        }
        let body = || entry.body.clone();
        match entry.kind.as_str() {
            MESSAGE => state.messages.push(StoredMessage::read(&entry)?),
            CALL => state.claims.push(Claim {
                body: serde_json::from_value(body())
                    .map_err(|error| unreadable(&entry.id, error))?,
            }),
            PENDING => state.awaited.push(Awaited {
                body: serde_json::from_value(body())
                    .map_err(|error| unreadable(&entry.id, error))?,
                answered: false,
            }),
            MODEL => {
                let run = Run {
                    position: entry.position,
                    start: serde_json::from_value(body())
                        .map_err(|error| unreadable(&entry.id, error))?,
                    end: None,
                };
                match run.start.purpose {
                    Some(_) => state.audits.push(run),
                    None => state.runs.push(run),
                }
            }
            CHECKPOINT => {
                let checkpoint: Checkpoint =
                    serde_json::from_value(body()).map_err(|error| unreadable(&entry.id, error))?;
                state.checkpoints.push(checkpoint.at(entry.position));
            }
            MODEL_END => {
                let end: ModelEnd =
                    serde_json::from_value(body()).map_err(|error| unreadable(&entry.id, error))?;
                ends.insert(end.invocation.clone(), (entry.position, end));
            }
            STATUS => state.statuses.push((entry.position, entry.body)),
            ACKNOWLEDGED => {
                let through = entry.body.get("through").and_then(Value::as_u64);
                state.acknowledged = state.acknowledged.max(through.unwrap_or(0));
            }
            CONTROL => {
                let action = entry.metadata.get("action").cloned().unwrap_or_default();
                state.controls.push((entry.position, action));
            }
            _ => {}
        }
    }
    for run in state.runs.iter_mut().chain(&mut state.audits) {
        run.end = ends.remove(&run.start.invocation);
    }
    for awaited in &mut state.awaited {
        awaited.answered = answered.contains(&crate::entries::pending_id(&awaited.body.handle));
    }
    Ok(state)
}

impl State {
    /// The newest input position a model request covered, or a host
    /// marked consumed.
    pub fn consumed(&self) -> u64 {
        self.runs
            .last()
            .map_or(0, |run| run.start.through)
            .max(self.acknowledged)
    }

    /// The newest stop. Work from before it is not resumed.
    pub fn barrier(&self) -> u64 {
        self.controls
            .iter()
            .rev()
            .find(|(_, action)| action == "stop")
            .map_or(0, |(position, _)| *position)
    }

    pub fn cancelled(&self) -> bool {
        self.controls.iter().any(|(_, action)| action == "cancel")
            || matches!(self.status(), Some("completed" | "failed" | "cancelled"))
    }

    /// The newest status's state.
    pub fn status(&self) -> Option<&str> {
        self.statuses.last()?.1.get("state")?.as_str()
    }

    /// Where the newest recovery sealed a dead turn's work.
    pub fn recovered(&self) -> u64 {
        self.messages
            .iter()
            .rev()
            .find(|message| message.id().starts_with(RECOVERED))
            .map_or(0, StoredMessage::position)
    }

    /// Replies whose tool batch is over: they came before the newest stop
    /// or recovery, or a call in the batch ended the turn. Their results
    /// stay in the history but wake nothing.
    fn finished_batches(&self) -> HashSet<&str> {
        let over = self.barrier().max(self.recovered());
        let mut finished: HashSet<&str> = self
            .messages
            .iter()
            .filter(|message| message.outgoing() && message.position() < over)
            .map(StoredMessage::id)
            .collect();
        let terminal = self
            .messages
            .iter()
            .filter(|message| message.result("terminal") == Some(&Value::Bool(true)))
            .filter_map(|message| message.message.content().correlation());
        finished.extend(terminal.map(|link| link.request_message_id.as_str()));
        finished
    }

    /// Incoming messages that make the conversation runnable once nothing
    /// covers them.
    fn waking(&self) -> impl Iterator<Item = &StoredMessage> {
        let finished = self.finished_batches();
        self.messages.iter().filter(move |message| {
            message.incoming()
                && message.wake
                && message
                    .message
                    .content()
                    .correlation()
                    .is_none_or(|link| !finished.contains(link.request_message_id.as_str()))
        })
    }

    pub fn pending_input(&self) -> impl Iterator<Item = &StoredMessage> {
        let after = self.consumed().max(self.barrier());
        self.waking()
            .filter(move |message| message.position() > after)
    }

    /// Whether waking input arrived after `position`: any, or the operator's.
    pub fn woken_after(&self, position: u64, operator: bool) -> bool {
        self.waking().any(|message| {
            message.position() > position && (!operator || message.source == sources::OPERATOR)
        })
    }

    /// Every result's request, as (request message id, request id).
    fn results(&self) -> HashSet<(&str, &str)> {
        self.messages
            .iter()
            .filter_map(|message| message.message.content().correlation())
            .map(|link| (link.request_message_id.as_str(), link.request_id.as_str()))
            .collect()
    }

    /// The newest reply and those of its requests that never started.
    pub fn unstarted(&self) -> Option<(&StoredMessage, Vec<&ToolRequest>)> {
        let reply = self
            .messages
            .iter()
            .rev()
            .find(|message| message.outgoing())?;
        if reply.interrupted() {
            return None;
        }
        // A call the host runs elsewhere is awaited, not started here.
        let started: HashSet<&str> = self
            .claims
            .iter()
            .map(|claim| claim.body.call_id.as_str())
            .chain(
                self.awaited
                    .iter()
                    .map(|awaited| awaited.body.call_id.as_str()),
            )
            .collect();
        let results = self.results();
        let requests: Vec<_> = reply
            .message
            .content()
            .requests()
            .iter()
            .filter(|request| {
                !started.contains(request.id()) && !results.contains(&(reply.id(), request.id()))
            })
            .collect();
        (!requests.is_empty()).then_some((reply, requests))
    }

    /// Claimed calls that no result answers.
    pub fn open_calls(&self) -> Vec<&Claim> {
        let results = self.results();
        self.claims
            .iter()
            .filter(|claim| {
                !results.contains(&(claim.body.message.as_str(), claim.body.call_id.as_str()))
            })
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

    /// Whether the newest model request failed and started after the newest
    /// stop, so a new request is due. A stop that landed while the request
    /// ran ended it, even when its failure was recorded after the stop.
    pub fn model_due(&self) -> bool {
        self.runs.last().is_some_and(|run| {
            run.position > self.barrier()
                && run
                    .end
                    .as_ref()
                    .is_some_and(|(_, end)| end.outcome == "failed")
        })
    }

    /// The newest status, and the input position it covers: the `position`
    /// it records, or its own.
    fn newest_status(&self) -> Option<(&str, u64, &Value)> {
        let (entry, status) = self.statuses.last()?;
        let covered = status
            .get("position")
            .and_then(Value::as_u64)
            .unwrap_or(*entry);
        Some((status.get("state")?.as_str()?, covered, status))
    }

    /// Whether the newest status holds work off. Waking input past the input
    /// it covers lifts it, even input that landed before the status did.
    pub fn holdoff(&self) -> Option<Holdoff> {
        let (state, covered, status) = self.newest_status()?;
        match state {
            "retry" if !self.woken_after(covered, false) => {
                Some(Holdoff::Until(status.get("at")?.as_u64()?))
            }
            "blocked" if !self.woken_after(covered, false) => Some(Holdoff::Blocked),
            "needs_input" if !self.woken_after(covered, true) => Some(Holdoff::NeedsInput),
            _ => None,
        }
    }

    /// The attempt number of the next automatic continuation. It counts up
    /// from the last continuation, as FCA counts: new input, a successful
    /// tool result, a final reply and a block start a fresh streak.
    pub fn continuation_attempt(&self) -> u32 {
        let Some(("retry", covered, status)) = self.newest_status() else {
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
        let attempt = status.get("attempt").and_then(Value::as_u64).unwrap_or(0);
        u32::try_from(attempt).unwrap_or(u32::MAX - 1) + 1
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
