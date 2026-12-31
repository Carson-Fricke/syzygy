//! Every entry's header and place, in memory and in a shared file.
//!
//! The file gives the order of appends and tells other processes about them.
//! Conversation files stay the record: whatever the index lacks or has wrong
//! is read back from them.

use std::{
    collections::HashMap,
    fs::File,
    io::{self, Read, Seek, SeekFrom, Write},
    path::Path,
};

use serde::{Deserialize, Serialize};
use syzygy_runtime_storage::{Changed, Header, Query, select};

use super::record::Row;
use crate::gate::open;

/// The entries an append adds to each conversation, in the order of its writes.
pub(super) type Written = Vec<(String, Vec<Row>)>;

/// One line of the index.
#[derive(Default, Serialize, Deserialize)]
pub(super) struct Change {
    pub commit: u64,
    #[serde(default)]
    pub workspace: String,
    /// Its bytes may not have reached the disk.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub relaxed: bool,
    /// Conversations that end here, before `written` starts any again.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub removed: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub written: Written,
}

#[derive(Default)]
pub(super) struct Conversation {
    pub rows: Vec<Row>,
    ids: HashMap<String, usize>,
    /// The bytes known to have reached the disk.
    pub settled: u64,
}

impl Conversation {
    pub fn end(&self) -> u64 {
        self.rows.last().map_or(0, |row| row.at + row.len)
    }

    pub fn row(&self, id: &str) -> Option<&Row> {
        self.ids.get(id).map(|index| &self.rows[*index])
    }
}

/// An entry with the workspace and conversation it is in.
pub(super) type Placed<'a> = (&'a str, &'a str, &'a Row);

fn header<'a>((workspace, conversation, row): Placed<'a>) -> Header<'a> {
    Header {
        workspace,
        conversation,
        position: row.position,
        id: &row.id,
        kind: &row.kind,
        answers: row.answers.as_deref(),
        parent: row.parent.as_deref(),
        metadata: &row.metadata,
    }
}

pub(super) struct Index {
    file: File,
    /// The bytes of the file that are applied.
    read: u64,
    /// The newest append.
    pub last: u64,
    workspaces: HashMap<String, HashMap<String, Conversation>>,
}

impl Index {
    pub fn open(path: &Path) -> io::Result<Self> {
        Ok(Self {
            file: open(path)?,
            read: 0,
            last: 0,
            workspaces: HashMap::new(),
        })
    }

    /// Whether nothing was ever recorded here.
    pub fn is_empty(&self) -> bool {
        self.read == 0
    }

    pub fn conversation(&self, workspace: &str, conversation: &str) -> Option<&Conversation> {
        self.workspaces.get(workspace)?.get(conversation)
    }

    /// The indexed length of a conversation's file.
    pub fn end(&self, workspace: &str, conversation: &str) -> u64 {
        self.conversation(workspace, conversation)
            .map_or(0, Conversation::end)
    }

    pub fn conversations(&self) -> impl Iterator<Item = (&str, &str)> {
        self.workspaces.iter().flat_map(|(workspace, inside)| {
            inside
                .keys()
                .map(|conversation| (workspace.as_str(), conversation.as_str()))
        })
    }

    /// Apply the lines other processes added. `None` when one makes no sense.
    pub fn catch_up(&mut self) -> io::Result<Option<Vec<Changed>>> {
        let length = self.file.metadata()?.len();
        if length == self.read {
            return Ok(Some(Vec::new()));
        }
        if length < self.read {
            // Another program replaced the file, so read it from its start.
            self.workspaces.clear();
            self.read = 0;
        }
        self.file.seek(SeekFrom::Start(self.read))?;
        let mut bytes = Vec::new();
        self.file.read_to_end(&mut bytes)?;
        let mut changed = Vec::new();
        for line in bytes.split_inclusive(|byte| *byte == b'\n') {
            if !line.ends_with(b"\n") {
                break; // still being written, or cut short by a crash
            }
            let applied = serde_json::from_slice(line)
                .ok()
                .and_then(|change| self.apply(change));
            let Some(applied) = applied else {
                return Ok(None);
            };
            changed.extend(applied);
            self.read += line.len() as u64;
        }
        Ok(Some(changed))
    }

    /// Drop what follows the applied lines. Only the gate's holder may.
    pub fn trim(&mut self) -> io::Result<()> {
        if self.file.metadata()?.len() != self.read {
            self.file.set_len(self.read)?;
        }
        Ok(())
    }

