//! Creating, reading and deleting conversations, and delivering messages to
//! them.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use syzygy_runtime_contracts::{
    MessageDirection,
    model::Part,
    session::{MessageContent, SessionMessage},
};
use syzygy_runtime_storage::{
    CONVERSATION, Entry, LogError, Metadata, NewEntry, Query, Watch, Write,
};
use syzygy_subagent_tree::subtree_order;
use uuid::Uuid;

use crate::{
    Activity, Append, Conversation, Engine, Error, Kind, PhaseTarget,
    admission::Admission,
    entries::{self, Meta, PARTS, StoredMessage, kinds::*, sources},
    files::FILE_KEY,
    read::{self, Awaiting, Fact},
};

/// A message to deliver: incoming input, or an instruction.
#[derive(Clone, Debug, PartialEq)]
pub struct Delivery {
    /// Its position is ignored: the log assigns it.
    pub message: SessionMessage,
    /// Opaque host data kept with the message.
    pub data: Value,
    /// Who sent it, such as `operator`, `agent` or `parent`. Only operator
    /// input steers a running model request.
    pub source: String,
    pub actor: Option<String>,
    /// Whether it makes the conversation runnable.
    pub wake: bool,
    /// Phase scope supplied by the producer of this input.
    pub phase: Option<PhaseTarget>,
    /// The term the host authorized, if it checked an agent policy.
    pub term: Option<u64>,
    /// Returns announced by this message, committed together with it.
    pub expected: Vec<Awaiting>,
}

impl Delivery {
    /// Operator input, suitable for binding to the agent term the operator
    /// was viewing before passing it to `Engine::deliver`.
    pub fn operator(message_id: &str, text: &str, parts: Vec<Part>) -> Result<Self, Error> {
        if text.trim().is_empty() {
            return Err(Error::Invalid("operator input is empty".into()));
        }
        let result = (!parts.is_empty())
            .then(|| {
                serde_json::to_value(&parts).map(|parts| Map::from_iter([(PARTS.into(), parts)]))
            })
            .transpose()
            .map_err(|error| Error::Invalid(format!("unserializable parts: {error}")))?;
        let content = MessageContent::new(text, sources::OPERATOR, None, result, Vec::new())?;
        let message =
            SessionMessage::new(message_id, MessageDirection::Incoming, Arc::new(content), 0)?;
        Ok(Self::new(message, sources::OPERATOR))
    }

    pub fn assignment(text: &str) -> Result<Self, Error> {
        Ok(Self::new(
            crate::agents::incoming("assignment", text, sources::PARENT)?,
            sources::PARENT,
        ))
    }
    /// A waking delivery with no host data.
    pub fn new(message: SessionMessage, source: impl Into<String>) -> Self {
        Self {
            message,
            data: Value::Null,
            source: source.into(),
            actor: None,
            wake: true,
            phase: None,
            term: None,
            expected: Vec::new(),
        }
    }

    pub fn data(mut self, data: Value) -> Self {
        self.data = data;
        self
    }

    pub fn actor(mut self, actor: impl Into<String>) -> Self {
        self.actor = Some(actor.into());
        self
    }

    /// Kept in the history without waking the conversation.
    pub fn quiet(mut self) -> Self {
        self.wake = false;
        self
    }
}

/// Where a delivered message landed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Delivered {
    pub position: u64,
    /// False when the same message had already been delivered.
    pub new: bool,
}

/// A conversation to create.
#[derive(Clone, Debug, PartialEq)]
pub struct NewConversation {
    pub id: String,
    pub kind: Kind,
    /// Required for agents and workflows, absent for chats.
    pub parent: Option<String>,
    pub metadata: Metadata,
    /// The second entry: an agent's `spec` or a workflow's `launch`.
    pub spec: Option<Value>,
    /// Messages that land with the creation, such as an agent's assignment.
    pub messages: Vec<Delivery>,
    /// Entries elsewhere that land in the same append, such as the
    /// parent's `pending` entry for this child.
    pub appends: Vec<Append>,
}

