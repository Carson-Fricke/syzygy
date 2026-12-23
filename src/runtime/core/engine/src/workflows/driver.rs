//! The driver: planning a run's next step from its ledger and taking it.

use std::sync::Arc;

use serde_json::{Map, Value, json};
use syzygy_runtime_storage::{CONVERSATION, Hold, LogError, NewEntry, Query, Write};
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
    turn::{Ended, TurnOutcome, blank},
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

/// What the driver does next.
enum Step {
    Ended(Ended),
    /// A bare cancel control: cancel the subtree properly.
    Cancel,
    Block(String),
    /// The run can go on again: lift its block.
    Unblock,
    /// Close an agent whose phase attempt completed, such as a participant.
    Close(String),
    Fail(String),
    Finish {
        phase: String,
        outcome: Outcome,
        output: Value,
        source: Option<String>,
    },
    Enter {
        definition: Arc<Definition>,
        phase: String,
        position: Position,
    },
    /// Run a deterministic phase that has not run, or a replay-safe one a
    /// crash cut off.
    Rerun {
        definition: Arc<Definition>,
        phase: String,
        attempt: u64,
        position: Position,
    },
}

fn plan(engine: &Engine, ledger: &Ledger) -> Result<Step, Error> {
    let ended = |ended| Ok(Step::Ended(ended));
    let closed = match ledger.ended {
        Some(Lifecycle::Cancelled) => Some(Ended::Cancelled),
        Some(_) => Some(Ended::Completed),
        None if ledger.finished.is_some() => Some(Ended::Completed),
        None if ledger.cancel => return Ok(Step::Cancel),
        None => None,
    };
    if let Some(closed) = closed {
        // A run that ended leaves nothing open, even after a crash.
        for child in children(engine, &ledger.id)? {
            if !lifecycle(engine, &child)?.terminal() {
                return Ok(Step::Close(child.id));
            }
        }
        return ended(closed);
    }
    if ledger.launch.is_none() {
        return ended(Ended::Idle);
    }
    let block = |reason: String| {
        Ok(if ledger.blocked.as_deref() == Some(reason.as_str()) {
            Step::Ended(Ended::Blocked)
        } else {
            Step::Block(reason)
        })
    };
    let (definition, topology) = match definition(engine, ledger)? {
        Ok(found) => found,
        Err(reason) => return block(reason),
    };
    if !ledger.started {
        return ended(Ended::Idle);
    }
    for child in children(engine, &ledger.id)? {
        let Some(binding) = Agent::assignment(&child).and_then(|spec| spec.workflow) else {
            continue;
        };
        let over = binding.run == ledger.id
            && ledger
                .completed_attempt(&binding.phase, binding.attempt)
                .is_some();
        if over && !lifecycle(engine, &child)?.terminal() {
            return Ok(Step::Close(child.id));
        }
    }
    let fail = |reason: String| Ok(Step::Fail(reason));
    for entered in &ledger.entered {
        let (Some(agent), Some(handle)) = (&entered.agent, &entered.handle) else {
            continue;
        };
        let Some(status) = ledger.returns.get(handle) else {
            continue;
        };
        if *status != Some(Lifecycle::Completed)
            && ledger
                .completed_attempt(&entered.phase, entered.attempt)
                .is_none()
        {
            return fail(format!(
                "phase {:?} attempt {} ended without a completion: its agent {agent} {}",
                entered.phase,
                entered.attempt,
                status.map_or("", Lifecycle::as_str)
            ));
        }
    }
    let graph = match ledger.graph(&topology) {
        Ok(graph) => graph,
        Err(reason) => return fail(reason),
    };
    if ledger.stopped {
        return ended(Ended::Stopped);
    }
    let mut waiting = false;
    for (name, position) in &graph.positions {
        let Some(phase) = definition.phase(name) else {
            return fail(format!("phase {name:?} is not declared"));
        };
        let replay_safe = match &phase.kind {
            PhaseKind::Terminal(outcome) => {
                if graph.terminal_ready {
                    // What reached it: one input's value, or each port's.
                    let mut values = position
                        .inputs
                        .iter()
                        .map(|(port, &sequence)| (port.clone(), ledger.value(sequence)));
                    let output = match (values.next(), position.inputs.len()) {
                        (Some((_, value)), 1) => value,
                        (first, _) => Value::Object(first.into_iter().chain(values).collect()),
                    };
                    return Ok(Step::Finish {
                        phase: name.clone(),
                        outcome: *outcome,
                        output,
                        source: position.source.clone(),
                    });
                }
                continue;
            }
            PhaseKind::Agent(_) => None,
            PhaseKind::Deterministic { replay_safe } => Some(*replay_safe),
        };
        let Some(entered) = ledger.entered_at(name, &position.attempt_id) else {
            return Ok(Step::Enter {
                definition,
                phase: name.clone(),
                position: position.clone(),
            });
        };
        match replay_safe {
            None => waiting = true,
            Some(replay_safe) => {
                let invoked = ledger
                    .invoked
                    .contains(&(entered.phase.clone(), entered.attempt));
                if !invoked || replay_safe {
                    return Ok(Step::Rerun {
                        definition,
                        phase: name.clone(),
                        attempt: entered.attempt,
                        position: position.clone(),
                    });
                }
                return block(format!(
                    "phase {name:?} attempt {} was invoked but its outcome is unknown; it is never run again",
                    entered.attempt
                ));
            }
        }
    }
    ended(if waiting { Ended::Waiting } else { Ended::Idle })
}

