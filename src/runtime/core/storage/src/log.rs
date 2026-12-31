//! The append-only log every runtime record lives in.
//!
//! A workspace holds conversations, and a conversation is a log. Its entries
//! are numbered 1, 2, 3, … in the order they land, and the first one records
//! the conversation itself: its parent and its metadata. Every entry has an id
//! unique within its conversation, a kind, string metadata, a JSON body, and
//! optionally the id of an earlier entry in the same conversation that it
//! answers. Entries never change. State is read back with queries, such as
//! the entries nothing has answered yet.
//!
//! A writer that decided from what it read names the newest position it saw,
//! so its append fails with `Stale` if anything landed since. A writer may
//! check a position without appending to that conversation. Entries that
//! already landed join their originals. A read-only check still has to match.
//!
//! # What every store guarantees
//!
//! A host picks the store. The runtime relies on these guarantees whichever
//! one it picks, and `conformance` checks them.
//!
//! - **Appends are atomic.** Every write of an append lands or none does,
//!   across conversations, processes and crashes. Its position checks hold at
//!   the moment it lands. Repeating it joins the first attempt.
//! - **An append that returned is durable.** `append_relaxed` is the one
//!   exception, and says what it gives up.
//! - **A hold has one holder**, among every process using the store. It ends
//!   when dropped and soon after its holder dies. The store decides how soon.
//! - **A lost hold cannot write.** `append_held` checks the hold as part of
//!   the commit it guards. Only the store can do that, so holds belong to it
//!   and are never layered on top.
//! - **Entries read back in order**: by position within a conversation. Across
//!   conversations the order is as close to commit order as the store's
//!   clocks allow.
//! - **A watch is a hint.** It reports each append made after it was created,
//!   perhaps late, perhaps more than once. A store need not report removals
//!   made by other processes. Reread on a timeout as well.
//! - **Appends may have a size limit.** A store accepts at least 100 entries
//!   in one append. It refuses more than it can land atomically and never
//!   splits them.

mod feeds;
mod memory;
mod select;

pub use feeds::{Feeds, Subscription};
pub use memory::MemoryLog;
pub use select::{Header, select};

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    error::Error as StdError,
    fmt,
    sync::Arc,
    time::Duration,
};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// The kind and id of every conversation's first entry.
pub const CONVERSATION: &str = "syzygy.conversation";

/// String metadata on an entry. A conversation's metadata is its first
/// entry's.
pub type Metadata = BTreeMap<String, String>;

/// An entry a writer proposes.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct NewEntry {
    pub id: String,
    pub kind: String,
    /// An earlier entry of the same conversation that this one answers.
    pub answers: Option<String>,
    pub metadata: Metadata,
    pub body: Value,
}

impl NewEntry {
    pub fn new(id: impl Into<String>, kind: impl Into<String>, body: Value) -> Self {
        Self {
            id: id.into(),
            kind: kind.into(),
            answers: None,
            metadata: Metadata::new(),
            body,
        }
    }

    /// The first entry of a new conversation.
    pub fn conversation(parent: Option<&str>, metadata: Metadata) -> Self {
        let mut body = Map::new();
        if let Some(parent) = parent {
            body.insert("parent".into(), Value::String(parent.into()));
        }
        Self {
            metadata,
            ..Self::new(CONVERSATION, CONVERSATION, Value::Object(body))
        }
    }

    pub fn answering(self, id: impl Into<String>) -> Self {
        Self {
            answers: Some(id.into()),
            ..self
        }
    }

    pub fn with(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.metadata.insert(key.into(), value.into());
        self
    }
}

/// A stored entry and the position its conversation gave it.
#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub workspace: String,
    pub conversation: String,
    pub position: u64,
    pub id: String,
    pub kind: String,
    pub answers: Option<String>,
    pub metadata: Metadata,
    pub body: Value,
}

