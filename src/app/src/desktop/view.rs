use super::Desktop;
use super::motion::{self, Button, Hover, HoverExt};
use gpui::{prelude::*, *};
use gpui_component::{
    ActiveTheme, Disableable, Icon, IconName, Root, Sizable, TitleBar, button::ButtonVariants,
    scroll::Scrollbar, text::TextView,
};
use std::sync::{Arc, LazyLock};

// GPUI samples the full texture directly. Filter once per physical size so
// the thin arcs stay smooth, including when moving between displays.
struct TitleLogo;

impl Asset for TitleLogo {
    type Source = u32;
    type Output = Arc<RenderImage>;

    fn load(side: u32, _: &mut App) -> impl Future<Output = Self::Output> + Send + 'static {
        Self::render(side)
    }
}

impl TitleLogo {
    // The asset future must be static and Send. It cannot borrow App.
    async fn render(side: u32) -> Arc<RenderImage> {
        let mut pixels = image::load_from_memory(include_bytes!("../../assets/syzygy.png"))
            .expect("valid embedded Syzygy logo")
            .resize_exact(side, side, image::imageops::FilterType::Lanczos3)
            .into_rgba8();
        // RenderImage stores BGRA.
        for pixel in pixels.pixels_mut() {
            pixel.0.swap(0, 2);
        }
        Arc::new(RenderImage::new([image::Frame::new(pixels)]))
    }
}

fn title_logo() -> impl IntoElement {
    const SIDE: f32 = 23.;
    img(|window: &mut Window, cx: &mut App| {
        let side = (SIDE * window.scale_factor()).ceil() as u32;
        window.use_asset::<TitleLogo>(&side, cx).map(Ok)
    })
    .size(px(SIDE))
    .flex_none()
}

pub(super) fn glyph(path: &str, rgb: u32) -> Arc<Image> {
    stroked_glyph(path, rgb, 1.7)
}

fn stroked_glyph(path: &str, rgb: u32, width: f32) -> Arc<Image> {
    // GPUI 0.2.2 passes in-memory SVG pixels through as RGBA to a BGRA renderer.
    let [_, r, g, b] = rgb.to_be_bytes();
    let svg = format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" width="24" height="24" fill="none" stroke="#{b:02x}{g:02x}{r:02x}" stroke-width="{width}" stroke-linejoin="round" stroke-linecap="round"><path d="{path}"/></svg>"##
    );
    Arc::new(Image::from_bytes(ImageFormat::Svg, svg.into_bytes()))
}

static FORK: LazyLock<Arc<Image>> = LazyLock::new(|| {
    glyph(
        "M8 5a2.5 2.5 0 1 1-5 0a2.5 2.5 0 1 1 5 0Z M21 5a2.5 2.5 0 1 1-5 0a2.5 2.5 0 1 1 5 0Z M14.5 19a2.5 2.5 0 1 1-5 0a2.5 2.5 0 1 1 5 0Z M5.5 7.5v1A3.5 3.5 0 0 0 9 12h6.5a3 3 0 0 0 3-3V7.5 M12 12v4.5",
        0xffffff,
    )
});

fn bubble(color: u32) -> Arc<Image> {
    stroked_glyph(
        "M6 4h12a3 3 0 0 1 3 3v8a3 3 0 0 1-3 3H9l-5 3v-4a3 3 0 0 1-1-2V7a3 3 0 0 1 3-3Z",
        color,
        2.,
    )
}

pub(super) static BUBBLE: LazyLock<[Arc<Image>; 2]> =
    LazyLock::new(|| [0xaaaab5, ACTIVE_CHAT].map(bubble));