    /// Record and apply `changes`. Only the gate's holder may.
    pub fn publish(&mut self, changes: Vec<Change>) -> io::Result<Vec<Changed>> {
        let mut text = Vec::new();
        for change in &changes {
            serde_json::to_writer(&mut text, change)?;
            text.push(b'\n');
        }
        self.file.seek(SeekFrom::Start(self.read))?;
        self.file.write_all(&text)?;
        let mut changed = Vec::new();
        for change in changes {
            changed.extend(self.apply(change).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "an append does not follow its conversation's entries",
                )
            })?);
        }
        self.read += text.len() as u64;
        Ok(changed)
    }

    pub fn sync(&self) -> io::Result<()> {
        self.file.sync_data()
    }

    /// `None`, with nothing applied, when the rows do not follow those here.
    fn apply(&mut self, mut change: Change) -> Option<Vec<Changed>> {
        let inside = self.workspaces.entry(change.workspace.clone()).or_default();
        for (name, rows) in &change.written {
            let (mut position, mut end) = inside
                .get(name)
                .filter(|_| !change.removed.contains(name))
                .map_or((0, 0), |held| (held.rows.len() as u64, held.end()));
            for row in rows {
                if row.position != position + 1 || row.at != end {
                    return None;
                }
                position += 1;
                end += row.len;
            }
        }
        let changed = change
            .removed
            .iter()
            .chain(change.written.iter().map(|(name, _)| name))
            .map(|conversation| Changed {
                workspace: change.workspace.clone(),
                conversation: conversation.clone(),
            })
            .collect();
        for name in &change.removed {
            inside.remove(name);
        }
        self.last = self.last.max(change.commit);
        for (nth, (name, rows)) in change.written.iter_mut().enumerate() {
            let held = inside.entry(std::mem::take(name)).or_default();
            for mut row in rows.drain(..) {
                if row.commit == 0 {
                    row.commit = change.commit;
                    row.nth = nth as u64;
                }
                self.last = self.last.max(row.commit);
                held.ids.insert(row.id.clone(), held.rows.len());
                held.rows.push(row);
            }
            if !change.relaxed {
                held.settled = held.end();
            }
        }
        Some(changed)
    }

    /// The entries `query` returns, in its order.
    pub fn select(&self, query: &Query<'_>) -> Vec<Placed<'_>> {
        if let (Some(workspace), Some(conversation)) = (query.workspace, query.conversation) {
            let Some((workspace, inside)) = self.workspaces.get_key_value(workspace) else {
                return Vec::new();
            };
            let Some((conversation, held)) = inside.get_key_value(conversation) else {
                return Vec::new();
            };
            let rows = window(query, &held.rows)
                .iter()
                .map(|row| (workspace.as_str(), conversation.as_str(), row));
            return select(query, rows, header);
        }
        // Answers stay within a conversation, so filter each on its own,
        // then put what is left in the order it landed.
        let filter = Query {
            newest_first: false,
            per_conversation: false,
            limit: None,
            ..*query
        };
        let mut rows: Vec<Placed<'_>> = Vec::new();
        for (workspace, inside) in &self.workspaces {
            if query.workspace.is_some_and(|wanted| wanted != workspace) {
                continue;
            }
            for (conversation, held) in inside {
                if query
                    .conversation
                    .is_some_and(|wanted| wanted != conversation)
                {
                    continue;
                }
                let held = held
                    .rows
                    .iter()
                    .map(|row| (workspace.as_str(), conversation.as_str(), row));
                rows.extend(select(&filter, held, header));
            }
        }
        rows.sort_unstable_by_key(|(workspace, conversation, row)| {
            (row.commit, row.nth, row.position, *workspace, *conversation)
        });
        let order = Query {
            newest_first: query.newest_first,
            per_conversation: query.per_conversation,
            limit: query.limit,
            ..Query::everywhere()
        };
        select(&order, rows.iter().copied(), header)
    }
}

/// The rows between the query's bounds. An answer may lie outside them, so a
/// query for unanswered entries gets every row.
fn window<'a>(query: &Query<'_>, rows: &'a [Row]) -> &'a [Row] {
    if query.unanswered.is_some() {
        return rows;
    }
    let bound = |position: u64| usize::try_from(position).unwrap_or(usize::MAX);
    let from = bound(query.after.unwrap_or(0)).min(rows.len());
    let until = query
        .before
        .map_or(rows.len(), |before| bound(before.saturating_sub(1)))
        .min(rows.len());
    &rows[from..until.max(from)]
}
