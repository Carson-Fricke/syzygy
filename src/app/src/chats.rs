//! Chats as engine conversations: the app's host for the engine, and the loop
//! that runs a chat's turns while this process has it open.
//!
//! Every chat is a conversation in one workspace of the log, with its configuration
//! and environment recorded as events. A chat runs only while a terminal or window
//! drives it: `Chats::drive` registers what its turns need (the bound
//! provider, already opened and checked, the workspace tools with their
//! approvals, and who hears about streamed output and new entries), then runs
//! turns until nothing is left to do now. The engine's hold keeps one turn of
//! a chat running at a time, across processes.

use std::{
    collections::HashMap,
    error::Error as StdError,
    path::PathBuf,
    sync::{Arc, Mutex, OnceLock, PoisonError, mpsc},
    thread,
    time::{Duration, Instant, SystemTime},
};

use runtime::engine::configuration::{
    Authority, Configuration, Registries, Reprocess, Resolution, Resources,
};
use runtime::{
    contracts::{
        OutputDelta,
        model::Transport,
        session::{MessageContent, SessionMessage, ToolRequest},
    },
    engine::{
        Activity, Conversation, Ended, Engine, Error, Host, HostError, Settings, Turned, Window,
        read::{Event, Fact, Failure, Notice, NoticeKind, Status, failures},
    },
    storage::{Appended, Entry, FileStore, Hold, Log, LogError, Query, Watch, Write},
};
use serde_json::Value;
use syzygy_app_definitions::Operator;
use syzygy_harness::profiles::Local;
use syzygy_local_tools::{Approval, Approve, process::LocalShell};

use crate::{Session, catalog::Home, providers};

/// What a chat's requests can use: its model, tools, skills and delegates.
fn registry(
    home: &Home,
    session: &Session,
    approve: Arc<dyn Approve>,
    recorded: Option<&Resolution>,
) -> Result<Registries, Error> {
    scoped_registry(home, session, approve, recorded, None)
}
fn scoped_registry(
    home: &Home,
    session: &Session,
    approve: Arc<dyn Approve>,
    recorded: Option<&Resolution>,
    run: Option<&Run>,
) -> Result<Registries, Error> {
    let Session {
        config,
        facts,
        account,
    } = session;
    let mut registry = Registries::default();
    providers::add(&mut registry, account, config.model(), recorded)?;
    let browser = home.browser;
    syzygy_local_tools::web::register(
        &mut registry,
        facts,
        syzygy_local_tools::approve::gate(facts.permissions, approve.clone()),
        browser,
    );
    Local {
        tasks: tasks(),
        shell: Arc::new(processes().scoped(run.map(|run| run.cancel.clone()))),
        approve,
    }
    .register_with_sessions(
        &mut registry,
        facts,
        Some(home.accounts.directory().join("mcp.json")),
        run.map(|run| run.mcp.clone()).unwrap_or_default(),
    )?;
    home.supply(&mut registry, config, account, facts.permissions)
        .map_err(|error| Error::Invalid(error.to_string()))?;
    Ok(registry)
}

/// Settings are checked without running a tool, so nothing asks.
fn unasked() -> Arc<dyn Approve> {
    Arc::new(|_: Approval<'_>| Ok(false))
}

/// The log workspace that holds the app's chats.
pub(crate) const WORKSPACE: &str = "syzygy";

/// Model requests one run makes before it pauses for the operator.
const STEP_LIMIT: usize = 32;

/// What a paused run tells the operator.
pub(crate) const PAUSED: &str = "model step limit reached; resume to continue the turn";

/// How a run of a chat's turns ended.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Finish {
    /// Nothing is left to do until new input arrives.
    Done,
    /// The run made its limit of model requests; resuming continues it.
    Paused,
    /// A new message is needed after a rejection or a filtered response.
    Blocked(String),
    /// A model request failed in a way automatic retry cannot fix. The chat
    /// tries again later when it is resumed, or at once on a new message.
    Failed(String),
}

pub(crate) fn blocked_message(reason: &str) -> String {
    format!(
        "{}. Send a new message to continue.",
        reason.trim_end_matches('.')
    )
}

