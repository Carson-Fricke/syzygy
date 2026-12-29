//! One layout for inline, live and historical workflow graphs.
mod layers;
mod routes;
use super::{DONE, FEED, LIVE, MUTED, WAIT, WorkflowGraph, current_attempt, received, route_name};
use runtime::engine::AgentRefView;
use std::collections::{BTreeMap, BTreeSet};

pub(super) const WIDTH: f32 = 186.;
pub(super) const HEIGHT: f32 = 64.;
pub(super) const AGENT: f32 = 25.;
const GAP: f32 = 82.;
pub(super) type Point = (f32, f32);
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub(super) enum Pick {
    Phase(String),
    Route(String, String),
    Feed(String),
    Planned(usize),
    Agent(String, String),
    Message(usize),
}
pub(super) struct Node<'a> {
    pub x: f32,
    pub y: f32,
    pub h: f32,
    /// Bottom of the tallest card in this layer, including expanded agents.
    floor: f32,
    pub members: Vec<&'a AgentRefView>,
}

impl Node<'_> {
    fn center(&self) -> Point {
        (self.x + WIDTH / 2., self.y + HEIGHT / 2.)
    }
}

pub(super) struct Edge {
    pub points: Vec<Point>,
    pub color: u32,
    pub label: String,
    pub pick: Pick,
    pub tag: Point,
    pub dashed: bool,
    pub curve: bool,
    pub arrow: bool,
}
impl Edge {
    fn new(pick: Pick, color: u32, label: String, mut points: Vec<Point>) -> Self {
        points.dedup();
        let first = points[0];
        let last = *points.last().unwrap();
        let tag = ((first.0 + last.0) / 2., (first.1 + last.1) / 2.);
        let dashed = matches!(pick, Pick::Feed(_) | Pick::Planned(_) | Pick::Message(_));
        Self {
            points,
            pick,
            color,
            label,
            tag,
            dashed,
            curve: false,
            arrow: true,
        }
    }
    // A short open diagonal can use a Bézier. Keep parallel trunks
    // orthogonal, and collapse aligned endpoints to a single stroke.
    fn direct(pick: Pick, color: u32, label: String, a: Point, b: Point, horizontal: bool) -> Self {
        if a.0 == b.0 || a.1 == b.1 {
            return Self::new(pick, color, label, vec![a, b]);
        }
        let mid = ((a.0 + b.0) / 2., (a.1 + b.1) / 2.);
        let control = |(x, y)| if horizontal { (mid.0, y) } else { (x, mid.1) };
        let mut edge = Self::new(pick, color, label, vec![a, control(a), control(b), b]);
        edge.curve = (a.0 - b.0).abs() <= WIDTH;
        edge
    }
    pub fn label_width(&self) -> f32 {
        self.label
            .chars()
            .map(|c| if c.is_ascii() { 6.5 } else { 11. })
            .sum::<f32>()
            .clamp(16., 132.)
            + 10.
    }
}
pub(super) struct Junction {
    pub at: Point,
    pub stem: Edge,
    pub members: BTreeSet<Pick>,
}
pub(super) struct Plot<'a> {
    pub width: f32,
    pub height: f32,
    pub nodes: BTreeMap<&'a str, Node<'a>>,
    pub edges: Vec<Edge>,
    pub dots: Vec<Junction>,
}
impl<'a> Plot<'a> {
    pub fn paths(&self) -> impl Iterator<Item = &Edge> {
        self.edges.iter().chain(self.dots.iter().map(|d| &d.stem))
    }
    pub fn highlights(&self, selected: Option<&Pick>) -> BTreeSet<Pick> {
        let Some(pick) = selected else {
            return BTreeSet::new();
        };
        self.dots
            .iter()
            .find(|d| d.stem.pick == *pick)
            .map(|d| d.members.clone())
            .unwrap_or_else(|| BTreeSet::from([pick.clone()]))
    }
    pub fn new(g: &'a WorkflowGraph, expanded: bool, messages: bool) -> Self {
        let nodes = g
            .phase_names()
            .into_iter()
            .map(|name| {
                let mut members = vec![];
                if expanded && let Some(a) = current_attempt(g, name) {
                    members.extend(g.agents.iter().filter(|m| m.attempt_id == a.attempt_id));
                }
                let h = HEIGHT + AGENT * members.len() as f32;
                (
                    name,
                    Node {
                        x: 0.,
                        y: 0.,
                        h,
                        floor: h,
                        members,
                    },
                )
            })
            .collect();
        let mut result = Self {
            nodes,
            edges: vec![],
            dots: vec![],
            width: 0.,
            height: 0.,
        };
        let links = routes::project(g);
        let layers = layers::place(g, &links, &mut result.nodes);
        if let Some(s) = &g.structure {
            result.routes(g, &links, &layers);
            result.activity(g, s, messages);
        }
        result.finish();
        result
    }
    fn activity(
        &mut self,
        g: &WorkflowGraph,
        s: &runtime::engine::WorkflowStructure,
        messages: bool,
    ) {
        // Resolve endpoints by attempt as well as id, even for a reused executor.
        for (index, rule) in s.feeds.iter().enumerate() {
            let current = |a: &AgentRefView| {
                current_attempt(g, &a.phase)
                    .is_some_and(|attempt| attempt.attempt_id == a.attempt_id)
            };
            let mut bound = false;
            for feed in g
                .subscriptions
                .iter()
                .filter(|f| f.rule == index && current(&f.publisher) && current(&f.reader))
            {
                bound = true;
                self.link(
                    &feed.publisher,
                    &feed.reader,
                    Pick::Feed(feed.id.clone()),
                    if feed.closed { MUTED } else { FEED },
                    format!("Feed · {}", feed.updates.len()),
                );
            }
            if !bound {
                let center = |phase: &str| {
                    let n = &self.nodes[phase];
                    (n.x, n.center().1, n.floor)
                };
                self.connector(
                    center(&rule.publisher.phase),
                    center(&rule.subscriber.phase),
                    Pick::Planned(index),
                    FEED,
                    "Feed".into(),
                );
            }
        }
        if messages {
            let mut seen = BTreeSet::new();
            for (i, msg) in g.messages.iter().enumerate().rev() {
                let agent = |id: &str| {
                    g.agents
                        .iter()
                        .find(|a| a.id == id && a.attempt_id == msg.attempt_id)
                };
                if seen.insert((&msg.from, &msg.to, &msg.attempt_id))
                    && let (Some(a), Some(b)) = (agent(&msg.from), agent(&msg.to))
                {
                    self.link(a, b, Pick::Message(i), LIVE, "Message".into())
                }
            }
        }
    }
    fn link(&mut self, a: &AgentRefView, b: &AgentRefView, pick: Pick, color: u32, label: String) {
        let endpoint = |agent: &AgentRefView| {
            let n = self.nodes.get(agent.phase.as_str())?;
            let y = if n.members.is_empty() {
                n.y + HEIGHT / 2.
            } else {
                n.y + HEIGHT + AGENT * (n.members.iter().position(|m| *m == agent)? as f32 + 0.5)
            };
            Some((n.x, y, n.floor))
        };
        let (Some(start), Some(end)) = (endpoint(a), endpoint(b)) else {
            return;
        };
        self.connector(start, end, pick, color, label)
    }

