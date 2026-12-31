//! The guarantees every store keeps, as checks an adapter's tests run
//! against a fresh store. They panic on the first broken guarantee, so call
//! them from a test. `check_log` covers one handle, `check_shared_log`
//! several, `check_lost_hold` a hold that ends early and `check_crash` a
//! process that is killed.

mod processes;

pub use processes::{check_crash, check_lost_hold, check_shared_log, write_until_killed};

use std::time::Duration;

use serde_json::{Value, json};

use crate::{
    Appended, Entry, FileStore, Log, LogError, Metadata, NewEntry, Query, Upload, Write, file_hash,
};

const WORKSPACE: &str = "conformance";
const OTHER: &str = "conformance-other";

pub fn check_log(log: &dyn Log) {
    numbering_and_joins(log);
    conversations_start_with_their_first_entry(log);
    expected_positions(log);
    read_only_positions(log);
    appends_are_atomic(log);
    answers_name_earlier_entries(log);
    bodies_round_trip(log);
    queries_select_entries(log);
    holds_are_exclusive(log);
    holders_append(log);
    watches_report_changes(log);
    removal_deletes_conversations(log);
}

fn numbering_and_joins(log: &dyn Log) {
    let first = [created(None), message("one", "one")];
    assert_eq!(
        log.append(WORKSPACE, &[write("numbering", Some(0), &first)])
            .unwrap(),
        landed(&[(1, true), (2, true)])
    );
    let second = [message("two", "two")];
    assert_eq!(
        log.append(WORKSPACE, &[write("numbering", None, &second)])
            .unwrap(),
        landed(&[(3, true)])
    );
    assert_eq!(
        log.append(WORKSPACE, &[write("numbering", Some(0), &first)])
            .unwrap(),
        landed(&[(1, false), (2, false)]),
        "a retry joins the first attempt even after the conversation moved on"
    );
    assert!(matches!(
        log.append(
            WORKSPACE,
            &[write("numbering", None, &[message("one", "changed")])]
        ),
        Err(LogError::Reused)
    ));
    assert!(
        matches!(
            log.append(
                WORKSPACE,
                &[write(
                    "numbering",
                    None,
                    &[message("two", "two"), message("three", "three")]
                )]
            ),
            Err(LogError::Reused)
        ),
        "a write that repeats only some landed entries reuses their ids"
    );
    let entries = conversation(log, WORKSPACE, "numbering");
    let ids: Vec<_> = entries
        .iter()
        .map(|entry| (entry.position, entry.id.as_str()))
        .collect();
    assert_eq!(ids, [(1, crate::CONVERSATION), (2, "one"), (3, "two")]);
    assert_eq!(entries[1].body, json!({"text": "one"}));
    assert_eq!(entries[1].kind, "message");
    assert_eq!(entries[0].workspace, WORKSPACE);
    assert_eq!(entries[0].conversation, "numbering");
}

fn conversations_start_with_their_first_entry(log: &dyn Log) {
    assert!(matches!(
        log.append(WORKSPACE, &[write("missing", None, &[message("a", "a")])]),
        Err(LogError::Missing(id)) if id=="missing"
    ));
    assert!(matches!(
        log.append(
            WORKSPACE,
            &[write("late", None, &[message("a", "a"), created(None)])]
        ),
        Err(LogError::Invalid(_))
    ));
    let mut malformed = created(None);
    malformed.body = json!({"parent": "x", "extra": true});
    assert!(matches!(
        log.append(WORKSPACE, &[write("malformed", None, &[malformed])]),
        Err(LogError::Invalid(_))
    ));
    assert!(matches!(
        log.append(
            WORKSPACE,
            &[write("itself", None, &[created(Some("itself"))])]
        ),
        Err(LogError::Invalid(_))
    ));
    let labelled = [created(None).with("purpose", "ledger")];
    log.append(WORKSPACE, &[write("created", None, &labelled)])
        .unwrap();
    assert_eq!(
        log.append(WORKSPACE, &[write("created", None, &labelled)])
            .unwrap(),
        landed(&[(1, false)])
    );
    assert!(
        matches!(
            log.append(WORKSPACE, &[write("created", None, &[created(None)])]),
            Err(LogError::Reused)
        ),
        "a conversation is created once"
    );
    assert!(matches!(
        log.append("  ", &[write("blank", None, &[created(None)])]),
        Err(LogError::Invalid(_))
    ));
    let mut nul = created(None);
    nul.metadata.insert("key".into(), "a\0b".into());
    assert!(matches!(
        log.append(WORKSPACE, &[write("nul", None, &[nul])]),
        Err(LogError::Invalid(_))
    ));
}

