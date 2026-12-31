//! One entry as a line of its conversation's file.

use serde::{Deserialize, Serialize, de::IgnoredAny};
use serde_json::Value;
use syzygy_runtime_storage::{CONVERSATION, Metadata, NewEntry};

/// How far an append reaches in each conversation it writes: the position of
/// its last entry there, in the order of its writes.
pub(super) type Reach = Vec<(String, u64)>;

#[derive(Serialize)]
struct Line<'a> {
    position: u64,
    commit: u64,
    /// The first line names the file's conversation.
    #[serde(skip_serializing_if = "Option::is_none")]
    workspace: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    conversation: Option<&'a str>,
    id: &'a str,
    kind: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    answers: Option<&'a str>,
    #[serde(skip_serializing_if = "Metadata::is_empty")]
    metadata: &'a Metadata,
    /// On the first line a larger append writes here, everything it writes,
    /// so a reader can tell whether all of it landed.
    #[serde(skip_serializing_if = "<[_]>::is_empty")]
    with: &'a [(String, u64)],
    body: &'a Value,
}

/// A line without its body, which is skipped.
#[derive(Deserialize)]
struct Head {
    position: u64,
    commit: u64,
    workspace: Option<String>,
    conversation: Option<String>,
    id: String,
    kind: String,
    answers: Option<String>,
    #[serde(default)]
    metadata: Metadata,
    #[serde(default)]
    with: Reach,
    #[serde(rename = "body")]
    _body: IgnoredAny,
}

/// A line's body, with enough to tell that it is the expected line.
#[derive(Deserialize)]
pub(super) struct Stored {
    pub position: u64,
    pub commit: u64,
    pub body: Value,
}

/// What the index keeps about an entry: all but its body, and where that is.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(super) struct Row {
    pub position: u64,
    pub id: String,
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answers: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
    #[serde(default, skip_serializing_if = "Metadata::is_empty")]
    pub metadata: Metadata,
    /// The line's first byte and length.
    pub at: u64,
    pub len: u64,
    /// The append that wrote it, and the place of this conversation among
    /// that append's writes. Together with the position they order entries
    /// across conversations. An index line leaves out its own.
    #[serde(default, skip_serializing_if = "zero")]
    pub commit: u64,
    #[serde(default, skip_serializing_if = "zero")]
    pub nth: u64,
}

fn zero(value: &u64) -> bool {
    *value == 0
}

/// Append the lines for `entries` to `text` and describe them. `at` is the
/// file's length before `text`.
pub(super) fn write(
    text: &mut Vec<u8>,
    at: u64,
    (workspace, conversation): (&str, &str),
    first: u64,
    commit: u64,
    with: &[(String, u64)],
    entries: &[NewEntry],
) -> serde_json::Result<Vec<Row>> {
    let mut rows = Vec::with_capacity(entries.len());
    for (position, entry) in (first..).zip(entries) {
        let start = text.len();
        let named = position == 1;
        serde_json::to_writer(
            &mut *text,
            &Line {
                position,
                commit,
                workspace: named.then_some(workspace),
                conversation: named.then_some(conversation),
                id: &entry.id,
                kind: &entry.kind,
                answers: entry.answers.as_deref(),
                metadata: &entry.metadata,
                with: if position == first { with } else { &[] },
                body: &entry.body,
            },
        )?;
        text.push(b'\n');
        rows.push(Row {
            position,
            id: entry.id.clone(),
            kind: entry.kind.clone(),
            answers: entry.answers.clone(),
            parent: parent(&entry.kind, &entry.body),
            metadata: entry.metadata.clone(),
            at: at + start as u64,
            len: (text.len() - start) as u64,
            commit: 0,
            nth: 0,
        });
    }
    Ok(rows)
}

fn parent(kind: &str, body: &Value) -> Option<String> {
    (kind == CONVERSATION)
        .then(|| body.get("parent")?.as_str().map(str::to_owned))
        .flatten()
}

/// The workspace and conversation a file's first line names.
pub(super) fn named(line: &[u8]) -> Option<(String, String)> {
    let head: Head = serde_json::from_slice(line).ok()?;
    Some((head.workspace?, head.conversation?))
}

/// Lines read back from a file.
#[derive(Default)]
pub(super) struct Parsed {
    pub rows: Vec<Row>,
    /// The larger appends among them, by commit.
    pub reaches: Vec<(u64, Reach)>,
    /// The end of the last good line.
    pub end: u64,
    /// Whether a complete line follows that is not the next entry. A crash
    /// cuts the last line short and never does this.
    pub damaged: bool,
}

/// Read entries from `bytes`, which start `at` bytes into the file with the
/// entry after `position`, landed no earlier than `commit`.
pub(super) fn parse(
    bytes: &[u8],
    at: u64,
    mut position: u64,
    mut commit: u64,
    (workspace, conversation): (&str, &str),
) -> Parsed {
    let mut parsed = Parsed {
        end: at,
        ..Parsed::default()
    };
    let mut nth = 0;
    let mut start = 0;
    while let Some(length) = bytes[start..].iter().position(|byte| *byte == b'\n') {
        let line = &bytes[start..=start + length];
        let expected = serde_json::from_slice::<Head>(line).ok().filter(|head| {
            head.position == position + 1
                && head.commit >= commit
                && (position > 0
                    || (head.kind == CONVERSATION
                        && head.workspace.as_deref() == Some(workspace)
                        && head.conversation.as_deref() == Some(conversation)))
        });
        let Some(head) = expected else {
            parsed.damaged = true;
            break;
        };
        if head.commit != commit || !head.with.is_empty() {
            nth = head
                .with
                .iter()
                .position(|(name, _)| name == conversation)
                .unwrap_or_default() as u64;
        }
        let parent = (head.kind == CONVERSATION)
            .then(|| serde_json::from_slice::<Stored>(line).ok())
            .flatten()
            .and_then(|stored| parent(&head.kind, &stored.body));
        position = head.position;
        commit = head.commit;
        if !head.with.is_empty() {
            parsed.reaches.push((commit, head.with));
        }
        parsed.rows.push(Row {
            position,
            id: head.id,
            kind: head.kind,
            answers: head.answers,
            parent,
            metadata: head.metadata,
            at: at + start as u64,
            len: line.len() as u64,
            commit,
            nth,
        });
        start += line.len();
        parsed.end = at + start as u64;
    }
    parsed
}
