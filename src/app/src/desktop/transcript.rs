//! A chat's turns as the window shows them, from the engine's fold of the
//! chat's log.

use runtime::engine::{
    configuration::Resolution,
    read::{self, Cause, Event, Fact, NoticeKind, failures},
};

use super::super::{
    chats::{display_result, retrying, visible_notice},
    settings::describe,
};
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

/// Only the last request can be streaming. Keep byte offsets for its short
/// fade window, independent of which panes happen to be visible.
#[derive(Default)]
pub(super) struct Arrivals {
    pub turn: usize,
    pub group: usize,
    chunks: VecDeque<(usize, Instant)>,
}

const FADE: Duration = Duration::from_millis(180);

impl Arrivals {
    fn push(&mut self, turn: usize, group: usize, start: usize, at: Instant) {
        if self.turn != turn || self.group != group || start == 0 {
            self.turn = turn;
            self.group = group;
            self.chunks.clear();
        }
        while self
            .chunks
            .front()
            .is_some_and(|(_, time)| at.saturating_duration_since(*time) >= FADE)
        {
            self.chunks.pop_front();
        }
        self.chunks.push_back((start, at));
    }

    pub fn samples(&self, now: Instant) -> impl Iterator<Item = (usize, f32)> + '_ {
        self.chunks.iter().filter_map(move |&(start, at)| {
            let t = now.saturating_duration_since(at).as_secs_f32() / FADE.as_secs_f32();
            (t < 1.).then(|| (start, 1. - 0.82 * (1. - t).powi(2)))
        })
    }
}

#[derive(Default)]
pub(super) struct Transcript {
    pub arrivals: Arrivals,
    pub turns: Vec<Turn>,
    pub inherited: usize,
    pub usage: super::context_usage::Usage,
    /// The newest log position applied.
    pub position: u64,
    pub runs: Vec<(usize, String)>,
    terms: Vec<AgentTerm>,
    read: read::Transcript,
    /// The settings in effect at `position`.
    settings: Option<Box<Resolution>>,
}

// Each agent rebind starts a contiguous slice of the same transcript.
struct AgentTerm {
    number: u64,
    start: usize,
    workflow: Option<runtime::engine::Binding>,
}

pub(super) struct Turn {
    pub source: String,
    pub id: String,
    pub prompt: String,
    pub operator: bool,
    /// The agent conversation that wrote `prompt` while this one was at work.
    pub sender: Option<String>,
    pub through: Option<u64>,
    pub latest_update: Option<SavedUpdate>,
    pub work: Vec<Work>,
    pub summary: Option<String>,
    /// Why the turn ended without a completed reply.
    pub ending: Option<&'static str>,
    pub partial: String,
    pub thinking: String,
    /// Settings that changed after the turn, before the next.
    pub notes: Vec<String>,
}

/// Keep the work group and its immutable fork position together as more
/// calls arrive, including batches that have no assistant text.
#[derive(Clone, Copy)]
pub(super) struct SavedUpdate {
    pub start: usize,
    pub through: u64,
}

pub(super) enum Work {
    Message(&'static str, String),
    Reasoning(String),
    Tool(ToolActivity),
    Spawn(Spawn),
    Background(String),
}

pub(super) struct Spawn {
    call: String,
    pub child: String,
    pub name: String,
    pub assignment: String,
}

/// An optional update and consecutive launches, followed by the activity
/// up to the next update or launch.
pub(super) struct WorkGroup<'a> {
    pub start: usize,
    pub message: Option<(&'static str, &'a str)>,
    pub agents: &'a [Work],
    pub details: &'a [Work],
    pub thinking: &'a str,
    pub current: bool,
}

impl WorkGroup<'_> {
    pub fn detail_start(&self) -> usize {
        self.start + self.agents.len()
    }

    pub fn has_activity(&self) -> bool {
        !self.details.is_empty() || !self.thinking.is_empty()
    }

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

/// How a turn ends when a request for newer input answered it too.
const JOINED: &str = "Answered with the next message";

impl Turn {
    pub fn joined(&self) -> bool {
        self.ending == Some(JOINED)
    }

    /// An agent's message that the next turn answers. Nothing follows it.
    pub fn joined_message(&self) -> bool {
        self.sender.is_some() && self.joined() && self.work.is_empty() && self.notes.is_empty()
    }

    fn save_update(&mut self, text: String, through: u64) {
        self.work.push(Work::Message("Assistant", text));
        self.latest_update = Some(SavedUpdate {
            start: self.work.len(),
            through,
        });
    }

    pub fn reply_text(&self, update: Option<SavedUpdate>) -> Option<&str> {
        match update {
            Some(update) => match self.work.get(update.start.checked_sub(1)?)? {
                Work::Message(_, text) => Some(text),
                _ => None,
            },
            None => self.summary.as_deref().filter(|text| !text.is_empty()),
        }
    }

