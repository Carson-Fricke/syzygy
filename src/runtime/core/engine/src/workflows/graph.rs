//! Public, read-only projections of one workflow journal. All routing and
//! join decisions come from syzygy_workflow_graph::replay.
use super::{Attempt, Definition, FeedRule, FeedUpdate, Ledger, PhaseKind, RunView, Subscription};
use crate::{
    Engine, Error,
    read::{Fact, PhaseStep},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use syzygy_runtime_storage::{Entry, NewEntry, Query};
use syzygy_workflow_graph::{Graph, Topology};

#[derive(Default, Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct PhaseDisplay {
    pub label: String,
    pub description: String,
    pub routes: BTreeMap<String, String>,
    pub ports: BTreeMap<String, String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkflowStructure {
    pub title: String,
    pub topology: Topology,
    pub display: BTreeMap<String, PhaseDisplay>,
    pub actors: BTreeMap<String, String>,
    pub feeds: Vec<FeedRule>,
}
impl WorkflowStructure {
    pub(super) fn capture(def: &Definition) -> Result<Self, Error> {
        Ok(Self {
            title: def.title.clone(),
            topology: def.topology()?,
            display: def.display.clone(),
            feeds: def.feeds.clone(),
            actors: def
                .phases
                .iter()
                .filter_map(|p| match &p.kind {
                    PhaseKind::Agent(a) => Some((p.name.clone(), a.agent.spec().name.clone())),
                    _ => None,
                })
                .collect(),
        })
    }
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentRefView {
    pub id: String,
    pub role: String,
    pub owner: Option<String>,
    pub phase: String,
    pub attempt_id: String,
    pub term: u64,
}
#[derive(Clone, Debug)]
pub struct Question {
    pub agent: String,
    pub attempt_id: String,
    pub question: String,
    pub reason: Option<String>,
    pub position: u64,
    pub answer: Option<String>,
    pub closed: bool,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MessageLink {
    pub from: String,
    pub to: String,
    pub attempt_id: String,
    pub message: String,
}
#[derive(Clone, Debug)]
pub struct Milestone {
    pub position: u64,
    pub label: String,
}

/// A missing structure is possible only for older runs whose exact definition
/// can no longer be loaded. Observed attempts remain inspectable.
#[derive(Debug)]
pub struct WorkflowGraph {
    pub run: RunView,
    pub entry: String,
    pub structure: Option<WorkflowStructure>,
    pub execution: Option<Graph>,
    pub attempts: Vec<Attempt>,
    pub agents: Vec<AgentRefView>,
    pub questions: Vec<Question>,
    pub subscriptions: Vec<Subscription>,
    pub messages: Vec<MessageLink>,
    pub history: Vec<Milestone>,
    pub blocked: Option<String>,
}
const ACTIVITY: &str = "workflow.activity";
#[derive(Serialize, Deserialize)]
pub(crate) enum Record {
    Message(MessageLink),
    Answer {
        agent: String,
        attempt_id: String,
        text: String,
    },
    Progress {
        subscription: String,
        through: u64,
        updates: Vec<FeedUpdate>,
        closed: bool,
    },
    Member(AgentRefView),
}
impl Record {
    pub(crate) fn entry(self, id: &str) -> NewEntry {
        NewEntry::new(format!("activity:{id}"), ACTIVITY, serde_json::json!(self))
    }
}
#[derive(Clone, Default)]
pub(super) struct History {
    pub agents: Vec<AgentRefView>,
    pub subscriptions: Vec<Subscription>,
    pub(super) questions: Vec<Question>,
    messages: Vec<MessageLink>,
    events: Vec<Milestone>,
}
impl History {
    pub fn record(&mut self, row: &Entry, fact: Option<&Fact>) -> Result<(), Error> {
        let position = row.position;
        let invalid = |e: serde_json::Error| Error::Invalid(e.to_string());
        let label = if row.kind == ACTIVITY {
            match serde_json::from_value(row.body.clone()).map_err(invalid)? {
                Record::Member(m) => {
                    let label = format!("{} joined", m.role);
                    self.agents.push(m);
                    label
                }
                Record::Message(m) => {
                    self.messages.push(m);
                    "Agent message".into()
                }
                Record::Answer {
                    agent,
                    attempt_id,
                    text,
                } => {
                    if let Some(q) = self
                        .questions
                        .iter_mut()
                        .rev()
                        .find(|q| q.agent == agent && q.attempt_id == attempt_id && !q.closed)
                    {
                        q.answer = Some(text);
                        q.closed = true;
                    } else {
                        return Ok(());
                    }
                    "Question answered".into()
                }
                Record::Progress {
                    subscription,
                    through,
                    updates,
                    closed,
                } => {
                    let Some(s) = self.subscriptions.iter_mut().find(|s| s.id == subscription)
                    else {
                        return Err(Error::Invalid("unknown feed subscription".into()));
                    };
                    s.cursor = through;
                    s.closed = closed;
                    let n = updates.len();
                    s.updates.extend(updates);
                    if closed {
                        "Feed closed".into()
                    } else if n == 0 {
                        return Ok(());
                    } else {
                        format!("{} · {n} delivered", s.projection)
                    }
                }
            }
        } else {
            match fact {
                Some(Fact::Launched(_)) => "Launched".into(),
                Some(Fact::Phase(p)) => {
                    let id = p.attempt_id.clone().unwrap_or_default();
                    let what = match &p.step {
                        PhaseStep::Entered {
                            agent,
                            participants,
                            ..
                        } => {
                            if let Some(m) = row.body.get("members") {
                                self.agents.extend(
                                    serde_json::from_value::<Vec<AgentRefView>>(m.clone())
                                        .map_err(invalid)?,
                                );
                            } else if let Some(root) = agent {
                                for who in std::iter::once(root).chain(participants) {
                                    self.agents.push(AgentRefView {
                                        id: who.clone(),
                                        role: who.clone(),
                                        owner: (who != root).then(|| root.clone()),
                                        phase: p.phase.clone(),
                                        attempt_id: id.clone(),
                                        term: 1,
                                    });
                                }
                            }
                            if let Some(s) = row.body.get("subscriptions") {
                                self.subscriptions.extend(
                                    serde_json::from_value::<Vec<Subscription>>(s.clone())
                                        .map_err(invalid)?,
                                );
                            }
                            "Entered"
                        }
                        PhaseStep::Completed { route, .. } => {
                            for q in &mut self.questions {
                                if q.attempt_id == id {
                                    q.closed = true
                                }
                            }
                            for s in &mut self.subscriptions {
                                if s.reader.attempt_id == id {
                                    s.closed = true
                                }
                            }
                            route
                        }
                        PhaseStep::Asked {
                            agent,
                            question,
                            reason,
                            ..
                        } => {
                            self.questions.push(Question {
                                agent: agent.clone(),
                                attempt_id: id,
                                question: question.clone(),
                                reason: reason.clone(),
                                answer: None,
                                closed: false,
                                position,
                            });
                            "Needs input"
                        }
                        _ => return Ok(()),
                    };
                    format!("{} #{} · {what}", p.phase, p.attempt)
                }
                Some(Fact::Control(c)) => format!(
                    "{:?}{}",
                    c.action,
                    c.detail
                        .get("text")
                        .and_then(Value::as_str)
                        .map(|s| format!(" · {s}"))
                        .unwrap_or_default()
                ),
                Some(Fact::Finished(f)) => f.outcome.as_str().into(),
                Some(Fact::Status(crate::read::Status::Blocked { reason, .. })) => {
                    reason.clone().unwrap_or_else(|| "Blocked".into())
                }
                _ => return Ok(()),
            }
        };
        self.events.push(Milestone { position, label });
        Ok(())
    }
}

impl Ledger {
    pub(super) fn structure(&self, engine: &Engine) -> Result<Option<WorkflowStructure>, Error> {
        if let Some(s) = self.launch.as_ref().and_then(|l| l.structure.as_ref()) {
            return Ok(Some(s.clone()));
        }
        // Pre-snapshot run. Never substitute another version's graph.
        let Some(l) = &self.launch else {
            return Ok(None);
        };
        engine
            .host()
            .workflow(&l.definition)
            .map_err(Error::host)?
            .filter(|d| d.version == l.version)
            .map(|d| WorkflowStructure::capture(&d))
            .transpose()
    }
}

impl Engine {
    /// Read at an inclusive workflow ledger position, or follow the live head.
    /// Historical inspection never runs an extension or reads live child state.
    pub fn workflow_graph(&self, id: &str, at: Option<u64>) -> Result<WorkflowGraph, Error> {
        let live = Ledger::load(self, id)?;
        let prefix;
        let l = if let Some(pos) = at {
            if pos > live.newest {
                return Err(Error::Invalid("history position past run".into()));
            }
            let mut l = Ledger {
                id: id.into(),
                ..Default::default()
            };
            for row in self
                .log()
                .read(&Query::conversation(self.workspace(), id).before(pos.saturating_add(1)))?
            {
                l.apply(&row)?;
            }
            prefix = l;
            &prefix
        } else {
            live.as_ref()
        };
        let structure = l.structure(self)?;
        let execution = structure
            .as_ref()
            .map(|s| l.graph(&s.topology))
            .transpose()
            .map_err(Error::Invalid)?;
        let run = self.summarize(l, execution.as_ref(), structure.as_ref(), at.is_none())?;
        let mut history = l.view.clone();
        if l.closed() {
            for q in &mut history.questions {
                q.closed = true
            }
            for s in &mut history.subscriptions {
                s.closed = true
            }
        }
        Ok(WorkflowGraph {
            run,
            entry: l.launch.as_ref().unwrap().entry.clone(),
            structure,
            execution,
            attempts: l.entered.clone(),
            agents: history.agents,
            questions: history.questions,
            subscriptions: history.subscriptions,
            messages: history.messages,
            history: history.events,
            blocked: l.blocked.clone(),
        })
    }
}

/// Status of the phase at the displayed cursor, independent of layout order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PhaseState {
    Pending,
    Ready,
    Running,
    Waiting { received: usize, required: usize },
    NeedsInput,
    Complete,
    Failed,
    Cancelled,
    Skipped,
    Blocked,
    Stopped,
}
impl WorkflowGraph {
    pub fn attempt(&self, phase: &str, number: Option<u64>) -> Option<&Attempt> {
        self.attempts
            .iter()
            .rev()
            .find(|a| a.phase == phase && number.is_none_or(|n| a.attempt == n))
    }
    pub fn phase_names(&self) -> Vec<&str> {
        if let Some(s) = &self.structure {
            return s.topology.keys().map(String::as_str).collect();
        }
        let mut names = vec![];
        for name in self
            .attempts
            .iter()
            .map(|a| a.phase.as_str())
            .chain(self.run.active.iter().map(|a| a.phase.as_str()))
        {
            if !names.contains(&name) {
                names.push(name)
            }
        }
        names
    }
    pub fn state(&self, phase: &str) -> PhaseState {
        use super::RunState;
        let latest = self.attempt(phase, None);
        let position = self.execution.as_ref().and_then(|g| g.positions.get(phase));
        let reached = position.is_some() || latest.is_some_and(|a| a.completed.is_none());
        if self
            .run
            .outcome
            .as_ref()
            .and_then(|o| o.get("phase"))
            .and_then(Value::as_str)
            == Some(phase)
        {
            return if self.run.state == RunState::Failed {
                PhaseState::Failed
            } else {
                PhaseState::Complete
            };
        }
        if reached {
            match self.run.state {
                RunState::Failed => return PhaseState::Failed,
                RunState::Cancelled => return PhaseState::Cancelled,
                RunState::Blocked => return PhaseState::Blocked,
                RunState::Stopped => return PhaseState::Stopped,
                _ => {}
            }
            if let Some(a) = latest.filter(|a| a.completed.is_none()) {
                return if self
                    .questions
                    .iter()
                    .any(|q| !q.closed && q.attempt_id == a.attempt_id)
                {
                    PhaseState::NeedsInput
                } else {
                    PhaseState::Running
                };
            }
            return PhaseState::Ready;
        }
        if let Some(p) = self.execution.as_ref().and_then(|g| g.pending.get(phase)) {
            return PhaseState::Waiting {
                received: p.arrived.len(),
                required: p.required.len(),
            };
        }
        if latest.is_some() {
            PhaseState::Complete
        } else if matches!(
            self.run.state,
            RunState::Completed | RunState::Failed | RunState::Cancelled
        ) {
            PhaseState::Skipped
        } else {
            PhaseState::Pending
        }
    }
}
