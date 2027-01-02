use super::{
    Desktop,
    motion::{self, Button},
    transcript::Turn,
    view,
};
use gpui::{prelude::*, *};
use gpui_component::{IconName, Sizable, button::ButtonVariants};

const STEP: f32 = 12.5;
const TICK_WIDTHS: [f32; 5] = [33., 26., 18., 13., 8.];

#[derive(Clone, Copy)]
struct Preview {
    index: usize,
    opacity: f32,
    offset: f32,
}

pub(super) struct TurnSelector {
    desktop: WeakEntity<Desktop>,
    tab: usize,
    scroll: UniformListScrollHandle,
    focus: FocusHandle,
    current: usize,
    count: usize,
    pointer: Option<Point<Pixels>>,
    keyboard: Option<usize>,
    preview: Option<usize>,
}

impl TurnSelector {
    pub fn new(
        desktop: WeakEntity<Desktop>,
        tab: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus = cx.focus_handle().tab_stop(true);
        cx.on_focus(&focus, window, |this, _, cx| {
            if this.pointer.is_none() {
                this.keyboard = Some(this.current);
                cx.notify();
            }
        })
        .detach();
        cx.on_blur(&focus, window, |this, _, cx| {
            this.keyboard = None;
            cx.notify();
        })
        .detach();
        Self {
            desktop,
            tab,
            scroll: UniformListScrollHandle::new(),
            focus,
            current: 0,
            count: 0,
            pointer: None,
            keyboard: None,
            preview: None,
        }
    }

    fn turn_at(&self, pointer: Point<Pixels>) -> Option<usize> {
        let state = self.scroll.0.borrow();
        let scroll = &state.base_handle;
        let bounds = scroll.bounds();
        if !bounds.contains(&pointer) {
            return None;
        }
        // The uniform list snaps its measured row height to physical pixels.
        // Use that pitch for hit testing at fractional display scales.
        let pitch = state.last_item_size?.contents.height / self.count.max(1) as f32;
        if pitch <= px(0.) {
            return None;
        }
        let index = ((pointer.y - bounds.top() - scroll.offset().y) / pitch).floor() as usize;
        (index < self.count).then_some(index)
    }

    fn hover(&mut self, window: &Window, cx: &mut Context<Self>) {
        let point = window.mouse_position();
        if self.pointer == Some(point) {
            return;
        }
        let previous = self.pointer.and_then(|p| self.turn_at(p));
        self.pointer = Some(point);
        if self.keyboard.take().is_some() || previous != self.turn_at(point) {
            cx.notify();
        }
    }

    fn jump(&self, index: usize, cx: &mut Context<Self>) {
        let _ = self
            .desktop
            .update(cx, |desktop, cx| desktop.jump_to(self.tab, index, cx));
    }

    fn to_end(&self, cx: &mut Context<Self>) -> Button {
        let id = self.tab;
        Button::new(("to-end", id))
            .debug_selector(|| format!("to-end-{id}"))
            .ghost()
            .xsmall()
            .size(px(24.))
            .p_0()
            .tooltip("Scroll to the end")
            .glyph(|t| {
                view::icon(IconName::ArrowDown, 14.)
                    .text_color(motion::mix(rgb(view::MUTED), rgb(0xffffff), t))
                    .into_any_element()
            })
            .on_click(cx.listener(move |this, _, _, cx| {
                this.pointer = None;
                this.keyboard = None;
                let _ = this
                    .desktop
                    .update(cx, |desktop, cx| desktop.jump_to_end(id, cx));
            }))
    }

