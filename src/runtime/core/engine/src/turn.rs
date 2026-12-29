//! One turn of one conversation, under its hold: seal what a dead turn left
//! open, run unstarted calls, make model requests while work is due, and end
//! when nothing is left to do now.

use std::{
    cell::RefCell,
    sync::Arc,
    time::{Duration, SystemTime},
};

use serde_json::{Value, json};
use syzygy_runtime_contracts::{
    OutputChannel,
    session::{SessionMessage, ToolRequest},
};
use syzygy_runtime_storage::{Hold, LogError, NewEntry, Query, Write};
use syzygy_session_policy::{SessionPolicy, wait_for_recovery};

use crate::{
    Append, Conversation, Engine, Error, Kind, ToolSet,
    configuration::Configuration,
    entries::{self, Meta, RECOVERED, hold_key, kinds::*, sources},
    model::partial,
    read::{self, ControlAction, Fact, RequestEnd, RequestStart, Status},
    state::{self, Schedule, State},
    time,
    tools::Execution,
    workflows::{self, Dispatch},
};

mod calls;
mod standing;

pub(crate) use standing::{continuation_text, notice};

const SCHEMA_LOOP: &str = "Repeated tool argument schema failures. The rejected calls did not execute; inspect the tool schema and model provider before retrying.";
const SLICE_FINISHED: &str = "Execution slice finished with work remaining";
const INTERRUPTED: &str = "Execution was interrupted. Previously dispatched work may still be running. Inspect retained job IDs and results before intentionally starting new work.";

/// Whether a turn ran.
#[derive(Clone, Debug, PartialEq)]
pub enum Turned {
    /// Another worker holds the conversation.
    Busy,
    Ran(TurnOutcome),
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct TurnOutcome {
    pub ended: Ended,
    /// Model requests made.
    pub requests: usize,
    /// Tool calls run.
    pub calls: usize,
    /// The turn sealed what a dead turn left open.
    pub recovered: bool,
}

/// Why a turn ended.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum Ended {
    /// Nothing is left to do until something arrives.
    #[default]
    Idle,
    /// Tool results or asynchronous returns are outstanding.
    Waiting,
    /// An automatic continuation is due at this time.
    Scheduled(SystemTime),
    /// The provider rejected a request, or the context could not be
    /// compacted to fit; new input resumes it.
    Blocked,
    NeedsInput,
    Stopped,
    Cancelled,
    /// A terminal tool result ended the turn.
    Completed,
    /// A model or workflow slice ended. Requeue immediately.
    Yielded,
}

pub(crate) enum Next {
    Continue,
    Sleep(Duration),
    End(Ended),
}

#[derive(Clone, Copy)]
pub(crate) enum Interrupt {
    Steered,
    Reconfigured,
    Stopped,
    Cancelled,
}

impl From<Interrupt> for read::Interrupt {
    fn from(interrupt: Interrupt) -> Self {
        match interrupt {
            Interrupt::Steered => Self::Steered,
            Interrupt::Reconfigured => Self::Reconfigured,
            Interrupt::Stopped => Self::Stopped,
            Interrupt::Cancelled => Self::Cancelled,
        }
    }
}

/// Entries other writers landed while this turn ran.
#[derive(Default)]
pub(crate) struct Seen {
    pub operator: bool,
    pub reconfigured: bool,
    pub permissions_changed: bool,
    pub stop: bool,
    pub cancel: bool,
}

impl Seen {
    pub fn interrupt(&self) -> Option<Interrupt> {
        if self.cancel {
            Some(Interrupt::Cancelled)
        } else if self.stop {
            Some(Interrupt::Stopped)
        } else if self.reconfigured {
            Some(Interrupt::Reconfigured)
        } else if self.operator {
            Some(Interrupt::Steered)
        } else {
            None
        }
    }
}

