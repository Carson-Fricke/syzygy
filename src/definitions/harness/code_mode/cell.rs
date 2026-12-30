//! What a running script and the calls that read it share: the output it has
//! made since the last call, and whether it has ended or must stop.

use std::{
    mem::take,
    sync::{
        Condvar, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use runtime::{
    contracts::model::{Part, ToolEffect},
    engine::{Append, ToolFailure, ToolOutcome},
};

use crate::codex::{approx_token_count, truncate, truncate_middle};

/// How long a script may live, from its `exec` call.
pub const LIFETIME: Duration = Duration::from_secs(120);
/// How much text one call can collect, in bytes.
const TEXT: usize = 512 * 1024;
/// How much image data one call can collect, in base64 bytes.
const IMAGES: usize = 32 * 1024 * 1024;

/// What a script did between two calls that read it.
#[derive(Default)]
pub struct Output {
    /// The items it emitted, in order.
    items: Vec<Part>,
    text: usize,
    images: usize,
    /// Text items past the limit.
    omitted: usize,
    pub effects: Vec<ToolEffect>,
    pub appends: Vec<Append>,
}

/// How a script ended.
pub enum End {
    Completed,
    Failed(String),
    /// A tool it called ends the turn or answers later: its outcome is the
    /// whole call's.
    Handed(Box<ToolOutcome>),
}

#[derive(Default)]
struct State {
    /// Whether a call is waiting for output. A yield nobody waits for does
    /// nothing, as in Codex.
    watched: bool,
    /// What `yield_control` handed to the call that waits.
    yielded: Option<Output>,
    output: Output,
    end: Option<End>,
}

pub struct Cell {
    state: Mutex<State>,
    changed: Condvar,
    cancelled: AtomicBool,
    pub expires: Instant,
}

impl Cell {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(State {
                watched: true,
                ..State::default()
            }),
            changed: Condvar::new(),
            cancelled: AtomicBool::new(false),
            expires: Instant::now() + LIFETIME,
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Wait for a change, until `until` at the latest.
    fn wait<'a>(
        &self,
        state: MutexGuard<'a, State>,
        until: Instant,
    ) -> Option<MutexGuard<'a, State>> {
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return None;
        }
        let waited = self.changed.wait_timeout(state, left);
        Some(waited.unwrap_or_else(PoisonError::into_inner).0)
    }

    /// Why the script may not go on, if it may not.
    pub fn stopped(&self) -> Option<String> {
        if self.cancelled.load(Ordering::Acquire) {
            Some("exec cell terminated".into())
        } else {
            self.expired()
        }
    }

    fn expired(&self) -> Option<String> {
        (Instant::now() >= self.expires)
            .then(|| format!("exec stopped after {} seconds", LIFETIME.as_secs()))
    }

    /// Sleep until `until`, or until the script must stop.
    pub fn sleep(&self, until: Instant) {
        let mut state = self.state();
        while self.stopped().is_none() {
            match self.wait(state, until.min(self.expires)) {
                Some(next) => state = next,
                None => return,
            }
        }
    }

    pub fn text(&self, text: String) {
        let output = &mut self.state().output;
        let room = TEXT.saturating_sub(output.text);
        if room < 1024 {
            output.omitted += 1;
            return;
        }
        let text = truncate(&text, room / 4);
        output.text += text.len() + 1;
        output.items.push(Part::Text { text });
    }

    /// Emit an image, unless the call already holds too much image data.
    pub fn image(&self, media_type: &str, data: &str) -> Result<(), String> {
        let output = &mut self.state().output;
        if output.images + data.len() > IMAGES {
            return Err(format!(
                "image output is limited to {} MiB per exec or wait call",
                IMAGES >> 20
            ));
        }
        output.images += data.len();
        output.items.push(Part::Image {
            media_type: media_type.into(),
            data: data.into(),
        });
        Ok(())
    }

    /// Keep what a nested call did, for the log.
    pub fn record(&self, outcome: &mut ToolOutcome) {
        let output = &mut self.state().output;
        output.effects.append(&mut outcome.effects);
        output.appends.append(&mut outcome.appends);
    }

    /// Hand the output so far to the call that waits, while the script runs.
    pub fn yield_now(&self) {
        let mut state = self.state();
        if state.watched {
            state.watched = false;
            state.yielded = Some(take(&mut state.output));
            self.changed.notify_all();
        }
    }

    pub fn end(&self, end: End) {
        self.state().end = Some(end);
        self.changed.notify_all();
    }

    /// Wait up to `delay` for the script to yield or end. Gives what it did
    /// since the last call, and how it ended if it has.
    pub fn observe(&self, delay: Duration) -> (Output, Option<End>) {
        let now = Instant::now();
        let until = now.checked_add(delay).unwrap_or(self.expires);
        let mut state = self.state();
        state.watched |= state.yielded.is_none();
        loop {
            if let Some(output) = state.yielded.take() {
                return (output, None);
            }
            if state.end.is_some() {
                return (take(&mut state.output), state.end.take());
            }
            match self.wait(state, until.min(self.expires)) {
                Some(next) => state = next,
                None => break,
            }
        }
        let mut state = self.state();
        state.watched = false;
        let output = state
            .yielded
            .take()
            .unwrap_or_else(|| take(&mut state.output));
        (output, self.expired().map(End::Failed))
    }

    /// Stop the script. Gives what it did since the last call, and how it
    /// ended if it already had.
    pub fn terminate(&self) -> (Output, Option<End>) {
        let mut state = self.state();
        // Keep the lock through the snapshot. Otherwise the awakened worker
        // can publish the cancellation itself as a pre-existing script error.
        self.cancelled.store(true, Ordering::Release);
        self.changed.notify_all();
        (take(&mut state.output), state.end.take())
    }
}

