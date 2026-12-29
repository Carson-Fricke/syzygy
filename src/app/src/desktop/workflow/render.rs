use super::super::view::{BUBBLE, glyph};
use super::layout::{AGENT, HEIGHT, Plot, WIDTH};
use super::*;
use std::sync::{Arc, LazyLock};

static HISTORY: LazyLock<[Arc<Image>; 2]> = LazyLock::new(|| {
    [0xaaaab5, LIVE].map(|color| glyph("M3 4v5h5 M3.5 9A9 9 0 1 1 3 15 M12 7v5l3 2", color))
});

fn toolbar_group() -> Div {
    row()
        .flex_none()
        .p(px(2.))
        .gap(px(2.))
        .rounded_lg()
        .border_1()
        .border_color(rgb(0x39393f))
        .bg(rgb(TILE))
}

#[derive(Clone, Copy)]
enum Control {
    Out,
    In,
    Fit,
    Agents,
    Messages,
    History,
}

impl Control {
    fn apply(self, view: &mut View, z: f32) {
        match self {
            Self::Out => view.zoom_by(z, 0.8, Point::default()),
            Self::In => view.zoom_by(z, 1.25, Point::default()),
            Self::Fit => {
                view.zoom = None;
                view.pan = Point::default();
            }
            Self::Agents => {
                view.expanded = !view.expanded;
                if !view.expanded {
                    view.messages = false;
                }
            }
            Self::Messages => {
                view.messages = !view.messages;
                view.expanded |= view.messages;
            }
            Self::History => view.timeline = !view.timeline,
        }
    }

    fn button(self, id: Id, v: &View, z: f32, cx: &mut Context<Desktop>) -> Div {
        let key = self as usize;
        let active = match self {
            Self::Agents => v.expanded,
            Self::Messages => v.messages,
            Self::History => v.timeline,
            _ => false,
        };
        let button = Button::new(("graph-control", key)).ghost().small();
        let button = match self {
            Self::Out => button.icon(IconName::Minus).tooltip("Zoom out"),
            Self::In => button.icon(IconName::Plus).tooltip("Zoom in"),
            Self::Fit => button
                .label(format!("{:.0}%", z * 100.))
                .tooltip("Fit graph to view"),
            Self::Agents => button.icon(IconName::Bot).tooltip(if active {
                "Hide agents"
            } else {
                "Show agents"
            }),
            Self::Messages | Self::History => {
                let (glyphs, tip) = if matches!(self, Self::History) {
                    (
                        &HISTORY,
                        if active {
                            "Close run history"
                        } else {
                            "Run history"
                        },
                    )
                } else {
                    (
                        &BUBBLE,
                        if active {
                            "Hide messages"
                        } else {
                            "Show messages"
                        },
                    )
                };
                let image = Arc::clone(&glyphs[usize::from(active)]);
                button
                    .glyph(move |_| img(image).size(px(16.)).into_any_element())
                    .tooltip(tip)
            }
        };
        div()
            .debug_selector(|| format!("graph-control-{key}"))
            .rounded_md()
            .when(active, |el| el.bg(rgb(0x40365c)))
            .child(button.on_click(cx.listener(move |this, _, _, cx| {
                self.apply(&mut this.tabs.get_mut(&id).unwrap().graph, z);
                cx.notify()
            })))
    }
}

impl View {
    fn fit(&self, plot: &Plot<'_>) -> f32 {
        let size = self.bounds.get().size;
        (size.width / px(plot.width))
            .min(size.height / px(plot.height))
            .clamp(0.02, 1.)
    }

    /// Keep the graph point under the cursor fixed as the scale changes.
    fn zoom_by(&mut self, scale: f32, factor: f32, anchor: Point<Pixels>) {
        let scale = self.zoom.unwrap_or(scale);
        let next = (scale * factor).clamp(0.02, 3.);
        self.pan = anchor - (anchor - self.pan) * (next / scale);
        self.zoom = Some(next);
        self.drag = None;
    }
}

