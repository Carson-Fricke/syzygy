//! One read model per workflow. Cards, tabs and phase history consume the
//! same ledger, including when the executing host is a different process.
use super::{
    layout::Id,
    motion::{Button, HoverExt},
    tabs::{Page, PhaseView},
    view::{LINE, MUTED, TEXT, icon, label, row, stack},
    *,
};
use gpui_component::{IconName, Sizable, button::ButtonVariants};
use runtime::engine::{
    RunState, RunView,
    read::{Event, Fact, PhaseEvent, PhaseStep},
};

#[derive(Default)]
pub(super) struct Workflow {
    view: Option<RunView>,
    attempts: Vec<Attempt>,
    steering: Vec<String>,
    cursor: u64,
}
pub(super) struct Attempt {
    name: String,
    number: u64,
    agent: Option<String>,
    from: Option<String>,
    route: Option<String>,
    question: Option<String>,
    notes: Vec<String>,
}
pub(super) struct Changes {
    view: RunView,
    events: Vec<Event>,
}

impl Changes {
    pub(super) fn read(store: &Chats, id: &str, cursor: u64) -> Result<Self> {
        let view = store.engine().run(id)?;
        let events = store
            .engine()
            .run_events(id, Some(cursor), None)?
            .into_iter()
            .map(Event::read)
            .collect();
        Ok(Self { view, events })
    }
}

impl Workflow {
    pub(super) fn cursor(&self) -> u64 {
        self.cursor
    }