impl NewConversation {
    pub fn chat(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            kind: Kind::Chat,
            parent: None,
            metadata: Metadata::new(),
            spec: None,
            messages: Vec::new(),
            appends: Vec::new(),
        }
    }

    pub fn child(
        id: impl Into<String>,
        kind: Kind,
        parent: impl Into<String>,
        spec: Value,
    ) -> Self {
        Self {
            kind,
            parent: Some(parent.into()),
            spec: Some(spec),
            ..Self::chat(id)
        }
    }
}

/// A root conversation and its attributes, such as a title, an archived
/// flag or links.
#[derive(Clone, Debug, PartialEq)]
pub struct Chat {
    pub id: String,
    pub metadata: Metadata,
    pub attributes: Map<String, Value>,
}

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

/// A window of a conversation's entries.
#[derive(Clone, Copy, Debug, Default)]
pub struct Window<'a> {
    pub after: Option<u64>,
    pub before: Option<u64>,
    pub limit: Option<usize>,
    pub newest_first: bool,
    /// Only entries of these kinds, such as [`kinds::STATUS`]; none means
    /// every kind. `Engine::messages` reads messages whatever this says.
    ///
    /// [`kinds::STATUS`]: crate::kinds::STATUS
    pub kinds: &'a [&'a str],
}

/// A request to a conversation and its running turn.
#[derive(Clone, Debug, PartialEq)]
pub struct Control {
    /// The request's id; a repeated request joins the first.
    pub id: String,
    pub action: Action,
    pub detail: Value,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Action {
    /// End the running work at its next boundary. Earlier input is not
    /// resumed; new input starts again.
    Stop,
    /// End the conversation for good.
    Cancel,
    /// Record a new steering epoch for the conversation's workflow.
    Steer { epoch: u64 },
}

impl Control {
    /// A request with a fresh id. A host that may repeat a request, such as
    /// after a failure whose outcome is unknown, gives it a stable id with
    /// `with_id` so the repeat joins the first; a second stop would
    /// otherwise also stop input sent in between.
    pub fn new(action: Action) -> Self {
        Self {
            id: Uuid::new_v4().simple().to_string(),
            action,
            detail: Value::Null,
        }
    }

    pub fn with_id(mut self, id: impl Into<String>) -> Self {
        self.id = id.into();
        self
    }
}

impl Action {
    fn name(self) -> &'static str {
        match self {
            Self::Stop => "stop",
            Self::Cancel => "cancel",
            Self::Steer { .. } => "steer",
        }
    }
}

impl Engine {
    /// Create a conversation with its first entries. Creating it again with
    /// the same content joins the first creation.
    pub fn create(&self, new: NewConversation) -> Result<bool, Error> {
        self.create_with(new, Vec::new())
    }

    /// Create a chat with its first attributes.
    pub fn create_chat(
        &self,
        id: &str,
        metadata: Metadata,
        attributes: Map<String, Value>,
    ) -> Result<bool, Error> {
        let new = NewConversation {
            metadata,
            ..NewConversation::chat(id)
        };
        let first = (!attributes.is_empty()).then(|| entries::chat("0", attributes));
        self.create_with(new, first.into_iter().collect())
    }

    fn create_with(&self, new: NewConversation, extra: Vec<NewEntry>) -> Result<bool, Error> {
        crate::branching::reject_reserved(&new.metadata)?;
        let id = new.id.trim();
        if id.is_empty() || id != new.id {
            return Err(Error::Invalid(
                "a conversation id is nonblank text without surrounding space".into(),
            ));
        }
        if self.deleted(id)?.is_some() {
            return Err(Error::Conflict(format!("conversation {id:?} was deleted")));
        }
        let second = match (new.kind, &new.parent, &new.spec) {
            (Kind::Chat, None, None) => None,
            (Kind::Agent, Some(_), Some(spec)) => Some(NewEntry::new(SPEC, SPEC, spec.clone())),
            (Kind::Workflow, Some(_), Some(launch)) => {
                Some(NewEntry::new(LAUNCH, LAUNCH, launch.clone()))
            }
            (Kind::Chat, ..) => {
                return Err(Error::Invalid("a chat has no parent and no spec".into()));
            }
            _ => {
                return Err(Error::Invalid(
                    "agents and workflows have a parent and a spec".into(),
                ));
            }
        };
        if let Some(parent) = &new.parent {
            self.conversation(parent)?;
        }
        let mut metadata = new.metadata;
        metadata.insert("kind".into(), new.kind.as_str().into());
        let mut first = vec![NewEntry::conversation(new.parent.as_deref(), metadata)];
        first.extend(second);
        for delivery in &new.messages {
            first.push(delivery_entry(delivery, None, None)?);
        }
        first.extend(extra);
        let mut writes = vec![Write {
            conversation: &new.id,
            after: None,
            entries: &first,
        }];
        writes.extend(new.appends.iter().map(|append| Write {
            conversation: &append.conversation,
            after: None,
            entries: &append.entries,
        }));
        let appended = self.log().append(self.workspace(), &writes)?;
        Ok(appended.first().is_some_and(|appended| appended.new))
    }

