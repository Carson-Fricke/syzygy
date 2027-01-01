//! Build and flatten workspace trees independently of GPUI rendering.
use super::super::{Chat, ChatOptions, Chats, Result, preview};
use super::SidebarRow;
use runtime::engine::Kind;
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
};
#[derive(Default)]
pub(in super::super) struct Workspace {
    pub path: PathBuf,
    pub collapsed: bool,
}

impl Workspace {
    pub fn name(&self) -> String {
        self.path
            .file_name()
            .unwrap_or(self.path.as_os_str())
            .to_string_lossy()
            .into_owned()
    }
}

pub(super) fn workspace(groups: &mut Vec<Workspace>, path: &Path) -> usize {
    let key = runtime::workspace::plain(path);
    if let Some(index) = groups
        .iter()
        .position(|w| runtime::workspace::plain(&w.path) == key)
    {
        return index;
    }
    groups.push(Workspace {
        path: path.into(),
        ..Workspace::default()
    });
    groups.len() - 1
}

/// The workspaces, their chats, and how many chats could not be read.
pub(in super::super) fn load(
    store: &Chats,
    initial: &Path,
) -> Result<(Vec<Workspace>, Vec<Chat>, usize)> {
    let mut groups = vec![];
    workspace(&mut groups, initial);
    let mut chats = vec![];
    let pending = store.engine().resume_deletions()?;
    if !pending.is_empty() {
        eprintln!(
            "Deletion cleanup is pending for {} conversations",
            pending.len()
        );
    }
    let (saved, unreadable) = store.sidebar_rows()?;
    for (meta, path, opening) in saved {
        let attr = |name: &str| meta.attributes.get(name);
        let renamed = attr("title").and_then(|v| v.as_str());
        let title = match renamed {
            Some(title) => title.to_owned(),
            None if opening.is_empty() => "Untitled chat".into(),
            None => preview(&opening),
        };
        chats.push(Chat {
            archived: attr("archived").and_then(|v| v.as_bool()) == Some(true),
            renamed: renamed.is_some(),
            workspace: workspace(&mut groups, &path),
            id: meta.id,
            title,
            ..Chat::default()
        });
    }
    sync_children(store, &mut chats)?;
    Ok((groups, chats, unreadable))
}

/// Creation records arrive parent first. Keep indices stable for running turns,
/// including runs so their agents remain under the right owner.
pub(in super::super) fn sync_children(store: &Chats, chats: &mut Vec<Chat>) -> Result<()> {
    Changes::read(store, known(chats))?.merge(chats);
    Ok(())
}

pub(in super::super) fn known(chats: &[Chat]) -> HashSet<String> {
    chats.iter().map(|c| c.id.clone()).collect()
}

/// Discovery can block on storage. Merge by stable ID on the foreground
/// thread in case a fork or draft was added while reading.
pub(in super::super) struct Changes {
    children: Vec<(String, Chat)>,
    forks: Vec<(String, String, u64)>,
}

impl Changes {
    pub(in super::super) fn read(store: &Chats, mut known: HashSet<String>) -> Result<Self> {
        let engine = store.engine();
        let mut forks = vec![];
        let mut children = vec![];
        for (id, created) in engine.hierarchy()? {
            if let Some(runtime::engine::Parent::Fork {
                conversation,
                through,
            }) = created.relationship()?
            {
                forks.push((id, conversation, through));
                continue;
            }
            let Some(parent) = created.parent.filter(|p| known.contains(p)) else {
                continue;
            };
            if !known.insert(id.clone()) {
                continue;
            }
            let workflow = created.kind == Kind::Workflow;
            let (title, agent_status) = if workflow {
                (id.clone(), None)
            } else {
                let agent = engine.agent(&id)?;
                (agent.config.spec().name.clone(), Some(agent.status))
            };
            let mut child = Chat {
                id,
                title,
                agent_status,
                agent: !workflow,
                workflow: workflow.then(Default::default),
                ..Chat::default()
            };
            if workflow && let Err(e) = child.refresh(store) {
                child.error = Some(e.to_string())
            }
            children.push((parent, child));
        }
        Ok(Self { children, forks })
    }

    pub(in super::super) fn merge(self, chats: &mut Vec<Chat>) {
        if self.children.is_empty() && self.forks.is_empty() {
            return;
        }
        let mut known: HashMap<_, _> = chats
            .iter()
            .enumerate()
            .map(|(i, c)| (c.id.clone(), i))
            .collect();
        for (parent, mut child) in self.children {
            let Some(&p) = known.get(&parent) else {
                continue;
            };
            if chats[p].removed || known.contains_key(&child.id) {
                continue;
            }
            let index = chats.len();
            known.insert(child.id.clone(), index);
            chats[p].children.push(index);
            child.parent = Some(p);
            child.workspace = chats[p].workspace;
            chats.push(child);
        }
        for (id, source, through) in self.forks {
            if let (Some(&index), Some(&parent)) = (known.get(&id), known.get(&source))
                && !chats[index].removed
                && !chats[parent].removed
            {
                chats[index].fork_at = Some(through);
                chats[index].parent = Some(parent);
                if !chats[index].renamed && chats[index].title == "Untitled chat" {
                    chats[index].title = format!("Fork of {}", chats[parent].title);
                }
                if !chats[parent].children.contains(&index) {
                    chats[parent].children.push(index);
                }
            }
        }
    }
}

pub(in super::super) fn draft(
    chats: &mut Vec<Chat>,
    workspace: usize,
    options: ChatOptions,
) -> usize {
    if let Some(index) = chats
        .iter()
        .position(|c| c.workspace == workspace && c.options.is_some() && !c.busy && !c.removed)
    {
        return index;
    }
    chats.push(Chat::draft(workspace, options));
    chats.len() - 1
}