static RUNNING_BUBBLE: LazyLock<Arc<Image>> = LazyLock::new(|| bubble(RUNNING_CHAT));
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
        let tone = if self.busy {
            RUNNING_CHAT
        } else if active {
            ACTIVE_CHAT
        } else {
            MUTED
        };
        let (symbol, color) = if !self.approvals.is_empty() {
            (IconName::Bell, 0xe9bc79)
        } else if phase || self.agent {
            (IconName::Bot, tone)
        } else if self.fork_at.is_some() {
            (IconName::Redo2, tone)
        } else {
            let image = if self.workflow.is_some() {
                &FLOW[usize::from(active)]
            } else if self.busy {
                &RUNNING_BUBBLE
            } else {
                &BUBBLE[usize::from(active)]
            };
            return img(Arc::clone(image))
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
pub(super) const RUNNING_CHAT: u32 = 0x80d1ae;
pub(super) const SURFACE: u32 = 0x181818;
pub(super) const TEXT: u32 = 0xf1f1f1;
pub(super) const MUTED: u32 = 0xa5a5a5;
pub(super) const LINE: u32 = 0x363636;
pub(super) const PANEL: u32 = 0x242424;
pub(super) const HOVER: u32 = 0x2d2d2d;
pub(super) const SIDEBAR: u32 = 0x1c1d1e;
pub(super) const HEADER_HEIGHT: Pixels = px(40.);
const MAX_COLUMN: Pixels = px(780.);
pub(super) const GUTTER: Pixels = px(44.);
pub(super) const GUTTER_SHARE: f32 = 0.11;

pub(super) fn column_width(pane: Pixels) -> Pixels {
    let gutter = GUTTER.min(pane * GUTTER_SHARE);
    (pane - gutter * 2.).clamp(px(0.), MAX_COLUMN)
}

pub(super) use markdown::MarkdownCache;
use markdown::*;

mod selection;
pub(super) use selection::Selection;
use selection::{Message, Part};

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

/// Keep the styled line at its natural width and fade only where its parent
/// clips it. Trailing space can reserve room for a menu without fading text.
pub(super) fn fading_label(line: Div, background: Hsla, trailing: Pixels) -> Div {
    let line = line
        .mr(trailing)
        .relative()
        .flex_none()
        .whitespace_nowrap()
        .child(
            canvas(
                |_, _, _| (),
                move |line, _, window, _| {
                    let clip = window.content_mask().bounds;
                    let overflow = line.right() - clip.right();
                    if overflow <= px(0.) || clip.size.width <= px(0.) {
                        return;
                    }
                    let width = px(24.).min(clip.size.width * 0.6).min(overflow * 3.);
                    let fade = Bounds::new(
                        point(clip.right() - width, line.top()),
                        size(width, line.size.height),
                    );
                    window.paint_quad(fill(
                        fade,
                        linear_gradient(
                            90.,
                            linear_color_stop(background.opacity(0.), 0.),
                            linear_color_stop(background, 1.),
                        ),
                    ));
                },
            )
            .absolute()
            .top_0()
            .left_0()
            .size_full(),
        );
    row().flex_initial().min_w_0().overflow_hidden().child(line)
}

impl Desktop {
    pub(super) fn workflow_report(
        &self,
        id: usize,
        attempt: &runtime::engine::Attempt,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let tab = &self.tabs[&id];
        let message = Message {
            pane: id,
            turn: attempt.position as usize,
            part: Part::Answer,
            selection: &tab.selection,
            fade: None,
        };
        self.markdown.reply(
            tab.page.index,
            message,
            &attempt.attempt_id,
            text,
            window,
            cx,
        )
    }

    pub(super) fn jump_to(&mut self, id: usize, index: usize, cx: &mut Context<Self>) {
        if !self.tabs.contains_key(&id) {
            return;
        }
        let start = self.chat_view(id).turns.start;
        let tab = self.tabs.get_mut(&id).unwrap();
        tab.jumped_to = Some(start + index);
        tab.turns.scroll_to(ListOffset {
            item_ix: index,
            offset_in_item: px(0.),
        });
        cx.notify();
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
                    .child(title_logo())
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

    fn reply_actions(
        &self,
        id: usize,
        index: usize,
        i: usize,
        update: Option<super::transcript::SavedUpdate>,
        cx: &mut Context<Self>,
    ) -> Div {
        let turn = &self.chats[index].transcript.turns[i];
        let origin = if turn.source == self.chats[index].id {
            Some(index)
        } else {
            self.chats
                .iter()
                .position(|c| !c.removed && c.id == turn.source)
        };
        let target = origin.zip(update.map(|u| u.through).or(turn.through));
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
            .tooltip(match (target, update) {
                (None, _) => "No saved reply available to fork",
                (_, Some(_)) => "Fork through this update, before the tools below",
                _ => "Fork into a new chat",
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
            .when(turn.reply_text(update).is_some(), |el| {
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
                            if let Some(text) =
                                this.chats[index].transcript.turns[i].reply_text(update)
                            {
                                cx.write_to_clipboard(ClipboardItem::new_string(text.to_owned()));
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
        let turn = chat.transcript.turns.get(i);
        let text = match turn {
            Some(turn) => &turn.prompt,
            None => &chat.submitted.as_ref().expect("pending prompt").prompt,
        };
        let inherited = i < chat.transcript.inherited;
        // A max-width alone lets flex measure a one-line height before it
        // shrinks the bubble. Give the text its final width during measurement.
        let cap = column * 0.84;
        let mut prompt_width = cap;
        let assignment = chat.agent && turn.is_some_and(|t| !t.operator);
        if text.len() < 256 && !assignment && !inherited {
            let mut run = window.text_style().to_run(0);
            run.font = font(".SystemUIFont");
            let natural = text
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
        let message = |part| Message {
            pane: id,
            turn: i,
            part,
            selection: &tab.selection,
            fade: Some(&chat.transcript.arrivals).filter(|a| {
                a.turn == i
                    && match part {
                        Part::Update(group) => a.group == group,
                        Part::Answer => {
                            turn.is_some_and(|t| t.latest_update.is_none_or(|u| u.start < a.group))
                        }
                        Part::Prompt => false,
                    }
            }),
        };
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
            .when(assignment, |el| el.child(label("Assignment", MUTED)))
            .when(inherited, |el| el.child(label("Inherited", MUTED)));
        let mut body = stack()
            .w(column)
            .min_w_0()
            .font_family(".SystemUIFont")
            .text_size(px(15.))
            .gap_3()
            .child(message(Part::Prompt).prompt(prompt, text, cx));

        let container = stack().w_full().flex_none().items_center().py_4();
        let working = (chat.busy || chat.agent_status == Some(runtime::engine::Lifecycle::Running))
            && !chat.stopping
            && chat.approvals.is_empty()
            && chat.transcript.retry.is_none();
        let Some(turn) = turn else {
            return container
                .id(("sending", id))
                .child(body.when(working, |b| b.child(work::working(id, i))));
        };
        let reply_id = SharedString::from(format!("reply-{id}-{}-{}-{i}", chat.id, turn.id));
        let key = super::tabs::WorkKey {
            chat: index,
            turn: i,
            group: None,
        };
        let work = chat.transcript.turn_work(i);
        let mut indicator =
            (working && work.active && chat.submitted.is_none()).then(|| work::working(id, i));
        let hover = Hover::read(reply_id.clone(), window, cx);
        let show_work = work.visible(tab.disclosed.contains(&key));
        let update = turn
            .latest_update
            .filter(|_| show_work && turn.reply_text(None).is_none());
        if !work.inline()
            && let Some(caption) = work.label()
        {
            body = body.child(self.work_toggle(id, key, caption, cx));
        }
        if show_work {
            let group_toggles = work.group_toggles();
            for group in work.groups() {
                let start = group.start;
                if let Some((name, text)) = group.message {
                    let message = self
                        .markdown
                        .reply(
                            index,
                            message(Part::Update(start)),
                            &format!("{reply_id}-update-{start}"),
                            text,
                            window,
                            cx,
                        )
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
                    if update.is_some_and(|u| u.start == start) {
                        body =
                            body.child(hover.reveal(self.reply_actions(id, index, i, update, cx)));
                    }
                }
                if !group.agents.is_empty() {
                    body = body.child(self.agent_block(id, group.agents, column, cx));
                }
                if !group.has_activity() {
                    continue;
                }
                let start = group.detail_start();
                let activity_key = super::tabs::WorkKey {
                    group: Some(start),
                    ..key
                };
                if group_toggles {
                    if let Some(caption) = group.label() {
                        let toggle = self.work_toggle(id, activity_key, caption, cx);
                        body = body.child(
                            if group.current
                                && let Some(status) = indicator.take()
                            {
                                row().gap_1().child(status).child(toggle)
                            } else {
                                toggle
                            },
                        );
                    }
                    if !tab.disclosed.contains(&activity_key) {
                        continue;
                    }
                }
                body = body.child(
                    self.work_details(id, activity_key, &group, cx)
                        .debug_selector(|| format!("work-{id}-{i}-{start}")),
                );
            }
        }
        body = body.children(indicator);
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
                    self.markdown
                        .reply(index, message(Part::Answer), &reply_id, text, window, cx)
                        .debug_selector(|| format!("reply-{id}-{i}")),
                );
            }
            if update.is_none() {
                body = body.child(hover.reveal(self.reply_actions(id, index, i, None, cx)));
            }
        }
        body = body.children(self.inline_runs(index, i, column, cx));
        if !turn.notes.is_empty() {
            let notes = turn.notes.iter().map(|note| {
                row()
                    .gap_2()
                    .child(icon(IconName::Settings2, 13.).text_color(rgb(MUTED)))
                    .child(label(note.clone(), MUTED))
            });
            body = body.child(stack().gap_1().children(notes));
        }
        container
            .id(reply_id)
            .on_hover(hover.listener())
            .child(body)
    }

    pub(super) fn transcript(
        &self,
        id: usize,
        view: &super::workflow::ChatView,
        column: Pixels,
        cx: &mut Context<Self>,
    ) -> Div {
        let tab = &self.tabs[&id];
        let index = view.index;
        let first = view.turns.start;
        let chat = &self.chats[index];
        let count = view.turns.len() + usize::from(chat.submitted.is_some());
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
            return area.children(self.inline_runs(index, 0, column, cx));
        }
        let turns = list(
            state.clone(),
            cx.processor(move |this, i, window, cx| {
                this.turn(id, index, first + i, column, window, cx)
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
        if self.settings_page.open {
            return self.render_settings(window, cx).into_any_element();
        }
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
            .on_action(cx.listener(Self::open_settings))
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
            .children(panel)
            .children(search)
            .children(dialogs)
            .into_any_element()
    }
}

#[cfg(test)]
#[path = "../../tests/unit/view.rs"]
mod tests;

mod agents;
mod work;

mod inline;
mod markdown;

#[cfg(test)]
#[path = "../../tests/unit/desktop_perf.rs"]
mod desktop_perf;
