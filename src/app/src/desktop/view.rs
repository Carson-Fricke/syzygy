use super::{Desktop, NewChat, SendPrompt};
use gpui::{prelude::*, *};
use gpui_component::{
    ActiveTheme, Disableable, Icon, IconName, Sizable,
    button::{Button, ButtonVariants},
    input::Input,
    scroll::Scrollbar,
    text::TextView,
};

pub(super) const SURFACE: u32 = 0x181818;
pub(super) const TEXT: u32 = 0xf1f1f1;
pub(super) const MUTED: u32 = 0xa5a5a5;
pub(super) const LINE: u32 = 0x363636;
pub(super) const PANEL: u32 = 0x242424;
pub(super) const HOVER: u32 = 0x2d2d2d;
const SIDEBAR: u32 = 0x1a1c1d;
const COLUMN: f32 = 780.;

fn icon(name: IconName, size: f32) -> Icon {
    Icon::new(name).size(px(size))
}

fn row() -> Div {
    div().flex().items_center()
}

fn stack() -> Div {
    div().flex().flex_col()
}

fn label(text: impl Into<SharedString>, color: u32) -> Div {
    div()
        .text_size(px(12.))
        .font_weight(FontWeight::MEDIUM)
        .text_color(rgb(color))
        .child(text.into())
}

fn mark() -> Div {
    let diameter = 9.;
    let mut mark = div()
        .relative()
        .flex_none()
        .h(px(diameter))
        .w(px(diameter * 2.26));
    for (i, solid) in [false, false, true].into_iter().enumerate() {
        mark = mark.child(
            div()
                .absolute()
                .left(px(diameter * 0.63 * i as f32))
                .size(px(diameter))
                .rounded_full()
                .border_1()
                .border_color(rgb(TEXT))
                .bg(rgb(if solid { TEXT } else { SIDEBAR })),
        );
    }
    mark
}

impl Desktop {
    pub(super) fn jump_to(&mut self, index: usize, cx: &mut Context<Self>) {
        self.jumped_to = Some(index);
        self.scroll.scroll_to_top_of_item(index);
        cx.notify();
    }

