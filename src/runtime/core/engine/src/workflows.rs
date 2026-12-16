//! Workflow runs: child conversations used as ledgers whose turn is a graph
//! driver instead of a model.
//!
//! The host registers [`Definition`]s: agent phases a root agent completes,
//! deterministic phases its [`Extension`] runs, terminal phases with an
//! outcome, named routes `{phase: {route: [destinations]}}` and the initial
//! phase. The `workflows` crate validates the topology and replays accepted
//! completions into the frontier. Launching creates the run conversation
//! with its `launch` entry and answers the call with the run's handle; the
//! caller awaits `pending:<run>`.
//!
//! The driver folds the ledger on every pass, so recovery after a restart is
//! folding it again. It enters each frontier phase once per attempt: an
//! agent phase spawns its root agent as a child of the run; a deterministic
//! phase records `invoked` before the extension runs it and `completed`
//! after. An invocation without a completion is an unknown outcome that
//! blocks the run and never runs again, unless the phase is replay-safe. A
//! root agent completes its phase with [`PhaseCompleteTool`]: the extension
//! checks the completion, which takes a declared route, and the completion
//! lands with the agent's end in one append conditioned on the ledger. A
//! terminal phase finishes the run and delivers the outcome to the caller.
//!
//! Controls: start, stop (no new phase is entered until started again),
//! cancel (`Engine::cancel_tree`) and steer, which records a new epoch and
//! delivers the steering message to the active phase agents. A completion
//! derived before the newest steering is stale.

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    sync::Arc,
};

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use syzygy_runtime_contracts::{
    MessageDirection,
    session::{MessageContent, SessionMessage},
};
use syzygy_runtime_storage::{CONVERSATION, Entry, Hold, LogError, NewEntry, Query, Write};
use syzygy_workflow_graph::{
    AcceptedCompletion, Destination, Graph, Node, Position, Topology, replay, validate_topology,
};

pub use syzygy_workflow_graph::Outcome;

use crate::{
    AgentSpec, Binding, CompletionMode, Conversation, Delivery, Denial, Effect, Engine, Error,
    InputKind, Kind, Pending, Spawn, Tool, ToolContext, ToolError, ToolOutcome,
    admission::Admission,
    agents::{
        self, COMPLETED, Lifecycle, ancestors, check_limits, children, completion_argument,
        completion_parameters, covered_by, creation, denied, derived, end_status, ending,
        epoch_seen, fresh, incoming, lifecycle, prepare_spawn, rejected, return_effect, tool_error,
        valid_id,
    },
    entries::{self, Meta, PendingBody, agent_handle, kinds::*, sources},
    state::Schedule,
    turn::{Ended, TurnOutcome, blank},
};

/// A phase of a workflow definition.
#[derive(Clone, Debug, PartialEq)]
pub struct Phase {
    pub name: String,
    /// Its named input ports; a route delivers to `phase.port`.
    pub inputs: Vec<String>,
    pub kind: PhaseKind,
    /// The route a completion takes when it names none and the phase has
    /// several.
    pub route: Option<String>,
    /// Fields every completion of the phase must carry, nonblank.
    pub required: Vec<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum PhaseKind {
    /// A root agent runs the phase and completes it with
    /// [`PhaseCompleteTool`].
    Agent(AgentPhase),
    /// The extension's `execute` runs it. An invocation a crash cut off
    /// blocks the run unless the phase is replay-safe.
    Deterministic { replay_safe: bool },
    /// Reaching it finishes the run with this outcome.
    Terminal(Outcome),
}

/// What an agent phase's root agent is.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AgentPhase {
    pub input: InputKind,
    pub role: String,
    /// The root agent's assignment, unless the extension seeds one.
    pub prompt: String,
    pub tools: Option<Vec<String>>,
    pub profile: Option<String>,
    /// The completion contract, such as a JSON schema, that the completion
    /// tool advertises.
    pub contract: Value,
    pub budget: u64,
    /// Whether a revisit of the phase binds the root agent of its earlier
    /// attempt again, continuing that conversation, instead of spawning a
    /// new one.
    pub reuse: bool,
}

impl Phase {
    pub fn agent(name: impl Into<String>, agent: AgentPhase) -> Self {
        Self::of(name, PhaseKind::Agent(agent))
    }

    pub fn deterministic(name: impl Into<String>) -> Self {
        Self::of(name, PhaseKind::Deterministic { replay_safe: false })
    }

    pub fn terminal(name: impl Into<String>, outcome: Outcome) -> Self {
        Self::of(name, PhaseKind::Terminal(outcome))
    }

    fn of(name: impl Into<String>, kind: PhaseKind) -> Self {
        Self {
            name: name.into(),
            inputs: vec!["input".into()],
            kind,
            route: None,
            required: Vec::new(),
        }
    }

    /// A deterministic phase whose extension may run again after a crash.
    pub fn replay_safe(mut self) -> Self {
        if let PhaseKind::Deterministic { replay_safe } = &mut self.kind {
            *replay_safe = true;
        }
        self
    }

    pub fn with_route(mut self, route: impl Into<String>) -> Self {
        self.route = Some(route.into());
        self
    }

    pub fn with_inputs(mut self, inputs: &[&str]) -> Self {
        self.inputs = inputs.iter().map(|&input| input.to_owned()).collect();
        self
    }

    pub fn with_required(mut self, fields: &[&str]) -> Self {
        self.required = fields.iter().map(|&field| field.to_owned()).collect();
        self
    }

    /// Whether reaching it ends the run.
    fn ends(&self) -> bool {
        matches!(self.kind, PhaseKind::Terminal(_))
    }
}

