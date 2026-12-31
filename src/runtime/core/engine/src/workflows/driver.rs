//! The driver: planning a run's next step from its ledger and taking it.

use std::sync::Arc;

use serde_json::{Map, Value, json};
use syzygy_runtime_contracts::session::blank;
use syzygy_runtime_storage::{Hold, LogError, NewEntry, Write};
use syzygy_workflow_graph::{Outcome, Position};

use super::{
    definitions::{Definition, Phase, PhaseCompletion, PhaseInput, PhaseKind, Seed, check},
    ledger::{Ledger, definition, phase_input},
    steering::steering_entry,
};
use crate::{
    Agent, Append, Binding, Conversation, Delivery, Engine, Error, Kind, Spawn,
    admission::Admission,
    agents::{
        self, Child, Lifecycle, children, covered_by, end_status, ending, epoch_seen, fresh,
        incoming, lifecycle, prepare_spawn, return_append,
    },
    configuration::AgentPhase,
    entries::{
        self, agent_handle,
        kinds::{FINISHED, PHASE},
        sources,
    },
    read::Awaiting,
    state::Schedule,
    turn::{Ended, TurnOutcome},
};

fn phase_entry(phase: &str, attempt: u64, event: &str, mut body: Map<String, Value>) -> NewEntry {
    body.insert("event".into(), event.into());
    body.insert("phase".into(), phase.into());
    body.insert("attempt".into(), attempt.into());
    NewEntry::new(
        format!("phase:{phase}:{attempt}:{event}"),
        PHASE,
        Value::Object(body),
    )
    .with("event", event)
    .with("phase", phase)
}

