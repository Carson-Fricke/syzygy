use super::super::{AccountStore, ChatOptions, Result, approval_preview, chat_lock, load_binding};
use async_channel::Sender;
use runtime::conversation::{
    Error, Event, OutputDelta, ProviderError, Record, RunOutcome, SqliteStore, Status, Store,
    Timeline, ToolCall, ToolOutput, TurnHost,
};
use std::{
    io,
    path::PathBuf,
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::Duration,
};
use syzygy_agent::workspace;

pub(super) enum Update {
    Saved(Record),
    Output(OutputDelta),
    Retrying(String),
    Approval {
        preview: String,
        answer: mpsc::Sender<bool>,
    },
    Finished(std::result::Result<(), String>),
}

/// How the window steers a running turn: stop it, or replace it with a new
/// message. Either takes effect at the next frame or step boundary.
#[derive(Default)]
pub(super) struct Controls {
    stop: AtomicBool,
    next: Mutex<Option<(String, String)>>,
}

impl Controls {
    pub fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
    }

    /// Queue a message to start once the running turn stops. False when one is
    /// already queued.
    pub fn send(&self, turn_id: String, text: String) -> bool {
        let mut next = self.next.lock().unwrap_or_else(PoisonError::into_inner);
        if next.is_some() {
            return false;
        }
        *next = Some((turn_id, text));
        true
    }

    pub fn queued(&self) -> bool {
        self.next
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some()
    }

    /// Take the queued message. It also clears a stop request, so the message
    /// starts its own turn.
    pub fn take_next(&self) -> Option<(String, String)> {
        let next = self
            .next
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if next.is_some() {
            self.stop.store(false, Ordering::SeqCst);
        }
        next
    }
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

/// The window's side of a running turn.
struct Window<'a> {
    workspace: PathBuf,
    updates: &'a Sender<Update>,
    controls: &'a Controls,
}

impl TurnHost for Window<'_> {
    fn execute(&mut self, call: &ToolCall) -> std::result::Result<ToolOutput, String> {
        workspace::execute(&self.workspace, call, &mut |action| {
            let (answer, reply) = mpsc::channel();
            self.updates
                .send_blocking(Update::Approval {
                    preview: approval_preview(action),
                    answer,
                })
                .map_err(io::Error::other)?;
            Ok(reply.recv().unwrap_or(false))
        })
    }

    fn output(&mut self, delta: OutputDelta) {
        let _ = self.updates.send_blocking(Update::Output(delta));
    }

    fn stop_requested(&self) -> bool {
        self.controls.stop.load(Ordering::SeqCst) || self.controls.queued()
    }

    fn retrying(&mut self, delay: Duration, error: &ProviderError) {
        let seconds = delay.as_secs_f64().ceil();
        let status = format!("{error}. Retrying in {seconds}s…");
        let _ = self.updates.send_blocking(Update::Retrying(status));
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
    pub controls: Arc<Controls>,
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
        let mut next = self.prompt;
        loop {
            if let Some((turn_id, prompt)) = next.take() {
                timeline.start(chat, &turn_id, &prompt)?;
            }
            match timeline.status(chat)? {
                Status::Complete | Status::Empty => return Ok(()),
                Status::Uncertain { call_id } => return Err(uncertain(chat, &call_id).into()),
                Status::Runnable => {}
            }
            let mut provider = binding.provider(accounts)?;
            let mut window = Window {
                workspace: binding.workspace.clone(),
                updates,
                controls: &self.controls,
            };
            match timeline.run(chat, provider.as_mut(), &mut window)? {
                RunOutcome::Uncertain { call_id } => return Err(uncertain(chat, &call_id).into()),
                RunOutcome::Complete | RunOutcome::Stopped => next = self.controls.take_next(),
            }
        }
    }
}

fn uncertain(chat: &str, call_id: &str) -> String {
    format!(
        "Verify the outcome of {call_id}, then use syzygy resolve {chat} {call_id} --result RESULT."
    )
}
