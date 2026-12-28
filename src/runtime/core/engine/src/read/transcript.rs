//! A conversation's events folded into turns, model requests, calls and
//! returns.

use std::{
    collections::{BTreeSet, HashMap},
    time::SystemTime,
};

use serde::Serialize;
use syzygy_runtime_contracts::{OutputChannel, model::ToolEffect};

use super::{
    Awaiting, CallResult, CallStart, ControlAction, Event, Fact, Failure, Interrupt, NoticeKind,
    Reply, RequestEnd, RequestOutcome, RequestStart, Returned, Status,
};
use crate::{
    CompactionCheckpoint, Lifecycle,
    entries::{StoredEffect, StoredMessage},
    ids,
};

/// A conversation as its events tell it: turns of input and the work that
/// answered each, the model requests it made, the calls they asked for, the
/// returns it awaited, and its newest status, retry and checkpoint.
///
/// Input opens a turn. A model request of the conversation's own works for
/// the newest turn whose input landed before it, and opens that turn again
/// if it had ended; older turns still open whose input it covers end as
/// [`Cause::Joined`]. Replies, calls and their results belong to the turn
/// of the request that asked for them, and a return to the turn of the call
/// that left it pending. A turn ends with a reply that asks for nothing, a
/// terminal call, a stop or cancel, a steering, a recovery, a block, or the
/// end of the conversation's term.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Transcript {
    /// The newest position applied.
    pub position: u64,
    pub turns: Vec<Turn>,
    /// Every model request, oldest first: the conversation's own, and the
    /// summary and evidence requests compaction made.
    pub requests: Vec<Request>,
    /// Every call claimed or answered, in the order the first fact about it
    /// landed.
    pub calls: Vec<Call>,
    /// Every return the conversation awaited.
    pub returns: Vec<Return>,
    /// The newest status.
    pub status: Option<Status>,
    /// The automatic retry the conversation waits for, while it waits.
    pub retry: Option<Retry>,
    /// The newest checkpoint.
    pub checkpoint: Option<CompactionCheckpoint>,
    /// The newest position a host marked consumed without a model request.
    pub acknowledged: Option<u64>,
    /// Events that belong to no turn: the conversation's creation, binding
    /// and attributes, a workflow run's launch, phases and outcome, and
    /// anything before its first input.
    pub other: Vec<Event>,
    #[serde(skip)]
    index: Index,
}

#[derive(Clone, Debug, Default, PartialEq)]
struct Index {
    /// Only these turns can be closed by a join, acknowledgement or stop.
    open: BTreeSet<usize>,
    requests: HashMap<String, usize>,
    calls: HashMap<String, usize>,
    returns: HashMap<String, usize>,
    /// The turn each reply belongs to, by message id.
    replies: HashMap<String, usize>,
    /// The turn of the newest own request.
    current: Option<usize>,
    /// Where the newest own request ended, once it has.
    settled: Option<u64>,
}

/// Input, and the work that answered it.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Turn {
    /// The input that opened it.
    pub input: StoredMessage,
    /// What happened for it, in log order: its requests, replies, calls,
    /// results, returns, notices, statuses and controls. Streamed output is
    /// kept by its [`Request`] instead.
    pub events: Vec<Event>,
    /// How it ended, once it has. A later request for it opens it again.
    pub end: Option<TurnEnd>,
}

impl Turn {
    /// Its newest reply, whole or partial.
    pub fn reply(&self) -> Option<&Reply> {
        self.events
            .iter()
            .rev()
            .find_map(|event| match &event.fact {
                Fact::Reply(reply) => Some(reply),
                _ => None,
            })
    }

    /// What the turn came to: the reply of its newest request of its own,
    /// whole or partial, unless that reply asked for calls.
    pub fn answer(&self) -> Option<&Reply> {
        let invocation = self
            .events
            .iter()
            .rev()
            .find_map(|event| match &event.fact {
                Fact::RequestStarted(start) if start.own() => Some(&start.invocation),
                _ => None,
            })?;
        self.events
            .iter()
            .rev()
            .find_map(|event| match &event.fact {
                Fact::Reply(reply) if &reply.invocation == invocation && reply.calls.is_empty() => {
                    Some(reply)
                }
                _ => None,
            })
    }

    pub fn open(&self) -> bool {
        self.end.is_none()
    }
}

/// How and where a turn ended.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
pub struct TurnEnd {
    pub cause: Cause,
    /// Where the fact that ended it landed.
    pub position: u64,
}