    fn sidebar(&self, compact: bool, cx: &mut Context<Self>) -> Div {
        let mut list = stack()
            .id("chat-list")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .gap_1();
        for (i, chat) in self.chats.iter().enumerate().filter(|(_, c)| c.saved) {
            let active = self.active == i;
            list = list.child(
                row()
                    .id(("chat", i))
                    .w_full()
                    .flex_none()
                    .gap_2()
                    .px_3()
                    .py_2()
                    .rounded_md()
                    .text_color(rgb(if active { TEXT } else { MUTED }))
                    .when(active, |el| el.bg(rgb(HOVER)))
                    .cursor_pointer()
                    .hover(|el| el.bg(rgb(HOVER)))
                    .on_click(cx.listener(move |this, _, window, cx| this.select(i, window, cx)))
                    .child(icon(
                        if chat.approval.is_some() {
                            IconName::Bell
                        } else if chat.busy {
                            IconName::LoaderCircle
                        } else {
                            IconName::BookOpen
                        },
                        15.,
                    ))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(px(13.))
                            .child(chat.title.clone()),
                    ),
            );
        }
        if self.chats.iter().all(|c| !c.saved) {
            list = list.child(
                div()
                    .px_3()
                    .py_1()
                    .line_height(px(20.))
                    .text_size(px(13.))
                    .text_color(rgb(MUTED))
                    .child("Your chats will appear here."),
            );
        }
        stack()
            .w(px(if compact { 168. } else { 225. }))
            .h_full()
            .flex_none()
            .bg(rgb(SIDEBAR))
            .border_r_1()
            .border_color(rgb(0x262626))
            .text_color(rgb(TEXT))
            .px_3()
            .pt_4()
            .pb_4()
            .child(
                row().gap_3().px_3().mb_4().child(mark()).child(
                    div()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_size(px(15.))
                        .child("Syzygy"),
                ),
            )
            .child(
                row()
                    .id("new-chat")
                    .gap_2()
                    .mx_1()
                    .py_2()
                    .px_3()
                    .bg(rgb(PANEL))
                    .rounded_md()
                    .cursor_pointer()
                    .hover(|el| el.bg(rgb(HOVER)))
                    .on_click(
                        cx.listener(|this, _, window, cx| this.new_chat(&NewChat, window, cx)),
                    )
                    .child(icon(IconName::Plus, 16.))
                    .child(div().flex_1().text_size(px(14.)).child("New chat"))
                    .when(!compact, |el| {
                        el.child(label(
                            if cfg!(target_os = "macos") {
                                "⌘ N"
                            } else {
                                "Ctrl N"
                            },
                            MUTED,
                        ))
                    }),
            )
            .child(
                div()
                    .mt_8()
                    .mb_2()
                    .px_3()
                    .child(label("Conversations", MUTED)),
            )
            .child(list)
            .child(
                row()
                    .gap_3()
                    .border_t_1()
                    .border_color(rgb(HOVER))
                    .pt_4()
                    .px_2()
                    .child(icon(IconName::FolderClosed, 19.))
                    .child(
                        stack().min_w_0().child(label("Workspace", MUTED)).child(
                            div()
                                .text_size(px(14.))
                                .truncate()
                                .child(self.workspace.clone()),
                        ),
                    ),
            )
    }

    fn header(&self) -> Div {
        let chat = &self.chats[self.active];
        row()
            .h(px(46.))
            .flex_none()
            .px_5()
            .gap_3()
            .border_b_1()
            .border_color(rgb(LINE))
            .child(icon(IconName::BookOpen, 16.).text_color(rgb(MUTED)))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_size(px(14.))
                    .font_weight(FontWeight::MEDIUM)
                    .child(chat.title.clone()),
            )
    }

    fn welcome(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let mut suggestions = row().gap_2().flex_wrap();
        for (i, (name, symbol, prompt)) in [
            (
                "Explore workspace",
                IconName::Map,
                "Walk me through this workspace and its main entry points.",
            ),
            (
                "Review changes",
                IconName::Replace,
                "Review my local changes and point out any issues.",
            ),
        ]
        .into_iter()
        .enumerate()
        {
            suggestions = suggestions.child(
                row()
                    .id(("starter", i))
                    .gap_2()
                    .px_3()
                    .py_2()
                    .rounded_md()
                    .border_1()
                    .border_color(rgb(LINE))
                    .bg(rgb(PANEL))
                    .text_size(px(13.))
                    .cursor_pointer()
                    .hover(|el| el.border_color(rgb(MUTED)))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.set_input(prompt.into(), window, cx);
                        this.input.update(cx, |state, cx| state.focus(window, cx));
                    }))
                    .child(icon(symbol, 14.).text_color(rgb(MUTED)))
                    .child(name),
            );
        }
        stack()
            .id("welcome")
            .flex_1()
            .overflow_y_scroll()
            .min_h_0()
            .items_center()
            .justify_center()
            .p_5()
            .child(
                stack()
                    .w_full()
                    .max_w(px(COLUMN))
                    .gap_3()
                    .child(
                        div()
                            .mt_2()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_size(px(23.))
                            .line_height(px(30.))
                            .child("What are we working on?"),
                    )
                    .child(
                        div()
                            .text_color(rgb(MUTED))
                            .text_size(px(15.))
                            .child(format!("Start a conversation in {}.", self.workspace)),
                    )
                    .child(div().mt_3().child(suggestions)),
            )
    }

    fn turn(&self, i: usize, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let turn = &self.chats[self.active].transcript.turns[i];
        let complete = turn.summary.is_some();
        let heading = row()
            .gap_2()
            .child(div().size(px(7.)).rounded_full().bg(rgb(if complete {
                0x696969
            } else {
                TEXT
            })))
            .child(label(
                format!("Turn {:02}", i + 1),
                if self.jumped_to == Some(i) {
                    TEXT
                } else {
                    MUTED
                },
            ))
            .child(div().flex_1().h(px(1.)).bg(rgb(LINE)))
            .when(complete, |el| {
                el.child(
                    Button::new(("disclose", i))
                        .xsmall()
                        .ghost()
                        .label(if turn.expanded {
                            "Hide work"
                        } else {
                            "Show work"
                        })
                        .icon(if turn.expanded {
                            IconName::ChevronDown
                        } else {
                            IconName::ChevronRight
                        })
                        .on_click(cx.listener(move |this, _, _, cx| {
                            let turn = &mut this.chats[this.active].transcript.turns[i];
                            turn.expanded = !turn.expanded;
                            cx.notify();
                        })),
                )
            });
        let mut body = stack().w_full().max_w(px(COLUMN)).gap_3().child(heading);
        if turn.expanded {
            let mut work = stack()
                .gap_3()
                .px_4()
                .py_3()
                .bg(rgb(PANEL))
                .rounded_md()
                .child(
                    stack()
                        .gap_1()
                        .child(label("You", MUTED))
                        .child(turn.prompt.clone()),
                );
            for entry in &turn.work {
                work = work.child(
                    stack()
                        .gap_1()
                        .border_t_1()
                        .border_color(rgb(LINE))
                        .pt_2()
                        .child(label(entry.label.clone(), MUTED))
                        .when(!entry.text.is_empty(), |el| {
                            el.child(
                                div()
                                    .when(entry.technical, |el| {
                                        el.font_family(cx.theme().mono_font_family.clone())
                                            .text_size(px(13.))
                                    })
                                    .child(entry.text.clone()),
                            )
                        }),
                );
            }
            body = body.child(work);
        }
        if let Some(text) = &turn.summary {
            if text.is_empty() {
                body = body.child(label("Completed without a text response.", MUTED));
            } else {
                let id = SharedString::from(format!(
                    "summary-{}-{}",
                    self.chats[self.active].id, turn.id
                ));
                body =
                    body.child(TextView::markdown(id, text.clone(), window, cx).selectable(true));
            }
        } else if !turn.partial.is_empty() {
            body = body.child(turn.partial.clone());
        }
        stack()
            .w_full()
            .flex_none()
            .items_center()
            .px_5()
            .py_4()
            .child(body)
    }

    fn transcript(&self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let turns = &self.chats[self.active].transcript.turns;
        let mut list = stack()
            .id("transcript")
            .size_full()
            .overflow_y_scroll()
            .pl(px(52.))
            .on_scroll_wheel(cx.listener(|this, _, _, cx| {
                this.jumped_to = None;
                cx.notify();
            }))
            .track_scroll(&self.scroll);
        for i in 0..turns.len() {
            list = list.child(self.turn(i, window, cx));
        }
        div()
            .relative()
            .min_h_0()
            .flex_1()
            .child(list)
            .child(Scrollbar::vertical(&self.scroll))
            .child(self.selector.clone())
    }

    fn composer(&self, cx: &mut Context<Self>) -> Div {
        let chat = &self.chats[self.active];
        let pending = chat.pending();
        let can_send = !chat.busy && (pending || !self.input.read(cx).value().trim().is_empty());
        let mut panel = stack().w_full().max_w(px(COLUMN)).gap_2();
        if let Some(error) = &chat.error {
            panel = panel.child(
                div()
                    .id("chat-error")
                    .max_h(px(90.))
                    .overflow_y_scroll()
                    .text_size(px(13.))
                    .text_color(rgb(0xf0aaa2))
                    .child(error.clone()),
            );
        }
        if let Some((preview, _)) = &chat.approval {
            let mut choices = row().gap_2().child(label("Allow this action?", TEXT));
            for (name, allow) in [("Deny", false), ("Allow once", true)] {
                choices = choices.child(Button::new(name).small().label(name).on_click(
                    cx.listener(move |this, _, _, cx| {
                        if let Some((_, answer)) = this.chats[this.active].approval.take() {
                            let _ = answer.send(allow);
                        }
                        cx.notify();
                    }),
                ));
            }
            panel = panel.child(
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
                            .child(preview.clone()),
                    )
                    .child(choices),
            );
        }
        let state_label = if chat.approval.is_some() {
            "Waiting for approval"
        } else if chat.busy {
            "Working…"
        } else if pending {
            "Unfinished turn"
        } else if cfg!(target_os = "macos") {
            "⌘ Enter to send"
        } else {
            "Ctrl + Enter to send"
        };
        let submit = Button::new("send")
            .small()
            .primary()
            .label(if pending && !chat.busy {
                "Resume"
            } else {
                "Send"
            })
            .icon(IconName::ArrowUp)
            .disabled(!can_send)
            .on_click(cx.listener(|this, _, window, cx| this.send(&SendPrompt, window, cx)));
        let box_ = stack()
            .w_full()
            .gap_2()
            .bg(rgb(PANEL))
            .border_1()
            .border_color(rgb(LINE))
            .rounded_lg()
            .p_3()
            .child(
                Input::new(&self.input)
                    .appearance(false)
                    .disabled(chat.busy || pending),
            )
            .child(
                row()
                    .gap_2()
                    .child(icon(IconName::Bot, 15.).text_color(rgb(MUTED)))
                    .child(
                        div()
                            .flex_1()
                            .truncate()
                            .text_size(px(12.))
                            .text_color(rgb(MUTED))
                            .child(chat.profile.clone()),
                    )
                    .child(label(state_label, MUTED))
                    .child(submit),
            );
        stack()
            .w_full()
            .flex_none()
            .items_center()
            .px_5()
            .pt_2()
            .pb_5()
            .when(!chat.transcript.turns.is_empty(), |el| el.pl(px(72.)))
            .child(panel.child(box_))
    }
}

impl Render for Desktop {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let compact = window.viewport_size().width < px(840.);
        let pane = if self.chats[self.active].transcript.turns.is_empty() {
            self.welcome(cx).into_any_element()
        } else {
            self.transcript(window, cx).into_any_element()
        };
        row()
            .key_context("Syzygy")
            .on_action(cx.listener(Self::send))
            .on_action(cx.listener(Self::new_chat))
            .size_full()
            .bg(rgb(SURFACE))
            .text_color(rgb(TEXT))
            .font_family(cx.theme().font_family.clone())
            .text_size(px(14.))
            .line_height(px(21.))
            .child(self.sidebar(compact, cx))
            .child(
                stack()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .child(self.header())
                    .child(pane)
                    .child(self.composer(cx)),
            )
    }
}
