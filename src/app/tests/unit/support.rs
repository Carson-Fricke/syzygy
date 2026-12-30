//! A scripted model and chats on the in-memory log, for the app's unit tests.

use std::{
    collections::VecDeque,
    path::Path,
    sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError},
    time::Duration,
};

use runtime::{
    contracts::{
        OutputChannel, OutputDelta,
        model::{
            Frame, ModelItem, ModelReply, ProviderError, RequestOptions, Support, ToolCall,
            ToolInput, Transport,
        },
    },
    engine::read::Event,
    responses::AccountStore,
    storage::{MemoryFiles, MemoryLog},
};
use serde_json::Value;
use syzygy_local_tools::Approval;

use crate::{
    Session,
    catalog::Home,
    chats::{Chats, Run},
};

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A point a scripted response stops at until the test opens it.
#[derive(Default)]
pub(crate) struct Gate {
    state: Mutex<(bool, bool)>,
    changed: Condvar,
}

impl Gate {
    pub(crate) fn new() -> Arc<Self> {
        Arc::default()
    }

    /// Wait until the model reaches the gate.
    pub(crate) fn reached(&self) {
        let state = lock(&self.state);
        let (state, _) = self
            .changed
            .wait_timeout_while(state, Duration::from_secs(10), |(reached, _)| !*reached)
            .unwrap();
        assert!(state.0, "the model never reached the gate");
    }

    pub(crate) fn open(&self) {
        lock(&self.state).1 = true;
        self.changed.notify_all();
    }

    fn pass(&self) {
        let mut state = lock(&self.state);
        state.0 = true;
        self.changed.notify_all();
        let (state, _) = self
            .changed
            .wait_timeout_while(state, Duration::from_secs(10), |(_, open)| !*open)
            .unwrap();
        assert!(state.1, "the test never opened the gate");
    }
}

pub(crate) enum Step {
    Text(&'static str),
    Gate(Arc<Gate>),
    WaitFor(Arc<Gate>),
    Release(Arc<Gate>),
    Complete(ModelReply),
    /// The request is refused before it starts.
    Refuse(ProviderError),
    /// The process dies mid-stream.
    Panic,
}

/// A model that plays queued responses and records every request.
#[derive(Default)]
pub(crate) struct Script {
    provider: Option<&'static str>,
    scoped: bool,
    /// The model it serves, when not the one `binding` names.
    model: Option<String>,
    responses: Mutex<VecDeque<Vec<Step>>>,
    child: Mutex<VecDeque<Vec<Step>>>,
    pub(crate) grandchild: Mutex<VecDeque<Vec<Step>>>,
    requests: Mutex<Vec<(Vec<ModelItem>, RequestOptions)>>,
}

impl Script {
    pub(crate) fn on(mut self, provider: &'static str) -> Self {
        self.provider = Some(provider);
        self
    }

    pub(crate) fn scoped(mut self) -> Self {
        self.scoped = true;
        self
    }

    pub(crate) fn serving(model: &str) -> Self {
        Self {
            model: Some(model.to_owned()),
            ..Self::default()
        }
    }

    pub(crate) fn then(&self, steps: Vec<Step>) {
        lock(&self.responses).push_back(steps);
    }

    pub(crate) fn child(&self, steps: Vec<Step>) {
        lock(&self.child).push_back(steps);
    }

    /// Queue a reply that streams its text, then completes.
    pub(crate) fn reply(&self, id: &str, text: &'static str, calls: &[(&str, &str, &str)]) {
        self.then(vec![
            Step::Text(text),
            Step::Complete(reply(id, text, calls)),
        ]);
    }

    pub(crate) fn requests(&self) -> Vec<(Vec<ModelItem>, RequestOptions)> {
        lock(&self.requests).clone()
    }
}

impl Transport for Script {
    fn conversation_scoped(&self) -> bool {
        self.scoped
    }
    fn codec(&self) -> Box<dyn runtime::contracts::model::Codec + '_> {
        let provider = if self.model.as_deref().is_some_and(|m| m.starts_with("gpt-")) {
            "chatgpt"
        } else {
            "claude"
        };
        Box::new(runtime::contracts::model::SessionCodec(
            crate::providers::wire_contract(self.provider.unwrap_or(provider)).ok(),
        ))
    }
    fn wire(&self) -> runtime::contracts::model::WireKind {
        if self.model.as_deref().is_some_and(|m| m.starts_with("gpt-")) {
            runtime::contracts::model::WireKind::OpenAiResponses
        } else {
            runtime::contracts::model::WireKind::AnthropicMessages
        }
    }
    fn model_id(&self) -> Option<&str> {
        Some(self.model.as_deref().unwrap_or("claude-scripted"))
    }
    fn connection(&self) -> &str {
        "test-connection"
    }

    fn support(&self) -> Support {
        Support {
            tool_choice: true,
            ..Support::default()
        }
    }

