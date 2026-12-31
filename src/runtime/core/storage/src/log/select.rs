//! Answering a query from entry headers, for stores that index them in memory.

use std::collections::{HashMap, HashSet};

use super::{Entry, Metadata, Query};

/// What a query can ask about an entry: everything but its body.
#[derive(Clone, Copy, Debug)]
pub struct Header<'a> {
    pub workspace: &'a str,
    pub conversation: &'a str,
    pub position: u64,
    pub id: &'a str,
    pub kind: &'a str,
    pub answers: Option<&'a str>,
    /// The parent a conversation's first entry names.
    pub parent: Option<&'a str>,
    pub metadata: &'a Metadata,
}

impl Entry {
    pub fn header(&self) -> Header<'_> {
        Header {
            workspace: &self.workspace,
            conversation: &self.conversation,
            position: self.position,
            id: &self.id,
            kind: &self.kind,
            answers: self.answers.as_deref(),
            parent: self.parent(),
            metadata: &self.metadata,
        }
    }
}

/// The rows `query` returns, in its order. `rows` are in the order they
/// landed. `unanswered` looks for answers only among them, so pass every row
/// of the conversations the query covers.
pub fn select<'a, R: Copy>(
    query: &Query<'_>,
    rows: impl DoubleEndedIterator<Item = R> + Clone,
    header: impl Fn(R) -> Header<'a>,
) -> Vec<R> {
    // The kinds of the entries that answer each entry.
    let mut answered: HashMap<(&str, &str, &str), Vec<&str>> = HashMap::new();
    if query.unanswered.is_some() {
        for row in rows.clone().map(&header) {
            if let Some(answers) = row.answers {
                answered
                    .entry((row.workspace, row.conversation, answers))
                    .or_default()
                    .push(row.kind);
            }
        }
    }
    let open = |row: &Header<'a>| {
        query.unanswered.is_none_or(|by| {
            answered
                .get(&(row.workspace, row.conversation, row.id))
                .is_none_or(|kinds| !by.is_empty() && !kinds.iter().any(|kind| by.contains(kind)))
        })
    };
    let mut seen = HashSet::new();
    let wanted = |row: &R| {
        let row = header(*row);
        matches(query, &row)
            && open(&row)
            && (!query.per_conversation || seen.insert((row.workspace, row.conversation)))
    };
    let limit = query.limit.unwrap_or(usize::MAX);
    if query.newest_first {
        rows.rev().filter(wanted).take(limit).collect()
    } else {
        rows.filter(wanted).take(limit).collect()
    }
}

/// Every condition of `query` other than `unanswered`, ordering and the
/// limits, which need the rest of the log.
fn matches(query: &Query<'_>, row: &Header<'_>) -> bool {
    query
        .workspace
        .is_none_or(|workspace| row.workspace == workspace)
        && query
            .conversation
            .is_none_or(|conversation| row.conversation == conversation)
        && (query.kinds.is_empty() || query.kinds.contains(&row.kind))
        && (query.ids.is_empty() || query.ids.contains(&row.id))
        && query
            .metadata
            .iter()
            .all(|(key, value)| row.metadata.get(*key).map(String::as_str) == Some(*value))
        && query.parent.is_none_or(|parent| row.parent == Some(parent))
        && query
            .answers
            .is_none_or(|answers| row.answers == Some(answers))
        && query.after.is_none_or(|after| row.position > after)
        && query.before.is_none_or(|before| row.position < before)
}
