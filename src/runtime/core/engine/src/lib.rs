//! Conversations on the append-only log, and the turns and workers that run
//! them.
//!
//! A conversation is a log. Its messages, tool calls, model requests and
//! scheduling facts are entries, and its state is read back from them: input
//! the newest model request did not cover is pending, a claimed call that no
//! result answers is outstanding, and so on. A turn runs under the
//! conversation's hold, so one worker at a time advances it, and each write
//! names the position it expects, so nothing interleaves. Fixed entry ids make
//! every write safe to repeat. The host supplies the model, the tools and
//! every prompt, name and description; the engine holds mechanisms only.
//!
//! Sub-agents are child conversations a call spawns, and workflow runs are
//! child conversations used as ledgers whose turn is a graph driver instead
//! of a model.

use std::{
    error::Error as StdError,
    fmt,
    sync::Arc,
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use syzygy_runtime_contracts::session::MessageError;
use syzygy_runtime_storage::{FileStore, Log, LogError, Metadata};

mod admission;
mod agents;
mod branching;
mod compaction;
pub mod configuration;
mod context;
mod conversations;
mod entries;
mod files;
mod host;
mod jobs;
mod model;
mod projection;
pub mod read;
mod schedules;
mod state;
mod tools;
mod turn;
mod worker;
mod workflows;

pub use admission::PhaseTarget;
pub use agents::{
    AgentMessage, AskTool, Binding, CompleteTool, CompletionMode, DelegateModel, DelegateTool,
    Delegation, InputKind, Lifecycle, MessageTool, Participant, Spawn, SpawnTool, Spawned,
    TreeEntry,
};
pub use branching::{Capabilities, Checkpoint, DurableCheckpoint, Parent};
pub use compaction::{
    Compaction, CompactionCheckpoint, ContextPolicy, EvidenceRanker, estimate_bytes,
    estimate_tokens, retiring_prefix, select_evidence,
};
pub use configuration::Agent;
pub use context::{canonical_json, render};
pub use conversations::{
    Action, Chat, Control, DELETIONS, Deleted, Delivered, Delivery, NewConversation, Window,
};
pub use entries::{StoredEffect, StoredMessage, ids, kinds, sources};
pub use files::FILE_KEY;
pub use host::{Denial, Host, HostError, Interruption, Model, ReplyFilter};
pub use jobs::{Job, JobEnd, JobStart, JobState, Tracked};
pub use schedules::{Schedule, SchedulePolicy};
pub use state::Activity;
pub use syzygy_tool_dispatch::{Certainty, Operation};
pub use tools::{
    Append, Pending, Tool, ToolContext, ToolError, ToolFailure, ToolOutcome, ToolSet, ToolSpec,
    freeform_schema,
};
pub use turn::{Ended, TurnOutcome, Turned};
pub use worker::{Ran, Worker, WorkerOptions};
pub use workflows::{
    Accepted, ActivePhase, AgentPhase, AgentRefView, Attempt, Definition, Extension, FeedEndpoint,
    FeedRule, FeedUpdate, Frontier, Launch, LaunchTool, Launched, MessageLink, Milestone, Outcome,
    Phase, PhaseCompleteTool, PhaseCompletion, PhaseDisplay, PhaseInput, PhaseKind, PhaseState,
    ProjectedActivity, Question, RunState, RunView, Seed, Steering, Subscription, WorkflowGraph,
    WorkflowStructure,
};

/// Conversations in one workspace of a log, run with one host's model and
/// tools. Cloning is cheap; clones share everything.
#[derive(Clone)]
pub struct Engine(Arc<Inner>);

#[derive(Clone)]
struct Inner {
    views: Arc<projection::Projections>,
    log: Arc<dyn Log>,
    workspace: String,
    host: Arc<dyn Host>,
    settings: Settings,
    files: Option<Arc<dyn FileStore>>,
}

impl Engine {
    pub fn new(
        log: Arc<dyn Log>,
        workspace: impl Into<String>,
        host: Arc<dyn Host>,
        settings: Settings,
    ) -> Result<Self, Error> {
        let workspace = workspace.into();
        if workspace.trim().is_empty() {
            return Err(Error::Invalid("a workspace is nonblank".into()));
        }
        if settings.max_iterations == 0 {
            return Err(Error::Invalid(
                "a turn needs at least one model request".into(),
            ));
        }
        if settings.max_depth == 0 || settings.max_children == 0 {
            return Err(Error::Invalid(
                "max_depth and max_children must be at least one".into(),
            ));
        }
        Ok(Self(Arc::new(Inner {
            views: Default::default(),
            log,
            workspace,
            host,
            settings,
            files: None,
        })))
    }

    pub fn log(&self) -> &Arc<dyn Log> {
        &self.0.log
    }

    pub fn workspace(&self) -> &str {
        &self.0.workspace
    }

    pub fn settings(&self) -> &Settings {
        &self.0.settings
    }

    pub(crate) fn host(&self) -> &dyn Host {
        self.0.host.as_ref()
    }

    /// The clock's time in milliseconds since the Unix epoch.
    pub(crate) fn now(&self) -> u64 {
        millis(self.0.settings.clock.now())
    }

    /// The clock's time `delay` from now, in milliseconds.
    pub(crate) fn later(&self, delay: Duration) -> u64 {
        let delay = u64::try_from(delay.as_millis()).unwrap_or(u64::MAX);
        self.now().saturating_add(delay)
    }
}

/// Limits and timing. Every default matches FCA's.
#[derive(Clone)]
pub struct Settings {
    /// Model requests one turn may make before it yields to other work.
    pub max_iterations: usize,
    /// How often a streaming request looks for steering input, stops and a
    /// lost hold.
    pub poll: Duration,
    /// How often streamed output becomes durable while it arrives. Output
    /// also becomes durable at once when the first fragment arrives and
    /// whenever 4,096 characters wait.
    pub flush: Duration,
    /// The delay before a first automatic continuation; each further
    /// attempt doubles it.
    pub continuation: Duration,
    /// The longest continuation delay.
    pub continuation_cap: Duration,
    pub clock: Arc<dyn Clock>,
    /// How many agent and workflow conversations may stand above a spawned
    /// one: a chat's own children have none.
    pub max_depth: usize,
    /// How many pending or running agents and workflow runs one conversation
    /// may have at once.
    pub max_children: usize,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            max_iterations: 64,
            poll: Duration::from_millis(250),
            flush: Duration::from_millis(100),
            continuation: Duration::from_secs(30),
            continuation_cap: Duration::from_secs(300),
            clock: Arc::new(SystemClock),
            max_depth: 6,
            max_children: 8,
        }
    }
}