/// Append, reporting whether the writes landed rather than lost a race.
pub(super) fn landed(
    engine: &Engine,
    writes: &[Write<'_>],
    hold: Option<&mut Hold>,
) -> Result<bool, Error> {
    let result = match hold {
        Some(hold) => engine.log().append_held(engine.workspace(), writes, hold),
        None => engine.log().append(engine.workspace(), writes),
    };
    match result {
        Ok(_) => Ok(true),
        Err(LogError::Stale) => Ok(false),
        Err(error) => Err(error.into()),
    }
}

/// A joined invocation is evidence the work may already have started.
fn claim(engine: &Engine, write: Write<'_>, hold: &mut Hold) -> Result<bool, Error> {
    match engine.log().append_held(engine.workspace(), &[write], hold) {
        Ok(rows) if rows.last().is_some_and(|row| row.new) => Ok(true),
        Ok(_) => Err(Error::Lost),
        Err(LogError::Stale) => Ok(false),
        Err(error) => Err(error.into()),
    }
}

fn ensure_held(hold: &mut Hold) -> Result<(), Error> {
    hold.alive().then_some(()).ok_or(Error::Lost)
}

mod activation;
mod completion;
mod frontier;
use activation::enter;
use completion::{Acceptance, Derived, accept, execute, finish};
use frontier::{Step, next};
/// Only an open attempt permits a new dispatch. Keep the run position so
/// the log can check that decision atomically with the agent's claim.
#[derive(PartialEq)]
pub(crate) enum Dispatch {
    Ready(Admission),
    Closed,
    Blocked,
}

pub(crate) fn dispatch(engine: &Engine, agent: &Conversation) -> Result<Dispatch, Error> {
    let mut admission = Admission::default();
    let Some(spec) = Agent::assignment(agent) else {
        return Ok(Dispatch::Ready(admission));
    };
    let Some(binding) = &spec.workflow else {
        return Ok(Dispatch::Ready(admission));
    };
    let ledger = match admission.phase(engine, agent, &spec, binding) {
        Ok(ledger) => ledger,
        Err(Error::PhaseExpired(_)) => return Ok(Dispatch::Closed),
        Err(error) => return Err(error),
    };
    if definition(engine, &ledger)?.is_err() {
        return Ok(Dispatch::Blocked);
    }
    Ok(Dispatch::Ready(admission))
}

/// What a turn of a workflow run would do now.
fn schedule(engine: &Engine, run: &str) -> Result<Schedule, Error> {
    let ledger = Ledger::load(engine, run)?;
    Ok(match next(engine, &ledger)? {
        Step::Ended(Ended::Completed | Ended::Cancelled) => Schedule::Cancelled,
        Step::Ended(Ended::Waiting) => Schedule::Waiting,
        Step::Ended(Ended::Blocked) => Schedule::Blocked,
        Step::Ended(_) => Schedule::Idle,
        _ => Schedule::Model,
    })
}

impl Engine {
    /// What a turn of the conversation does next: a workflow run's driver
    /// step, or the turn loop's. An agent's completion or repair that a dead
    /// turn left undone is work too.
    pub(crate) fn schedule(&self, conversation: &str, now: u64) -> Result<Schedule, Error> {
        let state = crate::state::local(self, conversation)?;
        let kind = state.kind;
        if kind == Some(Kind::Workflow) {
            return schedule(self, conversation);
        }
        let mut next = state.next(now);
        if kind == Some(Kind::Agent) && next != Schedule::Cancelled {
            // A revisit replaces the original spec and its attempt binding.
            let agent = self.conversation(conversation)?;
            if next == Schedule::Idle
                && Agent::assignment(&agent).is_some_and(|spec| ending(&spec, &state).is_some())
            {
                next = Schedule::Model;
            }
            match dispatch(self, &agent)? {
                Dispatch::Blocked => return Ok(Schedule::Blocked),
                // Recovery and skipped-call receipts still have to settle.
                Dispatch::Closed if !matches!(next, Schedule::Recover | Schedule::Calls) => {
                    return Ok(Schedule::Cancelled);
                }
                _ => {}
            }
        }
        Ok(next)
    }
}

/// The steps the driver takes in one turn before it yields to other work.
const STEPS: usize = 64;

/// A workflow run's turn: fold the ledger, take the next step, repeat until
/// nothing is left to do now.
pub(crate) fn drive(
    engine: &Engine,
    run: &Conversation,
    mut hold: Hold,
) -> Result<TurnOutcome, Error> {
    let mut outcome = TurnOutcome::default();
    for _ in 0..STEPS {
        if !hold.alive() {
            return Err(Error::Lost);
        }
        let ledger = Ledger::load(engine, &run.id)?;
        let fail = |reason: String, hold: &mut Hold| {
            let mut body = Map::new();
            body.insert("reason".into(), reason.into());
            finish(engine, &run.id, Lifecycle::Failed, body, Some(hold))
        };
        let step = next(engine, &ledger)?;
        ensure_held(&mut hold)?;
        match step {
            Step::Ended(ended) => {
                outcome.ended = ended;
                return Ok(outcome);
            }
            Step::Feed(definition, i) => {
                if let Err(e) =
                    super::feeds::deliver(engine, &ledger, &definition, i, Some(&mut hold))
                {
                    if let Error::Invalid(reason) = e {
                        fail(reason, &mut hold)?
                    } else {
                        return Err(e);
                    }
                }
            }
            Step::Cancel => {
                engine.cancel_tree(&run.id)?;
            }
            Step::Close(child) => {
                engine.cancel_tree(&child)?;
            }
            Step::Block(reason) => {
                let body = json!({"state": "blocked", "reason": reason});
                status(engine, &ledger, body, &mut hold)?;
            }
            Step::Unblock => {
                status(engine, &ledger, json!({"state": "running"}), &mut hold)?;
            }
            Step::Fail(reason) => fail(reason, &mut hold)?,
            Step::Finish {
                phase,
                outcome: end,
                output,
                source,
            } => {
                let mut body = Map::new();
                body.insert("phase".into(), phase.into());
                body.insert("output".into(), output);
                body.insert("source".into(), source.map_or(Value::Null, Value::from));
                let end = match end {
                    Outcome::Completed => Lifecycle::Completed,
                    Outcome::Failed => Lifecycle::Failed,
                };
                finish(engine, &run.id, end, body, Some(&mut hold))?;
            }
            Step::Enter {
                definition,
                phase,
                position,
            } => {
                if let Err(reason) = enter(
                    engine,
                    run,
                    &ledger,
                    &definition,
                    &phase,
                    &position,
                    &mut hold,
                )? {
                    fail(reason, &mut hold)?;
                }
            }
            Step::Rerun {
                definition,
                phase,
                attempt,
                position,
            } => {
                if !ledger.invoked.contains(&(phase.clone(), attempt)) {
                    let invoked = phase_entry(&phase, attempt, "invoked", Map::new());
                    let write = Write {
                        conversation: &run.id,
                        after: Some(ledger.newest),
                        entries: &[invoked],
                    };
                    if !claim(engine, write, &mut hold)? {
                        continue;
                    }
                }
                let spec = definition.phase(&phase).cloned();
                match phase_input(&ledger, &definition, &phase, attempt, &position) {
                    Ok(input) => {
                        let spec = spec.ok_or_else(|| {
                            Error::Invalid(format!("phase {phase:?} is not declared"))
                        })?;
                        execute(engine, &run.id, &definition, &spec, &input, &mut hold)?;
                    }
                    Err(reason) => fail(reason, &mut hold)?,
                }
            }
        }
    }
    outcome.ended = Ended::Yielded;
    Ok(outcome)
}

/// Record a run status after the ledger the driver read.
fn status(engine: &Engine, ledger: &Ledger, body: Value, hold: &mut Hold) -> Result<bool, Error> {
    let status = entries::status(ledger.statuses + 1, body);
    let write = Write {
        conversation: &ledger.id,
        after: Some(ledger.newest),
        entries: &[status],
    };
    landed(engine, &[write], Some(hold))
}

mod control;
