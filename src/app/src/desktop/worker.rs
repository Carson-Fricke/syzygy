//! Running a chat's turns off the window's thread, and what the window hears
//! while they run.

use super::super::{
    AccountStore, ChatOptions, Result, approval_preview,
    chats::{Chats, Finish, Run},
};
use async_channel::Sender;
use runtime::{
    contracts::OutputDelta,
    engine::read::{Event, Fact},
};
use std::{
    io,
    sync::{Arc, mpsc},
};
use syzygy_agent::workspace::Approval;

pub(super) enum Update {
    /// The new chat was saved with this model.
    Created {
        profile: String,
        model: String,
    },
    /// Entries landed in the chat: read them from the log.
    Changed,
    /// Provisional output from the running model request.
    Output(OutputDelta),
    Approval {
        preview: String,
        answer: mpsc::Sender<bool>,
    },
    Finished(std::result::Result<Finish, String>),
}

pub(super) struct Request {
    pub chats: Arc<Chats>,
    pub accounts: AccountStore,
    pub chat: String,
    /// Present for a chat that is not saved yet.
    pub options: Option<ChatOptions>,
    /// The operator's message and its id, if any.
    pub prompt: Option<(String, String)>,
}

impl Request {
    /// Save the chat if it is new, then run its turns, with the prompt
    /// first. The provider is opened and checked before anything is sent.
    pub fn run(self, updates: &Sender<Update>) -> Result<Finish> {
        let binding = match self.options {
            Some(options) => {
                let binding = options.binding(&self.accounts)?;
                self.chats.create(&self.chat, &binding)?;
                let profile = binding
                    .agent
                    .clone()
                    .unwrap_or_else(|| binding.model.clone());
                let _ = updates.send_blocking(Update::Created {
                    profile,
                    model: binding.model.clone(),
                });
                binding
            }
            None => self.chats.binding(&self.chat)?,
        };
        let provider = binding.open(&self.accounts)?;
        let output = updates.clone();
        let approvals = updates.clone();
        let observer = updates.clone();
        let run = Run::new(
            &binding,
            provider,
            move |delta| {
                let _ = output.send_blocking(Update::Output(delta));
            },
            move |action: Approval<'_>| {
                let (answer, reply) = mpsc::channel();
                approvals
                    .send_blocking(Update::Approval {
                        preview: approval_preview(action),
                        answer,
                    })
                    .map_err(io::Error::other)?;
                Ok(reply.recv().unwrap_or(false))
            },
            // Streamed fragments reach the window as output; the rest is read
            // back from the log in order.
            move |event: &Event| {
                if !matches!(event.fact, Fact::Output(_)) {
                    let _ = observer.send_blocking(Update::Changed);
                }
            },
        );
        Ok(self.chats.drive(&self.chat, run, self.prompt)?)
    }
}
