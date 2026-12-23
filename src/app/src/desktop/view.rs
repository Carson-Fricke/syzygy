use super::Desktop;
use gpui::{prelude::*, *};
use gpui_component::{
    ActiveTheme, Disableable, Icon, IconName, Root, Sizable, TitleBar,
    button::{Button, ButtonVariants},
    scroll::Scrollbar,
    text::TextView,
};
use std::sync::{Arc, LazyLock};

static LOGO: LazyLock<Arc<Image>> = LazyLock::new(|| {
    Arc::new(Image::from_bytes(
        ImageFormat::Png,
        include_bytes!("../../assets/syzygy.png").to_vec(),
    ))
});

pub(super) const SURFACE: u32 = 0x181818;
pub(super) const TEXT: u32 = 0xf1f1f1;
pub(super) const MUTED: u32 = 0xa5a5a5;
pub(super) const LINE: u32 = 0x363636;
pub(super) const PANEL: u32 = 0x242424;
pub(super) const HOVER: u32 = 0x2d2d2d;
pub(super) const SIDEBAR: u32 = 0x1c1d1e;
const MAX_COLUMN: Pixels = px(780.);
pub(super) const GUTTER: Pixels = px(44.);

fn column_width(pane: Pixels) -> Pixels {
    (pane - GUTTER * 2.).clamp(px(0.), MAX_COLUMN)
}

struct MarkdownBlock {
    text: SharedString,
    gap: Pixels,
}

// Non-scrolling TextView treats every root block as the last one, skipping
// paragraph spacing. Use GFM boundaries so lists, tables and fences stay intact.
fn markdown_blocks(text: &str) -> Vec<MarkdownBlock> {
    use markdown::{ParseOptions, mdast::Node};

    let whole = || {
        vec![MarkdownBlock {
            text: text.to_owned().into(),
            gap: px(0.),
        }]
    };
    let Ok(Node::Root(root)) = markdown::to_mdast(text, &ParseOptions::gfm()) else {
        return whole();
    };
    let mut blocks = Vec::new();
    let mut previous: Option<&Node> = None;
    for node in &root.children {
        // Reference links need their definitions in the same Markdown document.
        if matches!(node, Node::Definition(_) | Node::FootnoteDefinition(_)) {
            return whole();
        }
        let Some(pos) = node.position() else {
            return whole();
        };
        let gap = match previous {
            None | Some(Node::Table(_)) => 0.,
            Some(Node::Heading(_)) => 4.,
            _ if matches!(node, Node::Heading(_)) => 18.,
            _ => 11.,
        };
        let start = text[..pos.start.offset].rfind('\n').map_or(0, |i| i + 1);
        blocks.push(MarkdownBlock {
            text: text[start..pos.end.offset].to_owned().into(),
            gap: px(gap),
        });
        previous = Some(node);
    }
    blocks
}

pub(super) fn icon(name: IconName, size: f32) -> Icon {
    Icon::new(name).size(px(size))
}

pub(super) fn row() -> Div {
    div().flex().items_center()
}

pub(super) fn stack() -> Div {
    div().flex().flex_col()
}

pub(super) fn label(text: impl Into<SharedString>, color: u32) -> Div {
    div()
        .text_size(px(12.))
        .font_weight(FontWeight::MEDIUM)
        .text_color(rgb(color))
        .child(text.into())
}

impl Desktop {
    pub(super) fn jump_to(&mut self, index: usize, cx: &mut Context<Self>) {
        self.jumped_to = Some(index);
        self.scroll.scroll_to_top_of_item(index);
        cx.notify();
    }

