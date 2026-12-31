//! Bounded workspace reads for the current environment and opening input of each chat.
use super::{Engine, Error, Event, Fact, MESSAGE, sources::OPERATOR};
use crate::{Chat, configuration::FACT};
use std::{collections::HashMap, path::PathBuf};
use syzygy_runtime_storage::Query;

/// A chat can predate recorded environment facts or have no operator input.
pub struct ChatSummary {
    pub chat: Chat,
    pub workspace: Option<PathBuf>,
    pub first_operator_text: Option<String>,
}

impl Engine {
    /// All non-deleted chats in creation order. Load each field in one workspace
    /// query, preserving the difference between missing and empty input.
    pub fn chat_summaries(&self) -> Result<Vec<ChatSummary>, Error> {
        let chats = self.chats()?;
        let query = Query::workspace(self.workspace()).per_conversation();
        let log = self.log();
        let mut paths: HashMap<_, _> = log
            .read(&query.kinds(&[FACT]).newest_first())?
            .into_iter()
            .map(Event::read)
            .filter_map(|event| match event.fact {
                Fact::Environment(change) => Some((event.conversation, change.facts.workspace)),
                _ => None,
            })
            .collect();
        let mut inputs: HashMap<_, _> = log
            .read(&query.kinds(&[MESSAGE]).metadata(&[("source", OPERATOR)]))?
            .into_iter()
            .map(Event::read)
            .filter_map(|event| {
                let text = event.fact.message()?.message.content().text().to_owned();
                Some((event.conversation, text))
            })
            .collect();
        Ok(chats
            .into_iter()
            .map(|chat| ChatSummary {
                workspace: paths.remove(&chat.id),
                first_operator_text: inputs.remove(&chat.id),
                chat,
            })
            .collect())
    }
}
