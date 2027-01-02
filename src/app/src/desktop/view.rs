use super::Desktop;
use super::motion::{self, Button, Hover, HoverExt};
use gpui::{prelude::*, *};
use gpui_component::{
    ActiveTheme, Disableable, Icon, IconName, Root, Selectable, Sizable, TitleBar,
    button::ButtonVariants, text::TextView,
};
use std::sync::{Arc, LazyLock};

mod messages;
mod symbols;
mod turns;
pub(super) use symbols::{BUBBLE, STAR, glyph};
use symbols::{FORKS, title_logo};

pub(super) const ACTIVE_CHAT: u32 = 0xb6a8ff;
pub(super) const RUNNING_CHAT: u32 = 0x80d1ae;
pub(super) const UNREAD_CHAT: u32 = 0x5b9dff;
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
        let turns = self.chat_view(id).turns;
        if index >= turns.len() {
            return;
        }
        let tab = self.tabs.get_mut(&id).unwrap();
        tab.jumped_to = Some(turns.start + index);
        tab.turns.scroll_to(ListOffset {
            item_ix: index,
            offset_in_item: px(0.),
        });
        cx.notify();
    }

    pub(super) fn jump_to_end(&mut self, id: usize, cx: &mut Context<Self>) {
        if let Some(tab) = self.tabs.get_mut(&id) {
            tab.jumped_to = None;
            tab.scroll_to_bottom();
            cx.notify();
        }
    }

    fn header(&self, cx: &mut Context<Self>) -> TitleBar {
        let chat = &self.chats[self.active];
        let settings = self.settings_page.open;
        let nav = row()
            .flex_none()
            .occlude()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(
                Button::new("open-settings")
                    .debug_selector(|| "open-settings".into())
                    .small()
                    .ghost()
                    .icon(IconName::Settings)
                    .selected(settings)
                    .tooltip(if settings {
                        "Return to tabs"
                    } else if cfg!(target_os = "macos") {
                        "Settings · ⌘,"
                    } else {
                        "Settings · Ctrl+,"
                    })
                    .on_click(cx.listener(|this, _, w, cx| {
                        if this.settings_page.open {
                            this.close_settings(w, cx)
                        } else {
                            this.open_settings(&super::OpenSettings, w, cx)
                        }
                    })),
            )
            .child(self.sidebar_toggle(cx))
            .child(
                Button::new("back")
                    .debug_selector(|| "header-back".into())
                    .small()
                    .ghost()
                    .icon(IconName::ArrowLeft)
                    .tooltip("Back")
                    .disabled(!settings && self.history.back.is_empty())
                    .on_click(cx.listener(|this, _, window, cx| {
                        if this.settings_page.open {
                            this.settings_back(window, cx)
                        } else {
                            this.navigate(false, window, cx)
                        }
                    })),
            )
            .child(
                Button::new("forward")
                    .small()
                    .ghost()
                    .icon(IconName::ArrowRight)
                    .tooltip("Forward")
                    .disabled(settings || self.history.forward.is_empty())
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
                    .h_full()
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
                                .debug_selector(|| "header-search".into())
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
                    .child(
                        div()
                            .debug_selector(|| "header-drag".into())
                            .w(relative(0.12))
                            .h_full()
                            .window_control_area(WindowControlArea::Drag),
                    )
                    .when_some(chat.parent, |el, parent| {
                        el.child(
                            Button::new("go-source")
                                .xsmall()
                                .ghost()
                                .occlude()
                                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                                .label(if chat.agent { "Owner" } else { "Source" })
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.open_header_chat(parent, false, window, cx)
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
}

impl Render for Desktop {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.apply_resize(window);
        self.notice_reading(window);
        #[cfg(windows)]
        self.sync_browsers(window, cx);
        let settings = self.settings_page.open;
        let root = stack()
            .key_context("Syzygy")
            .on_action(cx.listener(Self::open_settings))
            .on_action(cx.listener(Self::quick_open))
            .on_action(cx.listener(Self::dismiss))
            .relative()
            .size_full()
            .bg(rgb(SURFACE))
            .text_color(rgb(TEXT))
            .font_family(cx.theme().font_family.clone())
            .text_size(px(14.))
            .line_height(px(21.))
            .child(self.header(cx));
        let root = if settings {
            root.debug_selector(|| "settings-window".into())
                .child(self.render_settings(window, cx))
        } else {
            self.render_workspace(root, window, cx)
        };
        #[cfg(windows)]
        let root = root.children(self.reclaim_keyboard());
        root.when(self.searching, |el| el.child(self.search_layer(cx)))
            .children(Root::render_dialog_layer(window, cx))
    }
}

impl Desktop {
    fn render_workspace(&mut self, root: Div, window: &mut Window, cx: &mut Context<Self>) -> Div {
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
        root.on_action(cx.listener(Self::split_right))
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
