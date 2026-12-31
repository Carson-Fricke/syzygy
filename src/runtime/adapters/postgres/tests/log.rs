//! The PostgreSQL log keeps every store guarantee between connections and
//! when a process is killed, and a hold ends with its connection. Each test
//! runs in a schema of its own inside the test database.

mod support;

use std::{
    env,
    process::{Command, Stdio},
    sync::Arc,
    time::Duration,
};

use postgres::{Client, NoTls};
use serde_json::json;
use sha2::{Digest, Sha256};
use support::{Schema, database_url, log_in};
use syzygy_runtime_storage::{
    Log, Metadata, NewEntry, Write,
    conformance::{
        check_crash, check_files, check_log, check_lost_hold, check_shared_log, write_until_killed,
    },
};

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
fn postgres_log_keeps_the_guarantees_between_connections() {
    let schema = Schema::new();
    check_shared_log(&|| Arc::new(schema.log()));
}

#[test]
fn a_position_check_announces_nothing() {
    let schema = Schema::new();
    let log = schema.log();
    let mut watch = log.watch().unwrap();
    let entries = [NewEntry::conversation(None, Metadata::new())];
    let write = |conversation, entries| Write {
        conversation,
        after: Some(0),
        entries,
    };
    log.append(
        &schema.name,
        &[write("checked", &[]), write("written", &entries)],
    )
    .unwrap();
    // Other tests can publish on the same channel.
    for _ in 0..50 {
        let changes = watch.wait(Duration::from_millis(100)).unwrap();
        let here: Vec<_> = changes
            .iter()
            .filter(|change| change.workspace == schema.name)
            .map(|change| change.conversation.as_str())
            .collect();
        if !here.is_empty() {
            assert_eq!(here, ["written"]);
            return;
        }
    }
    panic!("no notice for the append");
}

#[test]
fn a_hold_ends_when_its_connection_dies() {
    let schema = Schema::new();
    check_lost_hold(&schema.log(), &|key| {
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
    });
}

#[test]
fn a_killed_process_leaves_whole_appends_and_free_holds() {
    const SCHEMA: &str = "SYZYGY_TEST_KILLED_WRITER_SCHEMA";
    if let Ok(schema) = env::var(SCHEMA) {
        write_until_killed(&log_in(&schema));
    }
    let schema = Schema::new();
    let writer = || {
        Command::new(env::current_exe().unwrap())
            .args([
                "--exact",
                "a_killed_process_leaves_whole_appends_and_free_holds",
            ])
            .env(SCHEMA, &schema.name)
            .stdout(Stdio::null())
            .spawn()
            .unwrap()
    };
    check_crash(&|| Arc::new(schema.log()), &writer, 6);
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