impl Entry {
    /// The parent a conversation's first entry names.
    pub fn parent(&self) -> Option<&str> {
        if self.kind == CONVERSATION {
            self.body.get("parent").and_then(Value::as_str)
        } else {
            None
        }
    }

    /// Whether this is the entry `proposed` describes.
    pub fn matches(&self, proposed: &NewEntry) -> bool {
        self.id == proposed.id
            && self.kind == proposed.kind
            && self.answers == proposed.answers
            && self.metadata == proposed.metadata
            && self.body == proposed.body
    }
}

/// Entries for one conversation, appended in order, or a read-only position
/// check for a conversation the append depends on.
#[derive(Clone, Copy, Debug)]
pub struct Write<'a> {
    pub conversation: &'a str,
    /// Land only while the conversation's newest position is still this one,
    /// zero for a conversation that has no entries yet.
    pub after: Option<u64>,
    /// An empty slice requires `after` and checks it without writing an
    /// entry, returning a position or notifying watchers.
    pub entries: &'a [NewEntry],
}

/// Where an entry landed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Appended {
    pub position: u64,
    /// False when the entry had already landed, perhaps from an earlier
    /// attempt whose outcome was unknown. A joined entry never grants
    /// permission to repeat the effect it records.
    pub new: bool,
}

#[derive(Debug)]
pub enum LogError {
    /// A write targeted a conversation that has not been created.
    Missing(String),
    /// An entry id already landed with different content.
    Reused,
    /// A conversation's newest position differs from the expected one.
    Stale,
    /// The hold required by an append is no longer in force.
    Lost,
    /// The append or query breaks a rule of the log.
    Invalid(String),
    /// The store failed, or could not tell whether a write landed.
    Store(Box<dyn StdError + Send + Sync>),
}

impl fmt::Display for LogError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Missing(id) => write!(
                f,
                "conversation {id:?} does not exist; its first entry must create it"
            ),
            Self::Reused => f.write_str("a log entry id was reused for different content"),
            Self::Stale => f.write_str("the conversation changed since it was read"),
            Self::Lost => f.write_str("the log hold ended before the append"),
            Self::Invalid(message) => f.write_str(message),
            Self::Store(error) => write!(f, "log storage failed: {error}"),
        }
    }
}

impl StdError for LogError {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        match self {
            Self::Store(error) => Some(error.as_ref()),
            _ => None,
        }
    }
}

/// Which entries a read returns. They come back in the order they landed:
/// by position within a conversation, and in commit order across
/// conversations, unless `newest_first` reverses it.
#[derive(Clone, Copy, Debug, Default)]
pub struct Query<'a> {
    /// One workspace, or every workspace when `None`.
    pub workspace: Option<&'a str>,
    pub conversation: Option<&'a str>,
    /// Any of these kinds, or every kind when empty.
    pub kinds: &'a [&'a str],
    /// Keep matching entries of these kinds in order, with a null body.
    /// Used when only their positions and identities matter to the reader.
    pub omit_bodies: &'a [&'a str],
    /// Any of these ids, or every id when empty.
    pub ids: &'a [&'a str],
    /// Metadata an entry must carry: every pair.
    pub metadata: &'a [(&'a str, &'a str)],
    /// The first entries of conversations whose parent is this one.
    pub parent: Option<&'a str>,
    /// Entries that answer this id in their conversation.
    pub answers: Option<&'a str>,
    /// Entries nothing has answered yet: no entry of these kinds names them
    /// in `answers`, or no entry at all when the list is empty.
    pub unanswered: Option<&'a [&'a str]>,
    /// Positions after this one.
    pub after: Option<u64>,
    /// Positions before this one.
    pub before: Option<u64>,
    pub newest_first: bool,
    /// Keep only the first matching row per conversation in the requested order.
    pub per_conversation: bool,
    pub limit: Option<usize>,
}

impl<'a> Query<'a> {
    pub fn per_conversation(self) -> Self {
        Self {
            per_conversation: true,
            ..self
        }
    }

    pub fn everywhere() -> Self {
        Self::default()
    }

