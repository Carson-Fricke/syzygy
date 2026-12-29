//! Place the control graph first. Activity links can reorder siblings but never set depth.
use super::{BTreeMap, BTreeSet, GAP, HEIGHT, Node, WIDTH, WorkflowGraph};

type Ranks<'a> = BTreeMap<&'a str, usize>;
type Neighbors<'a> = BTreeMap<&'a str, BTreeSet<&'a str>>;

pub(super) struct Layers<'a> {
    pub rank: Ranks<'a>,
    pub side: BTreeSet<&'a str>,
}

fn ranks<'a>(entry: &'a str, next: &Neighbors<'a>, prev: &Neighbors<'a>) -> Ranks<'a> {
    // Stable DFS postorder. Prefer less connected successors so an optional
    // intermediate step precedes a heavily shared destination in a cycle.
    let mut visited = BTreeSet::new();
    let mut order = Vec::new();
    for start in std::iter::once(entry).chain(next.keys().copied()) {
        if !next.contains_key(start) {
            continue;
        }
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
            let mut children: Vec<_> = next[name].iter().copied().collect();
            children.sort_by_key(|&n| prev[n].len());
            stack.extend(children.into_iter().rev().map(|child| (child, false)));
        }
    }
    let mut rank: Ranks = next.keys().map(|&n| (n, 0)).collect();
    for n in order.into_iter().rev() {
        visited.remove(n);
        let depth = rank[n] + 1;
        for &child in &next[n] {
            if visited.contains(child) {
                let dst = rank.get_mut(child).unwrap();
                *dst = (*dst).max(depth);
            }
        }
    }
    rank
}

// Pool neighboring centers until all target positions can fit. This keeps a
// lone successor aligned and splits a collision equally between siblings.
fn pack<'a>(row: &[&'a str], x: &mut BTreeMap<&'a str, f32>) {
    let pitch = WIDTH + GAP;
    let mut blocks: Vec<(f32, usize)> = Vec::new();
    for (i, &n) in row.iter().enumerate() {
        let mut center = x[n] - pitch * i as f32;
        let mut count = 1;
        while let Some(&(last, k)) = blocks.last() {
            if last <= center {
                break;
            }
            blocks.pop();
            center = (last * k as f32 + center * count as f32) / (k + count) as f32;
            count += k;
        }
        blocks.push((center, count));
    }
    let centers = blocks
        .into_iter()
        .flat_map(|(x, k)| std::iter::repeat_n(x, k));
    for (i, (&n, c)) in row.iter().zip(centers).enumerate() {
        x.insert(n, c + pitch * i as f32);
    }
}

