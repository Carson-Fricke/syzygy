//! One turn of one conversation, under its hold: seal what a dead turn left
//! open, run unstarted calls, make model requests while work is due, and end
//! when nothing is left to do now.

use std::{
    cell::RefCell,
    sync::Arc,
    time::{Duration, SystemTime},
};

use syzygy_runtime_storage::Hold;
use syzygy_session_policy::{SessionPolicy, wait_for_recovery};

use crate::{
    Conversation, Engine, Error, Kind, ToolSet,
    configuration::Configuration,
    entries::{hold_key, kinds::CALL},
    read::{self, Status},
    state::{self, Schedule, State},
    time,
    workflows::{self, Dispatch},
};

mod calls;
mod journal;
mod recovery;
mod standing;

pub(crate) use standing::{continuation_text, notice};

const SCHEMA_LOOP: &str =
    "Repeated tool argument schema failures. The rejected calls did not execute.";
const SLICE_FINISHED: &str = "Execution slice finished with work remaining";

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
}
