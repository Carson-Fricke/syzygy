//! A chat's turns as the window shows them, from the engine's fold of the
//! chat's log.

use runtime::engine::{
    configuration::Resolution,
    read::{self, Cause, Event, Fact, failures},
};

use super::super::{
    chats::{display_result, retrying},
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
    pub source: String,
    pub id: String,
    pub prompt: String,
    pub assignment: Option<runtime::engine::Binding>,
    pub through: Option<u64>,
    pub work: Vec<Work>,
    pub summary: Option<String>,
    /// Why the turn ended without a completed reply.
    pub ending: Option<&'static str>,
    pub partial: String,
    pub thinking: String,
    /// Settings that changed after the turn, before the next.
    pub notes: Vec<String>,
}

pub(super) enum Work {
    Message(&'static str, String),
    Reasoning(String),
    Tool(ToolActivity),
}

/// One top-level update followed by its own contiguous run of activity.
/// The first run may have no update, and an update can have no calls.
pub(super) struct WorkGroup<'a> {
    pub start: usize,
    pub message: Option<(&'static str, &'a str)>,
    pub details: &'a [Work],
    pub thinking: &'a str,
    pub current: bool,
}

impl WorkGroup<'_> {
    pub fn label(&self) -> Option<String> {
        work_label(self.details, self.thinking, self.current)
    }
}

pub(super) struct ToolActivity {
    pub id: String,
    pub caption: String,
    pub arguments: String,
    pub started: bool,
    pub result: Option<String>,
}

fn tool_caption(name: String, arguments: &str) -> String {
    let Ok(serde_json::Value::Object(fields)) = serde_json::from_str(arguments) else {
        return name;
    };
    let description = [
        "description",
        "title",
        "summary",
        "purpose",
        "file_path",
        "path",
    ]
    .into_iter()
    .filter_map(|key| fields.get(key)?.as_str())
    .find(|text| !text.trim().is_empty());
    match description {
        Some(text) => format!("{name} · {}", preview(text)),
        None => name,
    }
}

impl Turn {
    // Calls can run concurrently. A result belongs to its request, even
    // when another call started or returned in between.
    fn tool(&mut self, id: &str) -> &mut ToolActivity {
        let index = self
            .work
            .iter()
            .rposition(|w| matches!(w, Work::Tool(t) if t.id == id))
            .unwrap_or_else(|| {
                self.work.push(Work::Tool(ToolActivity {
                    id: id.into(),
                    caption: "Tool call".into(),
                    arguments: String::new(),
                    started: false,
                    result: None,
                }));
                self.work.len() - 1
            });
        let Work::Tool(tool) = &mut self.work[index] else {
            unreachable!()
        };
        tool
    }

    pub fn work_label(&self) -> Option<String> {
        work_label(&self.work, &self.thinking, self.summary.is_none())
    }

    pub fn work_groups(&self) -> impl Iterator<Item = WorkGroup<'_>> {
        let mut start: usize = 0;
        // Provisional text occupies the same slot as the next committed update.
        // Its reasoning belongs below that text, never above it or with earlier calls.
        let streaming = !self.partial.is_empty();
        let tail = streaming.then_some(WorkGroup {
            start: self.work.len() + 1,
            message: Some(("Assistant", self.partial.as_str())),
            details: &[],
            thinking: &self.thinking,
            current: true,
        });
        self.work
            .split(|w| matches!(w, Work::Message(..)))
            .map(move |details| {
                let end = start + details.len();
                let message = match start.checked_sub(1).map(|i| &self.work[i]) {
                    Some(Work::Message(label, text)) => Some((*label, text.as_str())),
                    _ => None,
                };
                let current = end == self.work.len() && !streaming && self.summary.is_none();
                let group = WorkGroup {
                    start,
                    message,
                    details,
                    current,
                    thinking: if current { &self.thinking } else { "" },
                };
                start = end + 1;
                group
            })
            .filter(|group| {
                group.message.is_some() || !group.details.is_empty() || !group.thinking.is_empty()
            })
            .chain(tail)
    }

    fn finish(&mut self, summary: String, ending: Option<&'static str>) {
        self.partial.clear();
        self.thinking.clear();
        self.summary = Some(summary);
        self.ending = ending;
    }
}

