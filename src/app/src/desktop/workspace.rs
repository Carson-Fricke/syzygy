//! Split groups in the desktop's existing GPUI window. Keep one GPUI identity
//! per view, even when two views refer to the same conversation.
use super::{
    layout::{Axis, Placement},
    motion::{Button, HoverExt},
    view::{HOVER, LINE, MUTED, TEXT, label, row, stack},
    *,
};
use gpui_component::{
    IconName, Sizable,
    button::ButtonVariants,
    menu::{DropdownMenu, PopupMenuItem},
};
use std::{collections::BTreeSet, time::Duration};

const ACCENT: u32 = 0xb6a8ff;
const BAR: Pixels = px(39.);
const GRIP: Pixels = px(9.);

impl Axis {
    fn coordinate(self, position: Point<Pixels>) -> Pixels {
        match self {
            Self::Across => position.x,
            Self::Down => position.y,
        }
    }

    // Keep both panes usable without locking small or nested splits at 50%.
    // Use the same bounds during layout, dragging, and window resizing.
    fn fraction(self, total: Pixels, ratio: f32) -> f32 {
        let preferred = match self {
            Self::Across => px(280.),
            Self::Down => px(175.),
        };
        let limit = (preferred / total).min(0.35);
        ratio.clamp(limit, 1. - limit)
    }
}

pub(super) enum Divider {
    Sidebar(sidebar::ResizeSidebar),
    Pane {
        axis: Axis,
        path: Vec<bool>,
        start: Pixels,
        initial: Pixels,
        total: Pixels,
    },
}

pub(super) struct Resize {
    divider: Divider,
    following: Vec<Id>,
    pending: Option<Point<Pixels>>,
}

struct Drag {
    id: Id,
    title: String,
}

/// What follows the pointer while a tab or a sidebar chat is dragged.
pub(super) struct Dragged(pub String);
impl Render for Dragged {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .px_3()
            .py_2()
            .rounded_md()
            .bg(rgb(0x373342))
            .text_color(rgb(TEXT))
            .child(self.0.clone())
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

pub(super) fn button(id: &'static str, name: IconName, hint: &'static str) -> Button {
    Button::new(id).ghost().xsmall().icon(name).tooltip(hint)
}

impl Desktop {
    pub(super) fn showing(&self, index: usize) -> bool {
        self.mounted
            .iter()
            .any(|id| !self.tabs[id].is_browser() && self.tabs[id].page.index == index)
    }

