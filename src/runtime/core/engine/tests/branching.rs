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