    pub fn workspace(workspace: &'a str) -> Self {
        Self {
            workspace: Some(workspace),
            ..Self::default()
        }
    }

    pub fn conversation(workspace: &'a str, conversation: &'a str) -> Self {
        Self {
            conversation: Some(conversation),
            ..Self::workspace(workspace)
        }
    }

    pub fn kinds(self, kinds: &'a [&'a str]) -> Self {
        Self { kinds, ..self }
    }

    pub fn omit_bodies(self, kinds: &'a [&'a str]) -> Self {
        Self {
            omit_bodies: kinds,
            ..self
        }
    }

    pub fn ids(self, ids: &'a [&'a str]) -> Self {
        Self { ids, ..self }
    }

    pub fn metadata(self, metadata: &'a [(&'a str, &'a str)]) -> Self {
        Self { metadata, ..self }
    }

    pub fn children_of(self, parent: &'a str) -> Self {
        Self {
            parent: Some(parent),
            ..self
        }
    }

    pub fn answering(self, id: &'a str) -> Self {
        Self {
            answers: Some(id),
            ..self
        }
    }

    pub fn unanswered(self, by: &'a [&'a str]) -> Self {
        Self {
            unanswered: Some(by),
            ..self
        }
    }

    pub fn after(self, position: u64) -> Self {
        Self {
            after: Some(position),
            ..self
        }
    }

    pub fn before(self, position: u64) -> Self {
        Self {
            before: Some(position),
            ..self
        }
    }

    pub fn newest_first(self) -> Self {
        Self {
            newest_first: true,
            ..self
        }
    }

    pub fn limit(self, limit: usize) -> Self {
        Self {
            limit: Some(limit),
            ..self
        }
    }
}

/// A conversation that changed.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
pub struct Changed {
    pub workspace: String,
    pub conversation: String,
}

/// A feed of changed conversations.
pub trait Watch: Send {
    /// Wait up to `timeout` for a change, then return every change seen so
    /// far, each conversation once. Readers re-read what changed; a feed may
    /// also report a conversation that did not.
    fn wait(&mut self, timeout: Duration) -> Result<Vec<Changed>, LogError>;
}

/// What keeps a key held. Dropping it releases the key.
pub trait Holding: Send {
    /// Whether the key is still held. A store whose holds end with a
    /// connection checks that connection.
    fn alive(&mut self) -> bool {
        true
    }

    /// Commit while this hold excludes other writers. In-process guards
    /// cannot be released while borrowed. Stores with independently expiring
    /// guards must check ownership inside the storage transaction.
    fn append(
        &mut self,
        log: &dyn Log,
        workspace: &str,
        writes: &[Write<'_>],
    ) -> Result<Vec<Appended>, LogError> {
        if !self.alive() {
            return Err(LogError::Lost);
        }
        log.append(workspace, writes)
    }
}

/// Exclusive use of a key, released when dropped or when its process dies.
pub struct Hold {
    guard: Box<dyn Holding>,
}

impl Hold {
    pub fn new(guard: impl Holding + 'static) -> Self {
        Self {
            guard: Box::new(guard),
        }
    }

    /// Whether this hold is still in force. Check before work that another
    /// holder must not duplicate.
    pub fn alive(&mut self) -> bool {
        self.guard.alive()
    }