#[test]
fn reconfiguration_discards_partial_output_but_respects_stop_and_cancel() {
    let mut seen = Seen {
        operator: true,
        reconfigured: true,
        ..Seen::default()
    };
    assert!(matches!(seen.interrupt(), Some(Interrupt::Reconfigured)));
    seen.stop = true;
    assert!(matches!(seen.interrupt(), Some(Interrupt::Stopped)));
    seen.cancel = true;
    assert!(matches!(seen.interrupt(), Some(Interrupt::Cancelled)));
}

pub(crate) struct Turn<'e> {
    pub engine: &'e Engine,
    pub conversation: Conversation,
    pub(crate) hold: Hold,
    dispatch: Dispatch,
    /// The newest position this turn knows the conversation holds.
    pub newest: u64,
    pub policy: SessionPolicy,
    pub seen: Seen,
    pub outcome: TurnOutcome,
    /// The root conversation and the nearest workflow, once looked up.
    scope: Option<(String, Option<String>)>,
    /// The turn goes now, until it first runs calls or a model request.
    now: bool,
    /// The tools this turn's newest model request offered, by invocation:
    /// that request's calls run with them.
    pub journal: Option<crate::configuration::Journal>,
    pub offered: Option<(String, Arc<ToolSet>)>,
}

impl Engine {
    /// Run one turn of the conversation unless another worker holds it. A
    /// workflow run's turn is its driver.
    pub fn turn(&self, conversation: &str) -> Result<Turned, Error> {
        self.run_turn(conversation, false)
    }

    /// Run one turn that goes now, as when a host asks a conversation to
    /// continue: a model request even when no input waits, and work an
    /// automatic continuation holds for later runs at once. A block, a
    /// question for the operator, outstanding returns with nothing new and a
    /// cancel still hold the conversation, as they do for any turn.
    pub fn turn_now(&self, conversation: &str) -> Result<Turned, Error> {
        self.run_turn(conversation, true)
    }

    fn run_turn(&self, conversation: &str, now: bool) -> Result<Turned, Error> {
        let key = hold_key(self.workspace(), conversation);
        let Some(hold) = self.log().hold_in(self.workspace(), &key)? else {
            return Ok(Turned::Busy);
        };
        let conversation = self.conversation(conversation)?;
        if conversation.kind == Kind::Workflow {
            return crate::workflows::drive(self, &conversation, hold).map(Turned::Ran);
        }
        let dispatch = workflows::dispatch(self, &conversation)?;
        if dispatch == Dispatch::Blocked {
            return Ok(Turned::Ran(TurnOutcome {
                ended: Ended::Blocked,
                ..TurnOutcome::default()
            }));
        }
        let turn = Turn {
            engine: self,
            conversation,
            hold,
            dispatch,
            newest: 0,
            policy: SessionPolicy::default(),
            seen: Seen::default(),
            outcome: TurnOutcome::default(),
            scope: None,
            now,
            journal: None,
            offered: None,
        };
        turn.run().map(Turned::Ran)
    }
}

