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
