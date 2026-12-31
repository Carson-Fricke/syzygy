//! A log held in memory, for tests and short-lived hosts.

use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use super::{
    Appended, Changed, Entry, Feeds, Found, Hold, Holding, Log, LogError, Plan, Query, Watch,
    Write, combine, plan, require, select, validate,
};

#[derive(Default)]
pub struct MemoryLog {
    /// Every entry in the order it landed.
    journal: Mutex<Journal>,
    holds: Arc<Mutex<HashSet<String>>>,
    feeds: Feeds,
}

#[derive(Default)]
struct Journal {
    entries: Vec<Entry>,
    heads: HashMap<String, HashMap<String, super::Revision>>,
    next_generation: u64,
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
        self.feeds.announce(&changes);
    }
}

impl Log for MemoryLog {
    fn append(&self, workspace: &str, writes: &[Write<'_>]) -> Result<Vec<Appended>, LogError> {
        validate(workspace, writes)?;
        let mut journal = lock(&self.journal);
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
                for entry in journal.entries.iter().filter(|entry| {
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
        let mut changed = Vec::new();
        for (write, plan) in writes.iter().zip(plans) {
            let Plan::Append(first) = plan else {
                continue;
            };
            changed.push(write.conversation);
            for (position, entry) in (first..).zip(write.entries) {
                journal.entries.push(Entry {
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
            let Journal {
                entries,
                heads,
                next_generation,
            } = &mut *journal;
            let last = entries.last().expect("an append has entries");
            let head = heads
                .entry(workspace.to_owned())
                .or_default()
                .entry(write.conversation.to_owned())
                .or_insert_with(|| {
                    *next_generation += 1;
                    super::Revision {
                        generation: *next_generation,
                        position: 0,
                        id: String::new(),
                    }
                });
            head.id.clone_from(&last.id);
            head.position = last.position;
        }
        drop(journal);
        self.announce(workspace, changed);
        Ok(appended)
    }

    fn revision(&self, workspace: &str, id: &str) -> Result<Option<super::Revision>, LogError> {
        Ok(lock(&self.journal)
            .heads
            .get(workspace)
            .and_then(|heads| heads.get(id))
            .cloned())
    }

    fn read(&self, query: &Query<'_>) -> Result<Vec<Entry>, LogError> {
        let journal = lock(&self.journal);
        Ok(select(query, journal.entries.iter(), Entry::header)
            .into_iter()
            .map(|entry| {
                if !query.omit_bodies.contains(&entry.kind.as_str()) {
                    return entry.clone();
                }
                Entry {
                    workspace: entry.workspace.clone(),
                    conversation: entry.conversation.clone(),
                    position: entry.position,
                    id: entry.id.clone(),
                    kind: entry.kind.clone(),
                    answers: entry.answers.clone(),
                    metadata: entry.metadata.clone(),
                    body: serde_json::Value::Null,
                }
            })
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

    fn hold_many_in(
        &self,
        workspace: &str,
        keys: &[String],
    ) -> Result<Option<Vec<Hold>>, LogError> {
        keys.iter()
            .map(|key| self.hold_in(workspace, key))
            .collect()
    }

    fn watch(&self) -> Result<Box<dyn Watch>, LogError> {
        Ok(Box::new(self.feeds.subscribe()))
    }

    fn remove(&self, workspace: &str, conversations: &[&str]) -> Result<(), LogError> {
        require(workspace, "workspace")?;
        for conversation in conversations {
            require(conversation, "conversation")?;
        }
        let mut journal = lock(&self.journal);
        if let Some(heads) = journal.heads.get_mut(workspace) {
            for id in conversations {
                heads.remove(*id);
            }
            if heads.is_empty() {
                journal.heads.remove(workspace);
            }
        }
        journal.entries.retain(|entry| {
            entry.workspace != workspace || !conversations.contains(&entry.conversation.as_str())
        });
        drop(journal);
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

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}
