//! Chat actions keep stable sidebar indices even while another run streams.
use super::{Chat, Desktop, Result, Uuid, sidebar};
use gpui::{Context, Window};
use serde_json::Value;

impl Desktop {
    pub(super) fn fork_turn(&mut self, position: u64, window: &mut Window, cx: &mut Context<Self>) {
        let source = &self.chats[self.active];
        let id = Uuid::new_v4().to_string();
        if let Err(e) = self.store.fork(&source.id, position, &id) {
            self.chats[self.active].error = Some(e.to_string());
        } else {
            let index = self.chats.len();
            let child = Chat {
                id,
                workspace: source.workspace,
                title: format!("Fork of {}", source.title),
                fork_at: Some(position),
                parent: Some(self.active),
                ..Chat::default()
            };
            self.chats.push(child);
            self.chats[self.active].children.push(index);
            self.select(index, window, cx);
        }
        cx.notify();
    }

    pub(super) fn steer_agent(
        &mut self,
        index: usize,
        text: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let chat = &self.chats[index];
        let deliver = || -> Result<usize> {
            let engine = self.store.engine().clone();
            let root = engine.execution_root(&chat.id)?;
            let owner = self
                .chats
                .iter()
                .position(|c| c.id == root && !c.removed)
                .ok_or("agent's chat is unavailable")?;
            engine.send(&chat.id, &Uuid::new_v4().to_string(), &text, Value::Null)?;
            Ok(owner)
        };
        match deliver() {
            Ok(root) => {
                self.chats[index].draft.clear();
                self.set_input(String::new(), window, cx);
                self.chats[index].error = None;
                if !self.chats[root].busy {
                    self.start(root, None, window, cx);
                }
            }
            Err(e) => self.chats[index].error = Some(e.to_string()),
        }
        if let Err(e) = self.chats[index].refresh(&self.store) {
            self.chats[index].error = Some(e.to_string());
        }
        cx.notify();
    }

    pub(super) fn archive_chat(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let chat = &mut self.chats[self.active];
        match self.store.engine().archive(&chat.id, !chat.archived) {
            Ok(()) => {
                chat.archived = !chat.archived;
                if chat.archived {
                    let workspace = chat.workspace;
                    self.new_in(workspace, window, cx);
                }
            }
            Err(e) => chat.error = Some(e.to_string()),
        }
        cx.notify();
    }

    pub(super) fn delete_chat(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let index = self.active;
        let id = self.chats[index].id.clone();
        let engine = self.store.engine().clone();
        let result = (|| -> Result<()> {
            let Some(ids) = self.chats[index].confirm_delete.take() else {
                self.chats[index].confirm_delete = Some(engine.tree(&id)?);
                return Ok(());
            };
            if self
                .chats
                .iter()
                .any(|c| ids.contains(&c.id) && (c.busy || c.configuring))
            {
                return Err("Stop running chats in this branch before deleting it.".into());
            }
            let cleanup = engine.delete_confirmed(&id, &ids);
            if cleanup.is_err() && engine.deleted(&id)?.is_none() {
                cleanup?;
                return Ok(());
            }
            for chat in &mut self.chats {
                if ids.contains(&chat.id) {
                    chat.removed = true;
                    chat.transcript = Default::default();
                    chat.draft.clear();
                }
            }
            let workspace = self.chats[index].workspace;
            self.history = Default::default();
            let mut options = self.options.clone();
            options.workspace = self.workspaces[workspace].path.clone();
            let next = sidebar::draft(&mut self.chats, workspace, options);
            self.display_chat(next, window, cx);
            if let Err(error) = cleanup {
                self.chats[next].error =
                    Some(format!("Deleted. Cleanup will retry on startup. {error}"));
            }
            self.chats[index].draft.clear();
            self.history = Default::default();
            Ok(())
        })();
        if let Err(e) = result {
            self.chats[index].error = Some(e.to_string());
        }
        cx.notify();
    }
}