fn expected_positions(log: &dyn Log) {
    log.append(
        WORKSPACE,
        &[write(
            "expected",
            Some(0),
            &[created(None), message("a", "a")],
        )],
    )
    .unwrap();
    assert!(matches!(
        log.append(
            WORKSPACE,
            &[write("expected", Some(1), &[message("b", "b")])]
        ),
        Err(LogError::Stale)
    ));
    assert_eq!(
        log.append(
            WORKSPACE,
            &[write("expected", Some(2), &[message("b", "b")])]
        )
        .unwrap(),
        landed(&[(3, true)])
    );
    assert!(
        matches!(
            log.append(
                WORKSPACE,
                &[write("expected", Some(2), &[message("c", "c")])]
            ),
            Err(LogError::Stale)
        ),
        "only one of two writers that read the same position lands"
    );
    assert!(matches!(
        log.append(WORKSPACE, &[write("fresh", Some(1), &[created(None)])]),
        Err(LogError::Stale)
    ));
}

fn read_only_positions(log: &dyn Log) {
    let source = "checked-source";
    let target = "checked-target";
    let absent = write(source, Some(0), &[]);
    assert!(matches!(
        log.append(WORKSPACE, &[write(source, None, &[])]),
        Err(LogError::Invalid(_))
    ));
    assert!(log.append(WORKSPACE, &[absent]).unwrap().is_empty());
    assert!(conversation(log, WORKSPACE, source).is_empty());
    log.append(WORKSPACE, &[write(source, Some(0), &[created(None)])])
        .unwrap();
    assert!(matches!(
        log.append(WORKSPACE, &[absent]),
        Err(LogError::Stale)
    ));

    let check = write(source, Some(1), &[]);
    let entries = [created(None), message("first", "first")];
    let create = write(target, Some(0), &entries);
    assert_eq!(
        log.append(WORKSPACE, &[check, create]).unwrap(),
        landed(&[(1, true), (2, true)])
    );
    assert_eq!(
        log.append(WORKSPACE, &[check, create]).unwrap(),
        landed(&[(1, false), (2, false)])
    );
    assert_eq!(conversation(log, WORKSPACE, source).len(), 1);
    assert!(matches!(
        log.append(
            WORKSPACE,
            &[check, create, write("mixed", Some(0), &[created(None)])]
        ),
        Err(LogError::Reused)
    ));
    assert!(conversation(log, WORKSPACE, "mixed").is_empty());

    log.append(
        WORKSPACE,
        &[write(source, Some(1), &[message("next", "next")])],
    )
    .unwrap();
    assert!(
        matches!(
            log.append(WORKSPACE, &[create, check]),
            Err(LogError::Stale)
        ),
        "joining a delivered entry still checks the read-only position"
    );
    assert!(matches!(
        log.append(
            WORKSPACE,
            &[write(target, Some(2), &[message("late", "late")]), check]
        ),
        Err(LogError::Stale)
    ));
    assert_eq!(conversation(log, WORKSPACE, target).len(), 2);
}