    pub(super) fn update(&mut self, Changes { view, events }: Changes) -> String {
        for entry in events {
            self.cursor = entry.position;
            match entry.fact {
                Fact::Phase(event) => self.apply(event),
                Fact::Control(control)
                    if control.action == runtime::engine::read::ControlAction::Steer =>
                {
                    if let Some(text) = control.detail["text"].as_str() {
                        self.steering.push(text.to_owned())
                    }
                }
                _ => {}
            }
        }
        let name = view.definition.clone();
        self.view = Some(view);
        name
    }
    fn apply(&mut self, event: PhaseEvent) {
        let PhaseEvent {
            phase: name,
            attempt: number,
            step,
            ..
        } = event;
        let index = self
            .attempts
            .iter()
            .position(|a| a.name == name && a.number == number)
            .unwrap_or_else(|| {
                self.attempts.push(Attempt {
                    name,
                    number,
                    agent: None,
                    from: None,
                    route: None,
                    question: None,
                    notes: vec![],
                });
                self.attempts.len() - 1
            });
        let attempt = &mut self.attempts[index];
        match step {
            PhaseStep::Entered {
                agent,
                kind,
                source,
                ..
            } => {
                attempt.agent = agent;
                attempt.from = source;
                attempt.notes.push(format!("Started {kind} phase"));
            }
            PhaseStep::Invoked => attempt.notes.push("Execution started".into()),
            PhaseStep::Asked { question, .. } => {
                attempt.question = Some(question.clone());
                attempt.notes.push(question)
            }
            PhaseStep::Completed {
                route,
                output,
                report,
                ..
            } => {
                attempt.notes.push(format!("Completed · {route}"));
                attempt.route = Some(route);
                attempt.question = None;
                for data in [report, output] {
                    if !data.is_null() {
                        let text = data.as_str().map(str::to_owned).unwrap_or_else(|| {
                            serde_json::to_string_pretty(&data).unwrap_or_default()
                        });
                        if !attempt.notes.contains(&text) {
                            attempt.notes.push(text)
                        }
                    }
                }
            }
            PhaseStep::Other { name } => attempt.notes.push(name),
        }
    }
    fn selected(&self, phase: &PhaseView) -> Option<&Attempt> {
        self.attempts
            .iter()
            .rev()
            .find(|a| a.name == phase.name && phase.attempt.is_none_or(|n| n == a.number))
    }
    fn open(&self) -> bool {
        self.view.as_ref().is_some_and(|v| {
            matches!(
                v.state,
                RunState::Queued | RunState::Running | RunState::Stopped | RunState::Blocked
            )
        })
    }
    pub fn status(&self) -> &str {
        self.view.as_ref().map_or("Loading", |v| v.state.as_str())
    }
    pub fn phases(&self) -> Vec<&str> {
        let mut names = vec![];
        for name in self.attempts.iter().map(|a| a.name.as_str()).chain(
            self.view
                .iter()
                .flat_map(|v| v.active.iter().map(|a| a.phase.as_str())),
        ) {
            if !names.contains(&name) {
                names.push(name)
            }
        }
        names
    }
    pub fn phase_status(&self, name: &str) -> (u32, String) {
        let Some(a) = self.attempts.iter().rev().find(|a| a.name == name) else {
            return (MUTED, "Queued".into());
        };
        if a.question.is_some() {
            (0xe9bc79, "Needs input".into())
        } else if a.route.is_some() {
            (
                0x80d1ae,
                if a.number == 1 {
                    "Complete".into()
                } else {
                    format!("Complete ×{}", a.number)
                },
            )
        } else if self
            .view
            .as_ref()
            .is_some_and(|v| !matches!(v.state, RunState::Running | RunState::Queued))
        {
            (0xe9bc79, self.status().to_owned())
        } else {
            (0xb6a8ff, format!("Attempt {}", a.number))
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum Destination {
    Chat(usize),
    Agent(usize),
    Run(usize),
    Parent(usize, String),
}
impl Destination {
    pub fn label(&self) -> Option<String> {
        match self {
            Self::Chat(_) => None,
            Self::Agent(_) => Some("Message agent".into()),
            Self::Run(_) => Some("Steer workflow".into()),
            Self::Parent(_, name) => Some(format!("Ask parent about {name}")),
        }
    }
}

impl Desktop {
    pub(super) fn inline_runs(
        &self,
        index: usize,
        turn: usize,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        self.chats[index]
            .transcript
            .runs
            .iter()
            .filter_map(|(at, run)| {
                if *at != turn {
                    return None;
                }
                let j = self
                    .chats
                    .iter()
                    .position(|c| c.id == *run && c.workflow.is_some() && !c.removed)?;
                Some(
                    div()
                        .id(("inline-run", j))
                        .child(self.run_card(j, true, cx))
                        .into_any_element(),
                )
            })
            .collect()
    }

    pub(super) fn phase_agent(&self, id: Id) -> Option<usize> {
        let page = &self.tabs[&id].page;
        let phase = page.phase.as_ref()?;
        let agent = self.chats[page.index]
            .workflow
            .as_ref()?
            .selected(phase)?
            .agent
            .as_ref()?;
        self.chats
            .iter()
            .position(|c| c.id == *agent && c.agent && !c.removed)
    }

    pub(super) fn destination(&self, id: Id) -> Destination {
        let page = &self.tabs[&id].page;
        let i = page.index;
        let chat = &self.chats[i];
        let mut about = chat.title.clone();
        if let Some(wf) = &chat.workflow {
            if let Some(phase) = &page.phase {
                if let Some(a) = wf.selected(phase) {
                    about = format!("{} / {} · attempt {}", chat.title, phase.name, a.number);
                    if phase.attempt.is_none()
                        && wf.open()
                        && a.route.is_none()
                        && let Some(child) = self.phase_agent(id)
                        && self.chats[child].accepts_input
                    {
                        return Destination::Agent(child);
                    }
                } else {
                    about = format!("{} / {}", chat.title, phase.name)
                }
            } else if wf.open() {
                return Destination::Run(i);
            }
        } else if !chat.agent {
            return Destination::Chat(i);
        } else if chat.accepts_input {
            return Destination::Agent(i);
        }
        let mut parent = i;
        while self.chats[parent].agent || self.chats[parent].workflow.is_some() {
            let Some(next) = self.chats[parent].parent else {
                break;
            };
            parent = next;
        }
        Destination::Parent(parent, about)
    }

    pub(super) fn run_card(&self, index: usize, inline: bool, cx: &mut Context<Self>) -> Div {
        let run = &self.chats[index];
        let wf = run.workflow.as_ref().unwrap();
        let mut header = row()
            .gap_2()
            .child(run.symbol(true, false))
            .child(label(run.title.clone(), TEXT).flex_1().truncate())
            .child(label(wf.status().to_owned(), MUTED));
        if inline {
            header = header.child(
                Button::new(("open-run", index))
                    .ghost()
                    .xsmall()
                    .label("Open run")
                    .icon(IconName::ExternalLink)
                    .on_click(cx.listener(move |this, _, w, cx| {
                        this.open_page(index.into(), w.modifiers().shift, w, cx)
                    })),
            );
        }
        let mut graph = row().gap_1().flex_wrap().py_2();
        let names = wf.phases();
        let mut transitions = vec![];
        for (i, &name) in names.iter().enumerate() {
            let page = Page {
                index,
                phase: Some(PhaseView {
                    name: name.into(),
                    attempt: None,
                }),
            };
            let (tone, status) = wf.phase_status(name);
            // Only join phases when the engine actually recorded the transition.
            let mut adjacent = false;
            for from in wf
                .attempts
                .iter()
                .filter(|a| a.name == name)
                .filter_map(|a| a.from.as_deref())
            {
                if i > 0 && names[i - 1] == from {
                    adjacent = true
                } else if !transitions.contains(&(from, name)) {
                    transitions.push((from, name));
                }
            }
            if adjacent {
                graph = graph.child(icon(IconName::ArrowRight, 13.).text_color(rgb(MUTED)))
            }
            graph = graph.child(
                stack()
                    .id(("phase", i))
                    .gap_1()
                    .items_center()
                    .min_w(px(85.))
                    .py_2()
                    .px_3()
                    .border_1()
                    .rounded_md()
                    .bg(rgb(if tone == 0xb6a8ff { 0x302d3e } else { 0x26262a }))
                    .cursor_pointer()
                    .hover_edge(if tone == 0x80d1ae { LINE } else { tone }, tone)
                    .child(label(name.to_owned(), TEXT).text_size(px(13.)))
                    .child(label(status, tone))
                    .on_click(cx.listener(move |this, _, w, cx| {
                        this.open_page(page.clone(), w.modifiers().shift, w, cx)
                    })),
            );
        }
        let mut card = stack()
            .gap_3()
            .p_3()
            .bg(rgb(0x1e1e21))
            .rounded_lg()
            .border_1()
            .border_color(rgb(LINE))
            .font_family(".SystemUIFont")
            .child(header)
            .child(graph);
        for (from, to) in transitions {
            card = card.child(
                row()
                    .gap_2()
                    .child(icon(IconName::Redo2, 14.).text_color(rgb(MUTED)))
                    .child(label(format!("{from} → {to}"), MUTED)),
            );
        }
        if !inline {
            for message in &wf.steering {
                card = card.child(label(format!("Steering · {message}"), MUTED))
            }
            if let Some(view) = &wf.view {
                card = card.child(label(
                    format!("{} · {} · revision {}", view.id, view.version, view.epoch),
                    MUTED,
                ));
            }
            for (i, a) in wf.attempts.iter().enumerate() {
                let page = Page {
                    index,
                    phase: Some(PhaseView {
                        name: a.name.clone(),
                        attempt: Some(a.number),
                    }),
                };
                let from = a.from.as_ref().map_or(String::new(), |s| format!("{s} → "));
                let status = a
                    .route
                    .clone()
                    .or_else(|| a.question.clone())
                    .unwrap_or_else(|| wf.status().into());
                card = card.child(
                    row()
                        .id(("attempt", i))
                        .gap_2()
                        .py_2()
                        .cursor_pointer()
                        .border_t_1()
                        .border_color(rgb(LINE))
                        .child(label(format!("{from}{} · {}", a.name, a.number), TEXT).flex_1())
                        .child(label(status, MUTED).truncate())
                        .child(icon(IconName::ChevronRight, 14.))
                        .on_click(cx.listener(move |this, _, w, cx| {
                            this.open_page(page.clone(), w.modifiers().shift, w, cx)
                        })),
                );
            }
            if let Some(data) = wf.view.as_ref().and_then(|v| v.outcome.as_ref()) {
                card = card.child(
                    div()
                        .text_size(px(13.))
                        .child(serde_json::to_string_pretty(data).unwrap_or_default()),
                )
            }
        }
        card
    }

    pub(super) fn workflow_pane(
        &self,
        id: Id,
        column: Pixels,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let tab = &self.tabs[&id];
        let page = &tab.page;
        let i = page.index;
        let wf = self.chats[i].workflow.as_ref().unwrap();
        let mut body = stack().w(column).gap_3().py_4().flex_none();
        if let Some(phase) = &page.phase {
            let mut attempts = row().gap_1().flex_wrap().child(
                Button::new("owner")
                    .ghost()
                    .small()
                    .label("Open run")
                    .on_click(cx.listener(move |this, _, w, cx| this.select(i, w, cx))),
            );
            for pick in std::iter::once(None).chain(
                wf.attempts
                    .iter()
                    .filter(|a| a.name == phase.name)
                    .map(|a| Some(a.number)),
            ) {
                let text = pick.map_or_else(|| "Latest".into(), |n| format!("Attempt {n}"));
                attempts = attempts.child(
                    Button::new(SharedString::from(text.clone()))
                        .small()
                        .when(phase.attempt != pick, |b| b.ghost())
                        .label(text)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            let t = this.tabs.get_mut(&id).unwrap();
                            t.page.phase.as_mut().unwrap().attempt = pick;
                            t.disclosed.clear();
                            t.tool_details.clear();
                            t.scroll.set_offset(Point::default());
                            this.load_page(id, cx);
                            this.save_layout();
                            cx.notify()
                        })),
                );
            }
            body = body.child(attempts);
            if let Some(a) = wf.selected(phase) {
                body = body.child(
                    label(format!("{} · attempt {}", a.name, a.number), TEXT).text_size(px(18.)),
                );
                for line in &a.notes {
                    body = body.child(div().child(line.clone()))
                }
                if let Some(j) = self.phase_agent(id) {
                    body = body.child(
                        Button::new("phase-agent")
                            .small()
                            .label("Open agent conversation")
                            .on_click(cx.listener(move |this, _, w, cx| {
                                this.open_page(j.into(), w.modifiers().shift, w, cx)
                            })),
                    );
                    // An executor can be reused. Only show turns from this assignment.
                    for (k, turn) in self.chats[j].transcript.turns.iter().enumerate() {
                        if turn.assignment.as_ref().is_some_and(|b| {
                            b.run == self.chats[i].id && b.phase == a.name && b.attempt == a.number
                        }) {
                            body = body.child(self.turn(id, j, k, column, window, cx))
                        }
                    }
                }
            } else {
                body = body.child(label("Waiting for phase entry", MUTED))
            }
        } else {
            body = body.child(self.run_card(i, false, cx))
        }
        div().flex_1().min_h_0().child(
            stack()
                .id("workflow-view")
                .size_full()
                .items_center()
                .overflow_y_scroll()
                .track_scroll(&tab.scroll)
                .child(body),
        )
    }
}
