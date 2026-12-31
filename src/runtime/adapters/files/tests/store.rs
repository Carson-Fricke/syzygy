//! The file log and file store keep every guarantee, between handles and
//! when a process is killed.

mod folder;

use std::{
    env, fs,
    process::{Command, Stdio},
    sync::Arc,
    time::Instant,
};

use folder::folder;
use serde_json::{Value, json};
use syzygy_adapter_files::{FileLog, LocalFiles};
use syzygy_runtime_storage::{
    FileStore, Log, Metadata, NewEntry, Query, Upload, Write,
    conformance::{check_crash, check_files, check_log, check_shared_log, write_until_killed},
    file_hash,
};

#[test]
fn file_log_keeps_the_log_guarantees() {
    let folder = folder();
    check_log(&FileLog::open(folder.path(), "conformance").unwrap());
}

#[test]
fn file_log_keeps_the_guarantees_between_handles() {
    let folder = folder();
    check_shared_log(&|| Arc::new(FileLog::open(folder.path(), "other").unwrap()));
}

#[test]
fn a_killed_process_leaves_whole_appends_and_free_holds() {
    const FOLDER: &str = "SYZYGY_TEST_KILLED_WRITER_FOLDER";
    let open = |folder: &std::path::Path| FileLog::open(folder, "conformance").unwrap();
    if let Some(folder) = env::var_os(FOLDER) {
        write_until_killed(&open(folder.as_ref()));
    }
    let folder = folder();
    let writer = || {
        Command::new(env::current_exe().unwrap())
            .args([
                "--exact",
                "a_killed_process_leaves_whole_appends_and_free_holds",
            ])
            .env(FOLDER, folder.path())
            .stdout(Stdio::null())
            .spawn()
            .unwrap()
    };
    check_crash(&|| Arc::new(open(folder.path())), &writer, 40);
    // Only the gate is left once every hold is released.
    drop(open(folder.path()));
    let locks: Vec<_> = fs::read_dir(folder.path().join(".store/locks"))
        .unwrap()
        .map(|name| name.unwrap().file_name())
        .collect();
    assert_eq!(locks, ["@gate"]);
}

#[test]
fn conversations_are_readable_files() {
    let folder = folder();
    let log = FileLog::open(folder.path(), "home").unwrap();
    let start = NewEntry::conversation(Some("root"), Metadata::new()).with("kind", "chat");
    let entries = [
        start,
        NewEntry::new("hello", "message", json!({"text": "Hi\nthere"})),
    ];
    for workspace in ["home", "Elsewhere"] {
        log.append(
            workspace,
            &[Write {
                conversation: "syzygy:one",
                after: Some(0),
                entries: &entries,
            }],
        )
        .unwrap();
    }
    let text = fs::read_to_string(folder.path().join("syzygy%3Aone.jsonl")).unwrap();
    let lines: Vec<Value> = text
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(
        lines,
        [
            json!({
                "position": 1, "commit": 1, "workspace": "home", "conversation": "syzygy:one",
                "id": "syzygy.conversation", "kind": "syzygy.conversation",
                "metadata": {"kind": "chat"}, "with": [["syzygy:one", 2]],
                "body": {"parent": "root"},
            }),
            json!({
                "position": 2, "commit": 1, "id": "hello", "kind": "message",
                "body": {"text": "Hi\nthere"},
            }),
        ]
    );
    let other = folder.path().join("@%45lsewhere/syzygy%3Aone.jsonl");
    assert!(other.is_file());
}

#[test]
fn local_files_keep_the_file_store_guarantees() {
    let folder = folder();
    check_files(&LocalFiles::open(folder.path(), "conformance").unwrap());
}

