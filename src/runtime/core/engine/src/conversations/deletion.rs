//! Durable deletion records and bottom-up cleanup of conversation trees.
use super::*;

/// The conversation that keeps a workspace's deletion records.
pub const DELETIONS: &str = "syzygy:deleted";

/// A conversation tree a host deleted, as its root last stood. It outlives
/// the tree, so the root's id reads as deleted and is never used again.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct Deleted {
    pub id: String,
    /// The root's kind: `chat`, `agent` or `workflow`.
    pub kind: String,
    pub metadata: Metadata,
    /// A chat's attributes as they last stood.
    #[serde(default)]
    pub attributes: Map<String, Value>,
}

fn deletion(entry: &Entry) -> Result<Deleted, Error> {
    serde_json::from_value(entry.body.clone())
        .map_err(|error| Error::Invalid(format!("unreadable entry {:?}: {error}", entry.id)))
}

impl Engine {
    /// Mark a conversation tree deleted and cancel its work. From then on its
    /// root reads as deleted: `chat` does not find it, `chats` leaves it out,
    /// and its id cannot be used again. Its entries stay until [`delete`]
    /// removes them, so a host can still read what it must clean up outside
    /// the log. Marking it again returns the first record.
    ///
    /// [`delete`]: Engine::delete
    pub fn mark_deleted(&self, conversation: &str) -> Result<Deleted, Error> {
        let mut guard = self.branch_guard()?;
        self.mark_tree(conversation, &mut guard)
    }

    pub(crate) fn mark_tree(
        &self,
        conversation: &str,
        guard: &mut syzygy_runtime_storage::Hold,
    ) -> Result<Deleted, Error> {
        if let Some(record) = self.deleted(conversation)? {
            return Ok(record);
        }
        let root = self.conversation(conversation)?;
        let attributes = match root.kind {
            Kind::Chat => self.chat_as_it_stands(conversation)?.attributes,
            _ => Map::new(),
        };
        let record = Deleted {
            id: root.id,
            kind: root.kind.as_str().into(),
            metadata: root.metadata,
            attributes,
        };
        let here = Query::conversation(self.workspace(), DELETIONS);
        let mut entries = Vec::new();
        if self.log().read(&here.limit(1))?.is_empty() {
            entries.push(NewEntry::conversation(None, Metadata::new()));
        }
        entries.push(
            NewEntry::new(format!("deleted:{conversation}"), DELETED, json!(record))
                .with("deleted", conversation),
        );
        let tree = self.tree(conversation)?;
        // Every chat is independently addressable. Tombstone them together
        // before any cancellation or physical removal, including after a crash.
        for id in tree.iter().skip(1) {
            if self.conversation(id)?.kind != Kind::Chat || self.deleted(id)?.is_some() {
                continue;
            }
            let chat = self.chat_as_it_stands(id)?;
            let child = Deleted {
                id: id.clone(),
                kind: "chat".into(),
                metadata: chat.metadata,
                attributes: chat.attributes,
            };
            entries.push(
                NewEntry::new(format!("deleted:{id}"), DELETED, json!(child)).with("deleted", id),
            );
        }
        self.log().append_held(
            self.workspace(),
            &[Write {
                conversation: DELETIONS,
                after: None,
                entries: &entries,
            }],
            guard,
        )?;
        for id in tree {
            self.control(&id, Control::new(Action::Cancel).with_id("delete"))?;
        }
        Ok(record)
    }

    /// The record a deleted conversation tree left, by its root's id.
    pub fn deleted(&self, conversation: &str) -> Result<Option<Deleted>, Error> {
        let found = self.log().read(
            &Query::conversation(self.workspace(), DELETIONS)
                .kinds(&[DELETED])
                .metadata(&[("deleted", conversation)]),
        )?;
        found.first().map(deletion).transpose()
    }

    /// Every deletion record in the workspace, oldest first.
    pub fn deletions(&self) -> Result<Vec<Deleted>, Error> {
        self.log()
            .read(&Query::conversation(self.workspace(), DELETIONS).kinds(&[DELETED]))?
            .iter()
            .map(deletion)
            .collect()
    }

    /// Mark the tree deleted, then remove it under all its turn holds. A
    /// busy tree stays intact for the caller to retry once the turns have
    /// stopped; its record stays either way, and deleting a tree already
    /// removed does nothing.
    pub fn delete(&self, conversation: &str) -> Result<(), Error> {
        if self.deleted(conversation)?.is_some()
            && matches!(self.conversation(conversation), Err(Error::NotFound(_)))
        {
            return Ok(());
        }
        self.mark_deleted(conversation)?;
        let tree = self.tree(conversation)?;
        // A retry cancels what a turn created after the first cancel.
        for id in &tree {
            self.control(id, Control::new(Action::Cancel).with_id("delete"))?;
        }
        let keys: Vec<_> = tree
            .iter()
            .map(|id| entries::hold_key(self.workspace(), id))
            .collect();
        let mut holds = self
            .log()
            .hold_many_in(self.workspace(), &keys)?
            .ok_or_else(|| {
                Error::Conflict(format!(
                    "conversation {conversation:?} still has an active turn"
                ))
            })?;
        // A running turn could have created a child before it stopped.
        if self.tree(conversation)? != tree {
            return Err(Error::Conflict("the tree changed during deletion".into()));
        }
        if holds.iter_mut().any(|hold| !hold.alive()) {
            return Err(Error::Lost);
        }
        let mut files = BTreeSet::new();
        for id in &tree {
            let entries = Query::conversation(self.workspace(), id);
            for entry in self.log().read(&entries)? {
                files.extend(
                    entry
                        .metadata
                        .keys()
                        .filter_map(|key| key.strip_prefix(FILE_KEY))
                        .map(str::to_owned),
                );
            }
        }
        // Non-transactional removals must leave a discoverable tree after
        // interruption. Keep each parent until all its children are gone.
        let ids: Vec<&str> = tree.iter().rev().map(String::as_str).collect();
        self.log().remove(self.workspace(), &ids)?;
        // Files the tree referred to go once nothing else refers to them.
        self.forget_files(files.iter().map(String::as_str))
    }
}