pub(super) fn place<'a>(
    g: &'a WorkflowGraph,
    links: &[super::routes::Link<'a>],
    nodes: &mut BTreeMap<&'a str, Node<'a>>,
) -> Layers<'a> {
    let mut next: Neighbors = nodes.keys().map(|&n| (n, BTreeSet::new())).collect();
    let mut prev = next.clone();
    let mut peers = next.clone();
    let mut splits = BTreeSet::new();
    let mut joins = BTreeSet::new();
    let mut split_targets = BTreeSet::new();
    for link in links {
        if link.fork {
            splits.insert(link.from);
            split_targets.insert(link.to);
        }
        if link.join {
            joins.insert(link.to);
        }
        if link.from != link.to {
            next.get_mut(link.from).unwrap().insert(link.to);
            prev.get_mut(link.to).unwrap().insert(link.from);
        }
    }
    if let Some(s) = &g.structure {
        for f in &s.feeds {
            let a = f.publisher.phase.as_str();
            let b = f.subscriber.phase.as_str();
            if a != b {
                peers.get_mut(a).unwrap().insert(b);
                peers.get_mut(b).unwrap().insert(a);
            }
        }
    }
    let rank = ranks(&g.entry, &next, &prev);
    let mut rows = vec![vec![]; rank.values().max().copied().unwrap_or(0) + 1];
    let mut per_row = vec![0usize; rows.len()];
    for &r in rank.values() {
        per_row[r] += 1;
    }
    let mut side = BTreeSet::new();
    let mut exits = Vec::new();
    for (&n, &r) in &rank {
        let sources = prev[n].iter().map(|p| rank[p]);
        let first = sources.clone().min().unwrap_or(r);
        let last = sources.max().unwrap_or(r);
        // Side exits need a clear corridor from every source. Keep the
        // normal layer and outside routing if a sibling would block it.
        if g.structure
            .as_ref()
            .is_some_and(|s| s.topology[n].outcome.is_some())
            && first < last
            && per_row[first..=last].iter().all(|&count| count == 1)
            && !joins.contains(n)
            && !split_targets.contains(n)
            && !exits.iter().any(|&(_, lo, hi)| first <= hi && last >= lo)
        {
            side.insert(n);
            exits.push((n, first, last));
        } else {
            rows[r].push(n);
        }
    }
    let mut x: BTreeMap<_, _> = rank.keys().map(|&n| (n, 0.)).collect();
    let center = |set: &BTreeSet<&str>, x: &BTreeMap<&str, f32>| {
        let (sum, len) = set
            .iter()
            .fold((0., 0), |(sum, len), n| (sum + x[n], len + 1));
        sum / len.max(1) as f32
    };
    let mut y = 0.;
    let mut previous_split = false;
    for row in &mut rows {
        if row.is_empty() {
            continue;
        }
        let has_join = row.iter().any(|n| joins.contains(n));
        if y > 0. {
            y += match (previous_split, has_join) {
                (false, false) => 46.,
                (true, true) => 134.,
                _ => 68.,
            };
        }
        previous_split = row.iter().any(|n| splits.contains(n));
        for &n in row.iter() {
            let parents = prev[n]
                .iter()
                .copied()
                .filter(|p| rank[p] < rank[n])
                .collect();
            x.insert(n, center(&parents, &x));
        }
        row.sort_by(|a, b| x[a].total_cmp(&x[b]));
        // Put a publisher between multiple same-row readers. Keep other
        // siblings in their original parent order.
        for &n in &row.clone() {
            let adj: Vec<_> = peers[n]
                .iter()
                .filter(|p| rank[*p] == rank[n] && !side.contains(*p))
                .collect();
            if adj.len() < 2 {
                continue;
            }
            row.retain(|m| *m != n);
            let seats: Vec<_> = row
                .iter()
                .enumerate()
                .filter(|(_, m)| adj.contains(m))
                .map(|(i, _)| i)
                .collect();
            row.insert(seats[seats.len() / 2], n);
        }
        pack(row, &mut x);
        let mut height = HEIGHT;
        for &n in row.iter() {
            let node = nodes.get_mut(n).unwrap();
            node.y = y;
            height = height.max(node.h);
        }
        y += height;
        for &n in row.iter() {
            nodes.get_mut(n).unwrap().floor = y;
        }
    }
    // Parent centering with the same packing constraint as the forward pass.
    for row in rows.iter().rev() {
        for &n in row {
            let children: BTreeSet<_> = next[n]
                .iter()
                .copied()
                .filter(|m| rank[m] == rank[n] + 1 && !side.contains(m))
                .collect();
            if children.len() > 1 || children.first().is_some_and(|m| prev[m].len() == 1) {
                x.insert(n, center(&children, &x));
            }
        }
        pack(row, &mut x);
    }
    for (n, first, last) in exits {
        let y0 = nodes[rows[first][0]].y;
        let y1 = nodes[rows[last][0]].y;
        let limit = rank
            .iter()
            .filter(|(m, k)| !side.contains(*m) && (first..=last).contains(*k))
            .map(|(n, _)| x[n])
            .fold(f32::NEG_INFINITY, f32::max);
        let y = (y0 + y1) / 2.;
        let pos = limit + WIDTH + GAP + 22.;
        x.insert(n, pos);
        let node = nodes.get_mut(n).unwrap();
        node.y = y;
        node.floor = y + node.h;
    }
    for (&n, node) in nodes {
        node.x = x[n];
    }
    Layers { rank, side }
}
