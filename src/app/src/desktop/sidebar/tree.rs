//! Build and flatten workspace trees independently of GPUI rendering.
use super::super::{Chat, ChatOptions, Chats, Result, preview};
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
            let title = if workflow {
                id.clone()
            } else {
                engine.agent(&id)?.config.spec().name.clone()
            };
            let mut child = Chat {
                id,
                title,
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
}

pub(super) fn group_roots(chats: &[Chat], groups: &mut [Vec<(usize, usize)>]) {
    for (i, c) in chats.iter().enumerate() {
        if c.parent.is_none()
            && let Some(group) = groups.get_mut(c.workspace)
        {
            group.push((i, 0));
        }
    }
}

pub(super) fn rows_for(
    chats: &[Chat],
    mut roots: Vec<(usize, usize)>,
    workspace: &Workspace,
    archived: bool,
) -> Vec<(usize, usize)> {
    if workspace.collapsed {
        return Vec::new();
    }
    let mut rows = vec![];
    while let Some((i, depth)) = roots.pop() {
        if chats[i].removed || (chats[i].archived && !archived) {
            continue;
        }
        rows.push((i, depth));
        if chats[i].expanded {
            roots.extend(
                chats[i]
                    .children
                    .iter()
                    .rev()
                    .map(|child| (*child, depth + 1)),
            );
        }
    }
    rows
}