const BOARD: u32 = 0x1e1e21;
/// GPUI paths are in physical board coordinates after applying the viewport
/// scale. Use the final tangent for the arrow, including on a curved link.
fn connectors(
    plot: &Plot<'_>,
    z: f32,
    highlights: &std::collections::BTreeSet<Pick>,
) -> impl IntoElement {
    let links: Vec<_> = plot
        .paths()
        .map(|e| {
            (
                e.points.clone(),
                e.color,
                e.dashed,
                e.curve,
                e.arrow,
                highlights.contains(&e.pick),
            )
        })
        .collect();
    canvas(
        |_, _, _| (),
        move |bounds, _, window, _| {
            let at = |(x, y): layout::Point| bounds.origin + point(px(x * z), px(y * z));
            for (points, color, dashed, curve, arrow, hot) in links {
                if points.len() < 2 {
                    continue;
                }
                let width = px(((if hot { 2.8 } else { 1.6 }) * z).max(1.));
                let mut line = PathBuilder::stroke(width);
                if dashed {
                    line = line.dash_array(&[px(5. * z), px(4. * z)]);
                }
                line.move_to(at(points[0]));
                if curve && points.len() == 4 {
                    line.cubic_bezier_to(at(points[3]), at(points[1]), at(points[2]));
                } else {
                    for corner in points.windows(3) {
                        let [a, b, c] = [corner[0], corner[1], corner[2]];
                        let distance = |p: layout::Point| (p.0 - b.0).hypot(p.1 - b.1);
                        let radius = 11f32.min(distance(a) / 2.).min(distance(c) / 2.);
                        let inset = |p: layout::Point| {
                            let t = radius / distance(p);
                            at((b.0 + (p.0 - b.0) * t, b.1 + (p.1 - b.1) * t))
                        };
                        line.line_to(inset(a));
                        line.curve_to(inset(c), at(b));
                    }
                    line.line_to(at(*points.last().unwrap()));
                }
                if let Ok(path) = line.build() {
                    window.paint_path(path, rgb(color));
                }
                if arrow {
                    let n = points.len();
                    let (x, y) = points[n - 1];
                    let (a, b) = points[n - 2];
                    let len = (x - a).hypot(y - b);
                    let (dx, dy) = ((x - a) / len, (y - b) / len);
                    let wing = |d: f32| at((x - 8. * dx + dy * d, y - 8. * dy - dx * d));
                    let mut head = PathBuilder::fill();
                    head.move_to(at((x, y)));
                    head.line_to(wing(4.));
                    head.line_to(wing(-4.));
                    head.close();
                    if let Ok(path) = head.build() {
                        window.paint_path(path, rgb(color));
                    }
                }
            }
        },
    )
    .absolute()
    .inset_0()
    .size_full()
}

impl Desktop {
    pub(super) fn inspect(
        &mut self,
        index: usize,
        tab: Option<Id>,
        pick: Pick,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if tab.is_none() {
            self.open_page(index.into(), window.modifiers().shift, window, cx)
        }
        let id = tab.unwrap_or(self.focused);
        let view = &mut self.tabs.get_mut(&id).unwrap().graph;
        if tab.is_none() {
            view.at = None;
            view.snapshot = None
        }
        view.timeline = false;
        view.error = None;
        view.pick = Some(pick);
        cx.notify()
    }

