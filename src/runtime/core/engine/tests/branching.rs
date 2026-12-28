mod support;
use serde_json::Value;
use support::{Fixture, fixture, texts_of};
use syzygy_runtime_engine::{Activity, DurableCheckpoint, Parent, Window};

fn exchange(f: &Fixture, id: &str, text: &str, answer: &'static str) -> u64 {
    f.engine.send(id, text, text, Value::Null).unwrap();
    f.script.reply(answer, answer, &[]);
    f.turn(id);
    let transcript = f.engine.transcript(id).unwrap();
    transcript.turns.last().unwrap().end.unwrap().position + 1
}

#[test]
fn branching_is_a_bounded_read_and_never_schedules_inherited_work() {
    let f = fixture(std::sync::Arc::new(
        syzygy_runtime_storage::MemoryLog::default(),
    ));
    f.chat("a");
    let cut = exchange(&f, "a", "first", "original");
    let idle = f.engine.capabilities("a", cut).unwrap();
    assert!(idle.can_fork && idle.can_message && idle.can_configure);
    assert!(!idle.can_resume && !idle.can_stop);
    let at = f.engine.checkpoint("a", cut).unwrap();
    exchange(&f, "a", "second", "private");
    f.engine.fork(&at, "b").unwrap();
    f.engine.fork(&at, "b").unwrap();
    assert_eq!(f.engine.entries("b", Window::default()).unwrap().len(), 1);
    assert_eq!(f.engine.activity("b").unwrap(), Activity::Idle);
    assert_eq!(
        f.engine.conversation("b").unwrap().relationship().unwrap(),
        Some(Parent::Fork {
            conversation: "a".into(),
            through: cut
        })
    );
    let next = exchange(&f, "b", "follow", "different");
    let checkpoint = f.engine.checkpoint("b", next).unwrap();
    f.engine.fork(&checkpoint, "c").unwrap();
    assert_eq!(f.engine.tree("a").unwrap(), ["a", "b", "c"]);
    assert_eq!(f.engine.execution_tree("a").unwrap(), ["a"]);
    f.engine.cancel_tree("a").unwrap();
    exchange(&f, "c", "again", "done");
    let requests = f.script.requests();
    let text = texts_of(requests.last().unwrap()).join(" ");
    for expected in ["first", "original", "follow", "different", "again"] {
        assert!(text.contains(expected), "{text}")
    }
    assert!(!text.contains("private"));
    assert!(f.engine.delete_confirmed("a", &["a".into()]).is_err());
    f.engine.archive("a", true).unwrap();
    f.engine.archive("a", false).unwrap();
    f.engine.mark_deleted("a").unwrap();
    assert!(f.engine.chats().unwrap().is_empty());
    assert!(f.engine.fork(&checkpoint, "late").is_err());
    f.engine.resume_deletions().unwrap();
    for id in ["a", "b", "c"] {
        assert!(f.engine.conversation(id).is_err());
    }
}

