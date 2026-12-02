//! A log held in memory, for tests and short-lived hosts.

use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, Weak},
    time::Duration,
};

use super::{
    Appended, Changed, Entry, Found, Hold, Holding, Log, LogError, Plan, Query, Watch, Write,
    combine, plan, require, selects, validate,
};

#[derive(Default)]
pub struct MemoryLog {
    /// Every entry in the order it landed.
    entries: Mutex<Vec<Entry>>,
    holds: Arc<Mutex<HashSet<String>>>,
    watchers: Mutex<Vec<Weak<Feed>>>,
}

impl MemoryLog {
    /// Tell every live watcher about these conversations.
    fn announce<'a>(&self, workspace: &str, conversations: impl IntoIterator<Item = &'a str>) {
        let changes: Vec<_> = conversations
            .into_iter()
            .map(|conversation| Changed {
                workspace: workspace.to_owned(),
                conversation: conversation.to_owned(),
            })
            .collect();
        lock(&self.watchers).retain(|feed| {
            let Some(feed) = feed.upgrade() else {
                return false;
            };
            lock(&feed.changes).extend(changes.iter().cloned());
            feed.arrived.notify_all();
            true
        });
    }
}

impl Log for MemoryLog {
    fn append(&self, workspace: &str, writes: &[Write<'_>]) -> Result<Vec<Appended>, LogError> {
        validate(workspace, writes)?;
        let mut entries = lock(&self.entries);
        let plans = writes
            .iter()
            .map(|write| {
                let named: HashSet<&str> = write
                    .entries
                    .iter()
                    .flat_map(|entry| {
                        std::iter::once(entry.id.as_str()).chain(entry.answers.as_deref())
                    })
                    .collect();
                let mut found = Found::default();
                for entry in entries.iter().filter(|entry| {
                    entry.workspace == workspace && entry.conversation == write.conversation
                }) {
                    found.newest = found.newest.max(entry.position);
                    if named.contains(entry.id.as_str()) {
                        found.entries.push(entry.clone());
                    }
                }
                plan(write, &found)
            })
            .collect::<Result<Vec<_>, _>>()?;
        if let Some(joined) = combine(&plans)? {
            return Ok(joined);
        }
        let mut appended = Vec::new();
        for (write, plan) in writes.iter().zip(plans) {
            let Plan::Append(first) = plan else {
                unreachable!("combine returns joins only when every plan joins");
            };
            for (position, entry) in (first..).zip(write.entries) {
                entries.push(Entry {
                    workspace: workspace.to_owned(),
                    conversation: write.conversation.to_owned(),
                    position,
                    id: entry.id.clone(),
                    kind: entry.kind.clone(),
                    answers: entry.answers.clone(),
                    metadata: entry.metadata.clone(),
                    body: entry.body.clone(),
                });
                appended.push(Appended {
                    position,
                    new: true,
                });
            }
        }
        drop(entries);
        self.announce(workspace, writes.iter().map(|write| write.conversation));
        Ok(appended)
    }

    fn read(&self, query: &Query<'_>) -> Result<Vec<Entry>, LogError> {
        let entries = lock(&self.entries);
        // The kinds of the entries that answer each entry.
        let mut answered: HashMap<(&str, &str, &str), Vec<&str>> = HashMap::new();
        if query.unanswered.is_some() {
            for entry in entries.iter() {
                if let Some(answers) = &entry.answers {
                    answered
                        .entry((&entry.workspace, &entry.conversation, answers))
                        .or_default()
                        .push(&entry.kind);
                }
            }
        }
        let open = |entry: &Entry| {
            query.unanswered.is_none_or(|by| {
                answered
                    .get(&(
                        entry.workspace.as_str(),
                        entry.conversation.as_str(),
                        entry.id.as_str(),
                    ))
                    .is_none_or(|kinds| {
                        !by.is_empty() && !kinds.iter().any(|kind| by.contains(kind))
                    })
            })
        };
        let ordered: Box<dyn Iterator<Item = &Entry>> = if query.newest_first {
            Box::new(entries.iter().rev())
        } else {
            Box::new(entries.iter())
        };
        Ok(ordered
            .filter(|entry| selects(query, entry) && open(entry))
            .take(query.limit.unwrap_or(usize::MAX))
            .cloned()
            .collect())
    }

    fn hold(&self, key: &str) -> Result<Option<Hold>, LogError> {
        require(key, "hold key")?;
        if !lock(&self.holds).insert(key.to_owned()) {
            return Ok(None);
        }
        Ok(Some(Hold::new(Release {
            key: key.to_owned(),
            holds: Arc::clone(&self.holds),
        })))
    }

    fn watch(&self) -> Result<Box<dyn Watch>, LogError> {
        let feed = Arc::new(Feed::default());
        lock(&self.watchers).push(Arc::downgrade(&feed));
        Ok(Box::new(MemoryWatch(feed)))
    }

    fn remove(&self, workspace: &str, conversations: &[&str]) -> Result<(), LogError> {
        require(workspace, "workspace")?;
        for conversation in conversations {
            require(conversation, "conversation")?;
        }
        lock(&self.entries).retain(|entry| {
            entry.workspace != workspace || !conversations.contains(&entry.conversation.as_str())
        });
        self.announce(workspace, conversations.iter().copied());
        Ok(())
    }
}

struct Release {
    key: String,
    holds: Arc<Mutex<HashSet<String>>>,
}

impl Holding for Release {}

impl Drop for Release {
    fn drop(&mut self) {
        lock(&self.holds).remove(&self.key);
    }
}

#[derive(Default)]
struct Feed {
    changes: Mutex<Vec<Changed>>,
    arrived: Condvar,
}

struct MemoryWatch(Arc<Feed>);

impl Watch for MemoryWatch {
    fn wait(&mut self, timeout: Duration) -> Result<Vec<Changed>, LogError> {
        let changes = lock(&self.0.changes);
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

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}