    pub(super) fn run_card(
        &self,
        index: usize,
        pane: Option<(Id, &mut Window)>,
        column: Pixels,
        cx: &mut Context<Self>,
    ) -> Div {
        let id = pane.as_ref().map(|(id, _)| *id);
        let wf = self.chats[index].workflow.as_ref().unwrap();
        let Some(live) = wf.graph.as_ref() else {
            return label("Loading workflow…", MUTED);
        };
        let view = id.map(|id| &self.tabs[&id].graph);
        let g = view.and_then(|v| v.snapshot.as_ref()).unwrap_or(live);
        let selected = view.and_then(|v| v.pick.as_ref());
        let expanded = view.is_some_and(|v| v.expanded);
        let messages = view.is_some_and(|v| v.messages);
        let plot = Plot::new(g, expanded, messages);
        let highlights = plot.highlights(selected);
        let inline = id.is_none();
        let available = (f32::from(column) - 68.).max(140.);
        let z = match view {
            Some(v) => v.zoom.unwrap_or_else(|| v.fit(&plot)),
            None => (available / plot.width).clamp(0.55, 0.84),
        };
        let interrupted = view.is_none_or(|v| v.at.is_none())
            && g.run.state == runtime::engine::RunState::Running
            && self
                .chats
                .iter()
                .any(|c| c.id == g.run.chat && !c.busy && c.error.is_some());
        let (status, tone) = if interrupted {
            ("Interrupted", WAIT)
        } else {
            status(g)
        };
        let mut header = row().gap_2().flex_wrap().justify_between().child(
            row()
                .gap_2()
                .min_w_0()
                .child(
                    label(self.chats[index].title.clone(), TEXT)
                        .truncate()
                        .text_size(px(14.))
                        .font_weight(FontWeight::SEMIBOLD),
                )
                .child(label(format!("v{}", g.run.version), MUTED).flex_none())
                .child(
                    label(status, tone)
                        .flex_none()
                        .px_2()
                        .py(px(2.))
                        .rounded_full()
                        .bg(Hsla::from(rgb(tone)).opacity(0.12)),
                ),
        );
        if let Some(id) = id {
            let v = &self.tabs[&id].graph;
            let group = |controls: &[Control], cx: &mut Context<Self>| {
                toolbar_group()
                    .children(controls.iter().map(|control| control.button(id, v, z, cx)))
            };
            let mut tools = row()
                .gap_2()
                .flex_wrap()
                .child(group(&[Control::Out, Control::Fit, Control::In], cx))
                .child(group(
                    &[Control::Agents, Control::Messages, Control::History],
                    cx,
                ));
            if let Some(parent) = self.conversation_index(&g.run.returns_to) {
                tools = tools.child(
                    Button::new("workflow-parent")
                        .ghost()
                        .small()
                        .icon(IconName::Undo2)
                        .tooltip("Open parent chat · Shift-click to open beside")
                        .on_click(cx.listener(move |this, _, w, cx| {
                            this.open_page(parent.into(), w.modifiers().shift, w, cx)
                        })),
                );
            }
            header = header.child(tools);
            if v.at.is_some() {
                header = header.child(
                    div()
                        .debug_selector(|| "workflow-live".into())
                        .child(self.history_button(id, None, "Return to live".into(), cx)),
                )
            }
        } else {
            header = header.child(
                Button::new(("open-run", index))
                    .ghost()
                    .small()
                    .label("Open run ↗")
                    .on_click(cx.listener(move |this, _, w, cx| {
                        this.open_page(index.into(), w.modifiers().shift, w, cx)
                    })),
            )
        }
        let mut board = div()
            .when_some(id, |el, id| {
                el.debug_selector(|| format!("workflow-board-{id}"))
            })
            .relative()
            .flex_none()
            .w(px(plot.width * z))
            .h(px(plot.height * z))
            .child(connectors(&plot, z, &highlights));
        for (i, edge) in plot.paths().enumerate() {
            if edge.label.is_empty() {
                continue;
            }
            let pick = edge.pick.clone();
            let width = edge.label_width();
            board = board.child(
                label(edge.label.clone(), edge.color)
                    .id(("edge", i))
                    .absolute()
                    .top(px((edge.tag.1 - 10.) * z))
                    .left(px((edge.tag.0 - width / 2.) * z))
                    .w(px(width * z))
                    .h(px(20. * z))
                    .rounded_md()
                    .bg(rgb(if highlights.contains(&pick) {
                        0x393447
                    } else {
                        BOARD
                    }))
                    .text_center()
                    .truncate()
                    .text_size(px(11. * z))
                    .line_height(px(19. * z))
                    .cursor_pointer()
                    .hover(|s| s.bg(rgb(0x393447)))
                    .on_click(cx.listener(move |this, _, w, cx| {
                        this.inspect(index, id, pick.clone(), w, cx)
                    })),
            )
        }
        for (i, dot) in plot.dots.iter().enumerate() {
            let pick = dot.stem.pick.clone();
            let hot = highlights.contains(&pick);
            let hit = (24. * z).max(14.);
            let size = ((if hot { 13. } else { 10. }) * z).max(5.);
            let color = if dot.stem.color == DONE { DONE } else { LIVE };
            board = board.child(
                div()
                    .id(("junction", i))
                    .debug_selector(|| match &pick {
                        Pick::Route(name, route) => format!("graph-split-{name}-{route}"),
                        Pick::Phase(name) => format!("graph-join-{name}"),
                        _ => unreachable!(),
                    })
                    .absolute()
                    .left(px(dot.at.0 * z - hit / 2.))
                    .top(px(dot.at.1 * z - hit / 2.))
                    .size(px(hit))
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .rounded_full()
                    .hover(|s| s.bg(Hsla::from(rgb(color)).opacity(0.18)))
                    .child(div().size(px(size)).rounded_full().bg(rgb(color)))
                    .on_click(cx.listener(move |this, _, w, cx| {
                        this.inspect(index, id, pick.clone(), w, cx)
                    })),
            );
        }
        let mut counts = PhaseCounts::new();
        for (i, (&name, n)) in plot.nodes.iter().enumerate() {
            let state = phase_status(g, name);
            let tone = state.tone;
            if !inline && selected.is_none() {
                counts
                    .entry(state.category)
                    .or_insert_with(|| (0, tone, state.glyph.clone()))
                    .0 += 1;
            }
            let pick = Pick::Phase(name.into());
            let border = if highlights.contains(&pick) {
                TEXT
            } else if tone == MUTED {
                LINE
            } else {
                tone
            };
            let mut node = stack()
                .when_some(id, |el, id| {
                    el.debug_selector(|| format!("graph-node-{id}-{name}"))
                })
                .absolute()
                .left(px(n.x * z))
                .top(px(n.y * z))
                .w(px(WIDTH * z))
                .h(px(n.h * z))
                .border_1()
                .rounded_md()
                .border_color(rgb(border))
                .bg(rgb(state.fill()))
                .when(tone == LIVE, |node| {
                    node.child(
                        div()
                            .absolute()
                            .left_0()
                            .top(px(9. * z))
                            .h(px((HEIGHT - 18.) * z))
                            .w(px(4. * z))
                            .rounded_full()
                            .bg(rgb(LIVE)),
                    )
                });
            let title = phase_name(g, name);
            node = node.child(
                stack()
                    .id(("phase", i))
                    .when(selected == Some(&pick), |el| {
                        el.debug_selector(|| "selected-phase".into())
                    })
                    .px(px(11. * z))
                    .h(px((HEIGHT - 2.) * z))
                    .justify_center()
                    .gap(px(3. * z))
                    .hover(|s| s.bg(Hsla::from(rgb(TEXT)).opacity(0.06)))
                    .cursor_pointer()
                    .rounded_md()
                    .child(
                        label(title, if tone == MUTED { 0xc1c1c8 } else { TEXT })
                            .font_weight(FontWeight::SEMIBOLD)
                            .max_h(px(36. * z))
                            .overflow_hidden()
                            .text_size(px(13. * z))
                            .line_height(px(18. * z)),
                    )
                    .child(state.badge(z))
                    .on_click(cx.listener(move |this, _, w, cx| {
                        this.inspect(index, id, pick.clone(), w, cx)
                    })),
            );
            for (j, m) in n.members.iter().enumerate() {
                node = node.child(
                    label(
                        format!("{} {} ↗", if m.owner.is_some() { "↳" } else { "●" }, m.role),
                        FEED,
                    )
                    .id(SharedString::from(format!("member-{i}-{j}")))
                    .debug_selector(|| format!("graph-agent-{name}-{j}"))
                    .h(px(AGENT * z))
                    .px(px(9. * z))
                    .border_t_1()
                    .border_color(rgb(LINE))
                    .truncate()
                    .text_size(px(11. * z))
                    .line_height(px(AGENT * z))
                    .cursor_pointer()
                    .hover(|s| s.bg(rgb(0x303746)))
                    .on_click(cx.listener(Self::conversation_click(&m.id))),
                )
            }
            board = board.child(node)
        }
        let frame = if let Some(id) = id {
            self.graph_viewport(id, board, z, cx)
        } else {
            div()
                .id(("graph-scroll", index))
                .w_full()
                .flex_none()
                .h(px((plot.height * z).min(300.)))
                .overflow_scroll()
                .child(
                    div()
                        .flex()
                        .w(px((plot.width * z).max(available)))
                        .justify_center()
                        .child(board),
                )
        };
        let mut card = stack()
            .when(!inline, |el| el.size_full().min_h_0().overflow_hidden())
            .gap_2()
            .p_3()
            .bg(rgb(BOARD))
            .border_1()
            .rounded_lg()
            .border_color(rgb(LINE))
            .font_family(".SystemUIFont")
            .child(header.flex_none())
            .when(!inline && !plot.edges.is_empty(), |card| {
                let mut key = row()
                    .flex_none()
                    .gap_3()
                    .flex_wrap()
                    .child(label("→  Route", LIVE));
                if plot.edges.iter().any(|e| e.color == WAIT) {
                    key = key.child(label("↶  Return", WAIT))
                }
                if !plot.dots.is_empty() {
                    key = key.child(label("●  Parallel", LIVE))
                }
                if plot.edges.iter().any(|e| e.dashed) {
                    key = key.child(label("┄→  Activity", FEED))
                }
                card.child(key)
            })
            .child(frame);
        if g.structure.is_none() {
            card = card.child(label(
                "Original definition unavailable. Showing recorded phases only.",
                WAIT,
            ))
        }
        if let Some((id, window)) = pane {
            card = card.child(
                div()
                    .id(("workflow-inspector", id))
                    .debug_selector(|| format!("workflow-inspector-{id}"))
                    .max_h(relative(0.38))
                    .overflow_y_scroll()
                    .when_some(self.chats[index].error.as_ref(), |el, error| {
                        el.child(label(error.clone(), BAD))
                    })
                    .child(self.inspector(id, g, live, counts, window, cx)),
            );
        }
        card
    }

