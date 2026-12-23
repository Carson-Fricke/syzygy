//! Read models shared by desktop navigation and execution hosts.
use crate::{
    Activity, Engine, Error,
    read::{Created, Event, Fact},
};
use std::collections::HashSet;
use syzygy_runtime_storage::{CONVERSATION, Query};

impl Engine {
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

    /// Outermost owned agents whose execution can currently advance.
    pub fn ready_agents(&self, chat: &str) -> Result<Vec<String>, Error> {
        let (mut due, mut covered) = (vec![], HashSet::new());
        // Parents come before their children.
        for entry in self.agents(chat)? {
            let id = entry.id();
            let under = entry.parent.as_ref();
            if under.is_some_and(|parent| covered.contains(parent)) {
                covered.insert(id.to_owned());
                continue;
            }
            let activity = self.activity(id)?;
            if matches!(
                activity,
                Activity::Runnable | Activity::InFlight | Activity::Scheduled(_)
            ) {
                due.push(id.to_owned());
                covered.insert(id.to_owned());
            }
        }
        Ok(due)
    }
}
