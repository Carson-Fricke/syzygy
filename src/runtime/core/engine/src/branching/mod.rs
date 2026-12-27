//! A linked branch shares history, never scheduling or return routes.
mod history;
mod navigation;
mod snapshot;
use crate::{
    Activity, Conversation, Engine, Error, Kind,
    configuration::{Authority, Configuration},
    read,
    state::State,
};
use serde::Serialize;
pub use snapshot::DurableCheckpoint;
use syzygy_runtime_storage::{Hold, Metadata, NewEntry, Query, Write};

const SOURCE: &str = "fork.source";
const CUT: &str = "fork.through";
pub(crate) const INHERIT: &str = "agent.inherit_through";

/// A delegated fork inherits only the input its own parent saw. This does
/// not change ownership, return routing or which calls the child executes.
pub(crate) fn history_source(
    entry: &syzygy_runtime_storage::Entry,
) -> Result<Option<(String, u64)>, Error> {
    if let Some(parent) = entry.parent() {
        return entry
            .metadata
            .get(INHERIT)
            .map(|cut| {
                let through = cut
                    .parse()
                    .map_err(|_| Error::Invalid("invalid inherited position".into()))?;
                Ok((parent.to_owned(), through))
            })
            .transpose();
    }
    origin(&entry.metadata)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Parent {
    Owned { conversation: String },
    Fork { conversation: String, through: u64 },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Checkpoint {
    workspace: String,
    source: String,
    through: u64,
    boundary: String,
}

impl Checkpoint {
    pub fn source(&self) -> &str {
        &self.source
    }
    pub fn through(&self) -> u64 {
        self.through
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Capabilities {
    pub can_message: bool,
    pub can_steer: bool,
    pub can_stop: bool,
    pub can_resume: bool,
    pub can_configure: bool,
    pub can_fork: bool,
}

pub(crate) fn reject_reserved(meta: &Metadata) -> Result<(), Error> {
    if meta.contains_key(SOURCE) || meta.contains_key(CUT) || meta.contains_key(INHERIT) {
        return Err(Error::Invalid("use Engine::fork to create a branch".into()));
    }
    Ok(())
}

/// Routing labels are inheritable. A fork link is local to one chat.
pub(crate) fn owned_metadata(parent: &Metadata) -> Metadata {
    let mut labels = parent.clone();
    labels.remove(SOURCE);
    labels.remove(CUT);
    labels.remove(INHERIT);
    labels
}

pub(crate) fn source(meta: &Metadata) -> Option<&str> {
    meta.get(SOURCE).map(String::as_str)
}

pub(crate) fn origin(meta: &Metadata) -> Result<Option<(String, u64)>, Error> {
    match (source(meta), meta.get(CUT)) {
        (None, None) => Ok(None),
        (Some(id), Some(value)) if !id.is_empty() => {
            let cut = value
                .parse()
                .ok()
                .filter(|v| *v > 0)
                .ok_or_else(|| Error::Invalid("invalid fork position".into()))?;
            Ok(Some((id.to_owned(), cut)))
        }
        _ => Err(Error::Invalid("incomplete fork record".into())),
    }
}

fn relationship(owned: &Option<String>, metadata: &Metadata) -> Result<Option<Parent>, Error> {
    // Older owned children could carry copied labels. Ownership is explicit
    // in the creation body and must never confer access to a source prefix.
    if let Some(owner) = owned {
        return Ok(Some(Parent::Owned {
            conversation: owner.clone(),
        }));
    }
    Ok(
        origin(metadata)?.map(|(conversation, through)| Parent::Fork {
            conversation,
            through,
        }),
    )
}

impl Conversation {
    /// The stored parent field alone describes execution ownership.
    pub fn relationship(&self) -> Result<Option<Parent>, Error> {
        relationship(&self.parent, &self.metadata)
    }
}
impl read::Created {
    pub fn relationship(&self) -> Result<Option<Parent>, Error> {
        relationship(&self.parent, &self.metadata)
    }
}

impl Engine {
    pub(crate) fn branch_guard(&self) -> Result<Hold, Error> {
        self.log()
            .hold_in(self.workspace(), &format!("branches:{}", self.workspace()))?
            .ok_or_else(|| Error::Conflict("another branch operation is active".into()))
    }

    /// Return the chat that supervises this conversation. Never crosses a fork.
    pub fn execution_root(&self, id: &str) -> Result<String, Error> {
        let mut current = self.conversation(id)?;
        for _ in 0..256 {
            if let Some(owner) = current.parent {
                current = self.conversation(&owner)?;
            } else {
                return Ok(current.id);
            }
        }
        Err(Error::Invalid("ownership tree too deep".into()))
    }

    fn live_source(&self, id: &str) -> Result<(), Error> {
        let deleted = self.deletions()?;
        let mut current = self.conversation(id)?;
        for _ in 0..256 {
            if deleted.iter().any(|d| d.id == current.id) {
                return Err(Error::NotFound(current.id));
            }
            match current.parent {
                Some(parent) => current = self.conversation(&parent)?,
                None => return Ok(()),
            }
        }
        Err(Error::Invalid("ownership tree too deep".into()))
    }

    /// Pin a committed, complete turn. The handle borrows its source's lifetime.
    pub fn checkpoint(&self, id: &str, through: u64) -> Result<Checkpoint, Error> {
        self.live_source(id)?;
        if self.conversation(id)?.kind == Kind::Workflow {
            return Err(Error::Invalid(
                "a workflow ledger requires an execution snapshot".into(),
            ));
        }
        let mut state = State::default();
        let mut boundary = None;
        for row in self
            .log()
            .read(&Query::conversation(self.workspace(), id).before(through.saturating_add(1)))?
        {
            state.apply(&row)?;
            if row.position == through {
                boundary = Some(row.id)
            }
        }
        let boundary =
            boundary.ok_or_else(|| Error::Invalid("missing checkpoint position".into()))?;
        // A completed delegation call is history. The agent's future return
        // stays with its original owner, even at a waiting turn. An unanswered
        // synchronous tool request, including a deferred call, cannot be split.
        let awaiting_call = state.awaited.iter().any(|a| {
            !a.answered
                && (a.awaiting.kind != Kind::Agent.as_str()
                    || a.awaiting.call_id.as_ref().is_some_and(|id| {
                        !state.messages.iter().any(|m| {
                            m.message
                                .content()
                                .correlation()
                                .is_some_and(|link| &link.request_id == id)
                        })
                    }))
        });
        let complete = state
            .messages
            .iter()
            .rev()
            .find(|m| m.outgoing())
            .is_some_and(|reply| {
                !reply.interrupted()
                    && (reply.message.content().requests().is_empty()
                        || state.messages.iter().any(|result| {
                            result.result("terminal") == Some(&serde_json::Value::Bool(true))
                                && result
                                    .message
                                    .content()
                                    .correlation()
                                    .is_some_and(|link| link.request_message_id == reply.id())
                        }))
            });
        if !complete
            || !state.open_runs().is_empty()
            || !state.open_calls().is_empty()
            || awaiting_call
            || state.unstarted().is_some()
            || state.pending_input().next().is_some()
            || state.model_due()
        {
            return Err(Error::Invalid("select a completed turn".into()));
        }
        Ok(Checkpoint {
            workspace: self.workspace().into(),
            source: id.into(),
            through,
            boundary,
        })
    }

    pub fn capabilities(&self, id: &str, position: u64) -> Result<Capabilities, Error> {
        self.live_source(id)?;
        let conversation = self.conversation(id)?;
        let kind = conversation.kind;
        let chat = kind == Kind::Chat;
        let activity = if chat {
            crate::state::local(self, id)?.next(self.now()).activity()
        } else {
            self.activity(id)?
        };
        let can_message = match kind {
            Kind::Chat => activity != Activity::Cancelled,
            Kind::Agent => self.accepts_agent(&conversation)?,
            Kind::Workflow => false,
        };
        let active = matches!(
            activity,
            Activity::Runnable | Activity::Scheduled(_) | Activity::InFlight | Activity::Waiting
        );
        let can_fork = position > 0
            && match self.checkpoint(id, position) {
                Ok(_) => true,
                Err(Error::Invalid(_)) => false,
                Err(e) => return Err(e),
            };
        Ok(Capabilities {
            can_message,
            can_steer: can_message && active,
            can_stop: chat && active,
            can_resume: chat
                && active
                && (activity != Activity::Waiting || !self.ready_agents(id)?.is_empty()),
            can_configure: chat && can_message,
            can_fork,
        })
    }

    /// For host-configured chats. The destination ID is the idempotency key.
    pub fn fork(&self, at: &Checkpoint, id: &str) -> Result<(), Error> {
        self.publish_fork(at, id, None)
    }

    /// Validate and atomically create the branch with its own grant and settings.
    pub fn fork_configured(
        &self,
        at: &Checkpoint,
        id: &str,
        config: &Configuration,
        authority: &Authority<'_>,
    ) -> Result<(), Error> {
        self.publish_fork(at, id, Some((config, authority)))
    }

    fn publish_fork(
        &self,
        at: &Checkpoint,
        id: &str,
        config: Option<(&Configuration, &Authority<'_>)>,
    ) -> Result<(), Error> {
        let mut guard = self.branch_guard()?;
        if at.workspace != self.workspace()
            || id.trim().is_empty()
            || id.trim() != id
            || self.deleted(id)?.is_some()
            || id == crate::DELETIONS
            || id == crate::configuration::DEFINITIONS
        {
            return Err(Error::Invalid(
                "incompatible checkpoint or destination".into(),
            ));
        }
        self.live_source(&at.source)?;
        let cut = Query::conversation(self.workspace(), &at.source)
            .after(at.through - 1)
            .limit(1);
        if !self
            .log()
            .read(&cut)?
            .first()
            .is_some_and(|e| e.id == at.boundary)
        {
            return Err(Error::Conflict("checkpoint is no longer available".into()));
        }
        let meta = Metadata::from([
            (SOURCE.into(), at.source.clone()),
            (CUT.into(), at.through.to_string()),
            ("kind".into(), "chat".into()),
        ]);
        if let Some(existing) = self
            .log()
            .read(&Query::conversation(self.workspace(), id).limit(1))?
            .first()
        {
            if origin(&existing.metadata)? != origin(&meta)? {
                return Err(Error::Conflict("fork destination already exists".into()));
            }
            if let Some((config, _)) = config {
                let previous = self.configuration_at(id, 3)?;
                if previous.config != config.config {
                    return Err(Error::Conflict("different fork configuration".into()));
                }
            } else if existing.metadata != meta {
                return Err(Error::Conflict("different fork options".into()));
            }
            return Ok(());
        }
        if let Some((c, a)) = config {
            return self.configured_root(id, &c.config, c.facts.clone(), a, meta, Some(&mut guard));
        }
        self.log().append_held(
            self.workspace(),
            &[Write {
                conversation: id,
                after: Some(0),
                entries: &[NewEntry::conversation(None, meta)],
            }],
            &mut guard,
        )?;
        Ok(())
    }

    pub fn archive(&self, id: &str, archived: bool) -> Result<(), Error> {
        self.update_chat(
            id,
            serde_json::Map::from_iter([("archived".into(), archived.into())]),
        )
    }

    /// Prevent a stale confirmation from deleting a newly created fork.
    pub fn delete_confirmed(&self, id: &str, expected: &[String]) -> Result<(), Error> {
        {
            let mut guard = self.branch_guard()?;
            if self.tree(id)? != expected {
                return Err(Error::Conflict(
                    "descendants changed, review deletion again".into(),
                ));
            }
            self.mark_tree(id, &mut guard)?;
        }
        self.delete(id)
    }
}
