use runtime::conversation::{Event, Record, ToolInput, ToolOutput};

#[derive(Default)]
pub(super) struct Transcript {
    pub turns: Vec<Turn>,
    pub sequence: u64,
}

pub(super) struct Turn {
    pub id: String,
    pub prompt: String,
    pub work: Vec<Work>,
    pub summary: Option<String>,
    pub expanded: bool,
    pub partial: String,
}

pub(super) struct Work {
    pub label: String,
    pub text: String,
    pub technical: bool,
}

impl Transcript {
    /// The durable no-calls assistant reply is the completion boundary, including
    /// when a provider finishes without text. Stream fragments are provisional.
    pub fn apply(&mut self, record: Record) {
        if record.sequence <= self.sequence {
            return;
        }
        self.sequence = record.sequence;
        if let Event::User { text } = record.event {
            self.turns.push(Turn {
                id: record.turn_id,
                prompt: text,
                work: Vec::new(),
                summary: None,
                expanded: true,
                partial: String::new(),
            });
            return;
        }
        let Some(turn) = self.turns.last_mut().filter(|t| t.id == record.turn_id) else {
            return;
        };
        match record.event {
            Event::Assistant { reply } => {
                turn.partial.clear();
                if reply.calls.is_empty() {
                    turn.summary = Some(reply.text);
                    turn.expanded = false;
                    return;
                }
                if !reply.text.is_empty() {
                    turn.work.push(Work {
                        label: "Assistant".into(),
                        text: reply.text,
                        technical: false,
                    });
                }
                for call in reply.calls {
                    let name = match call.namespace {
                        Some(ns) => format!("{ns}.{}", call.name),
                        None => call.name,
                    };
                    let input = match call.input {
                        ToolInput::Function { arguments } => arguments,
                        ToolInput::Custom { input } => input,
                    };
                    turn.work.push(Work {
                        label: format!("Requested {name} · {}", call.call_id),
                        text: input,
                        technical: true,
                    });
                }
            }
            Event::ToolStarted { call_id } => turn.work.push(Work {
                label: format!("Started {call_id}"),
                text: String::new(),
                technical: true,
            }),
            Event::ToolFinished { result } => turn.work.push(Work {
                label: format!("Result · {}", result.call_id),
                text: match result.output {
                    ToolOutput::Text(text) => text,
                    ToolOutput::Content(items) => {
                        serde_json::to_string_pretty(&items).expect("JSON values are serializable")
                    }
                },
                technical: true,
            }),
            Event::Bound { .. } | Event::User { .. } => {}
        }
    }
}

pub(super) fn preview(text: &str) -> String {
    let mut chars = text
        .split_whitespace()
        .flat_map(|word| std::iter::once(' ').chain(word.chars()))
        .skip(1);
    let mut preview: String = chars.by_ref().take(72).collect();
    if chars.next().is_some() {
        preview.push('…');
    }
    preview
}

#[cfg(test)]
mod tests {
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
}