/// Why a turn ended.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Cause {
    /// The model replied without asking for calls.
    Replied,
    /// A call ended the conversation's work, as an agent's completion does.
    Terminal,
    /// A request for newer input answered its input too.
    Joined,
    /// A host marked its input consumed without a model request.
    Acknowledged,
    /// A stop ended the running work.
    Stopped,
    /// Newer operator input cut its request off.
    Steered,
    /// The conversation was cancelled.
    Cancelled,
    /// Its worker died and a recovery sealed its work, or the log refused
    /// its reply.
    Interrupted,
    /// The provider filtered the response.
    Filtered,
    /// A failure blocked the conversation until new input.
    Blocked,
    /// The conversation's term completed.
    Completed,
    /// The conversation's term failed.
    Failed,
}

impl Cause {
    pub fn as_str(&self) -> &str {
        match self {
            Self::Replied => "replied",
            Self::Terminal => "terminal",
            Self::Joined => "joined",
            Self::Acknowledged => "acknowledged",
            Self::Stopped => "stopped",
            Self::Steered => "steered",
            Self::Cancelled => "cancelled",
            Self::Interrupted => "interrupted",
            Self::Filtered => "filtered",
            Self::Blocked => "blocked",
            Self::Completed => "completed",
            Self::Failed => "failed",
        }
    }
}

/// A model request: its start, its end once it has one, and the output it
/// made durable while it streamed.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Request {
    /// Where it started.
    pub position: u64,
    pub start: RequestStart,
    pub end: Option<RequestEnd>,
    /// The turn it works for. A summary or evidence request runs in the
    /// turn the conversation was working on.
    pub turn: Option<usize>,
    /// The text it streamed durably, which its reply supersedes.
    pub text: String,
    /// The reasoning it streamed durably.
    pub reasoning: String,
}

/// A call: its claim and its result, as they land.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Call {
    pub id: String,
    pub tool: String,
    /// The reply that asked for it.
    pub reply: String,
    /// The turn it belongs to.
    pub turn: Option<usize>,
    /// Where its claim landed, once it ran.
    pub started: Option<u64>,
    /// Its newest result: a host's answer to the return a call left
    /// pending supersedes the result that left it pending.
    pub result: Option<CallResult>,
    /// What it did, in order, such as files it changed or commands it ran.
    pub effects: Vec<ToolEffect>,
}

/// A return the conversation awaited.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Return {
    /// Where the conversation began to await it.
    pub position: u64,
    pub awaiting: Awaiting,
    /// The turn of the call that left it pending.
    pub turn: Option<usize>,
    /// Where its answer landed, once it has.
    pub answered: Option<u64>,
}

/// An automatic retry the conversation waits for.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Retry {
    /// When it starts.
    #[serde(serialize_with = "super::millis")]
    pub at: SystemTime,
    /// A later continuation, rather than a retry within the running turn.
    pub later: bool,
    pub attempt: u64,
    pub failure: Option<Failure>,
}

impl Transcript {
    /// The fold of a conversation's events, oldest first.
    pub fn new(events: impl IntoIterator<Item = Event>) -> Self {
        let mut transcript = Self::default();
        for event in events {
            transcript.apply(event);
        }
        transcript
    }

    /// Apply the conversation's next event and say which turn it touched.
    /// An event at or before `position` was applied already and changes
    /// nothing.
    pub fn apply(&mut self, event: Event) -> Option<usize> {
        self.apply_tracking(event, |_| {})
    }

