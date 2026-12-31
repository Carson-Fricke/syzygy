//! Atomic claims, observation of concurrent writes and appends under the turn's hold.
use super::Turn;
use crate::{
    Append, Error, Kind,
    entries::{self, Meta, kinds::*, sources},
    read::{self, ControlAction, Fact, RequestStart, Status},
    workflows::{self, Dispatch},
};
use serde_json::Value;
use syzygy_runtime_contracts::session::SessionMessage;
use syzygy_runtime_storage::{LogError, NewEntry, Query, Write};

impl Turn<'_> {
    /// Claim a provider request, tool call or evidence selection. A phase
    /// completion can race the claim without writing to this participant.
    /// Recheck the phase if the run or its executor moved first.
    pub(crate) fn try_claim(&mut self, entry: &NewEntry) -> Result<bool, Error> {
        let mut journal = self.journal.take();
        let mut batch = vec![];
        if let Some(journal) = &journal
            && !journal.entries.is_empty()
        {
            batch.push(entry.clone());
            batch.extend(journal.entries.iter().cloned());
        }
        while let Dispatch::Ready(admission) = &self.dispatch {
            let mut writes = vec![Write {
                conversation: &self.conversation.id,
                after: Some(self.newest),
                entries: std::slice::from_ref(entry),
            }];
            if !batch.is_empty() {
                writes[0].entries = &batch;
            }
            if let Some(journal) = &journal
                && !journal.definitions.is_empty()
            {
                writes.push(Write {
                    conversation: crate::configuration::DEFINITIONS,
                    after: None,
                    entries: &journal.definitions,
                });
            }
            writes.extend(admission.checks());
            match self
                .engine
                .log()
                .append_held(self.engine.workspace(), &writes, &mut self.hold)
            {
                Ok(appended) => {
                    // A joined claim may belong to another worker, even if
                    // the append succeeded after reconciliation.
                    let Some(claim) = appended.first() else {
                        return Err(Error::Lost);
                    };
                    if !claim.new {
                        return Err(Error::Lost);
                    }
                    self.alive()?;
                    self.newest = claim.position + batch.len().saturating_sub(1) as u64;
                    return Ok(true);
                }
                Err(LogError::Reused) => {
                    drop(writes);
                    let Some(journal) = journal.as_mut().filter(|j| !j.definitions.is_empty())
                    else {
                        return Err(LogError::Reused.into());
                    };
                    let definitions = std::mem::take(&mut journal.definitions);
                    journal.definitions = self.engine.still_unsaved(definitions)?;
                }
                Err(LogError::Stale) => {
                    let changed = self.observe()? > 0;
                    let current = workflows::dispatch(self.engine, &self.conversation)?;
                    if !changed && current == self.dispatch {
                        return Err(Error::Lost);
                    }
                    self.dispatch = current;
                    if changed {
                        return Ok(false);
                    }
                }
                Err(error) => return Err(error.into()),
            }
        }
        Ok(false)
    }

    /// A conversation or summary request covers exactly the state read.
    pub(crate) fn start_model(&mut self, start: &mut RequestStart) -> Result<bool, Error> {
        self.engine
            .host()
            .reserve_request(&self.conversation)
            .map_err(Error::host)?;
        let entry = self.engine.model_entry(start)?;
        let claimed = self.try_claim(&entry);
        if !matches!(claimed, Ok(true))
            && let Some(hash) = entry.metadata.get(crate::files::REQUEST_HASH)
        {
            // The claim decides what happens next. Failing to tidy up an
            // unused audit must not replace that answer.
            let _ = self.engine.forget_files([hash.as_str()]);
        }
        if !claimed? {
            return Ok(false);
        }
        // Boundary records do not spend a forced turn. Only an admitted request does.
        self.now = false;
        self.outcome.requests += 1;
        self.seen.operator = false;
        self.seen.reconfigured = false;
        Ok(true)
    }

    /// Read what other writers landed since this turn last looked, and
    /// return how many entries that was. Entries only a turn of this
    /// conversation writes mean another worker runs it now, so this turn has
    /// lost it, whatever its hold says.
    pub(crate) fn observe(&mut self) -> Result<usize, Error> {
        let here = Query::conversation(self.engine.workspace(), &self.conversation.id);
        let landed = self.engine.log().read(&here.after(self.newest))?;
        for entry in &landed {
            self.newest = self.newest.max(entry.position);
            // A turn's pending entries land with its call's result message,
            // so a pending entry alone is a host awaiting what it launched
            // or spawned under this conversation, such as from a tool's
            // handler.
            let turn_message = entry.kind == MESSAGE
                && ["reply:", "result:", "notice:"]
                    .iter()
                    .any(|prefix| entry.id.starts_with(prefix));
            if turn_message || [SPEC, MODEL, MODEL_END, CALL, OUTPUT].contains(&entry.kind.as_str())
            {
                return Err(Error::Lost);
            }
            match read::decode(entry)? {
                Some(Fact::Control(control)) => match control.action {
                    ControlAction::Stop => self.seen.stop = true,
                    ControlAction::Cancel => self.seen.cancel = true,
                    _ => {}
                },
                Some(Fact::Status(Status::Ended { .. })) => self.seen.cancel = true,
                Some(Fact::ConfigChanged(_)) if crate::configuration::permissions_only(entry) => {
                    self.seen.permissions_changed = true;
                }
                Some(Fact::ConfigChanged(_)) => self.seen.reconfigured = true,
                Some(fact) if fact.message().is_some_and(|message| message.steers()) => {
                    self.seen.operator = true;
                }
                _ => {}
            }
        }
        Ok(landed.len())
    }

    /// Append after the newest position this turn knows, observing whatever
    /// landed meanwhile, until the entries land.
    pub(crate) fn write(&mut self, own: &[NewEntry], appends: &[Append]) -> Result<(), Error> {
        while !self.try_write(own, appends)? {}
        Ok(())
    }

    /// As `write`, for streamed output, which the completed reply replaces.
    pub(crate) fn write_output(&mut self, own: &[NewEntry]) -> Result<(), Error> {
        while !self.append(own, &[], true)? {}
        Ok(())
    }

    /// One attempt: false when other entries landed first. They are
    /// observed before returning.
    pub(crate) fn try_write(
        &mut self,
        own: &[NewEntry],
        appends: &[Append],
    ) -> Result<bool, Error> {
        self.append(own, appends, false)
    }

    fn append(
        &mut self,
        own: &[NewEntry],
        appends: &[Append],
        relaxed: bool,
    ) -> Result<bool, Error> {
        let mut writes = vec![Write {
            conversation: &self.conversation.id,
            after: Some(self.newest),
            entries: own,
        }];
        writes.extend(appends.iter().map(|append| Write {
            conversation: &append.conversation,
            after: None,
            entries: &append.entries,
        }));
        let (log, workspace) = (self.engine.log(), self.engine.workspace());
        let result = if relaxed {
            log.append_relaxed(workspace, &writes, &mut self.hold)
        } else {
            log.append_held(workspace, &writes, &mut self.hold)
        };
        drop(writes);
        match result {
            Ok(appended) => {
                let landed = appended
                    .iter()
                    .take(own.len())
                    .map(|landed| landed.position)
                    .max();
                self.newest = self.newest.max(landed.unwrap_or_default());
                if self.conversation.kind == Kind::Agent && own.iter().any(|e| e.kind == MESSAGE) {
                    workflows::feeds::publish(self.engine, &self.conversation)?;
                }
                Ok(true)
            }
            Err(LogError::Stale) => {
                if self.observe()? > 0 {
                    return Ok(false);
                }
                // Nothing newer, yet the position moved: the conversation
                // was removed, or removed and made again.
                let here = Query::conversation(self.engine.workspace(), &self.conversation.id);
                if self.engine.log().read(&here.limit(1))?.is_empty() {
                    Err(Error::NotFound(format!(
                        "conversation {:?}",
                        self.conversation.id
                    )))
                } else {
                    Err(Error::Lost)
                }
            }
            Err(error) => Err(error.into()),
        }
    }

    /// The entry for a message the model wrote.
    pub(crate) fn model_message(&self, message: &SessionMessage) -> Result<NewEntry, Error> {
        entries::message(
            message,
            &Value::Null,
            Meta {
                source: sources::MODEL,
                actor: self.conversation.metadata.get("actor").map(String::as_str),
                wake: false,
                answers: None,
            },
        )
    }
}
