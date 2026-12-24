use super::Desktop;
use super::motion::{self, Button, Hover, HoverExt};
use gpui::{prelude::*, *};
use gpui_component::{
    ActiveTheme, Disableable, Icon, IconName, Root, Sizable, TitleBar, button::ButtonVariants,
    scroll::Scrollbar, text::TextView,
};
use std::sync::{Arc, LazyLock};

static LOGO: LazyLock<Arc<Image>> = LazyLock::new(|| {
    Arc::new(Image::from_bytes(
        ImageFormat::Png,
        include_bytes!("../../assets/syzygy.png").to_vec(),
    ))
});

fn glyph(path: &str, rgb: u32) -> Arc<Image> {
    // GPUI 0.2.2 passes in-memory SVG pixels through as RGBA to a BGRA renderer.
    let [_, r, g, b] = rgb.to_be_bytes();
    let svg = format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" width="24" height="24" fill="none" stroke="#{b:02x}{g:02x}{r:02x}" stroke-width="1.7" stroke-linejoin="round" stroke-linecap="round"><path d="{path}"/></svg>"##
    );
    Arc::new(Image::from_bytes(ImageFormat::Svg, svg.into_bytes()))
}

static FORK: LazyLock<Arc<Image>> = LazyLock::new(|| {
    glyph(
        "M8 5a2.5 2.5 0 1 1-5 0a2.5 2.5 0 1 1 5 0Z M21 5a2.5 2.5 0 1 1-5 0a2.5 2.5 0 1 1 5 0Z M14.5 19a2.5 2.5 0 1 1-5 0a2.5 2.5 0 1 1 5 0Z M5.5 7.5v1A3.5 3.5 0 0 0 9 12h6.5a3 3 0 0 0 3-3V7.5 M12 12v4.5",
        0xffffff,
    )
});