    fn header(&self, cx: &mut Context<Self>) -> TitleBar {
        let chat = &self.chats[self.active];
        let nav = row()
            .occlude()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(
                Button::new("back")
                    .small()
                    .ghost()
                    .icon(IconName::ArrowLeft)
                    .tooltip("Back")
                    .disabled(self.history.back.is_empty())
                    .on_click(cx.listener(|this, _, window, cx| this.navigate(false, window, cx))),
            )
            .child(
                Button::new("forward")
                    .small()
                    .ghost()
                    .icon(IconName::ArrowRight)
                    .tooltip("Forward")
                    .disabled(self.history.forward.is_empty())
                    .on_click(cx.listener(|this, _, window, cx| this.navigate(true, window, cx))),
            );
        TitleBar::new()
            .bg(rgb(SIDEBAR))
            .border_color(rgb(0x2b2b2b))
            .h(px(40.))
            .child(
                row()
                    .flex_1()
                    .min_w_0()
                    .gap_3()
                    .font_family(".SystemUIFont")
                    .child(img(Arc::clone(&LOGO)).size(px(23.)).flex_none())
                    .child(
                        div()
                            .text_size(px(14.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("Syzygy"),
                    )
                    .child(div().w(px(1.)).h(px(16.)).bg(rgb(LINE)))
                    .child(nav)
                    .child(
                        label(self.workspaces[chat.workspace].name(), MUTED)
                            .text_size(px(13.))
                            .max_w(px(120.))
                            .truncate(),
                    )
                    .child(label("/", MUTED))
                    .when(chat.agent, |el| {
                        el.child(icon(IconName::Bot, 15.).text_color(rgb(MUTED)))
                    })
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .truncate()
                            .text_size(px(13.))
                            .font_weight(FontWeight::MEDIUM)
                            .child(chat.title.clone()),
                    )
                    .when_some(chat.parent, |el, parent| {
                        el.child(
                            Button::new("go-source")
                                .xsmall()
                                .ghost()
                                .label(if chat.agent { "Owner" } else { "Source" })
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.select(parent, window, cx)
                                })),
                        )
                    })
                    .when(!chat.agent && chat.options.is_none() && !chat.busy, |el| {
                        if let Some(ids) = &chat.confirm_delete {
                            let count = self
                                .chats
                                .iter()
                                .filter(|c| {
                                    c.fork_at.is_some() && c.id != chat.id && ids.contains(&c.id)
                                })
                                .count();
                            el.child(
                                Button::new("confirm-delete")
                                    .small()
                                    .danger()
                                    .label(format!("Delete chat + {count} forks"))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.delete_chat(window, cx)
                                    })),
                            )
                            .child(
                                Button::new("keep")
                                    .small()
                                    .ghost()
                                    .label("Cancel")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.chats[this.active].confirm_delete = None;
                                        cx.notify();
                                    })),
                            )
                        } else {
                            el.child(
                                Button::new("archive")
                                    .xsmall()
                                    .ghost()
                                    .label(if chat.archived { "Restore" } else { "Archive" })
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.archive_chat(window, cx)
                                    })),
                            )
                            .child(
                                Button::new("delete")
                                    .xsmall()
                                    .ghost()
                                    .label("Delete…")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.delete_chat(window, cx)
                                    })),
                            )
                        }
                    }),
            )
    }

    fn welcome(&self, column: Pixels, cx: &mut Context<Self>) -> impl IntoElement {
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
            .py_5()
            .child(
                stack()
                    .w(column)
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
                            .child(format!(
                                "Start a conversation in {}.",
                                self.workspaces[self.chats[self.active].workspace].name()
                            )),
                    )
                    .child(div().mt_3().child(suggestions)),
            )
    }

    fn turn(&self, i: usize, column: Pixels, window: &mut Window, cx: &mut Context<Self>) -> Div {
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
            .when(turn.summary.as_ref().is_some_and(|s| !s.is_empty()), |el| {
                el.child(
                    Button::new(("copy-reply", i))
                        .xsmall()
                        .ghost()
                        .icon(IconName::Copy)
                        .tooltip("Copy reply as Markdown")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if let Some(text) = &this.chats[this.active].transcript.turns[i].summary
                            {
                                cx.write_to_clipboard(ClipboardItem::new_string(text.clone()));
                            }
                        })),
                )
            })
            .when(i < self.chats[self.active].transcript.inherited, |el| {
                el.child(label("Inherited", MUTED))
            })
            .when_some(
                turn.through
                    .filter(|_| i >= self.chats[self.active].transcript.inherited),
                |el, position| {
                    el.child(
                        Button::new(("fork", i))
                            .xsmall()
                            .ghost()
                            .label("Fork")
                            .tooltip("Use the current workspace. Running subagents stay with the original chat.")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.fork_turn(position, window, cx)
                            })),
                    )
                },
            )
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
        let mut body = stack().w(column).min_w_0().gap_3().child(heading);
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
                        .child(label(
                            if self.chats[self.active].agent {
                                "Assignment"
                            } else {
                                "You"
                            },
                            MUTED,
                        ))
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
            if let Some(ending) = turn.ending {
                body = body.child(label(ending, MUTED));
            }
            if text.is_empty() {
                if turn.ending.is_none() {
                    body = body.child(label("Completed without a text response.", MUTED));
                }
            } else {
                let id = format!("summary-{}-{}", self.chats[self.active].id, turn.id);
                let blocks = window.use_keyed_state(SharedString::from(id.clone()), cx, |_, _| {
                    Arc::new(markdown_blocks(text))
                });
                let blocks = blocks.read(cx).clone();
                let mut reply = stack().w_full().min_w_0().line_height(relative(1.65));
                for (index, block) in blocks.iter().enumerate() {
                    let key = SharedString::from(format!("{id}-{index}"));
                    reply = reply.child(
                        TextView::markdown(key, block.text.clone(), window, cx)
                            .w_full()
                            .min_w_0()
                            .mt(block.gap)
                            .selectable(true),
                    );
                }
                body = body.child(reply);
            }
        } else {
            if !turn.thinking.is_empty() {
                body = body.child(
                    div()
                        .text_size(px(13.))
                        .text_color(rgb(MUTED))
                        .child(turn.thinking.clone()),
                );
            }
            if !turn.partial.is_empty() {
                body = body.child(
                    div()
                        .line_height(relative(1.65))
                        .child(turn.partial.clone()),
                );
            }
        }
        if !turn.notes.is_empty() {
            let notes = turn.notes.iter().map(|note| {
                row()
                    .gap_2()
                    .child(icon(IconName::Settings2, 13.).text_color(rgb(MUTED)))
                    .child(label(note.clone(), MUTED))
            });
            body = body.child(stack().gap_1().children(notes));
        }
        stack()
            .w_full()
            .flex_none()
            .items_center()
            .py_4()
            .child(body)
    }

    fn transcript(&self, column: Pixels, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let turns = &self.chats[self.active].transcript.turns;
        let mut list = stack()
            .id("transcript")
            .size_full()
            .overflow_y_scroll()
            .on_scroll_wheel(cx.listener(|this, _, _, cx| {
                this.jumped_to = None;
                cx.notify();
            }))
            .track_scroll(&self.scroll);
        for i in 0..turns.len() {
            list = list.child(self.turn(i, column, window, cx));
        }
        div()
            .relative()
            .overflow_hidden()
            .min_h_0()
            .flex_1()
            .child(list)
            .child(Scrollbar::vertical(&self.scroll))
            .child(self.selector.clone())
    }
}