/// The driver's next step, lifting a block once the run can go on again.
fn next(engine: &Engine, ledger: &Ledger) -> Result<Step, Error> {
    let step = plan(engine, ledger)?;
    let blocking = matches!(step, Step::Block(_) | Step::Ended(Ended::Blocked));
    if ledger.blocked.is_some() && !ledger.closed() && !blocking {
        return Ok(Step::Unblock);
    }
    Ok(step)
}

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
        let here = Query::conversation(self.workspace(), conversation);
        let first = self.log().read(&here.limit(1))?;
        let kind = first
            .first()
            .filter(|entry| entry.kind == CONVERSATION)
            .and_then(|entry| Kind::from_name(entry.metadata.get("kind")?));
        if kind == Some(Kind::Workflow) {
            return schedule(self, conversation);
        }
        let state = crate::state::load(self, conversation)?;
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

/// Enter a phase attempt: spawn an agent phase's root agent, or record and
/// run a deterministic phase. An error is the reason the run fails.
fn enter(
    engine: &Engine,
    run: &Conversation,
    ledger: &Ledger,
    definition: &Definition,
    name: &str,
    position: &Position,
    hold: &mut Hold,
) -> Result<Result<(), String>, Error> {
    let Some(phase) = definition.phase(name) else {
        return Ok(Err(format!("phase {name:?} is not declared")));
    };
    let attempt = ledger.next_attempt(name);
    let input = match phase_input(ledger, definition, name, attempt, position) {
        Ok(input) => input,
        Err(reason) => return Ok(Err(reason)),
    };
    let mut entered = Map::new();
    entered.insert("attempt_id".into(), position.attempt_id.clone().into());
    entered.insert(
        "inputs".into(),
        serde_json::to_value(&position.inputs).unwrap_or(Value::Null),
    );
    entered.insert(
        "source".into(),
        position.source.clone().map_or(Value::Null, Value::from),
    );
    match &phase.kind {
        PhaseKind::Agent(agent) => {
            let entering = Entering {
                engine,
                run,
                ledger,
                definition,
                name,
                attempt,
                attempt_id: &position.attempt_id,
            };
            enter_agent(&entering, agent, input, entered, hold)
        }
        PhaseKind::Deterministic { .. } => {
            entered.insert("kind".into(), "deterministic".into());
            let own = [
                phase_entry(name, attempt, "entered", entered),
                phase_entry(name, attempt, "invoked", Map::new()),
            ];
            let write = Write {
                conversation: &run.id,
                after: Some(ledger.newest),
                entries: &own,
            };
            ensure_held(hold)?;
            if claim(engine, write, hold)? {
                execute(engine, &run.id, definition, phase, &input, hold)?;
            }
            Ok(Ok(()))
        }
        PhaseKind::Terminal(_) => Ok(Err(format!("terminal phase {name:?} is not entered"))),
    }
}