    /// Change a chat's attributes. A null value removes one.
    pub fn update_chat(&self, chat: &str, changes: Map<String, Value>) -> Result<(), Error> {
        self.chat(chat)?;
        let entry = entries::chat(&Uuid::new_v4().simple().to_string(), changes);
        self.log().append(
            self.workspace(),
            &[Write {
                conversation: chat,
                after: None,
                entries: &[entry],
            }],
        )?;
        Ok(())
    }

    /// A chat as it stands. A deleted chat is not found; `deleted` has its
    /// record.
    pub fn chat(&self, chat: &str) -> Result<Chat, Error> {
        if self.deleted(chat)?.is_some() {
            return Err(Error::NotFound(format!("chat {chat:?} was deleted")));
        }
        self.chat_as_it_stands(chat)
    }

    fn chat_as_it_stands(&self, chat: &str) -> Result<Chat, Error> {
        let conversation = self.conversation(chat)?;
        if conversation.kind != Kind::Chat {
            return Err(Error::NotFound(format!("chat {chat:?}")));
        }
        let updates = self
            .log()
            .read(&Query::conversation(self.workspace(), chat).kinds(&[CHAT]))?;
        let mut attributes = Map::new();
        fold(&mut attributes, &updates);
        Ok(Chat {
            id: conversation.id,
            metadata: conversation.metadata,
            attributes,
        })
    }

    /// Every chat in the workspace that is not deleted, oldest first.
    pub fn chats(&self) -> Result<Vec<Chat>, Error> {
        let workspace = Query::workspace(self.workspace());
        let deleted: std::collections::HashSet<String> = self
            .deletions()?
            .into_iter()
            .map(|record| record.id)
            .collect();
        let mut created = self.log().read(
            &workspace
                .kinds(&[CONVERSATION])
                .metadata(&[("kind", "chat")]),
        )?;
        created.retain(|entry| !deleted.contains(&entry.conversation));
        let mut updates: BTreeMap<String, Vec<Entry>> = BTreeMap::new();
        for update in self.log().read(&workspace.kinds(&[CHAT]))? {
            updates
                .entry(update.conversation.clone())
                .or_default()
                .push(update);
        }
        Ok(created
            .into_iter()
            .map(|entry| {
                let mut attributes = Map::new();
                if let Some(updates) = updates.get(&entry.conversation) {
                    fold(&mut attributes, updates);
                }
                Chat {
                    id: entry.conversation,
                    metadata: entry.metadata,
                    attributes,
                }
            })
            .collect())
    }

    pub fn conversation(&self, id: &str) -> Result<Conversation, Error> {
        let entries = self
            .log()
            .read(&Query::conversation(self.workspace(), id).before(3))?;
        let first = entries
            .first()
            .filter(|entry| entry.kind == CONVERSATION)
            .ok_or_else(|| Error::NotFound(format!("conversation {id:?}")))?;
        let kind = first
            .metadata
            .get("kind")
            .and_then(|kind| Kind::from_name(kind))
            .ok_or_else(|| {
                Error::Invalid(format!("conversation {id:?} was not created by the engine"))
            })?;
        let mut spec = entries
            .get(1)
            .filter(|entry| entry.kind == SPEC || entry.kind == LAUNCH)
            .map(|entry| entry.body.clone());
        let mut term = 1;
        if kind == Kind::Agent && spec.is_some() {
            // A revisit binds an agent again with a newer spec.
            let specs = self
                .log()
                .read(&Query::conversation(self.workspace(), id).kinds(&[SPEC]))?;
            if let Some(newest) = specs.last() {
                spec = Some(newest.body.clone());
                term = u64::try_from(specs.len()).unwrap_or(1);
            }
        }
        Ok(Conversation {
            workspace: self.workspace().to_owned(),
            id: id.to_owned(),
            kind,
            parent: first.parent().map(str::to_owned),
            metadata: first.metadata.clone(),
            spec,
            term,
        })
    }