impl Render for Desktop {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let viewport = window.viewport_size().width;
        let sidebar_width = super::sidebar::width(self.sidebar_width, viewport);
        // Give Markdown and the composer the same definite width on every drag frame.
        let column = column_width(viewport - sidebar_width);
        let chat = &self.chats[self.active];
        let editor = self.editor.as_ref().filter(|_| self.editing);
        let pane = if let Some(editor) = editor {
            self.editor_pane(editor, column, cx).into_any_element()
        } else if chat.transcript.turns.is_empty() && chat.agent {
            stack()
                .flex_1()
                .items_center()
                .justify_center()
                .child(label("No subagent messages yet.", MUTED))
                .into_any_element()
        } else if chat.transcript.turns.is_empty() {
            self.welcome(column, cx).into_any_element()
        } else {
            self.transcript(column, window, cx).into_any_element()
        };
        // Over the agent button, which ends where the column does.
        let edge = (viewport - sidebar_width - column) / 2.;
        let panel = self.panel.as_ref();
        let panel = panel.map(|panel| self.panel_layer(panel, edge, cx));
        let dialogs = Root::render_dialog_layer(window, cx);
        stack()
            .key_context("Syzygy")
            .on_action(cx.listener(Self::send))
            .on_action(cx.listener(Self::new_chat))
            .on_action(cx.listener(Self::dismiss))
            .relative()
            .size_full()
            .bg(rgb(SURFACE))
            .text_color(rgb(TEXT))
            .font_family(cx.theme().font_family.clone())
            .text_size(px(14.))
            .line_height(px(21.))
            .child(self.header(cx))
            .child(
                row()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .relative()
                    .child(self.sidebar(sidebar_width, cx))
                    .child(
                        stack()
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .child(pane)
                            .when(editor.is_none(), |el| el.child(self.composer(column, cx))),
                    )
                    .child(self.divider(sidebar_width, cx)),
            )
            .children(panel)
            .children(dialogs)
    }
}

#[cfg(test)]
#[path = "../../tests/unit/view.rs"]
mod tests;
