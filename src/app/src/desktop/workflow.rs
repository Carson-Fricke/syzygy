//! Both the inline card and run tab consume the engine's versioned graph.
mod inspector;
mod layout;
mod render;
use super::{
    layout::Id,
    motion::Button,
    tabs::{Page, PhaseView},
    view::{LINE, MUTED, TEXT, icon, label, row, stack},
    *,
};
use gpui_component::{IconName, Selectable, Sizable, button::ButtonVariants};
use runtime::engine::{Attempt, PhaseState, WorkflowGraph};

use layout::Pick;

const LIVE: u32 = 0xb6a8ff;
const DONE: u32 = 0x80d1ae;
const FEED: u32 = 0x78bfff;
const WAIT: u32 = 0xe9bc79;
const BAD: u32 = 0xfa888c;
const TILE: u32 = 0x26262a;

#[derive(Default)]
pub(super) struct Workflow {
    pub(super) graph: Option<WorkflowGraph>,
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
    details: bool,
    error: Option<String>,
    bounds: Rc<std::cell::Cell<Bounds<Pixels>>>,
    pan: Point<Pixels>,
    drag: Option<(Point<Pixels>, Point<Pixels>)>,
}
impl View {
    pub(super) fn inspecting(&self, phase: &str) -> bool {
        !self.timeline && matches!(&self.pick, Some(Pick::Phase(name)) if name == phase)
    }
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
        let graph = self.graph.as_ref()?;
        match p.attempt {
            Some(n) => graph.attempt(&p.name, Some(n)),
            None => current_attempt(graph, &p.name),
        }
    }
    pub fn status(&self) -> &str {
        self.graph.as_ref().map_or("Loading", |g| status(g).0)
    }
    pub fn phases(&self) -> Vec<&str> {
        self.graph
            .as_ref()
            .map(WorkflowGraph::phase_names)
            .unwrap_or_default()
    }
}
fn status(g: &WorkflowGraph) -> (&'static str, u32) {
    use runtime::engine::RunState::*;
    if g.questions.iter().any(|q| !q.closed) {
        return ("Needs input", WAIT);
    }
    let tone = match g.run.state {
        Completed => DONE,
        Failed | Blocked => BAD,
        Running => LIVE,
        _ => MUTED,
    };
    (g.run.state.as_str(), tone)
}
/// The frontier may already point at the next pass before it has an agent.
fn active_number(g: &WorkflowGraph, phase: &str) -> Option<u64> {
    g.run
        .active
        .iter()
        .find(|a| a.phase == phase)
        .map(|a| a.attempt)
}

fn current_attempt<'a>(g: &'a WorkflowGraph, phase: &str) -> Option<&'a Attempt> {
    if g.execution
        .as_ref()
        .is_some_and(|e| e.pending.contains_key(phase))
    {
        return None;
    }
    g.attempt(phase, active_number(g, phase))
}

pub(super) fn attempt_label(n: u64) -> String {
    if n > 1 {
        format!("Retry {}", n - 1)
    } else {
        "Initial".into()
    }
}

pub(super) struct PhaseStatus {
    pub tone: u32,
    pub glyph: IconName,
    pub text: String,
    category: &'static str,
    pub number: Option<u64>,
}

impl PhaseStatus {
    fn fill(&self) -> u32 {
        match self.tone {
            DONE => 0x1c342e,
            LIVE => 0x3d325e,
            WAIT => 0x393124,
            BAD => 0x41282e,
            FEED => 0x233248,
            _ => TILE,
        }
    }

    /// Keep the status and retry counter legible as a unit at fit zoom.
    fn badge(&self, z: f32) -> Div {
        let mut badge = row()
            .gap(px(5. * z))
            .min_w_0()
            .child(
                icon(self.glyph.clone(), 14. * z)
                    .text_color(rgb(self.tone))
                    .flex_none(),
            )
            .child(
                label(self.text.clone(), self.tone)
                    .truncate()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_size(px(12. * z))
                    .line_height(px(17. * z)),
            );
        if let Some(n) = self.number.filter(|&n| n > 1) {
            badge = badge.child(
                label(attempt_label(n), TEXT)
                    .debug_selector(|| format!("workflow-retry-{}", n - 1))
                    .px(px(6. * z))
                    .rounded_md()
                    .flex_none()
                    .bg(Hsla::from(rgb(self.tone)).opacity(0.22))
                    .text_size(px(11. * z))
                    .line_height(px(17. * z)),
            );
        }
        badge
    }
}