/// A registered workflow: its phases, named routes and where it starts.
#[derive(Clone)]
pub struct Definition {
    pub id: String,
    pub version: String,
    pub title: String,
    pub phases: Vec<Phase>,
    /// `{phase: {route: [destination]}}`. A destination is `phase.port`, or
    /// a phase with one input port.
    pub routes: BTreeMap<String, BTreeMap<String, Vec<String>>>,
    pub initial: String,
    /// Other phases a launch may start at.
    pub entries: Vec<String>,
    /// The JSON schema of a launch's input, for the launch tool.
    pub input: Value,
    pub extension: Arc<dyn Extension>,
}

impl fmt::Debug for Definition {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Definition")
            .field("id", &self.id)
            .field("version", &self.version)
            .field("phases", &self.phases)
            .field("routes", &self.routes)
            .field("initial", &self.initial)
            .finish_non_exhaustive()
    }
}

impl Definition {
    pub fn new(
        id: impl Into<String>,
        version: impl Into<String>,
        initial: impl Into<String>,
        phases: Vec<Phase>,
    ) -> Self {
        let id = id.into();
        Self {
            title: id.clone(),
            id,
            version: version.into(),
            phases,
            routes: BTreeMap::new(),
            initial: initial.into(),
            entries: Vec::new(),
            input: json!({"type": "object"}),
            extension: Arc::new(NoExtension),
        }
    }

    /// Add the route `name` from phase `from` to its destinations.
    pub fn route(mut self, from: &str, name: &str, to: &[&str]) -> Self {
        let destinations = to.iter().map(|&to| to.to_owned()).collect();
        self.routes
            .entry(from.to_owned())
            .or_default()
            .insert(name.to_owned(), destinations);
        self
    }

    pub fn with_extension(mut self, extension: Arc<dyn Extension>) -> Self {
        self.extension = extension;
        self
    }

    pub fn phase(&self, name: &str) -> Option<&Phase> {
        self.phases.iter().find(|phase| phase.name == name)
    }

    /// Check the definition and its topology: unique phases, at least one
    /// terminal phase, routes only from non-terminal phases to declared
    /// input ports, every phase reachable from the initial one, and entries
    /// with one input port.
    pub fn validate(&self) -> Result<(), Error> {
        self.topology().map(drop)
    }

    pub(crate) fn topology(&self) -> Result<Topology, Error> {
        let invalid =
            |message: String| Error::Invalid(format!("workflow {:?}: {message}", self.id));
        if self.id.trim().is_empty() || self.version.trim().is_empty() {
            return Err(invalid("a workflow needs an id and a version".into()));
        }
        let mut names = BTreeSet::new();
        for phase in &self.phases {
            if phase.name.trim().is_empty() || phase.name.contains('.') {
                return Err(invalid("phase names are nonblank and have no dots".into()));
            }
            if !names.insert(phase.name.as_str()) {
                return Err(invalid(format!("phase {:?} is declared twice", phase.name)));
            }
        }
        if !self.phases.iter().any(Phase::ends) {
            return Err(invalid(
                "a workflow needs at least one terminal phase".into(),
            ));
        }
        for source in self.routes.keys() {
            if !names.contains(source.as_str()) {
                return Err(invalid(format!("route source {source:?} is not a phase")));
            }
        }
        let mut topology = Topology::new();
        for phase in &self.phases {
            let declared = self.routes.get(&phase.name);
            if let Some(route) = &phase.route
                && !declared.is_some_and(|routes| routes.contains_key(route))
            {
                return Err(invalid(format!(
                    "phase {:?} defaults to {route:?}, which is not one of its routes",
                    phase.name
                )));
            }
            let mut routes = IndexMap::new();
            for (name, targets) in declared.into_iter().flatten() {
                let targets = targets
                    .iter()
                    .map(|target| self.destination(target))
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(invalid)?;
                routes.insert(name.clone(), targets);
            }
            let outcome = match phase.kind {
                PhaseKind::Terminal(outcome) => Some(outcome),
                _ => None,
            };
            let node = Node {
                name: phase.name.clone(),
                inputs: phase.inputs.clone(),
                routes,
                outcome,
            };
            node.validate()
                .map_err(|error| invalid(format!("phase {:?}: {error}", phase.name)))?;
            topology.insert(phase.name.clone(), node);
        }
        if self.phase(&self.initial).is_none_or(Phase::ends) {
            return Err(invalid(format!(
                "the initial phase {:?} must be a declared phase that does work",
                self.initial
            )));
        }
        validate_topology(&topology, &self.initial).map_err(|error| invalid(error.to_string()))?;
        for entry in &self.entries {
            let fits = self
                .phase(entry)
                .is_some_and(|phase| !phase.ends() && phase.inputs.len() == 1);
            if !fits {
                return Err(invalid(format!(
                    "entry {entry:?} must be a non-terminal phase with one input port"
                )));
            }
        }
        Ok(topology)
    }

    fn destination(&self, target: &str) -> Result<Destination, String> {
        if target.contains('.') {
            return Destination::parse(target).map_err(|error| error.to_string());
        }
        match self.phase(target).map(|phase| phase.inputs.as_slice()) {
            Some([port]) => Ok(Destination {
                node: target.to_owned(),
                port: port.clone(),
            }),
            Some(_) => Err(format!(
                "destination {target:?} has several input ports; name one"
            )),
            None => Err(format!("undeclared destination {target}")),
        }
    }
}

/// A workflow's own logic, which FCA's extension protocol plugs into. Every
/// hook has a default; an error is text the engine reports.
pub trait Extension: Send + Sync {
    /// Check and normalize a launch: its input, and its entry among the
    /// definition's entries.
    fn validate_launch(&self, launch: &mut Launch) -> Result<(), String> {
        let _ = launch;
        Ok(())
    }

    /// Domain state folded from a phase's causal history, handed to the
    /// other hooks as `PhaseInput::state`.
    fn state(&self, phase: &PhaseInput) -> Result<Value, String> {
        let _ = phase;
        Ok(Value::Null)
    }

