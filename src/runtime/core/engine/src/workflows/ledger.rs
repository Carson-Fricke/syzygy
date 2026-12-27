//! A run's ledger: the fold of its log entries, and the views that only read
//! it.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use syzygy_runtime_storage::{Entry, Query};
use syzygy_workflow_graph::{AcceptedCompletion, Graph, Position, Topology, replay};

use super::{
    definitions::{Accepted, Definition, Phase, PhaseInput},
    steering::Steering,
};
use crate::{
    Binding, Engine, Error, Kind,
    agents::Lifecycle,
    entries::kinds::PENDING,
    read::{self, ControlAction, Fact, PhaseEvent, PhaseStep, Status},
};

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum RunState {
    /// Launched without starting.
    Queued,
    Running,
    /// Stopped: no new phase is entered until it starts again.
    Stopped,
    /// It cannot go on without the host: a deterministic phase's outcome is
    /// unknown, or its definition is missing or changed.
    Blocked,
    Completed,
    Failed,
    Cancelled,
}

impl RunState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Stopped => "stopped",
            Self::Blocked => "blocked",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }
}

/// A phase on the run's frontier.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ActivePhase {
    pub phase: String,
    /// Its current attempt, or the one it enters next.
    pub attempt: u64,
    /// Its root agent, once entered.
    pub agent: Option<String>,
}

/// Where a run's graph stands at one phase of its frontier.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Frontier {
    pub phase: String,
    /// The id the graph gives this activation of the phase.
    pub attempt_id: String,
    /// The accepted completions that led here, by sequence (from one),
    /// oldest first.
    pub history: Vec<u64>,
    /// The phase whose completion led here; none at the entry.
    pub source: Option<String>,
    /// Each input port and the sequence that delivered it, in declaration
    /// order; zero is the launch input.
    pub inputs: Vec<(String, u64)>,
    /// Whether reaching it ends the run.
    pub terminal: bool,
}

/// A workflow run as its ledger shows it.
#[derive(Clone, Debug, PartialEq)]
pub struct RunView {
    pub id: String,
    pub definition: String,
    pub version: String,
    pub chat: String,
    pub parent: Option<String>,
    pub returns_to: String,
    pub state: RunState,
    pub active: Vec<ActivePhase>,
    /// The first active phase, or the last one it was in.
    pub phase: Option<String>,
    pub epoch: u64,
    /// The host's ids of the steering messages, oldest first.
    pub steering: Vec<String>,
    /// Handles of the asynchronous jobs its conversations await.
    pub jobs: Vec<String>,
    pub input: Value,
    /// The `finished` entry, once it finished.
    pub outcome: Option<Value>,
    /// The newest position in its ledger: the cursor its events continue
    /// from.
    pub cursor: u64,
    /// The graph's frontier, terminal phases included, while the run is
    /// open and its definition is registered.
    pub frontier: Vec<Frontier>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(super) struct LaunchBody {
    pub definition: String,
    pub version: String,
    #[serde(default)]
    pub input: Value,
    pub entry: String,
    pub chat: String,
    pub returns_to: String,
    #[serde(default)]
    pub budget: u64,
    #[serde(default = "starts")]
    pub start: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call: Option<String>,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub data: Value,
}

fn starts() -> bool {
    true
}

#[derive(Clone)]
pub(crate) struct Entered {
    pub phase: String,
    pub attempt: u64,
    pub attempt_id: String,
    pub agent: Option<String>,
    /// The handle the run awaits its root agent under.
    pub handle: Option<String>,
}

#[derive(Clone)]
pub(super) struct Done {
    pub phase: String,
    pub attempt: u64,
    pub route: String,
    pub output: Value,
    pub completion: Value,
    pub attempt_id: String,
}

/// A run's ledger, folded.
#[derive(Default, Clone)]
pub(crate) struct Ledger {
    pub(super) id: String,
    pub newest: u64,
    pub(super) launch: Option<LaunchBody>,
    pub(super) entered: Vec<Entered>,
    pub(super) invoked: BTreeSet<(String, u64)>,
    /// In acceptance order: the n-th is sequence n.
    pub(super) completed: Vec<Done>,
    pub(super) finished: Option<Value>,
    pub(super) ended: Option<Lifecycle>,
    pub(super) cancel: bool,
    pub(super) started: bool,
    pub(super) stopped: bool,
    pub epoch: u64,
    pub(super) steering: Vec<(u64, String)>,
    /// Steering that arrived between agents or during deterministic work.
    pub(super) deferred: Vec<(u64, Steering)>,
    /// How each awaited child that returned ended, by its handle.
    pub(super) returns: BTreeMap<String, Option<Lifecycle>>,
    pub(super) statuses: usize,
    /// The reason the newest status gives, when it blocks the run.
    pub(super) blocked: Option<String>,
}

impl Ledger {
    pub(crate) fn load(engine: &Engine, run: &str) -> Result<Arc<Self>, Error> {
        engine
            .0
            .views
            .workflow
            .read(engine, run, &[], |ledger, entries, head| {
                let mut rows = entries.iter();
                if ledger.newest == 0 {
                    let first = rows.next().map(read::decode).transpose()?.flatten();
                    if !matches!(first, Some(Fact::Created(c)) if c.kind == Kind::Workflow) {
                        return Err(Error::NotFound(format!("workflow run {run:?}")));
                    }
                    ledger.id = run.to_owned();
                }
                for entry in rows {
                    ledger.newest = entry.position;
                    if let Some(fact) = read::decode(entry)? {
                        ledger.fold(fact);
                    }
                }
                ledger.newest = head.position;
                ledger.started |= ledger.launch.as_ref().is_some_and(|launch| launch.start);
                Ok(())
            })
    }