#[test]
fn a_live_fork_keeps_the_update_and_prior_results_but_never_dispatches_its_calls() {
    use support::{Gate, Step, reply};
    use syzygy_runtime_contracts::model::ModelItem;
    use syzygy_runtime_engine::read::{Fact, Transcript};

    let f = fixture(std::sync::Arc::new(
        syzygy_runtime_storage::MemoryLog::default(),
    ));
    f.chat("source");
    f.script
        .reply("first", "", &[("before", "echo", r#"{"text":"evidence"}"#)]);
    f.script
        .reply("progress", "Checking **now**.", &[("after", "count", "{}")]);
    let gate = Gate::new();
    f.script.then(vec![
        Step::Gate(gate.clone()),
        Step::Complete(reply("answer", "Only in the source.", &[])),
    ]);
    f.engine
        .send("source", "ask", "Check this", Value::Null)
        .unwrap();
    let engine = f.engine.clone();
    let running = std::thread::spawn(move || engine.turn("source"));
    gate.reached();
    let live = f.engine.transcript("source").unwrap();
    assert!(live.turns[0].end.is_none());
    let update = live.turns[0].reply().unwrap();
    let cut = update.update_fork_position().unwrap();
    assert!(f.engine.capabilities("source", cut).unwrap().can_fork);
    for invalid in [
        live.calls[0].started.unwrap() - 1,
        cut - 1,
        live.calls[1].started.unwrap(),
        live.position,
    ] {
        assert!(
            f.engine.checkpoint("source", invalid).is_err(),
            "cut {invalid}"
        );
    }
    let at = f.engine.checkpoint("source", cut).unwrap();
    f.engine.fork(&at, "branch").unwrap();
    assert_eq!(f.engine.activity("branch").unwrap(), Activity::Idle);
    gate.open();
    running.join().unwrap().unwrap();

    let mut inherited = Transcript::default();
    for event in f
        .engine
        .inherited_events("branch")
        .unwrap()
        .into_iter()
        .flatten()
    {
        if let Fact::Reply(reply) = &event.fact
            && reply.text() == update.text()
        {
            assert!(reply.message.result("native").is_none());
            assert!(reply.message.result("calls").is_none());
        }
        inherited.apply(event);
    }
    assert_eq!(inherited.calls.len(), 1);
    assert_eq!(inherited.calls[0].id, "before");
    assert_eq!(inherited.turns[0].answer().unwrap().text(), update.text());
    assert_eq!(inherited.turns[0].end.unwrap().fork_position(), Some(cut));
    let next = exchange(&f, "branch", "What did you see?", "Branch answer.");
    let history = f.script.requests().pop().unwrap();
    assert!(
        history
            .iter()
            .any(|item| matches!(item, ModelItem::Assistant { results, .. } if results.len() == 1))
    );
    assert!(history.iter().any(
        |item| matches!(item, ModelItem::Assistant { reply, results, .. }
        if reply.text == update.text() && reply.calls.is_empty() && results.is_empty())
    ));
    assert!(!texts_of(&history).contains(&"Only in the source.".to_owned()));
    f.engine
        .fork(&f.engine.checkpoint("branch", next).unwrap(), "nested")
        .unwrap();
    exchange(&f, "nested", "Again?", "Yes.");
    assert_eq!(f.runs.load(std::sync::atomic::Ordering::SeqCst), 1);
    let source = f.engine.transcript("source").unwrap();
    assert_eq!(source.calls.len(), 2);
    assert_eq!(
        source.turns[0].answer().unwrap().text(),
        "Only in the source."
    );
}

#[test]
fn durable_state_survives_deletion_and_refuses_corruption_or_an_occupied_destination() {
    let f = fixture(std::sync::Arc::new(
        syzygy_runtime_storage::MemoryLog::default(),
    ));
    f.chat("source");
    f.engine
        .send("source", "ask", "first", Value::Null)
        .unwrap();
    assert!(f.engine.checkpoint("source", 2).is_err());
    f.script.reply("r1", "answer", &[]);
    f.turn("source");
    let saved = f.engine.durable_checkpoint(b"fixture".to_vec()).unwrap();
    let digest = saved.digest().unwrap();
    let bytes = saved.encode().unwrap();
    f.engine.delete("source").unwrap();
    assert!(DurableCheckpoint::decode(&bytes, "bad").is_err());
    let restored = DurableCheckpoint::decode(&bytes, &digest).unwrap();
    assert_eq!(restored.host(), b"fixture");
    let other = fixture(std::sync::Arc::new(
        syzygy_runtime_storage::MemoryLog::default(),
    ));
    other.engine.restore(&restored).unwrap();
    other.engine.restore(&restored).unwrap();
    exchange(&other, "source", "continue", "done");
    assert!(other.engine.restore(&restored).is_err());
    assert!(texts_of(&other.script.requests()[0]).contains(&"answer".into()));
}

// Run with --ignored --nocapture. No credentials, network or timing assertions.
#[test]
#[ignore = "long history performance probe"]
fn long_history_reads() {
    use std::{
        sync::{Arc, atomic::Ordering},
        time::Instant,
    };
    use syzygy_runtime_contracts::{
        MessageDirection,
        session::{MessageContent, SessionMessage},
    };
    use syzygy_runtime_engine::{Append, Delivery, sources};
    use syzygy_runtime_storage::{Log, Write};
    for n in [1_000, 10_000, 100_000] {
        let log = Arc::new(support::InterruptedLog::default());
        let f = fixture(log.clone());
        f.chat("a");
        exchange(&f, "a", "hello", "done");
        let content =
            Arc::new(MessageContent::new("context", sources::TOOL, None, None, vec![]).unwrap());
        for start in (0..n).step_by(1000) {
            let mut entries = Vec::new();
            for i in start..start + 1000 {
                let msg = SessionMessage::new(
                    format!("history-{i}"),
                    MessageDirection::Instruction,
                    content.clone(),
                    0,
                )
                .unwrap();
                entries.extend(
                    Append::delivery("a", &Delivery::new(msg, sources::TOOL))
                        .unwrap()
                        .entries,
                );
            }
            log.append(
                f.engine.workspace(),
                &[Write {
                    conversation: "a",
                    after: None,
                    entries: &entries,
                }],
            )
            .unwrap();
        }
        let cut = f
            .engine
            .entries(
                "a",
                Window {
                    newest_first: true,
                    limit: Some(1),
                    ..Default::default()
                },
            )
            .unwrap()[0]
            .position;
        let at = f.engine.checkpoint("a", cut).unwrap();
        f.engine.fork(&at, "b").unwrap();
        for chat in ["a", "b"] {
            for operation in ["status", "capabilities"] {
                let mut samples = vec![];
                for _ in 0..5 {
                    log.rows.store(0, Ordering::Relaxed);
                    let start = Instant::now();
                    if operation == "status" {
                        f.engine.status(chat).unwrap();
                    } else {
                        assert!(f.engine.capabilities(chat, 0).unwrap().can_message);
                    }
                    samples.push(start.elapsed());
                }
                samples.sort();
                println!(
                    "{n} {chat} {operation} median {:?} worst {:?} rows {}",
                    samples[2],
                    samples[4],
                    log.rows.load(Ordering::Relaxed)
                );
            }
        }
    }
}

#[test]
fn availability_is_bounded_until_the_next_append() {
    use std::sync::{Arc, atomic::Ordering};
    let log = Arc::new(support::InterruptedLog::default());
    let f = fixture(log.clone());
    f.chat("chat");
    exchange(&f, "chat", "hello", "reply");
    assert!(!f.engine.capabilities("chat", 0).unwrap().can_resume);
    log.rows.store(0, Ordering::Relaxed);
    assert!(!f.engine.capabilities("chat", 0).unwrap().can_resume);
    assert!(log.rows.load(Ordering::Relaxed) < 10);
    f.engine.send("chat", "next", "again", Value::Null).unwrap();
    assert!(f.engine.capabilities("chat", 0).unwrap().can_resume);
}

#[test]
#[ignore = "scripted activity performance probe"]
fn perf_probe_activity() {
    use std::{
        sync::{Arc, atomic::Ordering},
        time::Instant,
    };
    use syzygy_runtime_contracts::{
        MessageDirection,
        session::{MessageContent, SessionMessage},
    };
    use syzygy_runtime_engine::{Append, Delivery, sources};
    use syzygy_runtime_storage::{Log, Write};
    let log = Arc::new(support::InterruptedLog::default());
    let f = fixture(log.clone());
    f.chat("source");
    let content = Arc::new(
        MessageContent::new("a short instruction", sources::TOOL, None, None, vec![]).unwrap(),
    );
    let entries: Vec<_> = (0..4000)
        .flat_map(|i| {
            let msg = SessionMessage::new(
                format!("msg{i}"),
                MessageDirection::Instruction,
                content.clone(),
                0,
            )
            .unwrap();
            Append::delivery("source", &Delivery::new(msg, sources::TOOL))
                .unwrap()
                .entries
        })
        .collect();
    log.append(
        f.engine.workspace(),
        &[Write {
            conversation: "source",
            after: None,
            entries: &entries,
        }],
    )
    .unwrap();
    let cut = exchange(&f, "source", "hello", "complete");
    f.engine
        .fork(&f.engine.checkpoint("source", cut).unwrap(), "fork")
        .unwrap();
    for chat in ["source", "fork"] {
        let mut samples = Vec::new();
        for i in 0..11 {
            // Append a local event so a cache of just the last answer cannot pass.
            let msg = SessionMessage::new(
                format!("tail{i}"),
                MessageDirection::Instruction,
                content.clone(),
                0,
            )
            .unwrap();
            f.engine
                .deliver(chat, Delivery::new(msg, sources::TOOL))
                .unwrap();
            log.rows.store(0, Ordering::Relaxed);
            let now = Instant::now();
            assert_eq!(f.engine.activity(chat).unwrap(), Activity::Idle);
            samples.push(now.elapsed());
        }
        let cold = samples.remove(0);
        samples.sort();
        println!(
            "PERF activity {chat}, 4000 inherited or local messages, first {cold:?}, median after append {:?}, last rows {}",
            samples[5],
            log.rows.load(Ordering::Relaxed)
        );
    }
}

#[test]
fn projected_state_tracks_external_writes_and_recreated_streams() {
    use syzygy_runtime_storage::{Log, MemoryLog};
    let log = std::sync::Arc::new(MemoryLog::default());
    let reader = fixture(log.clone());
    let writer = fixture(log.clone());
    writer.chat("chat");
    assert_eq!(reader.engine.activity("chat").unwrap(), Activity::Idle);
    writer
        .engine
        .send("chat", "news", "hello", Value::Null)
        .unwrap();
    assert_eq!(reader.engine.activity("chat").unwrap(), Activity::Runnable);
    // Replace the stream even at the same positions and with the same ids.
    let workspace = writer.engine.workspace();
    let old = log.revision(workspace, "chat").unwrap().unwrap();
    log.remove(workspace, &["chat"]).unwrap();
    writer.chat("chat");
    writer
        .engine
        .send("chat", "news", "changed", Value::Null)
        .unwrap();
    let new = log.revision(workspace, "chat").unwrap().unwrap();
    assert_eq!((old.position, old.id), (new.position, new.id));
    assert_ne!(old.generation, new.generation);
    reader.script.reply("reply", "done", &[]);
    reader.turn("chat");
    let requests = format!("{:?}", reader.script.requests());
    assert!(requests.contains("changed"));
    assert!(!requests.contains("hello"));
}

#[test]
fn activity_folds_only_the_suffix_after_an_external_append() {
    use std::sync::{Arc, atomic::Ordering};
    let log = Arc::new(support::InterruptedLog::default());
    let f = fixture(log.clone());
    f.chat("chat");
    exchange(&f, "chat", "one", "done");
    assert_eq!(f.engine.activity("chat").unwrap(), Activity::Idle);
    f.engine.send("chat", "two", "two", Value::Null).unwrap();
    log.rows.store(0, Ordering::Relaxed);
    assert_eq!(f.engine.activity("chat").unwrap(), Activity::Runnable);
    assert!(log.rows.load(Ordering::Relaxed) <= 2);
}