#[cfg(test)]
pub(super) fn visible(chats: &[Chat], group: usize, workspace: &Workspace) -> Vec<(usize, usize)> {
    let mut roots = vec![vec![]; group + 1];
    group_roots(chats, &mut roots);
    rows_for(chats, roots.pop().unwrap(), workspace, false)
        .into_iter()
        .filter_map(|row| match row {
            SidebarRow::Chat(i, depth) => Some((i, depth)),
            _ => None,
        })
        .collect()
}

/// Sorts a workspace's chats from top to bottom.
pub(super) type Place = (Option<usize>, std::cmp::Reverse<usize>);

/// A workspace lists the chats nobody has placed first, newest on top, then
/// the placed ones in the operator's order.
pub(super) fn placement(chats: &[Chat], index: usize) -> Place {
    (chats[index].rank, std::cmp::Reverse(index))
}

/// Each workspace's chats, top to bottom.
pub(super) fn group_roots(chats: &[Chat], groups: &mut [Vec<(usize, usize)>]) {
    for (i, c) in chats.iter().enumerate() {
        if c.parent.is_none()
            && let Some(group) = groups.get_mut(c.workspace)
        {
            group.push((i, 0));
        }
    }
    for group in groups {
        group.sort_by_key(|&(i, _)| placement(chats, i));
    }
}

/// The moved chat takes the target's place and the chats between them close
/// the gap. Placing one chat fixes the order of its whole workspace, so that
/// only chats created afterwards arrive on top.
pub(super) fn place(chats: &mut [Chat], moved: usize, target: usize) -> bool {
    let (a, b) = (&chats[moved], &chats[target]);
    if moved == target || a.parent.is_some() || b.parent.is_some() || a.workspace != b.workspace {
        return false;
    }
    let mut groups = vec![vec![]; chats[moved].workspace + 1];
    group_roots(chats, &mut groups);
    let mut order: Vec<_> = groups.pop().unwrap().into_iter().map(|(i, _)| i).collect();
    order.retain(|&i| !chats[i].removed);
    let position = |chat| order.iter().position(|&i| i == chat);
    let (Some(from), Some(to)) = (position(moved), position(target)) else {
        return false;
    };
    order.remove(from);
    order.insert(to, moved);
    for (rank, i) in order.into_iter().enumerate() {
        chats[i].rank = Some(rank);
    }
    true
}

pub(super) fn rows_for(
    chats: &[Chat],
    roots: Vec<(usize, usize)>,
    workspace: &Workspace,
    archived: bool,
) -> Vec<SidebarRow> {
    if workspace.collapsed {
        return Vec::new();
    }
    let mut rows = vec![];
    // The last pending row is shown next.
    let mut pending: Vec<_> = roots
        .into_iter()
        .rev()
        .map(|(i, d)| SidebarRow::Chat(i, d))
        .collect();
    while let Some(row) = pending.pop() {
        let owner = match row {
            SidebarRow::Chat(i, depth) => {
                if chats[i].removed || (chats[i].archived && !archived) {
                    continue;
                }
                Some((i, depth))
            }
            SidebarRow::Attempt {
                child: Some(i),
                depth,
                ..
            } => Some((i, depth)),
            _ => None,
        };
        rows.push(row);
        let Some((i, depth)) = owner.filter(|&(i, _)| chats[i].expanded) else {
            continue;
        };
        let children = &chats[i].children;
        let start = pending.len();
        let graph = chats[i].workflow.as_ref().and_then(|w| w.graph.as_ref());
        let mut grouped = HashSet::new();
        if let Some(g) = graph {
            // An executor can span several assignments. Each assignment opens
            // independently. Expose its chat's own subtree only once.
            let mut agents: HashMap<_, _> = children
                .iter()
                .filter(|&&j| chats[j].agent && !chats[j].removed)
                .map(|&j| (chats[j].id.as_str(), j))
                .collect();
            let mut attempts: HashMap<&str, Vec<usize>> = HashMap::new();
            for (ordinal, a) in g.attempts.iter().enumerate() {
                attempts.entry(&a.phase).or_default().push(ordinal);
            }
            let mut phases = g.phase_names();
            phases.sort_by_key(|&name| attempts.get(name).map_or(usize::MAX, |v| v[0]));
            for name in phases.into_iter().rev() {
                if let Some(ordinals) = attempts.get(name) {
                    for &ordinal in ordinals.iter().rev() {
                        let a = &g.attempts[ordinal];
                        if a.agent.is_none() && ordinals.len() == 1 {
                            continue;
                        }
                        for participant in a.participants.iter().rev() {
                            if let Some(j) = agents.remove(participant.as_str()) {
                                grouped.insert(j);
                                pending.push(SidebarRow::Chat(j, depth + 3));
                            }
                        }
                        let child = a.agent.as_deref().and_then(|who| agents.remove(who));
                        grouped.extend(child);
                        pending.push(SidebarRow::Attempt {
                            index: i,
                            depth: depth + 2,
                            ordinal,
                            child,
                        });
                    }
                }
                pending.push(SidebarRow::Phase {
                    index: i,
                    depth: depth + 1,
                    name: name.into(),
                });
            }
        }
        // Leave ordinary chats and forks visible even during discovery.
        pending.splice(
            start..start,
            children
                .iter()
                .rev()
                .filter(|j| !grouped.contains(*j))
                .map(|&j| SidebarRow::Chat(j, depth + 1)),
        );
    }
    rows
}
