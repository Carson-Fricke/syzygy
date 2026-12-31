//! Telling this process's watches which conversations changed.

use std::{
    collections::HashSet,
    sync::{Arc, Condvar, Mutex, PoisonError, Weak},
    time::Duration,
};

use super::{Changed, LogError, Watch};

/// The live subscriptions to one log.
#[derive(Default)]
pub struct Feeds(Mutex<Vec<Weak<Feed>>>);

#[derive(Default)]
struct Feed {
    changes: Mutex<Vec<Changed>>,
    arrived: Condvar,
}

impl Feeds {
    /// Receive every change announced from now on.
    pub fn subscribe(&self) -> Subscription {
        let feed = Arc::new(Feed::default());
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(Arc::downgrade(&feed));
        Subscription(feed)
    }

    pub fn announce(&self, changes: &[Changed]) {
        if changes.is_empty() {
            return;
        }
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|feed| {
                let Some(feed) = feed.upgrade() else {
                    return false;
                };
                feed.changes
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .extend(changes.iter().cloned());
                feed.arrived.notify_all();
                true
            });
    }
}

/// A watch over what `Feeds::announce` reports.
pub struct Subscription(Arc<Feed>);

impl Watch for Subscription {
    fn wait(&mut self, timeout: Duration) -> Result<Vec<Changed>, LogError> {
        let changes = self
            .0
            .changes
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let (mut changes, _) = self
            .0
            .arrived
            .wait_timeout_while(changes, timeout, |changes| changes.is_empty())
            .unwrap_or_else(PoisonError::into_inner);
        let mut seen = HashSet::new();
        Ok(changes
            .drain(..)
            .filter(|changed| seen.insert(changed.clone()))
            .collect())
    }
}
