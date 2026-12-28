//! Both the inline card and run tab consume the engine's versioned graph.
mod inspector;
mod layout;
mod render;
use super::{
    layout::Id,
    motion::Button,
    tabs::{Page, PhaseView},
    view::{LINE, MUTED, TEXT, label, row, stack},
    *,
};
use gpui_component::{Sizable, button::ButtonVariants};
use runtime::engine::{Attempt, PhaseState, RunState, WorkflowGraph};

use layout::Pick;

const LIVE: u32 = 0xb6a8ff;
const DONE: u32 = 0x80d1ae;
const FEED: u32 = 0x78bfff;
const WAIT: u32 = 0xe9bc79;
const BAD: u32 = 0xfa888c;
const TILE: u32 = 0x26262a;

#[derive(Default)]
pub(super) struct Workflow {
    graph: Option<WorkflowGraph>,
}
#[derive(Default)]
pub(super) struct View {
    at: Option<u64>,
    snapshot: Option<WorkflowGraph>,
    pick: Option<Pick>,
    zoom: Option<f32>,
    expanded: bool,
    messages: bool,
    timeline: bool,
    error: Option<String>,
    pan: ScrollHandle,
    drag: Option<Point<Pixels>>,
}
impl Workflow {
    pub(super) fn cursor(&self) -> u64 {
        self.graph.as_ref().map_or(0, |g| g.run.cursor)
    }
    pub(super) fn update(&mut self, g: WorkflowGraph) -> String {
        let title = g
            .structure
            .as_ref()
            .map_or_else(|| g.run.definition.clone(), |s| s.title.clone());
        self.graph = Some(g);
        title
    }
    fn selected(&self, p: &PhaseView) -> Option<&Attempt> {
        self.graph.as_ref()?.attempt(&p.name, p.attempt)
    }
    fn open(&self) -> bool {
        self.graph.as_ref().is_some_and(|g| {
            matches!(
                g.run.state,
                RunState::Queued | RunState::Running | RunState::Stopped | RunState::Blocked
            )
        })
    }
    pub fn status(&self) -> &str {
        self.graph.as_ref().map_or("Loading", status)
    }
    pub fn phases(&self) -> Vec<&str> {
        self.graph
            .as_ref()
            .map(WorkflowGraph::phase_names)
            .unwrap_or_default()
    }
    pub fn phase_status(&self, name: &str) -> (u32, String) {
        self.graph
            .as_ref()
            .map_or((MUTED, "Loading".into()), |g| phase_status(g, name))
    }
}
fn status(g: &WorkflowGraph) -> &'static str {
    if g.questions.iter().any(|q| !q.closed) {
        "Needs input"
    } else {
        g.run.state.as_str()
    }
}
fn phase_status(g: &WorkflowGraph, name: &str) -> (u32, String) {
    use PhaseState::*;
    let (tone, text) = match g.state(name) {
        Pending => (MUTED, "Pending"),
        Ready => (LIVE, "Ready"),
        Running => (LIVE, "Running"),
        NeedsInput => (WAIT, "Needs input"),
        Blocked => (BAD, "Blocked"),
        Stopped => (WAIT, "Stopped"),
        Complete => (DONE, "Complete"),
        Skipped => (MUTED, "Skipped"),
        Failed => (BAD, "Failed"),
        Cancelled => (MUTED, "Cancelled"),
        Waiting { received, required } => return (WAIT, format!("{received}/{required} inputs")),
    };
    let n = g
        .run
        .active
        .iter()
        .find(|a| a.phase == name)
        .map(|a| a.attempt)
        .or_else(|| g.attempt(name, None).map(|a| a.attempt))
        .unwrap_or(0);
    (
        tone,
        if n > 1 {
            format!("{text} · #{n}")
        } else {
            text.into()
        },
    )
}
fn phase_name(g: &WorkflowGraph, name: &str) -> String {
    g.structure
        .as_ref()
        .and_then(|s| s.display.get(name))
        .map(|p| p.label.clone())
        .filter(|l| !l.is_empty())
        .unwrap_or_else(|| name.into())
}
fn route_name(g: &WorkflowGraph, name: &str, route: &str) -> String {
    g.structure
        .as_ref()
        .and_then(|s| s.display.get(name))
        .and_then(|p| p.routes.get(route))
        .cloned()
        .unwrap_or_else(|| route.into())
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
        column: Pixels,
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
                        .child(self.run_card(j, None, column, cx))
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
                    about = format!("{} / {} · attempt {}", chat.title, phase.name, a.attempt);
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
            } else if wf.open() && self.tabs[&id].graph.at.is_none() {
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
            let Some(graph) = wf.graph.as_ref() else {
                return label("Loading workflow", MUTED);
            };
            let mut attempts = row().gap_1().flex_wrap().child(
                Button::new("owner")
                    .ghost()
                    .small()
                    .label("Open run")
                    .on_click(cx.listener(move |this, _, w, cx| this.select(i, w, cx))),
            );
            for pick in std::iter::once(None).chain(
                graph
                    .attempts
                    .iter()
                    .filter(|a| a.phase == phase.name)
                    .map(|a| Some(a.attempt)),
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
                    label(format!("{} · attempt {}", a.phase, a.attempt), TEXT).text_size(px(18.)),
                );
                body = body.child(self.attempt_detail(id, graph, a, window, cx));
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
                            b.run == self.chats[i].id
                                && b.phase == a.phase
                                && b.attempt == a.attempt
                        }) {
                            body = body.child(self.turn(id, j, k, column, window, cx))
                        }
                    }
                }
            } else {
                body = body.child(label("Waiting for phase entry", MUTED))
            }
        } else {
            body = body.child(self.run_card(i, Some((id, window)), column, cx))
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
