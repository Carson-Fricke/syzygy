//! A scripted provider, test tools, a manual clock, and scenarios that run
//! on any log, shared by the engine's tests on `MemoryLog` and PostgreSQL.

#![allow(dead_code)]

use std::{
    collections::{HashMap, VecDeque},
    sync::{
        Arc, Condvar, Mutex, PoisonError,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use serde_json::{Map, Value, json};
use syzygy_runtime_contracts::{
    MessageDirection, OutputChannel, OutputDelta,
    model::{
        ChangeKind, CommandRun, FileChange, Frame, ModelItem, ModelReply, Part, ProviderError,
        RequestOptions, Support, ToolCall, ToolEffect, ToolInput, Transport,
    },
    session::{MessageContent, SessionMessage},
};
use syzygy_runtime_engine::{
    Activity, Clock, Conversation, Delivered, Delivery, Ended, Engine, Error, Host, HostError,
    Interruption, Model, Operation, Pending, Settings, StoredEffect, ToolContext, ToolError,
    ToolFailure, ToolOutcome, ToolSet, ToolSpec, TurnOutcome, Turned, Window, Worker,
    WorkerOptions, kinds, read::Fact,
};
use syzygy_runtime_storage::{
    Appended, Entry, Hold, Holding, Log, LogError, MemoryLog, Metadata, NewEntry, Query, Revision,
    Watch, Write,
};

pub fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A store that can lose an append acknowledgement or a live connection.
/// A read-back after a lost acknowledgement returns a real joined append.
#[derive(Default)]
pub struct InterruptedLog {
    log: MemoryLog,
    pub join: Mutex<Option<&'static str>>,
    pub disconnected: Arc<AtomicBool>,
    /// How many entries reads have returned.
    pub rows: AtomicUsize,
    before: Mutex<Option<BeforeAppend>>,
}

struct BeforeAppend {
    kind: &'static str,
    id: Option<String>,
    action: Box<dyn FnOnce() + Send>,
}

impl InterruptedLog {
    /// Land a competing write precisely between the caller's read and append.
    pub fn before_append(
        &self,
        kind: &'static str,
        id: Option<&str>,
        action: impl FnOnce() + Send + 'static,
    ) {
        *lock(&self.before) = Some(BeforeAppend {
            kind,
            id: id.map(str::to_owned),
            action: Box::new(action),
        });
    }
}

struct Connection(Hold, Arc<AtomicBool>);

impl Holding for Connection {
    fn alive(&mut self) -> bool {
        !self.1.load(Ordering::SeqCst) && self.0.alive()
    }
}

impl Log for InterruptedLog {
    fn append(&self, workspace: &str, writes: &[Write<'_>]) -> Result<Vec<Appended>, LogError> {
        let before = lock(&self.before).take_if(|hook| {
            writes.iter().flat_map(|write| write.entries).any(|entry| {
                entry.kind == hook.kind && hook.id.as_ref().is_none_or(|id| entry.id == *id)
            })
        });
        if let Some(hook) = before {
            (hook.action)();
        }
        if lock(&self.join)
            .take_if(|kind| {
                writes
                    .iter()
                    .any(|write| write.entries.iter().any(|e| e.kind == *kind))
            })
            .is_some()
        {
            self.log.append(workspace, writes)?;
        }
        self.log.append(workspace, writes)
    }

    fn read(&self, query: &Query<'_>) -> Result<Vec<Entry>, LogError> {
        let found = self.log.read(query)?;
        self.rows.fetch_add(found.len(), Ordering::SeqCst);
        Ok(found)
    }

    fn revision(&self, workspace: &str, id: &str) -> Result<Option<Revision>, LogError> {
        self.log.revision(workspace, id)
    }

    fn hold(&self, key: &str) -> Result<Option<Hold>, LogError> {
        Ok(self
            .log
            .hold(key)?
            .map(|hold| Hold::new(Connection(hold, Arc::clone(&self.disconnected)))))
    }

    fn hold_many_in(
        &self,
        workspace: &str,
        keys: &[String],
    ) -> Result<Option<Vec<Hold>>, LogError> {
        self.log.hold_many_in(workspace, keys).map(|holds| {
            holds.map(|v| {
                v.into_iter()
                    .map(|hold| Hold::new(Connection(hold, Arc::clone(&self.disconnected))))
                    .collect()
            })
        })
    }

    fn watch(&self) -> Result<Box<dyn Watch>, LogError> {
        self.log.watch()
    }

    fn remove(&self, workspace: &str, conversations: &[&str]) -> Result<(), LogError> {
        self.log.remove(workspace, conversations)
    }
}

/// A clock that moves only when told to, or when the engine sleeps.
pub struct ManualClock(Mutex<SystemTime>);

impl ManualClock {
    pub fn new() -> Arc<Self> {
        Arc::new(Self(Mutex::new(
            UNIX_EPOCH + Duration::from_secs(1_800_000_000),
        )))
    }

    pub fn advance(&self, by: Duration) {
        *lock(&self.0) += by;
    }

    pub fn millis(&self) -> u64 {
        lock(&self.0)
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64
    }
}

impl Clock for ManualClock {
    fn now(&self) -> SystemTime {
        *lock(&self.0)
    }

    fn sleep(&self, duration: Duration) {
        self.advance(duration);
    }
}

/// A point a scripted response stops at until the test opens it.
#[derive(Default)]
pub struct Gate {
    state: Mutex<(bool, bool)>,
    changed: Condvar,
}

impl Gate {
    pub fn new() -> Arc<Self> {
        Arc::default()
    }

    /// Wait until the provider reaches the gate.
    pub fn reached(&self) {
        let state = lock(&self.state);
        let (state, timeout) = self
            .changed
            .wait_timeout_while(state, Duration::from_secs(10), |(reached, _)| !*reached)
            .unwrap();
        assert!(
            state.0 && !timeout.timed_out(),
            "the provider never reached the gate"
        );
    }

    pub fn open(&self) {
        lock(&self.state).1 = true;
        self.changed.notify_all();
    }

    fn pass(&self) {
        let mut state = lock(&self.state);
        state.0 = true;
        self.changed.notify_all();
        let (state, timeout) = self
            .changed
            .wait_timeout_while(state, Duration::from_secs(10), |(_, open)| !*open)
            .unwrap();
        drop(state);
        assert!(!timeout.timed_out(), "the test never opened the gate");
    }
}

pub enum Step {
    Text(&'static str),
    Reasoning(&'static str),
    Gate(Arc<Gate>),
    Sleep(Duration),
    Complete(ModelReply),
    /// The stream breaks off with this error.
    Fail(ProviderError),
    /// The request is refused before it starts.
    Refuse(ProviderError),
    /// The process dies mid-stream.
    Panic,
}

/// A provider that plays queued responses and records every request.
#[derive(Default)]
pub struct Script {
    pub wire_audit: Mutex<Option<Value>>,
    responses: Mutex<VecDeque<Vec<Step>>>,
    requests: Mutex<Vec<Vec<ModelItem>>>,
    options: Mutex<Vec<RequestOptions>>,
    /// How many streams were dropped.
    closed: Arc<AtomicUsize>,
    /// For each request, how many earlier streams were dropped by then.
    closed_before: Mutex<Vec<usize>>,
    capabilities: Support,
}

impl Script {
    /// A provider with these features, such as free-form tools.
    pub fn with_capabilities(capabilities: Support) -> Self {
        Self {
            capabilities,
            ..Self::default()
        }
    }

    pub fn then(&self, steps: Vec<Step>) {
        lock(&self.responses).push_back(steps);
    }

    /// Queue a reply that streams its text, then completes.
    pub fn reply(&self, id: &str, text: &'static str, calls: &[(&str, &str, &str)]) {
        self.then(vec![
            Step::Text(text),
            Step::Complete(reply(id, text, calls)),
        ]);
    }

    pub fn requests(&self) -> Vec<Vec<ModelItem>> {
        lock(&self.requests).clone()
    }

    pub fn options(&self) -> Vec<RequestOptions> {
        lock(&self.options).clone()
    }

    pub fn count(&self) -> usize {
        lock(&self.requests).len()
    }

    /// For each request, how many earlier streams were dropped when it began.
    pub fn closed_before(&self) -> Vec<usize> {
        lock(&self.closed_before).clone()
    }

    pub fn unplayed(&self) -> usize {
        lock(&self.responses).len()
    }
}

impl Transport for Script {
    fn connection(&self) -> &str {
        "test-connection"
    }

    fn support(&self) -> Support {
        self.capabilities.clone()
    }

    fn send(
        &self,
        body: syzygy_runtime_contracts::model::Body,
        account: &syzygy_runtime_contracts::model::Account,
    ) -> Result<syzygy_runtime_contracts::model::EventStream, ProviderError> {
        body.frames(account, |history, options| {
            lock(&self.requests).push(history.to_vec());
            lock(&self.options).push(options.clone());
            lock(&self.closed_before).push(self.closed.load(Ordering::SeqCst));
            let steps = lock(&self.responses)
                .pop_front()
                .expect("the provider got a request no response was scripted for");
            if let Some(Step::Refuse(error)) = steps.first() {
                return Err(error.clone());
            }
            Ok(Box::new(Frames(steps.into(), Arc::clone(&self.closed))))
        })
    }

    fn audit(&self, history: &[ModelItem], options: &RequestOptions) -> Option<Value> {
        if let Some(value) = self.wire_audit.lock().unwrap().clone() {
            return Some(value);
        }
        Some(json!({"items": history.len(), "tools": options.tools.len()}))
    }
}

struct Frames(VecDeque<Step>, Arc<AtomicUsize>);

impl Drop for Frames {
    fn drop(&mut self) {
        self.1.fetch_add(1, Ordering::SeqCst);
    }
}

impl Iterator for Frames {
    type Item = Result<Frame, ProviderError>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            let delta = |channel, text: &str| {
                Some(Ok(Frame::Delta(OutputDelta {
                    channel,
                    text: text.to_owned(),
                })))
            };
            match self.0.pop_front()? {
                Step::Text(text) => return delta(OutputChannel::Text, text),
                Step::Reasoning(text) => return delta(OutputChannel::Reasoning, text),
                Step::Gate(gate) => gate.pass(),
                Step::Sleep(duration) => std::thread::sleep(duration),
                Step::Complete(reply) => return Some(Ok(Frame::Completed(reply))),
                Step::Fail(error) | Step::Refuse(error) => return Some(Err(error)),
                Step::Panic => panic!("the worker's process stopped mid-stream"),
            }
        }
    }
}

/// A completed reply whose calls go to the test namespace.
pub fn reply(id: &str, text: &str, calls: &[(&str, &str, &str)]) -> ModelReply {
    ModelReply {
        id: id.to_owned(),
        text: text.to_owned(),
        calls: calls
            .iter()
            .map(|(call_id, name, arguments)| ToolCall {
                assignment: None,
                call_id: (*call_id).to_owned(),
                namespace: Some("test".into()),
                name: (*name).to_owned(),
                input: ToolInput::Function {
                    arguments: (*arguments).to_owned(),
                },
            })
            .collect(),
        replay: json!({"provider": "script", "model": "scripted", "connection": "test-connection", "native": id}),
        usage: None,
    }
}

/// How often each conversation's turn work overlapped another's: two model
/// streams or tool calls of one conversation at once.
#[derive(Default)]
pub struct Overlap {
    active: Mutex<HashMap<String, usize>>,
    pub overlaps: AtomicUsize,
    pub entered: AtomicUsize,
}

impl Overlap {
    fn enter(self: &Arc<Self>, conversation: &str) -> Inside {
        let mut active = lock(&self.active);
        let count = active.entry(conversation.to_owned()).or_default();
        *count += 1;
        if *count > 1 {
            self.overlaps.fetch_add(1, Ordering::SeqCst);
        }
        self.entered.fetch_add(1, Ordering::SeqCst);
        Inside {
            overlap: Arc::clone(self),
            conversation: conversation.to_owned(),
        }
    }
}

struct Inside {
    overlap: Arc<Overlap>,
    conversation: String,
}

impl Drop for Inside {
    fn drop(&mut self) {
        *lock(&self.overlap.active)
            .entry(self.conversation.clone())
            .or_default() -= 1;
    }
}

/// The script, seen by one conversation, with overlap tracking.
struct Tracked {
    script: Arc<Script>,
    overlap: Arc<Overlap>,
    conversation: String,
}

impl Transport for Tracked {
    fn connection(&self) -> &str {
        self.script.connection()
    }

    fn support(&self) -> Support {
        self.script.support()
    }

    fn send(
        &self,
        body: syzygy_runtime_contracts::model::Body,
        account: &syzygy_runtime_contracts::model::Account,
    ) -> Result<syzygy_runtime_contracts::model::EventStream, ProviderError> {
        body.frames(account, |history, options| {
            let inside = self.overlap.enter(&self.conversation);
            let frames = self.script.request(history, options)?;
            Ok(Box::new(frames.inspect(move |_| {
                let _ = &inside;
            })))
        })
    }

    fn audit(&self, history: &[ModelItem], options: &RequestOptions) -> Option<Value> {
        self.script.audit(history, options)
    }
}

/// What reached the host's live output port: (conversation, invocation,
/// delta).
pub type Outputs = Arc<Mutex<Vec<(String, String, OutputDelta)>>>;

/// How the host answers its next asks for tools, in order: a failure is a
/// catalog that cannot be read now; none left, or none, is the tools.
pub type Catalog = Arc<Mutex<VecDeque<Option<Value>>>>;

pub struct TestHost {
    pub script: Arc<Script>,
    pub tools: Arc<ToolSet>,
    pub overlap: Arc<Overlap>,
    pub outputs: Outputs,
    pub catalog: Catalog,
}

#[path = "host.rs"]
pub mod scripted;

impl Host for TestHost {
    fn resources(
        &self,
        conversation: &Conversation,
        _: Option<&syzygy_runtime_engine::configuration::Configuration>,
    ) -> Result<syzygy_runtime_engine::configuration::Resources, HostError> {
        if let Some(Some(failure)) = lock(&self.catalog).pop_front() {
            return Err(Box::new(Interruption::new(failure)));
        }
        scripted::resources(
            conversation,
            Model {
                provider: Arc::new(Tracked {
                    script: Arc::clone(&self.script),
                    overlap: Arc::clone(&self.overlap),
                    conversation: conversation.id.clone(),
                }),
                profile: "test-profile".into(),
                options: RequestOptions {
                    instructions: Some("Answer briefly.".into()),
                    ..RequestOptions::default()
                },
            },
            Arc::clone(&self.tools),
            None,
        )
    }

    fn output(&self, conversation: &Conversation, invocation: &str, delta: &OutputDelta) {
        lock(&self.outputs).push((
            conversation.id.clone(),
            invocation.to_owned(),
            delta.clone(),
        ));
    }
}

fn spec(name: &str, operation: Operation, parameters: Value) -> ToolSpec {
    ToolSpec {
        name: name.into(),
        description: format!("The {name} test tool."),
        parameters,
        operation,
        strict: false,
    }
}

/// Answers that `fast` sent from threads of their own.
pub type Answers = Arc<Mutex<Vec<std::thread::JoinHandle<Result<Delivered, Error>>>>>;

/// The image `inspect` returns.
pub const PIXEL: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";

/// What `inspect` did.
pub fn inspected() -> [ToolEffect; 2] {
    [
        ToolEffect::FileChange(FileChange {
            path: "notes.md".into(),
            kind: ChangeKind::Added,
            diff: "--- /dev/null\n+++ b/notes.md\n@@ -0,0 +1 @@\n+seen\n".into(),
        }),
        ToolEffect::Command(CommandRun {
            command: vec!["identify".into(), "pixel.png".into()],
            exit_code: Some(0),
            stdout: "pixel.png PNG 1x1\n".into(),
            stderr: String::new(),
            truncated: false,
        }),
    ]
}

/// The test tools: `echo` repeats its text, `submit` answers later, `fast`
/// answers before its own result is recorded, `finish` ends the turn,
/// `cancel` and `stop` act on their own conversation, `vanish` removes it,
/// `usurp` writes as another worker would, `count` counts its runs, `crash`
/// kills the process, `halt` stops the turn as a stopping host would,
/// `slow` takes its time, `inspect` returns an image and data and records
/// what it did, and `refuse` fails after running a command.
fn tools(runs: Arc<AtomicUsize>, overlap: Arc<Overlap>, answers: Answers) -> ToolSet {
    let mut set = ToolSet::new("test", "Tools for tests.");
    let text = json!({
        "type": "object",
        "properties": {"text": {"type": "string"}},
        "required": ["text"],
        "additionalProperties": false,
    });
    let none = json!({"type": "object"});
    set.add(
        spec("echo", Operation::Read, text),
        |_: &ToolContext, arguments: &Map<String, Value>| {
            Ok(ToolOutcome::ok(
                arguments["text"].as_str().unwrap_or_default(),
            ))
        },
    )
    .unwrap();
    set.add(
        spec("submit", Operation::Execute, none.clone()),
        |context: &ToolContext, _: &Map<String, Value>| {
            let handle = format!("job-{}", context.call_id);
            Ok(ToolOutcome::pending(
                format!("Submitted {handle}."),
                Pending::new(handle, "job"),
            ))
        },
    )
    .unwrap();
    set.add(
        spec("finish", Operation::Interact, none.clone()),
        |_: &ToolContext, _: &Map<String, Value>| Ok(ToolOutcome::ok("Finished.").terminal()),
    )
    .unwrap();
    set.add(
        spec("cancel", Operation::Write, none.clone()),
        |context: &ToolContext, _: &Map<String, Value>| {
            let control =
                syzygy_runtime_engine::Control::new(syzygy_runtime_engine::Action::Cancel);
            context
                .engine
                .control(&context.conversation, control)
                .unwrap();
            Ok(ToolOutcome::ok("Cancelled."))
        },
    )
    .unwrap();
    let counted = Arc::clone(&runs);
    set.add(
        spec("count", Operation::Write, none.clone()),
        move |_: &ToolContext, _: &Map<String, Value>| {
            let n = counted.fetch_add(1, Ordering::SeqCst) + 1;
            Ok(ToolOutcome::ok(format!("Counted {n}.")))
        },
    )
    .unwrap();
    set.add(
        spec("crash", Operation::Execute, none.clone()),
        |_: &ToolContext, _: &Map<String, Value>| panic!("the worker's process stopped mid-call"),
    )
    .unwrap();
    set.add(
        spec("halt", Operation::Execute, none.clone()),
        |_: &ToolContext, _: &Map<String, Value>| Err(ToolError::stop("the host is stopping")),
    )
    .unwrap();
    set.add(
        spec("fast", Operation::Execute, none.clone()),
        move |context: &ToolContext, _: &Map<String, Value>| {
            let handle = format!("job-{}", context.call_id);
            let (engine, conversation) = (context.engine.clone(), context.conversation.clone());
            let answer = handle.clone();
            lock(&answers).push(std::thread::spawn(move || {
                engine.answer(
                    &conversation,
                    &answer,
                    incoming("fast-result", "Fast result.", "tool"),
                )
            }));
            Ok(ToolOutcome::pending(
                format!("Submitted {handle}."),
                Pending::new(handle, "job"),
            ))
        },
    )
    .unwrap();
    set.add(
        spec("stop", Operation::Write, none.clone()),
        |context: &ToolContext, _: &Map<String, Value>| {
            let control = syzygy_runtime_engine::Control::new(syzygy_runtime_engine::Action::Stop);
            context
                .engine
                .control(&context.conversation, control)
                .unwrap();
            Ok(ToolOutcome::ok("Stopped."))
        },
    )
    .unwrap();
    set.add(
        spec("vanish", Operation::Write, none.clone()),
        |context: &ToolContext, _: &Map<String, Value>| {
            let log = context.engine.log();
            log.remove(&context.workspace, &[&context.conversation])
                .unwrap();
            Ok(ToolOutcome::ok("Gone."))
        },
    )
    .unwrap();
    set.add(
        spec("usurp", Operation::Write, none.clone()),
        |context: &ToolContext, _: &Map<String, Value>| {
            let start = NewEntry::new(
                "model:99",
                kinds::MODEL,
                json!({"invocation": "99", "through": 1, "snapshot": "sha256:0","binding":{"provider":"test-profile","account":"test-connection","model_id":"test-profile"}, "profile": "other"}),
            );
            let write = Write {
                conversation: &context.conversation,
                after: None,
                entries: &[start],
            };
            context.engine.log().append(&context.workspace, &[write]).unwrap();
            Ok(ToolOutcome::ok("Usurped."))
        },
    )
    .unwrap();
    set.add(
        spec("slow", Operation::Execute, none.clone()),
        move |context: &ToolContext, _: &Map<String, Value>| {
            let _inside = overlap.enter(&context.conversation);
            std::thread::sleep(Duration::from_millis(5));
            Ok(ToolOutcome::ok("Slow done."))
        },
    )
    .unwrap();
    set.add(
        spec("inspect", Operation::Execute, none.clone()),
        |_: &ToolContext, _: &Map<String, Value>| {
            let [change, command] = inspected();
            Ok(ToolOutcome::ok("Inspected.")
                .with_part(Part::Image {
                    media_type: "image/png".into(),
                    data: PIXEL.into(),
                })
                .with_part(Part::Json {
                    value: json!({"width": 1, "height": 1}),
                })
                .with_effect(change)
                .with_effect(command))
        },
    )
    .unwrap();
    set.add(
        spec("refuse", Operation::Execute, none),
        |_: &ToolContext, _: &Map<String, Value>| {
            let failed = ToolOutcome::failed(ToolFailure::new("tool", "Refused."));
            Ok(failed.with_effect(ToolEffect::Command(CommandRun {
                command: vec!["false".into()],
                exit_code: Some(1),
                stdout: String::new(),
                stderr: String::new(),
                truncated: false,
            })))
        },
    )
    .unwrap();
    set
}

pub struct Fixture {
    pub engine: Engine,
    pub script: Arc<Script>,
    pub clock: Arc<ManualClock>,
    /// How many times `count` ran.
    pub runs: Arc<AtomicUsize>,
    pub overlap: Arc<Overlap>,
    pub answers: Answers,
    pub outputs: Outputs,
    pub catalog: Catalog,
}

pub fn fixture(log: Arc<dyn Log>) -> Fixture {
    fixture_with(log, |_| {})
}

pub fn fixture_with(log: Arc<dyn Log>, adjust: impl FnOnce(&mut Settings)) -> Fixture {
    let script = Arc::new(Script::default());
    let clock = ManualClock::new();
    let runs = Arc::new(AtomicUsize::new(0));
    let overlap = Arc::new(Overlap::default());
    let answers = Answers::default();
    let outputs = Outputs::default();
    let catalog = Catalog::default();
    let host = TestHost {
        script: Arc::clone(&script),
        tools: Arc::new(tools(
            Arc::clone(&runs),
            Arc::clone(&overlap),
            Arc::clone(&answers),
        )),
        overlap: Arc::clone(&overlap),
        outputs: Arc::clone(&outputs),
        catalog: Arc::clone(&catalog),
    };
    let mut settings = Settings {
        poll: Duration::ZERO,
        flush: Duration::ZERO,
        clock: Arc::clone(&clock) as Arc<dyn Clock>,
        ..Settings::default()
    };
    adjust(&mut settings);
    let engine = Engine::new(log, "tests", Arc::new(host), settings).unwrap();
    Fixture {
        engine,
        script,
        clock,
        runs,
        overlap,
        answers,
        outputs,
        catalog,
    }
}

impl Fixture {
    pub fn chat(&self, id: &str) {
        assert!(
            self.engine
                .create_chat(id, Metadata::new(), Map::new())
                .unwrap()
        );
    }

    pub fn turn(&self, conversation: &str) -> TurnOutcome {
        match self.engine.turn(conversation).unwrap() {
            Turned::Ran(outcome) => outcome,
            Turned::Busy => panic!("the conversation was busy"),
        }
    }

    /// Every entry id after the conversation's creation.
    pub fn ids(&self, conversation: &str) -> Vec<String> {
        self.engine
            .entries(conversation, Window::default())
            .unwrap()
            .into_iter()
            .skip(1)
            .map(|entry| entry.id)
            .collect()
    }

    /// Every message as (id, text).
    pub fn texts(&self, conversation: &str) -> Vec<(String, String)> {
        self.engine
            .messages(conversation, Window::default())
            .unwrap()
            .into_iter()
            .map(|stored| {
                (
                    stored.id().to_owned(),
                    stored.message.content().text().to_owned(),
                )
            })
            .collect()
    }

    pub fn result(&self, conversation: &str, id: &str) -> Map<String, Value> {
        let messages = self
            .engine
            .messages(conversation, Window::default())
            .unwrap();
        let stored = messages.iter().find(|stored| stored.id() == id).unwrap();
        stored
            .message
            .content()
            .result()
            .cloned()
            .unwrap_or_default()
    }

    /// The body of the newest entry of `kind`.
    pub fn newest(&self, conversation: &str, kind: &str) -> Value {
        let entries = self
            .engine
            .entries(conversation, Window::default())
            .unwrap();
        entries
            .into_iter()
            .rev()
            .find(|entry| entry.kind == kind)
            .unwrap()
            .body
    }
}

pub fn incoming(id: &str, text: &str, source: &str) -> Delivery {
    let content = MessageContent::new(text, source, None, None, Vec::new()).unwrap();
    let message =
        SessionMessage::new(id, MessageDirection::Incoming, Arc::new(content), 0).unwrap();
    Delivery::new(message, source)
}

pub fn texts_of(history: &[ModelItem]) -> Vec<String> {
    history
        .iter()
        .map(|item| match item {
            ModelItem::Developer(text) | ModelItem::Reasoning(text) => text.clone(),
            ModelItem::User(parts) | ModelItem::Agent { parts, .. } => parts
                .iter()
                .map(Part::to_text)
                .collect::<Vec<_>>()
                .join("\n"),
            ModelItem::Assistant { reply, .. } => reply.text.clone(),
        })
        .collect()
}

/// A plain reply: input, a streamed reply, durable output, and a second
/// request that replays the first reply natively.
pub fn plain_reply(log: Arc<dyn Log>) {
    let f = fixture(log);
    f.chat("chat");
    f.script.then(vec![
        Step::Reasoning("Thinking."),
        Step::Text("Hel"),
        Step::Text("lo"),
        Step::Complete(reply("r1", "Hello", &[])),
    ]);
    let sent = f.engine.send("chat", "input-1", "Hi", Value::Null).unwrap();
    assert_eq!((sent.position, sent.new), (2, true));
    assert_eq!(f.engine.activity("chat").unwrap(), Activity::Runnable);

    let outcome = f.turn("chat");
    assert_eq!(
        (outcome.ended, outcome.requests, outcome.calls),
        (Ended::Idle, 1, 0)
    );
    assert_eq!(
        f.ids("chat"),
        [
            "input-1",
            "model:3",
            "config.created:3",
            "fact:3",
            "config.resolved:3",
            "output:3:1",
            "output:3:2",
            "output:3:3",
            "reply:3",
            "model:3:end"
        ]
    );
    let requests = f.script.requests();
    assert_eq!(
        requests[0],
        [ModelItem::user(
            r#"{"correlation":null,"result":null,"source":"operator","text":"Hi"}"#
        )]
    );
    let options = &f.script.options()[0];
    assert_eq!(options.instructions.as_deref(), Some("Answer briefly."));
    assert_eq!(options.tools[0].name, "test");
    let start = f.newest("chat", kinds::MODEL);
    assert_eq!(start["through"], 2);
    assert_eq!(start["profile"], "test-profile");
    assert!(start["snapshot"].as_str().unwrap().starts_with("sha256:"));
    assert_eq!(
        start["request"],
        json!({"items": 1, "tools": 1}),
        "the provider's audit is kept with its request"
    );
    let result = f.result("chat", "reply:3");
    assert_eq!(result["reasoning"], "Thinking.");
    assert_eq!(result["native"]["data"]["native"], "r1");
    assert_eq!(f.newest("chat", kinds::MODEL_END)["outcome"], "completed");
    assert_eq!(f.engine.activity("chat").unwrap(), Activity::Idle);
    assert_eq!(
        f.turn("chat").requests,
        0,
        "a finished conversation makes no request"
    );

    f.script.reply("r2", "Again", &[]);
    f.engine
        .send("chat", "input-2", "Once more", Value::Null)
        .unwrap();
    f.turn("chat");
    let second = &f.script.requests()[1];
    let ModelItem::Assistant { reply, .. } = &second[1] else {
        panic!("the first reply was not replayed: {second:?}");
    };
    assert_eq!((reply.id.as_str(), reply.text.as_str()), ("r1", "Hello"));
    assert_eq!(reply.replay["native"], "r1");
    assert_eq!(second.len(), 3);
}

/// Tool calls: arguments are recovered and checked, each call gets one
/// result, and the next request sees them as one tool group.
pub fn tool_calls(log: Arc<dyn Log>) {
    let f = fixture(log);
    f.chat("chat");
    f.script.reply(
        "r1",
        "Checking.",
        &[
            ("c1", "echo", r#"{"text":"one"}"#),
            ("c2", "echo", "Here: ```json\n{\"text\": \"two\"}\n```"),
            ("c3", "echo", r#"{"text": 3}"#),
            ("c4", "echo", "[1, 2]"),
            ("c5", "missing", "{}"),
            ("c6", "count", ""),
        ],
    );
    f.script.reply("r2", "Done.", &[]);
    f.engine
        .send("chat", "input-1", "Check things", Value::Null)
        .unwrap();
    let outcome = f.turn("chat");
    assert_eq!(
        (outcome.ended, outcome.requests, outcome.calls),
        (Ended::Idle, 2, 6)
    );
    assert_eq!(f.runs.load(Ordering::SeqCst), 1);

    let ids = f.ids("chat");
    for call in ["c1", "c2", "c3", "c4", "c5", "c6"] {
        let claim = ids
            .iter()
            .position(|id| *id == format!("call:{call}"))
            .unwrap();
        assert_eq!(
            ids[claim + 1],
            format!("result:{call}"),
            "each result follows its claim"
        );
    }
    let result = |call: &str| f.result("chat", &format!("result:{call}"));
    assert_eq!(result("c1")["ok"], true);
    assert_eq!(result("c1")["operation"], "read");
    assert_eq!(result("c2")["ok"], true, "fenced arguments are recovered");
    assert_eq!(result("c2")["arguments"], json!({"text": "two"}));
    assert_eq!(result("c3")["failure"]["kind"], "invalid_arguments");
    assert_eq!(result("c3")["failure"]["certainty"], "not_started");
    assert!(result("c3")["failure"]["violations"].is_array());
    assert_eq!(result("c4")["failure"]["kind"], "tool");
    assert!(
        result("c4")["failure"]["message"]
            .as_str()
            .unwrap()
            .starts_with("tool arguments were not a JSON object")
    );
    assert_eq!(result("c5")["failure"]["kind"], "unknown_tool");
    assert_eq!(result("c5")["failure"]["message"], "unknown tool: missing");
    let texts = f.texts("chat");
    assert!(texts.contains(&("result:c1".into(), "one".into())));
    assert!(texts.contains(&("result:c6".into(), "Counted 1.".into())));

    let second = &f.script.requests()[1];
    let ModelItem::Assistant { reply, results } = &second[1] else {
        panic!("the calls were not grouped: {second:?}");
    };
    assert_eq!(reply.calls.len(), 6);
    assert_eq!(reply.calls[0].namespace.as_deref(), Some("test"));
    assert_eq!(results.len(), 6);
    let first = results[0].output.to_text();
    assert_eq!(results[0].output.parts.len(), 1, "tool output is text");
    assert!(!results[0].output.error);
    assert!(
        results[2].output.error,
        "a call whose arguments break the schema failed"
    );
    assert!(first.contains(r#""text":"one""#));
    assert!(
        !first.contains("arguments"),
        "arguments the call already shows are left out"
    );
    assert_eq!(f.engine.activity("chat").unwrap(), Activity::Idle);
}

/// What a call returned beyond text, and what it did: the result keeps the
/// parts the model reads after its text, each effect lands beside the call,
/// and the next request carries the parts and which calls failed.
pub fn tool_parts_and_effects(log: Arc<dyn Log>) {
    let f = fixture(log);
    f.chat("chat");
    f.script.reply(
        "r1",
        "Looking.",
        &[("c1", "inspect", "{}"), ("c2", "refuse", "{}")],
    );
    f.script.reply("r2", "Done.", &[]);
    f.engine
        .send("chat", "input-1", "Look", Value::Null)
        .unwrap();
    let outcome = f.turn("chat");
    assert_eq!((outcome.ended, outcome.calls), (Ended::Idle, 2));

    let ids = f.ids("chat");
    let result = ids.iter().position(|id| id == "result:c1").unwrap();
    assert_eq!(
        ids[result - 1..result + 3],
        ["call:c1", "result:c1", "effect:c1:1", "effect:c1:2"],
        "the effects land with the result"
    );
    assert!(ids.contains(&"effect:c2:1".to_owned()));
    let stored = f.result("chat", "result:c1");
    assert_eq!(
        stored["parts"],
        json!([
            {"type": "image", "media_type": "image/png", "data": PIXEL},
            {"type": "json", "value": {"width": 1, "height": 1}},
        ])
    );
    assert_eq!(f.result("chat", "result:c2")["ok"], false);

    let window = Window {
        kinds: &[kinds::EFFECT],
        ..Window::default()
    };
    let entries = f.engine.entries("chat", window).unwrap();
    assert_eq!(entries[0].metadata["type"], "file_change");
    assert_eq!(entries[1].metadata["type"], "command");
    let effects: Vec<StoredEffect> = entries
        .iter()
        .map(|entry| StoredEffect::read(entry).unwrap())
        .collect();
    assert_eq!(effects.len(), 3);
    assert_eq!(
        (effects[0].call_id.as_str(), effects[0].tool.as_str()),
        ("c1", "inspect")
    );
    assert_eq!(effects[0].position, entries[0].position);
    assert_eq!(
        [effects[0].effect.clone(), effects[1].effect.clone()],
        inspected()
    );
    assert_eq!(
        (effects[2].call_id.as_str(), effects[2].tool.as_str()),
        ("c2", "refuse")
    );
    assert!(matches!(
        &effects[2].effect,
        ToolEffect::Command(CommandRun {
            exit_code: Some(1),
            ..
        })
    ));
    let message = f.engine.entries("chat", Window::default()).unwrap();
    assert!(
        StoredEffect::read(&message[1]).is_err(),
        "only an effect reads as one"
    );

    // The typed reads carry the same: an effect event per effect, each
    // call's effects in order, and each result's parts.
    let read: Vec<StoredEffect> = f
        .engine
        .events("chat", Window::default())
        .unwrap()
        .into_iter()
        .filter_map(|event| match event.fact {
            Fact::Effect(effect) => Some(effect),
            _ => None,
        })
        .collect();
    assert_eq!(read, effects, "an effect event per effect entry");
    let transcript = f.engine.transcript("chat").unwrap();
    let inspect = transcript.call("c1").unwrap();
    assert_eq!(inspect.effects, inspected());
    assert_eq!(
        inspect.result.as_ref().unwrap().parts,
        [
            Part::Image {
                media_type: "image/png".into(),
                data: PIXEL.into()
            },
            Part::Json {
                value: json!({"width": 1, "height": 1})
            },
        ]
    );
    let refuse = transcript.call("c2").unwrap();
    assert_eq!(refuse.effects, [effects[2].effect.clone()]);
    assert!(!refuse.result.as_ref().unwrap().ok);
    assert_eq!(inspect.turn, refuse.turn, "the effects stay in their turn");

    let second = &f.script.requests()[1];
    let ModelItem::Assistant { results, .. } = &second[1] else {
        panic!("the calls were not grouped: {second:?}");
    };
    let inspected = &results[0].output;
    assert!(!inspected.error);
    let [Part::Text { text }, image, data] = inspected.parts.as_slice() else {
        panic!("the result's text, then its parts: {inspected:?}");
    };
    assert!(text.contains("Inspected."));
    assert!(
        !text.contains(PIXEL),
        "the text leaves the parts to themselves"
    );
    assert_eq!(
        image,
        &Part::Image {
            media_type: "image/png".into(),
            data: PIXEL.into()
        }
    );
    assert_eq!(
        data,
        &Part::Json {
            value: json!({"width": 1, "height": 1})
        }
    );
    let refused = &results[1].output;
    assert!(refused.error);
    assert!(refused.to_text().contains("Refused."));
    assert_eq!(refused.parts.len(), 1);
}

/// An asynchronous result: the call is answered at once with a handle, the
/// conversation waits, and the result arriving later wakes it.
pub fn async_result(log: Arc<dyn Log>) {
    let f = fixture(log);
    f.chat("chat");
    let mut worker = Worker::new(f.engine.clone(), WorkerOptions::default()).unwrap();
    f.script
        .reply("r1", "Submitting.", &[("c1", "submit", "{}")]);
    f.script.reply("r2", "Waiting for the job.", &[]);
    f.engine
        .send("chat", "input-1", "Run the job", Value::Null)
        .unwrap();
    let ran = worker.step(Duration::from_millis(100)).unwrap();
    assert_eq!(ran.len(), 1);
    assert_eq!(ran[0].result.as_ref().unwrap().ended, Ended::Waiting);
    assert_eq!(f.engine.activity("chat").unwrap(), Activity::Waiting);
    assert_eq!(
        f.result("chat", "result:c1")["pending"],
        json!({"handle": "job-c1", "kind": "job"})
    );
    assert_eq!(f.newest("chat", kinds::PENDING)["call_id"], "c1");
    assert!(
        worker
            .step(Duration::from_millis(50))
            .unwrap()
            .iter()
            .all(|ran| ran.result.as_ref().unwrap().requests == 0)
    );
    assert_eq!(f.script.count(), 2);

    f.script.reply("r3", "The job said 42.", &[]);
    let answered = f
        .engine
        .answer("chat", "job-c1", incoming("job-1-result", "42", "tool"))
        .unwrap();
    assert!(answered.new);
    let again = f
        .engine
        .answer("chat", "job-c1", incoming("job-1-result", "42", "tool"))
        .unwrap();
    assert_eq!(
        again,
        syzygy_runtime_engine::Delivered {
            new: false,
            ..answered
        }
    );
    assert!(matches!(
        f.engine
            .answer("chat", "job-c1", incoming("job-1-other", "43", "tool")),
        Err(Error::Conflict(_))
    ));
    assert_eq!(f.engine.activity("chat").unwrap(), Activity::Runnable);
    let mut ran = Vec::new();
    for _ in 0..20 {
        ran.extend(worker.step(Duration::from_millis(100)).unwrap());
        if f.script.count() == 3 {
            break;
        }
    }
    assert_eq!(f.script.count(), 3, "the answer woke the conversation");
    let third = &f.script.requests()[2];
    assert!(
        texts_of(third)
            .iter()
            .any(|text| text.contains(r#""text":"42""#))
    );
    assert_eq!(f.engine.activity("chat").unwrap(), Activity::Idle);
}
