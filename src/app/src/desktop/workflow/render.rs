use super::layout::{AGENT, HEIGHT, Plot, WIDTH};
use super::*;

/// Line segments share a single paint pass. Interactive labels and nodes
/// remain normal GPUI controls with the same identities in both sizes.
fn connectors(plot: &Plot<'_>, z: f32, selection: Option<&Pick>) -> impl IntoElement {
    let mut lines = Vec::new();
    for edge in &plot.edges {
        let thickness = if Some(&edge.pick) == selection {
            3.
        } else {
            1.5
        };
        for segment in edge.points.windows(2) {
            let (ax, ay) = segment[0];
            let (bx, by) = segment[1];
            let len = (bx - ax).abs() + (by - ay).abs();
            let mut t = 0.;
            while t < len {
                let size = if edge.dashed { (len - t).min(5.) } else { len };
                let (x, y, w, h) = if ax == bx {
                    (ax, ay.min(by) + t, thickness, size)
                } else {
                    (ax.min(bx) + t, ay, size, thickness)
                };
                lines.push((x, y, w, h, edge.color));
                t += size + 4.;
            }
        }
        let n = edge.points.len();
        let (x, y) = edge.points[n - 1];
        let (x0, y0) = edge.points[n - 2];
        let dx = (x - x0).signum();
        let dy = (y - y0).signum();
        for i in 0..6 {
            let p = i as f32;
            let (x, y, w, h) = if x == x0 {
                (x - p / 2., y - p * dy, 2. + p, 1.5)
            } else {
                (x - p * dx, y - p / 2., 1.5, 2. + p)
            };
            lines.push((x, y, w, h, edge.color));
        }
    }
    canvas(
        |_, _, _| (),
        move |bounds, _, window, _| {
            for (x, y, w, h, color) in lines {
                window.paint_quad(fill(
                    Bounds::new(
                        bounds.origin + point(px(x * z), px(y * z)),
                        size(px((w * z).max(1.)), px((h * z).max(1.))),
                    ),
                    rgb(color),
                ));
            }
        },
    )
    .absolute()
    .top_0()
    .left_0()
    .size_full()
}