    /// As for [Self::apply], also reporting turns closed by a bulk operation.
    /// A stop can close its own target as well as other inputs, while an
    /// acknowledgement can close several without having a target at all.
    pub fn apply_tracking(&mut self, event: Event, mut closed: impl FnMut(usize)) -> Option<usize> {
        if event.position <= self.position {
            return None;
        }
        self.position = event.position;
        let position = event.position;
        let event = match event {
            Event {
                fact: Fact::Input(input),
                ..
            } => {
                self.index.open.insert(self.turns.len());
                self.turns.push(Turn {
                    input,
                    events: Vec::new(),
                    end: None,
                });
                return Some(self.turns.len() - 1);
            }
            event => event,
        };
        let turn = match &event.fact {
            Fact::Output(output) => {
                let index = *self.index.requests.get(&output.invocation)?;
                let request = &mut self.requests[index];
                match output.channel {
                    OutputChannel::Text => request.text.push_str(&output.text),
                    OutputChannel::Reasoning => request.reasoning.push_str(&output.text),
                }
                return request.turn;
            }
            Fact::RequestStarted(start) => self.started(position, start, &mut closed),
            Fact::RequestEnded(end) => self.ended(position, end),
            Fact::Reply(reply) => self.replied(position, reply),
            Fact::CallStarted(start) => self.claimed(position, start),
            Fact::Effect(effect) => self.effected(effect),
            Fact::CallResult(result) => self.resulted(position, result),
            Fact::Awaiting(awaiting) => self.awaiting(position, awaiting),
            Fact::Returned(returned) => self.returned(position, returned),
            Fact::Notice(notice) => self.noticed(position, &notice.kind),
            Fact::Status(status) => self.statused(position, status, &mut closed),
            Fact::Control(control) => self.controlled(position, &control.action, &mut closed),
            Fact::Checkpoint(checkpoint) => {
                self.checkpoint = Some(checkpoint.clone());
                self.current()
            }
            Fact::Acknowledged(through) => {
                self.acknowledged = self.acknowledged.max(Some(*through));
                self.finish_through(*through, Cause::Acknowledged, position, &mut closed);
                None
            }
            Fact::Input(_)
            | Fact::Definition(_)
            | Fact::ConfigCreated(_)
            | Fact::ConfigChanged(_)
            | Fact::ConfigResolved(_)
            | Fact::Environment(_)
            | Fact::Created(_)
            | Fact::Bound(_)
            | Fact::Launched(_)
            | Fact::Attributes(_)
            | Fact::Phase(_)
            | Fact::Finished(_)
            | Fact::JobSubmitted(_)
            | Fact::JobStarted(_)
            | Fact::JobFinished(_)
            | Fact::Deleted(_)
            | Fact::Other(_) => None,
        };
        match turn.and_then(|index| self.turns.get_mut(index)) {
            Some(target) => target.events.push(event),
            None => self.other.push(event),
        }
        turn
    }

    /// The turn the conversation works on: the turn of its newest own
    /// request, unless input landed after that request ended, in which case
    /// the newest turn.
    pub fn current(&self) -> Option<usize> {
        let newest = self.turns.len().checked_sub(1);
        match (self.index.current, self.index.settled, self.turns.last()) {
            (None, ..) => newest,
            (Some(_), Some(settled), Some(last)) if last.input.position() > settled => newest,
            (Some(index), ..) => Some(index),
        }
    }

    /// The request named `invocation`.
    pub fn request(&self, invocation: &str) -> Option<&Request> {
        self.requests.get(*self.index.requests.get(invocation)?)
    }

    /// The call with id `call`.
    pub fn call(&self, call: &str) -> Option<&Call> {
        self.calls.get(*self.index.calls.get(call)?)
    }

    /// The turn a reply belongs to, by its message id.
    pub fn turn_of(&self, reply: &str) -> Option<usize> {
        self.index.replies.get(reply).copied()
    }

    /// The newest input position one of the conversation's own requests
    /// covered, or a host marked consumed. Input past it is pending.
    pub fn consumed(&self) -> u64 {
        super::consumed(
            self.requests.iter().map(|request| &request.start),
            self.acknowledged.unwrap_or(0),
        )
    }

    /// The turn a request starting at `position` works for: the newest
    /// whose input landed before it.
    fn answering(&self, position: u64) -> Option<usize> {
        self.turns
            .iter()
            .rposition(|turn| turn.input.position() < position)
    }

    fn started(
        &mut self,
        position: u64,
        start: &RequestStart,
        closed: &mut dyn FnMut(usize),
    ) -> Option<usize> {
        let turn = if start.own() {
            self.answering(position)
        } else {
            self.current()
        };
        self.index
            .requests
            .insert(start.invocation.clone(), self.requests.len());
        self.requests.push(Request {
            position,
            start: start.clone(),
            end: None,
            turn,
            text: String::new(),
            reasoning: String::new(),
        });
        if !start.own() {
            return turn;
        }
        self.retry = None;
        self.index.current = turn;
        self.index.settled = None;
        let index = turn?;
        self.turns[index].end = None;
        self.index.open.insert(index);
        self.finish_through(start.through, Cause::Joined, position, closed);
        Some(index)
    }