    fn key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if self.count == 0 {
            return;
        }
        let index = self
            .keyboard
            .or_else(|| self.pointer.and_then(|p| self.turn_at(p)))
            .unwrap_or(self.current);
        let next = match event.keystroke.key.as_str() {
            "up" => index.saturating_sub(1),
            "down" => (index + 1).min(self.count - 1),
            "home" => 0,
            "end" => self.count - 1,
            "enter" | "escape" => {
                if event.keystroke.key == "enter" {
                    self.jump(index, cx);
                }
                self.pointer = None;
                let _ = self.desktop.update(cx, |desktop, cx| {
                    desktop.tabs[&self.tab]
                        .input
                        .update(cx, |input, cx| input.focus(window, cx));
                });
                cx.stop_propagation();
                return;
            }
            _ => return,
        };
        self.keyboard = Some(next);
        self.scroll.scroll_to_item(next, ScrollStrategy::Center);
        cx.stop_propagation();
        cx.notify();
    }

    fn tick(
        &self,
        index: usize,
        selected: Option<usize>,
        preview: Option<Preview>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let distance = selected.map(|i| index.abs_diff(i));
        let width = distance.map_or(if self.current == index { 14. } else { 8. }, |d| {
            TICK_WIDTHS[d.min(4)]
        });
        let width = motion::approach(("turn-width", index), width, window, cx);
        let brightness = match distance {
            Some(0) => 1.,
            None if self.current == index => 0.44,
            _ => 0.,
        };
        let brightness = motion::approach(("turn-brightness", index), brightness, window, cx);
        let mut row = div()
            .id(("turn-tick", index))
            .debug_selector(|| format!("turn-tick-{}-{index}", self.tab))
            .relative()
            .flex()
            .items_center()
            .w_full()
            .h(px(STEP))
            .cursor_pointer()
            .on_click(cx.listener(move |this, _, window, cx| {
                window.focus(&this.focus);
                this.jump(index, cx);
            }))
            .child(
                div()
                    .debug_selector(|| format!("turn-mark-{}-{index}", self.tab))
                    .w(px(width))
                    .max_w_full()
                    .h(px(2. + (brightness * 2. - 1.).max(0.)))
                    .bg(motion::mix(rgb(0x464646), rgb(0xffffff), brightness)),
            );
        if let Some(preview) = preview.filter(|p| p.index == index)
            && let Some(parent) = self.desktop.upgrade()
        {
            let desktop = parent.read(cx);
            let view = desktop.chat_view(self.tab);
            let Some(turn) = desktop.chats[view.index]
                .transcript
                .turns
                .get(view.turns)
                .and_then(|turns| turns.get(index))
            else {
                return row;
            };
            let available = window.viewport_size().width
                - self.scroll.0.borrow().base_handle.bounds().left()
                - px(56.);
            let card = preview_card(turn, desktop.chats[view.index].busy)
                .debug_selector(|| format!("turn-preview-{}-{index}", self.tab))
                .w(available.clamp(px(120.), px(380.)))
                .opacity(preview.opacity);
            // Defer the card so the scrollable tick list clips only the ticks.
            row = row.child(
                div()
                    .absolute()
                    .top(px(preview.offset * STEP))
                    .left(px(44.))
                    .h(px(STEP))
                    .flex()
                    .flex_col()
                    .justify_center()
                    .child(deferred(card)),
            );
        }
        row
    }
}

