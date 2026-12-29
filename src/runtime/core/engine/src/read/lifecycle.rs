//! Conversation status, controls and phase events.
use super::*;

/// A lifecycle or scheduling fact.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Status {
    /// The conversation continues by itself at `at`, covering input
    /// through `position`.
    Retry {
        #[serde(serialize_with = "millis")]
        at: SystemTime,
        attempt: u64,
        position: u64,
        failure: Option<Failure>,
    },
    /// Only new input resumes the conversation: input past `position`,
    /// when the status names one.
    Blocked {
        position: Option<u64>,
        failure: Option<Failure>,
        /// Why a workflow run blocked.
        reason: Option<String>,
        /// The notice that told the model and the operator.
        notice: Option<String>,
    },
    /// A blocked workflow run went on.
    Running,
    /// An agent asked the operator and waits for the answer.
    NeedsInput {
        question: String,
        reason: String,
    },
    /// An ended agent was bound again for a new term.
    Reopened {
        term: u64,
    },
    /// An agent's term or a workflow run ended.
    Ended {
        term: u64,
        outcome: Lifecycle,
        result: Value,
    },
    Other {
        name: String,
        body: Value,
    },
}

impl Status {
    pub(super) fn read(id: &str, body: &Value) -> Self {
        let field = |key: &str| body.get(key);
        let count = |key: &str| field(key).and_then(Value::as_u64);
        let failure = field("failure").and_then(Failure::read);
        let state = field("state").and_then(Value::as_str).unwrap_or_default();
        let other = || Self::Other {
            name: state.to_owned(),
            body: body.clone(),
        };
        // A terminal state ends the conversation whatever its id says; only
        // an agent's later terms number their ends.
        if let Some(outcome) = Lifecycle::ended(state) {
            return Self::Ended {
                term: end_term(id).unwrap_or(1),
                outcome,
                result: field("result").cloned().unwrap_or(Value::Null),
            };
        }
        if end_term(id).is_some() {
            return other();
        }
        match state {
            "retry" => match (count("at"), count("position")) {
                (Some(at), Some(position)) => Self::Retry {
                    at: time(at),
                    attempt: count("attempt").unwrap_or(1),
                    position,
                    failure,
                },
                _ => other(),
            },
            "blocked" => Self::Blocked {
                position: count("position"),
                failure,
                reason: string(field("reason")),
                notice: string(field("notice")),
            },
            "running" => Self::Running,
            "needs_input" => Self::NeedsInput {
                question: string(field("question")).unwrap_or_default(),
                reason: string(field("reason")).unwrap_or_default(),
            },
            "reopened" => Self::Reopened {
                term: count("term").unwrap_or(1),
            },
            _ => other(),
        }
    }
}

impl Status {
    /// The input position the status covers, when it names one: input past
    /// it lifts a retry or a block.
    pub fn position(&self) -> Option<u64> {
        match self {
            Self::Retry { position, .. } => Some(*position),
            Self::Blocked { position, .. } => *position,
            _ => None,
        }
    }

    /// The failure that holds the conversation off, when one does.
    pub fn failure(&self) -> Option<&Failure> {
        match self {
            Self::Retry { failure, .. } | Self::Blocked { failure, .. } => failure.as_ref(),
            _ => None,
        }
    }
}

/// The term of an agent's terminal status, by its id.
fn end_term(id: &str) -> Option<u64> {
    let rest = id.strip_prefix(ids::END)?;
    if rest.is_empty() {
        return Some(1);
    }
    rest.strip_prefix(':')?.parse().ok()
}

/// A request to a conversation and its running turn.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ControlRequest {
    /// The request's id.
    pub request: String,
    pub action: ControlAction,
    /// The steering epoch it records.
    pub epoch: Option<u64>,
    pub detail: Value,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ControlAction {
    /// End the running work at its next boundary.
    Stop,
    /// End the conversation for good.
    Cancel,
    /// A new steering epoch for a workflow run.
    Steer,
    /// Start a workflow run.
    Start,
    Other(String),
}

impl ControlAction {
    pub(super) fn from_name(name: &str) -> Self {
        match name {
            "stop" => Self::Stop,
            "cancel" => Self::Cancel,
            "steer" => Self::Steer,
            "start" => Self::Start,
            other => Self::Other(other.to_owned()),
        }
    }