    fn ended(&mut self, position: u64, end: &RequestEnd) -> Option<usize> {
        let Some(&index) = self.index.requests.get(&end.invocation) else {
            return self.current();
        };
        let request = &mut self.requests[index];
        request.end = Some(end.clone());
        let turn = request.turn;
        if !request.start.own() {
            return turn;
        }
        self.index.settled = Some(position);
        if let (Some(at), Some(attempt)) = (end.retry_time(), end.recovery.map(as_u64)) {
            self.retry = Some(Retry {
                at,
                later: false,
                attempt,
                failure: end.failure.clone(),
            });
        } else if let (Some(at), Some(attempt)) = (end.retry_time(), end.continuation) {
            self.retry = Some(Retry {
                at,
                later: true,
                attempt: attempt.into(),
                failure: end.failure.clone(),
            });
        }
        let cause = match (&end.outcome, &end.reason) {
            (RequestOutcome::Interrupted, Some(Interrupt::Steered)) => Cause::Steered,
            (RequestOutcome::Interrupted, Some(Interrupt::Reconfigured)) => return turn,
            (RequestOutcome::Interrupted, Some(Interrupt::Stopped)) => Cause::Stopped,
            (RequestOutcome::Interrupted, Some(Interrupt::Cancelled)) => Cause::Cancelled,
            (RequestOutcome::Interrupted, _) => Cause::Interrupted,
            (RequestOutcome::Filtered, _) => Cause::Filtered,
            _ if end.blocked => Cause::Blocked,
            _ => return turn,
        };
        if let Some(index) = turn {
            self.finish(index, cause, position);
        }
        turn
    }

    fn replied(&mut self, position: u64, reply: &Reply) -> Option<usize> {
        let turn = match self.index.requests.get(&reply.invocation) {
            Some(&index) => self.requests[index].turn,
            None => self.answering(ids::invocation_position(&reply.invocation).unwrap_or(position)),
        };
        let index = turn?;
        self.index
            .replies
            .insert(reply.message.id().to_owned(), index);
        if reply.completes() {
            self.finish(index, Cause::Replied, position);
        }
        Some(index)
    }

    fn claimed(&mut self, position: u64, start: &CallStart) -> Option<usize> {
        let turn = self.turn_of(&start.reply).or_else(|| self.current());
        let call = self.call_mut(&start.call_id, &start.tool, &start.reply, turn);
        call.started = Some(position);
        turn
    }

    fn resulted(&mut self, position: u64, result: &CallResult) -> Option<usize> {
        let turn = self.turn_of(&result.reply).or_else(|| self.current());
        let call = self.call_mut(&result.call_id, &result.tool, &result.reply, turn);
        call.result = Some(result.clone());
        if let Some(&index) = result
            .message
            .answered()
            .and_then(|handle| self.index.returns.get(handle))
        {
            self.returns[index].answered = Some(position);
        }
        if result.terminal
            && let Some(index) = turn
        {
            self.finish(index, Cause::Terminal, position);
        }
        turn
    }

    fn call_mut(&mut self, id: &str, tool: &str, reply: &str, turn: Option<usize>) -> &mut Call {
        let index = match self.index.calls.get(id) {
            Some(&index) => index,
            None => {
                self.index.calls.insert(id.to_owned(), self.calls.len());
                self.calls.push(Call {
                    id: id.to_owned(),
                    tool: tool.to_owned(),
                    reply: reply.to_owned(),
                    turn,
                    started: None,
                    result: None,
                    effects: Vec::new(),
                });
                self.calls.len() - 1
            }
        };
        &mut self.calls[index]
    }

    /// An effect belongs to its call, which its claim started.
    fn effected(&mut self, effect: &StoredEffect) -> Option<usize> {
        let &index = self.index.calls.get(&effect.call_id)?;
        let call = &mut self.calls[index];
        call.effects.push(effect.effect.clone());
        call.turn
    }

    fn awaiting(&mut self, position: u64, awaiting: &Awaiting) -> Option<usize> {
        let turn = awaiting
            .call_id
            .as_deref()
            .and_then(|call| self.call(call))
            .and_then(|call| call.turn)
            .or_else(|| self.current());
        self.index
            .returns
            .insert(awaiting.handle.clone(), self.returns.len());
        self.returns.push(Return {
            position,
            awaiting: awaiting.clone(),
            turn,
            answered: None,
        });
        turn
    }