impl Render for TurnSelector {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(parent) = self.desktop.upgrade() else {
            return div();
        };
        let desktop = parent.read(cx);
        let Some(tab) = desktop.tabs.get(&self.tab) else {
            return div();
        };
        let view = desktop.chat_view(self.tab);
        let count = view.turns.len();
        let following = tab.following();
        let behind = motion::approach(
            ("to-end", self.tab),
            if following { 0. } else { 1. },
            window,
            cx,
        );
        // Scrollbar drags bypass the wheel listener that clears the last
        // jump. Use the reading position, including a shared final viewport.
        let last = count.saturating_sub(1);
        self.current = if following {
            last
        } else {
            tab.turns.logical_scroll_top().item_ix.min(last)
        };
        self.count = count;
        self.keyboard = self.keyboard.filter(|&i| i < count);
        // A non-strict reveal is a no-op while the tick is visible. Recheck
        // after resizing or leaving the rail, even if the turn didn't change.
        if count > 0 && self.pointer.is_none() {
            self.scroll.scroll_to_item(
                self.keyboard.unwrap_or(self.current),
                ScrollStrategy::Center,
            );
        }
        let ticks = uniform_list(
            "turn-ticks",
            count,
            cx.processor(|this, range: std::ops::Range<usize>, window, cx| {
                let selected = this
                    .keyboard
                    .or_else(|| this.pointer.and_then(|p| this.turn_at(p)));
                let opacity = motion::approach(
                    "preview-opacity",
                    if selected.is_some() { 1. } else { 0. },
                    window,
                    cx,
                );
                // Only the outgoing card lingers. Clicks and keyboard navigation
                // always use the live selection, even during a quick reversal.
                this.preview =
                    selected.or(this.preview.filter(|&i| opacity > 0. && i < this.count));
                let preview = this.preview.map(|index| {
                    let y = motion::approach("preview-position", index as f32, window, cx);
                    Preview {
                        index,
                        opacity,
                        offset: (y - index as f32).clamp(-2., 2.),
                    }
                });
                range
                    .map(|i| this.tick(i, selected, preview, window, cx))
                    .collect()
            }),
        )
        .size_full()
        .track_scroll(self.scroll.clone());
        div()
            .absolute()
            .left_0()
            .top(px(10.))
            .bottom(px(10.))
            .w(view::GUTTER)
            .max_w(relative(view::GUTTER_SHARE))
            .pl(px(8.))
            .flex()
            .flex_col()
            .justify_center()
            .child(
                div()
                    .id("turn-selector")
                    .debug_selector(|| format!("turn-selector-{}", self.tab))
                    .track_focus(&self.focus)
                    .w_full()
                    .h(px(STEP * count as f32))
                    .max_h_full()
                    .min_h_0()
                    .on_key_down(cx.listener(Self::key_down))
                    .on_hover(cx.listener(|this, over: &bool, window, cx| {
                        if *over {
                            this.hover(window, cx);
                        } else if this.pointer.take().is_some() {
                            cx.notify();
                        }
                    }))
                    .on_mouse_move(cx.listener(|this, _, window, cx| this.hover(window, cx)))
                    .child(ticks),
            )
            // Reserve the button's slot so fading it in never moves a tick.
            .child(
                div()
                    .flex_none()
                    .w_full()
                    .h(px(30.))
                    .flex()
                    .items_end()
                    .justify_center()
                    .when(behind > 0., |el| el.opacity(behind).child(self.to_end(cx))),
            )
    }
}

pub(super) fn reply_excerpt(source: &str) -> StyledText {
    use markdown::mdast::Node;

    fn append(node: &Node, text: &mut String, strong: &mut Vec<std::ops::Range<usize>>) {
        if matches!(node, Node::Paragraph(_) | Node::Heading(_) | Node::Code(_)) && !text.is_empty()
        {
            text.push(' ');
        }
        if matches!(node, Node::Strong(_) | Node::Heading(_)) {
            let start = text.len();
            text.push_str(&node.to_string().replace('\n', " "));
            strong.push(start..text.len());
        } else if let Some(children) = node.children() {
            for child in children {
                append(child, text, strong);
            }
        } else if matches!(node, Node::Break(_)) {
            text.push(' ');
        } else {
            text.push_str(&node.to_string().replace('\n', " "));
        }
    }

    let prefix: String = source.chars().take(512).collect();
    let Ok(root) = markdown::to_mdast(&prefix, &Default::default()) else {
        return StyledText::new(prefix);
    };
    let mut text = String::new();
    let mut strong = Vec::new();
    append(&root, &mut text, &mut strong);
    StyledText::new(text).with_highlights(strong.into_iter().map(|range| {
        (
            range,
            HighlightStyle {
                font_weight: Some(FontWeight::BOLD),
                ..Default::default()
            },
        )
    }))
}

fn preview_card(turn: &Turn, busy: bool) -> Div {
    let response = turn.summary.as_deref().unwrap_or(&turn.partial);
    let excerpt = if response.trim().is_empty() {
        StyledText::new(if turn.summary.is_some() {
            turn.without_text().to_owned()
        } else if busy {
            "Working…".into()
        } else {
            "Awaiting a reply.".into()
        })
    } else {
        reply_excerpt(response)
    };
    div()
        .flex_none()
        .flex()
        .flex_col()
        .gap(px(5.))
        .px(px(12.))
        .py(px(12.))
        .bg(rgb(view::HOVER))
        .border_1()
        .border_color(rgb(view::LINE))
        .rounded(px(15.))
        .shadow_md()
        .text_size(px(14.))
        .line_height(px(24.))
        .child(
            div()
                .truncate()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(rgb(view::TEXT))
                .child(super::transcript::preview(&turn.prompt)),
        )
        .child(
            div()
                .line_clamp(3)
                .text_ellipsis()
                .text_color(rgb(view::MUTED))
                .child(excerpt),
        )
}
