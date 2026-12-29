//! Route between phase ports, reserving junctions only for fan-out of a
//! single outcome and for phases that actually require multiple inputs.
use super::{layers::Layers, *};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Way {
    Forward,
    Exit,
    Outside,
    Retry,
}
pub(super) struct Link<'a> {
    pub(super) from: &'a str,
    pub(super) to: &'a str,
    port: &'a str,
    pick: Pick,
    title: String,
    pub(super) fork: bool,
    pub(super) join: bool,
}
impl Link<'_> {
    fn back(&self, layers: &Layers<'_>) -> bool {
        layers.rank[self.to] <= layers.rank[self.from]
    }
    fn way(&self, layers: &Layers<'_>) -> Way {
        if self.from == self.to && !self.fork && !self.join {
            Way::Retry
        } else if layers.side.contains(self.to) {
            Way::Exit
        } else if layers.rank[self.to] == layers.rank[self.from] + 1 {
            Way::Forward
        } else {
            Way::Outside
        }
    }
    fn junction(&self, out: bool) -> Option<Pick> {
        if out {
            self.fork.then(|| self.pick.clone())
        } else {
            self.join.then(|| Pick::Phase(self.to.into()))
        }
    }
}

fn offset(index: usize, total: usize, pitch: f32, span: f32) -> f32 {
    (index as f32 - (total as f32 - 1.) / 2.) * pitch.min(span / total as f32)
}
pub(super) fn project(g: &WorkflowGraph) -> Vec<Link<'_>> {
    let Some(s) = &g.structure else { return vec![] };
    let mut links = vec![];
    let mut traversals = BTreeMap::new();
    for a in &g.attempts {
        if let Some(route) = &a.route {
            *traversals.entry((&a.phase, route)).or_insert(0usize) += 1;
        }
    }
    for (name, n) in &s.topology {
        let from = name.as_str();
        for (route, targets) in &n.routes {
            let mut title = route_name(g, from, route);
            if let Some(count) = traversals.get(&(name, route))
                && *count > 1
            {
                title.push_str(&format!(" ×{count}"));
            }
            for target in targets {
                let to = target.node.as_str();
                links.push(Link {
                    from,
                    to,
                    port: &target.port,
                    title: title.clone(),
                    pick: Pick::Route(name.clone(), route.clone()),
                    fork: targets.len() > 1,
                    join: s.topology[to].inputs.len() > 1,
                });
            }
        }
    }
    links.sort_by(|a, b| (a.from, &a.pick, a.to, a.port).cmp(&(b.from, &b.pick, b.to, b.port)));
    links
}
impl Plot<'_> {
    pub(super) fn routes(&mut self, g: &WorkflowGraph, links: &[Link<'_>], layers: &Layers<'_>) {
        let mut junctions: BTreeMap<Pick, Vec<usize>> = BTreeMap::new();
        // Distinct ports for alternative routes. Only a shared junction may
        // reuse the same endpoint.
        let mut ports: BTreeMap<(&str, bool), Vec<(usize, f32)>> = BTreeMap::new();
        let mut lateral: BTreeMap<&str, Vec<(usize, f32)>> = BTreeMap::new();
        for (i, l) in links.iter().enumerate() {
            for (out, n, other) in [(true, l.from, l.to), (false, l.to, l.from)] {
                let peer = &self.nodes[other];
                let key = l.junction(out);
                if let Some(p) = &key {
                    let group = junctions.entry(p.clone()).or_default();
                    group.push(i);
                    if group.len() > 1 {
                        continue;
                    }
                }
                if key.is_some() || l.way(layers) == Way::Forward {
                    ports.entry((n, out)).or_default().push((i, peer.x));
                } else if l.way(layers) == Way::Outside || (l.way(layers) == Way::Exit && !out) {
                    lateral.entry(n).or_default().push((i, peer.y));
                }
            }
        }
        let mut pins = BTreeMap::new();
        for ((n, out), mut group) in ports {
            group.sort_by(|a, b| a.1.total_cmp(&b.1));
            let node = &self.nodes[n];
            let y = if out { node.y + node.h } else { node.y };
            for (k, &(i, _)) in group.iter().enumerate() {
                let x = node.center().0 + offset(k, group.len(), 38., WIDTH - 14.);
                if let Some(key) = links[i].junction(out) {
                    let ids = &junctions[&key];
                    let at = (x, if out { node.floor + 31. } else { y - 31. });
                    let points = if out {
                        vec![(x, y), at]
                    } else {
                        vec![at, (x, y)]
                    };
                    let title = &links[i].title;
                    let common = ids.iter().all(|&j| links[j].title == *title);
                    let color = if out {
                        LIVE
                    } else if ids.iter().all(|&j| received(g, n, links[j].port)) {
                        DONE
                    } else {
                        MUTED
                    };
                    let mut stem = Edge::new(
                        key.clone(),
                        color,
                        if common { title.clone() } else { String::new() },
                        points,
                    );
                    stem.arrow = !out;
                    stem.tag.0 += stem.label_width() / 2. + 14.;
                    let mut members = BTreeSet::from([key]);
                    for &j in ids {
                        let branch = &links[j];
                        members.extend([
                            Pick::Phase(branch.from.into()),
                            Pick::Phase(branch.to.into()),
                            branch.pick.clone(),
                        ]);
                        pins.insert((j, out), at);
                    }
                    self.dots.push(Junction { at, stem, members });
                } else {
                    pins.insert((i, out), (x, y));
                }
            }
        }
        self.match_junctions(links, layers);
        let mut lateral_y = BTreeMap::new();
        for (name, mut group) in lateral {
            group.sort_by(|a, b| a.1.total_cmp(&b.1));
            let node = &self.nodes[name];
            for (k, &(i, _)) in group.iter().enumerate() {
                lateral_y.insert(
                    (i, name),
                    node.center().1 + offset(k, group.len(), 16., HEIGHT - 10.),
                );
            }
        }
        let mut lanes = Vec::<(f32, f32, f32)>::new();

        for (i, l) in links.iter().enumerate() {
            let a = &self.nodes[l.from];
            let b = &self.nodes[l.to];
            let color = if l.back(layers) {
                WAIT
            } else if l.join {
                if received(g, l.to, l.port) {
                    DONE
                } else {
                    MUTED
                }
            } else {
                LIVE
            };
            let grouped = l.fork
                || l.join
                    && self.dots.iter().any(|d| {
                        matches!(&d.stem.pick,Pick::Phase(n) if n==l.to) && !d.stem.label.is_empty()
                    });
            let label = if grouped {
                String::new()
            } else {
                l.title.clone()
            };
            let make = |points| Edge::new(l.pick.clone(), color, label.clone(), points);
            let mut edge = match l.way(layers) {
                Way::Forward => {
                    let p = pins[&(i, true)];
                    let q = pins[&(i, false)];
                    if l.fork && !l.join {
                        make(vec![p, (q.0, p.1), q])
                    } else if l.join && !l.fork {
                        make(vec![p, (p.0, q.1), q])
                    } else if p.0 != q.0 && p.1 < a.floor {
                        // Keep the horizontal segment below taller siblings.
                        let lane = (a.floor + q.1) / 2.;
                        let mut e = make(vec![p, (p.0, lane), (q.0, lane), q]);
                        e.tag.1 = lane;
                        e
                    } else {
                        let mut e = Edge::direct(l.pick.clone(), color, label, p, q, false);
                        e.curve &= !l.fork;
                        e
                    }
                }
                Way::Exit => {
                    let from = (
                        a.x + WIDTH,
                        a.center().1 + ((b.y - a.y) / 4.).clamp(-14., 14.),
                    );
                    let to = (b.x, lateral_y[&(i, l.to)]);
                    Edge::direct(l.pick.clone(), color, label, from, to, true)
                }
                Way::Retry => {
                    let x = a.x + WIDTH;
                    let y = a.center().1;
                    let mut e = make(vec![
                        (x, y - 4.),
                        (x + 34., y - 4.),
                        (x + 34., y + 18.),
                        (x, y + 18.),
                    ]);
                    e.tag = (x + 43. + e.label_width() / 2., y + 7.);
                    e
                }
                Way::Outside => {
                    let endpoint =
                        |out: bool| {
                            if let Some(&point) = pins.get(&(i, out)) {
                                return vec![point];
                            }
                            let name = if out { l.from } else { l.to };
                            let node = &self.nodes[name];
                            let y = lateral_y[&(i, name)];
                            let mut port = vec![(node.x, y)];
                            if self.nodes.values().any(|other| {
                                other.x < node.x && other.y <= y && other.y + other.h >= y
                            }) {
                                port.push((node.x - 15., y));
                                port.push((node.x - 15., node.y - 13.));
                            }
                            port
                        };
                    let mut points = endpoint(true);
                    let end = endpoint(false);
                    let y = points.last().unwrap().1;
                    let z = end.last().unwrap().1;
                    let lo = y.min(z);
                    let hi = y.max(z);
                    let mut x = self
                        .nodes
                        .values()
                        .filter(|n| n.y <= hi && n.y + n.h >= lo)
                        .map(|n| n.x)
                        .fold(a.x.min(b.x), f32::min)
                        - 36.;
                    while lanes
                        .iter()
                        .any(|&(u, v, w)| lo <= v && hi >= u && (x - w).abs() < 26.)
                    {
                        x -= 31.;
                    }
                    lanes.push((lo, hi, x));
                    points.extend([(x, y), (x, z)]);
                    points.extend(end.into_iter().rev());
                    let mut e = make(points);
                    e.tag = (x, (y + z) / 2.);
                    e
                }
            };
            edge.arrow = !l.join;
            self.edges.push(edge);
        }
    }

    // Highlight a complete parallel region only when every branch reaches
    // the same required-input boundary without making another choice.
    fn match_junctions(&mut self, links: &[Link<'_>], layers: &Layers<'_>) {
        for i in 0..self.dots.len() {
            let key = &self.dots[i].stem.pick;
            if !matches!(key, Pick::Route(..)) {
                continue;
            }
            let mut members = self.dots[i].members.clone();
            let mut ends = BTreeSet::new();
            for mut link in links.iter().filter(|e| &e.pick == key) {
                loop {
                    if link.join {
                        ends.insert(link.to);
                        break;
                    }
                    let mut next = links
                        .iter()
                        .filter(|e| e.from == link.to && !e.back(layers));
                    let Some(e) = next.next() else {
                        ends.insert("");
                        break;
                    };
                    if next.next().is_some() {
                        ends.insert("");
                        break;
                    }
                    members.insert(e.pick.clone());
                    members.insert(Pick::Phase(e.to.into()));
                    link = e;
                }
            }
            if ends.len() == 1
                && let Some(&end) = ends.first()
                && let Some(join) = self
                    .dots
                    .iter_mut()
                    .find(|d| matches!(&d.stem.pick,Pick::Phase(n) if n==end))
                && join.members.is_subset(&members)
            {
                join.members = members.clone();
                self.dots[i].members = members;
            }
        }
    }

    pub(super) fn place_labels(&mut self) {
        // Keep each label near its own path, clear of cards, junctions,
        // other labels and arrowheads. The same bounds size the GPUI hit area.
        let mut obstacles: Vec<_> = self
            .nodes
            .values()
            .map(|n| (n.x, n.y, n.x + WIDTH, n.y + n.h))
            .collect();
        for dot in &self.dots {
            let (x, y) = dot.at;
            obstacles.push((x - 9., y - 9., x + 9., y + 9.));
        }
        let tracks: Vec<_> = self
            .paths()
            .flat_map(|e| {
                e.points.windows(2).map(|p| {
                    let ((x, y), (u, v)) = (p[0], p[1]);
                    (x.min(u), y.min(v), x.max(u), y.max(v))
                })
            })
            .collect();
        for e in self
            .dots
            .iter_mut()
            .map(|d| &mut d.stem)
            .chain(self.edges.iter_mut())
        {
            if e.label.is_empty() {
                continue;
            }
            let w = e.label_width() / 2.;
            let mut best = f32::INFINITY;
            let mut tag = e.tag;
            let candidates = std::iter::once(e.tag).chain(e.points.windows(2).flat_map(|p| {
                [0.5, 0.32, 0.68].map(|t| {
                    (
                        p[0].0 + (p[1].0 - p[0].0) * t,
                        p[0].1 + (p[1].1 - p[0].1) * t,
                    )
                })
            }));
            for (i, (x, y)) in candidates.enumerate() {
                for (dx, dy) in [
                    (0., 0.),
                    (0., -14.),
                    (0., 14.),
                    (w + 7., 0.),
                    (-w - 7., 0.),
                    (0., -26.),
                    (0., 26.),
                ] {
                    let (x, y) = (x + dx, y + dy);
                    let hits = |&&(l, t, r, b): &&(f32, f32, f32, f32)| {
                        x + w + 3. > l && x - w - 3. < r && y + 12. > t && y - 12. < b
                    };
                    let mut cost = if i == 0 { 0. } else { 12. + i as f32 } + dx.abs() + dy.abs();
                    if cost >= best {
                        continue;
                    }
                    cost += obstacles.iter().filter(hits).count() as f32 * 1000.;
                    if cost >= best {
                        continue;
                    }
                    cost += tracks.iter().filter(hits).count().saturating_sub(1) as f32 * 25.;
                    if cost < best {
                        best = cost;
                        tag = (x, y);
                    }
                }
                if best == 0. {
                    break;
                }
            }
            e.tag = tag;
            obstacles.push((tag.0 - w, tag.1 - 10., tag.0 + w, tag.1 + 10.));
        }
    }
}
