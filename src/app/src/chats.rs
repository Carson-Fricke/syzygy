//! Chats as engine conversations: the app's host for the engine, and the loop
//! that runs a chat's turns while this process has it open.
//!
//! Every chat is a conversation in one workspace of the log, and its binding
//! is the chat's attributes. A chat runs only while a terminal or window
//! drives it: `Chats::drive` registers what its turns need (the bound
//! provider, already opened and checked, the workspace tools with their
//! approvals, and who hears about streamed output and new entries), then runs
//! turns until nothing is left to do now. The engine's hold keeps one turn of
//! a chat running at a time, across processes.

use std::{
    collections::HashMap,
    error::Error as StdError,
    sync::{Arc, Mutex, PoisonError},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use runtime::{
    contracts::{
        OutputChannel, OutputDelta,
        model::{
            Capabilities, Frame, FrameStream, ModelItem, Provider, ProviderError, RequestOptions,
        },
        session::{MessageContent, SessionMessage, ToolRequest},
    },
    engine::{
        Activity, Conversation, Ended, Engine, Error, Host, HostError, Model, Settings,
        StoredMessage, ToolSet, Turned, Window, kinds, sources,
    },
    storage::{Appended, Entry, Hold, Log, LogError, Metadata, Query, Watch, Write},
};
use serde_json::{Value, json};
use syzygy_agent::workspace::Approve;

use crate::Binding;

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
    /// The provider rejected a request as a client error; a new message
    /// continues the chat.
    Blocked(String),
    /// A model request failed in a way automatic retry cannot fix. The chat
    /// tries again later when it is resumed, or at once on a new message.
    Failed(String),
}

/// What a chat's turns run with while this process drives it.
pub(crate) struct Run {
    provider: Arc<dyn Provider>,
    profile: String,
    options: RequestOptions,
    tools: Arc<ToolSet>,
    observe: Box<dyn Fn(&Entry) + Send + Sync>,
}

impl Run {
    /// A run with the chat's opened `provider`, sending streamed output to
    /// `output`, asking `approve` before each edit and command, and showing
    /// `observe` every entry this process lands in the chat.
    pub(crate) fn new(
        binding: &Binding,
        provider: Arc<dyn Provider>,
        output: impl Fn(OutputDelta) + Send + Sync + 'static,
        approve: impl Approve + 'static,
        observe: impl Fn(&Entry) + Send + Sync + 'static,
    ) -> Self {
        Self {
            provider: Arc::new(Streamed {
                inner: provider,
                output: Arc::new(output),
            }),
            profile: binding.profile(),
            options: binding.options(),
            tools: Arc::new(syzygy_agent::tools(binding.workspace.clone(), approve)),
            observe: Box::new(observe),
        }
    }
}

/// The chats this process is running, by id.
#[derive(Default)]
struct Runs(Mutex<HashMap<String, Arc<Run>>>);

impl Runs {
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
struct AppHost(Arc<Runs>);

impl AppHost {
    fn run(&self, conversation: &Conversation) -> Result<Arc<Run>, HostError> {
        self.0
            .get(&conversation.id)
            .ok_or_else(|| format!("chat {} is not open in this process", conversation.id).into())
    }
}

impl Host for AppHost {
    fn model(&self, conversation: &Conversation) -> Result<Model, HostError> {
        let run = self.run(conversation)?;
        Ok(Model {
            provider: Arc::clone(&run.provider),
            profile: run.profile.clone(),
            options: run.options.clone(),
        })
    }

    fn tools(&self, conversation: &Conversation) -> Result<Arc<ToolSet>, HostError> {
        Ok(Arc::clone(&self.run(conversation)?.tools))
    }

