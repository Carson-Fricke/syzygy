//! Reading entries' bodies from the places the index names.

use std::{collections::HashMap, fs::File, io};

use serde_json::{Map, Value};
use syzygy_runtime_storage::{CONVERSATION, Entry, LogError};

use super::{index::Placed, record::Stored, recovery::Key};
use crate::{
    failed,
    open::{OpenFiles, read_at},
    paths::Paths,
};

/// Lines this close are read together, up to this many bytes at once.
const GAP: u64 = 64 << 10;
const CHUNK: u64 = 8 << 20;

/// A wanted entry's number, and its line's first byte and length.
type Place = (usize, u64, u64);

/// An entry to return, and where its body is if it still needs one.
pub(super) struct Wanted {
    entry: Entry,
    commit: u64,
    at: u64,
    len: u64,
    body: bool,
}

impl Wanted {
    pub fn new((workspace, conversation, row): Placed<'_>, body: bool) -> Self {
        // A first entry holds its parent and nothing else.
        let first = row.kind == CONVERSATION;
        let mut known = Value::Null;
        if first && body {
            let parent = row.parent.clone().map(Value::String);
            known = Value::Object(Map::from_iter(
                parent.map(|parent| ("parent".to_owned(), parent)),
            ));
        }
        Self {
            entry: Entry {
                workspace: workspace.to_owned(),
                conversation: conversation.to_owned(),
                position: row.position,
                id: row.id.clone(),
                kind: row.kind.clone(),
                answers: row.answers.clone(),
                metadata: row.metadata.clone(),
                body: known,
            },
            commit: row.commit,
            at: row.at,
            len: row.len,
            body: body && !first,
        }
    }
}

pub(super) enum Loaded {
    Entries(Vec<Entry>),
    /// These conversations' files no longer hold what the index says.
    Moved(Vec<Key>),
}

pub(super) fn load(
    paths: &Paths,
    open: &OpenFiles,
    mut wanted: Vec<Wanted>,
) -> Result<Loaded, LogError> {
    let mut files: HashMap<(&str, &str), Vec<Place>> = HashMap::new();
    for (slot, want) in wanted.iter().enumerate().filter(|(_, want)| want.body) {
        files
            .entry((&want.entry.workspace, &want.entry.conversation))
            .or_default()
            .push((slot, want.at, want.len));
    }
    let mut bodies = Vec::new();
    let mut moved = Vec::new();
    for ((workspace, conversation), mut lines) in files {
        let path = paths.conversation(workspace, conversation);
        lines.sort_unstable_by_key(|(_, at, _)| *at);
        let read = open.existing(&path).and_then(|file| {
            lines
                .chunk_by(|(_, at, len), (_, next, _)| next.saturating_sub(at + len) <= GAP)
                .flat_map(|near| near.chunk_by(split_by_size(near[0].1)))
                .try_for_each(|near| read_lines(file.as_file(), near, &wanted, &mut bodies))
        });
        match read {
            Ok(()) => {}
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound
                        | io::ErrorKind::UnexpectedEof
                        | io::ErrorKind::InvalidData
                ) =>
            {
                moved.push((workspace.to_owned(), conversation.to_owned()));
            }
            Err(error) => return Err(failed(&path, &error)),
        }
    }
    if !moved.is_empty() {
        return Ok(Loaded::Moved(moved));
    }
    for (slot, body) in bodies {
        wanted[slot].entry.body = body;
    }
    Ok(Loaded::Entries(
        wanted.into_iter().map(|want| want.entry).collect(),
    ))
}

/// Start another read when the current one would exceed `CHUNK`.
fn split_by_size(mut from: u64) -> impl FnMut(&Place, &Place) -> bool {
    move |_, (_, at, len)| {
        let fits = at + len - from <= CHUNK;
        if !fits {
            from = *at;
        }
        fits
    }
}

fn read_lines(
    file: &File,
    lines: &[Place],
    wanted: &[Wanted],
    bodies: &mut Vec<(usize, Value)>,
) -> io::Result<()> {
    let (_, start, _) = lines[0];
    let (_, last, len) = lines[lines.len() - 1];
    let size = usize::try_from(last + len - start).map_err(io::Error::other)?;
    let mut bytes = vec![0; size];
    read_at(file, &mut bytes, start)?;
    for (slot, at, len) in lines {
        let from = usize::try_from(at - start).map_err(io::Error::other)?;
        let until = from + usize::try_from(*len).map_err(io::Error::other)?;
        let want = &wanted[*slot];
        let stored = serde_json::from_slice::<Stored>(&bytes[from..until])
            .ok()
            .filter(|stored| stored.commit == want.commit && stored.position == want.entry.position)
            .ok_or(io::ErrorKind::InvalidData)?;
        bodies.push((*slot, stored.body));
    }
    Ok(())
}
