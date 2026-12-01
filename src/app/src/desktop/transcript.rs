use runtime::conversation::{
    Body, Event, Incoming, Item, Message, Outgoing, Record, Source, ToolInput,
};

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
    /// The turn was stopped; its summary is the text streamed before it stopped.
    pub stopped: bool,
    pub expanded: bool,
    pub partial: String,
    pub thinking: String,
}

pub(super) struct Work {
    pub label: String,
    pub text: String,
    pub technical: bool,
}

impl Turn {
    fn finish(&mut self, summary: String, stopped: bool) {
        self.partial.clear();
        self.thinking.clear();
        self.summary = Some(summary);
        self.stopped = stopped;
        self.expanded = false;
    }
}

impl Transcript {
    /// The durable no-calls assistant reply is the completion boundary, including
    /// when a provider finishes without text. Stream fragments are provisional.
    pub fn apply(&mut self, record: Record) {
        if record.sequence <= self.sequence {
            return;
        }
        self.sequence = record.sequence;
        if let Some((id, text)) = operator_input(&record.item) {
            self.turns.push(Turn {
                id: id.to_owned(),
                prompt: text.to_owned(),
                work: Vec::new(),
                summary: None,
                stopped: false,
                expanded: true,
                partial: String::new(),
                thinking: String::new(),
            });
            return;
        }
        let Some(turn) = self.turns.last_mut() else {
            return;
        };
        match record.item {
            Item::Message(Message {
                body: Body::Outgoing(Outgoing::Complete(reply)),
                ..
            }) => {
                if reply.calls.is_empty() {
                    turn.finish(reply.text, false);
                    return;
                }
                turn.partial.clear();
                turn.thinking.clear();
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
            Item::Message(Message {
                body: Body::Outgoing(Outgoing::Interrupted { text }),
                ..
            }) => turn.finish(text, true),
            Item::Event(Event::Started { call_id }) => turn.work.push(Work {
                label: format!("Started {call_id}"),
                text: String::new(),
                technical: true,
            }),
            Item::Message(Message {
                body:
                    Body::Incoming(Incoming {
                        source: Source::Tool,
                        text,
                        answers,
                    }),
                ..
            }) => turn.work.push(Work {
                label: format!(
                    "Result · {}",
                    answers.map(|call| call.request_id).unwrap_or_default()
                ),
                text,
                technical: true,
            }),
            Item::Event(Event::Bound { .. }) | Item::Message(_) => {}
        }
    }
}

/// The turn id and text of an operator's message.
pub(super) fn operator_input(item: &Item) -> Option<(&str, &str)> {
    match item {
        Item::Message(Message {
            id,
            body:
                Body::Incoming(Incoming {
                    source: Source::Operator,
                    text,
                    ..
                }),
        }) => Some((id, text)),
        _ => None,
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
#[path = "../../tests/unit/transcript.rs"]
mod tests;
