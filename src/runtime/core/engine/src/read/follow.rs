//! Following conversations' events as they land.

use std::{
    collections::{BTreeMap, BTreeSet},
    time::{Duration, Instant},
};

use syzygy_runtime_storage::Watch;

use super::{Event, PAGE};
use crate::{Engine, Error, Window};

/// The events of the conversations it follows: what each holds past its
/// cursor, then what lands later. It watches the log from its creation, so
/// nothing that lands after `Engine::follow` returns is missed, and one
/// follow serves any number of conversations.
pub struct Follow {
    engine: Engine,
    watch: Box<dyn Watch>,
    /// Each followed conversation's newest position read.
    cursors: BTreeMap<String, u64>,
    /// Followed conversations that may hold events past their cursor.
    due: BTreeSet<String>,
}

impl Follow {
    pub(super) fn new(engine: Engine) -> Result<Self, Error> {
        let watch = engine.watch()?;
        Ok(Self {
            engine,
            watch,
            cursors: BTreeMap::new(),
            due: BTreeSet::new(),
        })
    }

    /// Follow `conversation` from just past position `after`; zero follows
    /// its whole log.
    pub fn add(&mut self, conversation: impl Into<String>, after: u64) {
        let conversation = conversation.into();
        self.due.insert(conversation.clone());
        self.cursors.insert(conversation, after);
    }

    pub fn remove(&mut self, conversation: &str) {
        self.cursors.remove(conversation);
        self.due.remove(conversation);
    }

    /// The newest position read from `conversation`, while it is followed.
    pub fn position(&self, conversation: &str) -> Option<u64> {
        self.cursors.get(conversation).copied()
    }

    /// The followed conversations' next events, oldest first within each
    /// conversation. When none are waiting, it waits up to `timeout` for
    /// some to land, and returns none if none did.
    pub fn next(&mut self, timeout: Duration) -> Result<Vec<Event>, Error> {
        let deadline = Instant::now() + timeout;
        loop {
            let events = self.read()?;
            let left = deadline.saturating_duration_since(Instant::now());
            if !events.is_empty() || left.is_zero() {
                return Ok(events);
            }
            for changed in self.watch.wait(left)? {
                if changed.workspace == self.engine.workspace()
                    && self.cursors.contains_key(&changed.conversation)
                {
                    self.due.insert(changed.conversation);
                }
            }
        }
    }

    /// A page from each conversation that may hold events. A read that
    /// fails moves no cursor, so the next call reads the same events again.
    fn read(&mut self) -> Result<Vec<Event>, Error> {
        let mut events = Vec::new();
        let mut read = Vec::new();
        for conversation in &self.due {
            let Some(&after) = self.cursors.get(conversation) else {
                continue;
            };
            let window = Window {
                after: Some(after),
                limit: Some(PAGE),
                ..Window::default()
            };
            let page = self.engine.events(conversation, window)?;
            let newest = page.last().map(|event| event.position);
            read.push((conversation.clone(), newest, page.len() == PAGE));
            events.extend(page);
        }
        for (conversation, newest, full) in read {
            if !full {
                self.due.remove(&conversation);
            }
            if let Some(newest) = newest {
                self.cursors.insert(conversation, newest);
            }
        }
        Ok(events)
    }
}