fn appends_are_atomic(log: &dyn Log) {
    log.append(
        WORKSPACE,
        &[
            write("atomic-a", None, &[created(None)]),
            write("atomic-b", None, &[created(None)]),
        ],
    )
    .unwrap();
    assert!(matches!(
        log.append(
            WORKSPACE,
            &[
                write("atomic-a", None, &[message("x", "x")]),
                write("atomic-b", Some(5), &[message("y", "y")]),
            ],
        ),
        Err(LogError::Stale)
    ));
    assert_eq!(
        conversation(log, WORKSPACE, "atomic-a").len(),
        1,
        "nothing of a failed append lands"
    );
    assert_eq!(
        log.append(
            WORKSPACE,
            &[
                write("atomic-a", Some(1), &[message("x", "x")]),
                write("atomic-b", Some(1), &[message("y", "y"), message("z", "z")]),
            ],
        )
        .unwrap(),
        landed(&[(2, true), (2, true), (3, true)])
    );
    assert!(matches!(
        log.append(
            WORKSPACE,
            &[
                write("atomic-a", None, &[message("p", "p")]),
                write("atomic-a", None, &[message("q", "q")]),
            ],
        ),
        Err(LogError::Invalid(_))
    ));
    assert!(matches!(
        log.append(
            WORKSPACE,
            &[write(
                "atomic-a",
                None,
                &[message("r", "r"), message("r", "s")]
            )]
        ),
        Err(LogError::Invalid(_))
    ));
}

fn answers_name_earlier_entries(log: &dyn Log) {
    log.append(
        WORKSPACE,
        &[write(
            "answers",
            None,
            &[created(None), message("request", "?")],
        )],
    )
    .unwrap();
    log.append(
        WORKSPACE,
        &[write(
            "answers",
            None,
            &[message("reply", "!").answering("request")],
        )],
    )
    .unwrap();
    assert!(matches!(
        log.append(
            WORKSPACE,
            &[write(
                "answers",
                None,
                &[message("stray", "?").answering("nowhere")]
            )]
        ),
        Err(LogError::Invalid(_))
    ));
    log.append(
        WORKSPACE,
        &[write(
            "answers",
            None,
            &[
                message("asked", "?"),
                message("told", "!").answering("asked"),
            ],
        )],
    )
    .unwrap();
    assert!(
        matches!(
            log.append(
                WORKSPACE,
                &[write(
                    "elsewhere",
                    None,
                    &[created(None), message("x", "?").answering("request")]
                )]
            ),
            Err(LogError::Invalid(_))
        ),
        "an entry answers only entries of its own conversation"
    );
}

fn bodies_round_trip(log: &dyn Log) {
    let body = json!({
        "z": "a\u{0}b\n\r\n\u{2028}\"\\ \u{1F600}",
        "a": [1.5, -2, 18446744073709551615u64, null, true, {}],
    });
    let entries = [
        created(None),
        NewEntry::new("any json", "message", body.clone()).with("a \"key\"", "a\nvalue"),
    ];
    let exact = write("Bodies: A/b?*", None, &entries);
    assert!(log.append(WORKSPACE, &[exact]).unwrap()[1].new);
    assert!(!log.append(WORKSPACE, &[exact]).unwrap()[1].new);
    let stored = conversation(log, WORKSPACE, "Bodies: A/b?*");
    assert_eq!(stored[1].body, body);
    assert!(stored[1].matches(&entries[1]));
    assert!(
        conversation(log, WORKSPACE, "bodies: a/b?*").is_empty(),
        "conversations that differ only by case are separate"
    );
}

