//! One turn of one conversation, under its hold: seal what a dead turn left
//! open, run unstarted calls, make model requests while work is due, and end
//! when nothing is left to do now.

use std::{
    cell::RefCell,
    collections::BTreeSet,
    sync::Arc,
    time::{Duration, SystemTime},
};

use serde_json::{Map, Value, json};
use syzygy_runtime_contracts::{
    MessageDirection, OutputChannel,
    session::{self, MessageContent, SessionMessage, ToolRequest},
};
use syzygy_runtime_storage::{Hold, LogError, NewEntry, Query, Write};
use syzygy_session_policy::{SessionPolicy, wait_for_recovery};

use crate::{
    Append, Conversation, Engine, Error, Kind, ToolContext, ToolSet,
    configuration::Configuration,
    entries::{self, Meta, RECOVERED, hold_key, kinds::*, sources},
    host::answer,
    model::{TRUNCATED, partial},
    read::{self, Awaiting, CallStart, ControlAction, Fact, RequestEnd, RequestStart, Status},
    state::{self, Schedule, State},
    time,
    tools::{self, Execution},
    workflows::{self, Dispatch},
};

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
    /// The turn made its limit of model requests; more work is ready.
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

#[derive(Clone, Copy)]
enum Skip {
    Terminal,
    Reconfigured,
    Cancelled,
    Stopped,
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
    /// The newest configuration this turn read, which the next carries on from.
    configuration: Option<Configuration>,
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
            configuration: None,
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
                    self.yield_turn(&state)?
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
        let known = self.configuration.take();
        let id = &self.conversation.id;
        self.configuration = Some(self.engine.configuration_since(id, known, state.newest)?);
        Ok(self.configuration.clone())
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
            let interrupted = Execution::interrupted(request.name());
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
            own.push(notice(
                format!("{RECOVERED}{}", state.newest),
                INTERRUPTED.into(),
                None,
            )?);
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