static BUBBLE: LazyLock<[Arc<Image>; 2]> = LazyLock::new(|| {
    [0xaaaab5, ACTIVE_CHAT].map(|color| {
        glyph(
            "M6 4h12a3 3 0 0 1 3 3v8a3 3 0 0 1-3 3H9l-5 3v-4a3 3 0 0 1-1-2V7a3 3 0 0 1 3-3Z",
            color,
        )
    })
});
static FLOW: LazyLock<[Arc<Image>; 2]> = LazyLock::new(|| {
    [0xaaaab5, ACTIVE_CHAT].map(|color| {
        glyph(
            "M3 3h7v6H3zM14 15h7v6h-7zM6.5 9v6q0 3 3 3H14M10 6h4q3 0 3 3v2",
            color,
        )
    })
});
impl super::Chat {
    pub(super) fn symbol(&self, active: bool, phase: bool) -> AnyElement {
        let tone = if active { ACTIVE_CHAT } else { MUTED };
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

pub(super) const ACTIVE_CHAT: u32 = 0xb6a8ff;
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
pub(super) const GUTTER_SHARE: f32 = 0.11;

pub(super) fn column_width(pane: Pixels) -> Pixels {
    let gutter = GUTTER.min(pane * GUTTER_SHARE);
    (pane - gutter * 2.).clamp(px(0.), MAX_COLUMN)
}

struct MarkdownBlock {
    text: SharedString,
    heading: Option<(u8, SharedString)>,
    gap: Pixels,
}

// Non-scrolling TextView treats every root block as the last one, skipping
// paragraph spacing. Use GFM boundaries so lists, tables and fences stay intact.
fn markdown_blocks(text: &str) -> Vec<MarkdownBlock> {
    use markdown::{ParseOptions, mdast::Node};
    // Some replies use apostrophes for a text fence. Normalize those markers
    // only for display. Never rewrite quoted text inside a Markdown code block.
    let normalized;
    let text = if text.contains("'''text") {
        let mut quoted = false;
        let mut fence = None;
        let mut output = String::with_capacity(text.len());
        for line in text.split_inclusive('\n') {
            let trimmed = line.trim_end();
            if quoted && trimmed == "'''" || !quoted && fence.is_none() && trimmed == "'''text" {
                output.push_str("```");
                output.push_str(&line[3..]);
                quoted = !quoted;
            } else {
                if !quoted {
                    let start = trimmed.trim_start();
                    if let Some(mark) = fence {
                        if start == mark {
                            fence = None;
                        }
                    } else if start.starts_with("```") || start.starts_with("~~~") {
                        fence = Some(&start[..3]);
                    }
                }
                output.push_str(line);
            }
        }
        normalized = output;
        normalized.as_str()
    } else {
        text
    };

    let whole = || {
        vec![MarkdownBlock {
            text: text.to_owned().into(),
            gap: px(0.),
            heading: None,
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
        // GPUI Component lays a heading out as a horizontal flex row. Its
        // inline text can measure at max-content even when the pane is narrow.
        // Use the same wrapping paragraph renderer, retaining inline Markdown.
        let heading = if let Node::Heading(h) = node
            && let Some(first) = h.children.first().and_then(Node::position)
            && let Some(last) = h.children.last().and_then(Node::position)
        {
            Some((
                h.depth,
                text[first.start.offset..last.end.offset].to_owned().into(),
            ))
        } else {
            None
        };
        blocks.push(MarkdownBlock {
            heading,
            text: text[start..pos.end.offset].to_owned().into(),
            gap: px(gap),
        });
        previous = Some(node);
    }
    blocks
}

fn markdown_reply(id: &str, text: &str, window: &mut Window, cx: &mut App) -> Div {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let version = |s: &str| {
        let mut hash = DefaultHasher::new();
        s.hash(&mut hash);
        hash.finish()
    };
    let key = SharedString::from(format!("{id}-blocks-{}", version(text)));
    let blocks = window.use_keyed_state(key, cx, |_, _| Arc::new(markdown_blocks(text)));
    let blocks = blocks.read(cx).clone();
    let mut reply = stack().w_full().min_w_0().line_height(relative(1.65));
    for (n, block) in blocks.iter().enumerate() {
        // TextView debounces edits until the stream pauses. Give only a
        // changed block a fresh identity so open fences render immediately.
        let key = SharedString::from(format!("{id}-{n}-{}", version(&block.text)));
        let content = block.heading.as_ref().map_or(&block.text, |(_, text)| text);
        let mut view = TextView::markdown(key, content.clone(), window, cx)
            .w_full()
            .min_w_0()
            .mt(block.gap)
            .selectable(true);
        if let Some((level, _)) = block.heading {
            let size = match level {
                1 => 28.,
                2 => 21.,
                3 => 17.5,
                4 => 16.,
                _ => 15.,
            };
            view = view
                .text_size(px(size))
                .line_height(relative(1.35))
                .font_weight(if level == 1 {
                    FontWeight::BOLD
                } else {
                    FontWeight::SEMIBOLD
                });
        }
        reply = reply.child(view);
    }
    reply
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
    fn work_toggle(
        &self,
        id: usize,
        key: super::tabs::WorkKey,
        caption: String,
        cx: &mut Context<Self>,
    ) -> Div {
        let expanded = self.tabs[&id].disclosed.contains(&key);
        let toggle = Button::new(SharedString::from(format!(
            "disclosure-{}-{}-{:?}",
            key.chat, key.turn, key.live_group
        )))
        .xsmall()
        .ghost()
        .child(label(caption, MUTED))
        .child(
            icon(
                if expanded {
                    IconName::ChevronDown
                } else {
                    IconName::ChevronRight
                },
                14.,
            )
            .text_color(rgb(MUTED)),
        )
        .tooltip(if expanded { "Hide work" } else { "Show work" })
        .on_click(cx.listener(move |this, _, _, cx| {
            let set = &mut this.tabs.get_mut(&id).unwrap().disclosed;
            if !set.remove(&key) {
                set.insert(key);
            }
            cx.notify();
        }));
        row().child(
            div()
                .debug_selector(|| match key.live_group {
                    Some(start) => format!("live-toggle-{id}-{}-{start}", key.turn),
                    None => format!("work-toggle-{id}-{}", key.turn),
                })
                .child(toggle),
        )
    }

    fn work_details(
        &self,
        id: usize,
        key: super::tabs::WorkKey,
        group: &super::transcript::WorkGroup<'_>,
        cx: &mut Context<Self>,
    ) -> Div {
        use super::transcript::Work;
        let mut details = stack()
            .min_w_0()
            .gap_1()
            .ml_1()
            .pl_3()
            .border_l_1()
            .border_color(rgb(LINE));
        let mono = cx.theme().mono_font_family.clone();
        let code = |value: &str| {
            div()
                .font_family(mono.clone())
                .text_size(px(13.))
                .text_color(rgb(0xc5c5c5))
                .child(value.to_owned())
        };
        for (offset, entry) in group.details.iter().enumerate() {
            let n = group.start + offset;
            details = match entry {
                Work::Message(..) => unreachable!("updates separate activity groups"),
                Work::Reasoning(text) => details.child(
                    div()
                        .py_1()
                        .text_size(px(13.))
                        .text_color(rgb(MUTED))
                        .child(text.clone()),
                ),
                Work::Tool(tool) => {
                    let open = self.tabs[&id].tool_details.contains(&(key, n));
                    let state = if tool.result.is_some() {
                        "Result"
                    } else if key.live_group.is_none() {
                        "No result"
                    } else if tool.started {
                        "Running"
                    } else {
                        "Requested"
                    };
                    let toggle = row()
                        .id(SharedString::from(format!(
                            "call-{}-{}-{n}",
                            key.chat, key.turn
                        )))
                        .debug_selector(|| format!("tool-toggle-{id}-{}-{n}", key.turn))
                        .gap_1()
                        .min_w_0()
                        .h(px(25.))
                        .rounded_md()
                        .cursor_pointer()
                        .hover_fill(HOVER)
                        .child(
                            icon(
                                if open {
                                    IconName::ChevronDown
                                } else {
                                    IconName::ChevronRight
                                },
                                13.,
                            )
                            .text_color(rgb(MUTED))
                            .flex_none(),
                        )
                        .child(
                            label(tool.caption.clone(), TEXT)
                                .text_size(px(13.))
                                .truncate()
                                .flex_1(),
                        )
                        .when(tool.result.is_none(), |el| el.child(label(state, MUTED)))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            let set = &mut this.tabs.get_mut(&id).unwrap().tool_details;
                            if !set.remove(&(key, n)) {
                                set.insert((key, n));
                            }
                            cx.notify();
                        }));
                    details.child(toggle).when(open, |el| {
                        el.child(
                            stack()
                                .debug_selector(|| format!("tool-details-{id}-{}-{n}", key.turn))
                                .ml_3()
                                .p_2()
                                .gap_1()
                                .rounded_md()
                                .bg(rgb(PANEL))
                                .child(label(format!("Arguments · {}", tool.id), MUTED))
                                .child(code(&tool.arguments))
                                .child(label(state, MUTED))
                                .when_some(tool.result.as_deref(), |el, text| el.child(code(text))),
                        )
                    })
                }
            };
        }
        if !group.thinking.is_empty() {
            details = details.child(
                div()
                    .text_size(px(13.))
                    .text_color(rgb(MUTED))
                    .child(group.thinking.to_owned()),
            );
        }
        details
    }

    pub(super) fn jump_to(&mut self, id: usize, index: usize, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.get_mut(&id) else {
            return;
        };
        tab.jumped_to = Some(index);
        tab.turns.scroll_to(ListOffset {
            item_ix: index,
            offset_in_item: px(0.),
        });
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
                                .cursor_pointer()
                                .occlude()
                                .overflow_hidden()
                                .hover_edge(LINE, 0x56565d)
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
                    }),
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
                    .bg(rgb(PANEL))
                    .text_size(px(13.))
                    .cursor_pointer()
                    .hover_edge(LINE, MUTED)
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

