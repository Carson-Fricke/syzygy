//! The in-memory log keeps every guarantee a log must keep, and its holds
//! and watches work across threads.

use std::{sync::Arc, thread, time::Duration};

use syzygy_runtime_storage::{
    Log, MemoryFiles, MemoryLog, Metadata, NewEntry, Query, Write,
    conformance::{check_files, check_log},
};

#[test]
fn memory_log_keeps_the_log_guarantees() {
    check_log(&MemoryLog::default());
}

#[test]
fn memory_files_keep_the_file_store_guarantees() {
    check_files(&MemoryFiles::default());
}

#[test]
fn concurrent_appends_get_gapless_positions() {
    let log = Arc::new(MemoryLog::default());
    log.append(
        "workspace",
        &[Write {
            conversation: "chat",
            after: None,
            entries: &[NewEntry::conversation(None, Metadata::new())],
        }],
    )
    .unwrap();
    let writers: Vec<_> = (0..4)
        .map(|writer| {
            let log = Arc::clone(&log);
            thread::spawn(move || {
                for index in 0..25 {
                    let entry = NewEntry::new(
                        format!("{writer}-{index}"),
                        "message",
                        serde_json::json!(index),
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
fn a_watch_wakes_when_another_thread_appends() {
    let log = Arc::new(MemoryLog::default());
    let mut watch = log.watch().unwrap();
    let writer = {
        let log = Arc::clone(&log);
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(50));
            log.append(
                "workspace",
                &[
                    Write {
                        conversation: "checked",
                        after: Some(0),
                        entries: &[],
                    },
                    Write {
                        conversation: "chat",
                        after: Some(0),
                        entries: &[NewEntry::conversation(None, Metadata::new())],
                    },
                ],
            )
            .unwrap();
        })
    };
    let changes = watch.wait(Duration::from_secs(5)).unwrap();
    writer.join().unwrap();
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].conversation, "chat");
}