    /// Run the newest reply's unstarted calls in order. Each is claimed,
    /// run with trusted context and answered by one result. A terminal
    /// result, a stop or a cancel skips the rest.
    fn calls(&mut self, state: &State) -> Result<Next, Error> {
        let Some((reply, requests)) = state.unstarted() else {
            return Ok(Next::Continue);
        };
        let reply_id = reply.id().to_owned();
        let invocation = reply
            .result("invocation")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let mut skip = if state.cancelled() || self.seen.cancel {
            Some(Skip::Cancelled)
        } else if state.barrier() > reply.position() {
            Some(Skip::Stopped)
        } else if state.last_config_change > reply.position() {
            Some(Skip::Reconfigured)
        } else {
            None
        };
        // A reply's calls run with the tools its request offered when this
        // turn made the request; otherwise the host is asked again.
        let offered = self
            .offered
            .take()
            .filter(|(offered, _)| *offered == invocation)
            .map(|(_, tools)| tools);
        let through = state
            .runs
            .iter()
            .rev()
            .find(|run| run.start.invocation == invocation)
            .ok_or_else(|| Error::Invalid("missing request for call".into()))?
            .start
            .through;
        let refresh = (state.last_permission_change > through).then_some(state.newest);
        let tools = match (skip, offered.filter(|_| refresh.is_none())) {
            (None, Some(tools)) => Some(tools),
            (None, None) => match answer(self.engine.recover_tools(
                &self.conversation,
                through,
                refresh,
            ))? {
                Ok(tools) => Some(tools),
                // The batch waits, unclaimed, for its continuation.
                Err(failure) => return self.interrupted(state, failure),
            },
            (Some(_), _) => None,
        };
        let operator = state
            .pending_input()
            .any(|message| message.source == sources::OPERATOR);
        let mut signature = Vec::new();
        let mut structural = true;
        for (index, request) in requests.iter().enumerate() {
            let claim = CallStart {
                call_id: request.id().to_owned(),
                tool: request.name().to_owned(),
                reply: reply_id.clone(),
                invocation: invocation.clone(),
            };
            let mut context = None;
            if skip.is_none() {
                context = Some(self.context(&claim)?);
                if !self.claim(entries::call(&claim))? {
                    if self.dispatch == Dispatch::Blocked {
                        return Ok(Next::End(Ended::Blocked));
                    }
                    // Nothing was claimed. Re-read policy and resume only the
                    // unstarted calls, including after a concurrent settings edit.
                    if self.seen.permissions_changed
                        && !self.seen.reconfigured
                        && self.stopping().is_none()
                        && matches!(self.dispatch, Dispatch::Ready(_))
                    {
                        return Ok(Next::Continue);
                    }
                    skip = Some(self.stopping().unwrap_or(if self.seen.reconfigured {
                        Skip::Reconfigured
                    } else {
                        Skip::Cancelled
                    }));
                }
            }
            let (None, Some(tools), Some(context)) = (skip, tools.as_deref(), context) else {
                structural = false;
                let entry = self.skipped(&reply_id, request, skip.unwrap_or(Skip::Cancelled))?;
                self.write(&[entry], &[])?;
                continue;
            };
            let mut execution = tools::execute(tools, request, &context);
            self.outcome.calls += 1;
            if let Some(message) = execution.stop.take() {
                // The call stays claimed and open, as if this worker had
                // stopped; the next turn seals it.
                return Err(Error::Host(message));
            }
            match &execution.invalid {
                Some(violations) => signature.push((request.name().to_owned(), violations.clone())),
                None => structural = false,
            }
            if execution.terminal {
                // The rest are skipped in the same append, so the batch is
                // over even if this worker dies next.
                let rest = requests[index + 1..]
                    .iter()
                    .map(|request| self.skipped(&reply_id, request, Skip::Terminal))
                    .collect::<Result<Vec<_>, _>>()?;
                self.settle(&reply_id, request, execution, rest)?;
                return Ok(Next::End(Ended::Completed));
            }
            self.settle(&reply_id, request, execution, Vec::new())?;
        }
        match self.stopping().or(skip) {
            Some(Skip::Cancelled) => return Ok(Next::End(Ended::Cancelled)),
            Some(Skip::Stopped) => return Ok(Next::End(Ended::Stopped)),
            Some(Skip::Terminal) => return Ok(Next::End(Ended::Completed)),
            None | Some(Skip::Reconfigured) => {}
        }
        // A batch of nothing but schema failures counts toward the loop
        // limit, unless the operator has spoken since.
        let signature = if structural && !operator && !self.seen.operator {
            signature
        } else {
            Vec::new()
        };
        let names: BTreeSet<String> = signature.iter().map(|(name, _)| name.clone()).collect();
        if self.policy.observe_tool_failures(signature) {
            let failure = json!({
                "kind": "tool_schema_loop",
                "message": SCHEMA_LOOP,
                "certainty": "not_started",
                "retry_safe": false,
                "tools": names,
            });
            let schedule = self.continuation(state, None);
            let covered = self.newest;
            return self.continue_later(state, failure, schedule, covered, Vec::new());
        }
        Ok(Next::Continue)
    }

    /// A stop or cancel this turn has seen.
    fn stopping(&self) -> Option<Skip> {
        match self.seen.interrupt() {
            Some(Interrupt::Cancelled) => Some(Skip::Cancelled),
            Some(Interrupt::Stopped) => Some(Skip::Stopped),
            _ => None,
        }
    }

    /// A call or evidence selection can proceed across unrelated input,
    /// unlike a provider request prepared from a specific conversation view.
    pub(crate) fn claim(&mut self, entry: NewEntry) -> Result<bool, Error> {
        loop {
            if self.stopping().is_some()
                || (entry.kind == CALL && (self.seen.reconfigured || self.seen.permissions_changed))
                || matches!(self.dispatch, Dispatch::Closed | Dispatch::Blocked)
            {
                return Ok(false);
            }
            if self.try_claim(&entry)? {
                return Ok(true);
            }
        }
    }