    fn reply_actions(&self, id: usize, index: usize, i: usize, cx: &mut Context<Self>) -> Div {
        let turn = &self.chats[index].transcript.turns[i];
        let origin = if turn.source == self.chats[index].id {
            Some(index)
        } else {
            self.chats
                .iter()
                .position(|c| !c.removed && c.id == turn.source)
        };
        let target = origin.zip(turn.through);
        let action = |name: &'static str| {
            Button::new((name, i))
                .xsmall()
                .ghost()
                .w(px(24.))
                .h(px(24.))
                .p_0()
        };
        let fork = action("fork")
            .debug_selector(|| format!("fork-{id}-{i}"))
            .glyph(|t| {
                img(Arc::clone(&FORK))
                    .size(px(15.))
                    .opacity(0.66 + 0.34 * t)
                    .into_any_element()
            })
            .disabled(target.is_none())
            .tooltip(if target.is_some() {
                "Fork into a new chat"
            } else {
                "Fork requires a completed turn"
            })
            .on_click(cx.listener(move |this, _, window, cx| {
                if let Some((source, position)) = target {
                    this.focus_tab(id, cx);
                    this.fork_turn(source, position, window, cx);
                }
            }));
        row()
            .gap_1()
            .child(fork)
            .when(turn.summary.as_ref().is_some_and(|s| !s.is_empty()), |el| {
                el.child(
                    action("copy-reply")
                        .debug_selector(|| format!("copy-{id}-{i}"))
                        .glyph(|t| {
                            icon(IconName::Copy, 14.)
                                .text_color(motion::mix(rgb(MUTED), rgb(0xffffff), t))
                                .into_any_element()
                        })
                        .tooltip("Copy reply as Markdown")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if let Some(text) = &this.chats[index].transcript.turns[i].summary {
                                cx.write_to_clipboard(ClipboardItem::new_string(text.clone()));
                            }
                        })),
                )
            })
    }

    pub(super) fn turn(
        &self,
        id: usize,
        index: usize,
        i: usize,
        column: Pixels,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let tab = &self.tabs[&id];
        let chat = &self.chats[index];
        let turn = &chat.transcript.turns[i];
        let inherited = i < chat.transcript.inherited;
        // A max-width alone lets flex measure a one-line height before it
        // shrinks the bubble. Give the text its final width during measurement.
        let cap = column * 0.84;
        let mut prompt_width = cap;
        if turn.prompt.len() < 256 && !chat.agent && !inherited {
            let mut run = window.text_style().to_run(0);
            run.font = font(".SystemUIFont");
            let natural = turn
                .prompt
                .lines()
                .map(|line| {
                    run.len = line.len();
                    window
                        .text_system()
                        .shape_line(
                            line.to_owned().into(),
                            px(15.),
                            std::slice::from_ref(&run),
                            None,
                        )
                        .width
                })
                .max()
                .unwrap_or_default();
            prompt_width = cap.min(natural.ceil() + px(32.));
        }
        let prompt = stack()
            .debug_selector(|| format!("prompt-{id}-{i}"))
            .w(prompt_width)
            .flex_none()
            .min_w_0()
            .gap_1()
            .rounded(px(15.))
            .px(px(15.))
            .py(px(10.))
            .bg(rgb(if tab.jumped_to == Some(i) {
                0x393642
            } else {
                HOVER
            }))
            .line_height(relative(1.5))
            .when(chat.agent, |el| el.child(label("Assignment", MUTED)))
            .when(inherited, |el| el.child(label("Inherited", MUTED)))
            .child(
                div()
                    .w_full()
                    .min_w_0()
                    .whitespace_normal()
                    .child(turn.prompt.clone()),
            );
        let mut body = stack()
            .w(column)
            .min_w_0()
            .font_family(".SystemUIFont")
            .text_size(px(15.))
            .gap_3()
            .child(row().w_full().justify_end().child(prompt));

        let reply_id = SharedString::from(format!("reply-{id}-{}-{}-{i}", chat.id, turn.id));
        let key = super::tabs::WorkKey {
            chat: index,
            turn: i,
            live_group: None,
        };
        let complete = turn.summary.is_some();
        if complete && let Some(caption) = turn.work_label() {
            body = body.child(self.work_toggle(id, key, caption, cx));
        }
        // Live messages stay at the top level. Once the answer arrives the
        // whole history shares a single disclosure, initially closed.
        if !complete || tab.disclosed.contains(&key) {
            for group in turn.work_groups() {
                let start = group.start;
                if let Some((name, text)) = group.message {
                    let message =
                        markdown_reply(&format!("{reply_id}-update-{start}"), text, window, cx)
                            .debug_selector(|| {
                                if group.current && !turn.partial.is_empty() {
                                    format!("stream-{id}-{i}")
                                } else {
                                    format!("update-{id}-{i}-{start}")
                                }
                            });
                    if name != "Assistant" {
                        body = body.child(label(name, MUTED));
                    }
                    body = body.child(message);
                }
                if group.details.is_empty() && group.thinking.is_empty() {
                    continue;
                }
                let activity_key = if complete {
                    key
                } else {
                    let group_key = super::tabs::WorkKey {
                        live_group: Some(start),
                        ..key
                    };
                    if let Some(caption) = group.label() {
                        body = body.child(self.work_toggle(id, group_key, caption, cx));
                    }
                    if !tab.disclosed.contains(&group_key) {
                        continue;
                    }
                    group_key
                };
                body = body.child(
                    self.work_details(id, activity_key, &group, cx)
                        .debug_selector(|| format!("work-{id}-{i}-{start}")),
                );
            }
        }
        let hover = Hover::read(reply_id.clone(), window, cx);
        if let Some(text) = &turn.summary {
            if let Some(ending) = turn.ending {
                body = body.child(label(ending, MUTED));
            }
            if text.is_empty() {
                if turn.ending.is_none() {
                    body = body.child(label("Completed without a text response.", MUTED));
                }
            } else {
                body = body.child(
                    markdown_reply(&reply_id, text, window, cx)
                        .debug_selector(|| format!("reply-{id}-{i}")),
                );
            }
            body = body.child(hover.reveal(self.reply_actions(id, index, i, cx)));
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
            .id(reply_id)
            .on_hover(hover.listener())
            .w_full()
            .flex_none()
            .items_center()
            .py_4()
            .child(body)
    }

    pub(super) fn transcript(&self, id: usize, column: Pixels, cx: &mut Context<Self>) -> Div {
        let tab = &self.tabs[&id];
        let index = tab.page.index;
        let count = self.chats[index].transcript.turns.len();
        let state = &tab.turns;
        let old = state.item_count();
        if count != old {
            let follow = tab.jumped_to.is_none() && (old == 0 || tab.following());
            let from = old.min(count);
            state.splice(from..old, count - from);
            if follow {
                tab.scroll_to_bottom();
            }
        }
        let mut area = div().relative().overflow_hidden().min_h_0().flex_1();
        if count == 0 {
            return area.children(self.inline_runs(index, 0, cx));
        }
        let turns = list(
            state.clone(),
            cx.processor(move |this, i, window, cx| {
                this.turn(id, index, i, column, window, cx)
                    .into_any_element()
            }),
        )
        .size_full();
        area = area.child(turns).child(Scrollbar::vertical(state));
        area.child(tab.selector.clone())
    }
}

impl Render for Desktop {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.apply_resize(window);
        #[cfg(windows)]
        self.sync_browsers(window, cx);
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
            .map(|el| {
                #[cfg(windows)]
                let el = el
                    .on_action(cx.listener(|this, _: &super::NewBrowser, w, cx| {
                        this.new_browser(this.focused, w, cx)
                    }))
                    .on_action(cx.listener(|this, _: &super::AddressBar, w, cx| {
                        if this.tabs[&this.focused].is_browser() {
                            this.focus_input(w, cx)
                        }
                    }));
                el
            })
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
                    // Receive even a quick release before the overlay has painted.
                    .on_mouse_up(MouseButton::Left, cx.listener(Self::end_resize))
                    .on_mouse_up_out(MouseButton::Left, cx.listener(Self::end_resize))
                    .child(self.sidebar(sidebar_width, cx))
                    .child(stack().flex_1().min_w_0().h_full().child(pane))
                    .child(self.divider(sidebar_width, cx))
                    .children(self.resize_overlay(cx)),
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
