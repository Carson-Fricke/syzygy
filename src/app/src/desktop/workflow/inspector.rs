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
        let Some(i) = self.chats.iter().position(|c| c.id == who && !c.removed) else {
            return label(title, MUTED);
        };
        row().child(
            Button::new(SharedString::from(format!("conversation-{who}-{title}")))
                .ghost()
                .small()
                .label(title)
                .on_click(cx.listener(move |this, _, w, cx| {
                    this.open_page(i.into(), w.modifiers().shift, w, cx)
                })),
        )
    }
    pub(super) fn inspector(
        &self,
        id: Id,
        g: &WorkflowGraph,
        live: &WorkflowGraph,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let tab = &self.tabs[&id];
        let v = &tab.graph;
        let mut body = stack().gap_2().border_t_1().border_color(rgb(LINE)).pt_2();
        let pos = v.at.unwrap_or(live.run.cursor);
        let history = &live.history;
        let mut nav = row().gap_2().flex_wrap();
        if let Some(prev) = history.iter().rev().find(|e| e.position < pos) {
            nav = nav.child(self.history_button(id, Some(prev.position), "‹ Previous".into(), cx))
        }
        if let Some(current) = history.iter().rev().find(|e| e.position <= pos) {
            nav = nav.child(label(
                format!(
                    "{} · {}",
                    if v.at.is_none() { "Live" } else { "History" },
                    current.label
                ),
                MUTED,
            ))
        }
        if let Some(next) = history.iter().find(|e| e.position > pos) {
            nav = nav.child(self.history_button(id, Some(next.position), "Next ›".into(), cx))
        }
        body = body.child(nav);
        if v.timeline {
            let mut list = stack()
                .id("workflow-history")
                .max_h(px(172.))
                .overflow_y_scroll();
            for e in history.iter().rev() {
                list = list.child(row().child(self.history_button(
                    id,
                    Some(e.position),
                    format!("{} · {}", e.position, e.label),
                    cx,
                )))
            }
            body = body.child(list);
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
            if v.at.is_none() {
                body = body.child(self.conversation_link(
                    &q.agent,
                    "Answer in conversation ↗".into(),
                    cx,
                ))
            }
        }
        let fallback = g
            .run
            .active
            .first()
            .map(|a| Pick::Phase(a.phase.clone()))
            .or_else(|| g.attempts.last().map(|a| Pick::Phase(a.phase.clone())));
        let Some(pick) = v.pick.as_ref().or(fallback.as_ref()) else {
            return body;
        };
        match pick {
            Pick::Phase(name) => {
                let (tone, state) = phase_status(g, name);
                body = body.child(
                    label(format!("{}   ·   {state}", phase_name(g, name)), tone)
                        .text_size(px(15.)),
                );
                let attempt = g.attempt(name, None);
                if let Some(s) = &g.structure
                    && let Some(node) = s.topology.get(name)
                {
                    let display = s.display.get(name);
                    if let Some(d) = display
                        && !d.description.is_empty()
                    {
                        body = body.child(label(d.description.clone(), TEXT))
                    }
                    let pending = g.execution.as_ref().and_then(|x| x.pending.get(name));
                    let ready = g.execution.as_ref().and_then(|x| x.positions.get(name));
                    let mut ports = row().gap_2().flex_wrap();
                    for port in &node.inputs {
                        let seen = if let Some(pending) = pending {
                            pending.arrived.contains(port)
                        } else {
                            ready.is_some_and(|a| a.inputs.contains_key(port))
                                || attempt.is_some_and(|a| a.inputs.contains_key(port))
                        };
                        let title = display.and_then(|d| d.ports.get(port)).unwrap_or(port);
                        ports = ports.child(label(
                            format!("{} {title}", if seen { "✓" } else { "○" }),
                            if seen { DONE } else { MUTED },
                        ));
                    }
                    body = body.child(ports);
                    let mut routes = row().gap_1().flex_wrap();
                    for route in node.routes.keys() {
                        routes = routes.child(self.jump(
                            id,
                            Pick::Route(name.clone(), route.clone()),
                            route_name(g, name, route),
                            cx,
                        ))
                    }
                    body = body.child(routes)
                }
                if let Some(a) = attempt {
                    let mut actions = row().gap_1().flex_wrap();
                    for m in g.agents.iter().filter(|m| m.attempt_id == a.attempt_id) {
                        actions = actions.child(self.jump(
                            id,
                            Pick::Agent(m.id.clone(), m.attempt_id.clone()),
                            m.role.clone(),
                            cx,
                        ));
                    }
                    let page = Page {
                        index: tab.page.index,
                        phase: Some(PhaseView {
                            name: name.clone(),
                            attempt: v.at.map(|_| a.attempt),
                        }),
                    };
                    body = body
                        .child(
                            actions.child(
                                Button::new("open-phase")
                                    .ghost()
                                    .small()
                                    .label("Phase history ↗")
                                    .on_click(cx.listener(move |this, _, w, cx| {
                                        this.open_page(page.clone(), w.modifiers().shift, w, cx)
                                    })),
                            ),
                        )
                        .child(self.attempt_detail(id, g, a, window, cx));
                } else if let Some(outcome) = &g.run.outcome
                    && outcome.get("phase").and_then(Value::as_str) == Some(name)
                {
                    body = body.child(label(text(outcome), TEXT))
                }
            }
            Pick::Route(name, route) => {
                body = body.child(label(
                    format!("{}  →  {}", phase_name(g, name), route_name(g, name, route)),
                    TEXT,
                ));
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
                        format!("Attempt #{}", a.attempt),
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
                    links = links.child(self.jump(
                        id,
                        Pick::Agent(m.id.clone(), m.attempt_id.clone()),
                        format!("{kind} · {}", m.role),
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