    pub fn as_str(&self) -> &str {
        match self {
            Self::Stop => "stop",
            Self::Cancel => "cancel",
            Self::Steer => "steer",
            Self::Start => "start",
            Self::Other(name) => name,
        }
    }
}

impl ControlRequest {
    pub(super) fn read(entry: &Entry) -> Self {
        let body = &entry.body;
        let action = entry
            .metadata
            .get("action")
            .map(String::as_str)
            .or_else(|| body.get("action").and_then(Value::as_str))
            .unwrap_or_default();
        Self {
            request: entry
                .id
                .strip_prefix("control:")
                .unwrap_or(&entry.id)
                .to_owned(),
            action: ControlAction::from_name(action),
            epoch: body.get("epoch").and_then(Value::as_u64),
            detail: body.get("detail").cloned().unwrap_or(Value::Null),
        }
    }
}

/// A workflow phase attempt entered, invoked or completed.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct PhaseEvent {
    pub phase: String,
    pub attempt: u64,
    /// The attempt's id, which its completion names.
    pub attempt_id: Option<String>,
    pub step: PhaseStep,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum PhaseStep {
    Entered {
        /// `agent` or `deterministic`.
        kind: String,
        /// The handle the run awaits its agent under.
        handle: Option<String>,
        agent: Option<String>,
        /// The agents that help it.
        participants: Vec<String>,
        inputs: Value,
        source: Option<String>,
    },
    Invoked,
    /// One of the attempt's agents asked the operator a question and waits
    /// for the answer.
    Asked {
        agent: String,
        /// Whether it is the phase's root agent.
        executor: bool,
        question: String,
        reason: Option<String>,
    },
    Completed {
        route: String,
        output: Value,
        completion: Value,
        report: Value,
        executor: Option<String>,
        epoch: u64,
    },
    Other {
        name: String,
    },
}

impl PhaseEvent {
    pub(super) fn read(body: &Value) -> Option<Self> {
        let field = |key: &str| body.get(key);
        let step = match field("event")?.as_str()? {
            "entered" => PhaseStep::Entered {
                kind: string(field("kind")).unwrap_or_default(),
                handle: string(field("handle")),
                agent: string(field("agent")),
                participants: field("participants")
                    .and_then(Value::as_array)
                    .map(|all| all.iter().filter_map(|id| string(Some(id))).collect())
                    .unwrap_or_default(),
                inputs: field("inputs").cloned().unwrap_or(Value::Null),
                source: string(field("source")),
            },
            "invoked" => PhaseStep::Invoked,
            "asked" => PhaseStep::Asked {
                agent: string(field("agent")).unwrap_or_default(),
                executor: field("executor")
                    .and_then(Value::as_bool)
                    .unwrap_or_default(),
                question: string(field("question")).unwrap_or_default(),
                reason: string(field("reason")),
            },
            "completed" => PhaseStep::Completed {
                route: string(field("route")).unwrap_or_default(),
                output: field("output").cloned().unwrap_or(Value::Null),
                completion: field("completion").cloned().unwrap_or(Value::Null),
                report: field("report").cloned().unwrap_or(Value::Null),
                executor: string(field("executor")),
                epoch: field("epoch").and_then(Value::as_u64).unwrap_or_default(),
            },
            other => PhaseStep::Other {
                name: other.to_owned(),
            },
        };
        Some(Self {
            phase: string(field("phase"))?,
            attempt: field("attempt")?.as_u64()?,
            attempt_id: string(field("attempt_id")),
            step,
        })
    }
}

/// A workflow run's outcome.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Finished {
    pub outcome: Lifecycle,
    /// The rest of the outcome record.
    pub detail: Map<String, Value>,
}

impl Finished {
    /// The `finished` entry's whole body, the outcome included.
    pub fn record(&self) -> Value {
        let mut record = self.detail.clone();
        record.insert("outcome".into(), self.outcome.as_str().into());
        Value::Object(record)
    }

    pub(super) fn read(body: &Value) -> Option<Self> {
        let mut detail = body.as_object()?.clone();
        let outcome = detail.remove("outcome")?;
        Some(Self {
            outcome: Lifecycle::from_name(outcome.as_str()?)?,
            detail,
        })
    }
}
