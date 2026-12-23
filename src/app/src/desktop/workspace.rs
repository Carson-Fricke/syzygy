//! Split groups in the desktop's existing GPUI window. Keep one GPUI identity
//! per view, even when two views refer to the same conversation.
use super::{
    layout::{Axis, Placement},
    view::{HOVER, LINE, MUTED, TEXT, label, row, stack},
    *,
};
use gpui_component::{
    IconName, Sizable,
    button::{Button, ButtonVariants},
};
use std::{collections::BTreeSet, time::Duration};

const ACCENT: u32 = 0xb6a8ff;
const BAR: Pixels = px(39.);
const GRIP: Pixels = px(5.);

#[derive(Clone)]
pub(super) struct Resize {
    axis: Axis,
    path: Vec<bool>,
    start: Pixels,
    initial: Pixels,
    total: Pixels,
}

#[derive(Clone)]
struct Drag {
    id: Id,
    title: String,
}
impl Render for Drag {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .px_3()
            .py_2()
            .rounded_md()
            .bg(rgb(0x373342))
            .text_color(rgb(TEXT))
            .child(self.title.clone())
    }
}

fn edge(b: Bounds<Pixels>, pt: Point<Pixels>) -> Placement {
    let x = (pt.x - b.left()) / b.size.width;
    let y = (pt.y - b.top()) / b.size.height;
    if x.min(1. - x).min(y.min(1. - y)) > 0.25 {
        Placement::InGroup
    } else if x.min(1. - x) < y.min(1. - y) {
        Placement::Edge(Axis::Across, x < 0.5)
    } else {
        Placement::Edge(Axis::Down, y < 0.5)
    }
}

fn button(id: &'static str, name: IconName, hint: &'static str) -> Button {
    Button::new(id).ghost().xsmall().icon(name).tooltip(hint)
}

impl Desktop {
    pub(super) fn showing(&self, index: usize) -> bool {
        self.mounted
            .iter()
            .any(|id| self.tabs[id].page.index == index)
    }