    /// An agent phase's assignment. None uses the phase's prompt.
    fn seed(&self, phase: &PhaseInput) -> Result<Option<Seed>, String> {
        let _ = phase;
        Ok(None)
    }

    /// Agents that work beside an agent phase's root agent, spawned with it.
    /// Each needs an id; the engine binds it to the attempt, makes the root
    /// agent (`<run>:<phase>:<attempt>`) its owner unless it names one, and
    /// closes it when the attempt completes.
    fn participants(&self, phase: &PhaseInput) -> Result<Vec<Spawn>, String> {
        let _ = phase;
        Ok(Vec::new())
    }

    /// Run a deterministic phase and return its completion, which is checked
    /// as an agent's would be. An error fails the run.
    fn execute(&self, phase: &PhaseInput) -> Result<Value, String> {
        Err(format!(
            "no executor runs deterministic phase {:?}",
            phase.phase
        ))
    }

    /// Check a completion and choose its route. An error is the repair the
    /// phase's agent reads. The default accepts it whole, naming no route.
    fn validate(&self, phase: &PhaseInput, completion: &Value) -> Result<PhaseCompletion, String> {
        let _ = phase;
        Ok(PhaseCompletion {
            route: None,
            output: completion.clone(),
        })
    }

    /// Shape the single incoming result of a finished run. This is a pure
    /// projection and may be called again if the conditional append races.
    /// The engine assigns the return id, recipient and pending correlation.
    fn outcome(
        &self,
        run: &str,
        launch: &Value,
        finished: &Value,
    ) -> Result<Option<Delivery>, String> {
        let _ = (run, launch, finished);
        Ok(None)
    }

    /// A report kept with an accepted completion, for views.
    fn report(&self, phase: &PhaseInput, completion: &PhaseCompletion) -> Result<Value, String> {
        let _ = (phase, completion);
        Ok(Value::Null)
    }
}

struct NoExtension;

impl Extension for NoExtension {}

/// An agent phase's assignment.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Seed {
    pub text: String,
    /// Host data kept with the assignment.
    pub data: Value,
    /// Messages the root agent receives before its assignment, such as the
    /// source material it works from. They land with its creation.
    pub context: Vec<Delivery>,
    /// The assignment message as the host shapes it, carrying `text`; the
    /// engine writes a plain one with `data` when unset.
    pub assignment: Option<Delivery>,
}

impl Seed {
    /// A plain assignment with no host data or context.
    pub fn new(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            ..Self::default()
        }
    }
}

/// A checked completion: the route it takes, when it names one, and the
/// output it hands to the phases it reaches.
#[derive(Clone, Debug, PartialEq)]
pub struct PhaseCompletion {
    pub route: Option<String>,
    pub output: Value,
}

/// An accepted completion in a run's history.
#[derive(Clone, Debug, PartialEq)]
pub struct Accepted {
    /// Its place in the run's acceptance order, from one.
    pub sequence: u64,
    pub phase: String,
    pub attempt: u64,
    pub route: String,
    pub output: Value,
}

/// What the extension's hooks know about one phase attempt.
#[derive(Clone, Debug, PartialEq)]
pub struct PhaseInput {
    pub run: String,
    pub chat: String,
    pub definition: String,
    pub version: String,
    pub phase: String,
    pub attempt: u64,
    /// The id the graph gives this activation of the phase.
    pub attempt_id: String,
    pub epoch: u64,
    /// The launch's input.
    pub launch: Value,
    /// Each input port's value: the output of the completion that delivered
    /// it, or the launch input at the entry.
    pub inputs: BTreeMap<String, Value>,
    /// The phase whose completion led here.
    pub source: Option<String>,
    /// The accepted completions that led here, oldest first.
    pub history: Vec<Accepted>,
    /// What the extension's `state` folded.
    pub state: Value,
    /// The root agent the attempt binds, for an agent phase being entered
    /// or completed.
    pub agent: Option<String>,
}

/// A request to launch a workflow run.
#[derive(Clone, Debug, PartialEq)]
pub struct Launch {
    /// The run's conversation id; the engine names one when unset.
    pub id: Option<String>,
    pub definition: String,
    /// A JSON object.
    pub input: Value,
    /// The phase it starts at: the definition's initial phase when unset.
    pub entry: Option<String>,
    /// What its phase agents may be delegated.
    pub budget: u64,
    /// Whether it runs at once or waits for a start.
    pub start: bool,
    /// Opaque host data.
    pub data: Value,
}

impl Launch {
    pub fn new(definition: impl Into<String>, input: Value) -> Self {
        Self {
            id: None,
            definition: definition.into(),
            input,
            entry: None,
            budget: 0,
            start: true,
            data: Value::Null,
        }
    }
}

/// A launched run.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Launched {
    pub id: String,
    /// False when the same launch had already landed.
    pub new: bool,
    pub entry: String,
}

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

