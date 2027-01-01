use super::motion::{self, Button};
use super::{
    CycleSendMode, Desktop, SendPrompt, options,
    view::{ACTIVE_CHAT, LINE, MUTED, PANEL, SURFACE, TEXT, fading_label, icon, label, row, stack},
    worker,
    workflow::ChatView,
};
use gpui::{prelude::*, *};
use gpui_component::{
    ActiveTheme, Disableable, IconName, Sizable,
    button::ButtonVariants,
    input::{Input, Paste},
};

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum Destination {
    Chat(usize),
    Agent(usize, u64),
    Parent(usize, String),
}

impl Destination {
    /// Only chat workers have a next turn. Agent input is bound to a specific term.
    pub(super) fn chat(&self) -> Option<usize> {
        match self {
            Self::Chat(i) | Self::Parent(i, _) => Some(*i),
            Self::Agent(..) => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum SendMode {
    Steer,
    Queue,
}

impl Desktop {
    /// Bind a draft to the agent term on screen. A read-only workflow must
    /// never silently route a message to its parent.
    pub(super) fn destination(&self, id: usize) -> Option<Destination> {
        if self.tabs[&id].is_browser() {
            return None;
        }
        self.chat_destination(&self.chat_view(id))
    }

    fn chat_destination(&self, view: &ChatView) -> Option<Destination> {
        let i = view.index;
        let chat = &self.chats[i];
        if chat.workflow.is_some() || !view.current || chat.removed {
            return None;
        }
        if !chat.agent {
            return Some(Destination::Chat(i));
        }
        if chat.accepts_input {
            return Some(Destination::Agent(i, chat.transcript.agent_term()?));
        }
        let mut parent = i;
        while self.chats[parent].agent {
            parent = self.chats[parent].parent?;
        }
        self.chats[parent]
            .workflow
            .is_none()
            .then(|| Destination::Parent(parent, chat.title.clone()))
    }

    pub(super) fn composer(
        &self,
        id: usize,
        column: Pixels,
        view: &ChatView,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let tab = &self.tabs[&id];
        let index = view.index;
        let destination = self.chat_destination(view);
        let target_chat = destination.as_ref().and_then(Destination::chat);
        let busy = target_chat.is_some_and(|i| self.chats[i].busy);
        let menu = tab.send_menu.filter(|_| busy && id == self.focused);
        let read_only = destination.is_none();
        let chat = &self.chats[index];
        let has_text = !tab.input.read(cx).value().trim().is_empty();
        let container = stack().w_full().flex_none().items_center();
        let mut panel = stack().w(column).min_w_0().gap_2();
        if tab.checking_input.is_some() {
            panel = panel.child(label("Running input hooks…", MUTED));
        }
        // The transcript ends with the failure that blocks the chat.
        if let Some(error) = &chat.error
            && !chat.transcript.explains(error)
        {
            panel = panel.child(notice("chat-error", error, 0xf0aaa2));
        }
        if let Some(sent) = chat.unsent.front() {
            let restore = !sent.images.is_empty();
            panel = panel.child(
                Button::new("copy-unsent")
                    .small()
                    .label(if restore {
                        "Restore unsent message and images"
                    } else {
                        "Copy unsent message"
                    })
                    .disabled(restore && (read_only || !tab.input.read(cx).value().is_empty()))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        if let Some(mut sent) = this.chats[index].unsent.pop_front() {
                            if sent.images.is_empty() {
                                cx.write_to_clipboard(ClipboardItem::new_string(sent.draft));
                            } else {
                                sent.tab = id;
                                this.restore_submission(index, sent, window, cx);
                            }
                            cx.notify();
                        }
                    })),
            );
        }
        let target = match &destination {
            Some(Destination::Chat(_)) => None,
            Some(Destination::Agent(..)) => Some("Message agent".into()),
            Some(Destination::Parent(_, name)) => Some(format!("Ask parent about {name}")),
            None => Some("Read-only".into()),
        };
        if let Some(Destination::Parent(i, _)) = &destination
            && let Some(error) = &self.chats[*i].error
        {
            panel = panel.child(notice("target-error", error, 0xf0aaa2));
        }
        let stale = tab
            .draft_target
            .as_ref()
            .zip(destination.as_ref())
            .is_some_and(|(old, new)| old != new);
        if stale {
            panel = panel.child(
                row()
                    .gap_1()
                    .flex_wrap()
                    .child(label("Destination changed. Draft held.", 0xe9bc79))
                    .child(
                        Button::new("retarget")
                            .small()
                            .label("Use new destination")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                let dest = this.destination(id);
                                this.tabs.get_mut(&id).unwrap().draft_target = dest;
                                cx.notify();
                            })),
                    ),
            );
        }
        if let Some(retry) = chat.retry() {
            panel = panel.child(super::retry::RetryLine::new(id, retry));
        }
        if let Some(pending) = chat.approvals.front() {
            panel = panel.child(self.approval(index, pending, cx));
        }
        if let Some(i) = target_chat
            && !self.chats[i].queued.is_empty()
        {
            panel = panel.child(self.queued_messages(i, cx));
        }
        let action = if !read_only && chat.busy && !has_text {
            Button::new("stop")
                .child(div().size(px(10.)).rounded(px(2.)).bg(rgb(PANEL)))
                .tooltip(if chat.stopping { "Stopping…" } else { "Stop" })
                .disabled(chat.stopping)
                .on_click(cx.listener(move |this, _, _, cx| this.stop(index, cx)))
        } else {
            let resume = chat.resumable && !has_text;
            Button::new("send")
                .icon(if resume {
                    IconName::Redo
                } else {
                    IconName::ArrowUp
                })
                .tooltip(if read_only {
                    "This agent is read-only"
                } else if resume {
                    "Resume"
                } else if busy {
                    "Steer or queue"
                } else {
                    "Send"
                })
                .disabled(
                    read_only
                        || tab.checking_input.is_some()
                        || !chat.can_send()
                        || target_chat.is_some_and(|i| !self.chats[i].can_send())
                        || !tab.images_ready()
                        || stale
                        || (!has_text && !resume),
                )
                .on_click(cx.listener(move |this, _, window, cx| this.send(id, window, cx)))
        }
        .primary()
        .rounded(px(14.))
        .size(px(28.))
        .p_0();
        let action = div()
            .debug_selector(|| format!("send-button-{id}"))
            .relative()
            .flex_none()
            .size(px(28.))
            .child(action)
            .when_some(menu, |el, selected| {
                el.child(
                    div()
                        .absolute()
                        .right_0()
                        .bottom_0()
                        // Keep the send button inside the dismissal bounds.
                        .pb(px(34.))
                        .on_mouse_down_out(cx.listener(move |this, _, _, cx| {
                            this.dismiss_send_menu(id, cx);
                        }))
                        .child(deferred(self.send_menu(id, selected, cx))),
                )
            });
        let bounds = tab.composer_bounds.clone();
        if !tab.images.is_empty() {
            let mut previews = row()
                .id("attached-images")
                .flex_wrap()
                .gap_2()
                .max_h(px(182.))
                .overflow_y_scroll();
            let mut errors = Vec::new();
            for (i, slot) in tab.images.iter().enumerate() {
                let marker = slot.marker();
                let picture = div()
                    .w_full()
                    .h(px(58.))
                    .flex()
                    .items_center()
                    .justify_center();
                let picture = match &slot.preview {
                    Some(Ok(preview)) => picture.child(
                        img(preview.thumbnail.clone())
                            .size_full()
                            .object_fit(ObjectFit::Contain),
                    ),
                    Some(Err(error)) => {
                        errors.push(format!("{marker} {error}"));
                        picture.child(label("Unavailable", 0xf0aaa2))
                    }
                    None => picture.child(label("Loading…", MUTED)),
                };
                previews = previews.child(
                    stack()
                        .debug_selector(|| format!("attached-image-{id}-{i}"))
                        .flex_none()
                        .w(px(98.))
                        .p_1()
                        .bg(rgb(PANEL))
                        .border_1()
                        .border_color(rgb(LINE))
                        .rounded_md()
                        .child(picture)
                        .child(
                            row()
                                .justify_between()
                                .child(label(marker.clone(), TEXT))
                                .child(
                                    Button::new(("remove-image", i))
                                        .ghost()
                                        .icon(IconName::Close)
                                        .size(px(20.))
                                        .p_0()
                                        .tooltip(format!("Remove {marker}"))
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.remove_image(id, &marker, window, cx);
                                        })),
                                ),
                        ),
                );
            }
            if !errors.is_empty() {
                panel = panel.child(notice("image-error", &errors.join("\n"), 0xf0aaa2));
            }
            panel = panel.child(previews);
        }
        let overlay = (id == self.focused && self.panel.is_some()).then(|| cx.entity_id());
        let box_ = row()
            .relative()
            .child(
                canvas(
                    move |rect, _, cx| {
                        if bounds.replace(rect) != rect
                            && let Some(id) = overlay
                        {
                            cx.defer(move |cx| cx.notify(id));
                        }
                    },
                    |_, _, _, _| {},
                )
                .absolute()
                .inset_0()
                .size_full(),
            )
            .debug_selector(|| format!("composer-{id}"))
            .when(read_only, |el| {
                el.opacity(0.58)
                    .debug_selector(|| format!("readonly-composer-{id}"))
            })
            .key_context(if menu.is_some() {
                "Composer SendMenu"
            } else {
                "Composer"
            })
            .on_action(cx.listener(move |this, _: &CycleSendMode, _, cx| {
                if let Some(selected) = &mut this.tabs.get_mut(&id).unwrap().send_menu {
                    *selected = match selected {
                        SendMode::Steer => SendMode::Queue,
                        SendMode::Queue => SendMode::Steer,
                    };
                    cx.notify();
                }
            }))
            .capture_action(cx.listener(move |this, _: &Paste, window, cx| {
                if !read_only {
                    this.paste_images(id, window, cx);
                }
            }))
            .on_action(
                cx.listener(move |this, _: &SendPrompt, window, cx| this.send(id, window, cx)),
            )
            .w_full()
            .items_end()
            .gap_2()
            .bg(rgb(PANEL))
            .border_1()
            .border_color(rgb(LINE))
            .rounded_lg()
            .p(px(6.))
            .child(
                Button::new("attach-images")
                    .ghost()
                    .icon(IconName::Plus)
                    .size(px(28.))
                    .p_0()
                    .tooltip("Attach images")
                    .disabled(read_only)
                    .on_click(
                        cx.listener(move |this, _, window, cx| this.pick_images(id, window, cx)),
                    ),
            )
            .child(
                Input::new(&tab.input)
                    .disabled(read_only)
                    .appearance(false)
                    .flex_1()
                    .min_w_0()
                    .px(px(6.))
                    .py(px(3.)),
            )
            .child(action);
        // Each split owns its location. Give the controls their own row
        // when the pane is too narrow for both the path and the picker.
        let narrow = column < px(490.);
        // The path sizes to its contents, bounded by the folder and status.
        // A zero flex basis gives the title only what the workspace and slash leave.
        let path = row()
            .min_w_0()
            .gap_1()
            .child(
                label(self.workspaces[chat.workspace].name(), MUTED)
                    .debug_selector(|| format!("location-workspace-{id}"))
                    .min_w_0()
                    .truncate(),
            )
            .child(
                label("/", MUTED)
                    .debug_selector(|| format!("location-slash-{id}"))
                    .flex_none(),
            )
            .child(
                fading_label(
                    label(chat.title.clone(), MUTED)
                        .debug_selector(|| format!("location-line-{id}")),
                    rgb(SURFACE).into(),
                    px(0.),
                )
                .flex_1()
                .debug_selector(|| format!("location-title-{id}")),
            );
        let status = chat
            .agent_status
            .map_or_else(|| chat.status.clone(), |s| s.as_str().replace('_', " "));
        let location = row()
            // Leave a pixel for fractional rounding across nested split panes.
            .pr(px(1.))
            .debug_selector(|| format!("chat-location-{id}"))
            .min_w_0()
            .gap_1()
            .overflow_hidden()
            .child(
                icon(IconName::FolderOpen, 13.)
                    .text_color(rgb(MUTED))
                    .flex_none(),
            )
            .child(path)
            .when(view.current && !status.is_empty(), |el| {
                el.child(
                    label(status, 0x80d1ae)
                        .debug_selector(|| format!("location-status-{id}"))
                        .flex_none(),
                )
            });
        let controls = row()
            .debug_selector(|| format!("location-controls-{id}"))
            .min_w_0()
            .justify_end()
            .gap_2()
            .when_some(target, |el, text| {
                el.child(label(text, MUTED).min_w_0().truncate())
            })
            .when(!chat.agent, |el| {
                // When the picker shares a row, leave room for the workspace and status.
                let available = if narrow { column } else { column - px(330.) };
                el.child(self.agent_picker(id, available, cx))
            })
            .when(view.current, |el| el.child(self.context_meter(id, cx)));
        let footer = if narrow {
            stack().gap_1().child(location).child(controls.w_full())
        } else {
            row().gap_2().child(location.flex_1()).child(controls)
        };
        let footer = footer.w_full().font_family(".SystemUIFont");
        // Offer the way back once new output no longer follows. The arrow
        // sits in the gutter, level with the controls inside the box.
        let behind = if tab.following() { 0. } else { 1. };
        let behind = motion::approach(("to-end", id), behind, window, cx);
        let field = div()
            .relative()
            .w_full()
            .child(box_)
            .when(behind > 0., |el| {
                el.child(
                    div()
                        .absolute()
                        .right(relative(1.))
                        .bottom(px(9.))
                        .pr(px(4.))
                        .opacity(behind)
                        .child(
                            Button::new(("to-end", id))
                                .debug_selector(|| format!("to-end-{id}"))
                                .ghost()
                                .xsmall()
                                .size(px(24.))
                                .p_0()
                                .tooltip("Scroll to the end")
                                .glyph(|t| {
                                    icon(IconName::ArrowDown, 14.)
                                        .text_color(motion::mix(rgb(MUTED), rgb(0xffffff), t))
                                        .into_any_element()
                                })
                                .on_click(
                                    cx.listener(move |this, _, _, cx| this.jump_to_end(id, cx)),
                                ),
                        ),
                )
            });
        container.py_2().child(panel.child(field).child(footer))
    }

    pub(super) fn dismiss_send_menu(&mut self, id: usize, cx: &mut Context<Self>) -> bool {
        let Some(tab) = self.tabs.get_mut(&id) else {
            return false;
        };
        if tab.send_menu.take().is_none() {
            return false;
        }
        cx.notify();
        true
    }

    fn send_menu(&self, id: usize, selected: SendMode, cx: &mut Context<Self>) -> Div {
        let mut menu = stack()
            .debug_selector(|| format!("send-menu-{id}"))
            .occlude()
            .w(px(188.))
            .p_1()
            .gap_0p5()
            .rounded_lg()
            .border_1()
            .border_color(rgb(0x424245))
            .bg(rgb(PANEL))
            .shadow_lg()
            .on_mouse_down(MouseButton::Left, |_, window, cx| {
                window.prevent_default();
                cx.stop_propagation();
            });
        for (mode, title, hint) in [
            (SendMode::Steer, "Steer", "Guide the current turn"),
            (SendMode::Queue, "Queue", "Send after this turn"),
        ] {
            menu = menu.child(
                row()
                    .id(title)
                    .debug_selector(|| format!("send-{title}-{id}"))
                    .rounded_md()
                    .px_2()
                    .py_1()
                    .cursor_pointer()
                    .child(
                        stack()
                            .flex_1()
                            .child(label(title, TEXT).text_size(px(13.)))
                            .child(label(hint, MUTED)),
                    )
                    .when(selected == mode, |el| {
                        el.bg(rgb(0x373242))
                            .child(icon(IconName::Check, 16.).text_color(rgb(ACTIVE_CHAT)))
                    })
                    .on_mouse_move(cx.listener(move |this, _, _, cx| {
                        let selection = &mut this.tabs.get_mut(&id).unwrap().send_menu;
                        if selection.is_some() && *selection != Some(mode) {
                            *selection = Some(mode);
                            cx.notify();
                        }
                    }))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.tabs.get_mut(&id).unwrap().send_menu = Some(mode);
                        this.send(id, window, cx);
                    })),
            );
        }
        menu
    }

    fn queued_messages(&self, index: usize, cx: &mut Context<Self>) -> Stateful<Div> {
        let mut list = stack()
            .id("queued-messages")
            .max_h(px(88.))
            .overflow_y_scroll();
        for (n, queued) in self.chats[index].queued.iter().enumerate() {
            let message = queued.prompt.id.clone();
            list = list.child(
                row()
                    .debug_selector(|| format!("queued-{index}-{n}"))
                    .gap_2()
                    .flex_none()
                    .child(label("Queued", ACTIVE_CHAT))
                    .child(
                        label(super::preview(&queued.prompt.text), MUTED)
                            .flex_1()
                            .min_w_0()
                            .truncate(),
                    )
                    .child(
                        Button::new(("remove-queued", n))
                            .ghost()
                            .icon(IconName::Close)
                            .size(px(22.))
                            .p_0()
                            .tooltip("Take back queued message")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                let queue = &mut this.chats[index].queued;
                                if let Some(at) =
                                    queue.iter().position(|item| item.prompt.id == message)
                                {
                                    let item = queue.remove(at).unwrap();
                                    this.restore_submission(index, item.submission, window, cx);
                                    cx.notify();
                                }
                            })),
                    ),
            );
        }
        list
    }

    /// What the chat runs, and the way to its settings. A turn keeps the
    /// settings it started with, so they open once it ends.
    fn agent_picker(&self, id: usize, column: Pixels, cx: &mut Context<Self>) -> AnyElement {
        let chat = &self.chats[self.tabs[&id].page.index];
        let (config, served) = self.preview(id);
        let open = self.panel.is_some() && self.focused == id;
        let agent = crate::label(&config);
        let mut words = vec![agent.clone()];
        if agent != *config.model() {
            words.push(served.map_or_else(|| config.model().clone(), |m| m.name.clone()));
        }
        let chosen = config.values().map(|values| values.reasoning);
        let chosen = chosen.unwrap_or_default();
        let effort = options::effort(served, &chosen);
        if !effort.is_empty() {
            words.push(options::effort_name(effort));
        }
        let name = label(words.join(" · "), if open { 0xe0d9ff } else { TEXT })
            .text_size(px(13.))
            .line_height(px(18.))
            .h(px(18.))
            .max_w((column - px(95.)).clamp(px(48.), px(320.)))
            .truncate();
        if !chat.can_edit_settings() {
            return row()
                .gap_1()
                .child(icon(IconName::Bot, 15.).text_color(rgb(MUTED)))
                .child(name)
                .into_any_element();
        }
        div()
            .debug_selector(|| format!("agent-selector-{id}"))
            .rounded(px(8.))
            .when(open, |el| el.bg(rgb(0x2e2d33)))
            .child(
                Button::new("agent")
                    .small()
                    .ghost()
                    .tooltip("Agent and settings")
                    .child(name)
                    .child(icon(
                        if open {
                            IconName::ChevronUp
                        } else {
                            IconName::ChevronDown
                        },
                        14.,
                    ))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.focus_tab(id, cx);
                        this.open_panel(false, window, cx)
                    })),
            )
            .into_any_element()
    }

    fn approval(
        &self,
        index: usize,
        pending: &worker::PendingApproval,
        cx: &mut Context<Self>,
    ) -> Div {
        let request = pending.id;
        let question = if pending.owner == self.chats[index].id {
            "Allow this action?"
        } else {
            "Allow this delegate's action?"
        };
        let mut choices = row().gap_2().child(label(question, TEXT));
        for (name, allow) in [("Deny", false), ("Allow once", true)] {
            choices = choices.child(Button::new(name).small().label(name).on_click(cx.listener(
                move |this, _, _, cx| {
                    if let Some(chat) = this.chats.get_mut(index)
                        && !chat.stopping
                        && let Some(pending) =
                            chat.approvals.pop_front_if(|pending| pending.id == request)
                    {
                        let _ = pending.answer.send(allow);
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
                    .child(pending.preview.clone()),
            )
            .child(choices)
    }
}

fn notice(id: &'static str, text: &str, color: u32) -> Stateful<Div> {
    div()
        .id(id)
        .debug_selector(|| id.into())
        .max_h(px(90.))
        .overflow_y_scroll()
        .text_size(px(13.))
        .text_color(rgb(color))
        .child(text.to_owned())
}
