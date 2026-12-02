//! The turn engine over PostgreSQL survives lost acknowledgements, reopening,
//! competing sessions and a process exiting mid-tool, and never runs a
//! claimed call twice.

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

use serde_json::json;
use support::{Schema, log_in};
use syzygy_adapter_postgres::PostgresLog;
use syzygy_conversation::{
    Body, Capabilities, Error, Frame, FrameStream, Incoming, Item, Message, ModelItem, ModelReply,
    OutputDelta, Provider, ProviderError, RequestOptions, RunOutcome, Source, Status, Timeline,
    ToolCall, ToolInput, ToolOutput, TurnHost,
};
use syzygy_runtime_storage::{Appended, Entry, Hold, Log, LogError, NewEntry, Query, Watch, Write};

/// A scripted provider. Its replies go straight to the timeline's own checks.
struct Model<F>(F);

impl<F: Fn(&[ModelItem]) -> ModelReply + Send + Sync> Provider for Model<F> {
    fn connection(&self) -> &str {
        "scripted"
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities::default()
    }

    fn stream(
        &self,
        history: &[ModelItem],
        _: &RequestOptions,
    ) -> Result<FrameStream, ProviderError> {
        let reply = self.0(history);
        Ok(Box::new(std::iter::once(Ok(Frame::Completed(reply)))))
    }
}

/// A host that executes calls with a closure and ignores streamed output.
struct Tools<F>(F);

fn tools<F: FnMut(&ToolCall) -> Result<ToolOutput, String>>(execute: F) -> Tools<F> {
    Tools(execute)
}

impl<F: FnMut(&ToolCall) -> Result<ToolOutput, String>> TurnHost for Tools<F> {
    fn execute(&mut self, call: &ToolCall) -> Result<ToolOutput, String> {
        self.0(call)
    }

    fn output(&mut self, _: OutputDelta) {}
}

fn reply(id: &str, calls: &[&str]) -> ModelReply {
    ModelReply {
        id: id.to_owned(),
        text: format!("answer {id}"),
        calls: calls
            .iter()
            .map(|id| ToolCall {
                call_id: (*id).to_owned(),
                name: "read_file".into(),
                namespace: Some("workspace".into()),
                input: ToolInput::Function {
                    arguments: r#"{"path":"a.rs"}"#.into(),
                },
            })
            .collect(),
        replay: json!({"provider_evidence": id}),
    }
}

/// A store that commits an entry but loses the acknowledgement for each
/// entry `lost` picks.
struct LoseAck {
    inner: PostgresLog,
    lost: fn(&NewEntry) -> bool,
}