pub(super) fn phase_status(g: &WorkflowGraph, name: &str) -> PhaseStatus {
    use PhaseState::*;
    let state = g.state(name);
    let (tone, glyph, text) = match state {
        Pending => (MUTED, IconName::Dash, "Pending"),
        Ready => (FEED, IconName::ArrowRight, "Ready"),
        Running => (LIVE, IconName::LoaderCircle, "Running"),
        NeedsInput => (WAIT, IconName::Bell, "Needs input"),
        Blocked => (BAD, IconName::TriangleAlert, "Blocked"),
        Stopped => (WAIT, IconName::Minus, "Stopped"),
        Complete => (DONE, IconName::CircleCheck, "Complete"),
        Skipped => (MUTED, IconName::Redo2, "Skipped"),
        Failed => (BAD, IconName::CircleX, "Failed"),
        Cancelled => (MUTED, IconName::CircleX, "Cancelled"),
        Waiting { .. } => (WAIT, IconName::Inbox, "Waiting"),
    };
    let (caption, number) = match state {
        Waiting { received, required } => (format!("{received}/{required} inputs"), None),
        _ => (
            text.to_owned(),
            active_number(g, name).or_else(|| g.attempt(name, None).map(|a| a.attempt)),
        ),
    };
    PhaseStatus {
        tone,
        glyph,
        text: caption,
        category: text,
        number,
    }
}

type PhaseCounts = std::collections::BTreeMap<&'static str, (usize, u32, IconName)>;

/// A pending activation supersedes any completed attempt on a previous pass.
fn received(g: &WorkflowGraph, phase: &str, port: &str) -> bool {
    if let Some(execution) = &g.execution {
        if let Some(pending) = execution.pending.get(phase) {
            return pending.arrived.iter().any(|p| p == port);
        }
        if let Some(active) = execution.positions.get(phase) {
            return active.inputs.contains_key(port);
        }
    }
    g.attempt(phase, None)
        .is_some_and(|a| a.inputs.contains_key(port))
}

