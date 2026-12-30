//! The conversation engine over PostgreSQL survives lost acknowledgements,
//! reopening, competing workers and a process exiting mid-call, and never
//! runs a claimed call twice.

mod support;

use std::{
    env, io,
    process::Command,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    thread,
    time::Duration,
};

use serde_json::{Map, Value, json};
use support::{Schema, log_in};
use syzygy_runtime_contracts::model::{
    Frame, ModelItem, ModelReply, Part, ProviderError, RequestOptions, Support, ToolCall,
    ToolInput, Transport,
};
use syzygy_runtime_engine::{
    Activity, Conversation, Ended, Engine, Error, Host, HostError, Model, Operation, Settings,
    ToolContext, ToolOutcome, ToolSet, ToolSpec, TurnOutcome, Turned, Window,
};
use syzygy_runtime_storage::{
    Appended, Entry, Hold, Log, LogError, Metadata, NewEntry, Query, Revision, Watch, Write,
};

/// A scripted model. Its replies go straight to the engine's own checks.
struct Scripted<F>(F);

impl<F: Fn(&[ModelItem]) -> ModelReply + Send + Sync> Transport for Scripted<F> {
    fn connection(&self) -> &str {
        "scripted"
    }

    fn support(&self) -> Support {
        Support::default()
    }

    fn send(
        &self,
        body: syzygy_runtime_contracts::model::Body,
        account: &syzygy_runtime_contracts::model::Account,
    ) -> Result<syzygy_runtime_contracts::model::EventStream, ProviderError> {
        body.frames(account, |history, _| {
            let reply = self.0(history);
            Ok(Box::new(std::iter::once(Ok(Frame::Completed(reply)))))
        })
    }
}

/// The model and one `write` tool, run by `write`.
struct Agent {
    provider: Arc<dyn Transport>,
    tools: Arc<ToolSet>,
}

#[path = "../../../core/engine/tests/support/host.rs"]
mod scripted;

impl Host for Agent {
    fn resources(
        &self,
        conversation: &Conversation,
        _: Option<&syzygy_runtime_engine::configuration::Configuration>,
    ) -> Result<syzygy_runtime_engine::configuration::Resources, HostError> {
        scripted::resources(
            conversation,
            Model {
                provider: Arc::clone(&self.provider),
                profile: "scripted".into(),
                options: RequestOptions::default(),
            },
            Arc::clone(&self.tools),
            None,
        )
    }
}

fn engine(
    log: impl Log + 'static,
    model: impl Fn(&[ModelItem]) -> ModelReply + Send + Sync + 'static,
    write: impl Fn() -> ToolOutcome + Send + Sync + 'static,
) -> Engine {
    let mut tools = ToolSet::new("workspace", "Tools for tests.");
    let spec = ToolSpec {
        name: "write".into(),
        description: "Write one receipt.".into(),
        parameters: json!({"type": "object"}),
        operation: Operation::Write,
        strict: false,
    };
    tools
        .add(spec, move |_: &ToolContext, _: &Map<String, Value>| {
            Ok(write())
        })
        .unwrap();
    let agent = Agent {
        provider: Arc::new(Scripted(model)),
        tools: Arc::new(tools),
    };
    Engine::new(Arc::new(log), "tests", Arc::new(agent), Settings::default()).unwrap()
}

fn reply(id: &str, calls: &[&str]) -> ModelReply {
    ModelReply {
        id: id.to_owned(),
        text: format!("answer {id}"),
        usage: None,
        calls: calls
            .iter()
            .map(|id| ToolCall {
                assignment: None,
                call_id: (*id).to_owned(),
                name: "write".into(),
                namespace: Some("workspace".into()),
                input: ToolInput::Function {
                    arguments: "{}".into(),
                },
            })
            .collect(),
        replay: json!({"provider_evidence": id}),
    }
}

fn never() -> ToolOutcome {
    panic!("a claimed call must never run again")
}

fn ran(turned: Turned) -> TurnOutcome {
    match turned {
        Turned::Ran(outcome) => outcome,
        Turned::Busy => panic!("the conversation was busy"),
    }
}

/// The structured result of the message with this id.
fn result(engine: &Engine, id: &str) -> Map<String, Value> {
    let messages = engine.messages("chat", Window::default()).unwrap();
    let message = messages.iter().find(|message| message.id() == id).unwrap();
    message.message.content().result().unwrap().clone()
}

/// A store that commits an entry but loses the acknowledgement for each
/// entry `lost` picks.
struct LoseAck {
    inner: Box<dyn Log>,
    lost: fn(&NewEntry) -> bool,
}