impl Desktop {
    fn inspect(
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
        let inline = id.is_none();
        let available = (f32::from(column) - if inline { 68. } else { 30. }).max(140.);
        let fit = (available / plot.width).min(if inline { 0.84 } else { 1. });
        let fit_all = fit.min(510. / plot.height.max(1.)).max(0.02);
        let z = view.and_then(|v| v.zoom).unwrap_or(fit.max(0.55));
        let mut header = row()
            .gap_2()
            .flex_wrap()
            .child(label(self.chats[index].title.clone(), TEXT).font_weight(FontWeight::SEMIBOLD))
            .child(label(
                status(g),
                if g.questions.iter().any(|q| !q.closed) {
                    WAIT
                } else {
                    LIVE
                },
            ))
            .child(label(
                format!("v{}  ·  {} active", g.run.version, g.run.active.len()),
                MUTED,
            ));
        if let Some(id) = id {
            let v = &self.tabs[&id].graph;
            for (key, title) in [
                "−",
                "+",
                "Fit",
                if expanded { "Hide agents" } else { "Agents" },
                if messages {
                    "Hide messages"
                } else {
                    "Messages"
                },
                "History",
            ]
            .iter()
            .enumerate()
            {
                header = header.child(
                    Button::new(("graph-control", key))
                        .ghost()
                        .xsmall()
                        .label(*title)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            let v = &mut this.tabs.get_mut(&id).unwrap().graph;
                            match key {
                                0 => v.zoom = Some((z / 1.25).max(0.35)),
                                1 => v.zoom = Some((z * 1.25).min(2.)),
                                2 => {
                                    v.zoom = Some(fit_all);
                                    v.pan.set_offset(Point::default())
                                }
                                3 => v.expanded = !v.expanded,
                                4 => {
                                    v.messages = !v.messages;
                                    if v.messages {
                                        v.expanded = true
                                    }
                                }
                                _ => v.timeline = !v.timeline,
                            }
                            cx.notify()
                        })),
                )
            }
            if let Some(parent) = self.chats.iter().position(|c| c.id == g.run.returns_to) {
                header = header.child(
                    Button::new("workflow-parent")
                        .ghost()
                        .xsmall()
                        .label("Parent")
                        .on_click(cx.listener(move |this, _, w, cx| {
                            this.open_page(parent.into(), w.modifiers().shift, w, cx)
                        })),
                )
            }
            if v.at.is_some() {
                header = header.child(self.history_button(id, None, "Return to live".into(), cx))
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
            .relative()
            .flex_none()
            .w(px(plot.width * z))
            .h(px(plot.height * z))
            .child(connectors(&plot, z, selected));
        for (i, edge) in plot.edges.iter().enumerate() {
            if edge.label.is_empty() {
                continue;
            }
            let pick = edge.pick.clone();
            let width = if edge.dashed { 78. } else { 112. };
            board = board.child(
                label(edge.label.clone(), edge.color)
                    .id(("edge", i))
                    .absolute()
                    .top(px((edge.tag.1 - 10.) * z))
                    .left(px((edge.tag.0 - width / 2.) * z))
                    .w(px(width * z))
                    .h(px(20. * z))
                    .rounded_md()
                    .bg(rgb(if selected == Some(&pick) {
                        0x393447
                    } else {
                        0x1e1e21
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
        for (i, (&name, n)) in plot.nodes.iter().enumerate() {
            let (tone, state) = phase_status(g, name);
            let pick = Pick::Phase(name.into());
            let border = if selected == Some(&pick) {
                TEXT
            } else if tone == MUTED {
                LINE
            } else {
                tone
            };
            let mut node = stack()
                .absolute()
                .left(px(n.x * z))
                .top(px(n.y * z))
                .w(px(WIDTH * z))
                .h(px(n.h * z))
                .border_1()
                .rounded_md()
                .border_color(rgb(border))
                .bg(rgb(if tone == LIVE { 0x302d3e } else { TILE }));
            let title = phase_name(g, name);
            node = node.child(
                stack()
                    .id(("phase", i))
                    .px(px(11. * z))
                    .h(px((HEIGHT - 2.) * z))
                    .justify_center()
                    .hover(|s| s.bg(rgb(0x37353e)))
                    .cursor_pointer()
                    .rounded_md()
                    .child(
                        label(title, TEXT)
                            .truncate()
                            .text_size(px(13. * z))
                            .line_height(px(18. * z)),
                    )
                    .child(
                        label(state, tone)
                            .truncate()
                            .text_size(px(11. * z))
                            .line_height(px(16. * z)),
                    )
                    .on_click(cx.listener(move |this, _, w, cx| {
                        this.inspect(index, id, pick.clone(), w, cx)
                    })),
            );
            for (j, m) in n.members.iter().enumerate() {
                let pick = Pick::Agent(m.id.clone(), m.attempt_id.clone());
                node = node.child(
                    label(
                        format!("{} {}", if m.owner.is_some() { "↳" } else { "●" }, m.role),
                        FEED,
                    )
                    .id(SharedString::from(format!("member-{i}-{j}")))
                    .h(px(AGENT * z))
                    .px(px(9. * z))
                    .border_t_1()
                    .border_color(rgb(LINE))
                    .truncate()
                    .text_size(px(11. * z))
                    .line_height(px(AGENT * z))
                    .cursor_pointer()
                    .hover(|s| s.bg(rgb(0x303746)))
                    .on_click(cx.listener(move |this, _, w, cx| {
                        this.inspect(index, id, pick.clone(), w, cx)
                    })),
                )
            }
            board = board.child(node)
        }
        let height = (plot.height * z).min(if inline { 300. } else { 510. });
        let mut frame = div()
            .id(("graph-scroll", index))
            .w_full()
            .flex_none()
            .h(px(height))
            .overflow_scroll()
            .child(
                div()
                    .flex()
                    .w(px((plot.width * z).max(available)))
                    .justify_center()
                    .child(board),
            );
        if let Some(id) = id {
            frame = frame
                .track_scroll(&self.tabs[&id].graph.pan)
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, event: &MouseDownEvent, _, _| {
                        let v = &mut this.tabs.get_mut(&id).unwrap().graph;
                        v.drag = Some(event.position - v.pan.offset());
                    }),
                )
                .on_mouse_move(cx.listener(move |this, event: &MouseMoveEvent, _, cx| {
                    let v = &mut this.tabs.get_mut(&id).unwrap().graph;
                    if !event.dragging() {
                        v.drag = None;
                    }
                    if let Some(start) = v.drag {
                        v.pan.set_offset(event.position - start);
                        cx.notify()
                    }
                }))
                .on_mouse_up(
                    MouseButton::Left,
                    cx.listener(move |this, _, _, _| {
                        this.tabs.get_mut(&id).unwrap().graph.drag = None;
                    }),
                );
        }
        let mut card = stack()
            .gap_2()
            .p_3()
            .bg(rgb(0x1e1e21))
            .border_1()
            .rounded_lg()
            .border_color(rgb(LINE))
            .font_family(".SystemUIFont")
            .child(header)
            .child(frame);
        if g.structure.is_none() {
            card = card.child(label(
                "Original definition unavailable. Showing recorded phases only.",
                WAIT,
            ))
        }
        if let Some((id, window)) = pane {
            card = card.child(self.inspector(id, g, live, window, cx))
        }
        card
    }
}
