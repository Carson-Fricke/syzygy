//! Read models shared by desktop navigation and execution hosts.
use crate::{
    Activity, Engine, Error,
    read::{Created, Event, Fact},
};
use std::collections::HashSet;
use syzygy_runtime_storage::{CONVERSATION, Query};

impl Engine {
    /// Whether this run still belongs to a live execution tree with work to
    /// recover. A stop can be durable before its child cancellations land.
    pub fn workflow_resumable(&self, id: &str) -> Result<bool, Error> {
        let mut child = self.conversation(id)?;
        if child.kind != crate::Kind::Workflow {
            return Ok(false);
        }
        // A run waiting only for a question, job or other external input
        // needs no worker until that input lands.
        if self.activity(id)? == Activity::Waiting && self.ready_agents(id)?.is_empty() {
            return Ok(false);
        }
        for _ in 0..256 {
            if child.kind == crate::Kind::Workflow
                && self.run(&child.id)?.state != crate::RunState::Running
            {
                return Ok(false);
            }
            let Some(owner) = &child.parent else {
                return Ok(
                    child.kind == crate::Kind::Chat && self.capabilities(&child.id, 0)?.can_resume
                );
            };
            let parent = crate::state::local(self, owner)?;
            if parent.cancelled() {
                return Ok(false);
            }
            if parent.barrier() > 0 {
                let handle = crate::entries::agent_handle(&child.id, child.term);
                let pending = crate::entries::pending_id(&handle);
                if self
                    .log()
                    .read(
                        &Query::conversation(self.workspace(), owner)
                            .ids(&[&pending])
                            .after(parent.barrier()),
                    )?
                    .is_empty()
                {
                    return Ok(false);
                }
            }
            child = self.conversation(owner)?;
        }
        Err(Error::Invalid("ownership tree too deep".into()))
    }

    /// All engine nodes in workspace creation order. Consumers can collapse
    /// workflow nodes without interpreting storage records.
    pub fn hierarchy(&self) -> Result<Vec<(String, Created)>, Error> {
        let rows = self
            .log()
            .read(&Query::workspace(self.workspace()).kinds(&[CONVERSATION]))?;
        Ok(rows
            .into_iter()
            .map(Event::read)
            .filter_map(|event| {
                if let Fact::Created(node) = event.fact {
                    Some((event.conversation, node))
                } else {
                    None
                }
            })
            .collect())
    }

    /// Retry physical removal of trees that have already been tombstoned.
    /// Contended trees remain hidden until another attempt can finish cleanup.
    pub fn resume_deletions(&self) -> Result<Vec<String>, Error> {
        let live: HashSet<_> = self.hierarchy()?.into_iter().map(|(id, _)| id).collect();
        let mut remaining = vec![];
        for deleted in self.deletions()? {
            if live.contains(&deleted.id) && self.delete(&deleted.id).is_err() {
                remaining.push(deleted.id);
            }
        }
        Ok(remaining)
    }

    /// Direct execution children, oldest first. Forks run independently.
    pub fn child_ids(&self, parent: &str) -> Result<Vec<String>, Error> {
        let query = Query::workspace(self.workspace())
            .kinds(&[CONVERSATION])
            .children_of(parent);
        Ok(self
            .log()
            .read(&query)?
            .into_iter()
            .map(|row| row.conversation)
            .collect())
    }

    /// Walk only the owned subtree. Returning false skips a covered branch.
    pub(crate) fn walk_children(
        &self,
        root: &str,
        mut visit: impl FnMut(&str) -> Result<bool, Error>,
    ) -> Result<(), Error> {
        let mut seen = HashSet::from([root.to_owned()]);
        let mut pending = self.child_ids(root)?;
        pending.reverse();
        while let Some(id) = pending.pop() {
            if seen.insert(id.clone()) && visit(&id)? {
                pending.extend(self.child_ids(&id)?.into_iter().rev());
            }
        }
        Ok(())
    }

    /// Outermost owned agents whose execution can currently advance.
    pub fn ready_agents(&self, chat: &str) -> Result<Vec<String>, Error> {
        self.conversation(chat)?;
        let mut due = vec![];
        self.walk_children(chat, |id| {
            let ready = matches!(
                self.activity(id)?,
                Activity::Runnable | Activity::InFlight | Activity::Scheduled(_)
            );
            if ready {
                due.push(id.to_owned());
            }
            Ok(!ready)
        })?;
        Ok(due)
    }
}