/// The attempt of an agent phase that the driver is entering.
struct Entering<'a> {
    engine: &'a Engine,
    run: &'a Conversation,
    ledger: &'a Ledger,
    definition: &'a Definition,
    name: &'a str,
    attempt: u64,
    attempt_id: &'a str,
}

impl Entering<'_> {
    /// What binds an agent to the attempt: its root agent as the executor,
    /// or a participant.
    fn binding(&self, executor: bool) -> Binding {
        Binding {
            run: self.run.id.clone(),
            phase: self.name.to_owned(),
            attempt: self.attempt,
            executor,
            epoch: self.ledger.epoch,
            attempt_id: self.attempt_id.to_owned(),
        }
    }

    /// The entry with which the run awaits one of the attempt's agents.
    fn awaiting(&self, handle: String) -> NewEntry {
        entries::pending(&Awaiting {
            detail: json!({"phase": self.name, "attempt": self.attempt}),
            ..Awaiting::new(handle, Kind::Agent.as_str())
        })
    }
}

/// Enter an agent phase: spawn its root agent, or bind the one it reuses
/// again, with the participants that work beside it.
fn enter_agent(
    entering: &Entering<'_>,
    agent: &AgentPhase,
    mut input: PhaseInput,
    mut entered: Map<String, Value>,
    hold: &mut Hold,
) -> Result<Result<(), String>, Error> {
    let &Entering {
        engine,
        run,
        ledger,
        definition,
        name,
        attempt,
        ..
    } = entering;
    agent.agent.validate()?;
    let reused = reusable(engine, ledger, name, agent)?;
    let root = reused.as_ref().map_or_else(
        || format!("{}:{name}:{attempt}", run.id),
        |agent| agent.id.clone(),
    );
    input.agent = Some(root.clone());
    let mut spec = Agent::bind(agent.agent.clone());
    spec.returns_to = Some(run.id.clone());
    spec.workflow = Some(entering.binding(true));
    let seed = match definition.extension.seed(&input) {
        Ok(seed) => seed.unwrap_or_else(|| Seed::new(agent.assignment.clone())),
        Err(reason) => {
            ensure_held(hold)?;
            if reused.is_none() {
                refused(engine, run, &root, spec, &agent.assignment, &reason, hold)?;
            }
            return Ok(Err(reason));
        }
    };
    if blank(&seed.text) {
        return Ok(Err(format!("phase {name:?} has no assignment")));
    }
    let term = reused.as_ref().map_or(1, |agent| agent.term + 1);
    let (context, assignment) = opening(seed, term)?;
    let mut rebound = None;
    let mut root_spawn = None;
    match &reused {
        Some(agent) => {
            let mut first: Vec<&Delivery> = context.iter().collect();
            first.push(&assignment);
            rebound = Some(rebind(engine, agent, &spec, &first)?);
        }
        None => {
            root_spawn = Some(Spawn {
                id: Some(root.clone()),
                spec,
                assignment,
            });
        }
    }
    let participants = match participants(entering, agent, &input, &root)? {
        Ok(participants) => participants,
        Err(reason) => return Ok(Err(reason)),
    };
    let children = match prepare_agents(entering, root_spawn, &context, participants)? {
        Ok(children) => children,
        Err(reason) => return Ok(Err(reason)),
    };
    let helpers = if reused.is_some() {
        &children[..]
    } else {
        &children[1..]
    };
    let participants: Vec<&str> = helpers.iter().map(|child| child.id.as_str()).collect();
    let handle = agent_handle(&root, term);
    entered.insert("kind".into(), "agent".into());
    entered.insert("handle".into(), handle.clone().into());
    entered.insert("agent".into(), root.into());
    entered.insert("participants".into(), participants.into());
    let mut own = vec![phase_entry(name, attempt, "entered", entered)];
    if reused.is_some() {
        own.push(entering.awaiting(handle));
    }
    own.extend(
        children
            .iter()
            .map(|child| entering.awaiting(child.id.clone())),
    );
    land_agents(entering, &own, rebound, children, hold)?;
    Ok(Ok(()))
}

