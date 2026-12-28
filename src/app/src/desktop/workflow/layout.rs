//! Geometry only. Rank the forward edges of a DFS, route back edges and
//! long jumps around the outside. Agent links never affect phase ranks.
use super::{DONE, FEED, LIVE, MUTED, WAIT, WorkflowGraph, route_name};
use runtime::engine::AgentRefView;
use std::collections::{BTreeMap, BTreeSet};
pub(super) const WIDTH: f32 = 166.;
pub(super) const HEIGHT: f32 = 54.;
pub(super) const AGENT: f32 = 28.;
const GAP: f32 = 98.;
type Point = (f32, f32);
#[derive(Clone, PartialEq, Eq, Debug)]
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
    pub members: Vec<&'a AgentRefView>,
}
pub(super) struct Edge {
    pub points: Vec<Point>,
    pub color: u32,
    pub label: String,
    pub pick: Pick,
    pub tag: Point,
    pub dashed: bool,
}
pub(super) struct Plot<'a> {
    pub width: f32,
    pub height: f32,
    pub nodes: BTreeMap<&'a str, Node<'a>>,
    pub edges: Vec<Edge>,
}
fn layers<'a>(g: &'a WorkflowGraph, names: &[&'a str]) -> BTreeMap<&'a str, usize> {
    let mut levels: BTreeMap<_, _> = names.iter().map(|&name| (name, 0)).collect();
    let Some(s) = &g.structure else { return levels };
    let mut visited = BTreeSet::new();
    let mut order = vec![];
    for &start in std::iter::once(&g.entry.as_str()).chain(names) {
        let mut stack = vec![(start, false)];
        while let Some((name, exiting)) = stack.pop() {
            if exiting {
                order.push(name);
                continue;
            }
            if !visited.insert(name) {
                continue;
            }
            stack.push((name, true));
            for target in s.topology[name].routes.values().flatten().rev() {
                stack.push((&target.node, false))
            }
        }
    }
    let mut fixed = BTreeSet::new();
    for name in order.into_iter().rev() {
        fixed.insert(name);
        let next = levels[name] + 1;
        for dest in s.topology[name].routes.values().flatten() {
            if !fixed.contains(dest.node.as_str()) {
                let level = levels.get_mut(dest.node.as_str()).unwrap();
                *level = next.max(*level);
            }
        }
    }
    levels
}
impl<'a> Plot<'a> {
    pub fn new(g: &'a WorkflowGraph, expanded: bool, messages: bool) -> Self {
        let names = g.phase_names();
        let ranks = layers(g, &names);
        let mut rows: BTreeMap<usize, Vec<&str>> = BTreeMap::new();
        for name in names {
            rows.entry(ranks[name]).or_default().push(name)
        }
        let mut bypass = 0;
        if let Some(s) = &g.structure {
            for (name, n) in &s.topology {
                bypass += n
                    .routes
                    .values()
                    .flatten()
                    .filter(|t| ranks[t.node.as_str()] != ranks[name.as_str()] + 1)
                    .count();
            }
        }
        let left = if bypass == 0 {
            16.
        } else {
            76. + bypass as f32 * 17.
        };
        let widest = rows.values().map(Vec::len).max().unwrap_or(1) as f32;
        let width = (WIDTH + GAP) * widest - GAP;
        let mut y = 24.;
        let mut nodes = BTreeMap::new();
        for row in rows.values() {
            let mut x = left + (widest - row.len() as f32) * (WIDTH + GAP) / 2.;
            let mut height = HEIGHT;
            let mut lanes = 1;
            for &name in row {
                let mut members = vec![];
                if expanded && let Some(a) = g.attempt(name, None) {
                    members.extend(g.agents.iter().filter(|m| m.attempt_id == a.attempt_id))
                }
                let h = HEIGHT + AGENT * members.len() as f32;
                height = height.max(h);
                if let Some(s) = &g.structure {
                    lanes = lanes.max(s.topology[name].routes.len())
                }
                nodes.insert(name, Node { x, y, h, members });
                x += WIDTH + GAP;
            }
            y += height + 48. + 25. * lanes as f32;
        }
        let mut result = Self {
            width: left + width + 16.,
            height: y - 24.,
            nodes,
            edges: vec![],
        };
        let Some(s) = &g.structure else { return result };
        let mut rail = left - 22.;
        for (name, n) in &s.topology {
            let from = name.as_str();
            let a = &result.nodes[from];
            let ax = a.x + WIDTH / 2.;
            let ay = a.y + a.h;
            for (i, (route, targets)) in n.routes.iter().enumerate() {
                let count = g
                    .attempts
                    .iter()
                    .filter(|p| p.phase == from && p.route.as_ref() == Some(route))
                    .count();
                let title = route_name(g, from, route);
                let title = if count > 1 {
                    format!("{title} ×{count}")
                } else {
                    title
                };
                let pick = Pick::Route(name.clone(), route.clone());
                for (j, t) in targets.iter().enumerate() {
                    let dest = t.node.as_str();
                    let b = &result.nodes[dest];
                    let bx = b.x + WIDTH / 2.;
                    let by = b.y;
                    let cy = ay + 22. + i as f32 * 25.;
                    let back = ranks[dest] <= ranks[from];
                    let (points, tag) = if ranks[dest] == ranks[from] + 1 {
                        (
                            vec![(ax, ay), (ax, cy), (bx, cy), (bx, by)],
                            (
                                if targets.len() == 1 {
                                    (ax + bx) / 2.
                                } else {
                                    ax
                                },
                                cy,
                            ),
                        )
                    } else {
                        let rx = rail;
                        rail -= 17.;
                        (
                            vec![
                                (ax, ay),
                                (ax, cy),
                                (rx, cy),
                                (rx, by - 14.),
                                (bx, by - 14.),
                                (bx, by),
                            ],
                            ((ax + rx) / 2., cy),
                        )
                    };
                    result.edges.push(Edge {
                        points,
                        color: if count == 0 {
                            MUTED
                        } else if back {
                            WAIT
                        } else {
                            DONE
                        },
                        label: if j != 0 {
                            String::new()
                        } else if back {
                            format!("↶ {title}")
                        } else {
                            title.clone()
                        },
                        pick: pick.clone(),
                        tag,
                        dashed: false,
                    });
                }
            }
        }
        // Resolve endpoints by attempt as well as id, even for a reused executor.
        for (index, rule) in s.feeds.iter().enumerate() {
            let current = |a: &AgentRefView| {
                g.attempt(&a.phase, None)
                    .is_some_and(|attempt| attempt.attempt_id == a.attempt_id)
            };
            let mut bound = false;
            for feed in g
                .subscriptions
                .iter()
                .filter(|f| f.rule == index && current(&f.publisher) && current(&f.reader))
            {
                bound = true;
                result.link(
                    &feed.publisher,
                    &feed.reader,
                    Pick::Feed(feed.id.clone()),
                    if feed.closed { MUTED } else { FEED },
                    format!("Feed · {}", feed.updates.len()),
                );
            }
            if !bound {
                let center = |phase: &str| {
                    let n = &result.nodes[phase];
                    (n.x, n.y + HEIGHT / 2.)
                };
                result.connector(
                    center(&rule.publisher.phase),
                    center(&rule.subscriber.phase),
                    Pick::Planned(index),
                    MUTED,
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
                    result.link(a, b, Pick::Message(i), LIVE, "Message".into())
                }
            }
        }
        result
    }
    fn link(&mut self, a: &AgentRefView, b: &AgentRefView, pick: Pick, color: u32, label: String) {
        let endpoint = |agent: &AgentRefView| {
            let n = self.nodes.get(agent.phase.as_str())?;
            let y = if n.members.is_empty() {
                n.y + HEIGHT / 2.
            } else {
                n.y + HEIGHT + AGENT * (n.members.iter().position(|m| *m == agent)? as f32 + 0.5)
            };
            Some((n.x, y))
        };
        let (Some((ax, ay)), Some((bx, by))) = (endpoint(a), endpoint(b)) else {
            return;
        };
        self.connector((ax, ay), (bx, by), pick, color, label)
    }
    fn connector(
        &mut self,
        (ax, ay): Point,
        (bx, by): Point,
        pick: Pick,
        color: u32,
        label: String,
    ) {
        let by = if ay == by && ax == bx { by + 10. } else { by };
        let ay = if ax == bx && (ay - by).abs() == 10. {
            ay - 10.
        } else {
            ay
        };
        let (points, tag) = if (ax - bx).abs() == WIDTH + GAP && (ay - by).abs() < HEIGHT {
            let (start, end) = if ax < bx {
                (ax + WIDTH, bx)
            } else {
                (ax, bx + WIDTH)
            };
            let mid = (start + end) / 2.;
            (
                vec![(start, ay), (mid, ay), (mid, by), (end, by)],
                (mid, (ay + by) / 2.),
            )
        } else {
            let x = self.width + 38.;
            self.width = x + 47.;
            (
                vec![(ax + WIDTH, ay), (x, ay), (x, by), (bx + WIDTH, by)],
                (x, (ay + by) / 2.),
            )
        };
        self.edges.push(Edge {
            points,
            tag,
            color,
            label,
            pick,
            dashed: true,
        })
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
        let path = home.accounts.directory().join("workflows.json");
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
}