    fn connector(
        &mut self,
        (ax, ay, floor_a): (f32, f32, f32),
        (bx, by, floor_b): (f32, f32, f32),
        pick: Pick,
        color: u32,
        label: String,
    ) {
        if ax != bx && floor_a == floor_b && (ax - bx).abs() <= WIDTH + GAP + 1. {
            let (x, z) = if ax < bx {
                (ax + WIDTH, bx)
            } else {
                (ax, bx + WIDTH)
            };
            let mut edge = Edge::direct(pick, color, label, (x, ay), (z, by), true);
            if ay == by {
                edge.tag.1 -= 13.;
            }
            self.edges.push(edge);
            return;
        }
        let points = if ax == bx && floor_a == floor_b {
            let (a, b) = if ay == by {
                (ay - 9., by + 9.)
            } else {
                (ay, by)
            };
            let edge = ax + WIDTH;
            vec![(edge, a), (edge + 24., a), (edge + 24., b), (edge, b)]
        } else {
            // Leave via the adjacent gutter before crossing other columns.
            let y = floor_a + 12.;
            let z = floor_b + 12.;
            let x = ax + WIDTH + 14.;
            let w = bx + WIDTH + 14.;
            if y == z {
                vec![
                    (ax + WIDTH, ay),
                    (x, ay),
                    (x, y),
                    (w, y),
                    (w, by),
                    (bx + WIDTH, by),
                ]
            } else {
                let right = self.nodes.values().map(|n| n.x + WIDTH).fold(x, f32::max) + 42.;
                vec![
                    (ax + WIDTH, ay),
                    (x, ay),
                    (x, y),
                    (right, y),
                    (right, z),
                    (w, z),
                    (w, by),
                    (bx + WIDTH, by),
                ]
            }
        };
        self.edges.push(Edge::new(pick, color, label, points))
    }

