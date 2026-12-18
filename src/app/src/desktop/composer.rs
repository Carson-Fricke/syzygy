use super::{
    Desktop, SendPrompt,
    view::{LINE, MUTED, PANEL, TEXT, icon, label, row, stack},
};
use gpui::{prelude::*, *};
use gpui_component::{
    ActiveTheme, Disableable, IconName, Sizable,
    button::{Button, ButtonVariants},
    input::Input,
    menu::{DropdownMenu, PopupMenuItem},
};

impl Desktop {
    pub(super) fn composer(&self, column: Pixels, cx: &mut Context<Self>) -> Div {
        let chat = &self.chats[self.active];
        let has_text = !self.input.read(cx).value().trim().is_empty();
        let retry = chat.transcript.retry.as_ref().filter(|_| chat.busy);
        let container = stack().w_full().flex_none().items_center();
        let mut panel = stack().w(column).min_w_0().gap_2();
        if let Some(error) = &chat.error {
            panel = panel.child(notice("chat-error", error, 0xf0aaa2));
        }
        if let Some(parent) = chat.parent {
            return container.py_3().child(
                panel.child(
                    row()
                        .gap_2()
                        .child(label(format!("Subagent · {}", chat.profile), MUTED).flex_1())
                        .child(
                            Button::new("refresh-agent")
                                .small()
                                .ghost()
                                .label("Refresh")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.select(this.active, window, cx)
                                })),
                        )
                        .child(
                            Button::new("parent")
                                .small()
                                .label("Parent chat")
                                .icon(IconName::ArrowLeft)
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.select(parent, window, cx)
                                })),
                        ),
                ),
            );
        }
        if let Some(status) = retry {
            panel = panel.child(notice("chat-retry", status, MUTED));
        }
        if let Some((preview, _)) = &chat.approval {
            panel = panel.child(self.approval(preview, cx));
        }
        let action = if chat.busy {
            Button::new("stop")
                .child(div().size(px(10.)).rounded(px(2.)).bg(rgb(PANEL)))
                .tooltip(if chat.stopping { "Stopping…" } else { "Stop" })
                .disabled(chat.stopping)
                .on_click(cx.listener(|this, _, _, cx| this.stop(cx)))
        } else {
            let resume = chat.resumable && !has_text;
            Button::new("send")
                .icon(if resume {
                    IconName::Redo
                } else {
                    IconName::ArrowUp
                })
                .tooltip(if resume { "Resume" } else { "Send" })
                .disabled(!has_text && !resume)
                .on_click(cx.listener(|this, _, window, cx| this.send(&SendPrompt, window, cx)))
        }
        .primary()
        .rounded(px(14.))
        .size(px(28.))
        .p_0();
        let box_ = row()
            .w_full()
            .items_end()
            .gap_2()
            .bg(rgb(PANEL))
            .border_1()
            .border_color(rgb(LINE))
            .rounded_lg()
            .p(px(6.))
            .child(
                Input::new(&self.input)
                    .appearance(false)
                    .flex_1()
                    .min_w_0()
                    .px(px(6.))
                    .py(px(3.)),
            )
            .child(action);
        let footer = row()
            .w_full()
            .justify_end()
            .gap_2()
            .font_family(".SystemUIFont")
            .child(self.agent_picker(cx))
            .child(self.context_meter());
        container.py_2().child(panel.child(box_).child(footer))
    }

    fn agent_picker(&self, cx: &mut Context<Self>) -> AnyElement {
        let index = self.active;
        let chat = &self.chats[index];
        let current = chat.agent_label().to_owned();
        let name = label(current.clone(), TEXT)
            .text_size(px(13.))
            .line_height(px(18.))
            .h(px(18.))
            .max_w(px(135.))
            .truncate();
        if chat.busy || chat.parent.is_some() {
            return row()
                .gap_1()
                .child(icon(IconName::Bot, 15.).text_color(rgb(MUTED)))
                .child(name)
                .into_any_element();
        }
        let saved = chat.options.is_none();
        let desktop = cx.weak_entity();
        let initial = self.options.clone();
        let home = self.accounts.directory().to_owned();
        Button::new(("agent", index))
            .small()
            .ghost()
            .tooltip("Choose agent")
            .child(name)
            .child(icon(IconName::ChevronDown, 14.))
            .dropdown_menu_with_anchor(Corner::BottomRight, move |menu, _, _| {
                let mut menu = menu.scrollable(true).min_w(px(200.)).label("Choose agent");
                let mut choices = vec![];
                if let Some(model) = &initial.model {
                    choices.push((model.clone(), model.clone(), None));
                }
                match initial.catalog(&home) {
                    Ok(Some(catalog)) => {
                        for (name, profile) in &catalog.agents {
                            choices.push((
                                name.to_owned(),
                                format!("{} · {}", name, profile.model),
                                Some(name.to_owned()),
                            ));
                        }
                    }
                    Ok(None) if initial.model.is_none() => {
                        choices.push((
                            super::DEFAULT_AGENT.into(),
                            "primary · ChatGPT".into(),
                            None,
                        ));
                    }
                    Err(error) => return menu.label(error.to_string()),
                    _ => {}
                }
                if saved {
                    let mut settings = vec![];
                    for (_, label, agent) in choices {
                        let mut option = initial.clone();
                        if agent.is_some() {
                            option.agent = agent;
                            option.model = None;
                            option.provider = None;
                        }
                        if let Ok(selection) = option.profile(&home, || Ok(Vec::new())) {
                            settings.push((
                                label,
                                crate::Change {
                                    provider: Some(selection.provider),
                                    model: Some(selection.model),
                                    reasoning: selection.reasoning_effort,
                                    ..Default::default()
                                },
                            ));
                        }
                    }
                    for id in std::iter::once(String::from("default"))
                        .chain(syzygy_harness::profiles::names())
                    {
                        settings.push((
                            format!("Harness · {id}"),
                            crate::Change {
                                harness: Some(id),
                                ..Default::default()
                            },
                        ));
                    }
                    for mode in ["read-only", "ask", "accept-edits", "autonomous"] {
                        settings.push((
                            format!("Permissions · {mode}"),
                            crate::Change {
                                permissions: Some(mode.into()),
                                ..Default::default()
                            },
                        ));
                    }
                    for (label, change) in settings {
                        let desktop = desktop.clone();
                        menu =
                            menu.item(PopupMenuItem::new(label).on_click(move |_, window, cx| {
                                let _ = desktop.update(cx, |this, cx| {
                                    this.configure(index, change.clone(), window, cx)
                                });
                            }));
                    }
                    return menu;
                }
                for (name, label, agent) in choices {
                    let desktop = desktop.clone();
                    let mut selection = initial.clone();
                    if agent.is_some() {
                        selection.model = None;
                        selection.provider = None;
                        selection.agent = agent;
                    }
                    menu = menu.item(PopupMenuItem::new(label).checked(current == name).on_click(
                        move |_, window, cx| {
                            let _ = desktop.update(cx, |this, cx| {
                                let chat = &mut this.chats[index];
                                if chat.busy || this.active != index {
                                    return;
                                }
                                let Some(options) = &mut chat.options else {
                                    return;
                                };
                                *options = super::ChatOptions {
                                    workspace: options.workspace.clone(),
                                    ..selection.clone()
                                };
                                chat.resolve_draft_model(&this.accounts);
                                chat.error = None;
                                this.input.update(cx, |state, cx| state.focus(window, cx));
                                cx.notify();
                            });
                        },
                    ));
                }
                menu
            })
            .into_any_element()
    }

    fn configure(
        &mut self,
        index: usize,
        change: crate::Change,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let chat = &mut self.chats[index];
        if self.active != index || chat.busy || chat.options.is_some() || chat.parent.is_some() {
            return;
        }
        let id = chat.id.clone();
        let accounts = self.accounts.clone();
        let store = self.store.clone();
        chat.busy = true;
        chat.error = None;
        let task = cx.background_executor().spawn(async move {
            change
                .apply(&store, &accounts, &id)
                .and_then(|()| store.settings(&id).map_err(Into::into))
                .map(|s| s.effective.resolved)
                .map_err(|e| e.to_string())
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            let _ = this.update_in(cx, |this, _, cx| {
                let chat = &mut this.chats[index];
                chat.busy = false;
                match result {
                    Ok(r) => {
                        chat.profile =
                            format!("{} · {} · {:?}", r.model, r.harness.profile, r.permissions);
                        chat.model = Some(r.model);
                        if let Err(err) = chat.refresh(&this.store) {
                            chat.error = Some(err.to_string());
                        }
                    }
                    Err(err) => chat.error = Some(err),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn approval(&self, preview: &str, cx: &mut Context<Self>) -> Div {
        let mut choices = row().gap_2().child(label("Allow this action?", TEXT));
        for (name, allow) in [("Deny", false), ("Allow once", true)] {
            choices = choices.child(Button::new(name).small().label(name).on_click(cx.listener(
                move |this, _, _, cx| {
                    if let Some((_, answer)) = this.chats[this.active].approval.take() {
                        let _ = answer.send(allow);
                    }
                    cx.notify();
                },
            )));
        }
        stack()
            .p_3()
            .gap_2()
            .bg(rgb(PANEL))
            .rounded_md()
            .child(
                div()
                    .id("approval-preview")
                    .max_h(px(140.))
                    .overflow_y_scroll()
                    .font_family(cx.theme().mono_font_family.clone())
                    .text_size(px(13.))
                    .child(preview.to_owned()),
            )
            .child(choices)
    }
}

fn notice(id: &'static str, text: &str, color: u32) -> Stateful<Div> {
    div()
        .id(id)
        .max_h(px(90.))
        .overflow_y_scroll()
        .text_size(px(13.))
        .text_color(rgb(color))
        .child(text.to_owned())
}