pub(super) fn phase_name(g: &WorkflowGraph, name: &str) -> String {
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

pub(super) fn attempt_page(index: usize, a: &Attempt) -> Page {
    Page {
        index,
        phase: Some(PhaseView {
            name: a.phase.clone(),
            attempt: Some(a.attempt),
        }),
    }
}

/// A phase tab shares the agent's chat, limited to the selected assignment.
pub(super) struct ChatView {
    pub index: usize,
    pub turns: std::ops::Range<usize>,
    pub current: bool,
}

impl Desktop {
    pub(super) fn show_phase(
        &mut self,
        index: usize,
        name: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.inspect(index, None, Pick::Phase(name.into()), window, cx)
    }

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

    fn conversation_index(&self, who: &str) -> Option<usize> {
        self.chats.iter().position(|c| c.id == who && !c.removed)
    }

    /// A workflow entry can be visible before its conversation reaches the
    /// sidebar. Resolve by ID at click time, retrying discovery off the UI thread.
    fn conversation_click(
        who: &str,
    ) -> impl Fn(&mut Self, &ClickEvent, &mut Window, &mut Context<Self>) + 'static {
        let who = who.to_owned();
        move |this, event, window, cx| {
            let beside = event.modifiers().shift;
            if let Some(i) = this.conversation_index(&who) {
                this.open_page(i.into(), beside, window, cx);
                return;
            }
            let source = this.focused;
            let who = who.clone();
            let task = this.read_children(cx);
            cx.spawn_in(window, async move |this, cx| {
                let result = task.await;
                let _ = this.update_in(cx, |this, window, cx| {
                    if this.focused != source {
                        return;
                    }
                    let result = result.map(|changes| this.merge_children(changes, cx));
                    if let Some(i) = this.conversation_index(&who) {
                        this.open_page(i.into(), beside, window, cx);
                    } else {
                        this.chats[this.active].error =
                            Some(result.err().unwrap_or_else(|| {
                                "This conversation is no longer available.".into()
                            }));
                        cx.notify();
                    }
                });
            })
            .detach();
        }
    }

    fn phase_assignment(&self, id: Id) -> Option<(usize, &Attempt)> {
        let page = &self.tabs[&id].page;
        let attempt = self.chats[page.index]
            .workflow
            .as_ref()?
            .selected(page.phase.as_ref()?)?;
        let i = self.conversation_index(attempt.agent.as_ref()?)?;
        self.chats[i].agent.then_some((i, attempt))
    }

    pub(super) fn phase_agent(&self, id: Id) -> Option<usize> {
        self.phase_assignment(id).map(|(i, _)| i)
    }

    pub(super) fn pane_index(&self, id: Id) -> usize {
        self.phase_agent(id).unwrap_or(self.tabs[&id].page.index)
    }

    pub(super) fn chat_view(&self, id: Id) -> ChatView {
        let index = self.tabs[&id].page.index;
        let chat = &self.chats[index];
        if let Some((agent, a)) = self.phase_assignment(id) {
            let (turns, current) = self.chats[agent].transcript.attempt_turns(&chat.id, a);
            ChatView {
                index: agent,
                turns,
                current,
            }
        } else {
            ChatView {
                index,
                turns: 0..chat.transcript.turns.len(),
                current: true,
            }
        }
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
        let agent = self.phase_agent(id).is_some();
        let mut body = stack()
            .items_center()
            .gap_2()
            .py_2()
            .min_h_0()
            .overflow_hidden()
            .when(agent, |el| el.flex_none().max_h(relative(0.32)))
            .when(!agent, |el| el.flex_1());
        if let Some(error) = &self.chats[i].error {
            body = body.child(label(error.clone(), BAD));
        }
        if let Some(phase) = &page.phase {
            let Some(graph) = wf.graph.as_ref() else {
                return label("Loading workflow", MUTED);
            };
            let name = phase.name.clone();
            let mut header = row()
                .w(column)
                .flex_none()
                .gap_2()
                .flex_wrap()
                .child(
                    Button::new("owner")
                        .ghost()
                        .small()
                        .icon(IconName::ArrowLeft)
                        .label("Workflow")
                        .on_click(
                            cx.listener(move |this, _, w, cx| this.show_phase(i, &name, w, cx)),
                        ),
                )
                .child(
                    label(phase_name(graph, &phase.name), TEXT)
                        .text_size(px(16.))
                        .font_weight(FontWeight::SEMIBOLD),
                );
            if let Some(a) = wf.selected(phase) {
                header = header.child(label(attempt_label(a.attempt), LIVE));
                if let Some(agent) = &a.agent {
                    header = header
                        .child(div().flex_1())
                        .child(
                            div()
                                .debug_selector(|| format!("toggle-details-{id}"))
                                .child(
                                    Button::new("phase-details")
                                        .small()
                                        .ghost()
                                        .icon(IconName::BookOpen)
                                        .label("Details")
                                        .selected(tab.graph.details)
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            let graph = &mut this.tabs.get_mut(&id).unwrap().graph;
                                            graph.details = !graph.details;
                                            cx.notify();
                                        })),
                                ),
                        )
                        .child(
                            Button::new("phase-agent")
                                .small()
                                .ghost()
                                .icon(IconName::ExternalLink)
                                .label("Full chat")
                                .tooltip("Open all turns for this agent")
                                .on_click(cx.listener(Self::conversation_click(agent))),
                        );
                }
                body = body.child(header);
                if !agent || tab.graph.details {
                    body = body.child(
                        div()
                            .id("workflow-view")
                            .debug_selector(|| format!("phase-details-{id}"))
                            .w(column)
                            .min_h_0()
                            .overflow_y_scroll()
                            .child(self.attempt_detail(id, graph, a, window, cx)),
                    );
                }
            } else {
                body = body
                    .child(header)
                    .child(label("Waiting for phase entry", MUTED))
            }
        } else {
            return self.run_card(i, Some((id, window)), column, cx);
        }
        body
    }
}