    fn returned(&mut self, position: u64, returned: &Returned) -> Option<usize> {
        let Some(&index) = self.index.returns.get(&returned.handle) else {
            return self.current();
        };
        self.returns[index].answered = Some(position);
        self.returns[index].turn.or_else(|| self.current())
    }

    fn noticed(&mut self, position: u64, kind: &NoticeKind) -> Option<usize> {
        match kind {
            NoticeKind::BackgroundTask {
                call_id: Some(id), ..
            } => self
                .call(id)
                .and_then(|call| call.turn)
                .or_else(|| self.current()),
            NoticeKind::Recovery { invocation, .. } => self
                .request(invocation)
                .and_then(|request| request.turn)
                .or_else(|| self.current()),
            NoticeKind::Interrupted => {
                self.retry = None;
                let turn = self.index.current;
                if let Some(index) = turn {
                    self.finish(index, Cause::Interrupted, position);
                }
                turn.or_else(|| self.current())
            }
            NoticeKind::Yielded { .. } => self.index.current.or_else(|| self.current()),
            NoticeKind::ChildRecovering { child, .. } | NoticeKind::ChildBlocked { child, .. } => {
                self.child_turn(child).or_else(|| self.current())
            }
            _ => self.current(),
        }
    }

    /// The turn that awaits a child, by the call that spawned it.
    fn child_turn(&self, child: &str) -> Option<usize> {
        let names = |handle: &str| {
            handle == child
                || handle
                    .strip_prefix(child)
                    .is_some_and(|term| term.starts_with('#'))
        };
        self.returns
            .iter()
            .rev()
            .find(|awaited| names(&awaited.awaiting.handle))
            .and_then(|awaited| awaited.turn)
    }

    fn statused(
        &mut self,
        position: u64,
        status: &Status,
        closed: &mut dyn FnMut(usize),
    ) -> Option<usize> {
        let turn = self.current();
        match status {
            Status::Retry {
                at,
                attempt,
                failure,
                ..
            } => {
                self.retry = Some(Retry {
                    at: *at,
                    later: true,
                    attempt: *attempt,
                    failure: failure.clone(),
                });
            }
            Status::Blocked {
                position: covered, ..
            } => {
                self.retry = None;
                if let Some(covered) = covered {
                    self.finish_through(*covered, Cause::Blocked, position, closed);
                }
            }
            Status::Ended { outcome, .. } => {
                self.retry = None;
                let cause = match outcome {
                    Lifecycle::Completed => Cause::Completed,
                    Lifecycle::Cancelled => Cause::Cancelled,
                    _ => Cause::Failed,
                };
                self.finish_through(u64::MAX, cause, position, closed);
            }
            Status::Running | Status::NeedsInput { .. } | Status::Reopened { .. } => {
                self.retry = None;
            }
            Status::Other { .. } => {}
        }
        self.status = Some(status.clone());
        turn
    }

    fn controlled(
        &mut self,
        position: u64,
        action: &ControlAction,
        closed: &mut dyn FnMut(usize),
    ) -> Option<usize> {
        let turn = self.current();
        let cause = match action {
            ControlAction::Stop => Cause::Stopped,
            ControlAction::Cancel => Cause::Cancelled,
            _ => return turn,
        };
        self.retry = None;
        self.finish_through(u64::MAX, cause, position, closed);
        turn
    }

    /// End the open turns whose input landed at or before `through`.
    fn finish_through(
        &mut self,
        through: u64,
        cause: Cause,
        position: u64,
        closed: &mut dyn FnMut(usize),
    ) {
        while let Some(&index) = self.index.open.first() {
            // Inputs are appended in position order. Joined applies only
            // to inputs older than the request's own target.
            if self.turns[index].input.position() > through
                || (cause == Cause::Joined && Some(index) == self.index.current)
            {
                break;
            }
            self.finish(index, cause, position);
            closed(index);
        }
    }

    fn finish(&mut self, index: usize, cause: Cause, position: u64) {
        if self.index.open.remove(&index) {
            self.turns[index].end = Some(TurnEnd { cause, position });
        }
    }
}

fn as_u64(attempt: usize) -> u64 {
    u64::try_from(attempt).unwrap_or(u64::MAX)
}

impl TurnEnd {
    /// A model's reply and its request-end fact commit together.
    pub fn fork_position(&self) -> Option<u64> {
        match self.cause {
            Cause::Replied => super::reply_boundary(self.position),
            Cause::Completed | Cause::Terminal => Some(self.position),
            _ => None,
        }
    }
}