    fn fold(&mut self, fact: Fact) {
        match fact {
            Fact::Launched(launch) => self.launch = serde_json::from_value(launch).ok(),
            Fact::Phase(PhaseEvent {
                phase,
                attempt,
                attempt_id,
                step,
            }) => {
                let attempt_id = attempt_id.unwrap_or_default();
                match step {
                    PhaseStep::Entered { handle, agent, .. } => {
                        if agent.is_some() {
                            self.deferred.clear();
                        }
                        self.entered.push(Entered {
                            phase,
                            attempt,
                            attempt_id,
                            handle: handle.or_else(|| agent.clone()),
                            agent,
                        });
                    }
                    PhaseStep::Invoked => {
                        self.invoked.insert((phase, attempt));
                    }
                    PhaseStep::Completed {
                        route,
                        output,
                        completion,
                        ..
                    } => self.completed.push(Done {
                        phase,
                        attempt,
                        route,
                        output,
                        completion,
                        attempt_id,
                    }),
                    PhaseStep::Asked { .. } | PhaseStep::Other { .. } => {}
                }
            }
            Fact::Finished(finished) => self.finished = Some(finished.record()),
            Fact::Status(status) => {
                self.statuses += 1;
                if let Status::Ended { outcome, .. } = &status {
                    self.ended.get_or_insert(*outcome);
                }
                self.blocked = match status {
                    Status::Blocked { reason, .. } => Some(reason.unwrap_or_default()),
                    _ => None,
                };
            }
            Fact::Control(control) => match control.action {
                ControlAction::Cancel => self.cancel = true,
                ControlAction::Stop => self.stopped = true,
                ControlAction::Start => {
                    self.stopped = false;
                    self.started = true;
                }
                ControlAction::Steer => self.steer(control.epoch.unwrap_or(0), &control.detail),
                ControlAction::Other(_) => {}
            },
            Fact::Returned(returned) => {
                self.returns.insert(returned.handle, returned.status);
            }
            _ => {}
        }
    }

    /// A steering request: its epoch, and the message it delivers, which
    /// waits for the next agent when it carries its text.
    fn steer(&mut self, epoch: u64, detail: &Value) {
        self.epoch = self.epoch.max(epoch);
        let field = |key: &str| detail.get(key).and_then(Value::as_str).map(str::to_owned);
        let Some(message) = field("message") else {
            return;
        };
        self.steering.push((epoch, message.clone()));
        if let Some(text) = field("text") {
            self.deferred.push((
                epoch,
                Steering {
                    id: message,
                    text,
                    actor: field("actor"),
                    data: detail.get("data").cloned().unwrap_or(Value::Null),
                },
            ));
        }
    }

    /// Whether the run is over: it finished, ended or was cancelled.
    pub(super) fn closed(&self) -> bool {
        self.ended.is_some() || self.cancel || self.finished.is_some()
    }

    pub(super) fn completed_attempt(&self, phase: &str, attempt: u64) -> Option<&Done> {
        self.completed
            .iter()
            .find(|done| done.phase == phase && done.attempt == attempt)
    }

    /// A participant or helper can outlive its phase until the driver next
    /// runs cleanup. The ledger closes the attempt as soon as it completes.
    pub(crate) fn active_attempt(&self, binding: &Binding) -> Option<&Entered> {
        if self.id != binding.run
            || self.closed()
            || self
                .completed_attempt(&binding.phase, binding.attempt)
                .is_some()
        {
            return None;
        }
        self.entered.iter().find(|entered| {
            entered.phase == binding.phase
                && entered.attempt == binding.attempt
                && entered.agent.is_some()
                && (binding.attempt_id.is_empty() || binding.attempt_id == entered.attempt_id)
        })
    }