/// The messages a root agent starts its `term` from: the seed's context, and
/// its assignment.
fn opening(seed: Seed, term: u64) -> Result<(Vec<Delivery>, Delivery), Error> {
    let assignment = match seed.assignment {
        Some(assignment) => assignment,
        None => {
            let id = if term > 1 {
                format!("assignment:{term}")
            } else {
                "assignment".to_owned()
            };
            let message = incoming(&id, &seed.text, sources::PARENT)?;
            Delivery::new(message, sources::PARENT).data(seed.data)
        }
    };
    Ok((seed.context, assignment))
}

/// The participants the extension puts beside the attempt's root agent,
/// bound to the attempt, once they all fit the run's limits.
fn participants(
    entering: &Entering<'_>,
    agent: &AgentPhase,
    input: &PhaseInput,
    root: &str,
) -> Result<Result<Vec<Spawn>, String>, Error> {
    let &Entering {
        engine, run, name, ..
    } = entering;
    let mut participants = match entering.definition.extension.participants(input) {
        Ok(participants) => participants,
        Err(reason) => return Ok(Err(reason)),
    };
    let Some(total) = participants
        .iter()
        .try_fold(agent.agent.delegation_budget(), |sum, child| {
            sum.checked_add(child.spec.config.delegation_budget())
        })
    else {
        return Ok(Err("phase children exceed the delegated budget".into()));
    };
    if let Some(denial) = agents::check_batch_limits(engine, run, 1 + participants.len(), total)? {
        return Ok(Err(denial.message));
    }
    for participant in &mut participants {
        if participant.id.is_none() {
            return Ok(Err(format!("a participant of phase {name:?} needs an id")));
        }
        participant.spec.workflow = Some(entering.binding(false));
        participant
            .spec
            .owner
            .get_or_insert_with(|| root.to_owned());
        participant.spec.returns_to = Some(run.id.clone());
    }
    Ok(Ok(participants))
}

/// The agents the attempt creates, ready to land: its root agent, unless it
/// is reused, then the participants.
fn prepare_agents(
    entering: &Entering<'_>,
    root: Option<Spawn>,
    context: &[Delivery],
    participants: Vec<Spawn>,
) -> Result<Result<Vec<Child>, String>, Error> {
    // The root agent reads its context before its assignment.
    let root = root.map(|spawn| (context, spawn));
    let participants = participants.into_iter().map(|spawn| (&[][..], spawn));
    let mut children = Vec::new();
    for (context, spawn) in root.into_iter().chain(participants) {
        let id = spawn.id.unwrap_or_default();
        let mut first: Vec<&Delivery> = context.iter().collect();
        first.push(&spawn.assignment);
        let prepared = prepare_spawn(entering.engine, entering.run, id, spawn.spec, &first, false)?;
        match prepared {
            Ok(child) => children.push(child),
            Err(denial) => return Ok(Err(denial.message)),
        }
    }
    Ok(Ok(children))
}

/// Land an agent phase's entry: the run's `own` entries, the reused root
/// agent's new term and the created agents, in one append.
fn land_agents(
    entering: &Entering<'_>,
    own: &[NewEntry],
    mut rebound: Option<Append>,
    mut children: Vec<Child>,
    hold: &mut Hold,
) -> Result<(), Error> {
    let run = &entering.run.id;
    // These copies and the phase entry that consumes them land
    // together. The run position protects a concurrent steering.
    for (epoch, steering) in &entering.ledger.deferred {
        let copy = steering_entry(run, *epoch, steering)?;
        if let Some(rebound) = &mut rebound {
            rebound.entries.push(copy.clone());
        }
        for child in &mut children {
            child.creation.entries.push(copy.clone());
        }
    }
    let mut writes = vec![Write {
        conversation: run,
        after: Some(entering.ledger.newest),
        entries: own,
    }];
    if let Some(rebound) = &rebound {
        writes.push(Write {
            conversation: &rebound.conversation,
            after: None,
            entries: &rebound.entries,
        });
    }
    writes.extend(children.iter().map(|child| Write {
        conversation: &child.id,
        after: None,
        entries: &child.creation.entries,
    }));
    ensure_held(hold)?;
    landed(entering.engine, &writes, Some(hold))?;
    Ok(())
}