/// A call's answer: Codex's status header, then what the script emitted, cut
/// to `tokens`.
pub fn answer(
    status: &str,
    started: Instant,
    output: Output,
    end: Option<End>,
    tokens: usize,
) -> ToolOutcome {
    let mut items = output.items;
    if output.omitted > 0 {
        items.push(Part::Text {
            text: format!(
                "[exec output limit reached: omitted {} text items]",
                output.omitted
            ),
        });
    }
    let (status, mut outcome) = match end {
        None => (status, ToolOutcome::ok("")),
        Some(End::Completed) => ("Script completed", ToolOutcome::ok("")),
        Some(End::Failed(error)) => {
            items.push(Part::Text {
                text: format!("Script error:\n{error}"),
            });
            ("Script failed", ToolOutcome::default())
        }
        Some(End::Handed(mut outcome)) => {
            let text = take(&mut outcome.text);
            items.push(Part::Text { text });
            items.append(&mut outcome.parts);
            ("Script terminated", *outcome)
        }
    };
    let text = format!(
        "{status}\nWall time {:.1} seconds\nOutput:\n",
        started.elapsed().as_secs_f64()
    );
    let items = budget(items, tokens);
    // An exec emission is a separate content part, even next to other text.
    outcome.result.insert("preserve_parts".into(), true.into());
    if !outcome.ok {
        // Hosts show a failure's message in place of the text.
        let failure = outcome
            .failure
            .get_or_insert_with(|| ToolFailure::new("exec", ""));
        failure.message.clone_from(&text);
    }
    outcome.text = text;
    outcome.parts = items;
    outcome.effects.splice(0..0, output.effects);
    outcome.appends.splice(0..0, output.appends);
    outcome
}

/// Cut `items` to `tokens` as Codex does (`utils/output-truncation`): text
/// alone as a whole from its middle, and text among images item by item,
/// keeping every image.
fn budget(items: Vec<Part>, tokens: usize) -> Vec<Part> {
    let texts: Option<Vec<&str>> = items
        .iter()
        .map(|item| match item {
            Part::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    if let Some(texts) = texts {
        let joined = texts.join("\n");
        if approx_token_count(&joined) <= tokens {
            return items;
        }
        let text = truncate(&joined, tokens);
        return vec![Part::Text { text }];
    }
    let mut kept = Vec::with_capacity(items.len());
    let (mut left, mut omitted) = (tokens, 0);
    for item in items {
        match item {
            Part::Text { text } if text.is_empty() => {}
            Part::Text { .. } if left == 0 => omitted += 1,
            Part::Text { text } => {
                let cost = approx_token_count(&text);
                let text = truncate_middle(&text, left);
                left = left.saturating_sub(cost);
                kept.push(Part::Text { text });
            }
            image => kept.push(image),
        }
    }
    if omitted > 0 {
        kept.push(Part::Text {
            text: format!("[omitted {omitted} text items ...]"),
        });
    }
    kept
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn termination_keeps_errors_published_before_the_stop() {
        let cell = Cell::new();
        cell.text("before".into());
        cell.end(End::Failed("script error".into()));
        let (output, end) = cell.terminate();
        assert!(matches!(end, Some(End::Failed(message)) if message == "script error"));
        assert_eq!(output.items[0].to_text(), "before");
    }

    #[test]
    fn termination_excludes_the_error_it_triggers() {
        let cell = Cell::new();
        let (_, end) = std::thread::scope(|scope| {
            scope.spawn(|| {
                cell.sleep(Instant::now() + Duration::from_secs(5));
                cell.end(End::Failed(cell.stopped().unwrap()));
            });
            cell.terminate()
        });
        assert!(end.is_none());
    }
}