    pub(super) fn entered_at(&self, phase: &str, attempt_id: &str) -> Option<&Entered> {
        self.entered
            .iter()
            .find(|entered| entered.phase == phase && entered.attempt_id == attempt_id)
    }

    pub(super) fn next_attempt(&self, phase: &str) -> u64 {
        let entered = self.entered.iter().filter(|entered| entered.phase == phase);
        u64::try_from(entered.count()).unwrap_or(u64::MAX - 1) + 1
    }

    /// The frontier: accepted completions replayed through the topology.
    pub(super) fn graph(&self, topology: &Topology) -> Result<Graph, String> {
        let launch = self.launch.as_ref().ok_or("the run has no launch")?;
        let history: Vec<AcceptedCompletion> = self
            .completed
            .iter()
            .zip(1..)
            .map(|(done, sequence)| AcceptedCompletion {
                sequence,
                from_phase: done.phase.clone(),
                route: done.route.clone(),
                attempt_id: done.attempt_id.clone(),
            })
            .collect();
        replay(&self.id, &launch.entry, topology, &history).map_err(|error| error.to_string())
    }

    /// The value a sequence delivered: the launch input for zero.
    pub(super) fn value(&self, sequence: u64) -> Value {
        if sequence == 0 {
            return self
                .launch
                .as_ref()
                .map_or(Value::Null, |launch| launch.input.clone());
        }
        usize::try_from(sequence - 1)
            .ok()
            .and_then(|index| self.completed.get(index))
            .map_or(Value::Null, |done| done.output.clone())
    }