/// Record a phase attempt's root agent whose assignment the extension
/// refused to seed: it starts from the phase's own prompt and has failed
/// with the reason, so the attempt shows who could not start it.
fn refused(
    engine: &Engine,
    run: &Conversation,
    root: &str,
    spec: Agent,
    prompt: &str,
    reason: &str,
    hold: &mut Hold,
) -> Result<(), Error> {
    if blank(prompt) {
        return Ok(());
    }
    let assignment = Delivery::new(
        incoming("assignment", prompt, sources::PARENT)?,
        sources::PARENT,
    );
    let child = match prepare_spawn(engine, run, root.to_owned(), spec, &[&assignment], false)? {
        Ok(child) => child,
        Err(_) => return Ok(()),
    };
    let mut entries = child.creation.entries;
    entries.push(agents::end_entry(
        1,
        Lifecycle::Failed,
        &json!({"failure": reason}),
    ));
    let write = Write {
        conversation: &child.id,
        after: None,
        entries: &entries,
    };
    match engine.log().append_held(engine.workspace(), &[write], hold) {
        Ok(_) | Err(LogError::Reused) => Ok(()),
        Err(error) => Err(error.into()),
    }
}

/// The earlier root agent a revisit of an agent phase binds again: that of
/// the phase's newest attempt, when the phase reuses its agent and that
/// agent completed.
fn reusable(
    engine: &Engine,
    ledger: &Ledger,
    phase: &str,
    agent: &AgentPhase,
) -> Result<Option<Conversation>, Error> {
    if agent.reuse == crate::configuration::ReusePolicy::Fresh {
        return Ok(None);
    }
    let Some(previous) = ledger
        .entered
        .iter()
        .rev()
        .filter(|entered| entered.phase == phase)
        .find_map(|entered| entered.agent.clone())
    else {
        return Ok(None);
    };
    let conversation = match engine.conversation(&previous) {
        Ok(conversation) => conversation,
        Err(Error::NotFound(_)) => return Ok(None),
        Err(error) => return Err(error),
    };
    let completed = lifecycle(engine, &conversation)? == Lifecycle::Completed;
    Ok(completed.then_some(conversation))
}

/// The entries that bind a completed agent again for a new term with
/// `spec`, starting from the `first` messages.
fn rebind(
    engine: &Engine,
    agent: &Conversation,
    spec: &Agent,
    first: &[&Delivery],
) -> Result<Append, Error> {
    let body = serde_json::to_value(spec)
        .map_err(|error| Error::Invalid(format!("unserializable spec: {error}")))?;
    let mut messages = Vec::new();
    for delivery in first {
        messages.extend(Append::delivery(&agent.id, delivery)?.entries);
    }
    agents::rebind(engine, agent, body, messages)
}

/// Run a deterministic phase through the extension and record its checked
/// completion; a failure or an invalid completion fails the run.
fn execute(
    engine: &Engine,
    run: &str,
    definition: &Definition,
    phase: &Phase,
    input: &PhaseInput,
    hold: &mut Hold,
) -> Result<(), Error> {
    ensure_held(hold)?;
    let executed = definition.extension.execute(input);
    ensure_held(hold)?;
    let ledger = Ledger::load(engine, run)?;
    if ledger.closed() {
        return Ok(());
    }
    let fail = |hold: &mut Hold, reason: String| {
        let mut body = Map::new();
        body.insert("phase".into(), phase.name.clone().into());
        body.insert("reason".into(), reason.into());
        finish(engine, run, Lifecycle::Failed, body, Some(hold))
    };
    let completion = match executed {
        Ok(completion) => completion,
        Err(reason) => return fail(hold, format!("phase {:?} failed: {reason}", phase.name)),
    };
    // The effect is never repeated. Revalidate its retained result against
    // the current epoch if steering raced it. A new phase receives any
    // steering that had no live recipient during the computation.
    loop {
        let ledger = Ledger::load(engine, run)?;
        if ledger.closed()
            || ledger
                .completed_attempt(&input.phase, input.attempt)
                .is_some()
        {
            return Ok(());
        }
        let mut current = input.clone();
        if current.epoch != ledger.epoch {
            current.epoch = ledger.epoch;
            current.state = Value::Null;
            current.state = match definition.extension.state(&current) {
                Ok(state) => state,
                Err(reason) => return fail(hold, reason),
            };
        }
        let checked = match check(definition, phase, &current, &completion) {
            Ok(checked) => checked,
            Err(reason) => {
                return fail(
                    hold,
                    format!(
                        "deterministic phase {:?} produced an invalid contract: {reason}",
                        phase.name
                    ),
                );
            }
        };
        let report = match definition.extension.report(&current, &checked) {
            Ok(report) => report,
            Err(reason) => return fail(hold, reason),
        };
        let done = completed(
            &current,
            &current.attempt_id,
            &checked,
            &completion,
            report,
            None,
        );
        let write = Write {
            conversation: run,
            after: Some(ledger.newest),
            entries: &[done],
        };
        ensure_held(hold)?;
        if landed(engine, &[write], Some(hold))? {
            return Ok(());
        }
    }
}