    fn render(&self, message: &SessionMessage, _: Option<&ToolRequest>) -> String {
        render(message)
    }
}

/// How the agent reads an incoming message: operator input and runtime
/// notices as their text, and a tool result as what the tool reported.
pub(crate) fn render(message: &SessionMessage) -> String {
    let content = message.content();
    if content.correlation().is_some() {
        tool_output(content)
    } else {
        content.text().to_owned()
    }
}

/// What a tool reported: its whole output, or `{"error": ...}`, with the
/// certainty when its effects are unknown.
pub(crate) fn tool_output(content: &MessageContent) -> String {
    let field = |key: &str| content.result().and_then(|result| result.get(key));
    if field("ok") == Some(&Value::Bool(true)) {
        let text = field("text").and_then(Value::as_str);
        return text.unwrap_or(content.text()).to_owned();
    }
    let failure = field("failure");
    let detail = |key: &str| failure.and_then(|failure| failure.get(key));
    let message = detail("message").and_then(Value::as_str);
    let mut error = json!({"error": message.unwrap_or(content.text())});
    if let Some(certainty) = detail("certainty").filter(|certainty| *certainty == "unknown_outcome")
    {
        error["certainty"] = certainty.clone();
    }
    error.to_string()
}

/// An automatic retry a runtime notice announces.
pub(crate) struct Retry {
    pub reason: String,
    /// Seconds until it starts.
    pub seconds: f64,
    /// A later continuation rather than an immediate retry.
    pub later: bool,
}

/// The retry `message` announces, if it is a runtime notice of one that runs
/// without the operator.
pub(crate) fn retrying(message: &StoredMessage) -> Option<Retry> {
    if message.source != sources::RUNTIME {
        return None;
    }
    let result = message.message.content().result()?;
    let reason = |failure: &Value| {
        failure["message"]
            .as_str()
            .unwrap_or("the model request failed")
            .to_owned()
    };
    if let Some(recovery) = result.get("providerRecovery") {
        return Some(Retry {
            reason: reason(&recovery["failure"]),
            seconds: recovery["delaySeconds"].as_f64()?.ceil(),
            later: false,
        });
    }
    let continuation = result.get("continuation")?;
    let failure = result.get("failure")?;
    if failure["recoverable"] != true {
        return None;
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let seconds = continuation["resume_at"].as_f64()? - now.as_secs_f64();
    Some(Retry {
        reason: reason(failure),
        seconds: seconds.max(0.0).ceil(),
        later: true,
    })
}

/// A provider whose streamed output also goes to whoever watches the run.
struct Streamed {
    inner: Arc<dyn Provider>,
    output: Arc<dyn Fn(OutputDelta) + Send + Sync>,
}

impl Provider for Streamed {
    fn connection(&self) -> &str {
        self.inner.connection()
    }

    fn capabilities(&self) -> Capabilities {
        self.inner.capabilities()
    }

    fn stream(
        &self,
        history: &[ModelItem],
        options: &RequestOptions,
    ) -> Result<FrameStream, ProviderError> {
        let frames = self.inner.stream(history, options)?;
        let output = Arc::clone(&self.output);
        let mut streamed = false;
        Ok(Box::new(frames.inspect(move |frame| match frame {
            Ok(Frame::Delta(delta)) => {
                streamed |= delta.channel == OutputChannel::Text;
                output(delta.clone());
            }
            // A reply whose text never streamed is shown whole.
            Ok(Frame::Completed(reply)) if !streamed && !reply.text.is_empty() => {
                output(OutputDelta {
                    channel: OutputChannel::Text,
                    text: reply.text.clone(),
                });
            }
            _ => {}
        })))
    }
}

/// The log, showing each running chat the entries this process lands in it.
struct Observed {
    log: Arc<dyn Log>,
    runs: Arc<Runs>,
}

impl Log for Observed {
    fn append(&self, workspace: &str, writes: &[Write<'_>]) -> Result<Vec<Appended>, LogError> {
        let appended = self.log.append(workspace, writes)?;
        let entries = writes.iter().flat_map(|write| {
            write
                .entries
                .iter()
                .map(move |entry| (write.conversation, entry))
        });
        for ((conversation, entry), landed) in entries.zip(&appended) {
            if let Some(run) = self.runs.get(conversation) {
                (run.observe)(&Entry {
                    workspace: workspace.to_owned(),
                    conversation: conversation.to_owned(),
                    position: landed.position,
                    id: entry.id.clone(),
                    kind: entry.kind.clone(),
                    answers: entry.answers.clone(),
                    metadata: entry.metadata.clone(),
                    body: entry.body.clone(),
                });
            }
        }
        Ok(appended)
    }

    fn read(&self, query: &Query<'_>) -> Result<Vec<Entry>, LogError> {
        self.log.read(query)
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

/// The app's chats in one log.
pub(crate) struct Chats {
    engine: Engine,
    runs: Arc<Runs>,
}

impl Chats {
    pub(crate) fn new(log: Arc<dyn Log>) -> Result<Self, Error> {
        let runs = Arc::new(Runs::default());
        let log = Arc::new(Observed {
            log,
            runs: Arc::clone(&runs),
        });
        let host = Arc::new(AppHost(Arc::clone(&runs)));
        let settings = Settings {
            max_iterations: STEP_LIMIT,
            ..Settings::default()
        };
        let engine = Engine::new(log, WORKSPACE, host, settings)?;
        Ok(Self { engine, runs })
    }

    /// The engine, for steering and stopping a chat that runs elsewhere in
    /// this process.
    #[cfg(any(feature = "desktop", test))]
    pub(crate) fn engine(&self) -> &Engine {
        &self.engine
    }

    /// Save a new chat bound to `binding`.
    pub(crate) fn create(&self, chat: &str, binding: &Binding) -> Result<(), Box<dyn StdError>> {
        let Value::Object(mut attributes) = serde_json::to_value(binding)? else {
            return Err("a binding is a JSON object".into());
        };
        attributes.retain(|_, value| !value.is_null());
        self.engine.create_chat(chat, Metadata::new(), attributes)?;
        Ok(())
    }

    /// The settings a saved chat is bound to.
    pub(crate) fn binding(&self, chat: &str) -> Result<Binding, Box<dyn StdError>> {
        let attributes = self.engine.chat(chat).map_err(unknown)?.attributes;
        Ok(serde_json::from_value(Value::Object(attributes))?)
    }

    /// Every saved chat and its binding, oldest first.
    pub(crate) fn list(&self) -> Result<Vec<(String, Binding)>, Box<dyn StdError>> {
        self.engine
            .chats()?
            .into_iter()
            .map(|chat| {
                let binding = serde_json::from_value(Value::Object(chat.attributes))?;
                Ok((chat.id, binding))
            })
            .collect()
    }

    /// The chat's first message from the operator.
    #[cfg(any(feature = "desktop", test))]
    pub(crate) fn opening(&self, chat: &str) -> Result<Option<String>, Error> {
        let first = Window {
            limit: Some(1),
            ..Window::default()
        };
        Ok(self
            .engine
            .messages(chat, first)?
            .into_iter()
            .find(|message| message.source == sources::OPERATOR)
            .map(|message| message.message.content().text().to_owned()))
    }

    /// Every entry after `position`, oldest first.
    pub(crate) fn entries(&self, chat: &str, position: u64) -> Result<Vec<Entry>, Error> {
        let mut entries = Vec::new();
        let mut after = position;
        loop {
            let page = self.engine.entries(
                chat,
                Window {
                    after: Some(after),
                    limit: Some(256),
                    ..Window::default()
                },
            )?;
            let full = page.len() == 256;
            after = page.last().map_or(after, |entry| entry.position);
            entries.extend(page);
            if !full {
                return Ok(entries);
            }
        }
    }

    /// Whether the chat has work a run can do without new input: a turn to
    /// recover, calls or a model request that are due, or a continuation.
    pub(crate) fn resumable(&self, chat: &str) -> Result<bool, Error> {
        Ok(matches!(
            self.engine.activity(chat)?,
            Activity::Runnable | Activity::InFlight | Activity::Scheduled(_)
        ))
    }

    /// When the engine continues the chat by itself, if it waits to after a
    /// temporary provider failure.
    pub(crate) fn continues_at(&self, chat: &str) -> Result<Option<SystemTime>, Error> {
        Ok(match self.engine.activity(chat)? {
            Activity::Scheduled(at) => Some(at),
            _ => None,
        })
    }

    /// Why the chat is blocked, if the provider rejected its last request.
    pub(crate) fn blocked(&self, chat: &str) -> Result<Option<String>, Error> {
        if self.engine.activity(chat)? != Activity::Blocked {
            return Ok(None);
        }
        Ok(Some(self.failure(chat)?.0))
    }

    /// Run the chat's turns with `run`, after sending `input` (its id and
    /// text) if there is one, until nothing is left to do now. A continuation
    /// the engine schedules after a temporary provider failure is waited for;
    /// new input or a stop ends the wait.
    pub(crate) fn drive(
        &self,
        chat: &str,
        run: Run,
        input: Option<(String, String)>,
    ) -> Result<Finish, Error> {
        let _open = Open::new(&self.runs, chat, run);
        if let Some((id, text)) = input {
            self.engine.send(chat, &id, &text, Value::Null)?;
        }
        loop {
            match self.engine.activity(chat)? {
                Activity::Runnable | Activity::InFlight => match self.engine.turn(chat)? {
                    Turned::Busy => {
                        return Err(Error::Conflict(
                            "this chat is running in another process".into(),
                        ));
                    }
                    Turned::Ran(outcome) => match outcome.ended {
                        Ended::Yielded => return Ok(Finish::Paused),
                        Ended::Scheduled(_) => {
                            let (reason, recoverable) = self.failure(chat)?;
                            if !recoverable {
                                return Ok(Finish::Failed(reason));
                            }
                        }
                        _ => {}
                    },
                },
                Activity::Scheduled(_) => self.wait(chat)?,
                Activity::Blocked => return Ok(Finish::Blocked(self.failure(chat)?.0)),
                _ => return Ok(Finish::Done),
            }
        }
    }

    /// The failure the chat's newest status records, and whether automatic
    /// retry may fix it.
    fn failure(&self, chat: &str) -> Result<(String, bool), Error> {
        let newest = Query::conversation(WORKSPACE, chat)
            .kinds(&[kinds::STATUS])
            .newest_first()
            .limit(1);
        let status = self.engine.log().read(&newest)?;
        let failure = status
            .first()
            .map_or(&Value::Null, |entry| &entry.body["failure"]);
        let message = failure["message"]
            .as_str()
            .unwrap_or("the model request failed");
        let reason = match failure["status"].as_u64() {
            Some(status) => format!("{message} (HTTP {status})"),
            None => message.to_owned(),
        };
        Ok((reason, failure["recoverable"] == true))
    }

    /// Wait while the chat waits for a scheduled continuation. Anything that
    /// lands in the chat, such as new input or a stop, ends the wait early.
    fn wait(&self, chat: &str) -> Result<(), Error> {
        let mut watch = self.engine.watch()?;
        while let Activity::Scheduled(at) = self.engine.activity(chat)? {
            let left = at.duration_since(SystemTime::now()).unwrap_or_default();
            let deadline = Instant::now() + left;
            loop {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    break;
                }
                let changed = watch.wait(left.min(Duration::from_secs(1)))?;
                if changed.iter().any(|changed| changed.conversation == chat) {
                    break;
                }
            }
        }
        Ok(())
    }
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