    pub(super) fn following(&self) -> Vec<Id> {
        self.mounted
            .iter()
            .filter_map(|id| {
                let t = &self.tabs[id];
                (!t.is_browser()
                    && t.following()
                    && (self.chats[t.page.index].workflow.is_none() || t.page.phase.is_some()))
                .then_some(*id)
            })
            .collect()
    }
    pub(super) fn follow(&self, ids: &[Id]) {
        for id in ids {
            if let Some(tab) = self.tabs.get(id) {
                tab.scroll_to_bottom();
            }
        }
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
                    .update_in(cx, |this, window, cx| {
                        let unknown = changed.as_ref().is_none_or(|set| {
                            set.iter()
                                .any(|key| !this.chats.iter().any(|c| c.id == *key))
                        });
                        if unknown {
                            this.discover_children(cx);
                        }
                        this.refresh_changed(changed.as_ref(), cx);
                        this.wake_changed(changed.as_ref(), window, cx);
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
        #[cfg(windows)]
        if let Some(browser) = &t.browser {
            return browser.title.clone();
        }
        if t.confirm_close {
            return "Discard draft?".into();
        }
        if let Some(p) = &t.page.phase {
            return p.attempt.map_or_else(
                || p.name.clone(),
                |n| format!("{} · {}", p.name, super::workflow::attempt_label(n)),
            );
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
            .transition(move |el, t| {
                el.bg(super::motion::mix(
                    rgb(if selected { view::SURFACE } else { 0x202124 }),
                    rgb(HOVER),
                    t,
                ))
            })
            .on_click(cx.listener(move |this, _, w, cx| this.open_tab(id, w, cx)))
            .on_drag(
                Drag {
                    id,
                    title: title.clone(),
                },
                |drag, _, _, cx| {
                    cx.stop_propagation();
                    cx.new(|_| Dragged(drag.title.clone()))
                },
            )
            .drag_over::<Drag>(|el, _, _, _| el.border_l_2().border_color(rgb(ACCENT)))
            .on_drop(cx.listener(move |this, drag: &Drag, w, cx| {
                this.dock(drag.id, id, Placement::Before, w, cx);
                cx.stop_propagation()
            }))
            .when(t.is_browser(), |el| {
                el.child(gpui_component::Icon::new(IconName::Globe).small())
            })
            .when(!t.is_browser(), |el| {
                el.child(chat.symbol(focused, t.page.phase.is_some()))
            })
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
    fn pane_presets(&self, width: Pixels, cx: &mut Context<Self>) -> Div {
        const PRESETS: [(usize, IconName, &str); 3] = [
            (1, IconName::Frame, "Single group"),
            (2, IconName::PanelRight, "Two columns"),
            (3, IconName::LayoutDashboard, "Three panes"),
        ];
        let visible = self.mounted.len();
        let tools = row().gap_1().flex_none();
        if width < px(360.) {
            let desktop = cx.weak_entity();
            return tools.debug_selector(|| "pane-menu".into()).child(
                button("layouts", IconName::LayoutDashboard, "Pane layout")
                    .dropdown_menu_with_anchor(Corner::TopRight, move |mut menu, _, _| {
                        for (n, icon, label) in PRESETS {
                            let desktop = desktop.clone();
                            menu = menu.item(
                                PopupMenuItem::new(label)
                                    .icon(icon)
                                    .checked(n == visible)
                                    .on_click(move |_, w, cx| {
                                        let _ = desktop.update(cx, |d, cx| d.preset(n, w, cx));
                                    }),
                            );
                        }
                        menu
                    }),
            );
        }
        tools
            .debug_selector(|| "pane-presets".into())
            .children(PRESETS.into_iter().map(|(n, icon, tip)| {
                Button::new(("preset", n))
                    .xsmall()
                    .ghost()
                    .icon(icon)
                    .when(n == visible, |b| b.bg(rgb(0x35343d)))
                    .tooltip(tip)
                    .on_click(cx.listener(move |this, _, w, cx| this.preset(n, w, cx)))
            }))
    }

    fn group_view(
        &self,
        tabs: &[Id],
        id: Id,
        width: Pixels,
        top_right: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let t = &self.tabs[&id];
        let view = self.chat_view(id);
        let chat = &self.chats[view.index];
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
        #[cfg(windows)]
        let browse = Some(
            button("browser", IconName::Globe, "Open browser (Ctrl+T)").on_click(cx.listener(
                move |this, _, w, cx| {
                    this.new_browser(id, w, cx);
                },
            )),
        );
        #[cfg(not(windows))]
        let browse = None::<Button>;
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
                    .children(browse)
                    .child(
                        button("across", IconName::PanelRight, "Split right").on_click(
                            cx.listener(move |this, _, w, cx| this.split(id, Axis::Across, w, cx)),
                        ),
                    )
                    .child(
                        button("down", IconName::PanelBottom, "Split down").on_click(
                            cx.listener(move |this, _, w, cx| this.split(id, Axis::Down, w, cx)),
                        ),
                    )
                    .when(top_right, |el| {
                        el.child(div().w(px(1.)).h(px(16.)).bg(rgb(LINE)).mx_1())
                            .child(self.pane_presets(width, cx))
                    }),
            );
        #[cfg(windows)]
        let browser = t.browser.as_ref().map(|pane| self.browser_pane(pane, cx));
        #[cfg(not(windows))]
        let browser = None::<Div>;
        #[cfg(windows)]
        let embedded = self.embedded_browser(id).map(|pane| {
            div()
                .debug_selector(move || format!("inline-preview-{id}"))
                .w_full()
                .h(relative(0.42))
                .max_h(px(520.))
                .min_h_0()
                .flex_none()
                .border_t_1()
                .border_color(rgb(view::LINE))
                .child(self.browser_pane(pane, cx))
        });
        #[cfg(not(windows))]
        let embedded = None::<Div>;
        let pane = if let Some(browser) = browser {
            browser
        } else if chat.workflow.is_some() {
            let pane = self.workflow_pane(id, column, window, cx);
            self.selectable_pane(pane, id, cx)
        } else if chat.loading() || (view.turns.is_empty() && chat.agent) {
            // An evicted chat can still have a draft. Do not offer starter
            // prompts that replace it while its transcript is loading.
            let message = if chat.loading() {
                "Loading chat..."
            } else {
                "No subagent messages yet."
            };
            stack()
                .flex_1()
                .items_center()
                .justify_center()
                .child(label(message, MUTED))
        } else if chat.transcript.turns.is_empty()
            && chat.transcript.runs.is_empty()
            && chat.submitted.is_none()
        {
            div()
                .size_full()
                .flex()
                .flex_col()
                .child(self.welcome(id, column, cx))
        } else {
            let pane = self.transcript(id, &view, column, cx);
            self.selectable_pane(pane, id, cx)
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
                        if !this.tabs[&id].selection.dragging {
                            this.focus_input(w, cx);
                        }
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
            .when(
                !t.is_browser() && t.page.phase.is_some() && chat.agent,
                |el| el.child(self.workflow_pane(id, column, window, cx)),
            )
            .child(pane)
            .children(embedded)
            .when(!t.is_browser() && chat.workflow.is_none(), |el| {
                el.child(self.composer(id, column, &view, window, cx))
            })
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
        top_right: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let Layout::Split { axis, ratio, a, b } = node else {
            let Layout::Group { tabs, selected } = node else {
                unreachable!()
            };
            return self.group_view(tabs, *selected, size.width, top_right, window, cx);
        };
        let horizontal = *axis == Axis::Across;
        let extent = if horizontal { size.width } else { size.height };
        let total = (extent - GRIP).max(px(1.));
        let first = total * axis.fraction(total, *ratio);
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
        // The presets affect the entire window. Keep them on the top-right tab strip.
        let first_view =
            self.render_layout(a, left, child(false), top_right && !horizontal, window, cx);
        let second_view =
            self.render_layout(b, right, child(true), top_right && horizontal, window, cx);
        // The split already knows its exact dimensions. Percentage sizing
        // here can resolve to a zero-length grip during GPUI flex layout.
        let divider = |thickness| {
            if horizontal {
                div().w(thickness).h(size.height)
            } else {
                div().h(thickness).w(size.width)
            }
        };
        let line = divider(px(1.))
            .debug_selector(|| format!("sash-line-{path:?}"))
            .flex_none()
            .bg(rgb(0x515157));
        let grip = divider(GRIP)
            .id(SharedString::from(format!("sash-{path:?}")))
            .debug_selector(|| format!("sash-{path:?}"))
            .flex_none()
            .occlude()
            .flex()
            .items_center()
            .justify_center()
            .when(horizontal, |el| el.cursor_col_resize())
            .when(!horizontal, |el| el.cursor_row_resize())
            .when(
                matches!(self.resizing.as_ref().map(|r| &r.divider),
                    Some(Divider::Pane {path: active, ..}) if active == &path),
                |e| e.bg(rgb(0x655991)),
            )
            .hover_fill(0x655991)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, e: &MouseDownEvent, _, cx| {
                    this.begin_resize(
                        Divider::Pane {
                            axis,
                            path: path.clone(),
                            start: axis.coordinate(e.position),
                            initial: first,
                            total,
                        },
                        cx,
                    );
                }),
            )
            .child(line);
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
            (window.viewport_size().height - view::HEADER_HEIGHT).max(px(1.)),
        );
        self.render_layout(&self.layout, bounds, vec![], true, window, cx)
    }

    pub(super) fn begin_resize(&mut self, divider: Divider, cx: &mut Context<Self>) {
        self.resizing = Some(Resize {
            divider,
            following: self.following(),
            pending: None,
        });
        cx.stop_propagation();
        cx.notify();
    }

    // Consume only the newest pointer sample at paint time. On mouse-up,
    // commit the exact release position even if no frame has run since press.
    pub(super) fn apply_resize(&mut self, window: &Window) {
        let Some(drag) = &mut self.resizing else {
            return;
        };
        let Some(position) = drag.pending.take() else {
            return;
        };
        match &mut drag.divider {
            Divider::Sidebar(sidebar) => {
                self.sidebar_width = Some(sidebar.width(position.x, window.viewport_size().width));
            }
            Divider::Pane {
                axis,
                path,
                start,
                initial,
                total,
            } => {
                let width = *initial + axis.coordinate(position) - *start;
                self.layout
                    .resize(path, axis.fraction(*total, width / *total));
            }
        }
        if let Some(drag) = &self.resizing {
            self.follow(&drag.following);
        }
    }

    pub(super) fn resize_overlay(
        &self,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement + use<>> {
        let drag = self.resizing.as_ref()?;
        let vertical = matches!(
            drag.divider,
            Divider::Pane {
                axis: Axis::Down,
                ..
            }
        );
        Some(
            div()
                .id("resize-overlay")
                .absolute()
                .inset_0()
                .occlude()
                .when(!vertical, |el| el.cursor_col_resize())
                .when(vertical, |el| el.cursor_row_resize())
                .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, window, cx| {
                    let Some(drag) = &mut this.resizing else {
                        return;
                    };
                    if !event.dragging() {
                        this.finish_resize(window, cx);
                    } else if drag.pending.replace(event.position).is_none() {
                        cx.notify();
                    }
                })),
        )
    }

    pub(super) fn end_resize(
        &mut self,
        event: &MouseUpEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(drag) = &mut self.resizing {
            drag.pending = Some(event.position);
            self.finish_resize(window, cx);
        }
    }

    fn finish_resize(&mut self, window: &Window, cx: &mut Context<Self>) {
        self.apply_resize(window);
        self.resizing = None;
        self.save_layout();
        cx.notify();
    }
}