    // Calls can run concurrently. A result belongs to its request, even
    // when another call started or returned in between.
    fn call(&mut self, id: &str) -> &mut Work {
        let index = self
            .work
            .iter()
            .rposition(|w| match w {
                Work::Tool(t) => t.id == id,
                Work::Spawn(s) => s.call == id,
                _ => false,
            })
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
        &mut self.work[index]
    }

    fn finish(&mut self, summary: String, ending: Option<&'static str>) {
        self.partial.clear();
        self.thinking.clear();
        self.summary = Some(summary);
        self.ending = ending;
    }
}

/// The same work is visible to the renderer and to text selection. Live
/// fragments belong only to the latest unfinished, non-inherited turn.
#[derive(Clone, Copy)]
pub(super) struct TurnWork<'a> {
    work: &'a [Work],
    partial: &'a str,
    thinking: &'a str,
    pub active: bool,
}

impl<'a> TurnWork<'a> {
    pub fn label(self) -> Option<String> {
        work_label(self.work, self.thinking, self.active)
    }

    pub fn visible(self, expanded: bool) -> bool {
        self.inline() || expanded
    }

    pub fn inline(self) -> bool {
        self.active || self.work.iter().any(|w| matches!(w, Work::Spawn(_)))
    }

    pub fn group_toggles(self) -> bool {
        // A completed turn's toggle already controls a lone activity group.
        self.inline()
            || self
                .groups()
                .filter(WorkGroup::has_activity)
                .nth(1)
                .is_some()
    }

    pub fn groups(self) -> impl Iterator<Item = WorkGroup<'a>> {
        // Provisional text occupies the same slot as the next committed update.
        // Its reasoning belongs below that text, never above it or with earlier calls.
        let streaming = !self.partial.is_empty();
        let tail = streaming.then_some(WorkGroup {
            start: self.work.len() + 1,
            message: Some(("Assistant", self.partial)),
            agents: &[],
            details: &[],
            thinking: self.thinking,
            current: true,
        });
        // Both messages and launches interrupt tool disclosures. Keep offsets
        // in the original work list for selection, forks and open tool details.
        let mut rest = Some(self.work);
        std::iter::from_fn(move || {
            let mut items = rest.take()?;
            let mut message = None;
            if let [Work::Message(label, text), after @ ..] = items {
                message = Some((*label, text.as_str()));
                items = after;
            }
            let start = self.work.len() - items.len();
            let count = items
                .iter()
                .take_while(|w| matches!(w, Work::Spawn(_)))
                .count();
            let (agents, items) = items.split_at(count);
            let end = items
                .iter()
                .position(|w| matches!(w, Work::Message(..) | Work::Spawn(_)))
                .unwrap_or(items.len());
            let (details, remaining) = items.split_at(end);
            rest = (!remaining.is_empty()).then_some(remaining);
            let current = self.active && remaining.is_empty() && !streaming;
            Some(WorkGroup {
                start,
                message,
                agents,
                details,
                current,
                thinking: if current { self.thinking } else { "" },
            })
        })
        .filter(|group| group.message.is_some() || !group.agents.is_empty() || group.has_activity())
        .chain(tail)
    }
}

fn work_label(work: &[Work], thinking: &str, live: bool) -> Option<String> {
    let calls = work.iter().filter(|w| matches!(w, Work::Tool(_))).count();
    let tasks = work
        .iter()
        .filter(|w| matches!(w, Work::Background(_)))
        .count();
    if calls + tasks > 0 {
        let mut parts = Vec::new();
        for (count, name) in [(calls, "tool call"), (tasks, "background task")] {
            if count != 0 {
                let plural = if count == 1 { "" } else { "s" };
                parts.push(format!("{count} {name}{plural}"));
            }
        }
        return Some(parts.join(" · "));
    }
    if !thinking.is_empty() || live && work.iter().any(|w| matches!(w, Work::Reasoning(_))) {
        Some("Thinking…".into())
    } else if !live && !work.is_empty() {
        Some("Work details".into())
    } else {
        None
    }
}

use syzygy_harness::transcript::task_summary;
impl Transcript {
    /// Only automatic failures get a retry indicator. A regular yield can
    /// also carry a scheduled status without any provider failure.
    pub(super) fn retry(&self) -> Option<&read::Retry> {
        self.read.retry.as_ref().filter(|r| {
            !r.later
                || r.failure
                    .as_ref()
                    .is_some_and(|failure| failure.recoverable)
        })
    }

    pub fn agent_term(&self) -> Option<u64> {
        self.terms.last().map(|t| t.number)
    }

