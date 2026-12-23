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

fn glyph(path: &str, color: &str) -> Arc<Image> {
    let svg = format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" width="24" height="24" fill="none" stroke="{color}" stroke-width="1.7" stroke-linejoin="round" stroke-linecap="round"><path d="{path}"/></svg>"#
    );
    Arc::new(Image::from_bytes(ImageFormat::Svg, svg.into_bytes()))
}

static BUBBLE: LazyLock<[Arc<Image>; 2]> = LazyLock::new(|| {
    ["#aaaab5", "#b6a8ff"].map(|color| {
        glyph(
            "M6 4h12a3 3 0 0 1 3 3v8a3 3 0 0 1-3 3H9l-5 3v-4a3 3 0 0 1-1-2V7a3 3 0 0 1 3-3Z",
            color,
        )
    })
});
static FLOW: LazyLock<[Arc<Image>; 2]> = LazyLock::new(|| {
    ["#aaaab5", "#b6a8ff"].map(|color| {
        glyph(
            "M3 3h7v6H3zM14 15h7v6h-7zM6.5 9v6q0 3 3 3H14M10 6h4q3 0 3 3v2",
            color,
        )
    })
});
impl super::Chat {
    pub(super) fn symbol(&self, active: bool, phase: bool) -> AnyElement {
        let tone = if active { 0xb6a8ff } else { MUTED };
        let (symbol, color) = if !self.approvals.is_empty() {
            (IconName::Bell, 0xe9bc79)
        } else if self.busy {
            (IconName::LoaderCircle, 0x80d1ae)
        } else if phase || self.agent {
            (IconName::Bot, tone)
        } else if self.fork_at.is_some() {
            (IconName::Redo2, tone)
        } else {
            let glyphs = if self.workflow.is_some() {
                &FLOW
            } else {
                &BUBBLE
            };
            return img(Arc::clone(&glyphs[usize::from(active)]))
                .size(px(16.))
                .flex_none()
                .into_any_element();
        };
        icon(symbol, 15.)
            .text_color(rgb(color))
            .flex_none()
            .into_any_element()
    }
}

pub(super) const SURFACE: u32 = 0x181818;
pub(super) const TEXT: u32 = 0xf1f1f1;
pub(super) const MUTED: u32 = 0xa5a5a5;
pub(super) const LINE: u32 = 0x363636;
pub(super) const PANEL: u32 = 0x242424;
pub(super) const HOVER: u32 = 0x2d2d2d;
pub(super) const SIDEBAR: u32 = 0x1c1d1e;
pub(super) const STATUS_HEIGHT: Pixels = px(26.);
pub(super) const HEADER_HEIGHT: Pixels = px(40.);
const MAX_COLUMN: Pixels = px(780.);
pub(super) const GUTTER: Pixels = px(44.);

