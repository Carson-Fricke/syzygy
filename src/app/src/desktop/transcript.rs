//! A chat's turns as the window shows them, from the engine's fold of the
//! chat's log.

use runtime::engine::{
    configuration::Resolution,
    read::{self, Cause, Event, Fact, failures},
};

use super::super::{
    chats::{retrying, tool_output},
    settings::describe,
};

#[derive(Default)]
pub(super) struct Transcript {
    pub turns: Vec<Turn>,
    pub inherited: usize,
    pub usage: super::context_usage::Usage,
    /// The newest log position applied.
    pub position: u64,
    /// What an automatic retry waits for, while one does.
    pub retry: Option<String>,
    pub runs: Vec<(usize, String)>,
    assignment: Option<runtime::engine::Binding>,
    read: read::Transcript,
    /// The settings in effect at `position`.
    settings: Option<Box<Resolution>>,
}

pub(super) struct Turn {
    pub id: String,
    pub prompt: String,
    pub assignment: Option<runtime::engine::Binding>,
    pub through: Option<u64>,
    pub work: Vec<Work>,
    pub summary: Option<String>,
    /// Why the turn ended without a completed reply.
    pub ending: Option<&'static str>,
    pub expanded: bool,
    pub partial: String,
    pub thinking: String,
    /// Settings that changed after the turn, before the next.
    pub notes: Vec<String>,
}

pub(super) struct Work {
    pub label: String,
    pub text: String,
    pub technical: bool,
}

impl Turn {
    /// Show how the turn ended. The work folds away when it first ends; a
    /// later fact about an ended turn, such as the partial reply a stop
    /// sealed, only updates what it shows.
    fn finish(&mut self, summary: String, ending: Option<&'static str>) {
        self.partial.clear();
        self.thinking.clear();
        if self.summary.is_none() {
            self.expanded = false;
        }
        self.summary = Some(summary);
        self.ending = ending;
    }
}

impl Transcript {
    pub fn inherit(&mut self, segments: Vec<Vec<Event>>) {
        for segment in segments {
            let mut source = Self::default();
            for event in segment {
                source.apply(&event);
            }
            self.turns.extend(source.turns);
        }
        self.inherited = self.turns.len();
    }

    /// Apply the chat's next event. The engine's fold decides which turn it
    /// belongs to and when a turn ends: with a reply that asks for nothing,
    /// including when a provider finishes without text, or with a stop, a
    /// steering, a block or an interruption. Streamed fragments are
    /// provisional.
    pub fn apply(&mut self, event: &Event) {
        if event.position <= self.position {
            return;
        }
        self.position = event.position;
        if let Some(message) = event.fact.message() {
            self.usage.message(message);
        }
        match &event.fact {
            Fact::Bound(bound) => {
                self.assignment = bound
                    .spec
                    .get("workflow")
                    .and_then(|v| serde_json::from_value(v.clone()).ok())
            }
            Fact::ConfigCreated(c) => self.resolve(&c.effective),
            Fact::ConfigChanged(c) => {
                if let (Some(last), Some(turn)) = (&self.settings, self.turns.last_mut()) {
                    turn.notes.extend(describe(last, &c.effective));
                }
                self.resolve(&c.effective);
            }
            Fact::ConfigResolved(c) => self.resolve(c),
            Fact::RequestStarted(start) => self.usage.begin(start),
            Fact::RequestEnded(end) => self.usage.finish(end),
            _ => {}
        }
        let touched = self.read.apply(event.clone());
        for opened in &self.read.turns[self.turns.len() - self.inherited..] {
            self.turns.push(Turn {
                assignment: self.assignment.clone(),
                id: opened.input.id().to_owned(),
                through: None,
                prompt: opened.input.message.content().text().to_owned(),
                work: Vec::new(),
                summary: None,
                ending: None,
                expanded: true,
                partial: String::new(),
                thinking: String::new(),
                notes: Vec::new(),
            });
        }
        if self.read.retry.is_none() {
            self.retry = None;
        }
        if let Some(index) = touched {
            self.work(index, &event.fact);
        }
        if let Fact::Awaiting(pending) = &event.fact
            && pending.kind == "workflow"
        {
            let at = touched
                .map(|t| t + self.inherited)
                .unwrap_or_else(|| self.turns.len().saturating_sub(1));
            self.runs.push((at, pending.handle.clone()));
        }
        self.settle(touched);
    }

