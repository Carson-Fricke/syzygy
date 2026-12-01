//! A conversation's append-only log. The writer names each entry and the store
//! numbers it. A writer that decided from what it read names the last entry it
//! saw, so its append fails if anything landed since.

use std::{collections::HashMap, error::Error as StdError, fmt};

use serde_json::Value;

/// An entry a writer proposes. Retrying with the same id, kind and body joins
/// the first write instead of adding another entry.
#[derive(Clone, Copy, Debug)]
pub struct NewEntry<'a> {
    pub id: &'a str,
    pub kind: &'a str,
    pub body: &'a Value,
}

/// A committed entry and the position the store gave it.
#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub sequence: u64,
    pub id: String,
    pub kind: String,
    pub body: Value,
}

/// Where an append landed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Appended {
    pub sequence: u64,
    /// False when the entry was already committed, possibly by an earlier
    /// attempt whose outcome was unknown. A joined entry never grants
    /// permission to repeat the effect it records.
    pub new: bool,
}

#[derive(Debug)]
pub enum LogError {
    /// The entry id was already committed with a different kind or body.
    Reused,
    /// Another entry landed after the one the writer expected to follow.
    Stale,
    /// The store failed, or could not tell whether a write committed.
    Store(Box<dyn StdError + Send + Sync>),
}

impl fmt::Display for LogError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Reused => f.write_str("a log entry id was reused for different content"),
            Self::Stale => f.write_str("the conversation changed since it was read"),
            Self::Store(error) => write!(f, "conversation storage failed: {error}"),
        }
    }
}

impl StdError for LogError {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        match self {
            Self::Store(error) => Some(error.as_ref()),
            Self::Reused | Self::Stale => None,
        }
    }
}

pub trait ConversationLog {
    /// Append to `conversation`. With `after`, the append lands only while the
    /// last entry is still that sequence, with zero meaning an empty log. An
    /// entry already committed under the same id joins regardless. A write
    /// whose outcome is unknown is checked by reading its id back, never by
    /// writing it again.
    fn append(
        &mut self,
        conversation: &str,
        after: Option<u64>,
        entry: NewEntry<'_>,
    ) -> Result<Appended, LogError>;

    /// Up to `limit` entries after the `after` sequence, oldest first.
    fn read_after(
        &self,
        conversation: &str,
        after: u64,
        limit: usize,
    ) -> Result<Vec<Entry>, LogError>;

    /// Every conversation with at least one entry, in name order.
    fn conversations(&self) -> Result<Vec<String>, LogError>;
}

/// A log held in memory, for tests and short-lived hosts.
#[derive(Default)]
pub struct MemoryLog {
    entries: HashMap<String, Vec<Entry>>,
}

impl ConversationLog for MemoryLog {
    fn append(
        &mut self,
        conversation: &str,
        after: Option<u64>,
        entry: NewEntry<'_>,
    ) -> Result<Appended, LogError> {
        let entries = self.entries.entry(conversation.to_owned()).or_default();
        if let Some(existing) = entries.iter().find(|existing| existing.id == entry.id) {
            return if existing.kind == entry.kind && existing.body == *entry.body {
                Ok(Appended {
                    sequence: existing.sequence,
                    new: false,
                })
            } else {
                Err(LogError::Reused)
            };
        }
        let last = entries.len() as u64;
        if after.is_some_and(|after| after != last) {
            return Err(LogError::Stale);
        }
        entries.push(Entry {
            sequence: last + 1,
            id: entry.id.to_owned(),
            kind: entry.kind.to_owned(),
            body: entry.body.clone(),
        });
        Ok(Appended {
            sequence: last + 1,
            new: true,
        })
    }

    fn read_after(
        &self,
        conversation: &str,
        after: u64,
        limit: usize,
    ) -> Result<Vec<Entry>, LogError> {
        Ok(self
            .entries
            .get(conversation)
            .into_iter()
            .flatten()
            .filter(|entry| entry.sequence > after)
            .take(limit)
            .cloned()
            .collect())
    }

    fn conversations(&self) -> Result<Vec<String>, LogError> {
        let mut conversations: Vec<String> = self
            .entries
            .iter()
            .filter(|(_, entries)| !entries.is_empty())
            .map(|(conversation, _)| conversation.clone())
            .collect();
        conversations.sort();
        Ok(conversations)
    }
}

/// A borrowed log works like the log itself, so a host can keep its store
/// across several timelines.
impl<L: ConversationLog + ?Sized> ConversationLog for &mut L {
    fn append(
        &mut self,
        conversation: &str,
        after: Option<u64>,
        entry: NewEntry<'_>,
    ) -> Result<Appended, LogError> {
        (**self).append(conversation, after, entry)
    }

    fn read_after(
        &self,
        conversation: &str,
        after: u64,
        limit: usize,
    ) -> Result<Vec<Entry>, LogError> {
        (**self).read_after(conversation, after, limit)
    }

    fn conversations(&self) -> Result<Vec<String>, LogError> {
        (**self).conversations()
    }
}
