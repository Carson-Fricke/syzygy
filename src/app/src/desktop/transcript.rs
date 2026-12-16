//! A chat's turns as the window shows them, rebuilt from the chat's log.

use std::collections::HashMap;

use runtime::{
    engine::{StoredMessage, ids, kinds, sources},
    storage::Entry,
};
use serde_json::Value;

use super::super::chats::{retrying, tool_output};

#[derive(Default)]
pub(super) struct Transcript {
    pub turns: Vec<Turn>,
    pub usage: super::context_usage::Usage,
    /// The newest log position applied.
    pub position: u64,
    /// What an automatic retry waits for, while one does.
    pub retry: Option<String>,
    /// The turn the newest model request answers. Streamed output and
    /// notices about the request belong to it.
    streaming: Option<usize>,
    /// The turn each reply belongs to, by message id.
    replies: HashMap<String, usize>,
}

pub(super) struct Turn {
    pub id: String,
    pub prompt: String,
    /// Where the operator's message landed in the log.
    input: u64,
    pub work: Vec<Work>,
    pub summary: Option<String>,
    /// Why the turn ended without a completed reply.
    pub ending: Option<&'static str>,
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
    fn finish(&mut self, summary: String, ending: Option<&'static str>) {
        self.partial.clear();
        self.thinking.clear();
        self.summary = Some(summary);
        self.ending = ending;
        self.expanded = false;
    }

    fn unfinished(&self) -> bool {
        self.summary.is_none()
    }
}

impl Transcript {
    /// Apply the chat's next log entry. A reply without calls is the
    /// completion boundary, including when a provider finishes without text;
    /// a stop or an interruption also ends a turn. Streamed fragments are
    /// provisional.
    pub fn apply(&mut self, entry: &Entry) {
        if entry.position <= self.position {
            return;
        }
        self.position = entry.position;
        match entry.kind.as_str() {
            kinds::MESSAGE => {
                if let Ok(message) = StoredMessage::read(entry) {
                    self.usage.message(&message);
                    self.message(&message);
                }
            }
            kinds::MODEL => {
                self.usage.begin(&entry.body);
                self.streaming = self.answering(entry.position);
                self.retry = None;
            }
            kinds::MODEL_END => self.usage.finish(&entry.body),
            kinds::CALL => {
                let reply = entry.body["message"].as_str().unwrap_or_default();
                let call = entry.body["call_id"].as_str().unwrap_or_default();
                if let Some(turn) = self.turn_of(reply) {
                    turn.work.push(Work {
                        label: format!("Started {call}"),
                        text: String::new(),
                        technical: true,
                    });
                }
            }
            kinds::CONTROL
                if entry
                    .metadata
                    .get("action")
                    .is_some_and(|action| action == "stop") =>
            {
                self.retry = None;
                if let Some(turn) = self.turns.last_mut().filter(|turn| turn.unfinished()) {
                    turn.finish(String::new(), Some("Stopped"));
                }
            }
            _ => {}
        }
    }

    /// The turn that streamed output from the running request belongs to.
    pub fn streaming(&mut self) -> Option<&mut Turn> {
        let index = self.streaming.or(self.turns.len().checked_sub(1))?;
        self.turns.get_mut(index)
    }

    /// The turn a model request whose `model` entry is at `position`
    /// answers: the newest whose input it covered.
    fn answering(&self, position: u64) -> Option<usize> {
        self.turns.iter().rposition(|turn| turn.input < position)
    }

    fn turn_of(&mut self, reply: &str) -> Option<&mut Turn> {
        let index = *self.replies.get(reply)?;
        self.turns.get_mut(index)
    }

    fn message(&mut self, message: &StoredMessage) {
        let content = message.message.content();
        if message.outgoing() {
            self.reply(message);
            return;
        }
        if let Some(answers) = content.correlation() {
            let work = Work {
                label: format!("Result · {}", answers.request_id),
                text: tool_output(content),
                technical: true,
            };
            if let Some(turn) = self.turn_of(&answers.request_message_id) {
                turn.work.push(work);
            }
            return;
        }
        if matches!(message.source.as_str(), sources::OPERATOR | sources::PARENT) {
            self.turns.push(Turn {
                id: message.id().to_owned(),
                prompt: content.text().to_owned(),
                input: message.position(),
                work: Vec::new(),
                summary: None,
                ending: None,
                expanded: true,
                partial: String::new(),
                thinking: String::new(),
            });
            return;
        }
        // A notice from the runtime about the running request.
        if let Some(retry) = retrying(message) {
            let wait = if retry.later {
                "Continuing automatically"
            } else {
                "Retrying"
            };
            self.retry = Some(format!("{}. {wait} in {}s…", retry.reason, retry.seconds));
        }
        let Some(turn) = self.streaming() else {
            return;
        };
        // When no partial reply preceded it, the notice closes the turn.
        if message
            .result("failure")
            .is_some_and(|failure| failure["kind"] == "provider_filtered")
            && turn.unfinished()
        {
            turn.finish(String::new(), Some("Filtered"));
        } else if message.id().starts_with(ids::INTERRUPTED) && turn.unfinished() {
            turn.finish(String::new(), Some("Interrupted"));
        }
        turn.work.push(Work {
            label: "Notice".into(),
            text: content.text().to_owned(),
            technical: false,
        });
    }

    fn reply(&mut self, message: &StoredMessage) {
        let invocation = message
            .result("invocation")
            .and_then(Value::as_str)
            .and_then(ids::invocation_position)
            .unwrap_or(message.position());
        let Some(index) = self.answering(invocation) else {
            return;
        };
        self.replies.insert(message.id().to_owned(), index);
        let content = message.message.content();
        let text = content.text().to_owned();
        let turn = &mut self.turns[index];
        if message.interrupted() {
            match message
                .result("failure")
                .filter(|failure| !failure.is_null())
            {
                Some(failure) if failure["kind"] == "provider_filtered" => {
                    turn.finish(text, Some("Filtered"));
                }
                // The request is retried, so what it streamed is superseded.
                Some(failure) if failure["kind"] != "execution_interrupted" => {
                    if failure["kind"] == "provider_truncated" {
                        turn.work.push(Work {
                            label: "Partial answer (output limit)".into(),
                            text,
                            technical: false,
                        });
                    }
                    turn.partial.clear();
                    turn.thinking.clear();
                }
                // A stopped process cut it off.
                Some(_) => turn.finish(text, Some("Interrupted")),
                // Stopped, or steered by newer input: what streamed stays.
                None => turn.finish(text, Some("Stopped")),
            }
            return;
        }
        if content.requests().is_empty() {
            turn.finish(text, None);
            return;
        }
        turn.partial.clear();
        turn.thinking.clear();
        if !text.is_empty() {
            turn.work.push(Work {
                label: "Assistant".into(),
                text,
                technical: false,
            });
        }
        let shapes = message.result("calls").and_then(Value::as_array);
        for (position, request) in content.requests().iter().enumerate() {
            let namespace = shapes
                .and_then(|shapes| shapes.get(position))
                .and_then(|shape| shape["namespace"].as_str());
            let name = match namespace {
                Some(namespace) => format!("{namespace}.{}", request.name()),
                None => request.name().to_owned(),
            };
            turn.work.push(Work {
                label: format!("Requested {name} · {}", request.id()),
                text: request.arguments().to_owned(),
                technical: true,
            });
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
#[path = "../../tests/unit/transcript.rs"]
mod tests;
