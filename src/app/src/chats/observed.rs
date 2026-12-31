use super::*;
use std::sync::Arc;

use runtime::{
    engine::read::Event,
    storage::{Appended, Entry, Hold, Log, LogError, Query, Watch, Write},
};

/// The log, showing each running chat the events this process lands in it.
pub(super) struct Observed {
    pub(super) log: Arc<dyn Log>,
    pub(super) runs: Arc<Runs>,
}

impl Observed {
    fn publish(&self, workspace: &str, writes: &[Write<'_>], appended: &[Appended]) {
        let entries = writes.iter().flat_map(|write| {
            write
                .entries
                .iter()
                .map(move |entry| (write.conversation, entry))
        });
        for ((conversation, entry), landed) in entries.zip(appended) {
            if let Some(run) = self.runs.get(conversation) {
                (run.observe)(&Event::read(Entry {
                    workspace: workspace.to_owned(),
                    conversation: conversation.to_owned(),
                    position: landed.position,
                    id: entry.id.clone(),
                    kind: entry.kind.clone(),
                    answers: entry.answers.clone(),
                    metadata: entry.metadata.clone(),
                    body: entry.body.clone(),
                }));
            }
        }
    }
}

impl Log for Observed {
    fn append(&self, workspace: &str, writes: &[Write<'_>]) -> Result<Vec<Appended>, LogError> {
        let appended = self.log.append(workspace, writes)?;
        self.publish(workspace, writes, &appended);
        Ok(appended)
    }

    fn append_held(
        &self,
        workspace: &str,
        writes: &[Write<'_>],
        hold: &mut Hold,
    ) -> Result<Vec<Appended>, LogError> {
        let appended = self.log.append_held(workspace, writes, hold)?;
        self.publish(workspace, writes, &appended);
        Ok(appended)
    }

    fn append_relaxed(
        &self,
        workspace: &str,
        writes: &[Write<'_>],
        hold: &mut Hold,
    ) -> Result<Vec<Appended>, LogError> {
        let appended = self.log.append_relaxed(workspace, writes, hold)?;
        self.publish(workspace, writes, &appended);
        Ok(appended)
    }

    fn hold_in(&self, workspace: &str, key: &str) -> Result<Option<Hold>, LogError> {
        self.log.hold_in(workspace, key)
    }

    fn read(&self, query: &Query<'_>) -> Result<Vec<Entry>, LogError> {
        self.log.read(query)
    }
    fn revision(
        &self,
        workspace: &str,
        id: &str,
    ) -> Result<Option<runtime::storage::Revision>, LogError> {
        self.log.revision(workspace, id)
    }

    fn hold(&self, key: &str) -> Result<Option<Hold>, LogError> {
        self.log.hold(key)
    }

    fn hold_many_in(
        &self,
        workspace: &str,
        keys: &[String],
    ) -> Result<Option<Vec<Hold>>, LogError> {
        self.log.hold_many_in(workspace, keys)
    }

    fn watch(&self) -> Result<Box<dyn Watch>, LogError> {
        self.log.watch()
    }

    fn remove(&self, workspace: &str, conversations: &[&str]) -> Result<(), LogError> {
        self.log.remove(workspace, conversations)
    }
}