/// Wall-clock time for durable retry times, and the waits between retries.
pub trait Clock: Send + Sync {
    fn now(&self) -> SystemTime;
    fn sleep(&self, duration: Duration);
}

pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> SystemTime {
        SystemTime::now()
    }

    fn sleep(&self, duration: Duration) {
        thread::sleep(duration);
    }
}

pub(crate) fn millis(time: SystemTime) -> u64 {
    let elapsed = time.duration_since(UNIX_EPOCH).unwrap_or_default();
    u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
}

pub(crate) fn time(millis: u64) -> SystemTime {
    UNIX_EPOCH
        .checked_add(Duration::from_millis(millis))
        .unwrap_or(UNIX_EPOCH)
}

/// What a conversation is, recorded in its first entry's metadata `kind`.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Kind {
    /// A root conversation an operator drives.
    Chat,
    /// A sub-agent: a child of the conversation that spawned it.
    Agent,
    /// A workflow run: a child ledger of the conversation that launched it.
    Workflow,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Chat => "chat",
            Self::Agent => "agent",
            Self::Workflow => "workflow",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "chat" => Some(Self::Chat),
            "agent" => Some(Self::Agent),
            "workflow" => Some(Self::Workflow),
            _ => None,
        }
    }
}

/// A conversation as its first entries describe it.
#[derive(Clone, Debug, PartialEq)]
pub struct Conversation {
    pub workspace: String,
    pub id: String,
    pub kind: Kind,
    pub parent: Option<String>,
    /// The first entry's metadata, `kind` included.
    pub metadata: Metadata,
    /// An agent's newest `spec` or a workflow's `launch`.
    pub spec: Option<serde_json::Value>,
    /// How many times an agent was bound: one, plus one for each revisit of
    /// a workflow phase that bound it again. One for other conversations.
    pub term: u64,
}

#[derive(Debug)]
pub enum Error {
    /// No such conversation or entry.
    NotFound(String),
    /// The request breaks a rule.
    Invalid(String),
    /// The operator cannot deliver to this agent in its current term.
    InputRejected(String),
    /// An attempt-scoped message no longer targets the live phase or intent.
    PhaseExpired(String),
    /// An id was reused for different content, or the log moved on.
    Conflict(String),
    /// A host port failed.
    Host(String),
    /// The turn's hold ended, so another worker may run the conversation.
    Lost,
    /// The log failed, or could not tell whether a write landed.
    Store(LogError),
}

impl Error {
    pub(crate) fn host(error: HostError) -> Self {
        Self::Host(error.to_string())
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound(what) => write!(f, "not found: {what}"),
            Self::InputRejected(message)
            | Self::PhaseExpired(message)
            | Self::Invalid(message)
            | Self::Conflict(message) => f.write_str(message),
            Self::Host(message) => write!(f, "host failed: {message}"),
            Self::Lost => f.write_str("the turn lost its hold on the conversation"),
            Self::Store(error) => error.fmt(f),
        }
    }
}

impl StdError for Error {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        match self {
            Self::Store(error) => Some(error),
            _ => None,
        }
    }
}

impl From<LogError> for Error {
    fn from(error: LogError) -> Self {
        match error {
            LogError::Reused => {
                Self::Conflict("an entry id was reused for different content".into())
            }
            LogError::Lost => Self::Lost,
            LogError::Missing(id) => Self::NotFound(format!("conversation {id:?}")),
            LogError::Stale => Self::Conflict("the conversation changed since it was read".into()),
            LogError::Invalid(message) => Self::Invalid(message),
            error @ LogError::Store(_) => Self::Store(error),
        }
    }
}

impl From<MessageError> for Error {
    fn from(error: MessageError) -> Self {
        Self::Invalid(error.to_string())
    }
}