/// The `completed` entry for an accepted completion.
fn completed(
    input: &PhaseInput,
    attempt_id: &str,
    checked: &PhaseCompletion,
    completion: &Value,
    report: Value,
    executor: Option<&str>,
) -> NewEntry {
    let mut body = Map::new();
    body.insert("attempt_id".into(), attempt_id.into());
    body.insert(
        "route".into(),
        checked.route.clone().unwrap_or_default().into(),
    );
    body.insert("output".into(), checked.output.clone());
    body.insert("completion".into(), completion.clone());
    body.insert("report".into(), report);
    body.insert("executor".into(), executor.map_or(Value::Null, Value::from));
    body.insert("epoch".into(), input.epoch.into());
    phase_entry(&input.phase, input.attempt, "completed", body)
}

/// Finish a run: its `finished` entry and end, its outcome for the
/// conversation that launched it, and its still-open children cancelled.
fn finish(
    engine: &Engine,
    run: &str,
    end: Lifecycle,
    mut body: Map<String, Value>,
    mut hold: Option<&mut Hold>,
) -> Result<(), Error> {
    body.insert("outcome".into(), end.as_str().into());
    let finished = Value::Object(body);
    let conversation = engine.conversation(run)?;
    loop {
        let ledger = Ledger::load(engine, run)?;
        if ledger.closed() {
            break;
        }
        let own = [
            NewEntry::new(FINISHED, FINISHED, finished.clone()).with("outcome", end.as_str()),
            end_status(&conversation, end, &finished),
        ];
        let delivery = match (definition(engine, &ledger)?, &ledger.launch) {
            (Ok((definition, _)), Some(launch)) => definition
                .extension
                .outcome(run, &launch.input, &finished)
                .map_err(Error::Host)?,
            _ => None,
        };
        let back = agents::return_with_delivery(engine, &conversation, end, &finished, delivery)?;
        let mut writes = vec![Write {
            conversation: run,
            after: Some(ledger.newest),
            entries: &own,
        }];
        if let Some(back) = &back {
            writes.push(Write {
                conversation: &back.conversation,
                after: None,
                entries: &back.entries,
            });
        }
        if let Some(hold) = hold.as_deref_mut() {
            ensure_held(hold)?;
        }
        if landed(engine, &writes, hold.as_deref_mut())? {
            break;
        }
    }
    for child in children(engine, run)? {
        if !lifecycle(engine, &child)?.terminal() {
            engine.cancel_tree(&child.id)?;
        }
    }
    Ok(())
}

/// The steering a completion was derived under: a known epoch, or what its
/// agent had received by a position (everything when unset).
#[derive(Clone, Copy)]
enum Derived {
    Epoch(u64),
    Through(Option<u64>),
}

/// How a phase completion request came out.
enum Acceptance {
    Accepted(Map<String, Value>),
    Rejected(String),
    Retry,
}

