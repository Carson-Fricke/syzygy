use super::*;
use serde_json::{Value, json};

fn message(sequence: u64, message: Value) -> Record {
    Record {
        sequence,
        item: Item::Message(serde_json::from_value(message).unwrap()),
    }
}

fn event(sequence: u64, event: Value) -> Record {
    Record {
        sequence,
        item: Item::Event(serde_json::from_value(event).unwrap()),
    }
}

fn operator(sequence: u64, turn: &str, text: &str) -> Record {
    message(
        sequence,
        json!({"id":turn,"body":{"direction":"incoming","source":"operator","text":text}}),
    )
}

#[test]
fn only_the_final_reply_folds_the_turn_and_replay_keeps_its_work() {
    let records = [
        event(1, json!({"type":"bound", "binding":{}})),
        operator(2, "first", "Read main.rs"),
        message(
            3,
            json!({"id":"reply:working","body":{"direction":"outgoing","state":"complete",
            "id":"working", "text":"Reading the entry point.", "replay":{},
            "calls":[{"name":"read","call_id":"c1","namespace":"workspace",
                "input":{"kind":"function","arguments":"main.rs"}}]}}),
        ),
        event(4, json!({"type":"started","call_id":"c1"})),
        message(
            5,
            json!({"id":"result:c1","body":{"direction":"incoming","source":"tool",
            "text":"fn main() {}","answers":{"request_message_id":"reply:working",
            "request_id":"c1","tool_name":"read"}}}),
        ),
        message(
            6,
            json!({"id":"reply:final","body":{"direction":"outgoing","state":"complete",
            "id":"final","text":"The entry point is empty.","replay":{},"calls":[]}}),
        ),
        operator(7, "second", "What next?"),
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
    transcript.apply(operator(1, "turn", "Explain"));
    let turn = &mut transcript.turns[0];
    turn.partial = "It starts".into();
    turn.thinking = "Reading".into();
    transcript.apply(message(
        2,
        json!({"id":"stopped:turn","body":{"direction":"outgoing","state":"interrupted",
        "text":"It starts"}}),
    ));
    let turn = &transcript.turns[0];
    assert!(turn.stopped);
    assert_eq!(turn.summary.as_deref(), Some("It starts"));
    assert!(turn.partial.is_empty() && turn.thinking.is_empty());
    assert!(!turn.expanded);
}