fn work_label(work: &[Work], thinking: &str, live: bool) -> Option<String> {
    let calls = work.iter().filter(|w| matches!(w, Work::Tool(_))).count();
    match calls {
        0 if !thinking.is_empty() => Some("Thinking…".into()),
        0 if live && work.iter().any(|w| matches!(w, Work::Reasoning(_))) => {
            Some("Working…".into())
        }
        0 if !live && !work.is_empty() => Some("Work details".into()),
        0 => None,
        n => {
            let prefix = if live { "Working · " } else { "" };
            let suffix = if n == 1 { "" } else { "s" };
            Some(format!("{prefix}{n} tool call{suffix}"))
        }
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
        if matches!(event.fact, Fact::Output(_)) {
            return;
        }
        for opened in &self.read.turns[self.turns.len() - self.inherited..] {
            self.turns.push(Turn {
                source: event.conversation.clone(),
                assignment: self.assignment.clone(),
                id: opened.input.id().to_owned(),
                through: None,
                prompt: opened.input.message.content().text().to_owned(),
                work: Vec::new(),
                summary: None,
                ending: None,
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
        if let Fact::Reply(reply) = fact {
            // Keep the reasoning and calls from a single reply together under its update.
            if !reply.interrupted && !reply.calls.is_empty() && !reply.text().is_empty() {
                turn.work
                    .push(Work::Message("Assistant", reply.text().to_owned()));
            }
            if !reply.reasoning.is_empty() {
                turn.work.push(Work::Reasoning(reply.reasoning.clone()));
            }
        }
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
                    turn.work.push(Work::Message(
                        "Partial answer (output limit)",
                        reply.text().to_owned(),
                    ));
                }
                turn.partial.clear();
                turn.thinking.clear();
            }
            Fact::Reply(reply) if !reply.calls.is_empty() => {
                turn.partial.clear();
                turn.thinking.clear();
                for call in &reply.calls {
                    turn.work.push(Work::Tool(ToolActivity {
                        id: call.id.clone(),
                        caption: tool_caption(call.qualified(), &call.arguments),
                        arguments: call.arguments.clone(),
                        started: false,
                        result: None,
                    }));
                }
            }
            Fact::CallStarted(start) => turn.tool(&start.call_id).started = true,
            Fact::CallResult(result) => {
                let content = result.message.message.content();
                turn.tool(&result.call_id).result = Some(display_result(&result.message));
                if let Some(message) = content
                    .result()
                    .and_then(|r| r.get("operator_message"))
                    .and_then(serde_json::Value::as_str)
                {
                    turn.work
                        .push(Work::Message("Assistant", message.to_owned()));
                }
            }
            Fact::Returned(returned) => turn.work.push(Work::Message(
                "Notice",
                returned.message.message.content().text().to_owned(),
            )),
            // The tool call already appears in the work group. Its extra
            // model context belongs in replay, not in the conversation UI.
            Fact::Notice(notice) if notice.message.source == runtime::engine::sources::TOOL => {}
            Fact::Notice(notice) => {
                if let Some(retry) = retrying(notice) {
                    let wait = if retry.later {
                        "Continuing automatically"
                    } else {
                        "Retrying"
                    };
                    self.retry = Some(format!("{}. {wait} in {}s…", retry.reason, retry.seconds));
                }
                turn.work
                    .push(Work::Message("Notice", notice.text().to_owned()));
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
                // A resumed request can reopen a previously settled turn.
                turn.summary = None;
                turn.ending = None;
                turn.through = None;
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