impl LoseAck {
    fn acknowledge(
        &self,
        writes: &[Write<'_>],
        appended: Vec<Appended>,
    ) -> Result<Vec<Appended>, LogError> {
        if writes
            .iter()
            .flat_map(|write| write.entries)
            .any(|entry| (self.lost)(entry))
        {
            return Err(LogError::Store(
                io::Error::other("acknowledgement lost").into(),
            ));
        }
        Ok(appended)
    }
}

impl Log for LoseAck {
    fn append(&self, workspace: &str, writes: &[Write<'_>]) -> Result<Vec<Appended>, LogError> {
        self.acknowledge(writes, self.inner.append(workspace, writes)?)
    }

    fn append_held(
        &self,
        workspace: &str,
        writes: &[Write<'_>],
        hold: &mut Hold,
    ) -> Result<Vec<Appended>, LogError> {
        self.acknowledge(writes, self.inner.append_held(workspace, writes, hold)?)
    }

    fn read(&self, query: &Query<'_>) -> Result<Vec<Entry>, LogError> {
        self.inner.read(query)
    }

    fn revision(&self, workspace: &str, id: &str) -> Result<Option<Revision>, LogError> {
        self.inner.revision(workspace, id)
    }

    fn hold(&self, key: &str) -> Result<Option<Hold>, LogError> {
        self.inner.hold(key)
    }

    fn hold_in(&self, workspace: &str, key: &str) -> Result<Option<Hold>, LogError> {
        self.inner.hold_in(workspace, key)
    }

    fn hold_many_in(
        &self,
        workspace: &str,
        keys: &[String],
    ) -> Result<Option<Vec<Hold>>, LogError> {
        self.inner.hold_many_in(workspace, keys)
    }

    fn watch(&self) -> Result<Box<dyn Watch>, LogError> {
        self.inner.watch()
    }

    fn remove(&self, workspace: &str, conversations: &[&str]) -> Result<(), LogError> {
        self.inner.remove(workspace, conversations)
    }
}

#[test]
fn lost_input_acknowledgement_joins_one_durable_message_after_reopen() {
    let schema = Schema::new();
    let lossy = LoseAck {
        inner: Box::new(schema.log()),
        lost: |entry| entry.id == "turn-1",
    };
    let first = engine(lossy, |_| reply("r1", &[]), never);
    first
        .create_chat("chat", Metadata::new(), Map::new())
        .unwrap();
    assert!(matches!(
        first.send("chat", "turn-1", "hello", Value::Null),
        Err(Error::Store(_))
    ));
    drop(first);
    let reopened = engine(schema.log(), |_| reply("r1", &[]), never);
    assert_eq!(reopened.activity("chat").unwrap(), Activity::Runnable);
    let joined = reopened
        .send("chat", "turn-1", "hello", Value::Null)
        .unwrap();
    assert_eq!((joined.position, joined.new), (2, false));
    assert!(matches!(
        reopened.send("chat", "turn-1", "different", Value::Null),
        Err(Error::Conflict(_))
    ));
    let messages = reopened.messages("chat", Window::default()).unwrap();
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].message.content().text(), "hello");
}

#[test]
fn a_claim_whose_acknowledgement_was_lost_is_sealed_and_never_run() {
    let schema = Schema::new();
    let lossy = LoseAck {
        inner: Box::new(schema.log()),
        lost: |entry| entry.id.starts_with("call:"),
    };
    let first = engine(lossy, |_| reply("r1", &["c1", "c2"]), never);
    first
        .create_chat("chat", Metadata::new(), Map::new())
        .unwrap();
    first
        .send("chat", "turn-1", "do two things", Value::Null)
        .unwrap();
    assert!(matches!(first.turn("chat"), Err(Error::Store(_))));
    drop(first);

    let follow_up = |history: &[ModelItem]| {
        let [
            ModelItem::User(_),
            ModelItem::Assistant {
                reply: saved,
                results,
            },
            ModelItem::User(notice),
            ModelItem::User(_),
        ] = history
        else {
            panic!("unexpected history {history:?}");
        };
        assert_eq!(saved.replay, json!({"provider_evidence": "r1"}));
        assert!(
            matches!(&notice[..], [Part::Text { text }] if text.contains("Execution was interrupted."))
        );
        let ids: Vec<_> = results
            .iter()
            .map(|result| result.call_id.as_str())
            .collect();
        assert_eq!(ids, ["c1", "c2"]);
        assert!(results[0].output.error, "an interrupted call failed");
        assert!(results[0].output.to_text().contains("unknown_outcome"));
        // A reply that reuses a call id is refused before any call runs.
        reply("r2", &["new", "c1"])
    };
    let reopened = engine(schema.log(), follow_up, never);
    assert_eq!(reopened.activity("chat").unwrap(), Activity::InFlight);
    let outcome = ran(reopened.turn("chat").unwrap());
    assert!(outcome.recovered);
    assert_eq!((outcome.calls, outcome.requests), (0, 0));
    assert_eq!(
        result(&reopened, "result:c1")["failure"]["kind"],
        "interrupted"
    );
    assert_eq!(
        result(&reopened, "result:c1")["failure"]["certainty"],
        "unknown_outcome"
    );
    assert_eq!(
        result(&reopened, "result:c2")["failure"]["certainty"],
        "not_started"
    );
    assert_eq!(reopened.activity("chat").unwrap(), Activity::Idle);
    assert_eq!(reopened.chats().unwrap()[0].id, "chat");

    reopened
        .send("chat", "turn-2", "what next?", Value::Null)
        .unwrap();
    let outcome = ran(reopened.turn("chat").unwrap());
    assert_eq!(outcome.ended, Ended::Blocked);
    assert_eq!(reopened.activity("chat").unwrap(), Activity::Blocked);
    assert_eq!(outcome.calls, 0);
}

#[test]
fn competing_workers_never_run_the_same_call_twice() {
    let schema = Schema::new();
    let setup = engine(schema.log(), |_| reply("r1", &[]), never);
    setup
        .create_chat("chat", Metadata::new(), Map::new())
        .unwrap();
    setup
        .send("chat", "turn", "please run", Value::Null)
        .unwrap();
    let effects = Arc::new(AtomicUsize::new(0));
    let workers: Vec<_> = (0..2)
        .map(|_| {
            let log = schema.log();
            let effects = Arc::clone(&effects);
            thread::spawn(move || {
                let model = |history: &[ModelItem]| {
                    if matches!(history.last(), Some(ModelItem::User(_))) {
                        reply("r1", &["call"])
                    } else {
                        reply("r2", &[])
                    }
                };
                let write = move || {
                    effects.fetch_add(1, Ordering::SeqCst);
                    thread::sleep(Duration::from_millis(50));
                    ToolOutcome::ok("ok")
                };
                // The other worker finds the turn running, or finds it done.
                engine(log, model, write).turn("chat").unwrap()
            })
        })
        .collect();
    let finished: Vec<Turned> = workers
        .into_iter()
        .map(|worker| worker.join().unwrap())
        .collect();
    assert!(
        finished
            .iter()
            .any(|turned| matches!(turned, Turned::Ran(outcome) if outcome.calls == 1))
    );
    assert_eq!(effects.load(Ordering::SeqCst), 1);
    assert_eq!(setup.activity("chat").unwrap(), Activity::Idle);
}

#[test]
fn a_process_exiting_mid_call_leaves_the_call_sealed_and_never_repeated() {
    const SCHEMA: &str = "SYZYGY_TEST_INTERRUPTED_TOOL_SCHEMA";
    const RECEIPT: &str = "SYZYGY_TEST_INTERRUPTED_TOOL_RECEIPT";
    if let (Ok(schema), Ok(receipt)) = (env::var(SCHEMA), env::var(RECEIPT)) {
        let write = move || {
            std::fs::write(&receipt, "done").unwrap();
            std::process::exit(47);
        };
        let worker = engine(log_in(&schema), |_| reply("r1", &["write"]), write);
        worker.turn("chat").unwrap();
        panic!("fixture should exit while running the call");
    }
    let schema = Schema::new();
    let directory = tempfile::tempdir().unwrap();
    let receipt = directory.path().join("external-receipt");
    let setup = engine(schema.log(), |_| reply("r1", &[]), never);
    setup
        .create_chat("chat", Metadata::new(), Map::new())
        .unwrap();
    setup
        .send("chat", "turn", "write one receipt", Value::Null)
        .unwrap();
    drop(setup);
    let status = Command::new(env::current_exe().unwrap())
        .args([
            "--exact",
            "a_process_exiting_mid_call_leaves_the_call_sealed_and_never_repeated",
        ])
        .env(SCHEMA, &schema.name)
        .env(RECEIPT, &receipt)
        .output()
        .unwrap();
    assert_eq!(
        status.status.code(),
        Some(47),
        "{}",
        String::from_utf8_lossy(&status.stderr)
    );
    let follow_up = |history: &[ModelItem]| {
        let Some(ModelItem::Assistant { results, .. }) = history.get(1) else {
            panic!("unexpected history {history:?}");
        };
        assert!(results[0].output.error, "an interrupted call failed");
        assert!(results[0].output.to_text().contains("interrupted"));
        reply("r2", &[])
    };
    let resumed = engine(schema.log(), follow_up, never);
    assert_eq!(resumed.activity("chat").unwrap(), Activity::InFlight);
    let outcome = ran(resumed.turn("chat").unwrap());
    assert!(outcome.recovered);
    assert_eq!((outcome.calls, outcome.requests), (0, 0));
    assert_eq!(std::fs::read_to_string(&receipt).unwrap(), "done");
    assert_eq!(
        result(&resumed, "result:write")["failure"]["certainty"],
        "unknown_outcome"
    );
    assert_eq!(resumed.activity("chat").unwrap(), Activity::Idle);
    resumed
        .send("chat", "turn-2", "Did it work?", Value::Null)
        .unwrap();
    assert_eq!(ran(resumed.turn("chat").unwrap()).ended, Ended::Idle);
}
