use super::*;
use serde_json::{Value, json};

fn record(sequence: u64, turn_id: &str, event: Value) -> Record {
    Record {
        sequence,
        turn_id: turn_id.into(),
        event: serde_json::from_value(event).unwrap(),
    }
}

#[test]
fn only_the_final_reply_folds_the_turn_and_replay_keeps_its_work() {
    let records = [
        record(1, "", json!({"type":"bound", "binding":{}})),
        record(2, "first", json!({"type":"user", "text":"Read main.rs"})),
        record(
            3,
            "first",
            json!({"type":"assistant","reply":{
            "id":"working", "text":"Reading the entry point.", "replay":{},
            "calls":[{"name":"read","call_id":"c1","namespace":"workspace",
                "input":{"kind":"function","arguments":"main.rs"}}]}}),
        ),
        record(4, "first", json!({"type":"tool_started","call_id":"c1"})),
        record(
            5,
            "first",
            json!({"type":"tool_finished","result":{"call_id":"c1","output":"fn main() {}"}}),
        ),
        record(
            6,
            "first",
            json!({"type":"assistant","reply":{"id":"final","text":"The entry point is empty.","replay":{},"calls":[]}}),
        ),
        record(7, "second", json!({"type":"user","text":"What next?"})),
    ];
    let mut transcript = Transcript::default();
    for r in &records[..5] {
        transcript.apply(r.clone());
    }
    assert!(transcript.turns[0].expanded);
    assert!(transcript.turns[0].summary.is_none());
    transcript.turns[0].partial = "The entry".into();
    transcript.apply(records[5].clone());
    let turn = &mut transcript.turns[0];
    assert!(!turn.expanded);
    assert!(turn.partial.is_empty());
    assert_eq!(turn.summary.as_deref(), Some("The entry point is empty."));
    assert_eq!(turn.work.len(), 4);
    assert_eq!(turn.work[1].text, "main.rs");
    assert_eq!(turn.work[3].text, "fn main() {}");
    turn.expanded = true;
    // A refresh or a later turn must preserve manual disclosure.
    transcript.apply(records[5].clone());
    transcript.apply(records[6].clone());
    assert!(transcript.turns[0].expanded);
    assert!(transcript.turns[1].expanded);

    let mut reopened = Transcript::default();
    for r in records {
        reopened.apply(r);
    }
    assert!(!reopened.turns[0].expanded);
    assert!(reopened.turns[1].expanded);
    assert_eq!(reopened.turns[0].work.len(), 4);
}

#[test]
fn a_stopped_turn_folds_to_its_streamed_text() {
    let mut transcript = Transcript::default();
    transcript.apply(record(1, "turn", json!({"type":"user","text":"Explain"})));
    let turn = &mut transcript.turns[0];
    turn.partial = "It starts".into();
    turn.thinking = "Reading".into();
    transcript.apply(record(
        2,
        "turn",
        json!({"type":"interrupted","text":"It starts"}),
    ));
    let turn = &transcript.turns[0];
    assert!(turn.stopped);
    assert_eq!(turn.summary.as_deref(), Some("It starts"));
    assert!(turn.partial.is_empty() && turn.thinking.is_empty());
    assert!(!turn.expanded);
}