/// Accept a phase completion from the phase's root agent: the run is open,
/// the attempt current and its agent the one asking, the completion was
/// derived under the run's current steering epoch, and the extension, the
/// required fields and the routes accept it. It lands with the agent's end
/// and its result in one append conditioned on the ledger.
fn accept(
    engine: &Engine,
    agent: &Conversation,
    binding: &Binding,
    completion: &Value,
    derived: Derived,
) -> Result<Acceptance, Error> {
    let ledger = Ledger::load(engine, &binding.run)?;
    let rejected = |reason: &str| Ok(Acceptance::Rejected(reason.to_owned()));
    if ledger.closed() {
        return rejected("the workflow is no longer accepting completions");
    }
    let current = "completion does not belong to the current phase attempt";
    let Some(entered) = ledger.entered.iter().find(|entered| {
        entered.phase == binding.phase
            && entered.attempt == binding.attempt
            && entered.agent.as_deref() == Some(agent.id.as_str())
    }) else {
        return rejected(current);
    };
    let mut fields = Map::new();
    fields.insert("subAgentId".into(), agent.id.clone().into());
    fields.insert("status".into(), Lifecycle::Completed.as_str().into());
    fields.insert("phase".into(), binding.phase.clone().into());
    fields.insert("attempt".into(), binding.attempt.into());
    if let Some(done) = ledger.completed_attempt(&binding.phase, binding.attempt) {
        if done.completion != *completion {
            return rejected("completion conflicts with the accepted attempt");
        }
        fields.insert("route".into(), done.route.clone().into());
        fields.insert("result".into(), done.output.clone());
        return Ok(Acceptance::Accepted(fields));
    }
    let (definition, topology) = match definition(engine, &ledger)? {
        Ok(found) => found,
        Err(reason) => return Ok(Acceptance::Rejected(reason)),
    };
    let graph = match ledger.graph(&topology) {
        Ok(graph) => graph,
        Err(reason) => return Ok(Acceptance::Rejected(reason)),
    };
    let Some(position) = graph
        .positions
        .get(&binding.phase)
        .filter(|position| position.attempt_id == entered.attempt_id)
    else {
        return rejected(current);
    };
    let seen = match derived {
        Derived::Epoch(epoch) => epoch,
        Derived::Through(through) => epoch_seen(engine, &agent.id, binding, ledger.epoch, through)?,
    };
    if seen != ledger.epoch {
        return Ok(Acceptance::Rejected(format!(
            "completion is stamped with intent epoch {seen} but the execution is at epoch {}; re-derive the contract",
            ledger.epoch
        )));
    }
    let Some(phase) = definition.phase(&binding.phase) else {
        return rejected(current);
    };
    let checked = phase_input(
        &ledger,
        &definition,
        &binding.phase,
        binding.attempt,
        position,
    )
    .and_then(|mut input| {
        input.agent = Some(agent.id.clone());
        let checked = check(&definition, phase, &input, completion)?;
        let report = definition.extension.report(&input, &checked)?;
        Ok((input, checked, report))
    });
    let (input, checked, report) = match checked {
        Ok(checked) => checked,
        Err(reason) => return Ok(Acceptance::Rejected(reason)),
    };
    let mut own = vec![completed(
        &input,
        &position.attempt_id,
        &checked,
        completion,
        report,
        Some(&agent.id),
    )];
    let mut elsewhere = None;
    if let Some(back) = return_append(engine, agent, Lifecycle::Completed, &checked.output)? {
        if back.conversation == ledger.id {
            own.extend(back.entries);
        } else {
            elsewhere = Some(back);
        }
    }
    let end = [end_status(agent, Lifecycle::Completed, &checked.output)];
    let mut writes = vec![
        Write {
            conversation: &ledger.id,
            after: Some(ledger.newest),
            entries: &own,
        },
        Write {
            conversation: &agent.id,
            after: None,
            entries: &end,
        },
    ];
    if let Some(back) = &elsewhere {
        writes.push(Write {
            conversation: &back.conversation,
            after: None,
            entries: &back.entries,
        });
    }
    match engine.log().append(engine.workspace(), &writes) {
        Ok(_) => {
            fields.insert(
                "route".into(),
                checked.route.clone().unwrap_or_default().into(),
            );
            fields.insert("result".into(), checked.output);
            Ok(Acceptance::Accepted(fields))
        }
        Err(LogError::Stale) => Ok(Acceptance::Retry),
        Err(LogError::Reused) => rejected("the agent has already ended"),
        Err(error) => Err(error.into()),
    }
}