    /// The conversation and its descendants, each parent before its
    /// children.
    pub fn tree(&self, root: &str) -> Result<Vec<String>, Error> {
        let created = self
            .log()
            .read(&Query::workspace(self.workspace()).kinds(&[CONVERSATION]))?;
        let records: Vec<(&str, Option<&str>)> = created
            .iter()
            .map(|entry| {
                let parent = entry
                    .parent()
                    .or_else(|| crate::branching::source(&entry.metadata));
                (entry.conversation.as_str(), parent)
            })
            .collect();
        let order = subtree_order(records, std::iter::once(root));
        if order.is_empty() {
            return Err(Error::NotFound(format!("conversation {root:?}")));
        }
        Ok(order.into_iter().map(str::to_owned).collect())
    }

    /// The root and only the work that it owns. Forks run independently.
    pub fn execution_tree(&self, root: &str) -> Result<Vec<String>, Error> {
        self.conversation(root)?;
        let mut ids = vec![root.to_owned()];
        self.walk_children(root, |child| {
            ids.push(child.to_owned());
            Ok(true)
        })?;
        Ok(ids)
    }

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

    /// Operator input. Sending the same id and text again joins the first.
    /// An agent takes it only as its input policy allows, and a workflow run
    /// takes steering instead.
    pub fn send(
        &self,
        conversation: &str,
        message_id: &str,
        text: &str,
        data: Value,
    ) -> Result<Delivered, Error> {
        self.send_parts(conversation, message_id, text, Vec::new(), data)
    }

    /// Operator input with parts the model reads after its text, such as
    /// the file parts of files the host stored with `store_file`.
    pub fn send_parts(
        &self,
        conversation: &str,
        message_id: &str,
        text: &str,
        parts: Vec<Part>,
        data: Value,
    ) -> Result<Delivered, Error> {
        self.deliver(
            conversation,
            Delivery::operator(message_id, text, parts)?.data(data),
        )
    }

    /// Deliver any incoming message or instruction. Its id makes it
    /// idempotent: the same message again joins the first delivery, and
    /// different content under the same id is a conflict.
    pub fn deliver(&self, conversation: &str, delivery: Delivery) -> Result<Delivered, Error> {
        let entry = delivery_entry(&delivery, None, None)?;
        let mut term = delivery.term;
        loop {
            let mut admission = Admission::default();
            admission.check(self, conversation, &delivery, &mut term)?;
            match self.commit_delivery(conversation, &delivery, &entry, admission) {
                Err(LogError::Stale) => continue,
                result => return result.map_err(Into::into),
            }
        }
    }

    /// Mark the conversation's input through `position` consumed without a
    /// model request, as when a host imports history a model already saw:
    /// it no longer wakes the conversation and compaction may retire it.
    /// Consumed input never moves back.
    pub fn acknowledge(&self, conversation: &str, position: u64) -> Result<(), Error> {
        self.conversation(conversation)?;
        let here = Query::conversation(self.workspace(), conversation);
        let newest = self
            .log()
            .read(&here.newest_first().limit(1))?
            .first()
            .map_or(0, |entry| entry.position);
        if position == 0 || position > newest {
            return Err(Error::Invalid(format!(
                "position {position} is not in conversation {conversation:?}"
            )));
        }
        let entry = NewEntry::new(
            format!("acknowledged:{position}"),
            ACKNOWLEDGED,
            json!({"through": position}),
        );
        self.append_one(conversation, entry).map(|_| ())
    }

    /// Record asynchronous returns the conversation awaits from outside a
    /// tool call: jobs a delivered message announced, or calls of a reply
    /// that the host runs elsewhere (`call_id` names the request, which the
    /// engine then never runs). Each lands once; a handle already awaited
    /// is left as it is. Returns the handles that landed now.
    pub fn expect(&self, conversation: &str, returns: &[Awaiting]) -> Result<Vec<String>, Error> {
        self.conversation(conversation)?;
        let (entries, handles) = self.new_expectations(conversation, returns)?;
        if !entries.is_empty() {
            self.log().append(
                self.workspace(),
                &[Write {
                    conversation,
                    after: None,
                    entries: &entries,
                }],
            )?;
        }
        Ok(handles)
    }