fn queries_select_entries(log: &dyn Log) {
    let entries = [
        created(None),
        NewEntry::new("j1", "job.started", json!(1)).with("tool", "a"),
        NewEntry::new("j2", "job.started", json!(2)).with("tool", "b"),
        NewEntry::new("j3", "job.started", json!(3)).with("tool", "a"),
        NewEntry::new("f1", "job.finished", Value::Null).answering("j1"),
        NewEntry::new("n2", "note", Value::Null).answering("j2"),
    ];
    log.append(WORKSPACE, &[write("queries", None, &entries)])
        .unwrap();
    log.append(
        OTHER,
        &[write(
            "queries",
            None,
            &[created(None), NewEntry::new("j1", "job.started", json!(9))],
        )],
    )
    .unwrap();
    let ids = |query: Query<'_>| -> Vec<String> {
        log.read(&query)
            .unwrap()
            .into_iter()
            .map(|entry| entry.id)
            .collect()
    };
    let here = Query::conversation(WORKSPACE, "queries");
    let mut expected = log.read(&here).unwrap();
    for row in &mut expected {
        if row.kind == "job.started" {
            row.body = Value::Null;
        }
    }
    assert_eq!(
        log.read(&here.omit_bodies(&["job.started"])).unwrap(),
        expected
    );
    assert_eq!(log.read(&here).unwrap()[1].body, json!(1));
    let tip = log.revision(WORKSPACE, "queries").unwrap().unwrap();
    assert_eq!((tip.position, tip.id.as_str()), (6, "n2"));
    let latest = Query::everywhere()
        .kinds(&["job.started"])
        .ids(&["j1", "j2", "j3"])
        .per_conversation();
    assert_eq!(ids(latest), ["j1", "j1"]);
    assert_eq!(ids(latest.newest_first()), ["j1", "j3"]);
    assert_eq!(
        ids(latest.newest_first().omit_bodies(&["job.started"])),
        ["j1", "j3"]
    );
    assert_eq!(ids(latest.newest_first().limit(1)), ["j1"]);
    assert_eq!(ids(here.kinds(&["job.started"])), ["j1", "j2", "j3"]);
    assert_eq!(
        ids(here.kinds(&["job.started"]).unanswered(&[])),
        ["j3"],
        "any answer settles an entry"
    );
    assert_eq!(
        ids(here.kinds(&["job.started"]).unanswered(&["job.finished"])),
        ["j2", "j3"]
    );
    assert_eq!(ids(here.metadata(&[("tool", "a")])), ["j1", "j3"]);
    assert_eq!(
        ids(here.metadata(&[("tool", "a"), ("tool", "b")])),
        Vec::<String>::new()
    );
    assert_eq!(ids(here.ids(&["j2", "f1"])), ["j2", "f1"]);
    assert_eq!(ids(here.answering("j1")), ["f1"]);
    assert_eq!(ids(here.after(4)), ["f1", "n2"]);
    assert_eq!(ids(here.before(3)), [crate::CONVERSATION, "j1"]);
    assert_eq!(ids(here.newest_first().limit(2)), ["n2", "f1"]);
    assert_eq!(ids(here.after(2).before(5)), ["j2", "j3"]);
    assert_eq!(ids(Query::workspace(OTHER).kinds(&["job.started"])), ["j1"]);
    let everywhere: Vec<_> = log
        .read(&Query::everywhere().ids(&["j1"]).kinds(&["job.started"]))
        .unwrap()
        .into_iter()
        .map(|entry| (entry.workspace, entry.body))
        .collect();
    assert_eq!(
        everywhere,
        [
            (WORKSPACE.to_owned(), json!(1)),
            (OTHER.to_owned(), json!(9))
        ]
    );

    log.append(
        WORKSPACE,
        &[
            write("child-1", None, &[created(Some("queries"))]),
            write(
                "child-2",
                None,
                &[created(Some("queries")).with("purpose", "status")],
            ),
            write("orphan", None, &[created(None)]),
        ],
    )
    .unwrap();
    let children: Vec<_> = log
        .read(&Query::workspace(WORKSPACE).children_of("queries"))
        .unwrap()
        .into_iter()
        .map(|entry| {
            (
                entry.conversation.clone(),
                entry.parent().map(str::to_owned),
            )
        })
        .collect();
    assert_eq!(
        children,
        [
            ("child-1".to_owned(), Some("queries".to_owned())),
            ("child-2".to_owned(), Some("queries".to_owned())),
        ]
    );
    let ledgers: Vec<_> = log
        .read(
            &Query::workspace(WORKSPACE)
                .kinds(&[crate::CONVERSATION])
                .metadata(&[("purpose", "status")]),
        )
        .unwrap()
        .into_iter()
        .map(|entry| entry.conversation)
        .collect();
    assert_eq!(ledgers, ["child-2"]);
}

