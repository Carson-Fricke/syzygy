//! What a host declares: workflow definitions, their phases, routes and
//! extension, and the launches it asks for.

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    sync::Arc,
};

use indexmap::IndexMap;
use serde_json::{Value, json};
use syzygy_workflow_graph::{Destination, Node, Outcome, Topology, validate_topology};

use crate::{Delivery, Error, Spawn, configuration::AgentPhase};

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
    /// [`PhaseCompleteTool`](super::PhaseCompleteTool).
    Agent(AgentPhase),
    /// The extension's `execute` runs it. An invocation a crash cut off
    /// blocks the run unless the phase is replay-safe.
    Deterministic { replay_safe: bool },
    /// Reaching it finishes the run with this outcome.
    Terminal(Outcome),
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
    pub(super) fn ends(&self) -> bool {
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
    /// Optional presentation and explicit activity edges. Captured at launch.
    pub display: BTreeMap<String, super::PhaseDisplay>,
    pub feeds: Vec<super::FeedRule>,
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
            display: BTreeMap::new(),
            feeds: vec![],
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

    pub(super) fn topology(&self) -> Result<Topology, Error> {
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
        super::feeds::validate(self)?;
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
    /// Pure named projections choose what the subscriber may see.
    fn project_activity(
        &self,
        projection: &str,
        _message: &crate::StoredMessage,
    ) -> Result<Option<super::ProjectedActivity>, String> {
        Err(format!("unknown activity projection {projection:?}"))
    }
    /// Check and normalize a launch: its input, and its entry among the
    /// definition's entries.
    fn validate_launch(&self, launch: &mut Launch) -> Result<(), String> {
        let _ = launch;
        Ok(())
    }

    /// Capture caller-specific evidence before admission. Only the committed
    /// launch data is used on recovery. Keep this hook free of mutations
    /// outside the launch, since a proposed admission can lose a race.
    fn capture_launch(
        &self,
        _engine: &crate::Engine,
        _caller: &crate::Conversation,
        _data: &mut Value,
    ) -> Result<(), String> {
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
    /// Opaque launch data, separate from the inputs sent to phase agents.
    pub launch_data: Value,
    /// Each input port's value: the output of the completion that delivered
    /// it, or the launch input at the entry.
    pub inputs: BTreeMap<String, Value>,
    /// The phase whose completion led here.
    pub source: Option<String>,
    /// The accepted completions that led here, oldest first.
    pub history: Vec<Accepted>,
    /// Last operator response to a question from this executor on this attempt.
    /// Unsolicited steering and answers to other agents do not qualify.
    pub operator_answer: Option<String>,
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

/// Check a completion as its phase demands: the extension's validation, the
/// required fields, and a declared route.
pub(super) fn check(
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
