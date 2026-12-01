//! The PostgreSQL log keeps every conversation-log guarantee, numbers
//! concurrent appends without gaps, lets exactly one of several writers that
//! expect the same last entry land, and stores any JSON text. Each test runs
//! in a schema of its own inside the test database.

mod support;

use std::thread;

use serde_json::json;
use support::Schema;
use syzygy_runtime_storage::{ConversationLog, LogError, NewEntry, conformance::check_log};

#[test]
fn postgres_log_keeps_the_conversation_log_guarantees() {
    let schema = Schema::new();
    check_log(&mut schema.log(), "chat");
}

#[test]
fn concurrent_appends_get_gapless_sequences() {
    let schema = Schema::new();
    let writers: Vec<_> = (0..4)
        .map(|writer| {
            let mut log = schema.log();
            thread::spawn(move || {
                for index in 0..25 {
                    let id = format!("{writer}-{index}");
                    let body = json!({"writer":writer,"index":index});
                    let entry = NewEntry {
                        id: &id,
                        kind: "message",
                        body: &body,
                    };
                    log.append("chat", None, entry).unwrap();
                }
            })
        })
        .collect();
    for writer in writers {
        writer.join().unwrap();
    }
    let entries = schema.log().read_after("chat", 0, 1000).unwrap();
    let sequences: Vec<u64> = entries.iter().map(|entry| entry.sequence).collect();
    assert_eq!(sequences, (1..=100).collect::<Vec<u64>>());
}

#[test]
fn only_one_writer_expecting_the_same_last_entry_lands() {
    let schema = Schema::new();
    let writers: Vec<_> = (0..8)
        .map(|writer| {
            let mut log = schema.log();
            thread::spawn(move || {
                let id = format!("reply-{writer}");
                let body = json!({"writer":writer});
                let entry = NewEntry {
                    id: &id,
                    kind: "message",
                    body: &body,
                };
                match log.append("chat", Some(0), entry) {
                    Ok(appended) => appended.new,
                    Err(LogError::Stale) => false,
                    Err(error) => panic!("unexpected append failure: {error}"),
                }
            })
        })
        .collect();
    let landed = writers
        .into_iter()
        .map(|writer| writer.join().unwrap())
        .filter(|landed| *landed)
        .count();
    assert_eq!(landed, 1);
    assert_eq!(schema.log().read_after("chat", 0, 10).unwrap().len(), 1);
}

#[test]
fn bodies_with_nul_escapes_and_any_key_order_round_trip() {
    let schema = Schema::new();
    let mut log = schema.log();
    let body = json!({"z":"a\u{0}b","a":[1.5, -2, 18446744073709551615u64]});
    let entry = NewEntry {
        id: "binary",
        kind: "message",
        body: &body,
    };
    assert!(log.append("chat", None, entry).unwrap().new);
    assert!(!log.append("chat", None, entry).unwrap().new);
    assert_eq!(log.read_after("chat", 0, 10).unwrap()[0].body, body);
}