    fn send(
        &self,
        body: runtime::contracts::model::Body,
        account: &runtime::contracts::model::Account,
    ) -> Result<runtime::contracts::model::EventStream, ProviderError> {
        body.frames(account, |history, options| {
            lock(&self.requests).push((history.to_vec(), options.clone()));
            let child = options.instructions.as_deref().is_some_and(|s| s.contains("Report in one line."))
                || history.iter().any(|item| {
                    matches!(item, ModelItem::Developer(s) if s.contains("You are a delegated agent."))
                });
            let nested = history.iter().any(|item| {
                matches!(item, ModelItem::Agent { recipient, .. } if recipient.matches('/').count() >= 3)
            });
            let queue = if nested { &self.grandchild } else { &self.child };
            let steps = child
                .then(|| lock(queue).pop_front())
                .flatten()
                .or_else(|| lock(&self.responses).pop_front())
                .expect("the model got a request no response was scripted for");
            if let Some(Step::Refuse(error)) = steps.first() {
                return Err(error.clone());
            }
            let mut steps = VecDeque::from(steps);
            Ok(Box::new(std::iter::from_fn(move || {
                loop {
                    match steps.pop_front()? {
                        Step::Text(text) => {
                            return Some(Ok(Frame::Delta(OutputDelta {
                                channel: OutputChannel::Text,
                                text: text.to_owned(),
                            })));
                        }
                        Step::Gate(gate) => gate.pass(),
                        Step::WaitFor(gate) => gate.reached(),
                        Step::Release(gate) => gate.open(),
                        Step::Complete(reply) => return Some(Ok(Frame::Completed(reply))),
                        Step::Refuse(error) => return Some(Err(error)),
                        Step::Panic => panic!("the process stopped mid-stream"),
                    }
                }
            })))
        })
    }
}

/// A completed reply whose calls go to top-level tools, as the harnesses
/// offer theirs.
pub(crate) fn reply(id: &str, text: &str, calls: &[(&str, &str, &str)]) -> ModelReply {
    ModelReply {
        id: id.to_owned(),
        text: text.to_owned(),
        calls: calls
            .iter()
            .map(|(call_id, name, arguments)| ToolCall {
                assignment: None,
                call_id: (*call_id).to_owned(),
                namespace: None,
                name: (*name).to_owned(),
                input: ToolInput::Function {
                    arguments: (*arguments).to_owned(),
                },
            })
            .collect(),
        replay: Value::Null,
        usage: None,
    }
}

/// What the operator keeps in `directory`.
pub(crate) fn home(directory: &Path) -> Home {
    Home::new(
        directory.to_owned(),
        AccountStore::at(directory).unwrap(),
        None,
    )
}

/// Chats of an operator who has saved nothing.
pub(crate) fn chats() -> Chats {
    chats_with(&home(&std::env::temp_dir().join("syzygy-tests")))
}

pub(crate) fn chats_with(home: &Home) -> Chats {
    let (log, files) = (MemoryLog::default(), MemoryFiles::default());
    Chats::new(Arc::new(log), Arc::new(files), home.clone()).unwrap()
}

/// A chat bound to the scripted model in `workspace`. Its name makes it a
/// Claude model, so it works in Claude Code's harness.
pub(crate) fn binding(workspace: &Path) -> Session {
    use runtime::engine::configuration::*;
    Session {
        config: syzygy_coding_agent::coding("claude-scripted".into(), None)
            .with_provider(ProviderPick::Named("claude".into()))
            .unwrap(),
        facts: syzygy_local_tools::environment::facts(workspace.to_owned(), PermissionMode::Ask),
        account: Account {
            provider: "claude".into(),
            fingerprint: "test-connection".into(),
        },
    }
}

/// What a run told its watcher.
#[derive(Default)]
pub(crate) struct Seen {
    output: Mutex<Vec<OutputDelta>>,
    events: Mutex<Vec<Event>>,
}

impl Seen {
    /// The streamed text, in order.
    pub(crate) fn text(&self) -> String {
        lock(&self.output)
            .iter()
            .filter(|delta| delta.channel == OutputChannel::Text)
            .map(|delta| delta.text.as_str())
            .collect()
    }

    /// The ids of the events this process landed, in order.
    pub(crate) fn ids(&self) -> Vec<String> {
        lock(&self.events)
            .iter()
            .map(|event| event.id.clone())
            .collect()
    }
}

/// A run with the scripted model that answers every approval with `allow`.
pub(crate) fn run(binding: &Session, script: &Arc<Script>, seen: &Arc<Seen>, allow: bool) -> Run {
    let (output, observe) = (Arc::clone(seen), Arc::clone(seen));
    Run::new(
        binding,
        Arc::clone(script) as Arc<dyn Transport>,
        move |delta| lock(&output.output).push(delta),
        move |_, _: Approval<'_>| Ok(allow),
        move |event: &Event| lock(&observe.events).push(event.clone()),
    )
    .unwrap()
}

/// A chat whose agent hands work to `helper`, a saved agent on the same model.
pub(crate) fn delegating(directory: &Path, permissions: &str) -> (Chats, Session) {
    let (chats, binding) =
        delegating_session(directory, permissions, "claude-scripted", "claude-scripted");
    chats.create("chat", &binding).unwrap();
    (chats, binding)
}

pub(crate) fn delegating_session(
    directory: &Path,
    permissions: &str,
    model: &str,
    helper_model: &str,
) -> (Chats, Session) {
    let home = home(directory);
    let agents = serde_json::json!({"agents": {
        "primary": {"provider": "claude", "model": model, "permissions": "ask", "delegates": ["helper"]},
        "helper": {
            "provider": "claude",
            "model": helper_model,
            "permissions": permissions,
            "instructions": "Report in one line.",
        },
    }});
    std::fs::write(&home.catalog, agents.to_string()).unwrap();
    let saved = crate::catalog::Agents::load(&home.catalog)
        .unwrap()
        .unwrap();
    let chats = chats_with(&home);
    let binding = Session {
        config: saved
            .get("primary")
            .unwrap()
            .definition(Some("primary"))
            .unwrap(),
        ..binding(directory)
    };
    (chats, binding)
}
