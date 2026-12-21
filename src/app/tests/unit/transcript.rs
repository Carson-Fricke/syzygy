use super::*;
use crate::{
    chats::{Chats, Finish},
    support::{self, Gate, Script, Seen, Step},
};
use runtime::{
    contracts::model::ProviderError,
    engine::{Action, Control},
};
use serde_json::Value;
use std::{
    fs,
    panic::{AssertUnwindSafe, catch_unwind},
    sync::Arc,
    thread,
};
use tempfile::{TempDir, tempdir};

struct Fixture {
    _workspace: TempDir,
    chats: Arc<Chats>,
    binding: crate::Session,
    script: Arc<Script>,
}

fn fixture() -> Fixture {
    let workspace = tempdir().unwrap();
    let root = workspace.path().canonicalize().unwrap();
    fs::write(root.join("main.rs"), "fn main() {}").unwrap();
    let chats = Arc::new(support::chats());
    let binding = support::binding(&root);
    chats.create("chat", &binding).unwrap();
    Fixture {
        _workspace: workspace,
        chats,
        binding,
        script: Arc::new(Script::default()),
    }
}

impl Fixture {
    fn drive(&self, id: &str, text: &str) -> Finish {
        let seen = Arc::new(Seen::default());
        let run = support::run(&self.binding, &self.script, &seen, false);
        let input = Some((id.to_owned(), text.to_owned()));
        self.chats.drive("chat", run, input).unwrap()
    }

    fn events(&self) -> Vec<Event> {
        self.chats.events("chat", 0).unwrap()
    }
}

fn labels(turn: &Turn) -> Vec<&str> {
    turn.work.iter().map(|work| work.label.as_str()).collect()
}