    fn new_expectations(
        &self,
        conversation: &str,
        returns: &[Awaiting],
    ) -> Result<(Vec<NewEntry>, Vec<String>), LogError> {
        let here = Query::conversation(self.workspace(), conversation);
        let mut entries = Vec::new();
        let mut handles = Vec::new();
        for expected in returns {
            let id = entries::pending_id(&expected.handle);
            if handles.contains(&expected.handle)
                || !self.log().read(&here.ids(&[id.as_str()]))?.is_empty()
            {
                continue;
            }
            handles.push(expected.handle.clone());
            entries.push(entries::pending(expected));
        }
        Ok((entries, handles))
    }

    /// Deliver the result of an asynchronous return, answering its
    /// `pending` entry, which makes the conversation runnable.
    pub fn answer(
        &self,
        conversation: &str,
        handle: &str,
        delivery: Delivery,
    ) -> Result<Delivered, Error> {
        let pending = entries::pending_id(handle);
        delivery_entry(&delivery, Some(pending.clone()), Some(""))?;
        let here = Query::conversation(self.workspace(), conversation);
        // A fast job can answer before the call that started it records its
        // handle; wait for that while a call is running.
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut term = delivery.term;
        loop {
            let mut admission = Admission::default();
            let newest = admission.observe(self, conversation)?;
            admission.check(self, conversation, &delivery, &mut term)?;
            let awaited = self.log().read(&here.ids(&[&pending]))?;
            if awaited.is_empty() {
                let running = !self
                    .log()
                    .read(&here.kinds(&[CALL]).unanswered(&[]))?
                    .is_empty();
                if running && Instant::now() < deadline {
                    thread::sleep(Duration::from_millis(10));
                    continue;
                }
                // The call may have recorded its handle and finished between
                // the two looks; whatever landed since the first is checked.
                let moved = self
                    .log()
                    .read(&here.newest_first().limit(1))?
                    .first()
                    .map(|entry| entry.position)
                    != Some(newest);
                if moved && Instant::now() < deadline {
                    continue;
                }
                return Err(Error::NotFound(format!(
                    "pending return {handle:?} in {conversation:?}"
                )));
            }
            // The result of an awaited call carries the call's correlation;
            // a return no call started may carry any.
            let Some(Fact::Awaiting(awaiting)) = read::decode(&awaited[0])? else {
                return Err(Error::Invalid(format!("unreadable entry {pending:?}")));
            };
            let call = awaiting.call_id.as_deref().unwrap_or_default();
            let entry = delivery_entry(&delivery, Some(pending.clone()), Some(call))?;
            let answered = self.log().read(&here.answering(&pending))?;
            if answered
                .iter()
                .any(|entry| entry.id != delivery.message.message_id())
            {
                return Err(Error::Conflict(format!(
                    "pending return {handle:?} already has a result"
                )));
            }
            match self.commit_delivery(conversation, &delivery, &entry, admission) {
                Err(LogError::Stale) => continue,
                result => return result.map_err(Into::into),
            }
        }
    }

    fn commit_delivery(
        &self,
        conversation: &str,
        delivery: &Delivery,
        message: &NewEntry,
        admission: Admission,
    ) -> Result<Delivered, LogError> {
        if delivery.expected.is_empty() {
            return admission.append(self, conversation, std::slice::from_ref(message));
        }
        let (mut entries, _) = self.new_expectations(conversation, &delivery.expected)?;
        entries.push(message.clone());
        admission.append(self, conversation, &entries)
    }

    /// Messages in a window of positions.
    pub fn messages(
        &self,
        conversation: &str,
        window: Window<'_>,
    ) -> Result<Vec<StoredMessage>, Error> {
        let window = Window {
            kinds: &[MESSAGE],
            ..window
        };
        self.entries(conversation, window)?
            .iter()
            .map(StoredMessage::read)
            .collect()
    }

