//! Creating, reading and deleting conversations, and delivering messages to
//! them.

mod deletion;
mod delivery;
pub use deletion::{DELETIONS, Deleted};
use delivery::delivery_entry;
pub use delivery::{Delivered, Delivery};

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
    state,
};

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

    /// The newest input nobody typed, such as the end of a background task or
    /// a scheduled prompt, if a turn has yet to answer it and could run now.
    /// A host starts an idle conversation for it.
    pub fn woken(&self, conversation: &str) -> Result<Option<u64>, Error> {
        let state = state::load(self, conversation)?;
        let runnable = state.next(self.now()).activity() == Activity::Runnable;
        Ok(state
            .pending_input()
            .filter(|message| runnable && message.source != sources::OPERATOR)
            .map(StoredMessage::position)
            .max())
    }

    /// Changed conversations, from now on.
    pub fn watch(&self) -> Result<Box<dyn Watch>, Error> {
        Ok(self.log().watch()?)
    }

    fn append_one(&self, conversation: &str, entry: NewEntry) -> Result<Delivered, Error> {
        let appended = self.log().append(
            self.workspace(),
            &[Write {
                conversation,
                after: None,
                entries: &[entry],
            }],
        )?;
        let landed = appended[0];
        Ok(Delivered {
            position: landed.position,
            new: landed.new,
        })
    }
}

/// Apply attribute updates in order. Null removes an attribute.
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
