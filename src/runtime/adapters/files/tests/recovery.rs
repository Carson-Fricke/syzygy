//! What the log makes of files that a crash, a power failure or another
//! program left in every state it must expect.

mod folder;

use std::{
    fs::{self, File, OpenOptions},
    io::{Seek, SeekFrom, Write as _},
    path::{Path, PathBuf},
    time::Duration,
};

use folder::folder;
use serde_json::json;
use syzygy_adapter_files::FileLog;
use syzygy_runtime_storage::{Entry, Log, LogError, Metadata, NewEntry, Query, Write};
use tempfile::TempDir;

const HOME: &str = "home";

struct Store(TempDir);

impl Store {
    /// Two conversations with one append that wrote to both.
    fn new() -> Self {
        let store = Self(folder());
        let log = store.open();
        for name in ["left", "right"] {
            append(&log, name, &[NewEntry::conversation(None, Metadata::new())]);
        }
        both(&log, "first");
        store
    }

    fn open(&self) -> FileLog {
        FileLog::open(self.0.path(), HOME).unwrap()
    }

    fn file(&self, name: &str) -> PathBuf {
        self.0.path().join(format!("{name}.jsonl"))
    }

    fn index(&self) -> PathBuf {
        self.0.path().join(".store/index.jsonl")
    }

    fn cut(&self) -> Vec<PathBuf> {
        let Ok(names) = fs::read_dir(self.0.path().join(".store/cut")) else {
            return Vec::new();
        };
        names.map(|name| name.unwrap().path()).collect()
    }
}

fn append(log: &FileLog, conversation: &str, entries: &[NewEntry]) {
    log.append(
        HOME,
        &[Write {
            conversation,
            after: None,
            entries,
        }],
    )
    .unwrap();
}

fn note(id: &str) -> NewEntry {
    NewEntry::new(id, "note", json!({"text": format!("the text of {id}")}))
}

/// One append with two entries on the left and one on the right.
fn both(log: &FileLog, id: &str) {
    let left = [note(&format!("{id}-1")), note(&format!("{id}-2"))];
    let right = [note(id)];
    log.append(
        HOME,
        &[
            Write {
                conversation: "left",
                after: None,
                entries: &left,
            },
            Write {
                conversation: "right",
                after: None,
                entries: &right,
            },
        ],
    )
    .unwrap();
}

fn ids(log: &FileLog, conversation: &str) -> Vec<String> {
    log.read(&Query::conversation(HOME, conversation))
        .unwrap()
        .into_iter()
        .skip(1)
        .map(|entry| entry.id)
        .collect()
}

fn everything(log: &FileLog) -> Vec<Entry> {
    log.read(&Query::everywhere()).unwrap()
}

fn length(path: &Path) -> u64 {
    fs::metadata(path).unwrap().len()
}

fn shorten(path: &Path, length: u64) {
    let file = OpenOptions::new().write(true).open(path).unwrap();
    file.set_len(length).unwrap();
}

#[test]
fn an_append_cut_short_anywhere_is_whole_or_absent() {
    // How much of the left file, the right file and the index was written:
    // nothing, half or all of what the append adds.
    let stages = [
        ([0, 0, 0], false),
        ([1, 0, 0], false),
        ([2, 0, 0], false),
        ([2, 1, 0], false),
        ([2, 2, 0], true),
        ([2, 2, 1], true),
        ([2, 2, 2], true),
    ];
    for (written, lands) in stages {
        for reopen in [false, true] {
            let store = Store::new();
            let open = store.open();
            let paths = [store.file("left"), store.file("right"), store.index()];
            let before = paths.each_ref().map(|path| length(path));
            both(&store.open(), "second");
            for ((path, before), part) in paths.iter().zip(before).zip(written) {
                shorten(path, before + (length(path) - before) * part / 2);
            }
            // The writer's note is still there, as after a kill.
            let names = json!([[HOME, "left"], [HOME, "right"]]);
            let lock = store.0.path().join(".store/write.lock");
            fs::write(lock, names.to_string()).unwrap();

            let log = if reopen { store.open() } else { open };
            // The next append may be to a conversation the dead writer never
            // touched, and must not hide what that writer left.
            append(
                &log,
                "unrelated",
                &[NewEntry::conversation(None, Metadata::new())],
            );
            both(&log, "third");
            let expected = |all: &[&str], with: &[&str]| -> Vec<String> {
                let second = if lands { with } else { &[] };
                [&all[..1], second, &all[1..]]
                    .concat()
                    .iter()
                    .map(|id| (*id).to_owned())
                    .collect()
            };
            let case = format!("{written:?}, reopened: {reopen}");
            assert_eq!(
                ids(&log, "right"),
                expected(&["first", "third"], &["second"]),
                "{case}"
            );
            let left: Vec<_> = ids(&log, "right")
                .iter()
                .flat_map(|id| [format!("{id}-1"), format!("{id}-2")])
                .collect();
            assert_eq!(ids(&log, "left"), left, "{case}");
            assert_eq!(everything(&log), everything(&store.open()), "{case}");
        }
    }
}