/// The processes this app runs past their calls, shared by its chats.
pub(crate) fn processes() -> &'static LocalShell {
    static PROCESSES: OnceLock<LocalShell> = OnceLock::new();
    PROCESSES.get_or_init(LocalShell::default)
}

/// Where detached commands write their output.
fn tasks() -> PathBuf {
    runtime::workspace::plain(&std::env::temp_dir())
        .join("syzygy")
        .join("tasks")
}

struct OpenProvider {
    account: runtime::engine::configuration::Account,
    model: String,
    transport: Arc<dyn Transport>,
}

impl OpenProvider {
    fn new(session: &Session, transport: Arc<dyn Transport>) -> Self {
        Self {
            account: session.account.clone(),
            model: session.config.model().clone(),
            transport,
        }
    }

    fn matches(&self, session: &Session) -> bool {
        self.account == session.account && &self.model == session.config.model()
    }
}

type Prompt = dyn Fn(&str, Approval<'_>) -> std::io::Result<bool> + Send + Sync;

/// What a chat's turns run with while this process drives it.
#[derive(Clone)]
pub(crate) struct Run {
    // Also owned by CLI runs, which keep the signal live until the last clone drops.
    _lifetime: Arc<Mutex<Option<Arc<()>>>>,
    cancel: runtime::contracts::model::Cancellation,
    mcp: syzygy_local_tools::mcp::Sessions,
    provider: Arc<Mutex<OpenProvider>>,
    approve: Arc<Prompt>,
    output: Arc<dyn Fn(OutputDelta) + Send + Sync>,
    observe: Arc<dyn Fn(&Event) + Send + Sync>,
}

impl Run {
    /// A run with the chat's opened `provider` and its harness's tools,
    /// sending streamed output to `output`, asking `approve` before each
    /// edit and command, and showing `observe` every event this process
    /// lands in the chat.
    pub(crate) fn new(
        binding: &Session,
        provider: Arc<dyn Transport>,
        output: impl Fn(OutputDelta) + Send + Sync + 'static,
        approve: impl Fn(&str, Approval<'_>) -> std::io::Result<bool> + Send + Sync + 'static,
        observe: impl Fn(&Event) + Send + Sync + 'static,
    ) -> Result<Self, Error> {
        if provider.connection() != binding.account.fingerprint {
            return Err(Error::Invalid("account mismatch".into()));
        }
        let lifetime = Arc::new(());
        let cancel = runtime::contracts::model::Cancellation::new(&lifetime);
        let check = cancel.clone();
        Ok(Self {
            _lifetime: Arc::new(Mutex::new(Some(lifetime))),
            cancel,
            mcp: Default::default(),
            provider: Arc::new(Mutex::new(OpenProvider::new(binding, provider))),
            approve: Arc::new(move |owner, a| {
                Ok(!check.cancelled() && approve(owner, a)? && !check.cancelled())
            }),
            output: Arc::new(output),
            observe: Arc::new(observe),
        })
    }
}

/// The chats this process is running, by id.
#[derive(Default)]
struct Runs(Mutex<HashMap<String, Arc<Run>>>);

impl Runs {
    #[cfg(any(feature = "desktop", test))]
    fn cancel(&self, chat: &str) {
        if let Some(run) = self.get(chat) {
            run._lifetime
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take();
        }
    }

    fn get(&self, chat: &str) -> Option<Arc<Run>> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(chat)
            .cloned()
    }
}

/// A chat registered as running here until this is dropped.
struct Open<'a> {
    runs: &'a Runs,
    chat: &'a str,
    run: Arc<Run>,
}

impl<'a> Open<'a> {
    fn new(runs: &'a Runs, chat: &'a str, run: Run) -> Self {
        let run = Arc::new(run);
        runs.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(chat.to_owned(), Arc::clone(&run));
        Self { runs, chat, run }
    }
}

impl Drop for Open<'_> {
    fn drop(&mut self) {
        let mut runs = self.runs.0.lock().unwrap_or_else(PoisonError::into_inner);
        if runs
            .get(self.chat)
            .is_some_and(|run| Arc::ptr_eq(run, &self.run))
        {
            runs.remove(self.chat);
        }
    }
}