#[test]
fn only_the_final_reply_folds_the_turn_and_replay_keeps_its_work() {
    let f = fixture();
    f.script.reply(
        "r1",
        "Reading the entry point.",
        &[("c1", "Read", r#"{"file_path":"main.rs"}"#)],
    );
    f.script.reply("r2", "The entry point is empty.", &[]);
    assert_eq!(f.drive("first", "Read main.rs"), Finish::Done);
    let events = f.events();
    let last = events
        .iter()
        .rposition(|event| event.fact.message().is_some())
        .unwrap();

    let mut transcript = Transcript::default();
    for event in &events[..last] {
        transcript.apply(event);
    }
    let turn = &transcript.turns[0];
    assert!(turn.expanded);
    assert!(turn.summary.is_none());
    assert_eq!(
        labels(turn),
        [
            "Assistant",
            "Requested Read · c1",
            "Started c1",
            "Result · c1"
        ]
    );
    assert_eq!(turn.work[1].text, r#"{"file_path":"main.rs"}"#);
    assert!(turn.work[3].text.contains("fn main() {}"));
    transcript.streaming().unwrap().partial = "The entry".into();
    for event in &events[last..] {
        transcript.apply(event);
    }
    let counts = transcript.usage.breakdown(0);
    assert!(counts[2] > 0 && counts[3] > 0 && counts[4] > 0);
    for event in &events {
        transcript.apply(event);
    }
    assert_eq!(transcript.usage.breakdown(0), counts);
    let turn = &mut transcript.turns[0];
    assert!(!turn.expanded);
    assert!(turn.partial.is_empty());
    assert_eq!(turn.summary.as_deref(), Some("The entry point is empty."));
    assert_eq!(turn.ending, None);
    turn.expanded = true;

    // A refresh or a later turn must preserve manual disclosure.
    for event in &events {
        transcript.apply(event);
    }
    f.script.reply("r3", "Nothing else.", &[]);
    assert_eq!(f.drive("second", "What next?"), Finish::Done);
    for event in f.chats.events("chat", transcript.position).unwrap() {
        transcript.apply(&event);
    }
    assert!(transcript.turns[0].expanded);
    assert_eq!(
        transcript.turns[1].summary.as_deref(),
        Some("Nothing else.")
    );

    let mut reopened = Transcript::default();
    for event in f.events() {
        reopened.apply(&event);
    }
    assert!(!reopened.turns[0].expanded);
    assert_eq!(reopened.turns[0].work.len(), 4);
    assert_eq!(reopened.turns.len(), 2);
}

#[test]
fn a_stopped_turn_folds_to_its_streamed_text() {
    let f = fixture();
    let gate = Gate::new();
    f.script.then(vec![
        Step::Text("It starts"),
        Step::Gate(Arc::clone(&gate)),
        Step::Complete(support::reply("r1", "It starts here", &[])),
    ]);
    let driving = {
        let (chats, binding, script) = (
            Arc::clone(&f.chats),
            f.binding.clone(),
            Arc::clone(&f.script),
        );
        thread::spawn(move || {
            let seen = Arc::new(Seen::default());
            let run = support::run(&binding, &script, &seen, false);
            chats.drive("chat", run, Some(("turn".into(), "Explain".into())))
        })
    };
    gate.reached();
    let mut transcript = Transcript::default();
    for event in f.events() {
        transcript.apply(&event);
    }
    let turn = transcript.streaming().unwrap();
    turn.partial = "It starts".into();
    turn.thinking = "Reading".into();
    f.chats
        .engine()
        .control("chat", Control::new(Action::Stop))
        .unwrap();
    gate.open();
    assert_eq!(driving.join().unwrap().unwrap(), Finish::Done);
    for event in f.chats.events("chat", transcript.position).unwrap() {
        transcript.apply(&event);
    }
    let turn = &transcript.turns[0];
    assert_eq!(turn.ending, Some("Stopped"));
    assert_eq!(turn.summary.as_deref(), Some("It starts here"));
    assert!(turn.partial.is_empty() && turn.thinking.is_empty());
    assert!(!turn.expanded);
}

#[test]
fn steering_ends_the_running_turn_and_the_reply_answers_the_new_one() {
    let f = fixture();
    let gate = Gate::new();
    f.script.then(vec![
        Step::Text("Partial "),
        Step::Gate(Arc::clone(&gate)),
        Step::Complete(support::reply("r1", "Partial answer", &[])),
    ]);
    f.script.reply("r2", "Answering both.", &[]);
    let driving = {
        let (chats, binding, script) = (
            Arc::clone(&f.chats),
            f.binding.clone(),
            Arc::clone(&f.script),
        );
        thread::spawn(move || {
            let seen = Arc::new(Seen::default());
            let run = support::run(&binding, &script, &seen, false);
            chats.drive("chat", run, Some(("first".into(), "First question".into())))
        })
    };
    gate.reached();
    f.chats
        .engine()
        .send("chat", "second", "Actually, this", Value::Null)
        .unwrap();
    // Snapshot the live turn, then release the provider before replaying it.
    // Cold tokenizer initialization can outlast the engine's steering poll.
    let streaming = f.events();
    gate.open();
    let mut transcript = Transcript::default();
    for event in streaming {
        transcript.apply(&event);
    }
    // Output still streaming belongs to the request the first turn started.
    assert_eq!(transcript.streaming().unwrap().id, "first");
    assert_eq!(driving.join().unwrap().unwrap(), Finish::Done);
    for event in f.chats.events("chat", transcript.position).unwrap() {
        transcript.apply(&event);
    }
    let [first, second] = &transcript.turns[..] else {
        panic!("expected two turns");
    };
    assert_eq!(
        (first.ending, first.summary.as_deref()),
        (Some("Stopped"), Some("Partial answer"))
    );
    assert_eq!(
        (second.ending, second.summary.as_deref()),
        (None, Some("Answering both."))
    );
    assert_eq!(transcript.streaming().unwrap().id, "second");
}

#[test]
fn filtered_turns_are_closed_with_or_without_partial_text() {
    let f = fixture();
    for (id, partial) in [("first", "A fragment"), ("second", "")] {
        let mut steps = Vec::new();
        if !partial.is_empty() {
            steps.push(Step::Text(partial));
        }
        steps.push(Step::Refuse(ProviderError::filtered(
            "Generation withheld.",
        )));
        f.script.then(steps);
        assert!(matches!(f.drive(id, "Question"), Finish::Blocked(_)));
    }
    let mut transcript = Transcript::default();
    for event in f.events() {
        transcript.apply(&event);
    }
    assert!(transcript.retry.is_none());
    assert_eq!(transcript.turns.len(), 2);
    for (turn, partial) in transcript.turns.iter().zip(["A fragment", ""]) {
        assert_eq!(turn.ending, Some("Filtered"));
        assert_eq!(turn.summary.as_deref(), Some(partial));
    }
}

#[test]
fn a_truncated_turn_keeps_the_fragment_separate_from_the_final_answer() {
    let f = fixture();
    f.script.then(vec![
        Step::Text("Fragment"),
        Step::Refuse(ProviderError::truncated("Output limit")),
    ]);
    f.script.reply("r2", "Done.", &[]);
    assert_eq!(f.drive("first", "Question"), Finish::Done);
    let mut transcript = Transcript::default();
    for event in f.events() {
        transcript.apply(&event);
    }
    let turn = &transcript.turns[0];
    assert!(transcript.retry.is_none());
    assert_eq!(turn.summary.as_deref(), Some("Done."));
    assert_eq!(turn.work[0].text, "Fragment");
    assert!(turn.work[0].label.contains("output limit"));
}

#[test]
fn a_turn_a_stopped_process_cut_off_ends_as_interrupted() {
    let f = fixture();
    f.script.then(vec![Step::Text("Half an ans"), Step::Panic]);
    let crashed = catch_unwind(AssertUnwindSafe(|| f.drive("first", "Question")));
    assert!(crashed.is_err());
    let seen = Arc::new(Seen::default());
    let run = support::run(&f.binding, &f.script, &seen, false);
    assert_eq!(f.chats.drive("chat", run, None).unwrap(), Finish::Done);
    let mut transcript = Transcript::default();
    for event in f.events() {
        transcript.apply(&event);
    }
    let turn = &transcript.turns[0];
    assert_eq!(turn.ending, Some("Interrupted"));
    assert_eq!(turn.summary.as_deref(), Some("Half an ans"));
    assert_eq!(labels(turn), ["Notice"]);
}

#[test]
fn a_settings_change_is_noted_after_the_turn_it_follows() {
    use runtime::engine::configuration::PermissionMode;
    let f = fixture();
    let home = support::home(f._workspace.path());
    let change = |edit| {
        let plan = crate::settings::plan(&f.chats, &home, "chat", vec![edit]).unwrap();
        plan.unwrap().save(&f.chats, "chat").unwrap();
    };
    f.script.reply("r1", "Done.", &[]);
    f.script.reply("r2", "Done again.", &[]);
    f.drive("first", "One");
    change(crate::settings::Edit::Permissions(PermissionMode::ReadOnly));
    f.drive("second", "Two");
    let mut transcript = Transcript::default();
    for event in f.events() {
        transcript.apply(&event);
    }
    let notes = transcript.turns.iter().map(|turn| turn.notes.clone());
    assert_eq!(
        notes.collect::<Vec<_>>(),
        [vec!["Permissions: Ask → Read only".to_owned()], vec![]]
    );
}