    fn graph_viewport(&self, id: Id, board: Div, z: f32, cx: &mut Context<Self>) -> Stateful<Div> {
        let view = &self.tabs[&id].graph;
        let bounds = view.bounds.clone();
        let entity = cx.entity_id();
        let pan = view.pan;
        div()
            .id(("graph", id))
            .debug_selector(|| format!("graph-{id}"))
            .relative()
            .flex_1()
            .min_h_0()
            .overflow_hidden()
            .cursor(if view.drag.is_some() {
                CursorStyle::ClosedHand
            } else {
                CursorStyle::OpenHand
            })
            .child(
                canvas(
                    move |rect, _, cx| {
                        if bounds.replace(rect).size != rect.size {
                            cx.defer(move |cx| cx.notify(entity));
                        }
                    },
                    |_, _, _, _| {},
                )
                .absolute()
                .inset_0(),
            )
            .child(
                div()
                    .absolute()
                    .size_full()
                    .left(pan.x)
                    .top(pan.y)
                    .flex()
                    .justify_center()
                    .items_center()
                    .child(board),
            )
            .on_scroll_wheel(cx.listener(move |this, e: &ScrollWheelEvent, _, cx| {
                let v = &mut this.tabs.get_mut(&id).unwrap().graph;
                let anchor = e.position - v.bounds.get().center();
                let delta = e.delta.pixel_delta(px(32.)).y;
                v.zoom_by(z, (f32::from(delta) * 0.003).exp(), anchor);
                cx.stop_propagation();
                cx.notify();
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, e: &MouseDownEvent, _, cx| {
                    let v = &mut this.tabs.get_mut(&id).unwrap().graph;
                    v.drag = Some((e.position, v.pan));
                    cx.notify();
                }),
            )
            .on_mouse_move(cx.listener(move |this, e: &MouseMoveEvent, _, cx| {
                let v = &mut this.tabs.get_mut(&id).unwrap().graph;
                if let Some((start, pan)) = v.drag {
                    if !e.dragging() {
                        v.drag = None;
                    } else if (e.position - start).magnitude() > 3. || v.pan != pan {
                        v.pan = pan + (e.position - start);
                    }
                    cx.notify();
                }
            }))
            .capture_any_mouse_up(cx.listener(move |this, e: &MouseUpEvent, _, cx| {
                let v = &mut this.tabs.get_mut(&id).unwrap().graph;
                if e.button == MouseButton::Left
                    && let Some((_, pan)) = v.drag.take()
                {
                    // Releasing a drag over a node must not activate its link.
                    if v.pan != pan {
                        cx.stop_propagation();
                    }
                    cx.notify();
                }
            }))
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(move |this, _, _, cx| {
                    if this.tabs.get_mut(&id).unwrap().graph.drag.take().is_some() {
                        cx.notify();
                    }
                }),
            )
    }
}