    fn finish(&mut self) {
        self.place_labels();
        let mut min_x = 0f32;
        let mut min_y = 0f32;
        let mut right = 0f32;
        let mut bottom = 0f32;
        let mut include = |(x, y): Point| {
            min_x = min_x.min(x);
            min_y = min_y.min(y);
            right = right.max(x);
            bottom = bottom.max(y);
        };
        for n in self.nodes.values() {
            include((n.x, n.y));
            include((n.x + WIDTH, n.y + n.h));
        }
        for edge in self.paths() {
            for &p in &edge.points {
                include(p)
            }
            if !edge.label.is_empty() {
                let w = edge.label_width() / 2.;
                include((edge.tag.0 - w, edge.tag.1 - 10.));
                include((edge.tag.0 + w, edge.tag.1 + 10.));
            }
        }
        let dx = 16. - min_x;
        let dy = 14. - min_y;
        self.width = right + dx + 16.;
        self.height = bottom + dy + 14.;
        let shift = |p: &mut Point| {
            p.0 += dx;
            p.1 += dy;
        };
        for node in self.nodes.values_mut() {
            node.x += dx;
            node.y += dy;
            node.floor += dy;
        }
        for dot in &mut self.dots {
            shift(&mut dot.at);
        }
        for e in self
            .edges
            .iter_mut()
            .chain(self.dots.iter_mut().map(|d| &mut d.stem))
        {
            shift(&mut e.tag);
            for point in &mut e.points {
                shift(point);
            }
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::support;
    use runtime::engine::{Launch, Turned};
    use serde_json::json;
    use std::fs;

    #[test]
    fn geometry_follows_declarations_and_attempts_instead_of_phase_order() {
        let dir = tempfile::tempdir().unwrap();
        let home = support::home(dir.path());
        let agent = json!({"provider":"claude","model":"claude-scripted","delegation_budget":0});
        fs::write(
            &home.catalog,
            json!({"agents":{"primary":agent,"helper":agent}}).to_string(),
        )
        .unwrap();
        let path = home.directory.join("workflows.json");
        let spec = json!({"net":{"initial":"split","version":"1","phases":[
            {"name":"end","outcome":"completed","inputs":["one","two","three"]},
            {"name":"z","agent":"helper","assignment":"Z","routes":{"finish":["end.one"],"again":["z"]}},
            {"name":"q","agent":"helper","assignment":"Q","routes":{"finish":["end.two"]},
             "participants":{"side":{"agent":"helper","assignment":"Observe","message_targets":["$root"]}}},
            {"name":"r","agent":"helper","assignment":"R","routes":{"finish":["end.three"]}},
            {"name":"split","routes":{"go":["z","q","r"]}}
        ],"feeds":[{"publisher":{"phase":"z"},"subscriber":{"phase":"r"},"projection":"tool_activity"},
        {"publisher":{"phase":"q"},"subscriber":{"phase":"q","participant":"side"},"projection":"tool_activity"}]}});
        fs::write(&path, spec.to_string()).unwrap();
        let store = support::chats_with(&home);
        store.create("chat", &support::binding(dir.path())).unwrap();
        let engine = store.engine();
        let run = engine
            .launch("chat", Launch::new("net", json!({})))
            .unwrap()
            .id;
        let before = engine.workflow_graph(&run, None).unwrap();
        let plan = Plot::new(&before, false, false);
        assert_eq!(
            plan.edges
                .iter()
                .filter(|e| matches!(e.pick, Pick::Planned(_)))
                .count(),
            2
        );
        assert!(matches!(engine.turn(&run).unwrap(), Turned::Ran(_)));
        fs::remove_file(path).unwrap();
        let live = engine.workflow_graph(&run, None).unwrap();
        assert_eq!(live.subscriptions.len(), 2);
        let loaded = Plot::new(&live, true, true);
        assert_eq!(loaded.nodes.len(), 5);
        assert_eq!(loaded.dots.len(), 2);
        assert_clear(&loaded);
        assert_eq!(loaded.nodes["q"].members.len(), 2);
        assert_eq!(loaded.nodes["z"].y, loaded.nodes["r"].y);
        assert!(loaded.nodes["split"].y < loaded.nodes["z"].y);
        assert!(loaded.nodes["end"].y > loaded.nodes["r"].y);
        assert_eq!(loaded.edges.iter().filter(|e| e.dashed).count(), 2);
        assert_eq!(loaded.edges.iter().filter(|e| !e.dashed).count(), 7);
        for e in &loaded.edges {
            assert!(
                e.points
                    .iter()
                    .all(|&(x, y)| x >= 0. && y >= 0. && x <= loaded.width && y <= loaded.height)
            );
            assert!(
                e.points
                    .windows(2)
                    .all(|p| p[0].0 == p[1].0 || p[0].1 == p[1].1)
            );
        }
        for (name, node) in &loaded.nodes {
            assert_eq!(plan.nodes[name].x, node.x);
        }
    }
    fn assert_clear(plot: &Plot<'_>) {
        for e in plot.paths() {
            assert!(e.points.len() >= 2);
            assert!(
                e.points
                    .iter()
                    .all(|&(x, y)| x >= 0. && x <= plot.width && y >= 0. && y <= plot.height)
            );
            for (&name, node) in &plot.nodes {
                let (x, y) = e.tag;
                let w = e.label_width() / 2.;
                assert!(
                    e.label.is_empty()
                        || x + w <= node.x
                        || x - w >= node.x + WIDTH
                        || y + 10. <= node.y
                        || y - 10. >= node.y + node.h,
                    "label {:?} at {:?} covers {name} at {:?}",
                    e.pick,
                    e.tag,
                    node.center()
                );
                if !e.curve {
                    for pair in e.points.windows(2) {
                        let [(ax, ay), (bx, by)] = [pair[0], pair[1]];
                        assert!(
                            ax.max(bx) <= node.x
                                || ax.min(bx) >= node.x + WIDTH
                                || ay.max(by) <= node.y
                                || ay.min(by) >= node.y + node.h,
                            "path {:?} crosses {name} at {pair:?}",
                            e.pick
                        );
                    }
                }
            }
        }
    }

    fn graph(spec: serde_json::Value) -> WorkflowGraph {
        graph_after(spec, 0)
    }

    fn graph_after(spec: serde_json::Value, completions: usize) -> WorkflowGraph {
        let dir = tempfile::tempdir().unwrap();
        let home = support::home(dir.path());
        fs::write(
            &home.catalog,
            json!({"agents":{"primary":{"provider":"claude","model":"claude-scripted"}}})
                .to_string(),
        )
        .unwrap();
        fs::write(
            home.directory.join("workflows.json"),
            json!({"example":spec}).to_string(),
        )
        .unwrap();
        let store = support::chats_with(&home);
        store.create("chat", &support::binding(dir.path())).unwrap();
        let engine = store.engine();
        let id = engine
            .launch("chat", Launch::new("example", json!({})))
            .unwrap()
            .id;
        if completions == 0 {
            return engine.workflow_graph(&id, None).unwrap();
        }
        // A single turn may drain multiple deterministic phases. Replay
        // the journal at the exact completion being inspected.
        engine.turn(&id).unwrap();
        let run = engine.workflow_graph(&id, None).unwrap();
        let at = run
            .attempts
            .iter()
            .filter_map(|a| a.completed)
            .nth(completions - 1)
            .unwrap();
        engine.workflow_graph(&id, Some(at)).unwrap()
    }

    #[test]
    fn join_progress_uses_recorded_arrivals() {
        let spec = json!({"initial":"start","version":"1","phases":[
            {"name":"start","routes":{"run":["left","right"]}},
            {"name":"left","routes":{"checked":["merge.first"]}},
            {"name":"right","routes":{"checked":["merge.second"]}},
            {"name":"merge","inputs":["first","second"],"outcome":"completed"}
        ]});
        for count in 0..=2 {
            let g = graph_after(spec.clone(), 1 + count);
            let plot = Plot::new(&g, false, false);
            let join = plot
                .dots
                .iter()
                .find(|d| matches!(d.stem.pick, Pick::Phase(_)))
                .unwrap();
            assert_eq!(plot.edges.iter().filter(|e| e.color == DONE).count(), count);
            assert_eq!(join.stem.color == DONE, count == 2);
        }
    }

    #[test]
    fn alternate_routes_do_not_form_parallel_groups() {
        let g = graph(json!({"initial":"classify","version":"1","phases":[
            {"name":"classify","agent":"primary","assignment":"classify","routes":{"one":["a"],"two":["b"]}},
            {"name":"a","routes":{"ok":["done"]}},
            {"name":"b","routes":{"ok":["done"]}},
            {"name":"done","outcome":"completed"}
        ]}));
        let plot = Plot::new(&g, false, false);
        assert!(plot.dots.is_empty());
        assert_eq!(plot.nodes["classify"].x, plot.nodes["done"].x);
        assert_eq!(plot.edges.iter().filter(|e| e.curve).count(), 4);
        assert_clear(&plot);
    }

    #[test]
    fn multistep_branches_share_a_trace_and_keep_their_own_labels() {
        let g = graph(json!({"initial":"start","version":"1","phases":[
            {"name":"start","routes":{"run":["a","b"]}},
            {"name":"a","routes":{"go":["z"]}},
            {"name":"b","routes":{"go":["c"]}},
            {"name":"c","routes":{"published":["end.two"]}},
            {"name":"z","routes":{"verified":["end.one"]}},
            {"name":"end","inputs":["one","two"],"outcome":"completed"}
        ]}));
        let plot = Plot::new(&g, false, false);
        assert_clear(&plot);
        assert_eq!(plot.dots.len(), 2);
        assert_eq!(plot.dots[0].members, plot.dots[1].members);
        assert_eq!(plot.nodes["a"].x, plot.nodes["z"].x);
        assert_eq!(plot.nodes["b"].x, plot.nodes["c"].x);
        for name in ["verified", "published", "run"] {
            assert_eq!(plot.paths().filter(|e| e.label == name).count(), 1);
        }
    }

    #[test]
    fn loops_shared_exit_and_feeds_are_independent_of_declaration_order() {
        let mut spec = json!({"initial":"start","version":"1","phases":[
            {"name":"start","agent":"primary","assignment":"start","routes":{"direct":["work"],"stop":["stop"],"review":["gate"]}},
            {"name":"gate","agent":"primary","assignment":"gate","routes":{"allow":["work"],"reject":["stop"]}},
            {"name":"work","agent":"primary","assignment":"work","routes":{"again":["work"],"return":["gate"],"pass":["a","b","c"],"stop":["stop"]}},
            {"name":"a","agent":"primary","assignment":"A","routes":{"ok":["join.a"]}},
            {"name":"b","agent":"primary","assignment":"B","routes":{"ok":["join.b"]}},
            {"name":"c","agent":"primary","assignment":"C","routes":{"ok":["join.c"]}},
            {"name":"join","inputs":["a","b","c"],"agent":"primary","assignment":"check","routes":{"repair":["work"],"pass":["done"]}},
            {"name":"done","outcome":"completed"},{"name":"stop","outcome":"failed"}
        ],"feeds":[{"publisher":{"phase":"a"},"subscriber":{"phase":"b"},"projection":"tool_activity"},
        {"publisher":{"phase":"a"},"subscriber":{"phase":"c"},"projection":"tool_activity"}]});
        let first = graph(spec.clone());
        spec["phases"].as_array_mut().unwrap().reverse();
        let second = graph(spec);
        let a = Plot::new(&first, false, false);
        let b = Plot::new(&second, false, false);
        assert!(a.edges.iter().filter(|e| e.curve).count() >= 2);
        assert_eq!(a.paths().filter(|e| e.label == "stop").count(), 2);
        for (&name, n) in &a.nodes {
            assert_eq!(n.center(), b.nodes[name].center());
        }
        assert_clear(&a);
        assert_eq!(a.dots.len(), 2);
        assert_eq!(a.dots[0].at.0, a.dots[1].at.0);
        assert!(a.nodes["gate"].y < a.nodes["work"].y);
        assert!(a.nodes["stop"].x > a.nodes["work"].x);
        assert_eq!(a.nodes["a"].x, a.nodes["work"].x);
        assert_eq!(a.paths().filter(|e| e.label == "ok").count(), 1);
        assert_eq!(a.edges.iter().filter(|e| e.dashed).count(), 2);
        assert_eq!(a.edges.iter().filter(|e| e.color == WAIT).count(), 3);
    }
}