    pub(crate) fn state(&self) -> RunState {
        match self.ended {
            Some(Lifecycle::Completed) => return RunState::Completed,
            Some(Lifecycle::Failed) => return RunState::Failed,
            Some(_) => return RunState::Cancelled,
            None => {}
        }
        if self.cancel {
            RunState::Cancelled
        } else if !self.started {
            RunState::Queued
        } else if self.stopped {
            RunState::Stopped
        } else if self.blocked.is_some() {
            RunState::Blocked
        } else {
            RunState::Running
        }
    }
}

/// The definition a run was launched under, with its topology, or why the
/// run cannot use it.
pub(super) fn definition(
    engine: &Engine,
    ledger: &Ledger,
) -> Result<Result<(Arc<Definition>, Topology), String>, Error> {
    let Some(launch) = &ledger.launch else {
        return Ok(Err("the run has no launch".into()));
    };
    let Some(definition) = engine
        .host()
        .workflow(&launch.definition)
        .map_err(Error::host)?
    else {
        return Ok(Err(format!(
            "workflow {:?} is not registered",
            launch.definition
        )));
    };
    if definition.version != launch.version {
        return Ok(Err(format!(
            "workflow {:?} is registered at version {} but the run was launched at version {}",
            launch.definition, definition.version, launch.version
        )));
    }
    Ok(match definition.topology() {
        Ok(topology) => Ok((definition, topology)),
        Err(error) => Err(error.to_string()),
    })
}

/// The inputs the hooks get for one phase attempt at `position`.
pub(super) fn phase_input(
    ledger: &Ledger,
    definition: &Definition,
    phase: &str,
    attempt: u64,
    position: &Position,
) -> Result<PhaseInput, String> {
    let launch = ledger.launch.as_ref().ok_or("the run has no launch")?;
    let history = position
        .history
        .iter()
        .filter_map(|&sequence| {
            let done = ledger
                .completed
                .get(usize::try_from(sequence).ok()?.checked_sub(1)?)?;
            Some(Accepted {
                sequence,
                phase: done.phase.clone(),
                attempt: done.attempt,
                route: done.route.clone(),
                output: done.output.clone(),
            })
        })
        .collect();
    let mut input = PhaseInput {
        run: ledger.id.clone(),
        chat: launch.chat.clone(),
        definition: definition.id.clone(),
        version: definition.version.clone(),
        phase: phase.to_owned(),
        attempt,
        attempt_id: position.attempt_id.clone(),
        epoch: ledger.epoch,
        launch: launch.input.clone(),
        inputs: position
            .inputs
            .iter()
            .map(|(port, &sequence)| (port.clone(), ledger.value(sequence)))
            .collect(),
        source: position.source.clone(),
        history,
        state: Value::Null,
        agent: None,
    };
    input.state = definition.extension.state(&input)?;
    Ok(input)
}

impl Engine {
    /// A workflow run as its ledger shows it.
    pub fn run(&self, id: &str) -> Result<RunView, Error> {
        let ledger = Ledger::load(self, id)?;
        let Some(launch) = &ledger.launch else {
            return Err(Error::Invalid(format!(
                "{id:?} was not launched by the engine"
            )));
        };
        let conversation = self.conversation(id)?;
        let active = self.active(&ledger)?;
        let frontier = self.frontier(&ledger)?;
        let finished = ledger
            .finished
            .as_ref()
            .and_then(|finished| finished.get("phase"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        let phase = active
            .first()
            .map(|active| active.phase.clone())
            .or(finished)
            .or_else(|| ledger.completed.last().map(|done| done.phase.clone()));
        Ok(RunView {
            id: id.to_owned(),
            definition: launch.definition.clone(),
            version: launch.version.clone(),
            chat: launch.chat.clone(),
            parent: conversation.parent,
            returns_to: launch.returns_to.clone(),
            state: ledger.state(),
            active,
            phase,
            epoch: ledger.epoch,
            steering: ledger
                .steering
                .iter()
                .map(|(_, message)| message.clone())
                .collect(),
            jobs: self.awaited_jobs(id)?,
            input: launch.input.clone(),
            outcome: ledger.finished.clone(),
            cursor: ledger.newest,
            frontier,
        })
    }

    fn frontier(&self, ledger: &Ledger) -> Result<Vec<Frontier>, Error> {
        if ledger.closed() {
            return Ok(Vec::new());
        }
        let Ok((definition, topology)) = definition(self, ledger)? else {
            return Ok(Vec::new());
        };
        let Ok(graph) = ledger.graph(&topology) else {
            return Ok(Vec::new());
        };
        Ok(graph
            .positions
            .iter()
            .map(|(name, position)| Frontier {
                phase: name.clone(),
                attempt_id: position.attempt_id.clone(),
                history: position.history.clone(),
                source: position.source.clone(),
                inputs: position
                    .inputs
                    .iter()
                    .map(|(port, &sequence)| (port.clone(), sequence))
                    .collect(),
                terminal: definition.phase(name).is_some_and(Phase::ends),
            })
            .collect())
    }

    fn active(&self, ledger: &Ledger) -> Result<Vec<ActivePhase>, Error> {
        if ledger.closed() {
            return Ok(Vec::new());
        }
        let found = definition(self, ledger)?.ok();
        let graph = found
            .as_ref()
            .and_then(|(definition, topology)| Some((definition, ledger.graph(topology).ok()?)));
        let Some((definition, graph)) = graph else {
            let open = ledger.entered.iter().filter(|entered| {
                ledger
                    .completed_attempt(&entered.phase, entered.attempt)
                    .is_none()
            });
            return Ok(open
                .map(|entered| ActivePhase {
                    phase: entered.phase.clone(),
                    attempt: entered.attempt,
                    agent: entered.agent.clone(),
                })
                .collect());
        };
        Ok(graph
            .positions
            .iter()
            .filter(|(name, _)| definition.phase(name).is_some_and(|phase| !phase.ends()))
            .map(
                |(name, position)| match ledger.entered_at(name, &position.attempt_id) {
                    Some(entered) => ActivePhase {
                        phase: name.clone(),
                        attempt: entered.attempt,
                        agent: entered.agent.clone(),
                    },
                    None => ActivePhase {
                        phase: name.clone(),
                        attempt: ledger.next_attempt(name),
                        agent: None,
                    },
                },
            )
            .collect())
    }

    /// Handles of the jobs the run's conversations await.
    fn awaited_jobs(&self, run: &str) -> Result<Vec<String>, Error> {
        let tree: BTreeSet<String> = self.execution_tree(run)?.into_iter().collect();
        let pending = self
            .log()
            .read(&Query::workspace(self.workspace()).kinds(&[PENDING]))?;
        let mut jobs = Vec::new();
        for entry in pending
            .iter()
            .filter(|entry| tree.contains(&entry.conversation))
        {
            // Children are the run's own; anything else is a host's job.
            if let Some(Fact::Awaiting(awaiting)) = read::decode(entry)?
                && ![Kind::Agent.as_str(), Kind::Workflow.as_str()]
                    .contains(&awaiting.kind.as_str())
            {
                jobs.push(awaiting.handle);
            }
        }
        Ok(jobs)
    }

    /// The run's events: every ledger entry after `after`, oldest first.
    /// Each entry's position is its cursor.
    pub fn run_events(
        &self,
        run: &str,
        after: Option<u64>,
        limit: Option<usize>,
    ) -> Result<Vec<Entry>, Error> {
        Ledger::load(self, run)?;
        let mut query = Query::conversation(self.workspace(), run).after(after.unwrap_or(1));
        query.limit = limit;
        Ok(self.log().read(&query)?)
    }

    /// The run's ledger, when it has not ended.
    pub(super) fn open_run(&self, run: &str, verb: &str) -> Result<Arc<Ledger>, Error> {
        let ledger = Ledger::load(self, run)?;
        if ledger.closed() {
            return Err(Error::Invalid(format!(
                "workflow run {run} cannot be {verb} while {}",
                ledger.state().as_str()
            )));
        }
        Ok(ledger)
    }
}