fn holds_are_exclusive(log: &dyn Log) {
    let mut held = log.hold("conformance-key").unwrap();
    assert!(held.as_mut().is_some_and(|held| held.alive()));
    assert!(log.hold("conformance-key").unwrap().is_none());
    assert!(log.hold("conformance-other-key").unwrap().is_some());
    drop(held);
    assert!(
        log.hold("conformance-key").unwrap().is_some(),
        "dropping a hold releases it"
    );
    assert!(matches!(log.hold(" "), Err(LogError::Invalid(_))));
    let keys = ["batch-first".to_owned(), "batch-second".to_owned()];
    let second = log.hold_in(WORKSPACE, &keys[1]).unwrap().unwrap();
    assert!(log.hold_many_in(WORKSPACE, &keys).unwrap().is_none());
    assert!(
        log.hold_in(WORKSPACE, &keys[0]).unwrap().is_some(),
        "no partial hold after contention"
    );
    drop(second);
    // PostgreSQL covers the entire set with a single session guard.
    let mut both = log.hold_many_in(WORKSPACE, &keys).unwrap().unwrap();
    assert!(!both.is_empty() && both.iter_mut().all(|guard| guard.alive()));
    for key in &keys {
        assert!(log.hold_in(WORKSPACE, key).unwrap().is_none());
    }
    drop(both);
    assert!(log.hold_many_in(WORKSPACE, &keys).unwrap().is_some());
}

fn holders_append(log: &dyn Log) {
    let mut hold = log
        .hold_in(WORKSPACE, "conformance-writer")
        .unwrap()
        .unwrap();
    let start = [created(None)];
    assert_eq!(
        log.append_held(WORKSPACE, &[write("held", Some(0), &start)], &mut hold)
            .unwrap(),
        landed(&[(1, true)])
    );
    let progress = [message("progress", "...")];
    let relaxed = [write("held", Some(1), &progress)];
    assert_eq!(
        log.append_relaxed(WORKSPACE, &relaxed, &mut hold).unwrap(),
        landed(&[(2, true)])
    );
    assert_eq!(
        log.append_relaxed(WORKSPACE, &relaxed, &mut hold).unwrap(),
        landed(&[(2, false)])
    );
    assert!(matches!(
        log.append_relaxed(
            WORKSPACE,
            &[write("held", Some(1), &[message("late", "late")])],
            &mut hold
        ),
        Err(LogError::Stale)
    ));
    log.append_held(
        WORKSPACE,
        &[write("held", Some(2), &[message("done", "done")])],
        &mut hold,
    )
    .unwrap();
    assert_eq!(conversation(log, WORKSPACE, "held").len(), 3);
}

fn watches_report_changes(log: &dyn Log) {
    let mut watch = log.watch().unwrap();
    log.append(WORKSPACE, &[write("watched", None, &[created(None)])])
        .unwrap();
    log.append(
        WORKSPACE,
        &[write("watched", None, &[message("seen", "seen")])],
    )
    .unwrap();
    // Other logs may share the notice channel, so wait for this change
    // rather than for the first one to arrive.
    let mut seen = false;
    for _ in 0..50 {
        let changes = watch.wait(Duration::from_millis(100)).unwrap();
        if changes
            .iter()
            .any(|changed| changed.workspace == WORKSPACE && changed.conversation == "watched")
        {
            seen = true;
            break;
        }
    }
    assert!(seen, "the watch never reported the appended conversation");
}