#[test]
fn stored_files_are_plain_and_survive_reopening() {
    let folder = folder();
    let bytes = b"\x89PNG plain bytes";
    let hash = file_hash(bytes);
    let upload = Upload {
        id: "file-1".into(),
        expires: Some(5),
    };
    {
        let files = LocalFiles::open(folder.path(), "home").unwrap();
        files.put("home", &hash, bytes).unwrap();
        files.record_upload("home", &hash, "a", &upload).unwrap();
    }
    assert_eq!(fs::read(folder.path().join(&hash)).unwrap(), bytes);
    let files = LocalFiles::open(folder.path(), "home").unwrap();
    assert_eq!(files.get("home", &hash).unwrap().unwrap(), bytes);
    assert_eq!(files.upload("home", &hash, "a").unwrap(), Some(upload));
    // A name that is not a hash is never a path.
    fs::write(folder.path().join("private"), "x").unwrap();
    assert_eq!(files.get("home", "private").unwrap(), None);
    files.remove("home", &["private", "../private"]).unwrap();
    assert!(folder.path().join("private").exists());
}

#[test]
#[ignore = "local file store performance probe"]
fn perf_probe() {
    let folder = folder();
    let log = FileLog::open(folder.path(), "home").unwrap();
    let mut hold = log.hold("writer").unwrap().unwrap();
    let chats: Vec<_> = (0..30).map(|n| format!("chat-{n}")).collect();
    for conversation in &chats {
        let entries = [NewEntry::conversation(None, Metadata::new())];
        let write = Write {
            conversation,
            after: None,
            entries: &entries,
        };
        log.append("home", &[write]).unwrap();
    }
    for relaxed in [false, true] {
        let mut times: Vec<_> = (0..200)
            .map(|n| {
                let entries = [NewEntry::new(
                    format!("{relaxed}-{n}"),
                    "output",
                    json!({"text": "x".repeat(3900)}),
                )];
                let write = [Write {
                    conversation: &chats[0],
                    after: None,
                    entries: &entries,
                }];
                let started = Instant::now();
                if relaxed {
                    log.append_relaxed("home", &write, &mut hold).unwrap();
                } else {
                    log.append("home", &write).unwrap();
                }
                started.elapsed()
            })
            .collect();
        times.sort();
        println!("PERF append relaxed={relaxed} median {:?}", times[100]);
    }
    for (n, conversation) in chats.iter().cycle().take(480).enumerate() {
        let entries: Vec<_> = (0..100)
            .map(|i| {
                NewEntry::new(
                    format!("bulk-{n}-{i}"),
                    "output",
                    json!({"text": "y".repeat(3700)}),
                )
                .with("invocation", "01a2c836-1cd5-7043-b2bf-f135764474d9")
            })
            .collect();
        let write = Write {
            conversation,
            after: None,
            entries: &entries,
        };
        log.append("home", &[write]).unwrap();
    }
    let timed = |what: &str, run: &dyn Fn() -> usize| {
        let started = Instant::now();
        let count = run();
        println!("PERF {what}: {count} in {:?}", started.elapsed());
    };
    let rows = |log: &FileLog, query: &Query<'_>| log.read(query).unwrap().len();
    timed("open", &|| {
        FileLog::open(folder.path(), "home").unwrap();
        1
    });
    timed("read one chat", &|| {
        rows(&log, &Query::conversation("home", &chats[1]))
    });
    timed("list chats", &|| {
        let kinds = [syzygy_runtime_storage::CONVERSATION];
        rows(&log, &Query::workspace("home").kinds(&kinds))
    });
    timed("find by metadata", &|| {
        rows(&log, &Query::workspace("home").metadata(&[("job", "none")]))
    });
    timed("unanswered in the workspace", &|| {
        let kinds = ["call"];
        rows(
            &log,
            &Query::workspace("home").kinds(&kinds).unanswered(&[]),
        )
    });
    fs::remove_file(folder.path().join(".store/index.jsonl")).unwrap();
    timed("rebuild the index", &|| {
        FileLog::open(folder.path(), "home").unwrap();
        1
    });
}
