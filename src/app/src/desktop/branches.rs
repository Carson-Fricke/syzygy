//! Chat actions keep stable sidebar indices even while another run streams.
use super::{Chat, Desktop, Result, Uuid};
use gpui::{Context, Window, div, prelude::*, px};
use gpui_component::{
    WindowExt,
    dialog::DialogButtonProps,
    input::{Input, InputState},
};
use runtime::engine::Delivery;

impl Chat {
    pub(super) fn manageable(&self) -> bool {
        !self.removed
            && !self.agent
            && self.workflow.is_none()
            && self.options.is_none()
            && !self.busy
            && !self.configuring
    }
}

impl Desktop {
    pub(super) fn fork_turn(
        &mut self,
        index: usize,
        position: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let source = &self.chats[index];
        let id = Uuid::new_v4().to_string();
        if let Err(e) = self.store.fork(&source.id, position, &id) {
            self.chats[index].error = Some(e.to_string());
        } else {
            let child = Chat {
                id,
                workspace: source.workspace,
                title: format!("Fork of {}", source.title),
                fork_at: Some(position),
                parent: Some(index),
                ..Chat::default()
            };
            let child_index = self.chats.len();
            self.chats.push(child);
            self.chats[index].children.push(child_index);
            self.select(child_index, window, cx);
        }
        cx.notify();
    }

    pub(super) fn steer_agent(
        &mut self,
        index: usize,
        term: u64,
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
            // A reused executor can start another assignment between render
            // and delivery. Admission checks the term in the same append.
            let mut message = Delivery::operator(&Uuid::new_v4().to_string(), &text, Vec::new())?;
            message.term = Some(term);
            engine.deliver(&chat.id, message)?;
            Ok(owner)
        };
        match deliver() {
            Ok(root) => {
                self.set_input(String::new(), window, cx);
                self.chats[index].error = None;
                if !self.chats[root].busy {
                    self.start(root, None, window, cx);
                }
            }
            Err(e) => self.chats[index].error = Some(e.to_string()),
        }
        self.request_refresh(index, false, cx);
        cx.notify();
    }

    pub(super) fn rename_chat(&mut self, index: usize, title: &str) -> Result<()> {
        let chat = &mut self.chats[index];
        if !chat.manageable() {
            return Err("Chat is unavailable".into());
        }
        let title = title.trim();
        if title.is_empty() || title.chars().count() > 160 || title.chars().any(char::is_control) {
            return Err("Use a single line of 1 to 160 characters.".into());
        }
        self.store.engine().update_chat(
            &chat.id,
            serde_json::Map::from_iter([("title".into(), title.into())]),
        )?;
        chat.title = title.to_owned();
        chat.renamed = true;
        chat.refresh.invalidate();
        Ok(())
    }

    pub(super) fn prompt_rename(&self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let desktop = cx.weak_entity();
        let field =
            cx.new(|cx| InputState::new(window, cx).default_value(self.chats[index].title.clone()));
        let error = cx.new(|_| String::new());
        let focus = field.clone();
        window.open_dialog(cx, move |dialog, _, cx| {
            let (desktop, field, error) = (desktop.clone(), field.clone(), error.clone());
            dialog
                .title("Rename chat")
                .confirm()
                .w(px(420.))
                .button_props(
                    DialogButtonProps::default()
                        .ok_text("Rename")
                        .cancel_text("Cancel"),
                )
                .child(Input::new(&field))
                .child(
                    div()
                        .text_color(gpui::rgb(0xf1a39d))
                        .child(error.read(cx).clone()),
                )
                .on_ok(move |_, _, cx| {
                    let title = field.read(cx).value();
                    desktop
                        .update(cx, |this, cx| {
                            if let Err(e) = this.rename_chat(index, &title) {
                                error.update(cx, |message, cx| {
                                    *message = e.to_string();
                                    cx.notify()
                                });
                                cx.notify();
                                return false;
                            }
                            cx.notify();
                            true
                        })
                        .unwrap_or(true)
                })
        });
        window.on_next_frame(move |w, cx| {
            focus.update(cx, |input, cx| input.focus(w, cx));
            w.dispatch_action(Box::new(gpui_component::input::SelectAll), cx);
        });
    }

    pub(super) fn archive_chat(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.chats[index].manageable() {
            return;
        }
        let chat = &mut self.chats[index];
        match self.store.engine().archive(&chat.id, !chat.archived) {
            Ok(()) => {
                chat.archived = !chat.archived;
                if chat.archived && index == self.active {
                    let workspace = chat.workspace;
                    self.new_in(workspace, window, cx);
                }
            }
            Err(e) => chat.error = Some(e.to_string()),
        }
        cx.notify();
    }

    pub(super) fn confirm_delete(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let chat = &self.chats[index];
        if !chat.manageable() {
            return;
        }
        let ids = match self.store.engine().tree(&chat.id) {
            Ok(ids) => ids,
            Err(error) => {
                self.chats[index].error = Some(error.to_string());
                cx.notify();
                return;
            }
        };
        let title = chat.title.clone();
        let forks = self
            .chats
            .iter()
            .filter(|c| c.fork_at.is_some() && ids.contains(&c.id))
            .count();
        let branch = match forks {
            0 => String::new(),
            1 => " and its fork".into(),
            n => format!(" and its {n} forks"),
        };
        let message =
            format!("Delete “{title}”{branch}? This also removes child runs and cannot be undone.");
        let desktop = cx.weak_entity();
        window.open_dialog(cx, move |dialog, _, _| {
            let (desktop, ids) = (desktop.clone(), ids.clone());
            dialog
                .title("Delete chat?")
                .confirm()
                .w(px(420.))
                .button_props(
                    DialogButtonProps::default()
                        .ok_text("Delete")
                        .cancel_text("Cancel"),
                )
                .child(div().child(message.clone()))
                .on_ok(move |_, window, cx| {
                    let _ =
                        desktop.update(cx, |this, cx| this.delete_chat(index, &ids, window, cx));
                    true
                })
        });
    }

    fn delete_chat(
        &mut self,
        index: usize,
        ids: &[String],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.chats[index].manageable() {
            return;
        }
        let id = self.chats[index].id.clone();
        let engine = self.store.engine().clone();
        let result = (|| -> Result<()> {
            if self
                .chats
                .iter()
                .any(|c| ids.contains(&c.id) && (c.busy || c.configuring))
            {
                return Err("Stop running chats in this branch before deleting it.".into());
            }
            let cleanup = engine.delete_confirmed(&id, ids);
            if cleanup.is_err() && engine.deleted(&id)?.is_none() {
                cleanup?;
                return Ok(());
            }
            for chat in &mut self.chats {
                if ids.contains(&chat.id) {
                    chat.removed = true;
                    chat.transcript = Default::default();
                }
            }
            self.remove_orphans(window, cx);
            if let Err(error) = cleanup {
                self.chats[self.active].error =
                    Some(format!("Deleted. Cleanup will retry on startup. {error}"));
            }
            Ok(())
        })();
        if let Err(e) = result {
            self.chats[index].error = Some(e.to_string());
        }
        cx.notify();
    }
}
