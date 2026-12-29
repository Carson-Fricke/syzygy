use super::*;

fn text(value: &Value) -> String {
    value
        .as_str()
        .map(String::from)
        .unwrap_or_else(|| serde_json::to_string_pretty(value).unwrap_or_default())
}
impl Desktop {
    pub(super) fn attempt_detail(
        &self,
        id: Id,
        g: &WorkflowGraph,
        a: &Attempt,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let mut details = stack().gap_1();
        if let Some(route) = &a.route {
            details = details.child(label(
                format!("Route · {}", route_name(g, &a.phase, route)),
                DONE,
            ))
        }
        for question in g.questions.iter().filter(|q| q.attempt_id == a.attempt_id) {
            details = details.child(label(question.question.clone(), WAIT));
            if let Some(reason) = &question.reason {
                details = details.child(label(reason.clone(), MUTED))
            }
            if let Some(answer) = &question.answer {
                details = details.child(label(answer.clone(), TEXT))
            }
        }
        let report = if a.report.is_null() {
            &a.output
        } else {
            &a.report
        };
        if let Some(md) = report.as_str() {
            details = details.child(self.workflow_report(id, a, md, window, cx))
        } else if !report.is_null() {
            details = details.child(div().text_sm().child(text(report)))
        }
        details
    }
    fn seek_run(&mut self, id: Id, at: Option<u64>, cx: &mut Context<Self>) {
        let tab = self.tabs.get_mut(&id).unwrap();
        let run = self.chats[tab.page.index].id.clone();
        tab.graph.at = at;
        tab.graph.timeline = false;
        tab.graph.pick = None;
        tab.graph.snapshot = None;
        tab.graph.error = None;
        cx.notify();
        let Some(position) = at else { return };
        let store = self.store.clone();
        let task = cx.background_executor().spawn(async move {
            store
                .engine()
                .workflow_graph(&run, Some(position))
                .map_err(|e| e.to_string())
        });
        cx.spawn(async move |this, cx| {
            let data = task.await;
            let _ = this.update(cx, |this, cx| {
                if let Some(tab) = this.tabs.get_mut(&id)
                    && tab.graph.at == Some(position)
                {
                    match data {
                        Ok(g) => tab.graph.snapshot = Some(g),
                        Err(e) => tab.graph.error = Some(e),
                    }
                    cx.notify()
                }
            });
        })
        .detach()
    }
    pub(super) fn history_button(
        &self,
        id: Id,
        pos: Option<u64>,
        title: String,
        cx: &mut Context<Self>,
    ) -> Button {
        Button::new(SharedString::from(format!("seek-{id}-{pos:?}-{title}")))
            .ghost()
            .xsmall()
            .label(title)
            .on_click(cx.listener(move |this, _, _, cx| this.seek_run(id, pos, cx)))
    }
    fn jump(&self, id: Id, pick: Pick, title: String, cx: &mut Context<Self>) -> Button {
        Button::new(SharedString::from(format!("pick-{id}-{pick:?}")))
            .ghost()
            .xsmall()
            .label(title)
            .on_click(cx.listener(move |this, _, _, cx| {
                this.tabs.get_mut(&id).unwrap().graph.pick = Some(pick.clone());
                cx.notify()
            }))
    }
    fn conversation_link(&self, who: &str, title: String, cx: &mut Context<Self>) -> Div {
        row()
            .debug_selector(|| format!("workflow-chat-{title}"))
            .child(
                Button::new(SharedString::from(format!("conversation-{who}-{title}")))
                    .ghost()
                    .small()
                    .icon(IconName::Bot)
                    .tooltip("Open chat · Shift-click to open beside")
                    .label(title)
                    .on_click(cx.listener(Self::conversation_click(who))),
            )
    }
    pub(super) fn inspector(
        &self,
        id: Id,
        g: &WorkflowGraph,
        live: &WorkflowGraph,
        counts: PhaseCounts,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let tab = &self.tabs[&id];
        let v = &tab.graph;
        let mut body = stack()
            .gap_2()
            .rounded_lg()
            .border_1()
            .border_color(rgb(0x38383f))
            .bg(rgb(0x252529))
            .px_3()
            .py_2();
        let close = Button::new("close-inspector")
            .ghost()
            .small()
            .icon(IconName::Close)
            .tooltip("Back to overview")
            .on_click(cx.listener(move |this, _, _, cx| {
                let graph = &mut this.tabs.get_mut(&id).unwrap().graph;
                graph.timeline = false;
                graph.pick = None;
                cx.notify()
            }));
        if v.timeline {
            body = body.child(
                row()
                    .justify_between()
                    .child(label("Run history", TEXT).font_weight(FontWeight::SEMIBOLD))
                    .child(close),
            );
            for e in live.history.iter().rev() {
                body = body.child(
                    row()
                        .gap_2()
                        .child(label(format!("#{}", e.position), MUTED).w(px(42.)))
                        .child(
                            div()
                                .debug_selector(|| format!("workflow-history-{}", e.position))
                                .child(
                                    self.history_button(id, Some(e.position), e.label.clone(), cx)
                                        .selected(v.at == Some(e.position)),
                                ),
                        ),
                );
            }
            return body;
        }
        if let Some(position) = v.at {
            let event = live.history.iter().rev().find(|e| e.position <= position);
            body = body.child(
                row()
                    .gap_2()
                    .child(
                        label(format!("History  ·  #{position}"), WAIT)
                            .when(v.snapshot.is_some(), |l| {
                                l.debug_selector(|| format!("workflow-snapshot-{position}"))
                            }),
                    )
                    .when_some(event, |r, e| {
                        r.child(label(e.label.clone(), TEXT).truncate())
                    }),
            );
        }
        if let Some(e) = &v.error {
            return body.child(label(e.clone(), BAD));
        }
        if v.at.is_some() && v.snapshot.is_none() {
            return body.child(label("Reading history…", MUTED));
        }
        if let Some(e) = &g.blocked {
            body = body.child(label(e.clone(), BAD))
        }
        for q in g.questions.iter().filter(|q| !q.closed) {
            body = body.child(label(q.question.clone(), WAIT));
            if let Some(reason) = &q.reason {
                body = body.child(label(reason.clone(), MUTED));
            }
            if v.at.is_none() {
                body = body.child(self.conversation_link(
                    &q.agent,
                    "Answer in conversation ↗".into(),
                    cx,
                ))
            }
        }
        let Some(pick) = &v.pick else {
            let mut overview = row()
                .gap_3()
                .flex_wrap()
                .debug_selector(|| "workflow-overview".into())
                .child(label("Run overview", TEXT).font_weight(FontWeight::SEMIBOLD));
            for (category, (count, tone, glyph)) in counts {
                overview = overview.child(
                    row()
                        .gap_1()
                        .debug_selector(|| format!("workflow-count-{category}-{count}"))
                        .child(icon(glyph, 14.).text_color(rgb(tone)))
                        .child(label(format!("{count} {}", category.to_lowercase()), tone)),
                );
            }
            body = body.child(overview);
            for active in &g.run.active {
                let name = &active.phase;
                body = body.child(
                    row()
                        .gap_2()
                        .flex_wrap()
                        .child(phase_status(g, name).badge(1.))
                        .child(self.jump(id, Pick::Phase(name.clone()), phase_name(g, name), cx))
                        .when_some(active.agent.as_ref(), |r, who| {
                            r.child(div().flex_1()).child(self.conversation_link(
                                who,
                                "Open chat ↗".into(),
                                cx,
                            ))
                        }),
                );
            }
            if g.run.active.is_empty()
                && let Some(last) = g
                    .run
                    .outcome
                    .as_ref()
                    .and_then(|o| o.get("phase")?.as_str())
                    .or_else(|| g.attempts.last().map(|a| a.phase.as_str()))
            {
                body = body.child(
                    row()
                        .gap_2()
                        .child(label("Last phase", MUTED))
                        .child(self.jump(id, Pick::Phase(last.into()), phase_name(g, last), cx)),
                );
            }
            return body;
        };
        let section = match pick {
            Pick::Phase(name) => phase_name(g, name),
            Pick::Route(..) => "Route".into(),
            Pick::Agent(..) => "Agent".into(),
            Pick::Planned(..) | Pick::Feed(..) => "Feed".into(),
            Pick::Message(..) => "Message".into(),
        };
        let mut heading = row().gap_3().flex_wrap().child(
            label(section, TEXT)
                .text_size(px(15.))
                .font_weight(FontWeight::SEMIBOLD),
        );
        if let Pick::Phase(name) = pick {
            heading = heading.child(phase_status(g, name).badge(1.));
        }
        body = body.child(row().justify_between().child(heading).child(close));
        match pick {
            Pick::Phase(name) => {
                let attempt = current_attempt(g, name);
                let field = |title| {
                    row()
                        .gap_1()
                        .flex_wrap()
                        .child(label(title, MUTED).w(px(60.)))
                };
                if let Some(s) = &g.structure
                    && let Some(node) = s.topology.get(name)
                {
                    let display = s.display.get(name);
                    if let Some(d) = display
                        && !d.description.is_empty()
                    {
                        body = body.child(label(d.description.clone(), TEXT))
                    }
                    if node.inputs.len() > 1 || node.inputs.iter().any(|p| p != "input") {
                        let mut ports = field("Inputs");
                        for port in &node.inputs {
                            let seen = received(g, name, port);
                            let title = display.and_then(|d| d.ports.get(port)).unwrap_or(port);
                            let tone = if seen { DONE } else { MUTED };
                            ports = ports.child(
                                row()
                                    .gap_1()
                                    .pr_2()
                                    .child(
                                        icon(
                                            if seen {
                                                IconName::CircleCheck
                                            } else {
                                                IconName::Dash
                                            },
                                            13.,
                                        )
                                        .text_color(rgb(tone)),
                                    )
                                    .child(label(title.clone(), tone)),
                            );
                        }
                        body = body.child(ports);
                    }
                    if !node.routes.is_empty() {
                        let mut routes = field("Routes");
                        for route in node.routes.keys() {
                            let taken = attempt.and_then(|a| a.route.as_ref()) == Some(route);
                            routes = routes.child(
                                row()
                                    .rounded_md()
                                    .bg(rgb(if taken { 0x1c4338 } else { 0x313137 }))
                                    .child(
                                        self.jump(
                                            id,
                                            Pick::Route(name.clone(), route.clone()),
                                            route_name(g, name, route),
                                            cx,
                                        )
                                        .icon(if taken {
                                            IconName::Check
                                        } else {
                                            IconName::ArrowRight
                                        }),
                                    ),
                            );
                        }
                        body = body.child(routes)
                    }
                }
                if let Some(a) = attempt {
                    let mut actions = field(if a.agent.is_some() {
                        "Agents"
                    } else {
                        "Details"
                    });
                    for m in g.agents.iter().filter(|m| m.attempt_id == a.attempt_id) {
                        actions = actions.child(
                            row()
                                .child(self.conversation_link(&m.id, format!("{} ↗", m.role), cx))
                                .child(
                                    self.jump(
                                        id,
                                        Pick::Agent(m.id.clone(), m.attempt_id.clone()),
                                        String::new(),
                                        cx,
                                    )
                                    .icon(IconName::Info)
                                    .tooltip("Agent details"),
                                ),
                        );
                    }
                    let page = attempt_page(tab.page.index, a);
                    body = body.child(
                        actions.child(div().flex_1()).child(
                            Button::new("open-phase")
                                .small()
                                .icon(IconName::BookOpen)
                                .label(if a.agent.is_some() {
                                    "View attempt"
                                } else {
                                    "View result"
                                })
                                .on_click(cx.listener(move |this, _, w, cx| {
                                    this.open_page(page.clone(), w.modifiers().shift, w, cx)
                                })),
                        ),
                    );
                } else if let Some(outcome) = &g.run.outcome
                    && outcome.get("phase").and_then(Value::as_str) == Some(name)
                {
                    body = body.child(label(text(outcome), TEXT))
                }
            }
            Pick::Route(name, route) => {
                body = body.child(
                    label(
                        format!("{}  →  {}", phase_name(g, name), route_name(g, name, route)),
                        TEXT,
                    )
                    .debug_selector(|| format!("inspecting-route-{name}-{route}")),
                );
                if let Some(targets) = g
                    .structure
                    .as_ref()
                    .and_then(|s| s.topology.get(name))
                    .and_then(|n| n.routes.get(route))
                {
                    let mut targets_row = row().gap_1().flex_wrap();
                    for t in targets {
                        targets_row = targets_row.child(self.jump(
                            id,
                            Pick::Phase(t.node.clone()),
                            format!("{} · {}", phase_name(g, &t.node), t.port),
                            cx,
                        ))
                    }
                    body = body.child(targets_row)
                }
                let mut traversals = row().gap_1().flex_wrap();
                let mut last = None;
                for a in g
                    .attempts
                    .iter()
                    .filter(|a| &a.phase == name && a.route.as_ref() == Some(route))
                {
                    last = Some(a);
                    traversals = traversals.child(self.history_button(
                        id,
                        a.completed,
                        attempt_label(a.attempt),
                        cx,
                    ))
                }
                body = body.child(traversals);
                if let Some(a) = last {
                    body = body.child(self.attempt_detail(id, g, a, window, cx))
                } else {
                    body = body.child(label("Route not taken", MUTED))
                }
            }
            Pick::Agent(agent, attempt) => {
                if let Some(m) = g
                    .agents
                    .iter()
                    .find(|a| &a.id == agent && &a.attempt_id == attempt)
                {
                    body = body.child(self.conversation_link(
                        &m.id,
                        format!("{} · Open conversation ↗", m.role),
                        cx,
                    ));
                    if let Some(owner) = &m.owner {
                        body = body.child(self.conversation_link(owner, "Owner ↗".into(), cx))
                    }
                    for s in g
                        .subscriptions
                        .iter()
                        .filter(|s| s.publisher == *m || s.reader == *m)
                    {
                        body = body.child(row().child(self.jump(
                            id,
                            Pick::Feed(s.id.clone()),
                            format!(
                                "{} → {} · {}",
                                s.publisher.role, s.reader.role, s.projection
                            ),
                            cx,
                        )));
                    }
                    for (i, msg) in g.messages.iter().enumerate().filter(|(_, msg)| {
                        &msg.attempt_id == attempt && (&msg.from == agent || &msg.to == agent)
                    }) {
                        body = body.child(row().child(self.jump(
                            id,
                            Pick::Message(i),
                            format!("{} → {}", msg.from, msg.to),
                            cx,
                        )))
                    }
                } else {
                    body = body.child(label("Agent absent at this position", MUTED))
                }
            }
            Pick::Planned(i) => {
                if let Some(f) = g.structure.as_ref().and_then(|s| s.feeds.get(*i)) {
                    let endpoint = |e: &runtime::engine::FeedEndpoint| {
                        e.participant
                            .clone()
                            .unwrap_or_else(|| phase_name(g, &e.phase))
                    };
                    body = body.child(label(
                        format!(
                            "{} → {}  ·  {}  ·  No current subscription",
                            endpoint(&f.publisher),
                            endpoint(&f.subscriber),
                            f.projection
                        ),
                        FEED,
                    ))
                }
            }
            Pick::Feed(key) => {
                let Some(s) = g.subscriptions.iter().find(|s| &s.id == key) else {
                    return body.child(label("Subscription absent at this position", MUTED));
                };
                body = body.child(label(
                    format!(
                        "{}  ·  {}  ·  {} delivered",
                        s.projection,
                        if s.closed { "Closed" } else { "Active" },
                        s.updates.len()
                    ),
                    FEED,
                ));
                let mut links = row().gap_1().flex_wrap();
                for (kind, m) in [("Publisher", &s.publisher), ("Subscriber", &s.reader)] {
                    links = links.child(self.conversation_link(
                        &m.id,
                        format!("{kind} · {} ↗", m.role),
                        cx,
                    ))
                }
                body = body.child(links);
                let mut list = stack()
                    .id("feed-updates")
                    .max_h(px(176.))
                    .overflow_y_scroll()
                    .gap_1();
                for u in s.updates.iter().rev() {
                    list = list.child(label(format!("#{}  {}", u.source_position, u.text), TEXT))
                }
                body = body.child(list)
            }
            Pick::Message(i) => {
                if let Some(m) = g.messages.get(*i) {
                    body = body.child(label("Message delivered", LIVE));
                    for (role, who) in [("From", &m.from), ("To", &m.to)] {
                        body =
                            body.child(self.conversation_link(who, format!("{role} · {who} ↗"), cx))
                    }
                }
            }
        }
        body
    }
}