    pub(super) fn following(&self) -> Vec<ScrollHandle> {
        self.mounted
            .iter()
            .filter_map(|id| {
                let t = &self.tabs[id];
                (t.following()
                    && (self.chats[t.page.index].workflow.is_none() || t.page.phase.is_some()))
                .then(|| t.scroll.clone())
            })
            .collect()
    }
    /// A single feed also covers phase ledgers and changes from other workers.
    /// A local root already has an ordered output stream in worker::Request.
    pub(super) fn watch(&self, window: &mut Window, cx: &mut Context<Self>) {
        let store = self.store.clone();
        let (send, recv) = async_channel::unbounded();
        let shutdown = send.clone();
        cx.on_release(move |_, _| {
            shutdown.close();
        })
        .detach();
        let spawn = std::thread::Builder::new()
            .name("syzygy-desktop-watch".into())
            .spawn(move || {
                let engine = store.engine();
                while !send.is_closed() {
                    if let Ok(mut feed) = engine.watch() {
                        if send.send_blocking(None).is_err() {
                            return;
                        }
                        while !send.is_closed() {
                            let Ok(changed) = feed.wait(Duration::from_secs(1)) else {
                                break;
                            };
                            let ids: BTreeSet<_> = changed
                                .into_iter()
                                .filter(|c| c.workspace == engine.workspace())
                                .map(|c| c.conversation)
                                .collect();
                            if !ids.is_empty() && send.send_blocking(Some(ids)).is_err() {
                                return;
                            }
                        }
                    }
                    std::thread::sleep(Duration::from_secs(2))
                }
            });
        if let Err(e) = spawn {
            eprintln!("Desktop notifications unavailable: {e}");
            return;
        }
        cx.spawn_in(window, async move |this, cx| {
            while let Ok(first) = recv.recv().await {
                let mut changed = first;
                while let Ok(next) = recv.try_recv() {
                    if let Some(ids) = next {
                        if let Some(current) = &mut changed {
                            current.extend(ids)
                        }
                    } else {
                        changed = None
                    }
                }
                if this
                    .update(cx, |this, cx| {
                        let follow = this.following();
                        let unknown = changed.as_ref().is_none_or(|set| {
                            set.iter()
                                .any(|key| !this.chats.iter().any(|c| c.id == *key))
                        });
                        if unknown
                            && let Err(e) = sidebar::sync_children(&this.store, &mut this.chats)
                        {
                            eprintln!("Refreshing sidebar: {e}")
                        }
                        let visible: BTreeSet<_> = this
                            .mounted
                            .iter()
                            .map(|id| this.tabs[id].page.index)
                            .collect();
                        let mut redraw = unknown;
                        for (i, c) in this.chats.iter_mut().enumerate() {
                            if c.removed
                                || c.busy
                                || c.options.is_some()
                                || changed.as_ref().is_some_and(|ids| !ids.contains(&c.id))
                            {
                                continue;
                            }
                            if visible.contains(&i)
                                || c.workflow.is_some()
                                || c.agent && c.parent.is_some_and(|p| visible.contains(&p))
                            {
                                if let Err(e) = c.refresh(&this.store) {
                                    c.error = Some(e.to_string())
                                }
                                redraw = true
                            }
                        }
                        if redraw {
                            for scroll in follow {
                                scroll.scroll_to_bottom()
                            }
                            cx.notify();
                        }
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach()
    }

    fn tab_title(&self, id: Id) -> String {
        let t = &self.tabs[&id];
        if t.confirm_close {
            return "Discard draft?".into();
        }
        if let Some(p) = &t.page.phase {
            return p
                .attempt
                .map_or_else(|| p.name.clone(), |n| format!("{} · {n}", p.name));
        }
        self.chats[t.page.index].title.clone()
    }
    fn tab_button(&self, id: Id, selected: bool, cx: &mut Context<Self>) -> impl IntoElement {
        let t = &self.tabs[&id];
        let chat = &self.chats[t.page.index];
        let title = self.tab_title(id);
        let focused = self.focused == id;
        row()
            .id(("tab", id))
            .debug_selector(|| format!("tab-{id}"))
            .gap_2()
            .h_full()
            .flex_none()
            .px_2()
            .max_w(px(224.))
            .min_w(px(85.))
            .cursor_pointer()
            .bg(rgb(if selected { view::SURFACE } else { 0x202124 }))
            .border_t_2()
            .border_color(rgb(if focused {
                ACCENT
            } else if selected {
                0x55555c
            } else {
                0x202124
            }))
            .text_size(px(13.))
            .text_color(rgb(if selected { TEXT } else { MUTED }))
            .hover(|el| el.bg(rgb(HOVER)))
            .on_click(cx.listener(move |this, _, w, cx| this.open_tab(id, w, cx)))
            .on_drag(
                Drag {
                    id,
                    title: title.clone(),
                },
                |drag, _, _, cx| {
                    cx.stop_propagation();
                    cx.new(|_| drag.clone())
                },
            )
            .drag_over::<Drag>(|el, _, _, _| el.border_l_2().border_color(rgb(ACCENT)))
            .on_drop(cx.listener(move |this, drag: &Drag, w, cx| {
                this.dock(drag.id, id, Placement::Before, w, cx);
                cx.stop_propagation()
            }))
            .child(chat.symbol(focused, t.page.phase.is_some()))
            .child(div().truncate().child(title))
            .when(!t.input.read(cx).value().is_empty(), |e| {
                e.child(div().rounded_full().size(px(5.)).bg(rgb(ACCENT)))
            })
            .child(
                button(
                    "close-tab",
                    IconName::Close,
                    if t.confirm_close {
                        "Discard unsent draft and close"
                    } else {
                        "Close tab"
                    },
                )
                .on_click(cx.listener(move |this, _, w, cx| {
                    cx.stop_propagation();
                    this.close_tab(id, w, cx)
                })),
            )
    }
    fn dock(
        &mut self,
        id: Id,
        target: Id,
        how: Placement,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.drop_target = None;
        if !self.tabs.contains_key(&id) || !self.tabs.contains_key(&target) {
            return;
        }
        if id == target && matches!(how, Placement::Edge(..)) {
            // Dragging the selected tab to its own edge moves it out of a multi-tab group.
            if let Some(Layout::Group { tabs, .. }) = self.layout.group_for(target)
                && let Some(other) = tabs.iter().copied().find(|i| *i != id)
            {
                self.layout.dock(id, other, how);
            }
        } else {
            self.layout.dock(id, target, how)
        }
        self.open_tab(id, window, cx)
    }
    fn group_view(
        &self,
        tabs: &[Id],
        id: Id,
        width: Pixels,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let t = &self.tabs[&id];
        let chat = &self.chats[t.page.index];
        let column = view::column_width(width);
        let mut strip = row()
            .id(("tabs", tabs[0]))
            .h_full()
            .min_w_0()
            .flex_1()
            .overflow_x_scroll()
            .track_scroll(&t.strip)
            .on_drop(cx.listener(move |this, d: &Drag, w, cx| {
                this.dock(d.id, id, Placement::InGroup, w, cx)
            }));
        for &other in tabs {
            strip = strip
                .child(self.tab_button(other, other == id, cx))
                .child(div().h_full().w(px(1.)).flex_none().bg(rgb(LINE)))
        }
        let bar = row()
            .h(BAR)
            .w_full()
            .flex_none()
            .bg(rgb(0x202124))
            .font_family(".SystemUIFont")
            .child(strip)
            .child(
                row()
                    .gap_1()
                    .px_1()
                    .flex_none()
                    .child(
                        button("add", IconName::Plus, "New chat").on_click(cx.listener(
                            move |this, _, w, cx| {
                                this.focus_tab(id, cx);
                                this.new_chat(&NewChat, w, cx)
                            },
                        )),
                    )
                    .child(
                        button("across", IconName::PanelRight, "Split right").on_click(
                            cx.listener(move |this, _, w, cx| this.split(id, Axis::Across, w, cx)),
                        ),
                    )
                    .child(
                        button("down", IconName::PanelBottom, "Split down").on_click(
                            cx.listener(move |this, _, w, cx| this.split(id, Axis::Down, w, cx)),
                        ),
                    ),
            );
        let pane = if chat.workflow.is_some() {
            self.workflow_pane(id, column, window, cx)
        } else if chat.transcript.turns.is_empty() && chat.agent {
            stack()
                .flex_1()
                .items_center()
                .justify_center()
                .child(label("No subagent messages yet.", MUTED))
        } else if chat.transcript.turns.is_empty() && chat.transcript.runs.is_empty() {
            div()
                .size_full()
                .flex()
                .flex_col()
                .child(self.welcome(id, column, cx))
        } else {
            self.transcript(id, column, window, cx)
        };
        let body = stack()
            .id(("view", id))
            .debug_selector(|| format!("view-{id}"))
            .relative()
            .flex_1()
            .w_full()
            .min_h_0()
            .overflow_hidden()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, w, cx| {
                    if this.focused != id {
                        this.focus_tab(id, cx);
                        this.focus_input(w, cx);
                        this.save_layout()
                    }
                }),
            )
            .on_drag_move(cx.listener(move |this, d: &DragMoveEvent<Drag>, _, cx| {
                if d.bounds.contains(&d.event.position) {
                    let target = Some((id, edge(d.bounds, d.event.position)));
                    if this.drop_target != target {
                        this.drop_target = target;
                        cx.notify()
                    }
                }
            }))
            .on_drop(cx.listener(move |this, d: &Drag, w, cx| {
                let placement = this
                    .drop_target
                    .filter(|(i, _)| *i == id)
                    .map_or(Placement::InGroup, |(_, p)| p);
                this.dock(d.id, id, placement, w, cx)
            }))
            .child(pane)
            .child(self.composer(id, column, cx))
            .when(cx.has_active_drag(), |el| {
                el.when_some(self.drop_target.filter(|(i, _)| *i == id), |el, (_, p)| {
                    let zone = div()
                        .absolute()
                        .border_1()
                        .border_color(rgb(ACCENT))
                        .bg(rgba(0xa595ff32));
                    el.child(match p {
                        Placement::Edge(Axis::Across, true) => {
                            zone.left_0().top_0().h_full().w(relative(0.5))
                        }
                        Placement::Edge(Axis::Across, false) => {
                            zone.right_0().top_0().h_full().w(relative(0.5))
                        }
                        Placement::Edge(Axis::Down, true) => {
                            zone.left_0().top_0().w_full().h(relative(0.5))
                        }
                        Placement::Edge(Axis::Down, false) => {
                            zone.left_0().bottom_0().w_full().h(relative(0.5))
                        }
                        _ => zone.inset_0(),
                    })
                })
            });
        stack()
            .size_full()
            .min_w_0()
            .min_h_0()
            .overflow_hidden()
            .child(
                div()
                    .id(("group", id))
                    .size_full()
                    .flex()
                    .flex_col()
                    .child(bar)
                    .child(body),
            )
    }

    fn render_layout(
        &self,
        node: &Layout,
        size: Size<Pixels>,
        path: Vec<bool>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let Layout::Split { axis, ratio, a, b } = node else {
            let Layout::Group { tabs, selected } = node else {
                unreachable!()
            };
            return self.group_view(tabs, *selected, size.width, window, cx);
        };
        let horizontal = *axis == Axis::Across;
        let extent = if horizontal { size.width } else { size.height };
        let total = (extent - GRIP).max(px(1.));
        let first = total * *ratio;
        let child = |right: bool| {
            let mut p = path.clone();
            p.push(right);
            p
        };
        let mut left = size;
        let mut right = size;
        if horizontal {
            left.width = first;
            right.width = total - first
        } else {
            left.height = first;
            right.height = total - first
        }
        let axis = *axis;
        let first_view = self.render_layout(a, left, child(false), window, cx);
        let second_view = self.render_layout(b, right, child(true), window, cx);
        let grip = div()
            .id(SharedString::from(format!("sash-{path:?}")))
            .debug_selector(|| format!("sash-{path:?}"))
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .when(horizontal, |el| el.w(GRIP).h_full().cursor_col_resize())
            .when(!horizontal, |el| el.h(GRIP).w_full().cursor_row_resize())
            .hover(|e| e.bg(rgb(0x655991)))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, e: &MouseDownEvent, _, cx| {
                    this.resizing = Some(Resize {
                        axis,
                        path: path.clone(),
                        start: if horizontal {
                            e.position.x
                        } else {
                            e.position.y
                        },
                        initial: first,
                        total,
                    });
                    cx.notify()
                }),
            )
            .child(
                div()
                    .bg(rgb(0x44454b))
                    .when(horizontal, |e| e.h_full().w(px(1.)))
                    .when(!horizontal, |e| e.w_full().h(px(1.))),
            );
        (if horizontal { row() } else { stack() })
            .size_full()
            .overflow_hidden()
            .child(
                div()
                    .flex_none()
                    .w(left.width)
                    .h(left.height)
                    .child(first_view),
            )
            .child(grip)
            .child(
                div()
                    .flex_none()
                    .w(right.width)
                    .h(right.height)
                    .child(second_view),
            )
    }

    pub(super) fn workspace_view(
        &self,
        width: Pixels,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let bounds = size(
            width,
            (window.viewport_size().height - view::HEADER_HEIGHT - view::STATUS_HEIGHT).max(px(1.)),
        );
        let mut area = div().size_full().relative().child(self.render_layout(
            &self.layout,
            bounds,
            vec![],
            window,
            cx,
        ));
        if let Some(resize) = &self.resizing {
            area = area.child(
                div()
                    .id("resize-pane")
                    .absolute()
                    .inset_0()
                    .occlude()
                    .when(resize.axis == Axis::Across, |e| e.cursor_col_resize())
                    .when(resize.axis == Axis::Down, |e| e.cursor_row_resize())
                    .on_mouse_move(cx.listener(|this, e: &MouseMoveEvent, _, cx| {
                        if !e.dragging() {
                            this.resizing = None;
                            this.save_layout();
                            cx.notify();
                            return;
                        }
                        if let Some(r) = &this.resizing {
                            let d = if r.axis == Axis::Across {
                                e.position.x
                            } else {
                                e.position.y
                            };
                            let limit = ((if r.axis == Axis::Across {
                                px(280.)
                            } else {
                                px(175.)
                            }) / r.total)
                                .min(0.49);
                            this.layout.resize(
                                &r.path,
                                ((r.initial + d - r.start) / r.total).clamp(limit, 1. - limit),
                            );
                            cx.notify();
                        }
                    }))
                    .on_mouse_up(MouseButton::Left, cx.listener(Self::end_drag))
                    .on_mouse_up_out(MouseButton::Left, cx.listener(Self::end_drag)),
            )
        }
        area
    }
    fn end_drag(&mut self, _: &MouseUpEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.resizing = None;
        self.save_layout();
        cx.notify()
    }
}
