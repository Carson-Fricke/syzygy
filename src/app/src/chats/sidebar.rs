//! The saved chats a sidebar lists, read together rather than chat by chat.

use super::*;
use std::{collections::HashMap, path::PathBuf};

use runtime::{
    engine::{
        Error,
        read::{Event, Fact},
    },
    storage::{Log, Query},
};

type SidebarRow = (runtime::engine::Chat, PathBuf, String);

impl Chats {
    /// One workspace read per field, regardless of the number of saved chats.
    pub(crate) fn sidebar_rows(&self) -> Result<(Vec<SidebarRow>, usize), Error> {
        use runtime::engine::{configuration::FACT, kinds::MESSAGE, sources::OPERATOR};
        let chats = self.engine.chats()?;
        let query = Query::workspace(self.engine.workspace()).per_conversation();
        let log = self.engine.log();
        let mut paths: HashMap<_, _> = log
            .read(&query.kinds(&[FACT]).newest_first())?
            .into_iter()
            .map(Event::read)
            .filter_map(|event| match event.fact {
                Fact::Environment(change) => Some((event.conversation, change.facts.workspace)),
                _ => None,
            })
            .collect();
        let mut titles: HashMap<_, _> = log
            .read(&query.kinds(&[MESSAGE]).metadata(&[("source", OPERATOR)]))?
            .into_iter()
            .map(Event::read)
            .filter_map(|event| {
                let title = event.fact.message()?.message.content().text().to_owned();
                Some((event.conversation, title))
            })
            .collect();
        let total = chats.len();
        let rows: Vec<_> = chats
            .into_iter()
            .filter_map(|chat| {
                let path = paths.remove(&chat.id)?;
                let title = titles.remove(&chat.id).unwrap_or_default();
                Some((chat, path, title))
            })
            .collect();
        let unreadable = total - rows.len();
        Ok((rows, unreadable))
    }
}