fn removal_deletes_conversations(log: &dyn Log) {
    log.append(
        WORKSPACE,
        &[
            write("gone", None, &[created(None), message("a", "a")]),
            write("kept", None, &[created(None)]),
        ],
    )
    .unwrap();
    let before = log.revision(WORKSPACE, "gone").unwrap();
    assert!(before.is_some());
    log.remove(WORKSPACE, &["gone"]).unwrap();
    assert!(conversation(log, WORKSPACE, "gone").is_empty());
    assert_eq!(log.revision(WORKSPACE, "gone").unwrap(), None);
    assert_eq!(conversation(log, WORKSPACE, "kept").len(), 1);
    assert!(
        matches!(
            log.append(WORKSPACE, &[write("gone", None, &[message("b", "b")])]),
            Err(LogError::Missing(id)) if id == "gone"
        ),
        "a removed conversation no longer exists"
    );
    // A store may refuse the id for good. One that takes it again must not
    // let the new conversation pass for the old one.
    let again = [created(None), message("a", "changed")];
    if log
        .append(WORKSPACE, &[write("gone", None, &again)])
        .is_ok()
    {
        let after = log.revision(WORKSPACE, "gone").unwrap();
        assert!(after.is_some());
        assert_ne!(before, after, "a replaced conversation has a new revision");
    }
}

fn created(parent: Option<&str>) -> NewEntry {
    NewEntry::conversation(parent, Metadata::new())
}

fn message(id: &str, text: &str) -> NewEntry {
    NewEntry::new(id, "message", json!({"text": text}))
}

fn write<'a>(conversation: &'a str, after: Option<u64>, entries: &'a [NewEntry]) -> Write<'a> {
    Write {
        conversation,
        after,
        entries,
    }
}

fn landed(positions: &[(u64, bool)]) -> Vec<Appended> {
    positions
        .iter()
        .map(|&(position, new)| Appended { position, new })
        .collect()
}

fn conversation(log: &dyn Log, workspace: &str, conversation: &str) -> Vec<Entry> {
    log.read(&Query::conversation(workspace, conversation))
        .unwrap()
}

/// The guarantees every file store keeps, against a fresh store.
pub fn check_files(files: &dyn FileStore) {
    let bytes = b"%PDF-1.7 conformance";
    let sha256 = file_hash(bytes);
    assert_eq!(files.get(WORKSPACE, &sha256).unwrap(), None);
    assert!(matches!(
        files.put(WORKSPACE, &file_hash(b"other"), bytes),
        Err(LogError::Invalid(_))
    ));
    assert!(matches!(
        files.record_upload(WORKSPACE, &sha256, "account", &upload("early", None)),
        Err(LogError::Invalid(_))
    ));
    files.put(WORKSPACE, &sha256, bytes).unwrap();
    files.put(WORKSPACE, &sha256, bytes).unwrap();
    assert_eq!(
        files.get(WORKSPACE, &sha256).unwrap().as_deref(),
        Some(&bytes[..])
    );
    // Workspaces keep their own files.
    assert_eq!(files.get(OTHER, &sha256).unwrap(), None);

    assert_eq!(files.upload(WORKSPACE, &sha256, "account").unwrap(), None);
    files
        .record_upload(WORKSPACE, &sha256, "account", &upload("first", Some(10)))
        .unwrap();
    files
        .record_upload(WORKSPACE, &sha256, "account", &upload("second", None))
        .unwrap();
    files
        .record_upload(WORKSPACE, &sha256, "elsewhere", &upload("third", Some(5)))
        .unwrap();
    assert_eq!(
        files.upload(WORKSPACE, &sha256, "account").unwrap(),
        Some(upload("second", None))
    );
    assert_eq!(
        files.upload(WORKSPACE, &sha256, "elsewhere").unwrap(),
        Some(upload("third", Some(5)))
    );

    files.put(OTHER, &sha256, bytes).unwrap();
    files.remove(WORKSPACE, &[&sha256, "absent"]).unwrap();
    assert_eq!(files.get(WORKSPACE, &sha256).unwrap(), None);
    assert_eq!(files.upload(WORKSPACE, &sha256, "account").unwrap(), None);
    assert!(files.get(OTHER, &sha256).unwrap().is_some());
    files.remove(OTHER, &[&sha256]).unwrap();
}

fn upload(id: &str, expires: Option<u64>) -> Upload {
    Upload {
        id: id.into(),
        expires,
    }
}
