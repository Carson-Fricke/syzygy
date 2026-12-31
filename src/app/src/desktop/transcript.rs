//! A chat's turns as the window shows them, from the engine's fold of the
//! chat's log.

use runtime::engine::{
    Lifecycle,
    configuration::Resolution,
    read::{self, Cause, Event, Fact, NoticeKind, failures},
};

mod notices;
pub(super) use notices::{Level, Notice};

use super::super::{chats::display_result, settings::describe};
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
    /// How much work the reply in `summary` followed.
    answered: usize,
    /// Why the turn ended without a completed reply.
    pub ending: Option<&'static str>,
    /// Newer input ended the turn and has the answer.
    pub takeover: Option<Takeover>,
    /// The failure that holds the turn, until a request takes it up again.
    pub fault: Option<Notice>,
    pub partial: String,
    pub thinking: String,
    /// Settings that changed after the turn, before the next.
    pub notes: Vec<String>,
}

/// How far a turn had come when newer input took it over.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Takeover {
    /// A request was already working on it.
    Interrupted,
    /// Nothing had started. One request answers both.
    Together,
}

/// Keep the work group and its immutable fork position together as more
/// calls arrive, including batches that have no assistant text.
#[derive(Clone, Copy)]
pub(super) struct SavedUpdate {
    pub start: usize,
    pub through: u64,
}

pub(super) enum Work {
    Message(String),
    Reasoning(String),
    Tool(ToolActivity),
    Spawn(Spawn),
    Background(String),
    Notice(Notice),
}

pub(super) struct Spawn {
    call: String,
    pub child: String,
    pub name: String,
    pub assignment: String,
    /// Why its newest assignment failed.
    pub problem: Option<String>,
}

/// An optional update and consecutive launches, followed by the activity
/// up to the next update or launch.
pub(super) struct WorkGroup<'a> {
    pub start: usize,
    pub message: Option<&'a str>,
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

impl Turn {
    /// Keep `text` at `at` in the work, where a fork may cut `through` it.
    fn save_update(&mut self, at: usize, text: String, through: Option<u64>) {
        self.work.insert(at, Work::Message(text));
        if let Some(through) = through {
            self.latest_update = Some(SavedUpdate {
                start: at + 1,
                through,
            });
        }
    }

    /// What a settled turn shows in place of a reply with no text.
    pub fn without_text(&self) -> &str {
        match (&self.fault, self.ending, self.takeover) {
            (Some(fault), ..) => &fault.title,
            (None, Some(ending), _) => ending,
            (None, None, Some(Takeover::Interrupted)) => "Interrupted",
            (None, None, Some(Takeover::Together)) => "Sent with the next message",
            (None, None, None) => "Completed without a text response.",
        }
    }

    /// Whether newer input took the turn over before it had any reply.
    pub fn unanswered(&self) -> bool {
        self.takeover.is_some() && self.reply_text(None).is_none()
    }

    /// An agent's message that the next turn answers. Nothing follows it.
    pub fn joined_message(&self) -> bool {
        self.sender.is_some()
            && self.unanswered()
            && self.fault.is_none()
            && self.work.is_empty()
            && self.notes.is_empty()
    }