    /// The result for a call that never ran.
    fn skipped(
        &self,
        reply_id: &str,
        request: &ToolRequest,
        skip: Skip,
    ) -> Result<NewEntry, Error> {
        let (kind, message) = match skip {
            Skip::Terminal => ("skipped", "tool call skipped after terminal completion"),
            Skip::Cancelled => ("cancelled", "tool call cancelled before execution"),
            Skip::Stopped => ("stopped", "tool call stopped before execution"),
            Skip::Reconfigured => (
                "skipped",
                "Settings changed before execution. Request this tool again if still needed.",
            ),
        };
        let skipped = Execution::skipped(kind, message, request.name());
        self.receipt(reply_id, request, &skipped, false, false)
    }

    /// Record a call's result, what it did, its pending return, its entries
    /// for other conversations and `rest` in one append.
    fn settle(
        &mut self,
        reply_id: &str,
        request: &ToolRequest,
        execution: Execution,
        rest: Vec<NewEntry>,
    ) -> Result<(), Error> {
        let mut execution = execution;
        self.engine.bound_tool_text(&mut execution)?;
        execution.parts = self.engine.store_parts(execution.parts)?;
        let wake = !execution.terminal;
        let mut own = vec![self.receipt(reply_id, request, &execution, true, wake)?];
        for (n, effect) in execution.effects.iter().enumerate() {
            own.push(entries::effect(request.id(), request.name(), n + 1, effect));
        }
        if let Some(pending) = &execution.pending {
            own.push(entries::pending(&Awaiting {
                handle: pending.handle.clone(),
                kind: pending.kind.clone(),
                call_id: Some(request.id().to_owned()),
                tool: Some(request.name().to_owned()),
                detail: pending.detail.clone(),
            }));
        }
        let mut others: Vec<Append> = Vec::new();
        for append in execution.appends {
            if append.conversation == self.conversation.id {
                own.extend(append.entries);
            } else if let Some(merged) = others
                .iter_mut()
                .find(|other| other.conversation == append.conversation)
            {
                merged.entries.extend(append.entries);
            } else {
                others.push(append);
            }
        }
        own.extend(rest);
        self.write(&own, &others)
    }