    pub fn attempt_turns(
        &self,
        run: &str,
        attempt: &runtime::engine::Attempt,
    ) -> (std::ops::Range<usize>, bool) {
        let mut end = self.turns.len();
        for term in self.terms.iter().rev() {
            if term.workflow.as_ref().is_some_and(|b| {
                b.run == run && b.phase == attempt.phase && b.attempt == attempt.attempt
            }) {
                let current = self.agent_term() == Some(term.number) && attempt.completed.is_none();
                return (term.start..end, current);
            }
            end = term.start;
        }
        (0..0, false)
    }

    pub fn turn_work(&self, index: usize) -> TurnWork<'_> {
        let turn = &self.turns[index];
        // An operator prompt can land before the old request has sealed.
        let active =
            index >= self.inherited && index + 1 == self.turns.len() && turn.summary.is_none();
        TurnWork {
            work: &turn.work,
            partial: if active { &turn.partial } else { "" },
            thinking: if active { &turn.thinking } else { "" },
            active,
        }
    }

    pub fn inherit(&mut self, segments: Vec<Vec<Event>>) {
        for segment in segments {
            let mut source = Self::default();
            for event in segment {
                source.apply_counted(&event);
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
        self.usage.record(event);
        self.apply_counted(event);
    }

    /// A loaded suffix has already been tokenized on the reader thread.
    pub(super) fn replay(&mut self, events: Vec<Event>, streaming: bool) {
        let live = self.position > 0;
        for event in events {
            self.apply_counted(&event);
            if streaming && let Fact::Output(output) = event.fact {
                self.append_output(output.channel, &output.text, output.offset == 0, live);
            }
        }
    }

    pub fn append_output(
        &mut self,
        channel: super::OutputChannel,
        delta: &str,
        reset: bool,
        live: bool,
    ) {
        let Some(index) = self.read.current() else {
            return;
        };
        let i = index + self.inherited;
        let Some(turn) = self.turns.get_mut(i).filter(|t| t.summary.is_none()) else {
            return;
        };
        let text = match channel {
            super::OutputChannel::Text => &mut turn.partial,
            super::OutputChannel::Reasoning => &mut turn.thinking,
        };
        if reset {
            text.clear();
        }
        if live && !delta.is_empty() && matches!(channel, super::OutputChannel::Text) {
            self.arrivals
                .push(i, turn.work.len() + 1, text.len(), Instant::now());
        }
        text.push_str(delta);
    }

    fn apply_counted(&mut self, event: &Event) {
        self.position = event.position;
        match &event.fact {
            Fact::Bound(bound) => self.terms.push(AgentTerm {
                number: bound.term,
                start: self.turns.len(),
                workflow: bound
                    .spec
                    .get("workflow")
                    .and_then(|v| serde_json::from_value(v.clone()).ok()),
            }),
            Fact::ConfigChanged(c) => {
                if let (Some(last), Some(turn)) = (&self.settings, self.turns.last_mut()) {
                    turn.notes.extend(describe(last, &c.effective));
                }
            }
            _ => {}
        }
        if let Some(resolution) = event.fact.resolution() {
            self.resolve(resolution);
        }
        let mut closed = Vec::new();
        let touched = self
            .read
            .apply_tracking(event.clone(), |index| closed.push(index));
        if matches!(event.fact, Fact::Output(_)) {
            return;
        }
        for opened in &self.read.turns[self.turns.len() - self.inherited..] {
            // The input that starts a term is its assignment.
            let assigned = self
                .terms
                .last()
                .is_some_and(|term| term.start == self.turns.len());
            let message = syzygy_harness::presentation::agent_message(&opened.input)
                .filter(|_| !assigned)
                .map(|(sender, text)| (sender.to_owned(), text.into_owned()));
            let (sender, prompt) = match message {
                Some((sender, text)) => (Some(sender), text),
                None => (
                    None,
                    syzygy_harness::presentation::prompt_with_settings(
                        &opened.input,
                        self.settings.as_deref(),
                    )
                    .into_owned(),
                ),
            };
            self.turns.push(Turn {
                source: event.conversation.clone(),
                operator: opened.input.steers(),
                sender,
                id: opened.input.id().to_owned(),
                through: None,
                latest_update: None,
                prompt,
                work: Vec::new(),
                summary: None,
                ending: None,
                partial: String::new(),
                thinking: String::new(),
                notes: Vec::new(),
            });
        }
        if let Some(index) = touched {
            self.work(index, &event.fact);
        }
        if let Fact::Awaiting(pending) = &event.fact
            && let Some(workflow) = pending.workflow()
        {
            let at = touched
                .map(|t| t + self.inherited)
                .unwrap_or_else(|| self.turns.len().saturating_sub(1));
            self.runs.push((at, workflow.to_owned()));
        }
        for index in closed
            .into_iter()
            .filter(|index| Some(*index) != touched)
            .chain(touched)
        {
            self.settle(index);
        }
    }

    fn resolve(&mut self, settings: &Resolution) {
        self.settings = Some(Box::new(settings.clone()));
    }

    /// The turn that streamed output from the running request belongs to.
    #[cfg(test)]
    pub fn streaming(&mut self) -> Option<&mut Turn> {
        let index = self.read.current()?;
        self.turns.get_mut(index + self.inherited)
    }

    /// What `fact` adds to the work turn `index` shows.
    fn work(&mut self, index: usize, fact: &Fact) {
        let turn = &mut self.turns[index + self.inherited];
        if let Fact::Reply(reply) = fact {
            // Keep the reasoning and calls from a single reply together under its update.
            if let Some(through) = reply.update_fork_position() {
                turn.save_update(reply.text().to_owned(), through);
            }
            if !reply.reasoning.is_empty() {
                turn.work.push(Work::Reasoning(reply.reasoning.clone()));
            }
        }
        match fact {
            Fact::RequestEnded(end)
                if end.reason == Some(runtime::engine::read::Interrupt::Reconfigured) =>
            {
                turn.partial.clear();
                turn.thinking.clear();
            }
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
                    let arguments = syzygy_harness::presentation::arguments(call).into_owned();
                    turn.work.push(Work::Tool(ToolActivity {
                        id: call.id.clone(),
                        caption: syzygy_harness::presentation::tool_caption(
                            call.qualified(),
                            &arguments,
                            preview,
                        ),
                        arguments,
                        started: false,
                        result: None,
                    }));
                }
            }
            Fact::CallStarted(start) => {
                if let Work::Tool(tool) = turn.call(&start.call_id) {
                    tool.started = true;
                }
            }
            Fact::Awaiting(pending) if pending.initial_agent().is_some() => {
                let Some(id) = pending.call_id.as_deref() else {
                    return;
                };
                let name = pending.agent_name().unwrap_or("Agent");
                let task = self
                    .read
                    .call(id)
                    .and_then(|call| call.result.as_ref())
                    .and_then(read::CallResult::delegated_task);
                let assignment = syzygy_harness::presentation::spawn_summary(pending, task);
                *turn.call(id) = Work::Spawn(Spawn {
                    call: id.to_owned(),
                    child: pending.handle.clone(),
                    name: name.to_owned(),
                    assignment: preview(assignment),
                });
            }
            Fact::CallResult(result) => {
                if let Work::Tool(tool) = turn.call(&result.call_id) {
                    tool.result = Some(display_result(&result.message));
                }
                if let Some(message) = syzygy_harness::codex::operator_message(result) {
                    turn.work
                        .push(Work::Message("Assistant", message.to_owned()));
                }
            }
            Fact::Returned(returned) => {
                let text = returned.message.message.content().text();
                if let Some(summary) = task_summary(text) {
                    turn.work.push(Work::Background(preview(summary)));
                } else {
                    turn.work.push(Work::Message("Notice", text.to_owned()));
                }
            }
            Fact::Notice(
                notice @ read::Notice {
                    kind: NoticeKind::BackgroundTask { id, summary, .. },
                    ..
                },
            ) => {
                let label = summary
                    .as_deref()
                    .or_else(|| task_summary(notice.text()))
                    .map(preview)
                    .unwrap_or_else(|| format!("Background task {id}"));
                turn.work.push(Work::Background(label));
            }
            Fact::Notice(notice) if !visible_notice(notice) => {}
            // The tool call already appears in the work group. Its extra
            // model context belongs in replay, not in the conversation UI.
            Fact::Notice(notice) if notice.message.source == runtime::engine::sources::TOOL => {}
            // Automatic retries are temporary status, not transcript messages.
            Fact::Notice(notice) if retrying(notice).is_some() => {}
            Fact::Notice(notice) => turn
                .work
                .push(Work::Message("Notice", notice.text().to_owned())),
            _ => {}
        }
    }

    /// Only the event's target and turns closed by a bulk operation changed.
    fn settle(&mut self, index: usize) {
        let read = &self.read.turns[index];
        let turn = &mut self.turns[index + self.inherited];
        let Some(end) = read.end else {
            // A resumed request can reopen a previously settled turn.
            if let Some(text) = turn.summary.take()
                && turn.ending.is_none()
                && !text.is_empty()
            {
                if let Some(through) = turn.through {
                    turn.save_update(text, through);
                } else {
                    turn.work.push(Work::Message("Assistant", text));
                }
            }
            turn.ending = None;
            turn.through = None;
            return;
        };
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
            Cause::Joined => (None, Some(JOINED)),
            Cause::Acknowledged => (None, Some("Acknowledged")),
        };
        turn.finish(summary.unwrap_or_default(), ending);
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