    pub fn reply_text(&self, update: Option<SavedUpdate>) -> Option<&str> {
        match update {
            Some(update) => match self.work.get(update.start.checked_sub(1)?)? {
                Work::Message(text) => Some(text),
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
        // Later events can settle the turn again. Its reply stays put.
        if self.summary.is_none() {
            self.answered = self.work.len();
        }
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
            message: Some(self.partial),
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
            if let [Work::Message(text), after @ ..] = items {
                message = Some(text.as_str());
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
    let notices = || {
        work.iter().filter_map(|w| match w {
            Work::Notice(notice) => Some(notice),
            _ => None,
        })
    };
    // A folded group must still say that something in it went wrong.
    let issues = notices().filter(|n| n.level != Level::Activity).count();
    if calls + tasks + issues > 0 {
        let mut parts = Vec::new();
        for (count, name) in [
            (calls, "tool call"),
            (tasks, "background task"),
            (issues, "issue"),
        ] {
            if count != 0 {
                let plural = if count == 1 { "" } else { "s" };
                parts.push(format!("{count} {name}{plural}"));
            }
        }
        return Some(parts.join(" · "));
    }
    if !thinking.is_empty() || live && work.iter().any(|w| matches!(w, Work::Reasoning(_))) {
        Some("Thinking…".into())
    } else if !live && !work.is_empty() || notices().next().is_some() {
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

    /// Whether the last turn already shows the failure `error` reports.
    pub(super) fn explains(&self, error: &str) -> bool {
        self.turns
            .last()
            .and_then(|turn| turn.fault.as_ref())
            .is_some_and(|fault| fault.guidance() == error)
    }

    /// Whether turn `index` waits for calls an earlier turn started. Input
    /// sent during a call is read once the call returns.
    pub(super) fn waits_for_calls(&self, index: usize) -> bool {
        let Some(index) = index.checked_sub(self.inherited) else {
            return false;
        };
        let requested = |turn: &read::Turn| {
            turn.events
                .iter()
                .any(|event| matches!(event.fact, Fact::RequestStarted(_)))
        };
        self.read.turns.get(index).is_some_and(|t| !requested(t))
            && self.read.calls.iter().rev().any(|call| {
                call.started.is_some()
                    && call.result.is_none()
                    && call
                        .turn
                        .is_some_and(|turn| turn < index && self.read.turns[turn].open())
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

    /// Whether the operator's message at `index` cut off the work above it.
    /// Agent messages that arrived in between are answered along with it.
    pub fn interrupts(&self, index: usize) -> bool {
        self.turns[index].operator
            && self.turns[..index]
                .iter()
                .rev()
                .find(|turn| turn.sender.is_none() || turn.takeover != Some(Takeover::Together))
                .is_some_and(|turn| turn.takeover == Some(Takeover::Interrupted))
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
                answered: 0,
                ending: None,
                takeover: None,
                fault: None,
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
                turn.save_update(turn.work.len(), reply.text().to_owned(), Some(through));
            }
            if !reply.reasoning.is_empty() {
                turn.work.push(Work::Reasoning(reply.reasoning.clone()));
            }
        }
        match fact {
            // Work goes on, so what held the turn is now part of its past.
            Fact::RequestStarted(start) if start.own() => {
                turn.work.extend(turn.fault.take().map(Work::Notice));
            }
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
                    turn.work.push(Work::Notice(Notice::new(
                        Level::Activity,
                        "Partial answer (output limit)",
                        reply.written(),
                    )));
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
                    problem: None,
                });
            }
            Fact::CallResult(result) => {
                match turn.call(&result.call_id) {
                    Work::Tool(tool) => tool.result = Some(display_result(&result.message)),
                    Work::Spawn(launch) => {
                        launch.problem = (!result.ok)
                            .then(|| notices::problem(&result.message))
                            .flatten();
                    }
                    _ => {}
                }
                if let Some(message) = syzygy_harness::codex::operator_message(result) {
                    turn.work.push(Work::Message(message.to_owned()));
                }
            }
            Fact::Returned(returned) => {
                let entry = if let Some(launch) = launched(&mut self.turns, &returned.child)
                    && let Some(status) = returned.status
                {
                    // The agent's row shows how it ended.
                    launch.problem = (status == Lifecycle::Failed)
                        .then(|| notices::problem(&returned.message))
                        .flatten();
                    None
                } else if let Some(summary) =
                    task_summary(returned.message.message.content().text())
                {
                    Some(Work::Background(preview(summary)))
                } else {
                    let carded = self.runs.iter().any(|(_, run)| *run == returned.child);
                    Notice::returned(returned, carded).map(Work::Notice)
                };
                self.turns[index + self.inherited].work.extend(entry);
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
            Fact::Notice(notice) => {
                let agent = match &notice.kind {
                    NoticeKind::ChildRecovering { child, .. }
                    | NoticeKind::ChildBlocked { child, .. } => {
                        launched(&mut self.turns, child).map(|launch| launch.name.clone())
                    }
                    _ => None,
                };
                let Some(shown) = Notice::read(notice, agent.as_deref()) else {
                    return;
                };
                let turn = &mut self.turns[index + self.inherited];
                let past = match shown.level {
                    Level::Activity | Level::Issue => Some(shown),
                    Level::Interrupted | Level::Blocked => turn.fault.replace(shown),
                };
                turn.work.extend(past.map(Work::Notice));
            }
            _ => {}
        }
    }

    /// Only the event's target and turns closed by a bulk operation changed.
    fn settle(&mut self, index: usize) {
        let read = &self.read.turns[index];
        let turn = &mut self.turns[index + self.inherited];
        let Some(end) = read.end else {
            // A resumed request can reopen a previously settled turn. Its
            // reply came before anything that has arrived since.
            if let Some(text) = turn.summary.take()
                && turn.ending.is_none()
                && !text.is_empty()
            {
                turn.save_update(turn.answered, text, turn.through);
            }
            turn.ending = None;
            turn.takeover = None;
            turn.through = None;
            return;
        };
        turn.through = end.fork_position();
        let answer = || read.answer().map(|reply| reply.written().to_owned());
        let (summary, ending) = match end.cause {
            Cause::Replied => (answer(), None),
            Cause::Stopped => (answer(), Some("Stopped")),
            // The message that took over says so.
            Cause::Steered => (answer(), None),
            Cause::Interrupted => (answer(), Some("Interrupted")),
            Cause::Filtered => (answer(), Some("Filtered")),
            Cause::Blocked => (answer(), Some("Blocked")),
            Cause::Cancelled => (answer(), Some("Cancelled")),
            Cause::Terminal | Cause::Completed => (None, Some("Completed")),
            Cause::Failed => (None, Some("Failed")),
            Cause::Joined => (None, None),
            Cause::Acknowledged => (None, Some("Acknowledged")),
        };
        turn.takeover = match end.cause {
            Cause::Steered => Some(Takeover::Interrupted),
            Cause::Joined => {
                let begun = read
                    .events
                    .iter()
                    .any(|event| matches!(&event.fact, Fact::RequestStarted(start) if start.own()));
                Some(if begun {
                    Takeover::Interrupted
                } else {
                    Takeover::Together
                })
            }
            _ => None,
        };
        turn.finish(summary.unwrap_or_default(), ending);
    }
}

/// The newest row that launched `child`, which later turns can still await.
fn launched<'a>(turns: &'a mut [Turn], child: &str) -> Option<&'a mut Spawn> {
    turns
        .iter_mut()
        .rev()
        .flat_map(|turn| turn.work.iter_mut().rev())
        .find_map(|work| match work {
            Work::Spawn(launch) if launch.child == child => Some(launch),
            _ => None,
        })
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
