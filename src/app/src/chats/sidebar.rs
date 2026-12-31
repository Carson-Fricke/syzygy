//! The saved chats a sidebar lists, read together rather than chat by chat.

use super::*;
use runtime::engine::Error;
use std::path::PathBuf;

type SidebarRow = (runtime::engine::Chat, PathBuf, String);

impl Chats {
    /// One workspace read per field, regardless of the number of saved chats.
    pub(crate) fn sidebar_rows(&self) -> Result<(Vec<SidebarRow>, usize), Error> {
        let chats = self.engine.chat_summaries()?;
        let total = chats.len();
        let rows: Vec<_> = chats
            .into_iter()
            .filter_map(|summary| {
                Some((
                    summary.chat,
                    summary.workspace?,
                    summary.first_operator_text.unwrap_or_default(),
                ))
            })
            .collect();
        let unreadable = total - rows.len();
        Ok((rows, unreadable))
    }
}