pub(super) fn column_width(pane: Pixels) -> Pixels {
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
    pub(super) fn jump_to(&mut self, id: usize, index: usize, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.get_mut(&id) else {
            return;
        };
        tab.jumped_to = Some(index);
        tab.scroll.scroll_to_top_of_item(index);
        cx.notify();
    }

    fn status_bar(&self) -> Div {
        let chat = &self.chats[self.active];
        let count = self.layout.visible().len();
        let message = if !chat.approvals.is_empty() {
            "Approval needed"
        } else if chat.busy {
            "Running"
        } else {
            &chat.status
        };
        row()
            .w_full()
            .h(STATUS_HEIGHT)
            .flex_none()
            .gap_2()
            .px_3()
            .bg(rgb(SIDEBAR))
            .border_t_1()
            .border_color(rgb(LINE))
            .font_family(".SystemUIFont")
            .child(icon(IconName::FolderOpen, 13.).text_color(rgb(MUTED)))
            .child(
                label(self.workspaces[chat.workspace].name(), MUTED)
                    .max_w(px(160.))
                    .truncate(),
            )
            .child(label("/", MUTED))
            .child(
                label(chat.title.clone(), 0xc9cad0)
                    .max_w(px(400.))
                    .truncate(),
            )
            .when(!message.is_empty(), |el| {
                el.child(label(message.to_owned(), 0x80d1ae))
            })
            .child(div().flex_1())
            .child(label(
                format!("{count} visible pane{}", if count == 1 { "" } else { "s" }),
                MUTED,
            ))
    }
    fn header(&self, cx: &mut Context<Self>) -> TitleBar {
        let chat = &self.chats[self.active];
        let nav = row()
            .occlude()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(self.sidebar_toggle(cx))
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
            .h(HEADER_HEIGHT)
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
                        row().flex_1().min_w_0().justify_center().child(
                            row()
                                .id("quick-open")
                                .h(px(28.))
                                .w_full()
                                .max_w(px(450.))
                                .min_w_0()
                                .gap_2()
                                .px_2()
                                .rounded_md()
                                .bg(rgb(0x232427))
                                .border_1()
                                .border_color(rgb(LINE))
                                .cursor_pointer()
                                .occlude()
                                .overflow_hidden()
                                .hover(|e| e.border_color(rgb(0x56565d)))
                                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                                .on_click(cx.listener(|this, _, w, cx| {
                                    this.quick_open(&super::QuickOpen, w, cx)
                                }))
                                .child(
                                    icon(IconName::Search, 15.)
                                        .text_color(rgb(MUTED))
                                        .flex_none(),
                                )
                                .child(label("Search chats and runs", 0xb9bac3).flex_1().truncate())
                                .child(
                                    label(
                                        if cfg!(target_os = "macos") {
                                            "⌘ K"
                                        } else {
                                            "Ctrl K"
                                        },
                                        MUTED,
                                    )
                                    .text_size(px(11.))
                                    .px_1()
                                    .rounded_sm()
                                    .bg(rgb(0x303135)),
                                ),
                        ),
                    )
                    .child(self.header_tools(cx))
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
                    .when(
                        !chat.agent
                            && chat.options.is_none()
                            && !chat.busy
                            && chat.workflow.is_none(),
                        |el| {
                            if let Some(ids) = &chat.confirm_delete {
                                let count = self
                                    .chats
                                    .iter()
                                    .filter(|c| {
                                        c.fork_at.is_some()
                                            && c.id != chat.id
                                            && ids.contains(&c.id)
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
                        },
                    ),
            )
    }

    pub(super) fn welcome(
        &self,
        id: usize,
        column: Pixels,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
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
                        this.focus_tab(id, cx);
                        this.set_input(prompt.into(), window, cx);
                        this.focus_input(window, cx);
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
                                self.workspaces[self.chats[self.tabs[&id].page.index].workspace]
                                    .name()
                            )),
                    )
                    .child(div().mt_3().child(suggestions)),
            )
    }

    pub(super) fn turn(
        &self,
        id: usize,
        index: usize,
        i: usize,
        column: Pixels,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let tab = &self.tabs[&id];
        let turn = &self.chats[index].transcript.turns[i];
        let expanded = turn.expanded || tab.disclosed.contains(&i);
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
                if tab.jumped_to == Some(i) {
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
                            if let Some(text) = &this.chats[index].transcript.turns[i].summary
                            {
                                cx.write_to_clipboard(ClipboardItem::new_string(text.clone()));
                            }
                        })),
                )
            })
            .when(i < self.chats[index].transcript.inherited, |el| {
                el.child(label("Inherited", MUTED))
            })
            .when_some(
                turn.through
                    .filter(|_| tab.page.index==index && i >= self.chats[index].transcript.inherited),
                |el, position| {
                    el.child(
                        Button::new(("fork", i))
                            .xsmall()
                            .ghost()
                            .label("Fork")
                            .tooltip("Use the current workspace. Running subagents stay with the original chat.")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.focus_tab(id,cx);this.fork_turn(position, window, cx)
                            })),
                    )
                },
            )
            .when(complete, |el| {
                el.child(
                    Button::new(("disclose", i))
                        .xsmall()
                        .ghost()
                        .label(if expanded {
                            "Hide work"
                        } else {
                            "Show work"
                        })
                        .icon(if expanded {
                            IconName::ChevronDown
                        } else {
                            IconName::ChevronRight
                        })
                        .on_click(cx.listener(move |this, _, _, cx| {
                            let set=&mut this.tabs.get_mut(&id).unwrap().disclosed;
                            if !set.remove(&i){set.insert(i);}
                            cx.notify();
                        })),
                )
            });
        let mut body = stack().w(column).min_w_0().gap_3().child(heading);
        if expanded {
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
                            if self.chats[index].agent {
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
                let id = format!("summary-{id}-{}-{}", self.chats[index].id, turn.id);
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
        body = body.children(self.inline_runs(index, i, cx));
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

    pub(super) fn transcript(
        &self,
        id: usize,
        column: Pixels,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let tab = &self.tabs[&id];
        let turns = &self.chats[tab.page.index].transcript.turns;
        let mut list = stack()
            .id("transcript")
            .size_full()
            .overflow_y_scroll()
            .on_scroll_wheel(cx.listener(move |this, _, _, cx| {
                this.tabs.get_mut(&id).unwrap().jumped_to = None;
                cx.notify();
            }))
            .track_scroll(&tab.scroll);
        if turns.is_empty() {
            list = list.children(self.inline_runs(tab.page.index, 0, cx));
        }
        for i in 0..turns.len() {
            list = list.child(self.turn(id, tab.page.index, i, column, window, cx));
        }
        div()
            .relative()
            .overflow_hidden()
            .min_h_0()
            .flex_1()
            .child(list)
            .child(Scrollbar::vertical(&tab.scroll))
            .child(tab.selector.clone())
    }
}

impl Render for Desktop {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let viewport = window.viewport_size().width;
        let sidebar_width = super::sidebar::width(self.sidebar_width, viewport);
        // Give Markdown and the composer the same definite width on every drag frame.
        let column = column_width(viewport - sidebar_width);
        let editor = self.editor.as_ref().filter(|_| self.editing);
        let pane = if let Some(editor) = editor {
            self.editor_pane(editor, column, cx).into_any_element()
        } else {
            self.workspace_view(viewport - sidebar_width, window, cx)
                .into_any_element()
        };
        let panel = self
            .panel
            .as_ref()
            .map(|panel| self.panel_layer(panel, window.viewport_size(), cx));
        let search = self.searching.then(|| self.search_layer(cx));
        let dialogs = Root::render_dialog_layer(window, cx);
        stack()
            .key_context("Syzygy")
            .on_action(cx.listener(Self::quick_open))
            .on_action(cx.listener(Self::split_right))
            .on_action(cx.listener(Self::split_down))
            .on_action(cx.listener(Self::close_current))
            .on_action(cx.listener(Self::group_one))
            .on_action(cx.listener(Self::group_two))
            .on_action(cx.listener(Self::group_three))
            .on_action(cx.listener(Self::next_tab))
            .on_action(cx.listener(Self::previous_tab))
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
                    .child(stack().flex_1().min_w_0().h_full().child(pane))
                    .child(self.divider(sidebar_width, cx)),
            )
            .child(self.status_bar())
            .children(panel)
            .children(search)
            .children(dialogs)
    }
}

#[cfg(test)]
#[path = "../../tests/unit/view.rs"]
mod tests;