/// A steering message for a run: the operator's text, under the id the host
/// gave the message.
#[derive(Clone, Debug, PartialEq)]
pub struct Steering {
    pub id: String,
    pub text: String,
    pub data: Value,
    pub actor: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct LaunchBody {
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

pub(crate) struct Entered {
    pub phase: String,
    pub attempt: u64,
    pub attempt_id: String,
    pub agent: Option<String>,
    /// The handle the run awaits its root agent under.
    pub handle: Option<String>,
}

pub(crate) struct Done {
    pub phase: String,
    pub attempt: u64,
    pub route: String,
    pub output: Value,
    pub completion: Value,
    pub attempt_id: String,
}

/// A run's ledger, folded.
#[derive(Default)]
pub(crate) struct Ledger {
    pub id: String,
    pub newest: u64,
    pub launch: Option<LaunchBody>,
    pub entered: Vec<Entered>,
    pub invoked: BTreeSet<(String, u64)>,
    /// In acceptance order: the n-th is sequence n.
    pub completed: Vec<Done>,
    pub finished: Option<Value>,
    pub ended: Option<Lifecycle>,
    pub cancel: bool,
    pub started: bool,
    pub stopped: bool,
    pub epoch: u64,
    pub steering: Vec<(u64, String)>,
    /// Steering that arrived between agents or during deterministic work.
    deferred: Vec<(u64, Steering)>,
    /// How each phase agent that returned ended.
    pub returns: BTreeMap<String, String>,
    pub statuses: usize,
    /// The reason the newest status gives, when it blocks the run.
    pub blocked: Option<String>,
}

impl Ledger {
    pub(crate) fn load(engine: &Engine, run: &str) -> Result<Self, Error> {
        let entries = engine
            .log()
            .read(&Query::conversation(engine.workspace(), run))?;
        let workflow = entries.first().is_some_and(|entry| {
            entry.kind == CONVERSATION
                && entry.metadata.get("kind").map(String::as_str) == Some(Kind::Workflow.as_str())
        });
        if !workflow {
            return Err(Error::NotFound(format!("workflow run {run:?}")));
        }
        let mut ledger = Self {
            id: run.to_owned(),
            ..Self::default()
        };
        for entry in &entries {
            ledger.newest = ledger.newest.max(entry.position);
            ledger.fold(entry);
        }
        ledger.started |= ledger.launch.as_ref().is_some_and(|launch| launch.start);
        Ok(ledger)
    }

    fn fold(&mut self, entry: &Entry) {
        let body = &entry.body;
        let text = |key: &str| body.get(key).and_then(Value::as_str).map(str::to_owned);
        match entry.kind.as_str() {
            LAUNCH => self.launch = serde_json::from_value(body.clone()).ok(),
            PHASE => {
                let phase = text("phase").unwrap_or_default();
                let attempt = body.get("attempt").and_then(Value::as_u64).unwrap_or(0);
                let attempt_id = text("attempt_id").unwrap_or_default();
                match body.get("event").and_then(Value::as_str) {
                    Some("entered") => {
                        if body.get("agent").is_some() {
                            self.deferred.clear();
                        }
                        self.entered.push(Entered {
                            phase,
                            attempt,
                            attempt_id,
                            handle: text("handle").or_else(|| text("agent")),
                            agent: text("agent"),
                        });
                    }
                    Some("invoked") => {
                        self.invoked.insert((phase, attempt));
                    }
                    Some("completed") => self.completed.push(Done {
                        phase,
                        attempt,
                        route: text("route").unwrap_or_default(),
                        output: body.get("output").cloned().unwrap_or(Value::Null),
                        completion: body.get("completion").cloned().unwrap_or(Value::Null),
                        attempt_id,
                    }),
                    _ => {}
                }
            }
            FINISHED => self.finished = Some(body.clone()),
            STATUS => {
                self.statuses += 1;
                let state = text("state").unwrap_or_default();
                if let Some(end) = Lifecycle::ended(&state) {
                    self.ended.get_or_insert(end);
                }
                self.blocked = (state == "blocked").then(|| text("reason").unwrap_or_default());
            }
            CONTROL => match entry.metadata.get("action").map(String::as_str) {
                Some("cancel") => self.cancel = true,
                Some("stop") => self.stopped = true,
                Some("start") => {
                    self.stopped = false;
                    self.started = true;
                }
                Some("steer") => {
                    let epoch = body.get("epoch").and_then(Value::as_u64).unwrap_or(0);
                    self.epoch = self.epoch.max(epoch);
                    if let Some(message) = body.pointer("/detail/message").and_then(Value::as_str) {
                        self.steering.push((epoch, message.to_owned()));
                        if let Some(text) = body.pointer("/detail/text").and_then(Value::as_str) {
                            self.deferred.push((
                                epoch,
                                Steering {
                                    id: message.to_owned(),
                                    text: text.to_owned(),
                                    actor: body
                                        .pointer("/detail/actor")
                                        .and_then(Value::as_str)
                                        .map(str::to_owned),
                                    data: body
                                        .pointer("/detail/data")
                                        .cloned()
                                        .unwrap_or(Value::Null),
                                },
                            ));
                        }
                    }
                }
                _ => {}
            },
            MESSAGE => {
                if let Some(agent) = entry.id.strip_prefix("return:") {
                    let status = body
                        .pointer("/message/content/result/status")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    self.returns.insert(agent.to_owned(), status.to_owned());
                }
            }
            _ => {}
        }
    }

    /// Whether the run is over: it finished, ended or was cancelled.
    pub(crate) fn closed(&self) -> bool {
        self.ended.is_some() || self.cancel || self.finished.is_some()
    }

    pub(crate) fn completed_attempt(&self, phase: &str, attempt: u64) -> Option<&Done> {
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

    fn entered_at(&self, phase: &str, attempt_id: &str) -> Option<&Entered> {
        self.entered
            .iter()
            .find(|entered| entered.phase == phase && entered.attempt_id == attempt_id)
    }

    fn next_attempt(&self, phase: &str) -> u64 {
        let entered = self.entered.iter().filter(|entered| entered.phase == phase);
        u64::try_from(entered.count()).unwrap_or(u64::MAX - 1) + 1
    }

    /// The frontier: accepted completions replayed through the topology.
    fn graph(&self, topology: &Topology) -> Result<Graph, String> {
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
    fn value(&self, sequence: u64) -> Value {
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
fn definition(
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
fn phase_input(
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

/// Check a completion as its phase demands: the extension's validation, the
/// required fields, and a declared route.
fn check(
    definition: &Definition,
    phase: &Phase,
    input: &PhaseInput,
    completion: &Value,
) -> Result<PhaseCompletion, String> {
    if !completion
        .as_object()
        .is_some_and(|fields| !fields.is_empty())
    {
        return Err("completion contract must not be empty".into());
    }
    let checked = definition.extension.validate(input, completion)?;
    let missing: Vec<&str> = phase
        .required
        .iter()
        .map(String::as_str)
        .filter(|field| match completion.get(*field) {
            None | Some(Value::Null) => true,
            Some(Value::String(text)) => text.trim().is_empty(),
            Some(_) => false,
        })
        .collect();
    if !missing.is_empty() {
        return Err(format!(
            "completion is missing required field(s): {}",
            missing.join(", ")
        ));
    }
    let route = route(definition, phase, checked.route.as_deref())?;
    Ok(PhaseCompletion {
        route: Some(route),
        output: checked.output,
    })
}

/// The route a completion takes: the one it names, else the phase's
/// default, else the phase's only route.
fn route(definition: &Definition, phase: &Phase, named: Option<&str>) -> Result<String, String> {
    let allowed: Vec<&String> = definition
        .routes
        .get(&phase.name)
        .map(|routes| routes.keys().collect())
        .unwrap_or_default();
    let listed = allowed
        .iter()
        .map(|route| route.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    let target = match (named, &phase.route, allowed.as_slice()) {
        (_, _, []) => {
            return Err(format!("phase {:?} has no declared transition", phase.name));
        }
        (Some(named), ..) => named.to_owned(),
        (None, Some(default), _) => default.clone(),
        (None, None, [only]) => (*only).clone(),
        (None, None, _) => {
            return Err(format!(
                "phase {:?} allows {listed}; name the route in the completion",
                phase.name
            ));
        }
    };
    if !allowed.contains(&&target) {
        return Err(format!(
            "phase {:?} cannot move to {target:?}; allowed: {listed}",
            phase.name
        ));
    }
    Ok(target)
}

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
fn landed(engine: &Engine, writes: &[Write<'_>], hold: Option<&mut Hold>) -> Result<bool, Error> {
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

struct SteeringEffect {
    run: String,
    after: u64,
    agents: Vec<String>,
    control: NewEntry,
    copy: NewEntry,
}

impl SteeringEffect {
    fn add_to<'a>(&'a self, writes: &mut Vec<Write<'a>>) {
        writes.push(Write {
            conversation: &self.run,
            after: Some(self.after),
            entries: std::slice::from_ref(&self.control),
        });
        writes.extend(self.agents.iter().map(|agent| Write {
            conversation: agent,
            after: None,
            entries: std::slice::from_ref(&self.copy),
        }));
    }
}

/// Preserve the same message identity and attribution for immediate and
/// deferred steering. Only the receiving conversation owns the input.
fn steering_entry(run: &str, epoch: u64, steering: &Steering) -> Result<NewEntry, Error> {
    let mut result = Map::new();
    result.insert(
        "steering".into(),
        json!({"run": run, "epoch": epoch, "message": steering.id}),
    );
    let content = MessageContent::new(
        steering.text.as_str(),
        sources::OPERATOR,
        None,
        Some(result),
        Vec::new(),
    )?;
    let message = SessionMessage::new(
        format!("steer:{run}:{epoch}"),
        MessageDirection::Incoming,
        Arc::new(content),
        0,
    )?;
    let meta = Meta {
        source: sources::OPERATOR,
        actor: steering.actor.as_deref(),
        wake: true,
        answers: None,
    };
    entries::message(&message, &steering.data, meta)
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
        let Some(binding) = AgentSpec::of(&child).and_then(|spec| spec.workflow) else {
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
        if status != Lifecycle::Completed.as_str()
            && ledger
                .completed_attempt(&entered.phase, entered.attempt)
                .is_none()
        {
            return fail(format!(
                "phase {:?} attempt {} ended without a completion: its agent {agent} {status}",
                entered.phase, entered.attempt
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
    let Some(spec) = AgentSpec::of(agent) else {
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
                && AgentSpec::of(&agent).is_some_and(|spec| ending(&spec, &state).is_some())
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
    let mut input = match phase_input(ledger, definition, name, attempt, position) {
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
            let reused = reusable(engine, ledger, name, agent)?;
            let root = reused.as_ref().map_or_else(
                || format!("{}:{name}:{attempt}", run.id),
                |agent| agent.id.clone(),
            );
            input.agent = Some(root.clone());
            let binding = |executor| Binding {
                run: run.id.clone(),
                phase: name.to_owned(),
                attempt,
                executor,
                epoch: ledger.epoch,
                attempt_id: position.attempt_id.clone(),
            };
            let spec = AgentSpec {
                role: agent.role.clone(),
                input: agent.input,
                completion: Some(CompletionMode::Explicit),
                contract: agent.contract.clone(),
                tools: agent.tools.clone(),
                profile: agent.profile.clone(),
                budget: agent.budget,
                returns_to: Some(run.id.clone()),
                workflow: Some(binding(true)),
                ..AgentSpec::default()
            };
            let seed = match definition.extension.seed(&input) {
                Ok(seed) => seed.unwrap_or_else(|| Seed::new(agent.prompt.clone())),
                Err(reason) => {
                    ensure_held(hold)?;
                    if reused.is_none() {
                        refused(engine, run, &root, spec, &agent.prompt, &reason, hold)?;
                    }
                    return Ok(Err(reason));
                }
            };
            if blank(&seed.text) {
                return Ok(Err(format!("phase {name:?} has no assignment")));
            }
            let term = reused.as_ref().map_or(1, |agent| agent.term + 1);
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
            let context = seed.context;
            let mut rebound = None;
            let mut spawns = Vec::new();
            match &reused {
                Some(agent) => {
                    let mut first: Vec<&Delivery> = context.iter().collect();
                    first.push(&assignment);
                    rebound = Some(rebind(engine, agent, &spec, &first)?);
                }
                None => spawns.push(Spawn {
                    id: Some(root.clone()),
                    spec,
                    assignment,
                }),
            }
            let participants = match definition.extension.participants(&input) {
                Ok(participants) => participants,
                Err(reason) => return Ok(Err(reason)),
            };
            let Some(total) = participants.iter().try_fold(agent.budget, |sum, child| {
                sum.checked_add(child.spec.budget)
            }) else {
                return Ok(Err("phase children exceed the delegated budget".into()));
            };
            if let Some(denial) =
                agents::check_batch_limits(engine, run, 1 + participants.len(), total)?
            {
                return Ok(Err(denial.message));
            }
            for mut participant in participants {
                if participant.id.is_none() {
                    return Ok(Err(format!("a participant of phase {name:?} needs an id")));
                }
                participant.spec.workflow = Some(binding(false));
                participant.spec.owner.get_or_insert_with(|| root.clone());
                participant.spec.returns_to = Some(run.id.clone());
                spawns.push(participant);
            }
            let mut own = Vec::new();
            let mut children = Vec::new();
            if let Some(agent) = &reused {
                own.push(entries::pending(&PendingBody {
                    handle: agent_handle(&agent.id, term),
                    kind: Kind::Agent.as_str().into(),
                    call_id: String::new(),
                    tool: String::new(),
                    detail: json!({"phase": name, "attempt": attempt}),
                }));
            }
            for (index, spawn) in spawns.into_iter().enumerate() {
                let id = spawn.id.unwrap_or_default();
                // The root agent reads its context before its assignment.
                let mut first: Vec<&Delivery> = Vec::new();
                if index == 0 && reused.is_none() {
                    first.extend(context.iter());
                }
                first.push(&spawn.assignment);
                let child = match prepare_spawn(engine, run, id, spawn.spec, &first, false)? {
                    Ok(child) => child,
                    Err(denial) => return Ok(Err(denial.message)),
                };
                own.push(entries::pending(&PendingBody {
                    handle: child.id.clone(),
                    kind: Kind::Agent.as_str().into(),
                    call_id: String::new(),
                    tool: String::new(),
                    detail: json!({"phase": name, "attempt": attempt}),
                }));
                children.push(child);
            }
            // These copies and the phase entry that consumes them land
            // together. The run position protects a concurrent steering.
            for (epoch, steering) in &ledger.deferred {
                let copy = steering_entry(&run.id, *epoch, steering)?;
                if let Some(rebound) = &mut rebound {
                    rebound.entries.push(copy.clone());
                }
                for child in &mut children {
                    child.creation.entries.push(copy.clone());
                }
            }
            let helpers = if reused.is_some() {
                &children[..]
            } else {
                &children[1..]
            };
            let participants: Vec<&str> = helpers.iter().map(|child| child.id.as_str()).collect();
            entered.insert("kind".into(), "agent".into());
            entered.insert("handle".into(), agent_handle(&root, term).into());
            entered.insert("agent".into(), root.into());
            entered.insert("participants".into(), participants.into());
            own.insert(0, phase_entry(name, attempt, "entered", entered));
            let mut writes = vec![Write {
                conversation: &run.id,
                after: Some(ledger.newest),
                entries: &own,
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
            landed(engine, &writes, Some(hold))?;
            Ok(Ok(()))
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

/// Record a phase attempt's root agent whose assignment the extension
/// refused to seed: it starts from the phase's own prompt and has failed
/// with the reason, so the attempt shows who could not start it.
fn refused(
    engine: &Engine,
    run: &Conversation,
    root: &str,
    spec: AgentSpec,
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
    if !agent.reuse {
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
    spec: &AgentSpec,
    first: &[&Delivery],
) -> Result<Effect, Error> {
    let body = serde_json::to_value(spec)
        .map_err(|error| Error::Invalid(format!("unserializable spec: {error}")))?;
    let mut messages = Vec::new();
    for delivery in first {
        messages.extend(Effect::delivery(&agent.id, delivery)?.entries);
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
    if let Some(back) = return_effect(engine, agent, Lifecycle::Completed, &checked.output)? {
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

/// The launch a caller asks for, checked and ready to land.
struct Prepared {
    id: String,
    definition: String,
    entry: String,
    creation: Effect,
}

fn prepare_launch(
    engine: &Engine,
    caller: &Conversation,
    id: String,
    mut launch: Launch,
    call: Option<String>,
) -> Result<Result<Prepared, Denial>, Error> {
    if lifecycle(engine, caller)?.terminal() {
        let message = format!("{} has ended and cannot launch a workflow", caller.id);
        return Ok(Err(Denial::new("ended", message)));
    }
    let Some(definition) = engine
        .host()
        .workflow(&launch.definition)
        .map_err(Error::host)?
    else {
        let message = format!("unknown workflow: {}", launch.definition);
        return Ok(Err(Denial::new("unknown_workflow", message)));
    };
    if let Err(error) = definition.validate() {
        return Ok(Err(Denial::new("invalid_workflow", error.to_string())));
    }
    if launch.input.is_null() {
        launch.input = json!({});
    }
    if !launch.input.is_object() {
        return Ok(Err(Denial::new(
            "input",
            "workflow input must be an object",
        )));
    }
    if let Err(reason) = definition.extension.validate_launch(&mut launch) {
        return Ok(Err(Denial::new("rejected", reason)));
    }
    let entry = launch
        .entry
        .clone()
        .unwrap_or_else(|| definition.initial.clone());
    if entry != definition.initial && !definition.entries.contains(&entry) {
        let message = format!("workflow {} cannot start at phase {entry:?}", definition.id);
        return Ok(Err(Denial::new("entry", message)));
    }
    if let Some(denial) = check_limits(engine, caller, launch.budget)? {
        return Ok(Err(denial));
    }
    let body = LaunchBody {
        definition: definition.id.clone(),
        version: definition.version.clone(),
        input: launch.input,
        entry: entry.clone(),
        chat: ancestors(engine, caller)?
            .pop()
            .unwrap_or_else(|| caller.id.clone()),
        returns_to: caller.id.clone(),
        budget: launch.budget,
        start: launch.start,
        call,
        data: launch.data,
    };
    let body = serde_json::to_value(&body)
        .map_err(|error| Error::Invalid(format!("unserializable launch: {error}")))?;
    let creation = creation(
        &id,
        caller,
        Kind::Workflow,
        NewEntry::new(LAUNCH, LAUNCH, body),
        Vec::new(),
    );
    Ok(Ok(Prepared {
        id,
        definition: definition.id.clone(),
        entry,
        creation,
    }))
}

impl Engine {
    /// Launch a workflow run under `caller`, which awaits `pending:<run>`
    /// and is woken by its outcome. The definition comes from
    /// `Host::workflow`; its extension checks the launch; the depth,
    /// children and budget limits apply as to a spawn.
    pub fn launch(&self, caller: &str, launch: Launch) -> Result<Launched, Error> {
        let caller = self.conversation(caller)?;
        let id = launch.id.clone().unwrap_or_else(|| fresh("run"));
        valid_id(&id)?;
        let prepared = prepare_launch(self, &caller, id, launch, None)?
            .map_err(|denial| Error::Invalid(denial.message))?;
        let pending = entries::pending(&PendingBody {
            handle: prepared.id.clone(),
            kind: Kind::Workflow.as_str().into(),
            call_id: String::new(),
            tool: String::new(),
            detail: json!({"workflow": prepared.definition, "entry": prepared.entry}),
        });
        let writes = [
            Write {
                conversation: &prepared.id,
                after: None,
                entries: &prepared.creation.entries,
            },
            Write {
                conversation: &caller.id,
                after: None,
                entries: std::slice::from_ref(&pending),
            },
        ];
        let appended = self.log().append(self.workspace(), &writes)?;
        Ok(Launched {
            new: appended.first().is_some_and(|appended| appended.new),
            id: prepared.id,
            entry: prepared.entry,
        })
    }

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
            jobs: self.jobs(id)?,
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
    fn jobs(&self, run: &str) -> Result<Vec<String>, Error> {
        let tree: BTreeSet<String> = self.tree(run)?.into_iter().collect();
        let pending = self
            .log()
            .read(&Query::workspace(self.workspace()).kinds(&[PENDING]))?;
        Ok(pending
            .into_iter()
            .filter(|entry| tree.contains(&entry.conversation))
            .filter(|entry| {
                !matches!(
                    entry.metadata.get("kind").map(String::as_str),
                    Some("agent" | "workflow")
                )
            })
            .filter_map(|entry| Some(entry.body.get("handle")?.as_str()?.to_owned()))
            .collect())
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

    /// Deliver operator input and all the steering it requests in one
    /// append. An epoch the caller did not see rejects the entire delivery.
    pub fn deliver_and_steer(
        &self,
        conversation: &str,
        delivery: Delivery,
        runs: &[(String, u64)],
        data: Value,
    ) -> Result<crate::Delivered, Error> {
        if runs.is_empty() {
            return self.deliver(conversation, delivery);
        }
        if self.conversation(conversation)?.kind != Kind::Chat
            || delivery.source != sources::OPERATOR
            || delivery.message.direction() != MessageDirection::Incoming
            || blank(delivery.message.content().text())
        {
            return Err(Error::Invalid(
                "steering requires operator input at a chat".into(),
            ));
        }
        let steering = Steering {
            id: delivery.message.message_id().to_owned(),
            text: delivery.message.content().text().to_owned(),
            actor: delivery.actor.clone(),
            data,
        };
        let root = Effect::delivery(conversation, &delivery)?;
        loop {
            let mut targets = BTreeSet::new();
            let mut effects = Vec::new();
            for (run, epoch) in runs {
                let ledger = Ledger::load(self, run)?;
                if !targets.insert(run)
                    || ledger
                        .launch
                        .as_ref()
                        .is_none_or(|launch| launch.chat != conversation)
                {
                    return Err(Error::Invalid(
                        "invalid steering targets for this chat".into(),
                    ));
                }
                if ledger.steering.iter().any(|(_, id)| id == &steering.id) {
                    continue;
                }
                if ledger.closed() || ledger.epoch != *epoch {
                    return Err(Error::Invalid(format!(
                        "workflow {run} is closed or its steering epoch changed"
                    )));
                }
                effects.push(self.steering_effect(&ledger, &steering)?);
            }
            let mut writes = vec![Write {
                conversation,
                after: None,
                entries: &root.entries,
            }];
            for effect in &effects {
                effect.add_to(&mut writes);
            }
            match self.log().append(self.workspace(), &writes) {
                Ok(rows) => {
                    return Ok(crate::Delivered {
                        position: rows[0].position,
                        new: rows[0].new,
                    });
                }
                Err(LogError::Stale) => continue,
                Err(error) => return Err(error.into()),
            }
        }
    }

    /// Steer a run: record the next epoch and deliver the steering message
    /// to its active phase agents, which take it as operator input. Steering
    /// cancels nothing already submitted. The same message id again joins
    /// the first. Returns the run's new epoch.
    pub fn steer_workflow(&self, run: &str, steering: Steering) -> Result<u64, Error> {
        if steering.id.trim().is_empty() || steering.text.trim().is_empty() {
            return Err(Error::Invalid(
                "steering needs a message id and text".into(),
            ));
        }
        loop {
            let ledger = self.open_run(run, "steered")?;
            if let Some((epoch, _)) = ledger
                .steering
                .iter()
                .find(|(_, message)| *message == steering.id)
            {
                return Ok(*epoch);
            }
            let effect = self.steering_effect(&ledger, &steering)?;
            let mut writes = Vec::new();
            effect.add_to(&mut writes);
            if landed(self, &writes, None)? {
                return Ok(ledger.epoch + 1);
            }
        }
    }

    fn steering_effect(
        &self,
        ledger: &Ledger,
        steering: &Steering,
    ) -> Result<SteeringEffect, Error> {
        let run = ledger.id.as_str();
        let epoch = ledger.epoch + 1;
        let mut agents = Vec::new();
        for child in children(self, run)? {
            let Some(binding) = AgentSpec::of(&child).and_then(|spec| spec.workflow) else {
                continue;
            };
            let open = binding.run == run
                && ledger
                    .completed_attempt(&binding.phase, binding.attempt)
                    .is_none()
                && !lifecycle(self, &child)?.terminal();
            if open {
                agents.push(child.id);
            }
        }
        let mut detail = json!({"message": steering.id, "agents": agents});
        if agents.is_empty() {
            detail["text"] = steering.text.clone().into();
            detail["actor"] = steering.actor.clone().into();
        }
        if !steering.data.is_null() {
            detail["data"] = steering.data.clone();
        }
        let control = entries::control(
            &format!("steer:{epoch}"),
            "steer",
            json!({"action": "steer", "epoch": epoch, "detail": detail}),
        );
        Ok(SteeringEffect {
            run: ledger.id.clone(),
            after: ledger.newest,
            agents,
            control,
            copy: steering_entry(run, epoch, steering)?,
        })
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
        let Some(binding) = AgentSpec::of(&agent)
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

    /// The run's ledger, when it has not ended.
    fn open_run(&self, run: &str, verb: &str) -> Result<Ledger, Error> {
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

/// Launches a registered workflow run under the calling conversation and
/// answers at once with its handle; the run's outcome arrives later.
/// Arguments: `workflow`, the definition id, and `input`, an object.
pub struct LaunchTool;

impl LaunchTool {
    /// The argument schema: one branch per definition, each with its input
    /// schema.
    pub fn parameters(definitions: &[&Definition]) -> Value {
        if definitions.is_empty() {
            return json!({
                "type": "object",
                "properties": {"workflow": {"type": "string"}, "input": {"type": "object"}},
                "required": ["workflow", "input"],
            });
        }
        let branches: Vec<Value> = definitions
            .iter()
            .map(|definition| {
                json!({
                    "type": "object",
                    "properties": {
                        "workflow": {"const": definition.id},
                        "input": definition.input,
                    },
                    "required": ["workflow", "input"],
                    "additionalProperties": false,
                })
            })
            .collect();
        json!({"oneOf": branches})
    }
}

impl Tool for LaunchTool {
    fn call(
        &self,
        context: &ToolContext,
        arguments: &Map<String, Value>,
    ) -> Result<ToolOutcome, ToolError> {
        let Some(workflow) = arguments
            .get("workflow")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|workflow| !workflow.is_empty())
        else {
            return Ok(rejected("workflow must name a registered workflow"));
        };
        let input = arguments.get("input").cloned().unwrap_or_else(|| json!({}));
        if !input.is_object() {
            return Ok(rejected("workflow input must be an object"));
        }
        let engine = &context.engine;
        let caller = engine
            .conversation(&context.conversation)
            .map_err(tool_error)?;
        let id = derived("run", &caller.id, &context.call_id);
        let launch = Launch::new(workflow, input);
        let prepared =
            match prepare_launch(engine, &caller, id, launch, Some(context.call_id.clone()))
                .map_err(tool_error)?
            {
                Ok(prepared) => prepared,
                Err(denial) => return Ok(denied(denial)),
            };
        let mut result = Map::new();
        result.insert("executionId".into(), prepared.id.clone().into());
        result.insert("workflow".into(), prepared.definition.clone().into());
        result.insert("entry".into(), prepared.entry.clone().into());
        let pending = Pending {
            handle: prepared.id,
            kind: Kind::Workflow.as_str().into(),
            detail: json!({"workflow": prepared.definition, "entry": prepared.entry}),
        };
        let text = format!("Workflow '{}' started.", prepared.definition);
        Ok(ToolOutcome::pending(text, pending)
            .with_result(result)
            .with_effect(prepared.creation))
    }
}

/// Completes the calling root agent's workflow phase. Only the phase's root
/// agent may: its attempt must be current and its completion derived under
/// the run's current steering epoch. The extension, the phase's required
/// fields and its routes check the completion; a rejection is a failure the
/// agent repairs. Argument: `completion`, an object.
pub struct PhaseCompleteTool;

impl PhaseCompleteTool {
    /// The argument schema: `completion`, shaped by the phase's contract.
    pub fn parameters(contract: Option<&Value>) -> Value {
        completion_parameters(contract)
    }
}

impl Tool for PhaseCompleteTool {
    fn call(
        &self,
        context: &ToolContext,
        arguments: &Map<String, Value>,
    ) -> Result<ToolOutcome, ToolError> {
        let engine = &context.engine;
        let agent = engine
            .conversation(&context.conversation)
            .map_err(tool_error)?;
        let executor = AgentSpec::of(&agent)
            .and_then(|spec| spec.workflow)
            .is_some_and(|binding| binding.executor);
        if !executor {
            return Ok(rejected("phase completion requires the phase's root agent"));
        }
        let Some(completion) = completion_argument(arguments) else {
            return Ok(rejected("completion must be a non-empty JSON object"));
        };
        match engine
            .complete_phase(&agent.id, completion, Some(&context.invocation), None)
            .map_err(tool_error)?
        {
            Ok(fields) => Ok(ToolOutcome::ok(COMPLETED).terminal().with_result(fields)),
            Err(reason) => Ok(rejected(reason)),
        }
    }
}