    /// Forward a guarded append through a wrapping hold.
    pub fn append(
        &mut self,
        log: &dyn Log,
        workspace: &str,
        writes: &[Write<'_>],
    ) -> Result<Vec<Appended>, LogError> {
        self.guard.append(log, workspace, writes)
    }
}

/// Cheap identity for an immutable conversation prefix. Stores that allow
/// reuse after deletion change the generation when a stream is replaced.
/// Generation zero is reserved for stores with immutable stream identities.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct Revision {
    pub generation: u64,
    pub position: u64,
    pub id: String,
}

/// The module documentation lists what an implementation guarantees.
pub trait Log: Send + Sync {
    /// Append every write as one unit. Each write's entries land in order at
    /// its conversation's next positions. Creating a conversation requires a
    /// `CONVERSATION` entry first. Entries that already landed with the same
    /// content join even after their conversation moved on. Reusing ids with
    /// different content fails with `Reused`.
    ///
    /// A write with no entries checks its required `after` position in the
    /// same transaction, including when all other entries join. A mismatch
    /// fails the whole append with `Stale`. Only entries contribute results.
    fn append(&self, workspace: &str, writes: &[Write<'_>]) -> Result<Vec<Appended>, LogError>;

    /// As append, conditional on the same workspace hold at commit time.
    fn append_held(
        &self,
        workspace: &str,
        writes: &[Write<'_>],
        hold: &mut Hold,
    ) -> Result<Vec<Appended>, LogError> {
        hold.append(&self, workspace, writes)
    }

    /// As `append_held`, for progress that a later entry replaces, such as
    /// streamed output. It survives the end of this process. A power failure
    /// may lose it, together with everything after it in the conversation. A
    /// later durable append to the same conversation makes it durable too.
    /// Stores without a cheaper write keep this default, and a log that wraps
    /// another forwards it.
    fn append_relaxed(
        &self,
        workspace: &str,
        writes: &[Write<'_>],
        hold: &mut Hold,
    ) -> Result<Vec<Appended>, LogError> {
        self.append_held(workspace, writes, hold)
    }

    fn read(&self, query: &Query<'_>) -> Result<Vec<Entry>, LogError>;

    /// Where a conversation stands, or `None` when it does not exist. Readers
    /// keep folded state by this value, so a log that wraps another must
    /// forward it. A default would hide a replaced conversation from them.
    fn revision(&self, workspace: &str, id: &str) -> Result<Option<Revision>, LogError>;

    /// Hold `key` until the result is dropped, or until this process or its
    /// connection to the store dies. `None` while someone else holds it.
    fn hold(&self, key: &str) -> Result<Option<Hold>, LogError>;

    /// A hold for writes in one workspace. Partitioned stores keep this
    /// guard in the same transactional partition as those writes.
    fn hold_in(&self, _workspace: &str, key: &str) -> Result<Option<Hold>, LogError> {
        self.hold(key)
    }

    /// Acquire all guards or release every one on contention. A database
    /// adapter can keep the complete set on a single session.
    fn hold_many_in(&self, workspace: &str, keys: &[String])
    -> Result<Option<Vec<Hold>>, LogError>;

    /// Changes from now on.
    fn watch(&self) -> Result<Box<dyn Watch>, LogError>;

    /// Delete these conversations and every entry in them.
    fn remove(&self, workspace: &str, conversations: &[&str]) -> Result<(), LogError>;
}

impl<L: Log + ?Sized> Log for &L {
    fn append_relaxed(
        &self,
        workspace: &str,
        writes: &[Write<'_>],
        hold: &mut Hold,
    ) -> Result<Vec<Appended>, LogError> {
        (**self).append_relaxed(workspace, writes, hold)
    }

    fn append_held(
        &self,
        workspace: &str,
        writes: &[Write<'_>],
        hold: &mut Hold,
    ) -> Result<Vec<Appended>, LogError> {
        (**self).append_held(workspace, writes, hold)
    }

    fn hold_in(&self, workspace: &str, key: &str) -> Result<Option<Hold>, LogError> {
        (**self).hold_in(workspace, key)
    }
    fn hold_many_in(
        &self,
        workspace: &str,
        keys: &[String],
    ) -> Result<Option<Vec<Hold>>, LogError> {
        (**self).hold_many_in(workspace, keys)
    }

    fn append(&self, workspace: &str, writes: &[Write<'_>]) -> Result<Vec<Appended>, LogError> {
        (**self).append(workspace, writes)
    }

    fn read(&self, query: &Query<'_>) -> Result<Vec<Entry>, LogError> {
        (**self).read(query)
    }

    fn revision(&self, workspace: &str, id: &str) -> Result<Option<Revision>, LogError> {
        (**self).revision(workspace, id)
    }

    fn hold(&self, key: &str) -> Result<Option<Hold>, LogError> {
        (**self).hold(key)
    }

    fn watch(&self) -> Result<Box<dyn Watch>, LogError> {
        (**self).watch()
    }

    fn remove(&self, workspace: &str, conversations: &[&str]) -> Result<(), LogError> {
        (**self).remove(workspace, conversations)
    }
}

impl<L: Log + ?Sized> Log for Arc<L> {
    fn append_relaxed(
        &self,
        workspace: &str,
        writes: &[Write<'_>],
        hold: &mut Hold,
    ) -> Result<Vec<Appended>, LogError> {
        (**self).append_relaxed(workspace, writes, hold)
    }

    fn append_held(
        &self,
        workspace: &str,
        writes: &[Write<'_>],
        hold: &mut Hold,
    ) -> Result<Vec<Appended>, LogError> {
        (**self).append_held(workspace, writes, hold)
    }

    fn hold_in(&self, workspace: &str, key: &str) -> Result<Option<Hold>, LogError> {
        (**self).hold_in(workspace, key)
    }
    fn hold_many_in(
        &self,
        workspace: &str,
        keys: &[String],
    ) -> Result<Option<Vec<Hold>>, LogError> {
        (**self).hold_many_in(workspace, keys)
    }

    fn append(&self, workspace: &str, writes: &[Write<'_>]) -> Result<Vec<Appended>, LogError> {
        (**self).append(workspace, writes)
    }

    fn read(&self, query: &Query<'_>) -> Result<Vec<Entry>, LogError> {
        (**self).read(query)
    }

    fn revision(&self, workspace: &str, id: &str) -> Result<Option<Revision>, LogError> {
        (**self).revision(workspace, id)
    }

    fn hold(&self, key: &str) -> Result<Option<Hold>, LogError> {
        (**self).hold(key)
    }

    fn watch(&self) -> Result<Box<dyn Watch>, LogError> {
        (**self).watch()
    }

    fn remove(&self, workspace: &str, conversations: &[&str]) -> Result<(), LogError> {
        (**self).remove(workspace, conversations)
    }
}

/// Check an append before reading the store. Every name is nonblank, ids
/// are distinct within a write, a `CONVERSATION` entry comes first and is
/// well formed, each conversation occurs once, empty writes have a position
/// to check, and metadata has no NUL characters, which PostgreSQL cannot
/// store in JSON.
pub fn validate(workspace: &str, writes: &[Write<'_>]) -> Result<(), LogError> {
    require(workspace, "workspace")?;
    let mut conversations = HashSet::new();
    for write in writes {
        require(write.conversation, "conversation")?;
        if !conversations.insert(write.conversation) {
            return Err(invalid("an append names each conversation once"));
        }
        if write.entries.is_empty() {
            required_position(write)?;
        }
        let mut ids = HashSet::new();
        for (index, entry) in write.entries.iter().enumerate() {
            require(&entry.id, "entry id")?;
            require(&entry.kind, "entry kind")?;
            if !ids.insert(entry.id.as_str()) {
                return Err(invalid("entry ids within a write are distinct"));
            }
            if let Some(answers) = &entry.answers {
                require(answers, "answered id")?;
            }
            for (key, value) in &entry.metadata {
                require(key, "metadata key")?;
                if key.contains('\0') || value.contains('\0') {
                    return Err(invalid("metadata cannot contain NUL characters"));
                }
            }
            let creates = entry.kind == CONVERSATION || entry.id == CONVERSATION;
            if creates {
                creation(write.conversation, entry, index)?;
            }
        }
    }
    Ok(())
}

fn required_position(write: &Write<'_>) -> Result<u64, LogError> {
    write
        .after
        .ok_or_else(|| invalid("a write without entries requires an expected position"))
}

fn creation(conversation: &str, entry: &NewEntry, index: usize) -> Result<(), LogError> {
    if index != 0 || entry.kind != CONVERSATION || entry.id != CONVERSATION {
        return Err(invalid(
            "only a write's first entry creates its conversation",
        ));
    }
    let Value::Object(body) = &entry.body else {
        return Err(invalid("a conversation's first entry holds an object"));
    };
    match (body.get("parent"), body.len()) {
        (None, 0) => Ok(()),
        (Some(Value::String(parent)), 1) if !parent.trim().is_empty() && parent != conversation => {
            Ok(())
        }
        _ => Err(invalid(
            "a conversation's first entry names at most another conversation as its parent",
        )),
    }
}

/// What a store found for one write before deciding how to carry it out.
#[derive(Clone, Debug, Default)]
pub struct Found {
    /// The conversation's newest position, zero when it has no entries.
    pub newest: u64,
    /// Stored entries of the conversation whose ids the write's entries or
    /// their `answers` name.
    pub entries: Vec<Entry>,
}

/// How a store carries out one write.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Plan {
    /// The expected position matched. Keep it stable through the append.
    Check,
    /// Every entry already landed with the same content.
    Join(Vec<Appended>),
    /// Store the entries from this position on.
    Append(u64),
}

/// Decide one write from what the store found.
pub fn plan(write: &Write<'_>, found: &Found) -> Result<Plan, LogError> {
    if write.entries.is_empty() {
        return if required_position(write)? == found.newest {
            Ok(Plan::Check)
        } else {
            Err(LogError::Stale)
        };
    }
    let stored: HashMap<&str, &Entry> = found
        .entries
        .iter()
        .map(|entry| (entry.id.as_str(), entry))
        .collect();
    let landed: Vec<_> = write
        .entries
        .iter()
        .filter_map(|entry| stored.get(entry.id.as_str()).map(|stored| (entry, *stored)))
        .collect();
    if !landed.is_empty() {
        let same = landed.len() == write.entries.len()
            && landed.iter().all(|(entry, stored)| stored.matches(entry));
        return if same {
            Ok(Plan::Join(
                landed
                    .iter()
                    .map(|(_, stored)| Appended {
                        position: stored.position,
                        new: false,
                    })
                    .collect(),
            ))
        } else {
            Err(LogError::Reused)
        };
    }
    if write.after.is_some_and(|after| after != found.newest) {
        return Err(LogError::Stale);
    }
    if found.newest == 0 && write.entries[0].kind != CONVERSATION {
        return Err(LogError::Missing(write.conversation.to_owned()));
    }
    let mut known: HashSet<&str> = stored.keys().copied().collect();
    for entry in write.entries {
        if let Some(answers) = &entry.answers
            && !known.contains(answers.as_str())
        {
            return Err(invalid(format!(
                "entry {:?} answers {answers:?}, which is not in its conversation",
                entry.id
            )));
        }
        known.insert(&entry.id);
    }
    Ok(Plan::Append(found.newest + 1))
}

/// The joined positions when every entry already landed, or `None` when
/// entries need to land. A mix reuses ids from another append. Position
/// checks contribute no entries and can accompany either outcome.
pub fn combine(plans: &[Plan]) -> Result<Option<Vec<Appended>>, LogError> {
    let append = plans.iter().any(|plan| matches!(plan, Plan::Append(_)));
    let mut joined = Vec::new();
    for plan in plans {
        if let Plan::Join(positions) = plan {
            if append {
                return Err(LogError::Reused);
            }
            joined.extend_from_slice(positions);
        }
    }
    Ok((!append).then_some(joined))
}

fn require(value: &str, name: &str) -> Result<(), LogError> {
    if value.trim().is_empty() {
        Err(invalid(format!("a log {name} is nonblank")))
    } else {
        Ok(())
    }
}

fn invalid(message: impl Into<String>) -> LogError {
    LogError::Invalid(message.into())
}