    fn resolve(&mut self, settings: &Resolution) {
        self.usage.resolve(settings);
        self.settings = Some(Box::new(settings.clone()));
    }

    /// The turn that streamed output from the running request belongs to.
    pub fn streaming(&mut self) -> Option<&mut Turn> {
        let index = self.read.current()?;
        self.turns.get_mut(index + self.inherited)
    }

    /// What `fact` adds to the work turn `index` shows.
    fn work(&mut self, index: usize, fact: &Fact) {
        let turn = &mut self.turns[index + self.inherited];
        let technical = |label: String, text: String| Work {
            label,
            text,
            technical: true,
        };
        match fact {
            Fact::Reply(reply) if reply.interrupted => {
                // A failed request is retried, so what it streamed is
                // superseded. Other cut-off replies end their turn.
                let Some(failure) = &reply.failure else {
                    return;
                };
                if [failures::FILTERED, failures::INTERRUPTED].contains(&failure.kind.as_str()) {
                    return;
                }
                if failure.kind == failures::TRUNCATED {
                    turn.work.push(Work {
                        label: "Partial answer (output limit)".into(),
                        text: reply.text().to_owned(),
                        technical: false,
                    });
                }
                turn.partial.clear();
                turn.thinking.clear();
            }
            Fact::Reply(reply) if !reply.calls.is_empty() => {
                turn.partial.clear();
                turn.thinking.clear();
                if !reply.text().is_empty() {
                    turn.work.push(Work {
                        label: "Assistant".into(),
                        text: reply.text().to_owned(),
                        technical: false,
                    });
                }
                for call in &reply.calls {
                    turn.work.push(technical(
                        format!("Requested {} · {}", call.qualified(), call.id),
                        call.arguments.clone(),
                    ));
                }
            }
            Fact::CallStarted(start) => {
                turn.work.push(technical(
                    format!("Started {}", start.call_id),
                    String::new(),
                ));
            }
            Fact::CallResult(result) => turn.work.push(technical(
                format!("Result · {}", result.call_id),
                tool_output(result.message.message.content()),
            )),
            Fact::Returned(returned) => turn.work.push(Work {
                label: "Notice".into(),
                text: returned.message.message.content().text().to_owned(),
                technical: false,
            }),
            Fact::Notice(notice) => {
                if let Some(retry) = retrying(notice) {
                    let wait = if retry.later {
                        "Continuing automatically"
                    } else {
                        "Retrying"
                    };
                    self.retry = Some(format!("{}. {wait} in {}s…", retry.reason, retry.seconds));
                }
                turn.work.push(Work {
                    label: "Notice".into(),
                    text: notice.text().to_owned(),
                    technical: false,
                });
            }
            _ => {}
        }
    }

    /// Show how turns ended: every turn still showing as open, and the turn
    /// the newest event touched.
    fn settle(&mut self, touched: Option<usize>) {
        for (index, (turn, read)) in self.turns[self.inherited..]
            .iter_mut()
            .zip(&self.read.turns)
            .enumerate()
        {
            let Some(end) = read.end else {
                continue;
            };
            if turn.summary.is_some() && touched != Some(index) {
                continue;
            }
            turn.through = end.fork_position();
            let answer = || read.answer().map(|reply| reply.text().to_owned());
            let (summary, ending) = match end.cause {
                Cause::Replied => (answer(), None),
                Cause::Stopped | Cause::Steered => (answer(), Some("Stopped")),
                Cause::Interrupted => (answer(), Some("Interrupted")),
                Cause::Filtered => (answer(), Some("Filtered")),
                Cause::Blocked => (answer(), Some("Blocked")),
                Cause::Cancelled => (answer(), Some("Cancelled")),
                Cause::Terminal | Cause::Completed => (None, Some("Completed")),
                Cause::Failed => (None, Some("Failed")),
                Cause::Joined => (None, Some("Answered with the next message")),
                Cause::Acknowledged => (None, Some("Acknowledged")),
            };
            turn.finish(summary.unwrap_or_default(), ending);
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
