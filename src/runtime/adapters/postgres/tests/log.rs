//! The PostgreSQL log keeps every log guarantee, numbers concurrent appends
//! without gaps, lets exactly one of several writers that expect the same
//! newest position land, stores any JSON text, and releases a hold when its
//! holder's connection dies. Each test runs in a schema of its own inside the
//! test database.

mod support;

use std::{
    sync::{Arc, Barrier},
    thread,
    time::Duration,
};

use postgres::{Client, NoTls};
use serde_json::json;
use sha2::{Digest, Sha256};
use support::{Schema, database_url};
use syzygy_runtime_storage::{
    Log, LogError, Metadata, NewEntry, Query, Write,
    conformance::{check_files, check_log},
};
use uuid::Uuid;

fn create(log: &dyn Log, conversation: &str) {
    log.append(
        "workspace",
        &[Write {
            conversation,
            after: Some(0),
            entries: &[NewEntry::conversation(None, Metadata::new())],
        }],
    )
    .unwrap();
}

#[test]
fn postgres_log_keeps_the_log_guarantees() {
    let schema = Schema::new();
    check_log(&schema.log());
}

#[test]
fn postgres_files_keep_the_file_store_guarantees() {
    let schema = Schema::new();
    check_files(&schema.log().files());
}

#[test]
fn concurrent_appends_get_gapless_positions() {
    let schema = Schema::new();
    let log = Arc::new(schema.log());
    create(&*log, "chat");
    let writers: Vec<_> = (0..4)
        .map(|writer| {
            let log = Arc::clone(&log);
            thread::spawn(move || {
                for index in 0..25 {
                    let entry = NewEntry::new(
                        format!("{writer}-{index}"),
                        "message",
                        json!({"writer": writer, "index": index}),
                    );
                    log.append(
                        "workspace",
                        &[Write {
                            conversation: "chat",
                            after: None,
                            entries: &[entry],
                        }],
                    )
                    .unwrap();
                }
            })
        })
        .collect();
    for writer in writers {
        writer.join().unwrap();
    }
    let positions: Vec<_> = log
        .read(&Query::conversation("workspace", "chat"))
        .unwrap()
        .into_iter()
        .map(|entry| entry.position)
        .collect();
    assert_eq!(positions, (1..=101).collect::<Vec<_>>());
}

