//! Running a chat's turns off the window's thread, and what the window hears
//! while they run.

use super::super::{
    ChatOptions, Result, Session, approval_preview,
    catalog::Home,
    chats::{Chats, Finish, Run},
};
use async_channel::Sender;
use runtime::{
    contracts::OutputDelta,
    engine::{
        configuration::AgentConfig,
        read::{Event, Fact},
    },
};
use std::{
    io,
    sync::{Arc, mpsc},
};
use syzygy_local_tools::Approval;

pub(super) struct PendingApproval {
    pub id: uuid::Uuid,
    pub owner: String,
    pub kind: syzygy_local_tools::approve::ActionKind,
    pub preview: String,
    pub answer: mpsc::Sender<bool>,
}

pub(super) enum Update {
    /// The new chat was saved.
    Created,
    /// Entries landed in this chat, or in one it handed work to: read them
    /// from the log.
    Changed(String),
    /// Already committed by this worker. No database round trip is needed.
    Committed(Box<Event>),
    /// Provisional output from the running model request.
    Output(OutputDelta),
    Approval(PendingApproval),
    Finished(std::result::Result<Finish, String>),
}

pub(super) struct Request {
    pub chats: Arc<Chats>,
    pub home: Home,
    pub chat: String,
    /// For a chat that is not saved yet, how it starts, and its settings
    /// unless its account's first model is still to be found.
    pub draft: Option<(ChatOptions, Option<AgentConfig>)>,
    /// The operator's message and its id, if any.
    pub prompt: Option<(String, String)>,
}

impl Request {
    /// Save the chat if it is new, then run its turns, with the prompt
    /// first. The provider is opened and checked before anything is sent.
    pub fn run(self, updates: &Sender<Update>) -> Result<Finish> {
        let binding = match self.draft {
            Some((options, config)) => {
                let binding = match config {
                    Some(config) => Session::new(config, options.workspace_path()?, &self.home)?,
                    None => options.binding(&self.home)?,
                };
                self.chats.create(&self.chat, &binding)?;
                let _ = updates.send_blocking(Update::Created);
                binding
            }
            None => self.chats.binding(&self.chat)?,
        };
        let provider = binding.open(&self.home.accounts, &self.chat)?;
        let output = updates.clone();
        let approvals = updates.clone();
        let observer = updates.clone();
        let root = self.chat.clone();
        let run = Run::new(
            &binding,
            provider,
            move |delta| {
                let _ = output.send_blocking(Update::Output(delta));
            },
            move |owner, action: Approval<'_>| {
                let (answer, reply) = mpsc::channel();
                approvals
                    .send_blocking(Update::Approval(PendingApproval {
                        id: uuid::Uuid::new_v4(),
                        owner: owner.to_owned(),
                        kind: action.kind(),
                        preview: approval_preview(action),
                        answer,
                    }))
                    .map_err(io::Error::other)?;
                Ok(reply.recv().unwrap_or(false))
            },
            // Durable output advances the log cursor. Provisional deltas
            // remain the only source of live text for the local root.
            move |event: &Event| {
                if event.conversation == root {
                    let _ = observer.send_blocking(Update::Committed(Box::new(event.clone())));
                } else if !matches!(event.fact, Fact::Output(_)) {
                    let _ = observer.send_blocking(Update::Changed(event.conversation.clone()));
                }
            },
        )?;
        Ok(self.chats.drive(&self.chat, run, self.prompt)?)
    }
}
