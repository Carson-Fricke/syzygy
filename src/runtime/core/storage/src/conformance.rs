//! The guarantees every conversation log must keep, as one check that an
//! adapter's tests can run against its own store.

use serde_json::{Value, json};

use crate::{Appended, ConversationLog, LogError, NewEntry};

fn entry<'a>(id: &'a str, body: &'a Value) -> NewEntry<'a> {
    NewEntry {
        id,
        kind: "message",
        body,
    }
}

fn landed(sequence: u64, new: bool) -> Appended {
    Appended { sequence, new }
}

/// Check numbering, retry joins, reuse rejection, the expected-position check
/// and reads on a conversation nobody else writes. Panics on the first broken
/// guarantee, so call it from a test.
pub fn check_log<L: ConversationLog>(log: &mut L, conversation: &str) {
    let one = json!({"text":"one"});
    let two = json!({"text":"two"});
    let three = json!({"text":"three"});

    assert_eq!(
        log.append(conversation, Some(0), entry("one", &one))
            .unwrap(),
        landed(1, true)
    );
    assert_eq!(
        log.append(conversation, Some(0), entry("one", &one))
            .unwrap(),
        landed(1, false),
        "an identical retry joins the first write even after the log moved on"
    );
    assert!(matches!(
        log.append(conversation, None, entry("one", &two)),
        Err(LogError::Reused)
    ));
    assert_eq!(
        log.append(conversation, Some(1), entry("two", &two))
            .unwrap(),
        landed(2, true)
    );
    assert!(matches!(
        log.append(conversation, Some(1), entry("three", &three)),
        Err(LogError::Stale)
    ));
    assert_eq!(
        log.append(conversation, None, entry("three", &three))
            .unwrap(),
        landed(3, true)
    );

    let all = log.read_after(conversation, 0, 10).unwrap();
    let ids: Vec<_> = all
        .iter()
        .map(|entry| (entry.sequence, entry.id.as_str()))
        .collect();
    assert_eq!(ids, [(1, "one"), (2, "two"), (3, "three")]);
    assert_eq!(all[1].body, two);
    assert_eq!(all[1].kind, "message");
    assert_eq!(log.read_after(conversation, 2, 10).unwrap().len(), 1);
    assert_eq!(log.read_after(conversation, 0, 2).unwrap().len(), 2);
    assert!(
        log.conversations()
            .unwrap()
            .iter()
            .any(|id| id == conversation)
    );
    assert!(log.read_after("missing", 0, 10).unwrap().is_empty());
}