impl Engine {
    /// Start a queued or stopped run.
    pub fn start_workflow(&self, run: &str) -> Result<(), Error> {
        self.open_run(run, "started")?;
        let id = fresh("start");
        let entry = entries::control(&id, "start", json!({"action": "start", "detail": null}));
        self.log().append(
            self.workspace(),
            &[Write {
                conversation: run,
                after: None,
                entries: &[entry],
            }],
        )?;
        Ok(())
    }

    /// Stop a run at its next phase boundary: phases already entered go on,
    /// and no new phase is entered until it starts again.
    pub fn stop_workflow(&self, run: &str) -> Result<(), Error> {
        self.open_run(run, "stopped")?;
        self.control(run, crate::Control::new(crate::Action::Stop))
    }

    /// Fail a run that has not finished, with a reason for its caller.
    pub fn fail_workflow(&self, run: &str, reason: &str) -> Result<(), Error> {
        let mut body = Map::new();
        body.insert("reason".into(), reason.into());
        self.finish_workflow(run, false, body)
    }

    /// End a run that has not finished, completed or failed, without a
    /// terminal phase: its `finished` entry carries `detail`, its caller
    /// hears how it ended and its open agents are cancelled. A run that
    /// already ended is left as it is.
    pub fn finish_workflow(
        &self,
        run: &str,
        completed: bool,
        detail: Map<String, Value>,
    ) -> Result<(), Error> {
        Ledger::load(self, run)?;
        let end = if completed {
            Lifecycle::Completed
        } else {
            Lifecycle::Failed
        };
        finish(self, run, end, detail, None)
    }

    /// Complete an agent's workflow phase as its completion tool does: only
    /// the phase's root agent may, for its current attempt, with a
    /// completion derived under the run's current steering epoch that the
    /// extension, the phase's required fields and its routes accept. The
    /// epoch the completion was derived under is `epoch` when the host knows
    /// it, else that the agent had seen as of the model request
    /// `invocation`, else every steering it received. The completion lands
    /// with the agent's end and its result in one append. Returns the
    /// accepted fields (status, phase, attempt, route and result) or why the
    /// completion was rejected.
    pub fn complete_phase(
        &self,
        agent: &str,
        completion: &Value,
        invocation: Option<&str>,
        epoch: Option<u64>,
    ) -> Result<Result<Map<String, Value>, String>, Error> {
        let agent = self.conversation(agent)?;
        let Some(binding) = Agent::assignment(&agent)
            .and_then(|spec| spec.workflow)
            .filter(|binding| binding.executor)
        else {
            return Ok(Err(
                "phase completion requires the phase's root agent".into()
            ));
        };
        if !completion
            .as_object()
            .is_some_and(|fields| !fields.is_empty())
        {
            return Ok(Err("completion must be a non-empty JSON object".into()));
        }
        let derived = match (epoch, invocation) {
            (Some(epoch), _) => Derived::Epoch(epoch),
            (None, Some(invocation)) => Derived::Through(covered_by(self, &agent.id, invocation)?),
            (None, None) => Derived::Through(None),
        };
        loop {
            match accept(self, &agent, &binding, completion, derived)? {
                Acceptance::Accepted(fields) => return Ok(Ok(fields)),
                Acceptance::Rejected(reason) => return Ok(Err(reason)),
                Acceptance::Retry => {}
            }
        }
    }
}

impl Engine {
    /// Inspect the committed workflow frontier without entering the phase,
    /// resolving instructions or invoking any participant. Call on a paused host.
    pub fn before_phase(&self, run: &str, phase: &str, attempt: u64) -> Result<bool, Error> {
        let ledger = Ledger::load(self, run)?;
        if attempt == 0 {
            return Err(Error::Invalid("attempts start at one".into()));
        }
        if ledger.next_attempt(phase) > attempt {
            return Err(Error::Conflict(format!(
                "phase {phase} attempt {attempt} already entered"
            )));
        }
        Ok(ledger.next_attempt(phase) == attempt
            && matches!(next(self, &ledger)?, Step::Enter{phase: next_phase, ..} if next_phase == phase))
    }
}