#[test]
fn the_index_can_be_rebuilt_from_the_conversations() {
    for damage in [
        "missing",
        "empty",
        "nonsense at the start",
        "nonsense inside",
    ] {
        let store = Store::new();
        let log = store.open();
        let elsewhere = [
            NewEntry::conversation(Some("left"), Metadata::new()).with("kind", "chat"),
            note("answered"),
            note("answer").answering("answered").with("key", "value"),
        ];
        let write = Write {
            conversation: "child",
            after: Some(0),
            entries: &elsewhere,
        };
        log.append("other place", &[write]).unwrap();
        both(&log, "second");
        // The last append also wrote to a conversation that is gone.
        log.remove(HOME, &["right"]).unwrap();
        let entries = everything(&log);
        let revision = log.revision(HOME, "left").unwrap();
        drop(log);

        let index = store.index();
        match damage {
            "missing" => fs::remove_file(&index).unwrap(),
            "empty" => shorten(&index, 0),
            _ => {
                let at = if damage == "nonsense inside" { 400 } else { 0 };
                let mut file = OpenOptions::new().write(true).open(&index).unwrap();
                file.seek(SeekFrom::Start(at)).unwrap();
                file.write_all(&[0; 64]).unwrap();
            }
        }
        let log = store.open();
        assert_eq!(everything(&log), entries, "{damage}");
        assert_eq!(log.revision(HOME, "left").unwrap(), revision, "{damage}");
        assert!(store.cut().is_empty());
        let unanswered = Query::everywhere().kinds(&["note"]).unanswered(&[]);
        assert_eq!(log.read(&unanswered).unwrap().len(), 5);
    }
}

#[test]
fn a_power_failure_loses_only_the_end_of_relaxed_output() {
    for zeros in [false, true] {
        let store = Store::new();
        let log = store.open();
        let mut hold = log.hold("turn").unwrap().unwrap();
        let mut ends = Vec::new();
        for id in ["output-1", "output-2", "output-3"] {
            let entries = [note(id)];
            let write = Write {
                conversation: "left",
                after: None,
                entries: &entries,
            };
            log.append_relaxed(HOME, &[write], &mut hold).unwrap();
            ends.push(length(&store.file("left")));
        }
        both(&log, "other");
        let path = store.file("left");
        if zeros {
            // The length reached the disk and the text did not.
            let mut file = OpenOptions::new().write(true).open(&path).unwrap();
            file.seek(SeekFrom::Start(ends[0])).unwrap();
            file.write_all(&vec![0; usize::try_from(ends[2] - ends[0]).unwrap()])
                .unwrap();
            file.set_len(ends[2]).unwrap();
        } else {
            shorten(&path, ends[1] - 10);
        }
        // The last durable append is undone too, so the index is ahead only
        // of what was relaxed.
        let index = fs::read_to_string(store.index()).unwrap();
        let kept = index.trim_end().rfind('\n').unwrap() + 1;
        shorten(&store.index(), kept as u64);
        shorten(&store.file("right"), {
            let text = fs::read_to_string(store.file("right")).unwrap();
            text.trim_end().rfind('\n').unwrap() as u64 + 1
        });
        drop((hold, log));

        let log = store.open();
        assert_eq!(ids(&log, "left"), ["first-1", "first-2", "output-1"]);
        assert_eq!(ids(&log, "right"), ["first"]);
        both(&log, "next");
        assert_eq!(everything(&log), everything(&store.open()));
        assert_eq!(ids(&log, "left").len(), 5);
    }
}

#[test]
fn a_file_edited_by_hand_is_read_again() {
    let store = Store::new();
    let open = store.open();
    let path = store.file("left");
    let text = fs::read_to_string(&path).unwrap();
    let longer = text.replace("the text of first-1", "a longer text of first-1");
    fs::write(&path, &longer).unwrap();
    for log in [open, store.open()] {
        let entries = log.read(&Query::conversation(HOME, "left")).unwrap();
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[1].body["text"], "a longer text of first-1");
        assert_eq!(entries[2].body["text"], "the text of first-2");
    }
    let log = store.open();
    both(&log, "second");
    assert!(store.cut().is_empty());

    // A line that is no longer an entry ends what can be read. The rest is
    // put aside, never destroyed.
    let text = fs::read_to_string(&path).unwrap();
    let broken = text.replacen("\"id\":\"first-2\"", "\"id\":first-2", 1);
    assert_ne!(text, broken);
    fs::write(&path, &broken).unwrap();
    both(&log, "third");
    assert_eq!(ids(&log, "left"), ["first-1", "third-1", "third-2"]);
    let cut = store.cut();
    assert_eq!(cut.len(), 1);
    let rest = broken
        .lines()
        .skip(2)
        .fold(String::new(), |rest, line| rest + line + "\n");
    assert_eq!(fs::read_to_string(&cut[0]).unwrap(), rest);
    assert_eq!(everything(&log), everything(&store.open()));

    // Removing the conversation removes what was cut from it.
    log.remove(HOME, &["left"]).unwrap();
    assert!(store.cut().is_empty());
}

