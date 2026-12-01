use super::super::{
    AccountStore, Backend, ChatOptions, OutputChannel, Result, approval_preview, chat_lock,
    load_binding, workspace,
};
use async_channel::Sender;
use runtime::conversation::{
    Error, Event, Record, RunOutcome, SqliteStore, Status, Store, Timeline,
};
use std::{io, sync::mpsc};

pub(super) enum Update {
    Saved(Record),
    Text(String),
    Approval {
        preview: String,
        answer: mpsc::Sender<bool>,
    },
    Finished(std::result::Result<(), String>),
}

// Publish the same transitions the CLI will see on reopen, only after commit.
struct WatchedStore {
    inner: SqliteStore,
    updates: Sender<Update>,
}

impl Store for WatchedStore {
    fn compare_and_append(
        &mut self,
        chat: &str,
        expected: u64,
        turn_id: &str,
        event: &Event,
    ) -> std::result::Result<u64, Error> {
        let sequence = self
            .inner
            .compare_and_append(chat, expected, turn_id, event)?;
        let _ = self.updates.send_blocking(Update::Saved(Record {
            sequence,
            turn_id: turn_id.to_owned(),
            event: event.clone(),
        }));
        Ok(sequence)
    }

    fn read_after(
        &self,
        chat: &str,
        after: u64,
        limit: usize,
    ) -> std::result::Result<Vec<Record>, Error> {
        self.inner.read_after(chat, after, limit)
    }

    fn chats(&self) -> std::result::Result<Vec<String>, Error> {
        self.inner.chats()
    }
}

pub(super) fn replay(
    timeline: &Timeline<impl Store>,
    chat: &str,
    mut after: u64,
    mut accept: impl FnMut(Record),
) -> Result<()> {
    loop {
        let page = timeline.events(chat, after, 128)?;
        let count = page.len();
        for record in page {
            after = record.sequence;
            accept(record);
        }
        if count < 128 {
            return Ok(());
        }
    }
}

pub(super) struct Request {
    pub accounts: AccountStore,
    pub chat: String,
    pub options: Option<ChatOptions>,
    pub sequence: u64,
    pub prompt: Option<(String, String)>,
}

impl Request {
    pub fn run(self, updates: &Sender<Update>) -> Result<()> {
        let accounts = &self.accounts;
        let chat = &self.chat;
        let _lock = chat_lock(accounts.directory(), chat)?;
        let mut timeline = Timeline::new(WatchedStore {
            inner: SqliteStore::open(accounts.directory().join("chats.sqlite3"))?,
            updates: updates.clone(),
        });
        replay(&timeline, chat, self.sequence, |record| {
            let _ = updates.send_blocking(Update::Saved(record));
        })?;
        let binding = if let Some(options) = self.options {
            let binding = options.binding(accounts)?;
            timeline.bind(chat, &serde_json::to_value(&binding)?)?;
            binding
        } else {
            load_binding(&timeline, chat)?
        };
        if let Some((turn_id, prompt)) = self.prompt {
            timeline.start(chat, &turn_id, &prompt)?;
        }
        match timeline.status(chat)? {
            Status::Complete | Status::Empty => return Ok(()),
            Status::Uncertain { call_id } => return Err(uncertain(chat, &call_id).into()),
            Status::Runnable => {}
        }
        let mut provider = Backend::open(accounts, &binding)?;
        let outcome = timeline.run(
            chat,
            &mut provider,
            &mut |call| {
                workspace::execute(&binding.workspace, call, &mut |action| {
                    let (answer, reply) = mpsc::channel();
                    updates
                        .send_blocking(Update::Approval {
                            preview: approval_preview(action),
                            answer,
                        })
                        .map_err(io::Error::other)?;
                    Ok(reply.recv().unwrap_or(false))
                })
            },
            &mut |delta| {
                if delta.channel == OutputChannel::Text {
                    let _ = updates.send_blocking(Update::Text(delta.text));
                }
            },
        )?;
        if let RunOutcome::Uncertain { call_id } = outcome {
            return Err(uncertain(chat, &call_id).into());
        }
        Ok(())
    }
}

fn uncertain(chat: &str, call_id: &str) -> String {
    format!(
        "Verify the outcome of {call_id}, then use syzygy resolve {chat} {call_id} --result RESULT."
    )
}