impl Log for LoseAck {
    fn append(&self, workspace: &str, writes: &[Write<'_>]) -> Result<Vec<Appended>, LogError> {
        let appended = self.inner.append(workspace, writes)?;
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

    fn read(&self, query: &Query<'_>) -> Result<Vec<Entry>, LogError> {
        self.inner.read(query)
    }

    fn hold(&self, key: &str) -> Result<Option<Hold>, LogError> {
        self.inner.hold(key)
    }

    fn watch(&self) -> Result<Box<dyn Watch>, LogError> {
        self.inner.watch()
    }

    fn remove(&self, workspace: &str, conversations: &[&str]) -> Result<(), LogError> {
        self.inner.remove(workspace, conversations)
    }
}

#[test]
fn lost_input_acknowledgement_joins_one_durable_runnable_record_after_reopen() {
    let schema = Schema::new();
    let mut first = Timeline::new(LoseAck {
        inner: schema.log(),
        lost: |entry| entry.id == "turn-1",
    });
    first.bind("chat", &json!({"workspace":"project"})).unwrap();
    assert!(matches!(
        first.start("chat", "turn-1", "hello"),
        Err(Error::Store(_))
    ));
    drop(first);
    let mut reopened = Timeline::new(schema.log());
    assert_eq!(reopened.status("chat").unwrap(), Status::Runnable);
    assert_eq!(reopened.start("chat", "turn-1", "hello").unwrap(), 3);
    assert!(matches!(
        reopened.start("chat", "turn-1", "different"),
        Err(Error::Conflict)
    ));
    assert!(matches!(
        reopened.bind("chat", &json!({"workspace":"different"})),
        Err(Error::Conflict)
    ));
    let page = reopened.records("chat", 2, 20).unwrap();
    assert_eq!(page.len(), 1);
    assert!(matches!(
        &page[0].item,
        Item::Message(Message {
            body: Body::Incoming(Incoming { source: Source::Operator, text, .. }),
            ..
        }) if text == "hello"
    ));
}

#[test]
fn unknown_claim_stops_dispatch_until_explicit_reconciliation_and_survives_reopen() {
    let schema = Schema::new();
    let mut timeline = Timeline::new(LoseAck {
        inner: schema.log(),
        lost: |entry| entry.id.starts_with("started:"),
    });
    timeline.start("chat", "turn-1", "do two things").unwrap();
    let provider = Model(|_: &[ModelItem]| reply("r1", &["c1", "c2"]));
    assert!(matches!(
        timeline.run(
            "chat",
            &provider,
            &RequestOptions::default(),
            &mut tools(|_| panic!("claim acknowledgement was lost"))
        ),
        Err(Error::Store(_))
    ));
    drop(timeline);
    let mut reopened = Timeline::new(schema.log());
    assert_eq!(
        reopened.status("chat").unwrap(),
        Status::Uncertain {
            call_id: "c1".into()
        }
    );
    assert_eq!(
        reopened
            .run(
                "chat",
                &provider,
                &RequestOptions::default(),
                &mut tools(|_| panic!("cannot repeat tool"))
            )
            .unwrap(),
        RunOutcome::Uncertain {
            call_id: "c1".into()
        }
    );
    assert!(
        reopened
            .resolve("chat", "c2", ToolOutput::Text("wrong call".into()))
            .is_err()
    );
    let outcome = ToolOutput::Text("verified first result".into());
    reopened.resolve("chat", "c1", outcome.clone()).unwrap();
    reopened.resolve("chat", "c1", outcome.clone()).unwrap();
    assert!(matches!(
        reopened.resolve("chat", "c1", ToolOutput::Text("changed".into())),
        Err(Error::Conflict)
    ));
    let follow_up = Model(|history: &[ModelItem]| {
        let [
            ModelItem::User(_),
            ModelItem::Assistant {
                reply: saved,
                results,
            },
        ] = history
        else {
            panic!("unexpected history");
        };
        assert_eq!(saved.replay, json!({"provider_evidence":"r1"}));
        assert_eq!(results[0].call_id, "c1");
        assert_eq!(results[0].output, outcome);
        assert_eq!(results[1].call_id, "c2");
        reply("r2", &[])
    });
    let result = reopened
        .run(
            "chat",
            &follow_up,
            &RequestOptions::default(),
            &mut tools(|call| {
                assert_eq!(call.call_id, "c2");
                Ok(ToolOutput::Text("second result".into()))
            }),
        )
        .unwrap();
    assert_eq!(result, RunOutcome::Complete);
    drop(reopened);
    let mut final_open = Timeline::new(schema.log());
    assert_eq!(final_open.status("chat").unwrap(), Status::Complete);
    assert_eq!(final_open.chats().unwrap(), vec!["chat"]);
    final_open.start("chat", "turn-2", "what next?").unwrap();
    let last = Model(|history: &[ModelItem]| {
        assert!(matches!(
            history,
            [
                ModelItem::User(_),
                ModelItem::Assistant { .. },
                ModelItem::Assistant { .. },
                ModelItem::User(_)
            ]
        ));
        reply("r3", &["new", "c1"])
    });
    assert!(matches!(
        final_open.run(
            "chat",
            &last,
            &RequestOptions::default(),
            &mut tools(|_| panic!("all calls must be validated first"))
        ),
        Err(Error::Invalid(_))
    ));
    assert_eq!(final_open.status("chat").unwrap(), Status::Runnable);
}

#[test]
fn competing_sessions_never_run_the_same_call_twice() {
    let schema = Schema::new();
    let mut timeline = Timeline::new(schema.log());
    timeline.start("chat", "turn", "please run").unwrap();
    let effects = Arc::new(AtomicUsize::new(0));
    let workers: Vec<_> = (0..2)
        .map(|_| {
            let mut worker = Timeline::new(schema.log());
            let effects = effects.clone();
            thread::spawn(move || {
                let provider = Model(|history: &[ModelItem]| {
                    if matches!(history.last(), Some(ModelItem::User(_))) {
                        reply("r1", &["call"])
                    } else {
                        reply("r2", &[])
                    }
                });
                let outcome = worker.run(
                    "chat",
                    &provider,
                    &RequestOptions::default(),
                    &mut tools(|_| {
                        effects.fetch_add(1, Ordering::SeqCst);
                        thread::sleep(Duration::from_millis(50));
                        Ok(ToolOutput::Text("ok".into()))
                    }),
                );
                // The other session either finds the turn done, loses the race to
                // write, or finds the winner's claim still running.
                match outcome {
                    Ok(RunOutcome::Complete) => true,
                    Err(Error::Conflict) | Ok(RunOutcome::Uncertain { .. }) => false,
                    other => panic!("unexpected worker result {other:?}"),
                }
            })
        })
        .collect();
    let finished: Vec<bool> = workers
        .into_iter()
        .map(|worker| worker.join().unwrap())
        .collect();
    assert!(finished.contains(&true));
    assert_eq!(effects.load(Ordering::SeqCst), 1);
    assert_eq!(timeline.status("chat").unwrap(), Status::Complete);
}

#[test]
fn process_exit_after_an_external_effect_preserves_the_claim() {
    const SCHEMA: &str = "SYZYGY_TEST_INTERRUPTED_TOOL_SCHEMA";
    const RECEIPT: &str = "SYZYGY_TEST_INTERRUPTED_TOOL_RECEIPT";
    if let (Ok(schema), Ok(receipt)) = (env::var(SCHEMA), env::var(RECEIPT)) {
        let mut worker = Timeline::new(log_in(&schema));
        let provider = Model(|_: &[ModelItem]| reply("r1", &["write"]));
        worker
            .run(
                "chat",
                &provider,
                &RequestOptions::default(),
                &mut tools(|_| {
                    std::fs::write(&receipt, "done").unwrap();
                    std::process::exit(47);
                }),
            )
            .unwrap();
        panic!("fixture should exit while executing the tool");
    }
    let schema = Schema::new();
    let directory = tempfile::tempdir().unwrap();
    let receipt = directory.path().join("external-receipt");
    let mut timeline = Timeline::new(schema.log());
    timeline.start("chat", "turn", "write one receipt").unwrap();
    drop(timeline);
    let status = Command::new(env::current_exe().unwrap())
        .args([
            "--exact",
            "process_exit_after_an_external_effect_preserves_the_claim",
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
    let mut resumed = Timeline::new(schema.log());
    let provider = Model(|_: &[ModelItem]| reply("r2", &[]));
    assert_eq!(
        resumed
            .run(
                "chat",
                &provider,
                &RequestOptions::default(),
                &mut tools(|_| panic!("must not repeat"))
            )
            .unwrap(),
        RunOutcome::Uncertain {
            call_id: "write".into()
        }
    );
    let receipt = std::fs::read_to_string(&receipt).unwrap();
    resumed
        .resolve("chat", "write", ToolOutput::Text(receipt))
        .unwrap();
    assert_eq!(
        resumed
            .run(
                "chat",
                &provider,
                &RequestOptions::default(),
                &mut tools(|_| panic!("already complete"))
            )
            .unwrap(),
        RunOutcome::Complete
    );
}