#[test]
fn a_file_replaced_by_one_of_the_same_length_is_noticed() {
    let store = Store::new();
    let log = store.open();
    let path = store.file("left");
    // The log has the file open from writing and reading it.
    both(&log, "second");
    assert_eq!(ids(&log, "left").len(), 4);
    let text = fs::read_to_string(&path).unwrap();
    let saved = store.0.path().join("left.tmp");
    fs::write(
        &saved,
        text.replace("the text of first-1", "THE TEXT of first-1"),
    )
    .unwrap();
    fs::rename(&saved, &path).unwrap();
    // Appending to the file that was replaced would lose the entry.
    both(&log, "third");
    for log in [&log, &store.open()] {
        let entries = log.read(&Query::conversation(HOME, "left")).unwrap();
        assert_eq!(entries.len(), 7);
        assert_eq!(entries[1].body["text"], "THE TEXT of first-1");
        assert_eq!(entries[6].id, "third-2");
    }
}

#[test]
fn deleting_a_file_deletes_its_conversation() {
    let store = Store::new();
    let open = store.open();
    fs::remove_file(store.file("left")).unwrap();
    // A copy keeps the name of the conversation it was made from.
    fs::copy(store.file("right"), store.file("right - Copy")).unwrap();
    for log in [open, store.open()] {
        assert!(ids(&log, "left").is_empty());
        assert_eq!(log.revision(HOME, "left").unwrap(), None);
        assert_eq!(ids(&log, "right"), ["first"]);
        assert_eq!(everything(&log).len(), 2);
    }
    let log = store.open();
    let entries = [note("late")];
    let write = Write {
        conversation: "left",
        after: None,
        entries: &entries,
    };
    assert!(matches!(
        log.append(HOME, &[write]),
        Err(LogError::Missing(_))
    ));
    assert!(store.file("right - Copy").exists());
}

#[test]
fn an_interrupted_removal_finishes() {
    let store = Store::new();
    let open = store.open();
    let mut watch = open.watch().unwrap();
    let removing = json!([[HOME, "left"], [HOME, "right"]]).to_string();
    fs::write(store.0.path().join(".store/removing.json"), removing).unwrap();
    let log = store.open();
    assert!(everything(&log).is_empty());
    assert!(!store.file("left").exists() && !store.file("right").exists());
    assert!(!store.0.path().join(".store/removing.json").exists());
    let changed = watch.wait(Duration::from_secs(5)).unwrap();
    assert_eq!(changed.len(), 2);
    assert!(everything(&open).is_empty());

    append(
        &log,
        "left",
        &[NewEntry::conversation(None, Metadata::new())],
    );
    assert_eq!(everything(&open).len(), 1);
}

#[cfg(windows)]
#[test]
fn a_file_another_program_keeps_open_is_removed_later() {
    use std::os::windows::fs::OpenOptionsExt;
    let store = Store::new();
    let log = store.open();
    // Share reading and writing, but not deletion.
    let other = OpenOptions::new()
        .read(true)
        .share_mode(3)
        .open(store.file("left"))
        .unwrap();
    assert!(log.remove(HOME, &["left", "right"]).is_err());
    for log in [&log, &store.open()] {
        assert!(everything(log).is_empty());
    }
    let start = [NewEntry::conversation(None, Metadata::new())];
    let again = |conversation| Write {
        conversation,
        after: Some(0),
        entries: &start,
    };
    assert!(log.append(HOME, &[again("left")]).is_err());
    log.append(HOME, &[again("right")]).unwrap();
    drop(other);
    log.append(HOME, &[again("left")]).unwrap();
    assert_eq!(everything(&log).len(), 2);
    assert_eq!(everything(&log), everything(&store.open()));
}

#[test]
fn a_store_in_another_format_is_left_alone() {
    let store = Store::new();
    fs::write(store.0.path().join(".store/format"), "2").unwrap();
    let before = fs::read(store.file("left")).unwrap();
    let Err(error) = FileLog::open(store.0.path(), HOME) else {
        panic!("another format was opened");
    };
    assert!(error.to_string().contains("another storage format"));
    assert_eq!(fs::read(store.file("left")).unwrap(), before);
    drop(File::open(store.index()).unwrap());
}