impl Turn<'_> {
    /// What to do next: the state's answer, except that a turn asked to go
    /// now runs held calls and makes a model request instead of waiting or
    /// ending idle, once.
    fn schedule(&mut self, state: &State) -> Schedule {
        let schedule = state.next(self.engine.now());
        if !self.now {
            return schedule;
        }
        match schedule {
            Schedule::Wait(_) if state.unstarted().is_some() => Schedule::Calls,
            Schedule::Wait(_) | Schedule::Idle => Schedule::Model,
            Schedule::Calls | Schedule::Model => schedule,
            _ => {
                self.now = false;
                schedule
            }
        }
    }

    fn run(mut self) -> Result<TurnOutcome, Error> {
        let mut state = self.load(None)?;
        if state.next(self.engine.now()) == Schedule::Recover {
            self.recover(&state)?;
            self.outcome.recovered = true;
            state = self.load(Some(state))?;
        }
        loop {
            self.alive()?;
            let schedule = self.schedule(&state);
            match self.dispatch {
                Dispatch::Blocked => return self.finish(state, Ended::Blocked),
                Dispatch::Closed if schedule == Schedule::Calls => self.seen.cancel = true,
                Dispatch::Closed => return self.finish(state, Ended::Cancelled),
                _ => {}
            }
            if schedule == Schedule::Calls {
                self.now = false;
            }
            let next = match schedule {
                // This turn closes what it opens before going on, so an open
                // request or call now is another worker's.
                Schedule::Recover => return Err(Error::Lost),
                Schedule::Calls => self.calls(&state)?,
                Schedule::Model
                    if self.outcome.requests >= self.engine.settings().max_iterations =>
                {
                    // The pending input or result already makes this
                    // conversation runnable. Scheduling adds no model input.
                    Next::End(Ended::Yielded)
                }
                Schedule::Model => self.generate(&state)?,
                Schedule::Wait(at) => Next::End(Ended::Scheduled(time(at))),
                Schedule::Blocked => Next::End(Ended::Blocked),
                Schedule::NeedsInput => Next::End(Ended::NeedsInput),
                Schedule::Waiting => Next::End(Ended::Waiting),
                Schedule::Idle => Next::End(Ended::Idle),
                Schedule::Cancelled => Next::End(Ended::Cancelled),
            };
            match next {
                Next::Continue => {}
                Next::Sleep(delay) => self.pause(delay)?,
                Next::End(ended) => return self.finish(state, ended),
            }
            state = self.load(Some(state))?;
        }
    }

    /// The end of the turn, where agent completion hooks in
    /// (`settle_agent`): a final text reply completes a text-mode agent, and
    /// an explicit-mode phase root agent or one-shot agent that ended in
    /// prose gets a repair continuation.
    fn finish(mut self, state: Arc<State>, ended: Ended) -> Result<TurnOutcome, Error> {
        self.outcome.ended = self.settle_agent(state, ended)?;
        Ok(self.outcome)
    }

    /// The conversation as it is now, carried on from what this turn last
    /// read of it.
    fn load(&mut self, known: Option<Arc<State>>) -> Result<Arc<State>, Error> {
        let id = &self.conversation.id;
        let state = match known {
            Some(known) => known.refresh(self.engine, id)?,
            None => state::load(self.engine, id)?,
        };
        // A turn can straddle termination and reuse of its conversation ID.
        // Do not run the replacement assignment under the previous spec.
        if self.conversation.kind == Kind::Agent {
            let term = state
                .statuses
                .iter()
                .rev()
                .find_map(|(_, status)| match status {
                    Status::Reopened { term } => Some(*term),
                    _ => None,
                })
                .unwrap_or(1);
            if term != self.conversation.term {
                return Err(Error::Lost);
            }
        }
        self.newest = state.newest;
        self.seen = Seen::default();
        Ok(state)
    }

    /// The configuration the conversation keeps in its log, if it does.
    pub(crate) fn configuration(&mut self, state: &State) -> Result<Option<Configuration>, Error> {
        if state.configuration_term != Some(self.conversation.term) {
            return Ok(None);
        }
        self.engine
            .configuration_at(&self.conversation.id, state.newest)
            .map(Some)
    }

    pub(crate) fn alive(&mut self) -> Result<(), Error> {
        if self.hold.alive() {
            Ok(())
        } else {
            Err(Error::Lost)
        }
    }

    /// Claim a provider request, tool call or evidence selection. A phase
    /// completion can race the claim without writing to this participant.
    /// Recheck the phase if the run or its executor moved first.
    pub(crate) fn try_claim(&mut self, entry: &NewEntry) -> Result<bool, Error> {
        let mut journal = self.journal.take();
        let mut batch = vec![];
        if let Some(journal) = &journal
            && !journal.entries.is_empty()
        {
            batch.push(entry.clone());
            batch.extend(journal.entries.iter().cloned());
        }
        while let Dispatch::Ready(admission) = &self.dispatch {
            let mut writes = vec![Write {
                conversation: &self.conversation.id,
                after: Some(self.newest),
                entries: std::slice::from_ref(entry),
            }];
            if !batch.is_empty() {
                writes[0].entries = &batch;
            }
            if let Some(journal) = &journal
                && !journal.definitions.is_empty()
            {
                writes.push(Write {
                    conversation: crate::configuration::DEFINITIONS,
                    after: None,
                    entries: &journal.definitions,
                });
            }
            writes.extend(admission.checks());
            match self
                .engine
                .log()
                .append_held(self.engine.workspace(), &writes, &mut self.hold)
            {
                Ok(appended) => {
                    // A joined claim may belong to another worker, even if
                    // the append succeeded after reconciliation.
                    let Some(claim) = appended.first() else {
                        return Err(Error::Lost);
                    };
                    if !claim.new {
                        return Err(Error::Lost);
                    }
                    self.alive()?;
                    self.newest = claim.position + batch.len().saturating_sub(1) as u64;
                    return Ok(true);
                }
                Err(LogError::Reused) => {
                    drop(writes);
                    let Some(journal) = journal.as_mut().filter(|j| !j.definitions.is_empty())
                    else {
                        return Err(LogError::Reused.into());
                    };
                    let definitions = std::mem::take(&mut journal.definitions);
                    journal.definitions = self.engine.still_unsaved(definitions)?;
                }
                Err(LogError::Stale) => {
                    let changed = self.observe()? > 0;
                    let current = workflows::dispatch(self.engine, &self.conversation)?;
                    if !changed && current == self.dispatch {
                        return Err(Error::Lost);
                    }
                    self.dispatch = current;
                    if changed {
                        return Ok(false);
                    }
                }
                Err(error) => return Err(error.into()),
            }
        }
        Ok(false)
    }

    /// A conversation or summary request covers exactly the state read.
    pub(crate) fn start_model(&mut self, start: &mut RequestStart) -> Result<bool, Error> {
        self.engine
            .host()
            .reserve_request(&self.conversation)
            .map_err(Error::host)?;
        let entry = self.engine.model_entry(start)?;
        let claimed = self.try_claim(&entry);
        if !matches!(claimed, Ok(true))
            && let Some(hash) = entry.metadata.get(crate::files::REQUEST_HASH)
        {
            // The claim decides what happens next. Failing to tidy up an
            // unused audit must not replace that answer.
            let _ = self.engine.forget_files([hash.as_str()]);
        }
        if !claimed? {
            return Ok(false);
        }
        // Boundary records do not spend a forced turn. Only an admitted request does.
        self.now = false;
        self.outcome.requests += 1;
        self.seen.operator = false;
        self.seen.reconfigured = false;
        Ok(true)
    }

    /// Read what other writers landed since this turn last looked, and
    /// return how many entries that was. Entries only a turn of this
    /// conversation writes mean another worker runs it now, so this turn has
    /// lost it, whatever its hold says.
    pub(crate) fn observe(&mut self) -> Result<usize, Error> {
        let here = Query::conversation(self.engine.workspace(), &self.conversation.id);
        let landed = self.engine.log().read(&here.after(self.newest))?;
        for entry in &landed {
            self.newest = self.newest.max(entry.position);
            // A turn's pending entries land with its call's result message,
            // so a pending entry alone is a host awaiting what it launched
            // or spawned under this conversation, such as from a tool's
            // handler.
            let turn_message = entry.kind == MESSAGE
                && ["reply:", "result:", "notice:"]
                    .iter()
                    .any(|prefix| entry.id.starts_with(prefix));
            if turn_message || [SPEC, MODEL, MODEL_END, CALL, OUTPUT].contains(&entry.kind.as_str())
            {
                return Err(Error::Lost);
            }
            match read::decode(entry)? {
                Some(Fact::Control(control)) => match control.action {
                    ControlAction::Stop => self.seen.stop = true,
                    ControlAction::Cancel => self.seen.cancel = true,
                    _ => {}
                },
                Some(Fact::Status(Status::Ended { .. })) => self.seen.cancel = true,
                Some(Fact::ConfigChanged(_)) if crate::configuration::permissions_only(entry) => {
                    self.seen.permissions_changed = true;
                }
                Some(Fact::ConfigChanged(_)) => self.seen.reconfigured = true,
                Some(fact) if fact.message().is_some_and(|message| message.steers()) => {
                    self.seen.operator = true;
                }
                _ => {}
            }
        }
        Ok(landed.len())
    }

    /// Append after the newest position this turn knows, observing whatever
    /// landed meanwhile, until the entries land.
    pub(crate) fn write(&mut self, own: &[NewEntry], appends: &[Append]) -> Result<(), Error> {
        while !self.try_write(own, appends)? {}
        Ok(())
    }

    /// One attempt: false when other entries landed first. They are
    /// observed before returning.
    pub(crate) fn try_write(
        &mut self,
        own: &[NewEntry],
        appends: &[Append],
    ) -> Result<bool, Error> {
        let mut writes = vec![Write {
            conversation: &self.conversation.id,
            after: Some(self.newest),
            entries: own,
        }];
        writes.extend(appends.iter().map(|append| Write {
            conversation: &append.conversation,
            after: None,
            entries: &append.entries,
        }));
        let result =
            self.engine
                .log()
                .append_held(self.engine.workspace(), &writes, &mut self.hold);
        drop(writes);
        match result {
            Ok(appended) => {
                let landed = appended
                    .iter()
                    .take(own.len())
                    .map(|landed| landed.position)
                    .max();
                self.newest = self.newest.max(landed.unwrap_or_default());
                if self.conversation.kind == Kind::Agent && own.iter().any(|e| e.kind == MESSAGE) {
                    workflows::feeds::publish(self.engine, &self.conversation)?;
                }
                Ok(true)
            }
            Err(LogError::Stale) => {
                if self.observe()? > 0 {
                    return Ok(false);
                }
                // Nothing newer, yet the position moved: the conversation
                // was removed, or removed and made again.
                let here = Query::conversation(self.engine.workspace(), &self.conversation.id);
                if self.engine.log().read(&here.limit(1))?.is_empty() {
                    Err(Error::NotFound(format!(
                        "conversation {:?}",
                        self.conversation.id
                    )))
                } else {
                    Err(Error::Lost)
                }
            }
            Err(error) => Err(error.into()),
        }
    }

    /// Wait before an in-turn retry, ending early for new input, a stop or a
    /// cancel.
    fn pause(&mut self, delay: Duration) -> Result<(), Error> {
        let clock = Arc::clone(&self.engine.settings().clock);
        let turn = RefCell::new(self);
        wait_for_recovery(
            delay.as_secs_f64(),
            || turn.borrow_mut().alive(),
            || {
                let mut turn = turn.borrow_mut();
                turn.observe()?;
                Ok(turn.seen.interrupt().is_some())
            },
            |seconds| {
                clock.sleep(Duration::from_secs_f64(seconds));
                Ok(())
            },
        )
    }

    /// Seal what a dead turn left open, never repeating it: a model request
    /// ends interrupted with the output that became durable, a claimed call
    /// gets an interrupted result, and calls that never started are
    /// skipped. Nothing here wakes the conversation. A summary or evidence
    /// request that was cut off interrupted none of the conversation's own
    /// work, so its input stays pending and compaction is simply tried again.
    fn recover(&mut self, state: &State) -> Result<(), Error> {
        let failure = json!({
            "kind": "execution_interrupted",
            "message": "Model execution was interrupted.",
            "certainty": "unknown_outcome",
            "retry_safe": false,
        });
        let mut own = Vec::new();
        let interrupted_work = state
            .open_runs()
            .iter()
            .any(|run| run.start.purpose.is_none())
            || !state.open_calls().is_empty()
            || state.unstarted().is_some();
        for run in state.open_runs() {
            let invocation = &run.start.invocation;
            let mut end = RequestEnd::interrupted(invocation, read::Interrupt::Recovered);
            end.failure = Some(failure.clone().into());
            // A summary or evidence request leaves no reply behind.
            let (text, reasoning) = match run.start.purpose {
                None => self.fragments(invocation)?,
                Some(_) => Default::default(),
            };
            if !blank(&text) || !blank(&reasoning) {
                let message = partial(
                    invocation,
                    &run.start.profile,
                    &run.start.binding,
                    &text,
                    &reasoning,
                    Some(&failure),
                    false,
                )?;
                end.reply = Some(message.message_id().to_owned());
                own.push(self.model_message(&message)?);
            }
            own.push(entries::model_end(&end));
        }
        for claim in state.open_calls() {
            let request = ToolRequest::new(&claim.call_id, &claim.tool, "")?;
            let intent = self.engine.log().read(
                &Query::conversation(self.engine.workspace(), &self.conversation.id)
                    .ids(&[&entries::ids::intent(&claim.call_id)]),
            )?;
            let interrupted = Execution::interrupted(
                request.name(),
                intent.first().and_then(|e| e.body.as_str()),
            );
            own.push(self.receipt(&claim.reply, &request, &interrupted, true, false)?);
        }
        if let Some((reply, requests)) = state.unstarted() {
            for request in requests {
                let skipped = Execution::skipped(
                    "interrupted",
                    "tool call not started: execution was interrupted",
                    request.name(),
                );
                own.push(self.receipt(reply.id(), request, &skipped, false, false)?);
            }
        }
        if interrupted_work {
            let mut recovery = notice(
                format!("{RECOVERED}{}", state.newest),
                INTERRUPTED.into(),
                None,
            )?;
            // A workflow executor cannot leave its caller waiting forever
            // after sealing a dead request. Wake it on the recovery record
            // itself, never by reissuing an already claimed tool call.
            if crate::Agent::assignment(&self.conversation).is_some_and(|a| a.workflow.is_some())
                && !state.cancelled()
                && state
                    .runs
                    .last()
                    .is_some_and(|r| r.position > state.barrier())
            {
                recovery = recovery.with("wake", "true");
            }
            own.push(recovery);
        }
        self.write(&own, &[])
    }

    /// The output an invocation made durable, as (text, reasoning).
    fn fragments(&self, invocation: &str) -> Result<(String, String), Error> {
        let filter = [("invocation", invocation)];
        let query = Query::conversation(self.engine.workspace(), &self.conversation.id)
            .kinds(&[OUTPUT])
            .metadata(&filter);
        let (mut text, mut reasoning) = (String::new(), String::new());
        for entry in self.engine.log().read(&query)? {
            if let Some(Fact::Output(output)) = read::decode(&entry)? {
                match output.channel {
                    OutputChannel::Reasoning => reasoning.push_str(&output.text),
                    OutputChannel::Text => text.push_str(&output.text),
                }
            }
        }
        Ok((text, reasoning))
    }

    /// The entry for a message the model wrote.
    pub(crate) fn model_message(&self, message: &SessionMessage) -> Result<NewEntry, Error> {
        entries::message(
            message,
            &Value::Null,
            Meta {
                source: sources::MODEL,
                actor: self.conversation.metadata.get("actor").map(String::as_str),
                wake: false,
                answers: None,
            },
        )
    }
}

/// Blank as FCA judges it: only whitespace and information separators.
pub(crate) fn blank(text: &str) -> bool {
    text.chars()
        .all(|c| c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c))
}