#[test]
fn exactly_one_writer_expecting_the_same_position_lands() {
    let schema = Schema::new();
    create(&schema.log(), "chat");
    let writers: Vec<_> = (0..6)
        .map(|writer| {
            let log = schema.log();
            thread::spawn(move || {
                let entry = NewEntry::new(format!("reply-{writer}"), "message", json!(writer));
                match log.append(
                    "workspace",
                    &[Write {
                        conversation: "chat",
                        after: Some(1),
                        entries: &[entry],
                    }],
                ) {
                    Ok(appended) => appended[0].new,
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
    assert_eq!(
        schema
            .log()
            .read(&Query::conversation("workspace", "chat"))
            .unwrap()
            .len(),
        2
    );
}

#[test]
fn competing_creations_cannot_both_observe_the_other_as_absent() {
    let schema = Schema::new();
    let log = schema.log();
    let mut watch = log.watch().unwrap();
    let start = Barrier::new(2);
    let winner = thread::scope(|scope| {
        let attempt = |target, other| {
            start.wait();
            let result = log.append(
                &schema.name,
                &[
                    Write {
                        conversation: other,
                        after: Some(0),
                        entries: &[],
                    },
                    Write {
                        conversation: target,
                        after: Some(0),
                        entries: &[NewEntry::conversation(None, Metadata::new())],
                    },
                ],
            );
            match result {
                Ok(appended) => {
                    assert_eq!(appended.len(), 1);
                    assert!(appended[0].new);
                    true
                }
                Err(LogError::Stale) => false,
                Err(error) => panic!("unexpected append failure: {error}"),
            }
        };
        let left = scope.spawn(move || attempt("left", "right"));
        let right = attempt("right", "left");
        let left = left.join().unwrap();
        assert_ne!(left, right);
        if left { "left" } else { "right" }
    });
    let rows = log.read(&Query::workspace(&schema.name)).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].conversation, winner);

    // Other tests can publish on the same channel. Only the changed
    // conversation in this workspace should be announced.
    for _ in 0..50 {
        let changes = watch.wait(Duration::from_millis(100)).unwrap();
        let here: Vec<_> = changes
            .iter()
            .filter(|change| change.workspace == schema.name)
            .map(|change| change.conversation.as_str())
            .collect();
        if !here.is_empty() {
            assert_eq!(here, [winner]);
            return;
        }
    }
    panic!("no notice for the winning append");
}

#[test]
fn bodies_with_nul_escapes_and_any_key_order_round_trip() {
    let schema = Schema::new();
    let log = schema.log();
    create(&log, "chat");
    let body = json!({"z": "a\u{0}b", "a": [1.5, -2, 18446744073709551615u64]});
    let entry = [NewEntry::new("binary", "message", body.clone())];
    let write = Write {
        conversation: "chat",
        after: None,
        entries: &entry,
    };
    assert!(log.append("workspace", &[write]).unwrap()[0].new);
    assert!(!log.append("workspace", &[write]).unwrap()[0].new);
    let stored = log
        .read(&Query::conversation("workspace", "chat").ids(&["binary"]))
        .unwrap();
    assert_eq!(stored[0].body, body);
}

#[test]
fn a_hold_ends_when_its_connection_dies() {
    let schema = Schema::new();
    let log = schema.log();
    let key = format!("work-{}", Uuid::new_v4().simple());
    let mut held = log.hold(&key).unwrap().expect("nobody holds a new key");
    assert!(held.alive());
    assert!(log.hold(&key).unwrap().is_none());

    // End the holder's session the way a vanished process would.
    let digest = Sha256::digest(format!("hold\0{}.syzygy_log\0{key}", schema.name).as_bytes());
    let lock = i64::from_be_bytes(digest[..8].try_into().unwrap());
    let mut admin = Client::connect(&database_url(), NoTls).unwrap();
    let ended: i64 = admin
        .query_one(
            "SELECT count(pg_terminate_backend(pid)) FROM pg_locks \
             WHERE locktype = 'advisory' AND granted AND objsubid = 1 \
             AND classid = $1 AND objid = $2",
            &[&((lock >> 32) as u32), &(lock as u32)],
        )
        .unwrap()
        .get(0);
    assert_eq!(ended, 1);

    let mut retaken = None;
    for _ in 0..100 {
        retaken = log.hold(&key).unwrap();
        if retaken.is_some() {
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    assert!(retaken.is_some(), "the hold ends with its connection");
    let writes = [Write {
        conversation: "chat",
        after: Some(0),
        entries: &[NewEntry::conversation(None, Metadata::new())],
    }];
    assert!(matches!(
        log.append_held("workspace", &writes, &mut held),
        Err(LogError::Lost)
    ));
    assert!(
        log.append_held("workspace", &writes, retaken.as_mut().unwrap())
            .unwrap()[0]
            .new
    );
    assert!(!held.alive(), "a hold knows its connection ended");
    drop(held);
}

#[test]
fn a_set_of_holds_releases_together_including_on_contention() {
    let schema = Schema::new();
    let log = schema.log();
    let keys: Vec<_> = (0..128).map(|n| format!("branch-{n}")).collect();
    let blocker = log.hold(&keys[8]).unwrap().unwrap();
    assert!(log.hold_many_in("workspace", &keys).unwrap().is_none());
    assert!(log.hold(&keys[0]).unwrap().is_some());
    drop(blocker);
    let mut group = log.hold_many_in("workspace", &keys).unwrap().unwrap();
    assert_eq!(group.len(), 1);
    assert!(group[0].alive());
    assert!(log.hold(&keys[127]).unwrap().is_none());
    drop(group);
    assert!(log.hold(&keys[127]).unwrap().is_some());
}

#[test]
#[ignore = "local postgres performance probe"]
fn perf_probe_append() {
    let schema = Schema::new();
    let log = schema.log();
    create(&log, "streaming");
    for width in [1, 8, 64] {
        let mut times = Vec::new();
        for n in 0..21 {
            let entries: Vec<_> = (0..width)
                .map(|i| {
                    NewEntry::new(
                        format!("{width}-{n}-{i}"),
                        "output",
                        json!({"text":"x".repeat(256)}),
                    )
                })
                .collect();
            let now = std::time::Instant::now();
            let landed = log
                .append(
                    "workspace",
                    &[Write {
                        conversation: "streaming",
                        after: None,
                        entries: &entries,
                    }],
                )
                .unwrap();
            times.push(now.elapsed());
            assert_eq!(landed.len(), width);
        }
        times.sort();
        println!(
            "PERF postgres {width} entries per append median {:?}",
            times[10]
        );
    }
}