    /// The entries in a window of positions, of every kind or of the
    /// window's kinds.
    pub fn entries(&self, conversation: &str, window: Window<'_>) -> Result<Vec<Entry>, Error> {
        let mut query = Query::conversation(self.workspace(), conversation).kinds(window.kinds);
        query.after = window.after;
        query.before = window.before;
        query.limit = window.limit;
        query.newest_first = window.newest_first;
        Ok(self.log().read(&query)?)
    }

    /// Ask the conversation, and any turn running it, to stop, cancel or
    /// steer. The same request id again joins the first.
    pub fn control(&self, conversation: &str, control: Control) -> Result<(), Error> {
        let mut body = json!({"action": control.action.name(), "detail": control.detail});
        if let Action::Steer { epoch } = control.action {
            body["epoch"] = epoch.into();
        }
        let entry = entries::control(&control.id, control.action.name(), body);
        self.append_one(conversation, entry).map(drop)
    }

    /// What the conversation is doing now.
    pub fn activity(&self, conversation: &str) -> Result<Activity, Error> {
        Ok(self.schedule(conversation, self.now())?.activity())
    }

    /// Changed conversations, from now on.
    pub fn watch(&self) -> Result<Box<dyn Watch>, Error> {
        Ok(self.log().watch()?)
    }

    fn append_one(&self, conversation: &str, entry: NewEntry) -> Result<Delivered, Error> {
        let appended = self
            .log()
            .append(
                self.workspace(),
                &[Write {
                    conversation,
                    after: None,
                    entries: &[entry],
                }],
            )
            .map_err(|error| match error {
                LogError::Invalid(message) if message.contains("does not exist") => {
                    Error::NotFound(format!("conversation {conversation:?}"))
                }
                error => error.into(),
            })?;
        let landed = appended[0];
        Ok(Delivered {
            position: landed.position,
            new: landed.new,
        })
    }
}

/// The entry for a delivered message, after checking it is one a host may
/// deliver.
/// `call` is the request an answered return awaits, whose result may carry
/// its correlation; `Some("")` checks an answer before that is known.
fn delivery_entry(
    delivery: &Delivery,
    answers: Option<String>,
    call: Option<&str>,
) -> Result<NewEntry, Error> {
    let message = &delivery.message;
    if message.direction() == MessageDirection::Outgoing {
        return Err(Error::Invalid(
            "only the engine writes outgoing messages".into(),
        ));
    }
    if let Some(link) = message.content().correlation() {
        let awaited = match call {
            Some("") => true,
            Some(call) => call == link.request_id,
            None => false,
        };
        if !awaited {
            return Err(Error::Invalid("only the engine writes tool results".into()));
        }
    }
    if entries::reserved(message.message_id()) {
        return Err(Error::Invalid(format!(
            "message id {:?} is reserved for the engine",
            message.message_id()
        )));
    }
    entries::message(
        message,
        &delivery.data,
        Meta {
            source: &delivery.source,
            actor: delivery.actor.as_deref(),
            wake: delivery.wake && message.direction() == MessageDirection::Incoming,
            answers,
        },
    )
}

impl Append {
    /// A message delivered to `conversation` in the same append as the
    /// call that makes it, such as a message to another agent.
    pub fn delivery(conversation: impl Into<String>, delivery: &Delivery) -> Result<Self, Error> {
        if delivery.phase.is_some() || delivery.term.is_some() || !delivery.expected.is_empty() {
            return Err(Error::Invalid(
                "conditional input requires Engine::deliver or Engine::answer".into(),
            ));
        }
        Ok(Self {
            conversation: conversation.into(),
            entries: vec![delivery_entry(delivery, None, None)?],
        })
    }

    /// Returns `conversation` awaits, recorded with the call that announces
    /// them, such as the jobs a tool submitted.
    pub fn expect(conversation: impl Into<String>, returns: &[Awaiting]) -> Self {
        Self {
            conversation: conversation.into(),
            entries: returns.iter().map(entries::pending).collect(),
        }
    }
}

/// Apply attribute updates in order; null removes an attribute.
fn fold(attributes: &mut Map<String, Value>, updates: &[Entry]) {
    for update in updates {
        if let Value::Object(changes) = &update.body {
            for (key, value) in changes {
                if value.is_null() {
                    attributes.remove(key);
                } else {
                    attributes.insert(key.clone(), value.clone());
                }
            }
        }
    }
}