/// The engine's view of the app: each running chat's model and tools.
struct AppHost {
    runs: Arc<Runs>,
    home: Home,
}

impl AppHost {
    fn run(&self, conversation: &Conversation) -> Result<Arc<Run>, HostError> {
        self.runs
            .get(&conversation.id)
            .ok_or_else(|| format!("chat {} is not open in this process", conversation.id).into())
    }
}

impl Host for AppHost {
    fn resources(
        &self,
        conversation: &Conversation,
        config: Option<&Configuration>,
    ) -> Result<Resources, HostError> {
        let config = config.ok_or("missing configured chat")?;
        let run = self.run(conversation)?;
        let binding = &config.effective.resolved.binding;
        let session = Session::of(config);
        let provider = {
            let mut opened = run.provider.lock().unwrap_or_else(PoisonError::into_inner);
            if !opened.matches(&session) {
                let next = session
                    .open(&self.home.accounts, &conversation.id)
                    .map_err(|error| error.to_string())?;
                *opened = OpenProvider::new(&session, next);
            }
            opened.transport.clone()
        };
        let recorded = Some(&config.effective);
        let owner = conversation.id.clone();
        let approve = run.approve.clone();
        let registry = scoped_registry(
            &self.home,
            &session,
            Arc::new(move |action: Approval<'_>| approve(&owner, action)),
            recorded,
            Some(run.as_ref()),
        )?;
        Ok(Resources {
            actor: "operator".into(),
            registry: Arc::new(registry),
            policy: Arc::new(Operator),
            config: config.config.clone(),
            facts: config.facts.clone(),
            providers: [(
                binding.clone(),
                runtime::engine::Model {
                    profile: config.config.model().clone(),
                    provider,
                    options: runtime::contracts::model::RequestOptions {
                        cancellation: Some(run.cancel.clone()),
                        ..Default::default()
                    },
                },
            )]
            .into(),
        })
    }

    fn render(&self, message: &SessionMessage, _: Option<&ToolRequest>) -> String {
        render(message)
    }

    fn checkpoint_transcript(&self, engine: &Engine, chat: &str, through: u64) -> Option<PathBuf> {
        let path = tasks().join(format!("history-{}.jsonl", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(tasks()).ok()?;
        let mut options = std::fs::OpenOptions::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut out = options.create_new(true).write(true).open(&path).ok()?;
        for event in engine
            .events(
                chat,
                Window {
                    before: Some(through.saturating_add(1)),
                    ..Default::default()
                },
            )
            .ok()?
        {
            record_message(&mut out, &event, false).ok()?;
        }
        Some(path)
    }

    fn output(&self, conversation: &Conversation, _: &str, delta: &OutputDelta) {
        if let Some(run) = self.runs.get(&conversation.id) {
            (run.output)(delta.clone());
        }
    }
}

/// How the agent reads an incoming message: operator input and runtime
/// notices as their text, and a tool result as what the tool reported.
pub(crate) fn render(message: &SessionMessage) -> String {
    let content = message.content();
    if let Some(report) = syzygy_harness::codex::report(content)
        .or_else(|| syzygy_harness::claude_code::delegation::report(content))
    {
        return report;
    }
    if content.correlation().is_some() {
        tool_output(content)
    } else {
        content.text().to_owned()
    }
}

/// Code mode stores the script header and emitted parts separately. Display
/// both without adding a second copy of the parts to model replay.
pub(crate) fn display_result(message: &runtime::engine::StoredMessage) -> String {
    let mut output =
        runtime::contracts::model::ToolOutput::text(tool_output(message.message.content()));
    output.parts.extend(message.parts());
    output.to_text()
}

/// What a tool reported, as the harness's own tools send it: its whole
/// output, or its failure's message, with a warning when the failure may
/// have left effects behind.
fn tool_output(content: &MessageContent) -> String {
    let field = |key: &str| content.result().and_then(|result| result.get(key));
    if field("ok") == Some(&Value::Bool(true)) {
        let text = field("text").and_then(Value::as_str);
        return text.unwrap_or(content.text()).to_owned();
    }
    let failure = field("failure");
    let detail = |key: &str| failure.and_then(|failure| failure.get(key));
    let message = detail("message").and_then(Value::as_str);
    let mut error = message.unwrap_or(content.text()).to_owned();
    if detail("certainty").is_some_and(|certainty| certainty == "unknown_outcome") {
        error.push_str(UNKNOWN_OUTCOME);
    }
    error
}

/// The warning after a failure whose effects are unknown.
pub(crate) const UNKNOWN_OUTCOME: &str =
    "\n(The call may have taken effect before it failed: check before trying it again.)";

/// An automatic retry a runtime notice announces.
pub(crate) struct Retry {
    pub reason: String,
    /// Seconds until it starts.
    pub seconds: f64,
    /// A later continuation rather than an immediate retry.
    pub later: bool,
}

/// What a failure says went wrong.
fn reason(failure: Option<&Failure>) -> &str {
    failure
        .map(|failure| failure.message.as_str())
        .filter(|message| !message.is_empty())
        .unwrap_or("the model request failed")
}

/// The retry `notice` announces, if it is one that runs without the
/// operator.
pub(crate) fn retrying(notice: &Notice) -> Option<Retry> {
    match &notice.kind {
        NoticeKind::Recovery { delay, failure, .. } => Some(Retry {
            reason: reason(failure.as_ref()).to_owned(),
            seconds: delay.as_secs_f64().ceil(),
            later: false,
        }),
        NoticeKind::Continuation {
            at,
            failure: Some(failure),
            ..
        } if failure.recoverable => {
            let left = at.duration_since(SystemTime::now()).unwrap_or_default();
            Some(Retry {
                reason: reason(Some(failure)).to_owned(),
                seconds: left.as_secs_f64().ceil(),
                later: true,
            })
        }
        _ => None,
    }
}

/// The log, showing each running chat the events this process lands in it.
struct Observed {
    log: Arc<dyn Log>,
    runs: Arc<Runs>,
}

impl Observed {
    fn publish(&self, workspace: &str, writes: &[Write<'_>], appended: &[Appended]) {
        let entries = writes.iter().flat_map(|write| {
            write
                .entries
                .iter()
                .map(move |entry| (write.conversation, entry))
        });
        for ((conversation, entry), landed) in entries.zip(appended) {
            if let Some(run) = self.runs.get(conversation) {
                (run.observe)(&Event::read(Entry {
                    workspace: workspace.to_owned(),
                    conversation: conversation.to_owned(),
                    position: landed.position,
                    id: entry.id.clone(),
                    kind: entry.kind.clone(),
                    answers: entry.answers.clone(),
                    metadata: entry.metadata.clone(),
                    body: entry.body.clone(),
                }));
            }
        }
    }
}

impl Log for Observed {
    fn append(&self, workspace: &str, writes: &[Write<'_>]) -> Result<Vec<Appended>, LogError> {
        let appended = self.log.append(workspace, writes)?;
        self.publish(workspace, writes, &appended);
        Ok(appended)
    }

    fn append_held(
        &self,
        workspace: &str,
        writes: &[Write<'_>],
        hold: &mut Hold,
    ) -> Result<Vec<Appended>, LogError> {
        let appended = self.log.append_held(workspace, writes, hold)?;
        self.publish(workspace, writes, &appended);
        Ok(appended)
    }

    fn hold_in(&self, workspace: &str, key: &str) -> Result<Option<Hold>, LogError> {
        self.log.hold_in(workspace, key)
    }

    fn read(&self, query: &Query<'_>) -> Result<Vec<Entry>, LogError> {
        self.log.read(query)
    }
    fn revision(
        &self,
        workspace: &str,
        id: &str,
    ) -> Result<Option<runtime::storage::Revision>, LogError> {
        self.log.revision(workspace, id)
    }

    fn hold(&self, key: &str) -> Result<Option<Hold>, LogError> {
        self.log.hold(key)
    }

    fn watch(&self) -> Result<Box<dyn Watch>, LogError> {
        self.log.watch()
    }

    fn remove(&self, workspace: &str, conversations: &[&str]) -> Result<(), LogError> {
        self.log.remove(workspace, conversations)
    }
}

fn join_agents(
    running: Vec<thread::ScopedJoinHandle<'_, Result<Finish, Error>>>,
) -> Result<Finish, Error> {
    let mut result = Ok(Finish::Done);
    for worker in running {
        let finish = worker
            .join()
            .unwrap_or_else(|_| Err(Error::Invalid("an agent's turn panicked".into())));
        if matches!(result, Ok(Finish::Done)) || finish.is_err() {
            result = finish;
        }
    }
    result
}

// Export only visible conversation content. Provider replay, account settings,
// configuration events and private reasoning stay in the durable store.
fn record_message(out: &mut std::fs::File, event: &Event, child: bool) -> std::io::Result<()> {
    use serde_json::json;
    use std::io::Write;
    let (role, content) = match &event.fact {
        Fact::Input(input) => ("user", json!(render(&input.message))),
        Fact::Reply(reply) => {
            let mut blocks = Vec::new();
            if !reply.text().is_empty() {
                blocks.push(json!({"type":"text","text":reply.text()}));
            }
            for call in &reply.calls {
                let input = serde_json::from_str::<Value>(&call.arguments)
                    .unwrap_or_else(|_| json!(call.arguments));
                blocks.push(json!({"type":"tool_use","id":call.id,"name":call.name,"input":input}));
            }
            ("assistant", Value::Array(blocks))
        }
        Fact::CallResult(r) => (
            "user",
            json!([{"type":"tool_result","tool_use_id":r.call_id,"is_error":!r.ok,"content":render(&r.message.message)}]),
        ),
        _ => return Ok(()),
    };
    writeln!(
        out,
        "{}",
        json!({"type":role,"agentId":event.conversation,"isSidechain":child,"message":{"role":role,"content":content}})
    )
}

#[cfg(feature = "desktop")]
type SidebarRow = (runtime::engine::Chat, PathBuf, String);

/// The app's chats in one log.
pub(crate) struct Chats {
    engine: Engine,
    runs: Arc<Runs>,
    home: Home,
}

impl Chats {
    /// Chats in `log`, with their files in `files`, using the accounts,
    /// agents and skills in `home`.
    pub(crate) fn new(
        log: Arc<dyn Log>,
        files: Arc<dyn FileStore>,
        home: Home,
    ) -> Result<Self, Error> {
        let runs = Arc::new(Runs::default());
        let log = Arc::new(Observed {
            log,
            runs: Arc::clone(&runs),
        });
        let host = Arc::new(AppHost {
            runs: Arc::clone(&runs),
            home: home.clone(),
        });
        let settings = Settings {
            max_iterations: STEP_LIMIT,
            ..Settings::default()
        };
        let engine = Engine::new(log, WORKSPACE, host, settings)?.with_files(files);
        // Commands a stopped or crashed app left running have no one to
        // record how they end.
        LocalShell::sweep(&engine)?;
        engine.start_scheduler();
        Ok(Self { engine, runs, home })
    }

    /// The engine, for steering and stopping a chat that runs elsewhere in
    /// this process.
    #[cfg(any(feature = "desktop", test))]
    pub(crate) fn engine(&self) -> &Engine {
        &self.engine
    }

    pub(crate) fn create(&self, chat: &str, binding: &Session) -> Result<(), Box<dyn StdError>> {
        let registry = registry(&self.home, binding, unasked(), None)?;
        self.engine.create_configured(
            chat,
            &binding.config,
            binding.facts.clone(),
            &Authority {
                actor: "operator",
                policy: &Operator,
                registries: &registry,
            },
        )?;
        Ok(())
    }
    pub(crate) fn inherited(&self, id: &str) -> Result<Vec<Vec<Event>>, Error> {
        self.engine.inherited_events(id)
    }

    #[cfg(any(feature = "desktop", test))]
    pub(crate) fn fork(&self, source: &str, through: u64, id: &str) -> Result<(), Error> {
        let at = self.engine.checkpoint(source, through)?;
        // A delegate's private spec, completion policy and return path cannot
        // become the definition of a new operator chat.
        let root = self.engine.execution_root(source)?;
        let config = self
            .engine
            .configuration_at(&root, if source == root { through } else { u64::MAX })?;
        let binding = Session::of(&config);
        let registries = registry(&self.home, &binding, unasked(), Some(&config.effective))?;
        self.engine.fork_configured(
            &at,
            id,
            &config,
            &Authority {
                actor: "operator",
                policy: &Operator,
                registries: &registries,
            },
        )
    }

    pub fn settings(&self, chat: &str) -> Result<Configuration, Error> {
        self.engine.configuration_at(chat, u64::MAX)
    }
    pub fn change(&self, chat: &str, position: u64, next: &Session) -> Result<(), Error> {
        let registry = registry(&self.home, next, unasked(), None)?;
        self.engine.change_config(
            chat,
            position,
            &next.config,
            &Authority {
                registries: &registry,
                policy: &Operator,
                actor: "operator",
            },
        )
    }
    /// Why the next request would process the chat again under `next`, and
    /// the tokens a conversation can fill then. Nothing is saved.
    pub fn review(&self, chat: &str, next: &Session) -> Result<(Vec<Reprocess>, u32), Error> {
        let registry = registry(&self.home, next, unasked(), None)?;
        let authority = Authority {
            registries: &registry,
            policy: &Operator,
            actor: "operator",
        };
        let causes = self.engine.reprocessing(chat, &next.config, &authority)?;
        let resolved = next.config.resolve(&registry, &Operator)?;
        let model = &registry.models[&resolved.model];
        Ok((
            causes,
            resolved.context_window.unwrap_or(model.context_window),
        ))
    }
    pub(crate) fn binding(&self, chat: &str) -> Result<Session, Box<dyn StdError>> {
        let config = self.settings(chat).map_err(unknown)?;
        Ok(Session::of(&config))
    }
    /// Every saved chat and its settings, oldest first, and how many more
    /// there are whose settings this version cannot read. Those stay in the
    /// log as they are.
    pub(crate) fn list(&self) -> Result<(Vec<(String, Session)>, usize), Error> {
        let (mut chats, mut unreadable) = (Vec::new(), 0);
        for chat in self.engine.chats()? {
            match self.settings(&chat.id) {
                Ok(config) => chats.push((chat.id, Session::of(&config))),
                Err(Error::NotFound(_) | Error::Invalid(_) | Error::Conflict(_)) => {
                    unreadable += 1;
                }
                Err(error) => return Err(error),
            }
        }
        Ok((chats, unreadable))
    }

    /// One workspace read per field, regardless of the number of saved chats.
    #[cfg(feature = "desktop")]
    pub(crate) fn sidebar_rows(&self) -> Result<(Vec<SidebarRow>, usize), Error> {
        use runtime::engine::{configuration::FACT, kinds::MESSAGE, sources::OPERATOR};
        let chats = self.engine.chats()?;
        let query = Query::workspace(self.engine.workspace()).per_conversation();
        let log = self.engine.log();
        let mut paths: HashMap<_, _> = log
            .read(&query.kinds(&[FACT]).newest_first())?
            .into_iter()
            .map(Event::read)
            .filter_map(|event| match event.fact {
                Fact::Environment(change) => Some((event.conversation, change.facts.workspace)),
                _ => None,
            })
            .collect();
        let mut titles: HashMap<_, _> = log
            .read(&query.kinds(&[MESSAGE]).metadata(&[("source", OPERATOR)]))?
            .into_iter()
            .map(Event::read)
            .filter_map(|event| {
                let title = event.fact.message()?.message.content().text().to_owned();
                Some((event.conversation, title))
            })
            .collect();
        let total = chats.len();
        let rows: Vec<_> = chats
            .into_iter()
            .filter_map(|chat| {
                let path = paths.remove(&chat.id)?;
                let title = titles.remove(&chat.id).unwrap_or_default();
                Some((chat, path, title))
            })
            .collect();
        let unreadable = total - rows.len();
        Ok((rows, unreadable))
    }

    /// The chat's first message from the operator, after the harness
    /// context it opens with.
    #[cfg(test)]
    pub(crate) fn opening(&self, chat: &str) -> Result<Option<String>, Error> {
        let first = Window {
            limit: Some(8),
            ..Window::default()
        };
        Ok(self
            .engine
            .messages(chat, first)?
            .into_iter()
            .find(|message| message.source == runtime::engine::sources::OPERATOR)
            .map(|message| message.message.content().text().to_owned()))
    }

    /// Every event after `position`, oldest first.
    pub(crate) fn events(&self, chat: &str, position: u64) -> Result<Vec<Event>, Error> {
        let mut events = Vec::new();
        let mut after = position;
        loop {
            let page = self.engine.events(
                chat,
                Window {
                    after: Some(after),
                    limit: Some(256),
                    ..Window::default()
                },
            )?;
            let full = page.len() == 256;
            after = page.last().map_or(after, |event| event.position);
            events.extend(page);
            if !full {
                return Ok(events);
            }
        }
    }

    /// The tokens of the newest request that carried the conversation, as the
    /// provider counted them.
    pub(crate) fn input_tokens(&self, chat: &str) -> Result<usize, Error> {
        let mut started = None;
        let mut tokens = 0;
        for event in self.events(chat, 0)? {
            match event.fact {
                Fact::RequestStarted(start) if start.own() => started = Some(start.invocation),
                Fact::RequestEnded(end) if started.as_ref() == Some(&end.invocation) => {
                    let input = end.usage.and_then(|usage| usage.input_tokens);
                    tokens = input.map_or(tokens, |input| input as usize);
                }
                _ => {}
            }
        }
        Ok(tokens)
    }

    /// Whether the chat has work a run can do without new input: a turn to
    /// recover, calls or a model request that are due, a continuation, or a
    /// delegate with any of these.
    pub(crate) fn resumable(&self, chat: &str) -> Result<bool, Error> {
        Ok(self.engine.capabilities(chat, 0)?.can_resume)
    }

    /// Stop the running turn and what it handed to other agents.
    #[cfg(any(feature = "desktop", test))]
    pub(crate) fn stop(&self, chat: &str) -> Result<(), Error> {
        use runtime::engine::{Action, Control};
        self.engine.control(chat, Control::new(Action::Stop))?;
        self.runs.cancel(chat);
        let mut ended = false;
        for child in self.engine.child_ids(chat)? {
            self.runs.cancel(&child);
            ended |= !self.engine.cancel_tree(&child)?.is_empty();
        }
        if ended {
            // Each one's end reached the chat as news to act on. Only what
            // comes after a stop is.
            self.engine.control(chat, Control::new(Action::Stop))?;
        }
        Ok(())
    }

    /// When the engine continues the chat by itself, if it waits to after a
    /// temporary provider failure.
    pub(crate) fn continues_at(&self, chat: &str) -> Result<Option<SystemTime>, Error> {
        Ok(match self.engine.activity(chat)? {
            Activity::Scheduled(at) => Some(at),
            _ => None,
        })
    }

    /// Why the chat needs a new message to continue.
    pub(crate) fn blocked(&self, chat: &str) -> Result<Option<String>, Error> {
        if self.engine.activity(chat)? != Activity::Blocked {
            return Ok(None);
        }
        Ok(Some(self.failure(chat)?.0))
    }
}

/// What to tell the user of the chats [`Chats::list`] could not read.
pub(crate) fn unreadable(count: usize) -> Option<String> {
    let chats = match count {
        0 => return None,
        1 => "1 chat".to_owned(),
        _ => format!("{count} chats"),
    };
    Some(format!("{chats} from another version can't be opened here"))
}

fn unknown(error: Error) -> Box<dyn StdError> {
    match error {
        Error::NotFound(_) => "unknown chat".into(),
        error => error.into(),
    }
}

#[cfg(test)]
#[path = "../tests/unit/chats.rs"]
mod tests;

mod drive;