    /// The result message for one request.
    fn receipt(
        &self,
        reply_id: &str,
        request: &ToolRequest,
        execution: &Execution,
        claimed: bool,
        wake: bool,
    ) -> Result<NewEntry, Error> {
        let (text, result) = tools::receipt(request.name(), execution);
        let correlation = session::correlation(reply_id, request.id(), request.name())?;
        let content = MessageContent::new(
            text,
            sources::TOOL,
            Some(correlation),
            Some(result),
            Vec::new(),
        )?;
        let message = SessionMessage::new(
            entries::result_id(request.id()),
            MessageDirection::Incoming,
            Arc::new(content),
            0,
        )?;
        entries::message(
            &message,
            &Value::Null,
            Meta {
                source: sources::TOOL,
                actor: None,
                wake,
                answers: claimed.then(|| entries::call_id(request.id())),
            },
        )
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

    fn context(&mut self, claim: &CallStart) -> Result<ToolContext, Error> {
        let (chat, workflow) = self.scope()?;
        let conversation = &self.conversation;
        Ok(ToolContext {
            engine: self.engine.clone(),
            workspace: conversation.workspace.clone(),
            chat,
            conversation: conversation.id.clone(),
            kind: conversation.kind,
            agent: (conversation.kind == Kind::Agent).then(|| conversation.id.clone()),
            workflow,
            actor: conversation.metadata.get("actor").cloned(),
            invocation: claim.invocation.clone(),
            request_message: claim.reply.clone(),
            call_id: claim.call_id.clone(),
            tool: claim.tool.clone(),
            idempotency_key: format!(
                "{}:{}:{}",
                conversation.workspace, conversation.id, claim.call_id
            ),
        })
    }

    /// The root conversation and the nearest workflow run.
    fn scope(&mut self) -> Result<(String, Option<String>), Error> {
        if let Some(scope) = &self.scope {
            return Ok(scope.clone());
        }
        let mut current = self.conversation.clone();
        let mut workflow = None;
        for _ in 0..256 {
            if workflow.is_none() && current.kind == Kind::Workflow {
                workflow = Some(current.id.clone());
            }
            let Some(parent) = current.parent.clone() else {
                let scope = (current.id, workflow);
                self.scope = Some(scope.clone());
                return Ok(scope);
            };
            current = self.engine.conversation(&parent)?;
        }
        Err(Error::Invalid("conversations nest too deeply".into()))
    }

    /// The conversation told about this one's interruptions: the spec's
    /// `returns_to`, or the parent. A workflow run never runs a model, so a
    /// phase agent's notices go on to the conversation that launched the
    /// run. None when there is no such conversation any more.
    fn supervisor(&self) -> Result<Option<String>, Error> {
        let returns = self
            .conversation
            .spec
            .as_ref()
            .and_then(|spec| spec.get("returns_to"));
        let mut supervisor = returns
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or_else(|| self.conversation.parent.clone());
        for _ in 0..256 {
            let Some(id) = &supervisor else {
                return Ok(None);
            };
            let found = match self.engine.conversation(id) {
                Ok(found) => found,
                Err(Error::NotFound(_)) => return Ok(None),
                Err(error) => return Err(error),
            };
            if found.kind != Kind::Workflow {
                return Ok(supervisor);
            }
            supervisor = found.parent;
        }
        Err(Error::Invalid("conversations nest too deeply".into()))
    }

    /// A notice for the supervising conversation, which wakes it. Its id
    /// makes a repeated notice join the first.
    fn report(
        &self,
        id: String,
        text: String,
        result: Map<String, Value>,
    ) -> Result<Option<Append>, Error> {
        let Some(supervisor) = self.supervisor()? else {
            return Ok(None);
        };
        let content = MessageContent::new(text, sources::RUNTIME, None, Some(result), Vec::new())?;
        let message = SessionMessage::new(id, MessageDirection::Incoming, Arc::new(content), 0)?;
        let entry = entries::message(
            &message,
            &Value::Null,
            Meta {
                source: sources::CHILD,
                actor: None,
                wake: true,
                answers: None,
            },
        )?;
        Ok(Some(Append {
            conversation: supervisor,
            entries: vec![entry],
        }))
    }

    /// Write `own` with the supervisor's notice in the same append. A
    /// supervisor that is gone needs no notice.
    fn write_reporting(&mut self, own: &[NewEntry], report: Option<Append>) -> Result<(), Error> {
        let Some(report) = report else {
            return self.write(own, &[]);
        };
        match self.write(own, std::slice::from_ref(&report)) {
            Err(Error::Invalid(_)) => self.write(own, &[]),
            written => written,
        }
    }

    /// The next continuation's attempt and time: 30·2^(n−1) seconds, at
    /// most 300, or longer when the provider asked, up to a day.
    pub(crate) fn continuation(&self, state: &State, retry_after: Option<Duration>) -> (u32, u64) {
        let settings = self.engine.settings();
        let attempt = state.continuation_attempt();
        let requested = retry_after
            .unwrap_or_default()
            .min(Duration::from_secs(86_400));
        let delay = settings
            .continuation
            .saturating_mul(2_u32.pow(attempt.clamp(1, 5) - 1))
            .min(settings.continuation_cap)
            .max(requested);
        (attempt, self.engine.later(delay))
    }

    /// A host port could not answer now: continue later with its failure.
    /// What the turn has read is covered, so only newer input resumes the
    /// conversation sooner.
    pub(crate) fn interrupted(&mut self, state: &State, failure: Value) -> Result<Next, Error> {
        self.now = false;
        let schedule = self.continuation(state, None);
        self.continue_later(state, failure, schedule, state.newest, Vec::new())
    }

    /// Continue automatically later: a notice the model will read, a
    /// `retry` status that holds the work until its time unless input past
    /// `covered` arrives, and a notice to the supervisor at attempts 1, 4,
    /// 16 and 64.
    pub(crate) fn continue_later(
        &mut self,
        state: &State,
        failure: Value,
        (attempt, at): (u32, u64),
        covered: u64,
        mut own: Vec<NewEntry>,
    ) -> Result<Next, Error> {
        let n = state.statuses.len() + 1;
        let detail = if failure["kind"] == "provider_truncated" {
            TRUNCATED.trim_end_matches('.')
        } else {
            failure
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or(SLICE_FINISHED)
        };
        let mut result = Map::new();
        result.insert(
            "continuation".into(),
            json!({"attempt": attempt, "resume_at": seconds(at)}),
        );
        result.insert("failure".into(), failure.clone());
        own.push(notice(
            format!("notice:status:{n}"),
            continuation_text(detail),
            Some(result),
        )?);
        own.push(entries::status(
            n,
            json!({"state": "retry", "at": at, "attempt": attempt, "position": covered, "failure": failure}),
        ));
        let reported = failure.get("kind").and_then(Value::as_str) != Some("completion_required");
        let report = if matches!(attempt, 1 | 4 | 16 | 64) && reported {
            let child = &self.conversation.id;
            let text = format!(
                "Child {child} encountered a technical interruption and is automatically continuing. \
                Inspect retained outcomes and redirect if useful; do not duplicate pending submissions."
            );
            let mut result = Map::new();
            result.insert(
                "childRecovery".into(),
                json!({"sub_agent_id": child, "failure": failure}),
            );
            self.report(format!("report:recovery:{child}:status:{n}"), text, result)?
        } else {
            None
        };
        self.write_reporting(&own, report)?;
        Ok(Next::Continue)
    }

    /// Block at the input position a rejected request covered: only input
    /// past it resumes the conversation. The supervisor is told once.
    pub(crate) fn block(
        &mut self,
        state: &State,
        covered: u64,
        failure: Value,
        own: Vec<NewEntry>,
    ) -> Result<Next, Error> {
        let message = failure
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("the provider rejected the request")
            .to_owned();
        if failure["kind"] == "provider_filtered" {
            let text = format!(
                "The provider filtered this response. {message} The conversation will resume when a new message arrives."
            );
            let reported = format!("the provider filtered its response: {message}");
            self.stand(state, covered, failure, own, text, &reported, true)?;
            return Ok(Next::Continue);
        }
        let rejection = rejection(&failure);
        let text = format!(
            "Reply interrupted: {message}. The provider rejected the request as a client error ({rejection}), \
            which automatic retry cannot fix, so this conversation is blocked and will not continue automatically. \
            It resumes when a new message arrives."
        );
        let reported = format!(
            "the provider rejected its model request as a client error ({rejection}): {message}"
        );
        self.stand(state, covered, failure, own, text, &reported, true)?;
        Ok(Next::Continue)
    }

    /// Block after a fault in the provider's own code: the notice shows the
    /// failure and the conversation waits for new input. For a workflow
    /// executor the host receives the fault and settles the run.
    pub(crate) fn halt(
        &mut self,
        state: &State,
        covered: u64,
        failure: Value,
        own: Vec<NewEntry>,
    ) -> Result<(), Error> {
        let message = failure
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("the model request failed")
            .to_owned();
        let text = format!("Reply interrupted: {message}");
        let reported = format!("its model request failed unexpectedly: {message}");
        self.stand(state, covered, failure, own, text, &reported, false)
    }

    /// Write a block: the notice, the `blocked` status at the input position
    /// the failed request covered, and one notice to the supervisor.
    #[allow(clippy::too_many_arguments)]
    fn stand(
        &mut self,
        state: &State,
        covered: u64,
        failure: Value,
        mut own: Vec<NewEntry>,
        text: String,
        reported: &str,
        client_rejection: bool,
    ) -> Result<(), Error> {
        let n = state.statuses.len() + 1;
        let notice_id = format!("notice:status:{n}");
        let mut result = Map::new();
        result.insert("failure".into(), failure.clone());
        if client_rejection {
            result.insert("blocked".into(), json!({"input_position": covered}));
        }
        own.push(notice(notice_id.clone(), text, Some(result))?);
        own.push(entries::status(n, json!({"state": "blocked", "position": covered, "failure": failure, "notice": notice_id})));
        // A fatal executor fault propagates to the workflow host. Waking the
        // caller here races its terminal return and wrongly advises it to
        // resume the failed phase. Rejections still need a supervisor.
        if !client_rejection
            && crate::Agent::assignment(&self.conversation)
                .and_then(|spec| spec.workflow)
                .is_some_and(|binding| binding.executor)
        {
            return self.write(&own, &[]);
        }
        let child = &self.conversation.id;
        let agent = crate::Agent::assignment(&self.conversation);
        let role = agent.as_ref().map_or(self.conversation.kind.as_str(), |a| {
            a.config.spec().name.as_str()
        });
        let text = format!(
            "Child {role} ({child}) is blocked: {reported}. \
            It will not continue automatically. It resumes when it receives a new message, for example \
            after the cause is fixed; it can also be redirected or cancelled. Its retained results and \
            pending job IDs remain available; do not duplicate its submissions."
        );
        let mut result = Map::new();
        result.insert(
            "childBlocked".into(),
            json!({"sub_agent_id": child, "role": role, "failure": failure, "evidence_message_id": notice_id}),
        );
        let report = self.report(format!("report:blocked:{child}:status:{n}"), text, result)?;
        self.write_reporting(&own, report)
    }

    /// Stop at the iteration limit with work still ready; a worker picks the
    /// conversation up again after other ready work.
    fn yield_turn(&mut self, state: &State) -> Result<Next, Error> {
        let mut result = Map::new();
        result.insert(
            "continuation".into(),
            json!({"attempt": 1, "resume_at": seconds(self.engine.now())}),
        );
        let entry = notice(
            format!("notice:yield:{}", state.newest),
            continuation_text(SLICE_FINISHED),
            Some(result),
        )?;
        self.write(&[entry], &[])?;
        Ok(Next::End(Ended::Yielded))
    }
}

/// A runtime notice the model reads with its next request. It never wakes
/// the conversation by itself.
pub(crate) fn notice(
    id: String,
    text: String,
    result: Option<Map<String, Value>>,
) -> Result<NewEntry, Error> {
    let content = MessageContent::new(text, sources::RUNTIME, None, result, Vec::new())?;
    let message = SessionMessage::new(id, MessageDirection::Incoming, Arc::new(content), 0)?;
    entries::message(
        &message,
        &Value::Null,
        Meta {
            source: sources::RUNTIME,
            actor: None,
            wake: false,
            answers: None,
        },
    )
}

pub(crate) fn continuation_text(detail: &str) -> String {
    format!(
        "Automatically continuing this task: {detail}. \
        Resume from retained results and pending job IDs; reconcile uncertain mutations before any new submission. \
        Repair rejected arguments from their exact violations. If an approach repeatedly fails, change it, \
        use smaller executable steps, or return a scoped technical blocker to your supervisor. \
        Routine recovery requires no operator response."
    )
}

fn rejection(failure: &Value) -> String {
    let kind = failure
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("provider_rejected");
    match failure.get("status").filter(|status| !status.is_null()) {
        Some(status) => format!("{kind}, HTTP {status}"),
        None => kind.to_owned(),
    }
}

fn seconds(millis: u64) -> f64 {
    millis as f64 / 1000.0
}

/// Blank as FCA judges it: only whitespace and information separators.
pub(crate) fn blank(text: &str) -> bool {
    text.chars()
        .all(|c| c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c))
}
