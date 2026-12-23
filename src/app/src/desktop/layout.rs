//! A group owns tabs, never conversations. Only the selected tab in a group
//! is mounted. Layout edits keep tab identities stable across moves.
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

pub type Id = usize;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Axis {
    Across,
    Down,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Placement {
    InGroup,
    Before,
    Edge(Axis, bool),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Layout {
    Group {
        tabs: Vec<Id>,
        selected: Id,
    },
    Split {
        axis: Axis,
        ratio: f32,
        a: Box<Layout>,
        b: Box<Layout>,
    },
}
impl Layout {
    pub fn group(id: Id) -> Self {
        Self::Group {
            tabs: vec![id],
            selected: id,
        }
    }
    pub fn visible(&self) -> Vec<Id> {
        let mut out = vec![];
        self.collect(true, &mut out);
        out
    }
    pub fn ids(&self) -> Vec<Id> {
        let mut out = vec![];
        self.collect(false, &mut out);
        out
    }
    fn collect(&self, visible: bool, out: &mut Vec<Id>) {
        match self {
            Self::Group { tabs, selected } => {
                if visible {
                    out.push(*selected)
                } else {
                    out.extend(tabs)
                }
            }
            Self::Split { a, b, .. } => {
                a.collect(visible, out);
                b.collect(visible, out)
            }
        }
    }
    pub fn group_for(&mut self, id: Id) -> Option<&mut Self> {
        match self {
            Self::Group { tabs, .. } => {
                if tabs.contains(&id) {
                    Some(self)
                } else {
                    None
                }
            }
            Self::Split { a, b, .. } => a.group_for(id).or_else(|| b.group_for(id)),
        }
    }
    pub fn select(&mut self, id: Id) {
        if let Some(Self::Group { selected, .. }) = self.group_for(id) {
            *selected = id
        }
    }
    /// Collapse empty groups and choose the nearest surviving sibling.
    pub fn retain(&mut self, keep: &mut impl FnMut(Id) -> bool) -> bool {
        match self {
            Self::Group { tabs, selected } => {
                let old = tabs.iter().position(|id| *id == *selected).unwrap_or(0);
                tabs.retain(|&id| keep(id));
                if tabs.is_empty() {
                    return false;
                }
                if !tabs.contains(selected) {
                    *selected = tabs[old.min(tabs.len() - 1)]
                }
            }
            Self::Split { a, b, ratio, .. } => {
                *ratio = ratio.clamp(0.1, 0.9);
                match (a.retain(keep), b.retain(keep)) {
                    (false, false) => return false,
                    (false, true) => *self = *std::mem::take(b),
                    (true, false) => *self = *std::mem::take(a),
                    _ => {}
                }
            }
        }
        true
    }
    pub fn restore(&mut self, valid: impl Fn(Id) -> bool) -> bool {
        let mut seen = BTreeSet::new();
        self.retain(&mut |id| valid(id) && seen.insert(id))
    }
    pub fn dock(&mut self, id: Id, at: Id, place: Placement) {
        if id == at || self.group_for(at).is_none() {
            return;
        }
        self.retain(&mut |other| other != id);
        let group = self.group_for(at).expect("anchor survives move");
        let Self::Group { tabs, selected } = group else {
            unreachable!()
        };
        match place {
            Placement::Edge(axis, first) => {
                let mut a = Box::new(std::mem::replace(group, Self::group(id)));
                let mut b = Box::new(Self::group(id));
                if first {
                    std::mem::swap(&mut a, &mut b)
                }
                *group = Self::Split {
                    axis,
                    ratio: 0.5,
                    a,
                    b,
                }
            }
            Placement::InGroup | Placement::Before => {
                let slot = if place == Placement::Before {
                    tabs.iter().position(|t| *t == at).unwrap()
                } else {
                    tabs.len()
                };
                tabs.insert(slot, id);
                *selected = id;
            }
        }
    }
    pub fn resize(&mut self, path: &[bool], fraction: f32) {
        if let Self::Split { a, b, ratio, .. } = self {
            if let Some((right, tail)) = path.split_first() {
                (if *right { b } else { a }).resize(tail, fraction)
            } else {
                *ratio = fraction.clamp(0.1, 0.9)
            }
        }
    }
}
impl Default for Layout {
    fn default() -> Self {
        Self::Group {
            tabs: vec![],
            selected: 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn splits_moves_reorders_and_collapses_without_cloning_tabs() {
        let mut l = Layout::group(1);
        l.dock(2, 1, Placement::InGroup);
        l.dock(3, 2, Placement::Edge(Axis::Across, false));
        l.dock(4, 3, Placement::Edge(Axis::Down, false));
        assert_eq!(l.visible(), [2, 3, 4]);
        l.dock(1, 4, Placement::Before);
        assert_eq!(l.ids(), [2, 3, 1, 4]);
        assert_eq!(l.visible(), [2, 3, 1]);
        l.dock(3, 1, Placement::InGroup);
        assert_eq!(l.visible(), [2, 3]);
        l.select(4);
        assert_eq!(l.visible(), [2, 4]);
        assert!(l.retain(&mut |i| i == 4));
        assert_eq!(l, Layout::group(4));
        assert!(!l.retain(&mut |_| false));
    }
    #[test]
    fn restores_only_valid_unique_tabs_and_repairs_selection() {
        let mut l = Layout::group(0);
        l.dock(1, 0, Placement::Edge(Axis::Down, true));
        l.dock(2, 1, Placement::InGroup);
        l.resize(&[], 0.37);
        let mut copy: Layout = serde_json::from_str(&serde_json::to_string(&l).unwrap()).unwrap();
        assert_eq!(l, copy);
        assert!(copy.restore(|id| id == 1));
        assert_eq!(copy.visible(), [1]);
        let mut bad = Layout::Group {
            tabs: vec![5, 5, 7],
            selected: 99,
        };
        assert!(bad.restore(|_| true));
        assert_eq!(bad.ids(), [5, 7]);
        assert_eq!(bad.visible(), [5]);
    }
}
