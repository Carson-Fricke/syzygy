//! What a store keeps between handles and processes, and when a process dies.

use std::{
    process::Child,
    sync::{Arc, Barrier},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use serde_json::{Value, json};

use super::{WORKSPACE, conversation, created, message, write};
use crate::{Hold, Log, LogError, NewEntry, Query};

/// Longer than any store takes to notice that a holder died.
const PATIENCE: Duration = Duration::from_secs(90);
const CRASH_KEY: &str = "conformance-crash";
const LEFT: &str = "crash-left";
const RIGHT: &str = "crash-right";

/// Guarantees between handles on one store, as separate processes have. Each
/// call of `open` returns another handle on the same store.
pub fn check_shared_log(open: &dyn Fn() -> Arc<dyn Log>) {
    handles_read_each_other(open);
    concurrent_appends_get_gapless_positions(open);
    one_writer_expecting_a_position_lands(open);
    competing_creations_see_each_other(open);
    holds_exclude_other_handles(open);
    watches_report_other_handles(open);
}

fn handles_read_each_other(open: &dyn Fn() -> Arc<dyn Log>) {
    let (first, second) = (open(), open());
    let start = [created(None), message("a", "a")];
    first
        .append(WORKSPACE, &[write("handles", Some(0), &start)])
        .unwrap();
    assert_eq!(conversation(&*second, WORKSPACE, "handles").len(), 2);
    let next = [message("b", "b").answering("a")];
    second
        .append(WORKSPACE, &[write("handles", Some(2), &next)])
        .unwrap();
    let joined = first
        .append(WORKSPACE, &[write("handles", Some(2), &next)])
        .unwrap();
    assert!(!joined[0].new, "a retry on another handle joins");
    let entries = conversation(&*first, WORKSPACE, "handles");
    assert_eq!(entries, conversation(&*second, WORKSPACE, "handles"));
    assert_eq!(
        first.revision(WORKSPACE, "handles").unwrap(),
        second.revision(WORKSPACE, "handles").unwrap()
    );
    drop((first, second));

    let (reopened, other) = (open(), open());
    assert_eq!(conversation(&*reopened, WORKSPACE, "handles"), entries);
    reopened.remove(WORKSPACE, &["handles"]).unwrap();
    assert_eq!(other.revision(WORKSPACE, "handles").unwrap(), None);
    assert!(conversation(&*other, WORKSPACE, "handles").is_empty());
    assert!(matches!(
        other.append(
            WORKSPACE,
            &[write("handles", None, &[message("late", "late")])]
        ),
        Err(LogError::Missing(_))
    ));
}

fn concurrent_appends_get_gapless_positions(open: &dyn Fn() -> Arc<dyn Log>) {
    open()
        .append(WORKSPACE, &[write("gapless", Some(0), &[created(None)])])
        .unwrap();
    let writers: Vec<_> = (0..4)
        .map(|writer| {
            let log = open();
            thread::spawn(move || {
                for index in 0..25 {
                    let entry = [message(&format!("{writer}-{index}"), "x")];
                    log.append(WORKSPACE, &[write("gapless", None, &entry)])
                        .unwrap();
                }
            })
        })
        .collect();
    for writer in writers {
        writer.join().unwrap();
    }
    let positions: Vec<_> = conversation(&*open(), WORKSPACE, "gapless")
        .into_iter()
        .map(|entry| entry.position)
        .collect();
    assert_eq!(positions, (1..=101).collect::<Vec<_>>());
}

fn one_writer_expecting_a_position_lands(open: &dyn Fn() -> Arc<dyn Log>) {
    open()
        .append(WORKSPACE, &[write("expecting", Some(0), &[created(None)])])
        .unwrap();
    let writers: Vec<_> = (0..6)
        .map(|writer| {
            let log = open();
            thread::spawn(move || {
                let entry = [message(&format!("reply-{writer}"), "x")];
                match log.append(WORKSPACE, &[write("expecting", Some(1), &entry)]) {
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
    assert_eq!(conversation(&*open(), WORKSPACE, "expecting").len(), 2);
}

/// Each creation depends on the other conversation being absent, so only one
/// can land.
fn competing_creations_see_each_other(open: &dyn Fn() -> Arc<dyn Log>) {
    let start = Barrier::new(2);
    let attempt = |log: &dyn Log, target, other| {
        start.wait();
        let created = [created(None)];
        match log.append(
            WORKSPACE,
            &[write(other, Some(0), &[]), write(target, Some(0), &created)],
        ) {
            Ok(appended) => appended[0].new,
            Err(LogError::Stale) => false,
            Err(error) => panic!("unexpected append failure: {error}"),
        }
    };
    let (first, second) = (open(), open());
    let landed = thread::scope(|scope| {
        let left = scope.spawn(|| attempt(&*first, "race-left", "race-right"));
        let right = attempt(&*second, "race-right", "race-left");
        [left.join().unwrap(), right]
    });
    assert_ne!(landed[0], landed[1]);
    for (name, landed) in ["race-left", "race-right"].into_iter().zip(landed) {
        assert_eq!(
            conversation(&*first, WORKSPACE, name).len(),
            usize::from(landed)
        );
    }
}

fn holds_exclude_other_handles(open: &dyn Fn() -> Arc<dyn Log>) {
    let (first, second) = (open(), open());
    let keys = ["shared-first".to_owned(), "shared-second".to_owned()];
    let held = first.hold_in(WORKSPACE, &keys[1]).unwrap().unwrap();
    assert!(second.hold_in(WORKSPACE, &keys[1]).unwrap().is_none());
    assert!(second.hold_many_in(WORKSPACE, &keys).unwrap().is_none());
    assert!(
        first.hold_in(WORKSPACE, &keys[0]).unwrap().is_some(),
        "no partial hold after contention"
    );
    drop(held);
    let mut taken = second.hold_in(WORKSPACE, &keys[1]).unwrap().unwrap();
    assert!(taken.alive());
    drop(second);
    assert!(
        first.hold_in(WORKSPACE, &keys[1]).unwrap().is_none(),
        "a hold outlives the handle it came from"
    );
}

fn watches_report_other_handles(open: &dyn Fn() -> Arc<dyn Log>) {
    let (first, second) = (open(), open());
    let mut watch = first.watch().unwrap();
    second
        .append(WORKSPACE, &[write("noticed", Some(0), &[created(None)])])
        .unwrap();
    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(10) {
        let changes = watch.wait(Duration::from_millis(100)).unwrap();
        if changes
            .iter()
            .any(|changed| changed.workspace == WORKSPACE && changed.conversation == "noticed")
        {
            return;
        }
    }
    panic!("the watch never reported another handle's append");
}

/// A hold that ended without being dropped can no longer write. `lose` ends
/// the hold on a key the way the store loses one, such as closing its
/// connection or letting its lease expire. A store whose holds last as long
/// as their process has nothing to check here.
pub fn check_lost_hold(log: &dyn Log, lose: &dyn Fn(&str)) {
    const KEY: &str = "conformance-lost";
    let mut lost = log.hold_in(WORKSPACE, KEY).unwrap().unwrap();
    assert!(lost.alive());
    lose(KEY);
    let mut taken = retake(log, KEY);
    let start = [created(None)];
    let writes = [write("after-loss", Some(0), &start)];
    assert!(matches!(
        log.append_held(WORKSPACE, &writes, &mut lost),
        Err(LogError::Lost)
    ));
    assert!(matches!(
        log.append_relaxed(WORKSPACE, &writes, &mut lost),
        Err(LogError::Lost)
    ));
    assert!(conversation(log, WORKSPACE, "after-loss").is_empty());
    assert!(
        log.append_held(WORKSPACE, &writes, &mut taken).unwrap()[0].new,
        "the new holder writes"
    );
    assert!(!lost.alive(), "a hold knows that it was lost");
    drop(lost);
    assert!(taken.alive(), "dropping a lost hold leaves its successor's");
}

/// Processes killed at any moment leave whole appends and free holds.
/// `start` starts a process that opens the same store and calls
/// `write_until_killed`. A handle that stays open and one opened afterwards
/// must both agree with what landed.
pub fn check_crash(open: &dyn Fn() -> Arc<dyn Log>, start: &dyn Fn() -> Child, rounds: u32) {
    let log = open();
    log.append(
        WORKSPACE,
        &[
            write(LEFT, Some(0), &[created(None)]),
            write(RIGHT, Some(0), &[created(None)]),
        ],
    )
    .unwrap();
    for round in 0..rounds {
        let before = newest(&*log);
        let mut child = start();
        let started = Instant::now();
        while newest(&*log) < before + 2 {
            assert!(
                child.try_wait().unwrap().is_none(),
                "the writer ended early"
            );
            assert!(started.elapsed() < PATIENCE, "the writer never wrote");
            thread::sleep(Duration::from_millis(2));
        }
        assert!(
            log.hold_in(WORKSPACE, CRASH_KEY).unwrap().is_none(),
            "a live writer keeps its hold"
        );
        thread::sleep(Duration::from_micros(u64::from(round) * 7919 % 23_000));
        child.kill().unwrap();
        child.wait().unwrap();

        // Alternate which handle settles what the writer left.
        let reopened = (round % 2 == 0).then(open);
        whole_appends(&*log);
        let mut hold = retake(&*log, CRASH_KEY);
        let entries = [
            pair("left-1", round, "checked"),
            pair("left-2", round, "checked"),
        ];
        let other = [pair("right", round, "checked")];
        log.append_held(
            WORKSPACE,
            &[write(LEFT, None, &entries), write(RIGHT, None, &other)],
            &mut hold,
        )
        .unwrap();
        for log in [Some(Arc::clone(&log)), reopened, Some(open())]
            .into_iter()
            .flatten()
        {
            whole_appends(&*log);
        }
    }
}

/// The process `check_crash` kills: takes a hold, then appends to two
/// conversations at once until it dies.
pub fn write_until_killed(log: &dyn Log) -> ! {
    let mut hold = retake(log, CRASH_KEY);
    let run = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    for n in 0..=u32::MAX {
        // Vary the size, so a kill can cut an entry short.
        let text = "x".repeat(n as usize % 5 * 9000);
        let left = [
            pair(&format!("{run}-left-1"), n, &text),
            pair(&format!("{run}-left-2"), n, &text),
        ];
        let right = [pair(&format!("{run}-right"), n, &text)];
        let writes = [write(LEFT, None, &left), write(RIGHT, None, &right)];
        if n % 3 == 0 {
            log.append_relaxed(WORKSPACE, &writes, &mut hold).unwrap();
        } else {
            log.append_held(WORKSPACE, &writes, &mut hold).unwrap();
        }
    }
    unreachable!("the test kills this process")
}

fn pair(id: &str, n: u32, text: &str) -> NewEntry {
    NewEntry::new(format!("{id}-{n}"), "pair", json!([n, text])).with("n", n.to_string())
}

fn newest(log: &dyn Log) -> u64 {
    log.revision(WORKSPACE, LEFT).unwrap().unwrap().position
}

/// Two entries on the left for each one on the right, with the same body.
fn whole_appends(log: &dyn Log) {
    let bodies = |name| -> Vec<Value> {
        log.read(&Query::conversation(WORKSPACE, name).kinds(&["pair"]))
            .unwrap()
            .into_iter()
            .map(|entry| entry.body)
            .collect()
    };
    let (left, right) = (bodies(LEFT), bodies(RIGHT));
    let expected: Vec<_> = right
        .iter()
        .flat_map(|body| [body.clone(), body.clone()])
        .collect();
    assert!(left == expected, "part of an append is visible");
    let entries = conversation(log, WORKSPACE, LEFT);
    assert!(
        entries
            .iter()
            .map(|entry| entry.position)
            .eq(1..=entries.len() as u64),
        "positions have no gaps"
    );
}

fn retake(log: &dyn Log, key: &str) -> Hold {
    let started = Instant::now();
    loop {
        if let Some(hold) = log.hold_in(WORKSPACE, key).unwrap() {
            return hold;
        }
        assert!(started.elapsed() < PATIENCE, "a lost hold was never freed");
        thread::sleep(Duration::from_millis(5));
    }
}
